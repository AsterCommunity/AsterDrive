//! 配置子模块：`schema`。

use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroU64};

use aster_forge_cache::{CacheConfig, RedisEvictionPolicy};
use aster_forge_config::system::ConfigReadError;
use aster_forge_config::system::ConfigSyncConfig;
use aster_forge_config::{ConfigCoreError, ValidatableConfig};
use aster_forge_crypto::{MasterKey, SecretContext, SecretSealer};
use aster_forge_logging::LoggingConfig;
use aster_forge_metrics::ObservabilityConfig;
use aster_forge_utils::net::TrustedProxies;

/// Root static configuration (config.toml).
///
/// Unknown fields are rejected so typos fail at startup instead of being
/// silently ignored.
#[derive(Debug, Deserialize, Serialize, Clone, Default, aster_forge_config::ValidateConfig)]
#[validate_config(cross_section = Config::cross_section)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Per-process task consumer shutdown budgets.
    #[serde(default)]
    pub worker: crate::config::worker::WorkerConfig,
    /// Metrics/tracing exporter settings, with uncompiled exporters stripped.
    #[serde(
        default,
        deserialize_with = "crate::config::metrics::deserialize_observability"
    )]
    pub observability: ObservabilityConfig,
    /// Deployment topology (single vs. cluster) and internal proxy settings.
    #[serde(default)]
    pub deployment: crate::config::deployment::DeploymentConfig,
    /// HTTP listener, temp dirs, and node start role.
    #[serde(default)]
    pub server: ServerConfig,
    /// Database connection URL and pool settings, validated by Forge.
    #[serde(default)]
    pub database: aster_forge_db::DatabaseConfigInput,
    /// Static auth secrets and password hashing concurrency.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Cache backend configuration.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Cross-node runtime config synchronization.
    #[serde(default)]
    pub config_sync: ConfigSyncConfig,
    /// Logging sinks and levels.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// WebDAV endpoint limits.
    #[serde(default)]
    pub webdav: WebDavConfig,
    /// Trusted proxy networks for real-client-IP resolution.
    #[serde(default)]
    pub network_trust: NetworkTrustConfig,
    /// Per-tier rate limiting thresholds.
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    /// Frontend serving overrides for custom frontend replacements.
    #[serde(default)]
    pub frontend: crate::config::frontend::FrontendConfig,
}

impl Config {
    /// The database configuration to connect with: `[database]`, with the instance's default
    /// SQLite file when it names no URL, validated by Forge.
    ///
    /// # Errors
    /// Returns the [`aster_forge_db::DbConfigProblem`] Forge refuses the section with.
    pub fn database_config(
        &self,
    ) -> std::result::Result<aster_forge_db::DatabaseConfig, aster_forge_db::DbConfigProblem> {
        self.database
            .clone()
            .resolve(crate::config::paths::DEFAULT_SQLITE_DATABASE_URL)
    }
}

impl Config {
    /// Cross-section rules only: the derived `ValidateConfig` runs every section's
    /// `ValidatableConfig` first.
    fn cross_section(&self) -> aster_forge_config::Result<()> {
        let issues = crate::config::deployment::static_issues(self, None);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigCoreError::invalid_section(
                "deployment",
                crate::config::deployment::DeploymentIssues {
                    profile: self.deployment.profile.as_str(),
                    issues,
                },
            ))
        }
    }
}

/// HTTP server and node-local path configuration (`[server]`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerConfig {
    /// Bind address of the HTTP listener.
    #[serde(default = "ServerConfig::default_host")]
    pub host: String,
    /// Port of the HTTP listener.
    #[serde(default = "ServerConfig::default_port")]
    pub port: u16,
    /// 0 = num_cpus
    #[serde(default)]
    pub workers: usize,
    /// Scratch directory for transient files; relative paths resolve against
    /// the config file's directory.
    #[serde(default = "ServerConfig::default_temp_dir")]
    pub temp_dir: String,
    /// Staging directory for in-flight uploads; relative paths resolve like
    /// [`ServerConfig::temp_dir`].
    #[serde(default = "ServerConfig::default_upload_temp_dir")]
    pub upload_temp_dir: String,
    /// Bytes kept free on the upload staging filesystem after each physical reservation.
    #[serde(default = "ServerConfig::default_upload_temp_min_free_bytes")]
    pub upload_temp_min_free_bytes: u64,
    /// Follower-node settings; only read when `start_mode` is `follower`.
    #[serde(default)]
    pub follower: ServerFollowerConfig,
    /// 节点静态启动角色。改动后需要重启进程。
    #[serde(default)]
    pub start_mode: crate::config::node_mode::NodeRuntimeMode,
}

