use std::collections::{HashMap, HashSet};

use jsonwebtoken::{Algorithm, Validation, decode, decode_header};
use serde_json::{Map, Value};

use crate::config::OAuthConfig;
use crate::error::AppError;
use crate::models::PlatformRole;
use crate::oauth::jwks::JwksProvider;

/// Identity and claims extracted from a cryptographically verified OAuth/OIDC JWT.
#[derive(Debug, Clone)]
pub struct VerifiedToken {
    pub sub: String,
    pub username: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub idp_role: Option<PlatformRole>,
    pub scopes: Vec<String>,
    pub raw_claims: Value,
    pub raw_header: Value,
}

/// Validates incoming OAuth 2.0 / OIDC Bearer JWTs using OIDC Discovery & cached JWKS keys.
pub struct OAuthValidator {
    config: OAuthConfig,
    allowed_algorithms: Vec<Algorithm>,
    role_map: HashMap<String, PlatformRole>,
    jwks: JwksProvider,
}

impl OAuthValidator {
    /// Creates a new `OAuthValidator` after validating `OAuthConfig`.
    pub fn new(config: OAuthConfig) -> Result<Self, AppError> {
        config.validate()?;

        // Explicitly install the aws-lc crypto provider for `jsonwebtoken` because
        // transitive dependencies enable both `aws_lc_rs` and `rust_crypto` features.
        let _ = jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER.install_default();

        let allowed_algorithms = config.parse_allowed_algorithms()?;
        let mut role_map = HashMap::with_capacity(config.role_map.len());
        for (external, mapped) in &config.role_map {
            let role = PlatformRole::from_str_loose(mapped).ok_or_else(|| {
                AppError::InvalidArgument(format!(
                    "Invalid mapped role '{mapped}' for oauth.role_map['{external}']"
                ))
            })?;
            role_map.insert(external.trim().to_ascii_lowercase(), role);
        }

        let jwks = JwksProvider::new(&config, &allowed_algorithms)?;

        Ok(Self {
            config,
            allowed_algorithms,
            role_map,
            jwks,
        })
    }

    /// Pre-warms OIDC discovery and JWKS keys without failing startup on transient errors.
    pub async fn warm_up(&self) {
        self.jwks.warm_up().await;
    }

    /// Parses the Bearer token from an `Authorization` header value.
    pub fn extract_bearer_token(header_value: &str) -> Result<&str, AppError> {
        let trimmed = header_value.trim();
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let scheme = parts.next().unwrap_or_default();
        let token = parts.next().map(str::trim).unwrap_or_default();

        if !scheme.eq_ignore_ascii_case("bearer")
            || token.is_empty()
            || token.contains(char::is_whitespace)
        {
            return Err(AppError::Unauthenticated(
                "Malformed Authorization header; expected 'Bearer <token>'".to_string(),
            ));
        }

        Ok(token)
    }

    /// Validates an optional `Authorization` metadata header value.
    pub async fn validate_bearer_header(
        &self,
        auth_header: Option<&str>,
    ) -> Result<VerifiedToken, AppError> {
        let raw_header = auth_header.ok_or_else(|| {
            AppError::Unauthenticated("Missing Authorization Bearer token".to_string())
        })?;
        let token = Self::extract_bearer_token(raw_header)?;
        self.validate_token(token).await
    }

    /// Cryptographically verifies a raw JWT string and extracts normalized claims.
    pub async fn validate_token(&self, token: &str) -> Result<VerifiedToken, AppError> {
        let header = decode_header(token)
            .map_err(|e| AppError::Unauthenticated(format!("Invalid JWT header: {e}")))?;

        if !self.allowed_algorithms.contains(&header.alg) {
            return Err(AppError::Unauthenticated(format!(
                "Disallowed JWT signing algorithm '{:?}'",
                header.alg
            )));
        }

        let decoding_key = self
            .jwks
            .get_decoding_key(header.kid.as_deref(), header.alg)
            .await?;

        let validation = self.build_validation(header.alg);
        let token_data = decode::<Map<String, Value>>(token, &decoding_key, &validation)
            .map_err(|e| AppError::Unauthenticated(format!("JWT validation failed: {e}")))?;

        let claims = token_data.claims;
        let sub = non_empty_str(&claims, "sub")
            .ok_or_else(|| AppError::Unauthenticated("JWT missing non-empty 'sub' claim".into()))?
            .to_string();

        let scopes = extract_scopes(&claims);
        for required in &self.config.required_scopes {
            let trimmed = required.trim();
            if !trimmed.is_empty() && !scopes.iter().any(|s| s == trimmed) {
                return Err(AppError::Unauthorized(format!(
                    "Missing required OAuth scope '{trimmed}'"
                )));
            }
        }

        let username = self.extract_username(&claims, &sub);
        let name = extract_display_name(&claims);
        let email = non_empty_str(&claims, "email").map(ToString::to_string);
        let idp_role = self.extract_idp_role(&claims);

        let raw_header = serde_json::to_value(&token_data.header)?;
        let raw_claims = Value::Object(claims);

        Ok(VerifiedToken {
            sub,
            username,
            name,
            email,
            idp_role,
            scopes,
            raw_claims,
            raw_header,
        })
    }

