//! Runtime CORS settings: the origin list, the credentials switch and the preflight cache age,
//! built into Forge's [`RuntimeCorsPolicy`](aster_forge_middleware::cors::RuntimeCorsPolicy).

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{
    ConfigKey, ConfigReadError, ConfigValueLookup, ConfigValueType, SettingValue,
    SyncConfigSnapshot,
};
use aster_forge_config::{ConfigCoreError, ConfigValueProblem};
use aster_forge_middleware::cors::{
    CorsAllowedOrigins, CorsCredentials, CorsGrant, RuntimeCorsPolicy,
};
use aster_forge_utils::setting::{Bounded, NonNegative, Switch};
use aster_forge_utils::url::{OriginWildcard, normalize_origin_with_additional_schemes};

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_NETWORK, Product};
use crate::config::settings::{SettingValueError, SettingValueProblem};
use crate::config::site_url::PUBLIC_SITE_URL;

aster_forge_config::define_config_group! {
    /// The CORS settings.
    pub group Cors: ConfigGroup<Product>;
    /// Enable runtime CORS handling for cross-origin browser requests.
    pub const CORS_ENABLED: Switch = ("cors_enabled", || Switch::from(false))
        .i18n("settings_item_cors_enabled_label", "settings_item_cors_enabled_desc")
        .in_category(CONFIG_CATEGORY_NETWORK)
        .described("Enable CORS handling for cross-origin browser requests. When disabled, the server skips all CORS headers and enforcement");
    /// Exact CORS origin whitelist as a JSON string array.
    pub const CORS_ALLOWED_ORIGINS: CorsOrigins = ("cors_allowed_origins", CorsOrigins::default)
        .i18n("settings_item_cors_allowed_origins_label", "settings_item_cors_allowed_origins_desc")
        .in_category(CONFIG_CATEGORY_NETWORK)
        .described("Exact CORS origin whitelist as a JSON string array. Empty = skip CORS headers and enforcement, ['*'] = allow any origin")
        .validated_with(check_origins_against_credentials);
    /// Whether CORS responses include Access-Control-Allow-Credentials.
    pub const CORS_ALLOW_CREDENTIALS: Switch = ("cors_allow_credentials", || Switch::from(false))
        .i18n("settings_item_cors_allow_credentials_label", "settings_item_cors_allow_credentials_desc")
        .in_category(CONFIG_CATEGORY_NETWORK)
        .described("Whether CORS responses include Access-Control-Allow-Credentials")
        .validated_with(check_credentials_against_origins);
    /// CORS preflight cache duration in seconds.
    pub const CORS_MAX_AGE_SECS: Bounded<NonNegative> = ("cors_max_age_secs", Bounded::new::<3600>)
        .i18n("settings_item_cors_max_age_secs_label", "settings_item_cors_max_age_secs_desc")
        .in_category(CONFIG_CATEGORY_NETWORK)
        .described("CORS preflight cache duration in seconds");
}

/// Key of [`CORS_ENABLED`].
pub const CORS_ENABLED_KEY: &str = CORS_ENABLED.key();
/// Key of [`CORS_ALLOWED_ORIGINS`].
pub const CORS_ALLOWED_ORIGINS_KEY: &str = CORS_ALLOWED_ORIGINS.key();
/// Key of [`CORS_ALLOW_CREDENTIALS`].
pub const CORS_ALLOW_CREDENTIALS_KEY: &str = CORS_ALLOW_CREDENTIALS.key();
/// Key of [`CORS_MAX_AGE_SECS`].
pub const CORS_MAX_AGE_SECS_KEY: &str = CORS_MAX_AGE_SECS.key();

/// Default for `cors_enabled`: cross-origin browser access is off.
pub const DEFAULT_CORS_ENABLED: bool = false;
/// Default for `cors_allow_credentials`: cookies/credentials are not allowed.
pub const DEFAULT_CORS_ALLOW_CREDENTIALS: bool = false;
/// Default `Access-Control-Max-Age` for preflight caching, in seconds.
pub const DEFAULT_CORS_MAX_AGE_SECS: u64 = 3600;

pub(crate) const BROWSER_EXTENSION_ORIGIN_SCHEMES: &[&str] =
    &["chrome-extension", "moz-extension", "safari-web-extension"];