/// Follower-node configuration (`[server.follower]`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerFollowerConfig {
    /// Maximum age of successful master communication before readiness fails.
    #[serde(
        default = "ServerFollowerConfig::default_master_readiness_timeout_secs",
        deserialize_with = "ServerFollowerConfig::deserialize_master_readiness_timeout_secs"
    )]
    pub master_readiness_timeout_secs: NonZeroU64,
    /// follower 受 primary 托管的 local remote storage target 根目录。
    /// primary 下发的本地落点只能在这个根目录下使用相对路径。
    #[serde(
        default = "ServerFollowerConfig::default_remote_storage_target_local_root",
        alias = "managed_ingress_local_root"
    )]
    pub remote_storage_target_local_root: String,
}

impl Default for ServerFollowerConfig {
    fn default() -> Self {
        Self {
            master_readiness_timeout_secs: Self::default_master_readiness_timeout_secs(),
            remote_storage_target_local_root: Self::default_remote_storage_target_local_root(),
        }
    }
}

impl ServerFollowerConfig {
    fn default_master_readiness_timeout_secs() -> NonZeroU64 {
        nonzero_u64_or_min(90)
    }

    fn deserialize_master_readiness_timeout_secs<'de, D>(
        deserializer: D,
    ) -> Result<NonZeroU64, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = NonZeroU64::deserialize(deserializer)?;
        let minimum = super::node_mode::FOLLOWER_MASTER_READINESS_MIN_SECS;
        if value.get() <= minimum {
            return Err(serde::de::Error::custom(format!(
                "master_readiness_timeout_secs must be greater than {minimum} seconds (reconcile interval plus control-plane timeout)"
            )));
        }
        Ok(value)
    }

    fn default_remote_storage_target_local_root() -> String {
        "remote-storage-targets".to_string()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: Self::default_host(),
            port: Self::default_port(),
            workers: 0,
            temp_dir: Self::default_temp_dir(),
            upload_temp_dir: Self::default_upload_temp_dir(),
            upload_temp_min_free_bytes: Self::default_upload_temp_min_free_bytes(),
            follower: ServerFollowerConfig::default(),
            start_mode: crate::config::node_mode::NodeRuntimeMode::Primary,
        }
    }
}

impl ServerConfig {
    fn default_host() -> String {
        "127.0.0.1".to_string()
    }

    fn default_port() -> u16 {
        3000
    }

    fn default_temp_dir() -> String {
        crate::config::paths::DEFAULT_CONFIG_TEMP_DIR.to_string()
    }

    fn default_upload_temp_dir() -> String {
        crate::config::paths::DEFAULT_CONFIG_UPLOAD_TEMP_DIR.to_string()
    }

    fn default_upload_temp_min_free_bytes() -> u64 {
        256 * 1024 * 1024
    }
}

/// Which configured envelope master key an envelope is sealed or opened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterKeySetting {
    /// The MFA master key (`auth.mfa_secret_key`).
    Master,
    /// The storage-credential master key (`auth.storage_credential_secret_key`).
    StorageCredential,
}

impl MasterKeySetting {
    /// The `config.toml` key this setting names.
    pub const fn config_key(self) -> &'static str {
        match self {
            Self::Master => "auth.mfa_secret_key",
            Self::StorageCredential => "auth.storage_credential_secret_key",
        }
    }

    /// The Forge envelope context bound to this setting's master key. A persistence contract:
    /// changing it makes existing envelopes unreadable.
    pub const fn secret_context(self) -> SecretContext {
        match self {
            Self::Master => SecretContext::new("asterdrive:mfa-secret:v1"),
            Self::StorageCredential => SecretContext::new("asterdrive:storage-credential-token:v1"),
        }
    }
}

