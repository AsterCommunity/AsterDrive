//! WOPI runtime settings: token lifetime, lock lifetime and discovery cache lifetime.

use aster_forge_utils::setting::{Bounded, Positive};

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_SITE_PREVIEW, Product};
use crate::config::settings::read_or_default;
use crate::errors::{AsterError, Result};

aster_forge_config::define_config_group! {
    /// The WOPI settings.
    pub group Wopi: ConfigGroup<Product>;
    /// Lifetime of WOPI access tokens in seconds.
    pub const WOPI_ACCESS_TOKEN_TTL_SECS: Bounded<Positive> = ("wopi_access_token_ttl_secs", Bounded::new::<900>)
        .i18n("settings_item_wopi_access_token_ttl_secs_label", "settings_item_wopi_access_token_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_SITE_PREVIEW)
        .described("Lifetime of WOPI access tokens in seconds");
    /// Lifetime of active WOPI locks in seconds before they expire automatically.
    pub const WOPI_LOCK_TTL_SECS: Bounded<Positive> = ("wopi_lock_ttl_secs", Bounded::new::<1800>)
        .i18n("settings_item_wopi_lock_ttl_secs_label", "settings_item_wopi_lock_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_SITE_PREVIEW)
        .described("Lifetime of active WOPI locks in seconds before they expire automatically");
    /// How long fetched WOPI discovery metadata stays cached in seconds.
    pub const WOPI_DISCOVERY_CACHE_TTL_SECS: Bounded<Positive> = ("wopi_discovery_cache_ttl_secs", Bounded::new::<300>)
        .i18n("settings_item_wopi_discovery_cache_ttl_secs_label", "settings_item_wopi_discovery_cache_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_SITE_PREVIEW)
        .described("How long fetched WOPI discovery metadata stays cached in seconds");
}

/// Key of [`WOPI_ACCESS_TOKEN_TTL_SECS`].
pub const WOPI_ACCESS_TOKEN_TTL_SECS_KEY: &str = WOPI_ACCESS_TOKEN_TTL_SECS.key();
/// Key of [`WOPI_LOCK_TTL_SECS`].
pub const WOPI_LOCK_TTL_SECS_KEY: &str = WOPI_LOCK_TTL_SECS.key();
/// Key of [`WOPI_DISCOVERY_CACHE_TTL_SECS`].
pub const WOPI_DISCOVERY_CACHE_TTL_SECS_KEY: &str = WOPI_DISCOVERY_CACHE_TTL_SECS.key();

/// Default WOPI access token validity, in seconds (15 minutes).
pub const DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS: u64 = 15 * 60;
/// Default WOPI lock validity, in seconds (30 minutes).
pub const DEFAULT_WOPI_LOCK_TTL_SECS: u64 = 30 * 60;
/// Default WOPI discovery XML cache lifetime, in seconds (5 minutes).
pub const DEFAULT_WOPI_DISCOVERY_CACHE_TTL_SECS: u64 = 5 * 60;

/// Validates a WOPI TTL value (identified by `key`) as a strictly positive
/// integer and returns its canonical decimal form.
pub fn normalize_ttl_config_value(key: &str, value: &str) -> Result<String> {
    let parsed = value
        .parse::<Bounded<Positive>>()
        .map_err(|error| AsterError::validation_error(format!("{key}: {error}")))?;
    Ok(parsed.to_string())
}

/// Effective WOPI access token validity in seconds, read from the runtime
/// config; missing or invalid values keep the default.
pub fn access_token_ttl_secs(runtime_config: &RuntimeConfig) -> i64 {
    read_positive_i64(
        runtime_config,
        &WOPI_ACCESS_TOKEN_TTL_SECS,
        DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS,
    )
}

/// Effective WOPI lock validity in seconds, read from the runtime config;
/// missing or invalid values keep the default.
pub fn lock_ttl_secs(runtime_config: &RuntimeConfig) -> i64 {
    read_positive_i64(
        runtime_config,
        &WOPI_LOCK_TTL_SECS,
        DEFAULT_WOPI_LOCK_TTL_SECS,
    )
}

/// Effective WOPI discovery XML cache lifetime in seconds, read from the
/// runtime config; missing or invalid values keep the default.
pub fn discovery_cache_ttl_secs(runtime_config: &RuntimeConfig) -> u64 {
    read_positive_u64(
        runtime_config,
        &WOPI_DISCOVERY_CACHE_TTL_SECS,
        DEFAULT_WOPI_DISCOVERY_CACHE_TTL_SECS,
    )
}

fn read_positive_u64(
    runtime_config: &RuntimeConfig,
    key: &aster_forge_config::system::ConfigKey<Bounded<Positive>, Product>,
    default: u64,
) -> u64 {
    let value = read_or_default(runtime_config, key).get::<u64>();
    if value == 0 { default } else { value }
}

fn read_positive_i64(
    runtime_config: &RuntimeConfig,
    key: &aster_forge_config::system::ConfigKey<Bounded<Positive>, Product>,
    default: u64,
) -> i64 {
    let value = read_positive_u64(runtime_config, key, default);
    i64::try_from(value).unwrap_or_else(|_| {
        tracing::warn!(
            key = key.key(),
            value,
            "runtime WOPI config exceeds i64; using default"
        );
        i64::try_from(default).unwrap_or(i64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS, DEFAULT_WOPI_DISCOVERY_CACHE_TTL_SECS,
        DEFAULT_WOPI_LOCK_TTL_SECS, WOPI_ACCESS_TOKEN_TTL_SECS_KEY,
        WOPI_DISCOVERY_CACHE_TTL_SECS_KEY, WOPI_LOCK_TTL_SECS_KEY, access_token_ttl_secs,
        discovery_cache_ttl_secs, lock_ttl_secs, normalize_ttl_config_value,
    };
    use crate::config::RuntimeConfig;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::Number,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_SITE_PREVIEW.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn ttl_readers_use_default_for_missing_and_invalid_values() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(
            access_token_ttl_secs(&runtime_config),
            i64::try_from(DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS).unwrap()
        );
        assert_eq!(
            lock_ttl_secs(&runtime_config),
            i64::try_from(DEFAULT_WOPI_LOCK_TTL_SECS).unwrap()
        );
        assert_eq!(
            discovery_cache_ttl_secs(&runtime_config),
            DEFAULT_WOPI_DISCOVERY_CACHE_TTL_SECS
        );

        runtime_config.apply(config_model(WOPI_ACCESS_TOKEN_TTL_SECS_KEY, "0"));
        runtime_config.apply(config_model(WOPI_LOCK_TTL_SECS_KEY, "-1"));
        runtime_config.apply(config_model(WOPI_DISCOVERY_CACHE_TTL_SECS_KEY, "abc"));

        assert_eq!(
            access_token_ttl_secs(&runtime_config),
            i64::try_from(DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS).unwrap()
        );
        assert_eq!(
            lock_ttl_secs(&runtime_config),
            i64::try_from(DEFAULT_WOPI_LOCK_TTL_SECS).unwrap()
        );
        assert_eq!(
            discovery_cache_ttl_secs(&runtime_config),
            DEFAULT_WOPI_DISCOVERY_CACHE_TTL_SECS
        );
    }

    #[test]
    fn ttl_readers_use_positive_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(WOPI_ACCESS_TOKEN_TTL_SECS_KEY, "7200"));
        runtime_config.apply(config_model(WOPI_LOCK_TTL_SECS_KEY, "120"));
        runtime_config.apply(config_model(WOPI_DISCOVERY_CACHE_TTL_SECS_KEY, "30"));

        assert_eq!(access_token_ttl_secs(&runtime_config), 7200);
        assert_eq!(lock_ttl_secs(&runtime_config), 120);
        assert_eq!(discovery_cache_ttl_secs(&runtime_config), 30);
    }

    #[test]
    fn normalize_ttl_requires_positive_integer() {
        assert_eq!(
            normalize_ttl_config_value(WOPI_ACCESS_TOKEN_TTL_SECS_KEY, "3600").unwrap(),
            "3600"
        );
        assert!(normalize_ttl_config_value(WOPI_ACCESS_TOKEN_TTL_SECS_KEY, "0").is_err());
        assert!(normalize_ttl_config_value(WOPI_ACCESS_TOKEN_TTL_SECS_KEY, "abc").is_err());
    }
}