/// The origins CORS admits: a JSON array of http(s) origins (browser extension schemes included),
/// `["*"]` for every origin, or `[]` for none. Stored normalized: lower-cased, sorted and
/// deduplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorsOrigins(CorsAllowedOrigins);

impl CorsOrigins {
    /// The policy shape.
    #[must_use]
    pub const fn allowed(&self) -> &CorsAllowedOrigins {
        &self.0
    }
}

impl Default for CorsOrigins {
    fn default() -> Self {
        Self(CorsAllowedOrigins::None)
    }
}

impl FromStr for CorsOrigins {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let refuse = |problem| SettingValueError::new(CORS_ALLOWED_ORIGINS_KEY, problem);
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Ok(Self(CorsAllowedOrigins::None));
        }
        let entries = serde_json::from_str::<Vec<String>>(trimmed)
            .map_err(|_| refuse(SettingValueProblem::InvalidOriginList))?;
        let mut origins = BTreeSet::new();
        let mut wildcard = false;
        for (index, raw_origin) in entries.iter().enumerate() {
            let origin = raw_origin.trim();
            if origin.is_empty() {
                continue;
            }
            let normalized = normalize_origin_with_additional_schemes(
                origin,
                OriginWildcard::Allowed,
                BROWSER_EXTENSION_ORIGIN_SCHEMES,
            )
            .map_err(|_| refuse(SettingValueProblem::InvalidOrigin { index }))?;
            if normalized == "*" {
                wildcard = true;
            } else {
                origins.insert(normalized);
            }
        }
        match (wildcard, origins.is_empty()) {
            (true, false) => Err(refuse(SettingValueProblem::WildcardWithOrigins)),
            (true, true) => Ok(Self(CorsAllowedOrigins::Any)),
            (false, true) => Ok(Self(CorsAllowedOrigins::None)),
            (false, false) => Ok(Self(CorsAllowedOrigins::List(
                origins.into_iter().collect(),
            ))),
        }
    }
}

impl fmt::Display for CorsOrigins {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let origins = match &self.0 {
            CorsAllowedOrigins::None => Vec::new(),
            CorsAllowedOrigins::Any => vec!["*".to_string()],
            CorsAllowedOrigins::List(origins) => origins.clone(),
        };
        let json = serde_json::to_string(&origins).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl SettingValue for CorsOrigins {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

/// Builds the effective CORS policy from the runtime config's typed cache.
///
/// A stored `*` with credentials is refused twice over: the write check rejects the combination
/// at the admin API, and [`CorsGrant::new`] refuses the configuration change at build time (the
/// runtime cache keeps its last good policy, and startup refuses).
///
/// # Errors
/// Returns [`ConfigReadError`] when a stored value does not parse or the policy is refused.
pub fn build_cors_policy(
    values: &SyncConfigSnapshot<Product>,
) -> std::result::Result<RuntimeCorsPolicy, ConfigReadError> {
    let max_age_secs = CORS_MAX_AGE_SECS.read(values)?.get::<u64>();
    let public_origins = aster_forge_utils::url::PublicSiteOrigins::try_from(
        PUBLIC_SITE_URL.read(values)?.as_slice().to_vec(),
    )
    .map_err(|error| ConfigReadError::refused(PUBLIC_SITE_URL.key(), error))?;
    if !CORS_ENABLED.read(values)?.get() {
        return Ok(RuntimeCorsPolicy {
            max_age_secs,
            public_origins,
            ..RuntimeCorsPolicy::default()
        });
    }
    let CorsOrigins(allowed_origins) = CORS_ALLOWED_ORIGINS.read(values)?;
    let credentials = if CORS_ALLOW_CREDENTIALS.read(values)?.get() {
        CorsCredentials::Allowed
    } else {
        CorsCredentials::Refused
    };
    let grant = CorsGrant::new(allowed_origins, credentials)
        .map_err(|error| ConfigReadError::refused(CORS_ALLOW_CREDENTIALS.key(), error))?;
    Ok(RuntimeCorsPolicy {
        grant,
        max_age_secs,
        public_origins,
    })
}

/// The effective CORS policy from the runtime config's derived cache.
///
/// The policy is validated once when the runtime config loads or reloads: an invalid stored
/// policy refuses startup or keeps the last good policy, so this per-request read is infallible.
pub fn runtime_cors_policy(runtime_config: &RuntimeConfig) -> RuntimeCorsPolicy {
    runtime_config.cors_policy().as_ref().clone()
}

/// Normalizes the `cors_enabled` value to `"true"`/`"false"`.
pub fn normalize_enabled_config_value(value: &str) -> crate::errors::Result<String> {
    let parsed = value
        .trim()
        .parse::<Switch>()
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))?;
    Ok(parsed.get().to_string())
}