/// Static auth secrets (`[auth]`).
///
/// Generated values are backfilled into the config file on first start and
/// must never leave the process: they do not appear in logs, errors, or debug
/// output.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(from = "AuthConfigFields", into = "AuthConfigFields")]
pub struct AuthConfig {
    /// HS256 signing key for session JWTs; at least 32 bytes.
    pub jwt_secret: String,
    /// Signing key for public share cookies.
    pub share_cookie_secret: String,
    /// Signing key for signed direct-download links.
    pub direct_link_secret: String,
    /// Key protecting MFA secret material; validated by Forge's [`MasterKey`] when the
    /// configuration is loaded.
    mfa_secret_key: MasterKey,
    /// Key encrypting storage driver credentials at rest; validated by Forge's [`MasterKey`] when
    /// the configuration is loaded.
    storage_credential_secret_key: MasterKey,
    /// Cache-authentication secret for WebDAV sessions.
    pub webdav_auth_cache_secret: String,
    /// Upper bound on concurrent Argon2 verifications.
    pub password_hash_max_concurrency: usize,
    /// 首次初始化 system_config 时，是否把 auth_cookie_secure 设为 false；默认允许 HTTP 首启。
    pub bootstrap_insecure_cookies: bool,
    /// The MFA master key earlier releases used, kept only while legacy MFA envelopes are resealed
    /// by the startup step.
    // TODO(v1.0.0): remove the legacy MFA envelope migration and this key.
    pub legacy_mfa_secret_key: Option<String>,
    /// The MFA envelope sealer, built once from `mfa_secret_key`.
    mfa_sealer: SecretSealer,
    /// The storage-credential envelope sealer, built once from `storage_credential_secret_key`.
    storage_credential_sealer: SecretSealer,
}

/// Serialized form of [`AuthConfig`]: keys are validated as Forge [`MasterKey`]s, derived sealers
/// are rebuilt once on load, and the TOML field names stay unchanged.
#[derive(Serialize, Deserialize)]
struct AuthConfigFields {
    #[serde(default = "AuthConfig::default_jwt_secret")]
    jwt_secret: String,
    #[serde(default = "AuthConfig::default_share_cookie_secret")]
    share_cookie_secret: String,
    #[serde(default = "AuthConfig::default_direct_link_secret")]
    direct_link_secret: String,
    mfa_secret_key: MasterKey,
    storage_credential_secret_key: MasterKey,
    webdav_auth_cache_secret: String,
    #[serde(default = "AuthConfig::default_password_hash_max_concurrency")]
    password_hash_max_concurrency: usize,
    #[serde(default = "AuthConfig::default_bootstrap_insecure_cookies")]
    bootstrap_insecure_cookies: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_mfa_secret_key: Option<String>,
}

impl From<AuthConfigFields> for AuthConfig {
    fn from(fields: AuthConfigFields) -> Self {
        let AuthConfigFields {
            jwt_secret,
            share_cookie_secret,
            direct_link_secret,
            mfa_secret_key,
            storage_credential_secret_key,
            webdav_auth_cache_secret,
            password_hash_max_concurrency,
            bootstrap_insecure_cookies,
            legacy_mfa_secret_key,
        } = fields;
        let mfa_sealer = SecretSealer::new(
            MasterKeySetting::Master.secret_context(),
            mfa_secret_key.clone(),
        );
        let storage_credential_sealer = SecretSealer::new(
            MasterKeySetting::StorageCredential.secret_context(),
            storage_credential_secret_key.clone(),
        );
        Self {
            jwt_secret,
            share_cookie_secret,
            direct_link_secret,
            mfa_secret_key,
            storage_credential_secret_key,
            webdav_auth_cache_secret,
            password_hash_max_concurrency,
            bootstrap_insecure_cookies,
            legacy_mfa_secret_key,
            mfa_sealer,
            storage_credential_sealer,
        }
    }
}

