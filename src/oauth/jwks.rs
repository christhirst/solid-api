use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{
    AlgorithmParameters, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey};
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};

use crate::config::OAuthConfig;
use crate::error::AppError;

#[derive(Debug, Clone)]
struct CachedJwk {
    kid: Option<String>,
    alg: Option<Algorithm>,
    key: DecodingKey,
}

#[derive(Default)]
struct JwksState {
    discovered_jwks_uri: Option<String>,
    keys: Vec<CachedJwk>,
    fetched_at: Option<Instant>,
    last_forced_refresh: Option<Instant>,
}

#[derive(Debug, Deserialize)]
struct OidcDiscoveryDocument {
    jwks_uri: String,
    #[serde(default)]
    issuer: Option<String>,
}

/// Thread-safe OIDC Discovery and JWKS key cache with single-flight and rate-limited refresh.
pub struct JwksProvider {
    http_client: reqwest::Client,
    issuer_url: Option<String>,
    configured_jwks_uri: Option<String>,
    allow_symmetric: bool,
    cache_ttl: Duration,
    min_refresh_interval: Duration,
    state: RwLock<JwksState>,
    refresh_lock: Mutex<()>,
}

impl JwksProvider {
    /// Builds a new JWKS provider from the active OAuth configuration.
    pub fn new(config: &OAuthConfig, allowed_algorithms: &[Algorithm]) -> Result<Self, AppError> {
        let mut client_builder =
            reqwest::Client::builder().timeout(Duration::from_secs(config.http_timeout_secs));

        if let Some(ca_path) = config
            .ca_cert_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pem_bytes = std::fs::read(ca_path).map_err(|e| {
                AppError::InvalidArgument(format!(
                    "Failed to read oauth.ca_cert_path '{ca_path}': {e}"
                ))
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem_bytes).map_err(|e| {
                AppError::InvalidArgument(format!("Invalid PEM CA bundle at '{ca_path}': {e}"))
            })?;
            if certs.is_empty() {
                return Err(AppError::InvalidArgument(format!(
                    "No certificates found in oauth.ca_cert_path '{ca_path}'"
                )));
            }
            for cert in certs {
                client_builder = client_builder.add_root_certificate(cert);
            }
        }

        let http_client = client_builder.build().map_err(|e| {
            AppError::Internal(format!("Failed to build HTTP client for OAuth/JWKS: {e}"))
        })?;

        let issuer_url = config
            .issuer_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let configured_jwks_uri = config
            .jwks_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let allow_symmetric = allowed_algorithms
            .iter()
            .any(|alg| matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512));