/// Validates a `cors_allowed_origins` JSON array and returns its canonical
/// form: trimmed, deduplicated, sorted, origin-only entries.
pub fn normalize_allowed_origins_config_value(value: &str) -> crate::errors::Result<String> {
    let parsed = value
        .parse::<CorsOrigins>()
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))?;
    Ok(parsed.to_string())
}

/// Normalizes an already-stored `cors_allowed_origins` value, migrating the
/// legacy comma-separated format to the canonical JSON array form.
pub fn normalize_existing_allowed_origins_config_value(
    value: &str,
) -> crate::errors::Result<String> {
    if value.trim().starts_with('[') {
        return normalize_allowed_origins_config_value(value);
    }

    let legacy_origins = value
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let legacy_json = serde_json::to_string(&legacy_origins).map_err(|_| {
        crate::errors::AsterError::internal_error("failed to serialize legacy CORS origins")
    })?;
    normalize_allowed_origins_config_value(&legacy_json)
}

/// Normalizes the `cors_allow_credentials` value to `"true"`/`"false"`.
pub fn normalize_allow_credentials_config_value(value: &str) -> crate::errors::Result<String> {
    let parsed = value
        .trim()
        .parse::<Switch>()
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))?;
    Ok(parsed.get().to_string())
}

/// Validates the `cors_max_age_secs` value as a non-negative integer and
/// returns its canonical decimal form.
pub fn normalize_max_age_config_value(value: &str) -> crate::errors::Result<String> {
    let parsed = value
        .trim()
        .parse::<Bounded<NonNegative>>()
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))?;
    Ok(parsed.to_string())
}

/// Parses a `cors_allowed_origins` JSON array into the policy value.
///
/// An empty array yields `None`, `["*"]` yields `Any`, otherwise entries are
/// normalized into a sorted deduplicated list. Mixing `*` with explicit
/// origins is rejected.
pub fn parse_allowed_origins_value(value: &str) -> crate::errors::Result<CorsAllowedOrigins> {
    value
        .parse::<CorsOrigins>()
        .map(|origins| origins.0)
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))
}

/// Normalizes a strict CORS origin: http/https only, no path, query, or
/// userinfo, lowercased scheme and authority. `*` is accepted only when
/// `allow_wildcard` is true.
pub fn normalize_origin(origin: &str, allow_wildcard: bool) -> crate::errors::Result<String> {
    normalize_origin_with_schemes(origin, allow_wildcard, &[])
}

/// Like [`normalize_origin`], but additionally accepts browser extension
/// schemes (Chrome, Firefox, Safari) so extension-based clients can be
/// allowlisted explicitly.
pub fn normalize_cors_origin(origin: &str, allow_wildcard: bool) -> crate::errors::Result<String> {
    normalize_origin_with_schemes(origin, allow_wildcard, BROWSER_EXTENSION_ORIGIN_SCHEMES)
}

fn normalize_origin_with_schemes(
    origin: &str,
    allow_wildcard: bool,
    additional_schemes: &[&str],
) -> crate::errors::Result<String> {
    let wildcard = if allow_wildcard {
        OriginWildcard::Allowed
    } else {
        OriginWildcard::Refused
    };
    normalize_origin_with_additional_schemes(origin, wildcard, additional_schemes)
        .map_err(|error| crate::errors::AsterError::validation_error(error.to_string()))
}