impl From<AuthConfig> for AuthConfigFields {
    fn from(auth: AuthConfig) -> Self {
        Self {
            jwt_secret: auth.jwt_secret,
            share_cookie_secret: auth.share_cookie_secret,
            direct_link_secret: auth.direct_link_secret,
            mfa_secret_key: auth.mfa_secret_key,
            storage_credential_secret_key: auth.storage_credential_secret_key,
            webdav_auth_cache_secret: auth.webdav_auth_cache_secret,
            password_hash_max_concurrency: auth.password_hash_max_concurrency,
            bootstrap_insecure_cookies: auth.bootstrap_insecure_cookies,
            legacy_mfa_secret_key: auth.legacy_mfa_secret_key,
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        AuthConfigFields {
            jwt_secret: Self::default_jwt_secret(),
            share_cookie_secret: Self::default_share_cookie_secret(),
            direct_link_secret: Self::default_direct_link_secret(),
            mfa_secret_key: MasterKey::generate(),
            storage_credential_secret_key: MasterKey::generate(),
            webdav_auth_cache_secret: Self::default_webdav_auth_cache_secret(),
            password_hash_max_concurrency: Self::default_password_hash_max_concurrency(),
            bootstrap_insecure_cookies: Self::default_bootstrap_insecure_cookies(),
            legacy_mfa_secret_key: None,
        }
        .into()
    }
}

impl AuthConfig {
    pub(crate) fn validate(&self) -> crate::errors::Result<()> {
        const HS256_MINIMUM_KEY_BYTES: usize = 32;
        let minimum = HS256_MINIMUM_KEY_BYTES;
        let actual = self.jwt_secret.len();
        if actual < minimum {
            return Err(crate::errors::AsterError::config_error(format!(
                "auth.jwt_secret must be at least {minimum} bytes for HS256 (got {actual} bytes)"
            )));
        }
        Ok(())
    }

    /// The configured envelope key for `setting`: the one read path of the two configured master
    /// keys.
    pub fn envelope_master_key(&self, setting: MasterKeySetting) -> &MasterKey {
        match setting {
            MasterKeySetting::Master => &self.mfa_secret_key,
            MasterKeySetting::StorageCredential => &self.storage_credential_secret_key,
        }
    }

    /// The envelope sealer for `setting`, built once when the configuration is loaded.
    pub fn envelope_sealer(&self, setting: MasterKeySetting) -> &SecretSealer {
        match setting {
            MasterKeySetting::Master => &self.mfa_sealer,
            MasterKeySetting::StorageCredential => &self.storage_credential_sealer,
        }
    }

    /// Replaces one envelope key in a test configuration. Release builds take the keys only from
    /// configuration, so the fields stay private outside tests.
    #[cfg(any(test, debug_assertions))]
    pub fn set_envelope_key(&mut self, setting: MasterKeySetting, key: MasterKey) {
        match setting {
            MasterKeySetting::Master => {
                self.mfa_sealer = SecretSealer::new(setting.secret_context(), key.clone());
                self.mfa_secret_key = key;
            }
            MasterKeySetting::StorageCredential => {
                self.storage_credential_sealer =
                    SecretSealer::new(setting.secret_context(), key.clone());
                self.storage_credential_secret_key = key;
            }
        }
    }

    pub(crate) fn random_hex_secret() -> String {
        use rand::RngExt;
        let mut rng = rand::rng();
        let bytes: [u8; 32] = rng.random();
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    pub(crate) fn default_jwt_secret() -> String {
        Self::random_hex_secret()
    }

    pub(crate) fn default_share_cookie_secret() -> String {
        Self::random_hex_secret()
    }

    pub(crate) fn default_direct_link_secret() -> String {
        Self::random_hex_secret()
    }

    pub(crate) fn default_mfa_secret_key() -> String {
        MasterKey::generate().expose_secret().to_owned()
    }

    pub(crate) fn default_storage_credential_secret_key() -> String {
        MasterKey::generate().expose_secret().to_owned()
    }

    pub(crate) fn default_webdav_auth_cache_secret() -> String {
        Self::random_hex_secret()
    }

    fn default_password_hash_max_concurrency() -> usize {
        aster_forge_auth::credentials::DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY.get::<usize>()
    }

    fn default_bootstrap_insecure_cookies() -> bool {
        true
    }
}

impl ValidatableConfig for ServerConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

impl ValidatableConfig for AuthConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        self.validate().map_err(|error| {
            ConfigCoreError::from(ConfigReadError::refused("auth.jwt_secret", error))
        })
    }
}

