use std::collections::HashMap;
use std::path::Path;

use config::{Config, ConfigError, Environment, File};
use jsonwebtoken::Algorithm;
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::models::PlatformRole;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub surrealdb: SurrealDbConfig,
    #[serde(default)]
    pub oauth: OAuthConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    pub listen_addr: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:50051".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SurrealDbConfig {
    pub endpoint: String,
    pub namespace: String,
    pub database: String,
    pub username: Option<String>,
    pub password: Option<String>,
    #[serde(default)]
    pub auth_level: Option<String>,
}

impl Default for SurrealDbConfig {
    fn default() -> Self {
        Self {
            endpoint: "wss://app.ux-ti.com/rpc".to_string(),
            namespace: "solidflow".to_string(),
            database: "main".to_string(),
            username: Some("solid".to_string()),
            password: Some("sol1d".to_string()),
            auth_level: Some("auto".to_string()),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct OAuthConfig {
    /// Explicit toggle. `None` activates automatically when `issuer_url` or `jwks_uri` is set.
    pub enabled: Option<bool>,
    /// OIDC Issuer URL used for discovery (`/.well-known/openid-configuration`) and `iss` validation.
    pub issuer_url: Option<String>,
    /// Optional explicit JWKS URI override (skips OIDC discovery when set).
    pub jwks_uri: Option<String>,
    /// Expected `aud` claim values.
    pub audiences: Vec<String>,
    /// Require and validate the `aud` claim against `audiences`.
    pub validate_audience: bool,
    /// OAuth scopes required on every access token (matched against `scope` and `scp` claims).
    pub required_scopes: Vec<String>,
    /// Allowed JWT signature algorithms (asymmetric algorithms only by default).
    pub allowed_algorithms: Vec<String>,
    /// Dot-separated claim paths inspected for SolidFlow platform roles.
    pub role_claims: Vec<String>,
    /// Optional mapping from IdP role/group names to SolidFlow roles (`admin`, `creator`, `user`, `viewer`).
    pub role_map: HashMap<String, String>,
    /// Preferred claim name for username (fallbacks: `preferred_username`, `username`, `email`, `sub`).
    pub username_claim: String,
    /// Automatically create `user_profile:<sub>` on first valid OAuth call.
    pub auto_provision_users: bool,
    /// Fallback role for auto-provisioned users when JWT carries no matching role claim.
    pub default_role: String,
    /// JWKS cache TTL in seconds.
    pub jwks_cache_ttl_secs: u64,
    /// Minimum seconds between forced JWKS refreshes triggered by an unknown `kid`.
    pub jwks_min_refresh_interval_secs: u64,
    /// Clock skew leeway in seconds for `exp` / `nbf` validation.
    pub leeway_secs: u64,
    /// HTTP timeout in seconds for OIDC discovery & JWKS requests.
    pub http_timeout_secs: u64,
    /// Optional path to a PEM CA certificate bundle for self-hosted/internal IdPs.
    pub ca_cert_path: Option<String>,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            issuer_url: None,
            jwks_uri: None,
            audiences: Vec::new(),
            validate_audience: true,
            required_scopes: Vec::new(),
            allowed_algorithms: vec![
                "RS256".to_string(),
                "RS384".to_string(),
                "RS512".to_string(),
                "ES256".to_string(),
                "ES384".to_string(),
                "EdDSA".to_string(),
                "PS256".to_string(),
                "PS384".to_string(),
                "PS512".to_string(),
            ],
            role_claims: vec![
                "solidflow_role".to_string(),
                "roles".to_string(),
                "realm_access.roles".to_string(),
                "groups".to_string(),
            ],
            role_map: HashMap::new(),
            username_claim: "preferred_username".to_string(),
            auto_provision_users: true,
            default_role: "viewer".to_string(),
            jwks_cache_ttl_secs: 3600,
            jwks_min_refresh_interval_secs: 30,
            leeway_secs: 60,
            http_timeout_secs: 10,
            ca_cert_path: None,
        }
    }
}

impl OAuthConfig {
    /// Returns whether OAuth authentication should be enforced on the gRPC server.
    pub fn is_active(&self) -> bool {
        match self.enabled {
            Some(true) => true,
            Some(false) => false,
            None => {
                self.issuer_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || self
                        .jwks_uri
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
            }
        }
    }

    /// Parses `allowed_algorithms` into `jsonwebtoken::Algorithm` values.
    pub fn parse_allowed_algorithms(&self) -> Result<Vec<Algorithm>, AppError> {
        if self.allowed_algorithms.is_empty() {
            return Err(AppError::InvalidArgument(
                "oauth.allowed_algorithms cannot be empty".to_string(),
            ));
        }

        let mut parsed = Vec::with_capacity(self.allowed_algorithms.len());
        for raw in &self.allowed_algorithms {
            let alg = parse_jwt_algorithm(raw)?;
            if !parsed.contains(&alg) {
                parsed.push(alg);
            }
        }
        Ok(parsed)
    }

