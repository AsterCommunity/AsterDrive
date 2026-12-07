//! 配置子模块：`branding`。

use crate::config::RuntimeConfig;
use crate::errors::{AsterError, Result};

pub use crate::config::definitions::{
    BRANDING_DESCRIPTION_KEY, BRANDING_FAVICON_URL_KEY, BRANDING_TITLE_KEY,
    BRANDING_WORDMARK_DARK_URL_KEY, BRANDING_WORDMARK_LIGHT_URL_KEY,
};

/// Default site title shown in the UI and page metadata.
pub const DEFAULT_BRANDING_TITLE: &str = "AsterDrive";
/// Default site description shown in page metadata.
pub const DEFAULT_BRANDING_DESCRIPTION: &str = "Self-hosted cloud storage";
/// Default favicon URL: a static asset served from this deployment.
pub const DEFAULT_BRANDING_FAVICON_URL: &str = "/favicon.svg";
/// Default dark-theme wordmark URL: a static asset served from this deployment.
pub const DEFAULT_BRANDING_WORDMARK_DARK_URL: &str = "/static/asterdrive/asterdrive-dark.svg";
/// Default light-theme wordmark URL: a static asset served from this deployment.
pub const DEFAULT_BRANDING_WORDMARK_LIGHT_URL: &str = "/static/asterdrive/asterdrive-light.svg";

const MAX_BRANDING_TITLE_LEN: usize = 120;
const MAX_BRANDING_DESCRIPTION_LEN: usize = 300;
const MAX_BRANDING_ASSET_URL_LEN: usize = 2048;

/// Normalizes a stored branding title: trims, strips control characters, and
/// enforces the 120-character display bound. Empty resets to the default.
pub fn normalize_title_config_value(value: &str) -> Result<String> {
    aster_forge_validation::display::normalize_bounded_display_text(
        "branding_title",
        value,
        MAX_BRANDING_TITLE_LEN,
    )
    .map_err(AsterError::from)
}

/// Normalizes a stored branding description: trims, strips control characters,
/// and enforces the 300-character display bound.
pub fn normalize_description_config_value(value: &str) -> Result<String> {
    aster_forge_validation::display::normalize_bounded_display_text(
        "branding_description",
        value,
        MAX_BRANDING_DESCRIPTION_LEN,
    )
    .map_err(AsterError::from)
}

/// Normalizes a stored favicon URL as a public asset URL (absolute path or
/// http/https origin-only URL, no scripts or relative references).
pub fn normalize_favicon_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url_config_value(BRANDING_FAVICON_URL_KEY, value)
}

/// Normalizes a stored dark-theme wordmark URL as a public asset URL.
pub fn normalize_wordmark_dark_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url_config_value(BRANDING_WORDMARK_DARK_URL_KEY, value)
}

/// Normalizes a stored light-theme wordmark URL as a public asset URL.
pub fn normalize_wordmark_light_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url_config_value(BRANDING_WORDMARK_LIGHT_URL_KEY, value)
}

/// Effective branding title: the normalized runtime value, or
/// [`DEFAULT_BRANDING_TITLE`] when it is missing, blank, or invalid.
pub fn title_or_default(runtime_config: &RuntimeConfig) -> String {
    aster_forge_validation::display::display_text_or_default(
        runtime_config.get(BRANDING_TITLE_KEY),
        DEFAULT_BRANDING_TITLE,
        "branding_title",
        MAX_BRANDING_TITLE_LEN,
    )
}

/// Effective branding description: the normalized runtime value, or
/// [`DEFAULT_BRANDING_DESCRIPTION`] when it is missing, blank, or invalid.
pub fn description_or_default(runtime_config: &RuntimeConfig) -> String {
    aster_forge_validation::display::display_text_or_default(
        runtime_config.get(BRANDING_DESCRIPTION_KEY),
        DEFAULT_BRANDING_DESCRIPTION,
        "branding_description",
        MAX_BRANDING_DESCRIPTION_LEN,
    )
}

/// Effective favicon URL, or [`DEFAULT_BRANDING_FAVICON_URL`] when the runtime
/// value is missing, blank, or invalid.
pub fn favicon_url_or_default(runtime_config: &RuntimeConfig) -> String {
    asset_url_or_default(
        runtime_config,
        BRANDING_FAVICON_URL_KEY,
        DEFAULT_BRANDING_FAVICON_URL,
    )
}

/// Effective dark-theme wordmark URL, or
/// [`DEFAULT_BRANDING_WORDMARK_DARK_URL`] when the runtime value is missing,
/// blank, or invalid.
pub fn wordmark_dark_url_or_default(runtime_config: &RuntimeConfig) -> String {
    asset_url_or_default(
        runtime_config,
        BRANDING_WORDMARK_DARK_URL_KEY,
        DEFAULT_BRANDING_WORDMARK_DARK_URL,
    )
}

/// Effective light-theme wordmark URL, or
/// [`DEFAULT_BRANDING_WORDMARK_LIGHT_URL`] when the runtime value is missing,
/// blank, or invalid.
pub fn wordmark_light_url_or_default(runtime_config: &RuntimeConfig) -> String {
    asset_url_or_default(
        runtime_config,
        BRANDING_WORDMARK_LIGHT_URL_KEY,
        DEFAULT_BRANDING_WORDMARK_LIGHT_URL,
    )
}

fn normalize_asset_url_config_value(field_name: &str, value: &str) -> Result<String> {
    aster_forge_validation::display::normalize_public_asset_url(
        field_name,
        value,
        MAX_BRANDING_ASSET_URL_LEN,
    )
    .map_err(AsterError::from)
}