/// WebDAV 静态配置（config.toml）
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct WebDavConfig {
    /// 路由前缀，改了要重启
    #[serde(default = "WebDavConfig::default_prefix")]
    pub prefix: String,
    /// PUT 累计接收字节硬上限，包含 chunked / 未知长度请求；改动需要重启。
    #[serde(default = "WebDavConfig::default_payload_limit")]
    pub payload_limit: u64,
    /// XML 类 WebDAV 请求体上限，改了要重启。
    #[serde(default = "WebDavConfig::default_xml_payload_limit")]
    pub xml_payload_limit: u64,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            prefix: Self::default_prefix(),
            payload_limit: Self::default_payload_limit(),
            xml_payload_limit: Self::default_xml_payload_limit(),
        }
    }
}

impl WebDavConfig {
    fn default_prefix() -> String {
        "/webdav".to_string()
    }

    fn default_payload_limit() -> u64 {
        10_737_418_240 // 10 GB 硬上限
    }

    fn default_xml_payload_limit() -> u64 {
        1_048_576 // 1 MiB XML 请求体上限
    }
}

impl ValidatableConfig for WebDavConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

/// 网络信任配置（config.toml）
///
/// 这组受信代理信息会影响真实客户端 IP 的判定，供限流、认证审计等模块共用。
/// An invalid entry refuses the configuration at load through [`TrustedProxies`].
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct NetworkTrustConfig {
    /// 受信任的上游代理 IP 列表（CIDR 格式或单 IP）。
    #[serde(default)]
    pub trusted_proxies: TrustedProxies,
}

impl ValidatableConfig for NetworkTrustConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

/// `NetworkTrustConfig` 的解析产物：App 构建时转换一次，经 `app_data` 注入，
/// 请求侧按可信代理网络解析真实客户端 IP；来自不可信 peer 的
/// `X-Forwarded-For` 一律忽略，只记 TCP peer 地址。
#[derive(Clone)]
pub struct TrustedClientNetworks {
    proxies: TrustedProxies,
}

impl TrustedClientNetworks {
    /// Clones the validated trusted-proxy set from the static configuration.
    pub fn from_config(config: &NetworkTrustConfig) -> Self {
        Self {
            proxies: config.trusted_proxies.clone(),
        }
    }

    /// The validated trusted-proxy set.
    pub fn proxies(&self) -> &TrustedProxies {
        &self.proxies
    }

    /// 空列表 = 无反代或未配置：真实客户端就是 TCP peer。
    pub fn real_ip(&self, req: &actix_web::HttpRequest) -> Option<std::net::IpAddr> {
        let peer = req.peer_addr()?.ip();
        Some(
            self.proxies
                .client_address(
                    peer,
                    req.headers()
                        .get_all("x-forwarded-for")
                        .map(|value| value.to_str().ok()),
                )
                .ip(),
        )
    }
}

/// Rate limiting 配置
///
/// Each tier carries its own `enabled` switch; `auth` is on by default and the other three
/// tiers stay off. A configuration file that still sets the old global `[rate_limit] enabled`
/// key is translated once on read into the four tier switches.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(from = "RateLimitConfigInput", into = "RateLimitConfigInput")]
pub struct RateLimitConfig {
    /// What the shared limiter requires of a Redis cache's eviction setting.
    pub redis_eviction: RedisEvictionPolicy,
    /// Tier for authentication and password verification endpoints.
    pub auth: RateLimitTier,
    /// Tier for anonymous public share access.
    pub public: RateLimitTier,
    /// Tier for authenticated general read/write API traffic.
    pub api: RateLimitTier,
    /// Tier for expensive bulk or admin write operations.
    pub write: RateLimitTier,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            redis_eviction: RedisEvictionPolicy::default(),
            auth: Self::default_auth(),
            public: Self::default_public(),
            api: Self::default_api(),
            write: Self::default_write(),
        }
    }
}

impl RateLimitConfig {
    fn default_auth() -> RateLimitTier {
        RateLimitTier {
            enabled: true,
            seconds_per_request: nonzero_u64_or_min(2),
            burst_size: nonzero_u32_or_min(5),
        }
    }

    fn default_public() -> RateLimitTier {
        RateLimitTier {
            enabled: false,
            seconds_per_request: nonzero_u64_or_min(1),
            burst_size: nonzero_u32_or_min(30),
        }
    }