        Ok(Self {
            http_client,
            issuer_url,
            configured_jwks_uri,
            allow_symmetric,
            cache_ttl: Duration::from_secs(config.jwks_cache_ttl_secs),
            min_refresh_interval: Duration::from_secs(config.jwks_min_refresh_interval_secs),
            state: RwLock::new(JwksState::default()),
            refresh_lock: Mutex::new(()),
        })
    }

    /// Best-effort startup warm-up; logs a warning on transient failure so requests retry lazily.
    pub async fn warm_up(&self) {
        if let Err(err) = self.refresh_cache(true).await {
            tracing::warn!(
                error = %err,
                "Initial OIDC discovery / JWKS warm-up failed; will retry on incoming requests"
            );
        }
    }

    /// Resolves a verification `DecodingKey` matching the JWT header `kid` and `alg`.
    pub async fn get_decoding_key(
        &self,
        kid: Option<&str>,
        alg: Algorithm,
    ) -> Result<DecodingKey, AppError> {
        let is_expired = {
            let guard = self.state.read().await;
            match guard.fetched_at {
                None => true,
                Some(fetched_at) if fetched_at.elapsed() >= self.cache_ttl => true,
                Some(_) => {
                    if let Some(key) = select_key(&guard.keys, kid, alg) {
                        return Ok(key);
                    }
                    false
                }
            }
        };

        if is_expired {
            self.refresh_cache(false).await?;
        } else if kid.is_some() {
            self.refresh_for_unknown_kid(kid, alg).await?;
        }

        let guard = self.state.read().await;
        select_key(&guard.keys, kid, alg).ok_or_else(|| match kid {
            Some(k) => AppError::Unauthenticated(format!(
                "No matching JWK found for kid '{k}' and algorithm {alg:?}"
            )),
            None => AppError::Unauthenticated(format!(
                "No unique matching JWK found for algorithm {alg:?}"
            )),
        })
    }

    async fn refresh_cache(&self, force: bool) -> Result<(), AppError> {
        let _lock = self.refresh_lock.lock().await;

        if !force {
            let guard = self.state.read().await;
            if let Some(fetched_at) = guard.fetched_at
                && fetched_at.elapsed() < self.cache_ttl
            {
                return Ok(());
            }
        }

        self.fetch_and_store_keys().await
    }

    async fn refresh_for_unknown_kid(
        &self,
        kid: Option<&str>,
        alg: Algorithm,
    ) -> Result<(), AppError> {
        let _lock = self.refresh_lock.lock().await;

        {
            let mut guard = self.state.write().await;
            if select_key(&guard.keys, kid, alg).is_some() {
                return Ok(());
            }

            if let Some(last_forced) = guard.last_forced_refresh
                && last_forced.elapsed() < self.min_refresh_interval
            {
                return Err(AppError::Unauthenticated(format!(
                    "Unknown JWT key ID '{}'",
                    kid.unwrap_or_default()
                )));
            }

            guard.last_forced_refresh = Some(Instant::now());
        }

        self.fetch_and_store_keys().await
    }

    async fn fetch_and_store_keys(&self) -> Result<(), AppError> {
        let jwks_uri = self.resolve_jwks_uri().await?;

        let response = self.http_client.get(&jwks_uri).send().await.map_err(|e| {
            AppError::Unavailable(format!("Failed to fetch JWKS from '{jwks_uri}': {e}"))
        })?;

        let response = response.error_for_status().map_err(|e| {
            AppError::Unavailable(format!(
                "JWKS endpoint '{jwks_uri}' returned error status: {e}"
            ))
        })?;

        let jwk_set: JwkSet = response.json().await.map_err(|e| {
            AppError::Unavailable(format!("Failed to parse JWKS JSON from '{jwks_uri}': {e}"))
        })?;

        let parsed_keys = self.convert_jwk_set(jwk_set);
        let mut guard = self.state.write().await;
        guard.keys = parsed_keys;
        guard.fetched_at = Some(Instant::now());

        tracing::debug!(
            jwks_uri = %jwks_uri,
            key_count = guard.keys.len(),
            "Refreshed JWKS cache"
        );

        Ok(())
    }

    async fn resolve_jwks_uri(&self) -> Result<String, AppError> {
        if let Some(uri) = &self.configured_jwks_uri {
            return Ok(uri.clone());
        }

        if let Some(cached) = &self.state.read().await.discovered_jwks_uri {
            return Ok(cached.clone());
        }

        let issuer = self.issuer_url.as_deref().ok_or_else(|| {
            AppError::InvalidArgument(
                "Neither oauth.jwks_uri nor oauth.issuer_url is configured".to_string(),
            )
        })?;

        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );

        let response = self
            .http_client
            .get(&discovery_url)
            .send()
            .await
            .map_err(|e| {
                AppError::Unavailable(format!(
                    "Failed to fetch OIDC discovery document from '{discovery_url}': {e}"
                ))
            })?;

        let response = response.error_for_status().map_err(|e| {
            AppError::Unavailable(format!(
                "OIDC discovery endpoint '{discovery_url}' returned error status: {e}"
            ))
        })?;

        let doc: OidcDiscoveryDocument = response.json().await.map_err(|e| {
            AppError::Unavailable(format!(
                "Failed to parse OIDC discovery JSON from '{discovery_url}': {e}"
            ))
        })?;

        if let Some(doc_issuer) = doc
            .issuer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && doc_issuer.trim_end_matches('/') != issuer.trim_end_matches('/')
        {
            return Err(AppError::Unavailable(format!(
                "OIDC discovery issuer mismatch: expected '{issuer}', got '{doc_issuer}'"
            )));
        }

        let jwks_uri = doc.jwks_uri.trim().to_string();
        if !jwks_uri.starts_with("http://") && !jwks_uri.starts_with("https://") {
            return Err(AppError::Unavailable(format!(
                "OIDC discovery returned invalid jwks_uri '{jwks_uri}'"
            )));
        }

        self.state.write().await.discovered_jwks_uri = Some(jwks_uri.clone());
        Ok(jwks_uri)
    }

    fn convert_jwk_set(&self, jwk_set: JwkSet) -> Vec<CachedJwk> {
        let mut keys = Vec::new();
        for jwk in jwk_set.keys {
            if let Some(cached) = self.convert_jwk(&jwk) {
                keys.push(cached);
            }
        }
        keys
    }

    fn convert_jwk(&self, jwk: &Jwk) -> Option<CachedJwk> {
        if let Some(key_use) = &jwk.common.public_key_use
            && !matches!(key_use, PublicKeyUse::Signature)
        {
            return None;
        }

        if let Some(ops) = &jwk.common.key_operations
            && !ops.contains(&KeyOperations::Verify)
        {
            return None;
        }

        if matches!(jwk.algorithm, AlgorithmParameters::OctetKey(_)) && !self.allow_symmetric {
            return None;
        }

        let alg = match jwk.common.key_algorithm {
            Some(ka) => Some(key_algorithm_to_jwt(ka)?),
            None => None,
        };

        match DecodingKey::from_jwk(jwk) {
            Ok(key) => Some(CachedJwk {
                kid: jwk.common.key_id.clone(),
                alg,
                key,
            }),
            Err(err) => {
                tracing::warn!(
                    kid = ?jwk.common.key_id,
                    error = %err,
                    "Skipping unsupported JWK entry"
                );
                None
            }
        }
    }
}