    /// Parses `default_role` into a `PlatformRole`.
    pub fn parse_default_role(&self) -> Result<PlatformRole, AppError> {
        PlatformRole::from_str_loose(&self.default_role).ok_or_else(|| {
            AppError::InvalidArgument(format!(
                "Invalid oauth.default_role '{}': expected one of admin, creator, user, viewer",
                self.default_role
            ))
        })
    }

    /// Validates OAuth configuration values and fails fast on insecure or incomplete settings.
    pub fn validate(&self) -> Result<(), AppError> {
        let issuer = self
            .issuer_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let jwks = self
            .jwks_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if issuer.is_none() && jwks.is_none() {
            return Err(AppError::InvalidArgument(
                "OAuth is enabled, but neither oauth.issuer_url nor oauth.jwks_uri is configured"
                    .to_string(),
            ));
        }

        if let Some(url) = issuer {
            validate_http_url("oauth.issuer_url", url)?;
        }
        if let Some(url) = jwks {
            validate_http_url("oauth.jwks_uri", url)?;
        }

        if self.validate_audience && self.audiences.iter().all(|a| a.trim().is_empty()) {
            return Err(AppError::InvalidArgument(
                "oauth.validate_audience is true, but oauth.audiences is empty; configure OAUTH_AUDIENCES / --oauth-audience or explicitly disable via OAUTH_VALIDATE_AUDIENCE=false / --oauth-skip-audience-validation"
                    .to_string(),
            ));
        }

        let _ = self.parse_allowed_algorithms()?;
        let _ = self.parse_default_role()?;

        for (external_role, mapped_role) in &self.role_map {
            if PlatformRole::from_str_loose(mapped_role).is_none() {
                return Err(AppError::InvalidArgument(format!(
                    "Invalid mapped role '{mapped_role}' for oauth.role_map['{external_role}']: expected admin, creator, user, or viewer"
                )));
            }
        }

        if self.http_timeout_secs == 0 {
            return Err(AppError::InvalidArgument(
                "oauth.http_timeout_secs must be greater than 0".to_string(),
            ));
        }

        if let Some(path) = self
            .ca_cert_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            std::fs::metadata(path).map_err(|e| {
                AppError::InvalidArgument(format!("Invalid oauth.ca_cert_path '{path}': {e}"))
            })?;
        }

        Ok(())
    }
}

fn validate_http_url(field: &str, url: &str) -> Result<(), AppError> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(AppError::InvalidArgument(format!(
            "{field} must start with http:// or https:// (got '{url}')"
        )));
    }
    Ok(())
}

fn parse_jwt_algorithm(raw: &str) -> Result<Algorithm, AppError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "HS256" => Ok(Algorithm::HS256),
        "HS384" => Ok(Algorithm::HS384),
        "HS512" => Ok(Algorithm::HS512),
        "ES256" => Ok(Algorithm::ES256),
        "ES384" => Ok(Algorithm::ES384),
        "RS256" => Ok(Algorithm::RS256),
        "RS384" => Ok(Algorithm::RS384),
        "RS512" => Ok(Algorithm::RS512),
        "PS256" => Ok(Algorithm::PS256),
        "PS384" => Ok(Algorithm::PS384),
        "PS512" => Ok(Algorithm::PS512),
        "EDDSA" => Ok(Algorithm::EdDSA),
        _ => Err(AppError::InvalidArgument(format!(
            "Unsupported JWT algorithm '{raw}' in oauth.allowed_algorithms"
        ))),
    }
}

fn parse_env_bool(name: &str, raw: &str) -> Result<bool, ConfigError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::Message(format!(
            "Invalid boolean value '{raw}' for environment variable {name}"
        ))),
    }
}

fn parse_env_u64(name: &str, raw: &str) -> Result<u64, ConfigError> {
    raw.trim().parse::<u64>().map_err(|e| {
        ConfigError::Message(format!(
            "Invalid unsigned integer '{raw}' for environment variable {name}: {e}"
        ))
    })
}

fn parse_env_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