/// The write check of `cors_allowed_origins`: refuses wildcard origins with credentials.
///
/// # Errors
/// Returns a [`ConfigCoreError`] when the combination would leak credentials to every origin.
pub fn check_origins_against_credentials(
    lookup: &dyn ConfigValueLookup<Product>,
    key: &str,
    normalized_value: &str,
) -> aster_forge_config::Result<()> {
    let origins = normalized_value.parse::<CorsOrigins>().map_err(|error| {
        let setting = error.setting();
        ConfigCoreError::from(ConfigReadError::refused(setting, error))
    })?;
    let allow_credentials = read_sibling(lookup, &CORS_ALLOW_CREDENTIALS)?.get();
    refuse_wildcard_with_credentials(key, &origins, allow_credentials)
}

/// The write check of `cors_allow_credentials`: refuses credentials with wildcard origins.
///
/// # Errors
/// Returns a [`ConfigCoreError`] when the combination would leak credentials to every origin.
pub fn check_credentials_against_origins(
    lookup: &dyn ConfigValueLookup<Product>,
    key: &str,
    normalized_value: &str,
) -> aster_forge_config::Result<()> {
    let allow_credentials = normalized_value
        .parse::<Switch>()
        .map_err(|_| ConfigCoreError::invalid_value_of(key, ConfigValueProblem::NotBoolean))?
        .get();
    let origins = read_sibling(lookup, &CORS_ALLOWED_ORIGINS)?;
    refuse_wildcard_with_credentials(key, &origins, allow_credentials)
}

fn read_sibling<T: SettingValue>(
    lookup: &dyn ConfigValueLookup<Product>,
    key: &ConfigKey<T, Product>,
) -> aster_forge_config::Result<T> {
    key.read(lookup).map_err(ConfigCoreError::from)
}

fn refuse_wildcard_with_credentials(
    key: &str,
    origins: &CorsOrigins,
    allow_credentials: bool,
) -> aster_forge_config::Result<()> {
    let CorsOrigins(allowed_origins) = origins;
    let credentials = if allow_credentials {
        CorsCredentials::Allowed
    } else {
        CorsCredentials::Refused
    };
    CorsGrant::new(allowed_origins.clone(), credentials)
        .map(|_| ())
        .map_err(|error| ConfigCoreError::rejected_value(key, error))
}

#[cfg(test)]
mod tests {
    use super::{
        CORS_ALLOW_CREDENTIALS_KEY, CORS_ALLOWED_ORIGINS_KEY, CORS_MAX_AGE_SECS_KEY, CorsOrigins,
        DEFAULT_CORS_ENABLED, DEFAULT_CORS_MAX_AGE_SECS, build_cors_policy,
        normalize_allow_credentials_config_value, normalize_allowed_origins_config_value,
        normalize_cors_origin, normalize_enabled_config_value,
        normalize_existing_allowed_origins_config_value, normalize_max_age_config_value,
        normalize_origin, parse_allowed_origins_value,
    };
    use aster_forge_config::ConfigCoreError;
    use aster_forge_config::system::SyncConfigSnapshot;
    use aster_forge_config::system::SystemConfigEntry;
    use aster_forge_middleware::cors::{CorsAllowedOrigins, CorsGrant};
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn snapshot(entries: &[(&str, &str)]) -> SyncConfigSnapshot<super::Product> {
        SyncConfigSnapshot::from_configs(
            entries
                .iter()
                .enumerate()
                .map(|(index, (key, value))| SystemConfigEntry {
                    id: index as i64 + 1,
                    key: (*key).to_string(),
                    value: (*value).to_string(),
                    value_type: aster_forge_config::system::ConfigValueType::String,
                    requires_restart: false,
                    is_sensitive: false,
                    source: aster_forge_config::system::ConfigSource::System,
                    visibility: aster_forge_config::system::ConfigVisibility::Private,
                    namespace: String::new(),
                    category: crate::config::definitions::CONFIG_CATEGORY_NETWORK.to_string(),
                    description: "test".to_string(),
                    updated_at: Utc::now(),
                    updated_by: None,
                })
                .collect(),
        )
    }

    #[test]
    fn parse_empty_origins_as_none() {
        assert_eq!(
            parse_allowed_origins_value("[]").unwrap(),
            CorsAllowedOrigins::None
        );
    }