    fn build_validation(&self, alg: Algorithm) -> Validation {
        let mut validation = Validation::new(alg);
        validation.leeway = self.config.leeway_secs;
        validation.validate_exp = true;
        validation.validate_nbf = true;

        let mut required_claims = vec!["exp", "sub"];

        if let Some(issuer) = self
            .config
            .issuer_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validation.set_issuer(&[issuer]);
            required_claims.push("iss");
        }

        let audiences: Vec<&str> = self
            .config
            .audiences
            .iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .collect();

        if self.config.validate_audience && !audiences.is_empty() {
            validation.validate_aud = true;
            validation.set_audience(&audiences);
            required_claims.push("aud");
        } else {
            validation.validate_aud = false;
        }

        validation.set_required_spec_claims(&required_claims);
        validation
    }

    fn extract_username(&self, claims: &Map<String, Value>, sub: &str) -> String {
        let preferred_claim = self.config.username_claim.trim();
        let candidates = [preferred_claim, "preferred_username", "username", "email"];

        for claim in candidates {
            if !claim.is_empty()
                && let Some(val) = lookup_claim_str(claims, claim)
            {
                return val.trim().to_lowercase();
            }
        }

        sub.trim().to_lowercase()
    }

    fn extract_idp_role(&self, claims: &Map<String, Value>) -> Option<PlatformRole> {
        let claims_val = Value::Object(claims.clone());
        let mut best: Option<PlatformRole> = None;

        for path in &self.config.role_claims {
            let trimmed_path = path.trim();
            if trimmed_path.is_empty() {
                continue;
            }
            if let Some(target) = resolve_dot_path(&claims_val, trimmed_path) {
                for raw_role in extract_string_values(target) {
                    if let Some(role) = self.map_role(&raw_role) {
                        best = Some(match best {
                            Some(current) if current.rank() >= role.rank() => current,
                            _ => role,
                        });
                    }
                }
            }
        }

        best
    }

    fn map_role(&self, raw: &str) -> Option<PlatformRole> {
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        if let Some(mapped) = self.role_map.get(&normalized) {
            return Some(*mapped);
        }
        PlatformRole::from_str_loose(&normalized)
    }
}

fn non_empty_str<'a>(claims: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    claims
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn lookup_claim_str<'a>(claims: &'a Map<String, Value>, path: &str) -> Option<&'a str> {
    let mut current = claims.get(path);
    if current.is_none() && path.contains('.') {
        let mut segments = path.split('.');
        let first = segments.next()?;
        let mut node = claims.get(first)?;
        for seg in segments {
            node = node.get(seg)?;
        }
        return node.as_str().map(str::trim).filter(|s| !s.is_empty());
    }
    current
        .take()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn extract_string_values(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => s
            .split_whitespace()
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToString::to_string)
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn extract_display_name(claims: &Map<String, Value>) -> Option<String> {
    if let Some(name) = non_empty_str(claims, "name") {
        return Some(name.to_string());
    }

    match (
        non_empty_str(claims, "given_name"),
        non_empty_str(claims, "family_name"),
    ) {
        (Some(given), Some(family)) => Some(format!("{given} {family}")),
        (Some(given), None) => Some(given.to_string()),
        (None, Some(family)) => Some(family.to_string()),
        (None, None) => None,
    }
}

fn extract_scopes(claims: &Map<String, Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut scopes = Vec::new();

    for key in ["scope", "scp"] {
        if let Some(val) = claims.get(key) {
            for s in extract_string_values(val) {
                if seen.insert(s.clone()) {
                    scopes.push(s);
                }
            }
        }
    }

    scopes
}