impl AppConfig {
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from_dir(Path::new("config"))
    }

    pub fn load_from_dir(config_dir: &Path) -> Result<Self, ConfigError> {
        let default_file = config_dir.join("default");
        let local_file = config_dir.join("local");

        let mut builder = Config::builder()
            .set_default("server.listen_addr", "0.0.0.0:50051")?
            .set_default("surrealdb.endpoint", "wss://app.ux-ti.com/rpc")?
            .set_default("surrealdb.namespace", "solidflow")?
            .set_default("surrealdb.database", "main")?
            .set_default("surrealdb.username", "solid")?
            .set_default("surrealdb.password", "sol1d")?
            .add_source(File::from(default_file).required(false))
            .add_source(File::from(local_file).required(false));

        if let Ok(custom_path) = std::env::var("SOLID_API_CONFIG_PATH") {
            builder = builder.add_source(File::with_name(&custom_path).required(true));
        }

        // Read direct SURREALDB_* environment variables if present
        if let Ok(url) = std::env::var("SURREALDB_URL") {
            builder = builder.set_override("surrealdb.endpoint", url)?;
        }
        if let Ok(ns) = std::env::var("SURREALDB_NS") {
            builder = builder.set_override("surrealdb.namespace", ns)?;
        }
        if let Ok(db) = std::env::var("SURREALDB_DB") {
            builder = builder.set_override("surrealdb.database", db)?;
        }
        if let Ok(user) = std::env::var("SURREALDB_USER") {
            builder = builder.set_override("surrealdb.username", user)?;
        }
        if let Ok(pass) = std::env::var("SURREALDB_PASS") {
            builder = builder.set_override("surrealdb.password", pass)?;
        }
        if let Ok(level) = std::env::var("SURREALDB_AUTH_LEVEL") {
            builder = builder.set_override("surrealdb.auth_level", level)?;
        }

        // Read direct OAUTH_* environment variables if present
        if let Ok(enabled) = std::env::var("OAUTH_ENABLED")
            && !enabled.trim().is_empty()
        {
            builder = builder
                .set_override("oauth.enabled", parse_env_bool("OAUTH_ENABLED", &enabled)?)?;
        }
        if let Ok(issuer) = std::env::var("OAUTH_ISSUER_URL") {
            builder = builder.set_override("oauth.issuer_url", issuer)?;
        }
        if let Ok(jwks) = std::env::var("OAUTH_JWKS_URI") {
            builder = builder.set_override("oauth.jwks_uri", jwks)?;
        }
        if let Ok(audiences) = std::env::var("OAUTH_AUDIENCES") {
            builder = builder.set_override("oauth.audiences", parse_env_list(&audiences))?;
        }
        if let Ok(validate_aud) = std::env::var("OAUTH_VALIDATE_AUDIENCE") {
            builder = builder.set_override(
                "oauth.validate_audience",
                parse_env_bool("OAUTH_VALIDATE_AUDIENCE", &validate_aud)?,
            )?;
        }
        if let Ok(scopes) = std::env::var("OAUTH_REQUIRED_SCOPES") {
            builder = builder.set_override("oauth.required_scopes", parse_env_list(&scopes))?;
        }
        if let Ok(algs) = std::env::var("OAUTH_ALLOWED_ALGORITHMS") {
            builder = builder.set_override("oauth.allowed_algorithms", parse_env_list(&algs))?;
        }
        if let Ok(claims) = std::env::var("OAUTH_ROLE_CLAIMS") {
            builder = builder.set_override("oauth.role_claims", parse_env_list(&claims))?;
        }
        if let Ok(claim) = std::env::var("OAUTH_USERNAME_CLAIM") {
            builder = builder.set_override("oauth.username_claim", claim)?;
        }
        if let Ok(auto_prov) = std::env::var("OAUTH_AUTO_PROVISION_USERS") {
            builder = builder.set_override(
                "oauth.auto_provision_users",
                parse_env_bool("OAUTH_AUTO_PROVISION_USERS", &auto_prov)?,
            )?;
        }
        if let Ok(role) = std::env::var("OAUTH_DEFAULT_ROLE") {
            builder = builder.set_override("oauth.default_role", role)?;
        }
        if let Ok(ttl) = std::env::var("OAUTH_JWKS_CACHE_TTL_SECS") {
            builder = builder.set_override(
                "oauth.jwks_cache_ttl_secs",
                parse_env_u64("OAUTH_JWKS_CACHE_TTL_SECS", &ttl)?,
            )?;
        }
        if let Ok(interval) = std::env::var("OAUTH_JWKS_MIN_REFRESH_INTERVAL_SECS") {
            builder = builder.set_override(
                "oauth.jwks_min_refresh_interval_secs",
                parse_env_u64("OAUTH_JWKS_MIN_REFRESH_INTERVAL_SECS", &interval)?,
            )?;
        }
        if let Ok(leeway) = std::env::var("OAUTH_LEEWAY_SECS") {
            builder = builder.set_override(
                "oauth.leeway_secs",
                parse_env_u64("OAUTH_LEEWAY_SECS", &leeway)?,
            )?;
        }
        if let Ok(timeout) = std::env::var("OAUTH_HTTP_TIMEOUT_SECS") {
            builder = builder.set_override(
                "oauth.http_timeout_secs",
                parse_env_u64("OAUTH_HTTP_TIMEOUT_SECS", &timeout)?,
            )?;
        }
        if let Ok(ca_path) = std::env::var("OAUTH_CA_CERT_PATH") {
            builder = builder.set_override("oauth.ca_cert_path", ca_path)?;
        }

        // Server port override
        if let Ok(grpc_port) = std::env::var("GRPC_PORT") {
            builder = builder.set_override("server.listen_addr", format!("0.0.0.0:{grpc_port}"))?;
        }

        // Allow SOLID_API__* env overrides (e.g. SOLID_API_SERVER__LISTEN_ADDR)
        builder = builder.add_source(
            Environment::with_prefix("SOLID_API")
                .prefix_separator("_")
                .separator("__")
                .try_parsing(true),
        );

        builder.build()?.try_deserialize()
    }
}