    fn default_api() -> RateLimitTier {
        RateLimitTier {
            enabled: false,
            seconds_per_request: nonzero_u64_or_min(1),
            burst_size: nonzero_u32_or_min(120),
        }
    }

    fn default_write() -> RateLimitTier {
        RateLimitTier {
            enabled: false,
            seconds_per_request: nonzero_u64_or_min(2),
            burst_size: nonzero_u32_or_min(10),
        }
    }

    /// Translates a configuration section still carrying the old global `enabled` key into the
    /// per-tier switches: `true` turns every tier without an explicit switch on, `false` turns
    /// them off, and one WARN names the keys to rewrite. The conversion runs once when the file
    /// is read; no other code reads the global key.
    fn from_input(input: RateLimitConfigInput) -> Self {
        let legacy = input.enabled;
        let translate = |tier: Option<RateLimitTierInput>, default: RateLimitTier| match tier {
            Some(tier) => RateLimitTier {
                enabled: tier.enabled.or(legacy).unwrap_or(default.enabled),
                seconds_per_request: tier.seconds_per_request,
                burst_size: tier.burst_size,
            },
            None => RateLimitTier {
                enabled: legacy.unwrap_or(default.enabled),
                ..default
            },
        };
        let config = Self {
            redis_eviction: input.redis_eviction,
            auth: translate(input.auth, Self::default_auth()),
            public: translate(input.public, Self::default_public()),
            api: translate(input.api, Self::default_api()),
            write: translate(input.write, Self::default_write()),
        };
        if let Some(enabled) = legacy {
            tracing::warn!(
                "[rate_limit] enabled = {enabled} is no longer a global switch; translated into \
                 the per-tier switches (rate_limit.auth.enabled, rate_limit.public.enabled, \
                 rate_limit.api.enabled, rate_limit.write.enabled); rewrite config.toml"
            );
        }
        config
    }
}

impl From<RateLimitConfigInput> for RateLimitConfig {
    fn from(input: RateLimitConfigInput) -> Self {
        Self::from_input(input)
    }
}

impl From<RateLimitConfig> for RateLimitConfigInput {
    fn from(config: RateLimitConfig) -> Self {
        let tier = |tier: RateLimitTier| {
            Some(RateLimitTierInput {
                enabled: Some(tier.enabled),
                seconds_per_request: tier.seconds_per_request,
                burst_size: tier.burst_size,
            })
        };
        Self {
            enabled: None,
            redis_eviction: config.redis_eviction,
            auth: tier(config.auth),
            public: tier(config.public),
            api: tier(config.api),
            write: tier(config.write),
        }
    }
}

/// The wire shape of `[rate_limit]`: the per-tier switches plus the removed global `enabled`
/// key, which [`RateLimitConfig::from_input`] consumes so released configuration files load.
#[derive(Debug, Deserialize, Serialize, Clone)]
struct RateLimitConfigInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default)]
    redis_eviction: RedisEvictionPolicy,
    #[serde(default)]
    auth: Option<RateLimitTierInput>,
    #[serde(default)]
    public: Option<RateLimitTierInput>,
    #[serde(default)]
    api: Option<RateLimitTierInput>,
    #[serde(default)]
    write: Option<RateLimitTierInput>,
}

/// One tier as written in the file; `enabled` stays optional so a tier table from a released
/// configuration (which had no per-tier switch) still parses.
#[derive(Debug, Deserialize, Serialize, Clone)]
struct RateLimitTierInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default = "RateLimitTier::default_seconds")]
    seconds_per_request: NonZeroU64,
    #[serde(default = "RateLimitTier::default_burst")]
    burst_size: NonZeroU32,
}

impl ValidatableConfig for RateLimitConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

/// Token-bucket parameters and the on/off switch for one rate-limit tier.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RateLimitTier {
    /// Whether this tier is enforced.
    pub enabled: bool,
    /// Minimum spacing between refills, in seconds; strictly positive.
    #[serde(default = "RateLimitTier::default_seconds")]
    pub seconds_per_request: NonZeroU64,
    /// Bucket capacity: requests allowed in a single burst; strictly positive.
    #[serde(default = "RateLimitTier::default_burst")]
    pub burst_size: NonZeroU32,
}