fn asset_url_or_default(runtime_config: &RuntimeConfig, key: &str, default: &str) -> String {
    aster_forge_validation::display::public_asset_url_or_default(runtime_config.get(key), default)
}

#[cfg(test)]
mod tests {
    use super::{
        BRANDING_DESCRIPTION_KEY, BRANDING_FAVICON_URL_KEY, BRANDING_TITLE_KEY,
        BRANDING_WORDMARK_DARK_URL_KEY, BRANDING_WORDMARK_LIGHT_URL_KEY,
        DEFAULT_BRANDING_DESCRIPTION, DEFAULT_BRANDING_FAVICON_URL, DEFAULT_BRANDING_TITLE,
        DEFAULT_BRANDING_WORDMARK_DARK_URL, DEFAULT_BRANDING_WORDMARK_LIGHT_URL,
        description_or_default, favicon_url_or_default, normalize_favicon_url_config_value,
        normalize_title_config_value, normalize_wordmark_dark_url_config_value,
        normalize_wordmark_light_url_config_value, title_or_default, wordmark_dark_url_or_default,
        wordmark_light_url_or_default,
    };
    use crate::config::RuntimeConfig;
    use aster_forge_config::SystemConfigEntry;
    use aster_forge_utils::time::{Clock as _, SystemClock};
    use chrono::Utc;

    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: aster_forge_config::ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: aster_forge_config::ConfigSource::System,
            visibility: aster_forge_config::ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_SITE.to_string(),
            description: "test".to_string(),
            updated_at: SystemClock.now(),
            updated_by: None,
        }
    }

    #[test]
    fn title_and_description_trim_and_allow_empty_for_default_reset() {
        assert_eq!(
            normalize_title_config_value("  My Drive  ").unwrap(),
            "My Drive"
        );
        assert_eq!(
            super::normalize_description_config_value("  Private cloud  ").unwrap(),
            "Private cloud"
        );
        assert_eq!(normalize_title_config_value("   ").unwrap(), "");
    }

    #[test]
    fn branding_asset_urls_reject_whitespace_and_trims() {
        assert_eq!(
            normalize_favicon_url_config_value("  /assets/icon.svg?v=1  ").unwrap(),
            "/assets/icon.svg?v=1"
        );
        assert_eq!(
            normalize_wordmark_dark_url_config_value("  /assets/wordmark-dark.svg  ").unwrap(),
            "/assets/wordmark-dark.svg"
        );
        assert_eq!(
            normalize_wordmark_light_url_config_value("  /assets/wordmark-light.svg  ").unwrap(),
            "/assets/wordmark-light.svg"
        );
        assert!(normalize_favicon_url_config_value("https://cdn.example.com/icon 1.svg").is_err());
        assert!(normalize_favicon_url_config_value("javascript:alert(1)").is_err());
        assert!(normalize_favicon_url_config_value("icons/favicon.svg").is_err());
        assert!(normalize_wordmark_dark_url_config_value("assets/wordmark-dark.svg").is_err());
        assert!(normalize_wordmark_light_url_config_value("javascript:alert(1)").is_err());
    }

    #[test]
    fn effective_branding_values_fall_back_when_missing_or_blank() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(title_or_default(&runtime_config), DEFAULT_BRANDING_TITLE);
        assert_eq!(
            description_or_default(&runtime_config),
            DEFAULT_BRANDING_DESCRIPTION
        );
        assert_eq!(
            favicon_url_or_default(&runtime_config),
            DEFAULT_BRANDING_FAVICON_URL
        );
        assert_eq!(
            wordmark_dark_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_DARK_URL
        );
        assert_eq!(
            wordmark_light_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_LIGHT_URL
        );

        runtime_config.apply(config_model(BRANDING_TITLE_KEY, "  "));
        runtime_config.apply(config_model(BRANDING_DESCRIPTION_KEY, "  "));
        runtime_config.apply(config_model(BRANDING_FAVICON_URL_KEY, " "));
        runtime_config.apply(config_model(BRANDING_WORDMARK_DARK_URL_KEY, " "));
        runtime_config.apply(config_model(BRANDING_WORDMARK_LIGHT_URL_KEY, " "));

        assert_eq!(title_or_default(&runtime_config), DEFAULT_BRANDING_TITLE);
        assert_eq!(
            description_or_default(&runtime_config),
            DEFAULT_BRANDING_DESCRIPTION
        );
        assert_eq!(
            favicon_url_or_default(&runtime_config),
            DEFAULT_BRANDING_FAVICON_URL
        );
        assert_eq!(
            wordmark_dark_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_DARK_URL
        );
        assert_eq!(
            wordmark_light_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_LIGHT_URL
        );

        runtime_config.apply(config_model(
            BRANDING_FAVICON_URL_KEY,
            "javascript:alert(1)",
        ));
        runtime_config.apply(config_model(
            BRANDING_WORDMARK_DARK_URL_KEY,
            "javascript:alert(1)",
        ));
        runtime_config.apply(config_model(
            BRANDING_WORDMARK_LIGHT_URL_KEY,
            "wordmark-light.svg",
        ));
        assert_eq!(
            favicon_url_or_default(&runtime_config),
            DEFAULT_BRANDING_FAVICON_URL
        );
        assert_eq!(
            wordmark_dark_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_DARK_URL
        );
        assert_eq!(
            wordmark_light_url_or_default(&runtime_config),
            DEFAULT_BRANDING_WORDMARK_LIGHT_URL
        );
    }

    #[test]
    fn effective_branding_title_strips_control_chars_from_runtime_value() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(BRANDING_TITLE_KEY, "  My\r\n\tDrive\u{7}  "));

        assert_eq!(title_or_default(&runtime_config), "MyDrive");
    }
}