    #[test]
    fn normalize_origin_trims_trailing_slash_and_lowercases() {
        assert_eq!(
            normalize_origin(" HTTPS://Example.COM:8443/ ", false).unwrap(),
            "https://example.com:8443"
        );
    }

    #[test]
    fn parse_origin_list_deduplicates_and_sorts() {
        assert_eq!(
            normalize_allowed_origins_config_value(
                r#"["https://b.example.com", "https://a.example.com/", "https://b.example.com"]"#
            )
            .unwrap(),
            r#"["https://a.example.com","https://b.example.com"]"#
        );
    }

    #[test]
    fn normalize_existing_origin_list_migrates_legacy_comma_format() {
        assert_eq!(
            normalize_existing_allowed_origins_config_value(
                "https://b.example.com, chrome-extension://iikmkjmpaadaobahmlepeloendndfphd, https://b.example.com"
            )
            .unwrap(),
            r#"["chrome-extension://iikmkjmpaadaobahmlepeloendndfphd","https://b.example.com"]"#
        );
        assert_eq!(
            normalize_existing_allowed_origins_config_value("").unwrap(),
            "[]"
        );
        assert_eq!(
            normalize_existing_allowed_origins_config_value("*").unwrap(),
            r#"["*"]"#
        );
    }

    #[test]
    fn reject_mixed_wildcard_and_explicit_origins() {
        assert!(parse_allowed_origins_value(r#"["*","https://app.example.com"]"#).is_err());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn reject_wildcard_with_credentials_at_write_path() {
        let lookup =
            aster_forge_config::system::SyncConfigSnapshot::<super::Product>::from_configs(vec![
                SystemConfigEntry {
                    id: 1,
                    key: CORS_ALLOW_CREDENTIALS_KEY.to_string(),
                    value: "true".to_string(),
                    value_type: aster_forge_config::system::ConfigValueType::Boolean,
                    requires_restart: false,
                    is_sensitive: false,
                    source: aster_forge_config::system::ConfigSource::System,
                    visibility: aster_forge_config::system::ConfigVisibility::Private,
                    namespace: String::new(),
                    category: crate::config::definitions::CONFIG_CATEGORY_NETWORK.to_string(),
                    description: "test".to_string(),
                    updated_at: Utc::now(),
                    updated_by: None,
                },
            ]);
        let registry = &crate::config::definitions::CONFIG_REGISTRY;
        let error = registry
            .normalize_value(&lookup, CORS_ALLOWED_ORIGINS_KEY, r#"["*"]"#)
            .unwrap_err();
        assert!(matches!(error, ConfigCoreError::RejectedValue { .. }));
    }

    #[test]
    fn normalize_origin_rejects_path() {
        assert!(normalize_origin("https://app.example.com/path", false).is_err());
    }

    #[test]
    fn normalize_origin_rejects_query() {
        assert!(normalize_origin("https://app.example.com?x=1", false).is_err());
    }

    #[test]
    fn normalize_origin_rejects_userinfo() {
        assert!(normalize_origin("https://user@app.example.com", false).is_err());
    }

    #[test]
    fn normalize_origin_rejects_non_http_scheme() {
        assert!(normalize_origin("ftp://app.example.com", false).is_err());
    }

    #[test]
    fn normalize_cors_origin_accepts_browser_extension_schemes() {
        for origin in [
            "chrome-extension://iikmkjmpaadaobahmlepeloendndfphd",
            "moz-extension://4fbe19d7-2d0e-4a7f-b708-31957a9f48e9",
            "safari-web-extension://com.example.backup",
        ] {
            assert_eq!(normalize_cors_origin(origin, false).unwrap(), origin);
            assert!(normalize_origin(origin, false).is_err());
        }
    }

    #[test]
    fn normalize_cors_origin_rejects_unrelated_schemes() {
        for origin in [
            "ftp://app.example.com",
            "file://localhost",
            "custom-extension://example",
        ] {
            assert!(normalize_cors_origin(origin, false).is_err());
        }
    }

    #[test]
    fn normalize_allow_credentials_rejects_invalid_value() {
        assert!(normalize_allow_credentials_config_value("invalid").is_err());
    }

    #[test]
    fn normalize_enabled_rejects_invalid_value() {
        assert!(normalize_enabled_config_value("invalid").is_err());
    }

    #[test]
    fn normalize_max_age_accepts_zero_and_rejects_negative() {
        assert_eq!(normalize_max_age_config_value(" 0 ").unwrap(), "0");
        assert!(normalize_max_age_config_value("-1").is_err());
    }

    #[test]
    fn runtime_policy_invalid_boolean_uses_default() {
        let policy = build_cors_policy(&snapshot(&[("cors_enabled", "true")])).unwrap();
        assert_eq!(policy.grant, CorsGrant::Disabled);
        assert_eq!(policy.max_age_secs, DEFAULT_CORS_MAX_AGE_SECS);
    }

    #[test]
    fn runtime_policy_invalid_enabled_boolean_is_refused() {
        assert!(build_cors_policy(&snapshot(&[("cors_enabled", "yes-maybe")])).is_err());
        const {
            assert!(!DEFAULT_CORS_ENABLED);
        };
    }

    #[test]
    fn runtime_policy_invalid_max_age_is_refused() {
        assert!(
            build_cors_policy(&snapshot(&[
                ("cors_enabled", "true"),
                (CORS_MAX_AGE_SECS_KEY, "abc"),
            ]))
            .is_err()
        );
    }

    #[test]
    fn runtime_policy_invalid_origin_config_is_refused() {
        assert!(
            build_cors_policy(&snapshot(&[
                ("cors_enabled", "true"),
                (
                    CORS_ALLOWED_ORIGINS_KEY,
                    r#"["https://app.example.com/path"]"#
                ),
            ]))
            .is_err()
        );
    }

    #[test]
    fn runtime_policy_wildcard_with_credentials_is_refused() {
        assert!(
            build_cors_policy(&snapshot(&[
                ("cors_enabled", "true"),
                (CORS_ALLOWED_ORIGINS_KEY, r#"["*"]"#),
                (CORS_ALLOW_CREDENTIALS_KEY, "true"),
            ]))
            .is_err()
        );
    }

    #[test]
    fn cors_origins_type_round_trips_canonical_json() {
        let parsed: CorsOrigins =
            r#"["https://b.example.com", " https://A.example.com/ ", "https://b.example.com"]"#
                .parse()
                .unwrap();
        assert_eq!(
            parsed.to_string(),
            r#"["https://a.example.com","https://b.example.com"]"#
        );
    }

    #[test]
    fn write_checks_keep_keys_and_redact_values() {
        use super::{check_credentials_against_origins, check_origins_against_credentials};
        use aster_forge_config::ConfigValueProblem;
        use aster_forge_config::system::SyncConfigSnapshot;

        let empty = SyncConfigSnapshot::<super::Product>::from_configs(Vec::new());
        let marker = "secret-origin-marker";
        let error = check_origins_against_credentials(
            &empty,
            CORS_ALLOWED_ORIGINS_KEY,
            &format!(r#"["not-a-url-{marker}"]"#),
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::InvalidTypedValue { key, .. } if key == CORS_ALLOWED_ORIGINS_KEY
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains(marker));
        let source = std::error::Error::source(&error).expect("the parse error is the source");
        assert!(!source.to_string().contains(marker));

        let error = check_credentials_against_origins(
            &empty,
            CORS_ALLOW_CREDENTIALS_KEY,
            "secret-boolean-marker",
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::InvalidValue {
                    key,
                    problem: ConfigValueProblem::NotBoolean,
                } if key == CORS_ALLOW_CREDENTIALS_KEY
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("config {CORS_ALLOW_CREDENTIALS_KEY} must be 'true' or 'false'")
        );

        let invalid_sibling = snapshot(&[(CORS_ALLOW_CREDENTIALS_KEY, "secret-bool-marker")]);
        let error = check_origins_against_credentials(
            &invalid_sibling,
            CORS_ALLOWED_ORIGINS_KEY,
            r#"["https://app.example.com"]"#,
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::InvalidTypedValue { key, .. }
                    if key == CORS_ALLOW_CREDENTIALS_KEY
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("secret-bool-marker"));
        let source = std::error::Error::source(&error).expect("the parse error is the source");
        assert!(!source.to_string().contains("secret-bool-marker"));
    }
}