impl Default for RateLimitTier {
    fn default() -> Self {
        Self {
            enabled: false,
            seconds_per_request: Self::default_seconds(),
            burst_size: Self::default_burst(),
        }
    }
}

impl RateLimitTier {
    fn default_seconds() -> NonZeroU64 {
        nonzero_u64_or_min(1)
    }

    fn default_burst() -> NonZeroU32 {
        nonzero_u32_or_min(60)
    }
}

fn nonzero_u64_or_min(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

fn nonzero_u32_or_min(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap_or(NonZeroU32::MIN)
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn follower_master_readiness_timeout_defaults_and_rejects_unsafe_intervals() {
        let default: Config = toml::from_str("").unwrap();
        assert_eq!(
            default.server.follower.master_readiness_timeout_secs.get(),
            90
        );
        let custom: Config =
            toml::from_str("[server.follower]\nmaster_readiness_timeout_secs = 61\n").unwrap();
        assert_eq!(
            custom.server.follower.master_readiness_timeout_secs.get(),
            61
        );
        for value in ["0", "-1", "1", "30", "59", "60", "1.5"] {
            assert!(
                toml::from_str::<Config>(&format!(
                    "[server.follower]\nmaster_readiness_timeout_secs = {value}\n"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn upload_staging_safety_floor_defaults_and_accepts_zero() {
        let default: Config = toml::from_str("").unwrap();
        assert_eq!(default.server.upload_temp_min_free_bytes, 256 * 1024 * 1024);

        let disabled: Config =
            toml::from_str("[server]\nupload_temp_min_free_bytes = 0\n").unwrap();
        assert_eq!(disabled.server.upload_temp_min_free_bytes, 0);

        assert!(
            toml::from_str::<Config>("[server]\nupload_temp_min_free_bytes = -1\n").is_err(),
            "negative safety floors must be rejected by the static config schema"
        );
    }

    #[test]
    fn envelope_keys_deserialize_as_validated_master_keys_and_build_sealers() {
        use super::{AuthConfig, MasterKeySetting};
        use aster_forge_crypto::MasterKey;
        let valid = MasterKey::generate();
        let valid_key = valid.expose_secret();
        let source = format!(
            "mfa_secret_key = \"{valid_key}\"\nstorage_credential_secret_key = \"{valid_key}\"\nwebdav_auth_cache_secret = \"cache-secret\"\n"
        );
        let auth: AuthConfig =
            toml::from_str(&source).expect("valid master keys should deserialize");
        assert_eq!(
            auth.envelope_master_key(MasterKeySetting::Master)
                .expose_secret(),
            valid_key
        );
        assert_eq!(
            auth.envelope_master_key(MasterKeySetting::StorageCredential)
                .expose_secret(),
            valid_key
        );
        assert_eq!(
            auth.envelope_sealer(MasterKeySetting::Master).context(),
            MasterKeySetting::Master.secret_context()
        );
        assert_eq!(
            auth.envelope_sealer(MasterKeySetting::StorageCredential)
                .context(),
            MasterKeySetting::StorageCredential.secret_context()
        );
        assert!(std::ptr::eq(
            auth.envelope_sealer(MasterKeySetting::Master),
            auth.envelope_sealer(MasterKeySetting::Master),
        ));
        assert!(std::ptr::eq(
            auth.envelope_sealer(MasterKeySetting::StorageCredential),
            auth.envelope_sealer(MasterKeySetting::StorageCredential),
        ));

        let serialized = toml::to_string(&auth).expect("auth config should serialize");
        assert!(serialized.contains(valid_key));
        let round_trip: AuthConfig =
            toml::from_str(&serialized).expect("serialized auth config should deserialize");
        assert_eq!(
            round_trip
                .envelope_sealer(MasterKeySetting::Master)
                .context(),
            MasterKeySetting::Master.secret_context()
        );

        let repeated = "a".repeat(64);
        for (field, invalid_key) in [
            ("mfa_secret_key", "short"),
            ("storage_credential_secret_key", " padded-storage-key "),
            ("storage_credential_secret_key", repeated.as_str()),
        ] {
            let other = if field == "mfa_secret_key" {
                "storage_credential_secret_key"
            } else {
                "mfa_secret_key"
            };
            let source = format!(
                "{field} = \"{invalid_key}\"\n{other} = \"{valid_key}\"\nwebdav_auth_cache_secret = \"cache-secret\"\n"
            );
            let error = toml::from_str::<AuthConfig>(&source)
                .expect_err("an invalid master key must refuse configuration");
            let message = error.to_string();
            assert!(
                message.contains(field),
                "error should name the rejected field: {message}"
            );
            assert!(
                message.contains("invalid master key"),
                "error should explain the master key rule: {message}"
            );
        }

        aster_forge_config::ValidatableConfig::validate(&AuthConfig::default())
            .expect("generated keys satisfy the master-key rule");
    }

    #[test]
    fn trusted_proxies_refuse_malformed_entries_at_load() {
        let error =
            toml::from_str::<Config>("[network_trust]\ntrusted_proxies = [\"not-a-network\"]\n")
                .expect_err("a malformed trusted proxy must refuse the configuration");
        assert!(
            error.to_string().contains("trusted_proxies") || error.to_string().contains("entry")
        );
    }
}

#[cfg(test)]
#[path = "schema/rate_limit_tests.rs"]
mod rate_limit_tests;

#[cfg(test)]
mod trusted_networks_tests {
    use actix_web::test as actix_test;

    use super::{NetworkTrustConfig, TrustedClientNetworks};
    use aster_forge_utils::net::TrustedProxies;

    fn config_for(entries: &[&str]) -> NetworkTrustConfig {
        NetworkTrustConfig {
            trusted_proxies: TrustedProxies::parse(entries).expect("trusted proxies should parse"),
        }
    }

    #[test]
    fn from_config_accepts_plain_ips_and_cidrs() {
        let trusted =
            TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8", "172.16.5.9"]));
        let req = actix_test::TestRequest::default()
            .peer_addr("10.1.2.3:40000".parse().unwrap())
            .insert_header(("X-Forwarded-For", "203.0.113.7"))
            .to_http_request();
        assert_eq!(
            trusted.real_ip(&req),
            Some(std::net::IpAddr::from([203, 0, 113, 7])),
            "plain IP entries and CIDR entries both count as trusted proxies"
        );
    }

    #[test]
    fn spoofed_chain_behind_an_untrusted_proxy_never_wins() {
        let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
        let req = actix_test::TestRequest::default()
            .peer_addr("10.0.0.5:40000".parse().unwrap())
            .insert_header(("X-Forwarded-For", "6.6.6.6, 198.51.100.2"))
            .to_http_request();
        assert_eq!(
            trusted.real_ip(&req),
            Some(std::net::IpAddr::from([198, 51, 100, 2])),
            "right-to-left walk must stop at the first untrusted hop, not the forged leftmost"
        );
    }

    #[test]
    fn malformed_forwarded_chain_fails_closed_to_the_tcp_peer() {
        let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
        let req = actix_test::TestRequest::default()
            .peer_addr("10.0.0.5:40000".parse().unwrap())
            .insert_header(("X-Forwarded-For", "203.0.113.7, invalid, 10.0.0.9"))
            .to_http_request();

        assert_eq!(
            trusted.real_ip(&req),
            Some(std::net::IpAddr::from([10, 0, 0, 5]))
        );
    }

    #[test]
    fn empty_config_pins_real_ip_to_the_tcp_peer() {
        let trusted = TrustedClientNetworks::from_config(&config_for(&[]));
        let req = actix_test::TestRequest::default()
            .peer_addr("198.51.100.4:40000".parse().unwrap())
            .insert_header(("X-Forwarded-For", "203.0.113.7"))
            .to_http_request();
        assert_eq!(
            trusted.real_ip(&req),
            Some(std::net::IpAddr::from([198, 51, 100, 4])),
            "without trusted proxies the forwarded header must never win"
        );
    }

    #[test]
    fn missing_peer_address_yields_no_ip() {
        let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
        let req = actix_test::TestRequest::default()
            .insert_header(("X-Forwarded-For", "203.0.113.7"))
            .to_http_request();
        assert_eq!(trusted.real_ip(&req), None);
    }
}

#[cfg(test)]
#[path = "schema/auth_validate_tests.rs"]
mod auth_validate_tests;
