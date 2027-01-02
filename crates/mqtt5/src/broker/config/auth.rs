use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub allow_anonymous: bool,
    pub password_file: Option<PathBuf>,
    pub acl_file: Option<PathBuf>,
    pub auth_method: AuthMethod,
    pub auth_data: Option<Vec<u8>>,
    pub scram_file: Option<PathBuf>,
    pub jwt_config: Option<JwtConfig>,
    pub federated_jwt_config: Option<FederatedJwtConfig>,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub max_attempts: u32,
    pub window_secs: u64,
    pub lockout_secs: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: 5,
            window_secs: 60,
            lockout_secs: 300,
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            allow_anonymous: true,
            password_file: None,
            acl_file: None,
            auth_method: AuthMethod::None,
            auth_data: None,
            scram_file: None,
            jwt_config: None,
            federated_jwt_config: None,
            rate_limit: RateLimitConfig::default(),
        }
    }
}

impl AuthConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_password_file(mut self, path: PathBuf) -> Self {
        self.password_file = Some(path);
        self.auth_method = AuthMethod::Password;
        self
    }

    #[must_use]
    pub fn with_scram_file(mut self, path: PathBuf) -> Self {
        self.scram_file = Some(path);
        self.auth_method = AuthMethod::ScramSha256;
        self
    }

    #[must_use]
    pub fn with_jwt(mut self, config: JwtConfig) -> Self {
        self.jwt_config = Some(config);
        self.auth_method = AuthMethod::Jwt;
        self
    }

    #[must_use]
    pub fn with_federated_jwt(mut self, config: FederatedJwtConfig) -> Self {
        self.federated_jwt_config = Some(config);
        self.auth_method = AuthMethod::JwtFederated;
        self
    }

    #[must_use]
    pub fn with_acl_file(mut self, path: PathBuf) -> Self {
        self.acl_file = Some(path);
        self
    }

    #[must_use]
    pub fn with_allow_anonymous(mut self, allow: bool) -> Self {
        self.allow_anonymous = allow;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMethod {
    None,
    Password,
    ScramSha256,
    Jwt,
    JwtFederated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JwtAlgorithm {
    HS256,
    RS256,
    ES256,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtConfig {
    pub algorithm: JwtAlgorithm,
    pub secret_or_key_file: PathBuf,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub clock_skew_secs: u64,
}

impl Default for JwtConfig {
    fn default() -> Self {
        Self {
            algorithm: JwtAlgorithm::HS256,
            secret_or_key_file: PathBuf::new(),
            issuer: None,
            audience: None,
            clock_skew_secs: 60,
        }
    }
}

impl JwtConfig {
    #[must_use]
    pub fn new(algorithm: JwtAlgorithm, secret_or_key_file: PathBuf) -> Self {
        Self {
            algorithm,
            secret_or_key_file,
            issuer: None,
            audience: None,
            clock_skew_secs: 60,
        }
    }

    #[must_use]
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = Some(issuer.into());
        self
    }

    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    #[must_use]
    pub fn with_clock_skew(mut self, seconds: u64) -> Self {
        self.clock_skew_secs = seconds;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JwtKeySource {
    StaticFile {
        algorithm: JwtAlgorithm,
        path: PathBuf,
    },
    Jwks {
        uri: String,
        fallback_key_file: PathBuf,
        #[serde(default = "default_refresh_interval")]
        refresh_interval_secs: u64,
        #[serde(default = "default_cache_ttl")]
        cache_ttl_secs: u64,
    },
}

/// Minimum allowed JWKS refresh interval in seconds.
pub const MIN_JWKS_INTERVAL_SECS: u64 = 1;

/// Maximum allowed JWKS refresh interval and cache lifetime in seconds (365 days).
pub const MAX_JWKS_INTERVAL_SECS: u64 = 365 * 24 * 60 * 60;

fn default_refresh_interval() -> u64 {
    3600
}

fn default_cache_ttl() -> u64 {
    86400
}

impl JwtKeySource {
    /// Validates the key source configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if a JWKS refresh interval or cache lifetime is out of range.
    pub fn validate(&self) -> crate::error::Result<()> {
        if let Self::Jwks {
            refresh_interval_secs,
            cache_ttl_secs,
            ..
        } = self
        {
            let min = MIN_JWKS_INTERVAL_SECS;
            let max = MAX_JWKS_INTERVAL_SECS;
            if !(min..=max).contains(refresh_interval_secs) {
                return Err(crate::error::MqttError::Configuration(format!(
                    "JWKS refresh_interval_secs must be in {min}..={max} seconds, got {refresh_interval_secs}"
                )));
            }
            if *cache_ttl_secs > max {
                return Err(crate::error::MqttError::Configuration(format!(
                    "JWKS cache_ttl_secs must be at most {max} seconds, got {cache_ttl_secs}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtIssuerConfig {
    pub name: String,
    pub issuer: String,
    pub key_source: JwtKeySource,
    pub audience: Option<String>,
    #[serde(default = "default_clock_skew")]
    pub clock_skew_secs: u64,
    #[serde(default)]
    pub auth_mode: FederatedAuthMode,
    #[serde(default)]
    pub role_mappings: Vec<JwtRoleMapping>,
    #[serde(default)]
    pub default_roles: Vec<String>,
    #[serde(default)]
    pub trusted_role_claims: Vec<String>,
    /// Has no effect: each connection has the federated roles of its own token, for as long as
    /// it lasts. Accepted so that configurations that set it still load.
    #[serde(default = "default_session_scoped_roles")]
    pub session_scoped_roles: bool,
    #[serde(default)]
    pub issuer_prefix: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    #[deprecated(note = "Use auth_mode instead")]
    pub role_merge_mode: RoleMergeMode,
}

fn default_clock_skew() -> u64 {
    60
}

fn default_session_scoped_roles() -> bool {
    true
}

fn default_enabled() -> bool {
    true
}

impl JwtIssuerConfig {
    #[must_use]
    #[allow(deprecated)]
    pub fn new(
        name: impl Into<String>,
        issuer: impl Into<String>,
        key_source: JwtKeySource,
    ) -> Self {
        Self {
            name: name.into(),
            issuer: issuer.into(),
            key_source,
            audience: None,
            clock_skew_secs: 60,
            auth_mode: FederatedAuthMode::default(),
            role_mappings: Vec::new(),
            default_roles: Vec::new(),
            trusted_role_claims: Vec::new(),
            session_scoped_roles: true,
            issuer_prefix: None,
            enabled: true,
            role_merge_mode: RoleMergeMode::default(),
        }
    }

    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    #[must_use]
    pub fn with_auth_mode(mut self, mode: FederatedAuthMode) -> Self {
        self.auth_mode = mode;
        self
    }

    #[must_use]
    pub fn with_role_mapping(mut self, mapping: JwtRoleMapping) -> Self {
        self.role_mappings.push(mapping);
        self
    }

    #[must_use]
    pub fn with_default_roles(mut self, roles: Vec<String>) -> Self {
        self.default_roles = roles;
        self
    }

    #[must_use]
    pub fn with_trusted_role_claims(mut self, claims: Vec<String>) -> Self {
        self.trusted_role_claims = claims;
        self
    }

    /// Has no effect; see `session_scoped_roles`.
    #[must_use]
    pub fn with_session_scoped_roles(mut self, session_scoped: bool) -> Self {
        self.session_scoped_roles = session_scoped;
        self
    }

    #[must_use]
    pub fn with_issuer_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.issuer_prefix = Some(prefix.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RoleMergeMode {
    #[default]
    Merge,
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FederatedAuthMode {
    #[default]
    IdentityOnly,
    ClaimBinding,
    TrustedRoles,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtRoleMapping {
    pub claim_path: String,
    pub pattern: ClaimPattern,
    pub assign_roles: Vec<String>,
}

impl JwtRoleMapping {
    #[must_use]
    pub fn new(claim_path: impl Into<String>, pattern: ClaimPattern, roles: Vec<String>) -> Self {
        Self {
            claim_path: claim_path.into(),
            pattern,
            assign_roles: roles,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ClaimPattern {
    Equals(String),
    Contains(String),
    EndsWith(String),
    StartsWith(String),
    Regex(CompiledRegex),
    Any,
}

#[derive(Clone)]
pub struct CompiledRegex {
    pub source: String,
    pub compiled: regex::Regex,
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CompiledRegex").field(&self.source).finish()
    }
}

impl Serialize for ClaimPattern {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        enum Raw {
            Equals(String),
            Contains(String),
            EndsWith(String),
            StartsWith(String),
            Regex(String),
            Any,
        }
        let raw = match self {
            Self::Equals(s) => Raw::Equals(s.clone()),
            Self::Contains(s) => Raw::Contains(s.clone()),
            Self::EndsWith(s) => Raw::EndsWith(s.clone()),
            Self::StartsWith(s) => Raw::StartsWith(s.clone()),
            Self::Regex(r) => Raw::Regex(r.source.clone()),
            Self::Any => Raw::Any,
        };
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ClaimPattern {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        enum Raw {
            Equals(String),
            Contains(String),
            EndsWith(String),
            StartsWith(String),
            Regex(String),
            Any,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(match raw {
            Raw::Equals(s) => Self::Equals(s),
            Raw::Contains(s) => Self::Contains(s),
            Raw::EndsWith(s) => Self::EndsWith(s),
            Raw::StartsWith(s) => Self::StartsWith(s),
            Raw::Regex(pattern) => {
                let compiled = regex::Regex::new(&pattern).map_err(serde::de::Error::custom)?;
                Self::Regex(CompiledRegex {
                    source: pattern,
                    compiled,
                })
            }
            Raw::Any => Self::Any,
        })
    }
}

impl ClaimPattern {
    #[must_use]
    pub fn matches(&self, value: &str) -> bool {
        match self {
            Self::Equals(s) => value == s,
            Self::Contains(s) => value.contains(s),
            Self::EndsWith(s) => value.ends_with(s),
            Self::StartsWith(s) => value.starts_with(s),
            Self::Regex(r) => r.compiled.is_match(value),
            Self::Any => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FederatedJwtConfig {
    pub issuers: Vec<JwtIssuerConfig>,
    #[serde(default = "default_clock_skew")]
    pub clock_skew_secs: u64,
}

impl FederatedJwtConfig {
    /// Validates the key source configuration of every enabled issuer.
    ///
    /// Disabled issuers are skipped, as the federated provider skips them.
    ///
    /// # Errors
    ///
    /// Returns an error if an enabled issuer has an out-of-range JWKS refresh interval or cache
    /// lifetime.
    pub fn validate(&self) -> crate::error::Result<()> {
        for issuer in self.issuers.iter().filter(|issuer| issuer.enabled) {
            issuer.key_source.validate().map_err(|error| match error {
                crate::error::MqttError::Configuration(reason) => {
                    crate::error::MqttError::Configuration(format!(
                        "issuer '{}': {reason}",
                        issuer.name
                    ))
                }
                other => other,
            })?;
        }
        Ok(())
    }
}