fn key_algorithm_to_jwt(ka: KeyAlgorithm) -> Option<Algorithm> {
    match ka {
        KeyAlgorithm::HS256 => Some(Algorithm::HS256),
        KeyAlgorithm::HS384 => Some(Algorithm::HS384),
        KeyAlgorithm::HS512 => Some(Algorithm::HS512),
        KeyAlgorithm::ES256 => Some(Algorithm::ES256),
        KeyAlgorithm::ES384 => Some(Algorithm::ES384),
        KeyAlgorithm::RS256 => Some(Algorithm::RS256),
        KeyAlgorithm::RS384 => Some(Algorithm::RS384),
        KeyAlgorithm::RS512 => Some(Algorithm::RS512),
        KeyAlgorithm::PS256 => Some(Algorithm::PS256),
        KeyAlgorithm::PS384 => Some(Algorithm::PS384),
        KeyAlgorithm::PS512 => Some(Algorithm::PS512),
        KeyAlgorithm::EdDSA => Some(Algorithm::EdDSA),
        KeyAlgorithm::RSA1_5
        | KeyAlgorithm::RSA_OAEP
        | KeyAlgorithm::RSA_OAEP_256
        | KeyAlgorithm::UNKNOWN_ALGORITHM => None,
    }
}

fn select_key(keys: &[CachedJwk], kid: Option<&str>, alg: Algorithm) -> Option<DecodingKey> {
    let compatible = |entry: &CachedJwk| -> bool {
        entry.key.family() == alg.family() && entry.alg.is_none_or(|a| a == alg)
    };

    if let Some(target_kid) = kid {
        return keys
            .iter()
            .find(|entry| entry.kid.as_deref() == Some(target_kid) && compatible(entry))
            .map(|entry| entry.key.clone());
    }

    let mut matches = keys.iter().filter(|entry| compatible(entry));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.key.clone())
}
