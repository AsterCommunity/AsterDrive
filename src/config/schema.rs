//! 配置子模块：`schema`。

use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroU64};

use aster_forge_cache::{CacheConfig, RedisEvictionPolicy};
use aster_forge_config::system::ConfigSyncConfig;
use aster_forge_config::{ConfigCoreError, ValidatableConfig};
use aster_forge_crypto::MasterKey;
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

/// Static auth secrets (`[auth]`).
///
/// Generated values are backfilled into the config file on first start and
/// must never leave the process: they do not appear in logs, errors, or debug
/// output.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AuthConfig {
    /// HS256 signing key for session JWTs; at least 32 bytes.
    #[serde(default = "AuthConfig::default_jwt_secret")]
    pub jwt_secret: String,
    /// Signing key for public share cookies.
    #[serde(default = "AuthConfig::default_share_cookie_secret")]
    pub share_cookie_secret: String,
    /// Signing key for signed direct-download links.
    #[serde(default = "AuthConfig::default_direct_link_secret")]
    pub direct_link_secret: String,
    /// Key protecting MFA secret material (validated as a Forge master key).
    pub mfa_secret_key: String,
    /// Key encrypting storage driver credentials at rest (validated as a Forge master key).
    pub storage_credential_secret_key: String,
    /// Cache-authentication secret for WebDAV sessions.
    pub webdav_auth_cache_secret: String,
    /// Upper bound on concurrent Argon2 verifications.
    #[serde(default = "AuthConfig::default_password_hash_max_concurrency")]
    pub password_hash_max_concurrency: usize,
    /// 首次初始化 system_config 时，是否把 auth_cookie_secure 设为 false；默认允许 HTTP 首启。
    #[serde(default = "AuthConfig::default_bootstrap_insecure_cookies")]
    pub bootstrap_insecure_cookies: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            jwt_secret: Self::default_jwt_secret(),
            share_cookie_secret: Self::default_share_cookie_secret(),
            direct_link_secret: Self::default_direct_link_secret(),
            mfa_secret_key: Self::default_mfa_secret_key(),
            storage_credential_secret_key: Self::default_storage_credential_secret_key(),
            webdav_auth_cache_secret: Self::default_webdav_auth_cache_secret(),
            password_hash_max_concurrency: Self::default_password_hash_max_concurrency(),
            bootstrap_insecure_cookies: Self::default_bootstrap_insecure_cookies(),
        }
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

    /// The MFA master key, validated as a Forge [`MasterKey`].
    ///
    /// # Errors
    /// Returns the configuration error naming the key when it is not a valid master key.
    pub fn mfa_master_key(&self) -> aster_forge_config::Result<MasterKey> {
        MasterKey::new(self.mfa_secret_key.clone())
            .map_err(|problem| ConfigCoreError::rejected_value("auth.mfa_secret_key", problem))
    }

    /// The storage-credential master key, validated as a Forge [`MasterKey`].
    ///
    /// # Errors
    /// Returns the configuration error naming the key when it is not a valid master key.
    pub fn storage_credential_master_key(&self) -> aster_forge_config::Result<MasterKey> {
        MasterKey::new(self.storage_credential_secret_key.clone()).map_err(|problem| {
            ConfigCoreError::rejected_value("auth.storage_credential_secret_key", problem)
        })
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
        Self::random_hex_secret()
    }

    pub(crate) fn default_storage_credential_secret_key() -> String {
        Self::random_hex_secret()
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
            ConfigCoreError::rejected_value("auth.jwt_secret", error)
        })?;
        self.mfa_master_key()?;
        self.storage_credential_master_key()?;
        Ok(())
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
                        .iter()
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
    fn trusted_proxies_refuse_malformed_entries_at_load() {
        let error = toml::from_str::<Config>(
            "[network_trust]\ntrusted_proxies = [\"not-a-network\"]\n",
        )
        .expect_err("a malformed trusted proxy must refuse the configuration");
        assert!(error.to_string().contains("trusted_proxies") || error.to_string().contains("entry"));
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::Config;
    use super::RateLimitConfig;
    use std::sync::{Arc, Mutex};
    use tracing::Level;
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Clone, Default)]
    struct Warnings(Arc<Mutex<Vec<String>>>);

    struct Message(Arc<Mutex<String>>);

    impl tracing::field::Visit for Message {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                *self.0.lock().unwrap() = value.to_string();
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                *self.0.lock().unwrap() = format!("{value:?}").trim_matches('"').to_string();
            }
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            if *event.metadata().level() == Level::WARN {
                let message = Arc::new(Mutex::new(String::new()));
                event.record(&mut Message(message.clone()));
                self.0
                    .lock()
                    .unwrap()
                    .push(message.lock().unwrap().clone());
            }
        }
    }

    fn parse_with_warnings(toml_text: &str) -> (Config, Vec<String>) {
        let warnings = Warnings::default();
        let subscriber = tracing_subscriber::registry().with(warnings.clone());
        let config = tracing::subscriber::with_default(subscriber, || {
            toml::from_str::<Config>(toml_text).unwrap()
        });
        let captured = warnings.0.lock().unwrap().clone();
        (config, captured)
    }

    #[test]
    fn defaults_enable_only_the_auth_tier() {
        let (config, warnings) = parse_with_warnings("");
        let rate = &config.rate_limit;
        assert!(rate.auth.enabled, "auth tier is on by default");
        assert!(!rate.public.enabled, "public tier is off by default");
        assert!(!rate.api.enabled, "api tier is off by default");
        assert!(!rate.write.enabled, "write tier is off by default");
        assert_eq!(rate.auth.seconds_per_request.get(), 2);
        assert_eq!(rate.auth.burst_size.get(), 5);
        assert_eq!(rate.public.seconds_per_request.get(), 1);
        assert_eq!(rate.public.burst_size.get(), 30);
        assert_eq!(rate.api.seconds_per_request.get(), 1);
        assert_eq!(rate.api.burst_size.get(), 120);
        assert_eq!(rate.write.seconds_per_request.get(), 2);
        assert_eq!(rate.write.burst_size.get(), 10);
        assert!(warnings.is_empty(), "the default config logs no migration warning");
    }

    #[test]
    fn each_tier_can_be_enabled_and_disabled_explicitly() {
        let config: Config = toml::from_str(
            "[rate_limit.auth]\nenabled = false\n\
             [rate_limit.public]\nenabled = true\n\
             [rate_limit.api]\nenabled = true\n\
             [rate_limit.write]\nenabled = true\n",
        )
        .unwrap();
        let rate = &config.rate_limit;
        assert!(!rate.auth.enabled);
        assert!(rate.public.enabled);
        assert!(rate.api.enabled);
        assert!(rate.write.enabled);

        let config: Config = toml::from_str(
            "[rate_limit.auth]\nenabled = true\n\
             [rate_limit.public]\nenabled = false\n\
             [rate_limit.api]\nenabled = false\n\
             [rate_limit.write]\nenabled = false\n",
        )
        .unwrap();
        let rate = &config.rate_limit;
        assert!(rate.auth.enabled);
        assert!(!rate.public.enabled);
        assert!(!rate.api.enabled);
        assert!(!rate.write.enabled);
    }

    #[test]
    fn legacy_global_enabled_true_turns_every_tier_on_with_one_warning() {
        let (config, warnings) = parse_with_warnings(
            "[rate_limit]\nenabled = true\n\
             [rate_limit.auth]\nburst_size = 9\n\
             [rate_limit.public]\nseconds_per_request = 3\n",
        );
        let rate = &config.rate_limit;
        assert!(rate.auth.enabled);
        assert!(rate.public.enabled);
        assert!(rate.api.enabled);
        assert!(rate.write.enabled);
        assert_eq!(rate.auth.burst_size.get(), 9, "legacy tier values are kept");
        assert_eq!(rate.public.seconds_per_request.get(), 3);
        assert_eq!(warnings.len(), 1, "one WARN per translated read");
        let warning = &warnings[0];
        for key in [
            "rate_limit.auth.enabled",
            "rate_limit.public.enabled",
            "rate_limit.api.enabled",
            "rate_limit.write.enabled",
        ] {
            assert!(warning.contains(key), "warning names {key}: {warning}");
        }
    }

    #[test]
    fn legacy_global_enabled_false_turns_every_tier_off_with_one_warning() {
        let (config, warnings) = parse_with_warnings(
            "[rate_limit]\nenabled = false\n\
             [rate_limit.auth]\nburst_size = 7\n",
        );
        let rate = &config.rate_limit;
        assert!(!rate.auth.enabled);
        assert!(!rate.public.enabled);
        assert!(!rate.api.enabled);
        assert!(!rate.write.enabled);
        assert_eq!(rate.auth.burst_size.get(), 7);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn explicit_tier_switch_wins_over_legacy_global_switch() {
        let config: Config = toml::from_str(
            "[rate_limit]\nenabled = true\n[rate_limit.public]\nenabled = false\n",
        )
        .unwrap();
        assert!(config.rate_limit.auth.enabled);
        assert!(!config.rate_limit.public.enabled);
    }

    #[test]
    fn serialized_config_carries_per_tier_switches_not_the_global_switch() {
        let text = toml::to_string(&RateLimitConfig::default()).unwrap();
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert!(
            value.get("enabled").is_none(),
            "the global switch is no longer written: {text}"
        );
        let parsed: RateLimitConfig = toml::from_str(&text).unwrap();
        assert!(parsed.auth.enabled);
        assert!(!parsed.public.enabled);
        assert!(!parsed.api.enabled);
        assert!(!parsed.write.enabled);
    }
}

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
        let trusted = TrustedClientNetworks::from_config(&config_for(&[
            "10.0.0.0/8",
            "172.16.5.9",
        ]));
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
