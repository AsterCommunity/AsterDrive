//! Runtime branding settings: public title, description, favicon and wordmark URLs.

use aster_forge_validation::display::{DisplayText, PublicAssetUrl, TextBounds};

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_SITE, Product};
use crate::config::settings::read_or_default;
use crate::errors::{AsterError, Result};

aster_forge_config::define_config_group! {
    /// The public branding settings.
    pub group Branding: ConfigGroup<Product>;
    /// Public browser title used by anonymous and authenticated pages.
    pub const BRANDING_TITLE: DisplayText<BrandingTitle> = ("branding_title", || DisplayText::from_static("AsterDrive"))
        .i18n("settings_item_branding_title_label", "settings_item_branding_title_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Public browser title used by anonymous and authenticated pages");
    /// Public HTML description metadata exposed to anonymous pages.
    pub const BRANDING_DESCRIPTION: DisplayText<BrandingDescription> = ("branding_description", || DisplayText::from_static("Self-hosted cloud storage"))
        .i18n("settings_item_branding_description_label", "settings_item_branding_description_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Public HTML description metadata exposed to anonymous pages");
    /// Public favicon URL applied at runtime for anonymous and authenticated pages.
    pub const BRANDING_FAVICON_URL: PublicAssetUrl<BrandingFavicon> = ("branding_favicon_url", || PublicAssetUrl::from_static("/favicon.svg"))
        .i18n("settings_item_branding_favicon_url_label", "settings_item_branding_favicon_url_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Public favicon URL applied at runtime for anonymous and authenticated pages");
    /// Public site logo URL used on light surfaces such as headers and forms.
    pub const BRANDING_WORDMARK_DARK_URL: PublicAssetUrl<BrandingWordmarkDark> = ("branding_wordmark_dark_url", || PublicAssetUrl::from_static("/static/asterdrive/asterdrive-dark.svg"))
        .i18n("settings_item_branding_wordmark_dark_url_label", "settings_item_branding_wordmark_dark_url_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Public site logo URL used on light surfaces such as headers and forms");
    /// Public site logo URL used on dark surfaces such as the login hero panel.
    pub const BRANDING_WORDMARK_LIGHT_URL: PublicAssetUrl<BrandingWordmarkLight> = ("branding_wordmark_light_url", || PublicAssetUrl::from_static("/static/asterdrive/asterdrive-light.svg"))
        .i18n("settings_item_branding_wordmark_light_url_label", "settings_item_branding_wordmark_light_url_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Public site logo URL used on dark surfaces such as the login hero panel");
}

/// Key of [`BRANDING_TITLE`].
pub const BRANDING_TITLE_KEY: &str = BRANDING_TITLE.key();
/// Key of [`BRANDING_DESCRIPTION`].
pub const BRANDING_DESCRIPTION_KEY: &str = BRANDING_DESCRIPTION.key();
/// Key of [`BRANDING_FAVICON_URL`].
pub const BRANDING_FAVICON_URL_KEY: &str = BRANDING_FAVICON_URL.key();
/// Key of [`BRANDING_WORDMARK_DARK_URL`].
pub const BRANDING_WORDMARK_DARK_URL_KEY: &str = BRANDING_WORDMARK_DARK_URL.key();
/// Key of [`BRANDING_WORDMARK_LIGHT_URL`].
pub const BRANDING_WORDMARK_LIGHT_URL_KEY: &str = BRANDING_WORDMARK_LIGHT_URL.key();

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

/// Bounds of the branding title: trimmed display text up to 120 bytes.
pub enum BrandingTitle {}
impl TextBounds for BrandingTitle {
    const MAX_BYTES: usize = MAX_BRANDING_TITLE_LEN;
    const NAME: &'static str = BRANDING_TITLE_KEY;
}

/// Bounds of the branding description: trimmed display text up to 300 bytes.
pub enum BrandingDescription {}
impl TextBounds for BrandingDescription {
    const MAX_BYTES: usize = MAX_BRANDING_DESCRIPTION_LEN;
    const NAME: &'static str = BRANDING_DESCRIPTION_KEY;
}

/// Bounds of the public favicon URL.
pub enum BrandingFavicon {}
impl TextBounds for BrandingFavicon {
    const MAX_BYTES: usize = MAX_BRANDING_ASSET_URL_LEN;
    const NAME: &'static str = BRANDING_FAVICON_URL_KEY;
}

/// Bounds of the dark-surface wordmark URL.
pub enum BrandingWordmarkDark {}
impl TextBounds for BrandingWordmarkDark {
    const MAX_BYTES: usize = MAX_BRANDING_ASSET_URL_LEN;
    const NAME: &'static str = BRANDING_WORDMARK_DARK_URL_KEY;
}

/// Bounds of the dark-surface wordmark URL.
pub enum BrandingWordmarkLight {}
impl TextBounds for BrandingWordmarkLight {
    const MAX_BYTES: usize = MAX_BRANDING_ASSET_URL_LEN;
    const NAME: &'static str = BRANDING_WORDMARK_LIGHT_URL_KEY;
}

/// Normalizes a stored branding title: trims, strips control characters, and
/// enforces the 120-character display bound. Empty resets to the default.
pub fn normalize_title_config_value(value: &str) -> Result<String> {
    normalize_display_text::<BrandingTitle>(value)
}

/// Normalizes a stored branding description: trims, strips control characters,
/// and enforces the 300-character display bound.
pub fn normalize_description_config_value(value: &str) -> Result<String> {
    normalize_display_text::<BrandingDescription>(value)
}

/// Normalizes a stored favicon URL as a public asset URL (absolute path or
/// http/https origin-only URL, no scripts or relative references).
pub fn normalize_favicon_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url::<BrandingFavicon>(value)
}

/// Normalizes a stored dark-theme wordmark URL as a public asset URL.
pub fn normalize_wordmark_dark_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url::<BrandingWordmarkDark>(value)
}

/// Normalizes a stored light-theme wordmark URL as a public asset URL.
pub fn normalize_wordmark_light_url_config_value(value: &str) -> Result<String> {
    normalize_asset_url::<BrandingWordmarkLight>(value)
}

fn normalize_display_text<B: TextBounds>(value: &str) -> Result<String> {
    value
        .parse::<DisplayText<B>>()
        .map(|text| text.as_str().to_string())
        .map_err(AsterError::from)
}

fn normalize_asset_url<B: TextBounds>(value: &str) -> Result<String> {
    value
        .parse::<PublicAssetUrl<B>>()
        .map(|url| url.as_str().to_string())
        .map_err(AsterError::from)
}

/// Effective branding title: the normalized runtime value, or
/// [`DEFAULT_BRANDING_TITLE`] when it is missing, blank, or invalid.
pub fn title_or_default(runtime_config: &RuntimeConfig) -> String {
    let value = read_or_default(runtime_config, &BRANDING_TITLE);
    let text = value.as_str();
    if text.is_empty() {
        DEFAULT_BRANDING_TITLE.to_string()
    } else {
        text.to_string()
    }
}

/// Effective branding description: the normalized runtime value, or
/// [`DEFAULT_BRANDING_DESCRIPTION`] when it is missing, blank, or invalid.
pub fn description_or_default(runtime_config: &RuntimeConfig) -> String {
    let value = read_or_default(runtime_config, &BRANDING_DESCRIPTION);
    let text = value.as_str();
    if text.is_empty() {
        DEFAULT_BRANDING_DESCRIPTION.to_string()
    } else {
        text.to_string()
    }
}

/// Effective favicon URL, or [`DEFAULT_BRANDING_FAVICON_URL`] when the runtime
/// value is missing, blank, or invalid.
pub fn favicon_url_or_default(runtime_config: &RuntimeConfig) -> String {
    let value = read_or_default(runtime_config, &BRANDING_FAVICON_URL);
    let text = value.as_str();
    if text.is_empty() {
        DEFAULT_BRANDING_FAVICON_URL.to_string()
    } else {
        text.to_string()
    }
}

/// Effective dark-theme wordmark URL, or [`DEFAULT_BRANDING_WORDMARK_DARK_URL`]
/// when the runtime value is missing, blank, or invalid.
pub fn wordmark_dark_url_or_default(runtime_config: &RuntimeConfig) -> String {
    let value = read_or_default(runtime_config, &BRANDING_WORDMARK_DARK_URL);
    let text = value.as_str();
    if text.is_empty() {
        DEFAULT_BRANDING_WORDMARK_DARK_URL.to_string()
    } else {
        text.to_string()
    }
}

/// Effective light-theme wordmark URL, or [`DEFAULT_BRANDING_WORDMARK_LIGHT_URL`]
/// when the runtime value is missing, blank, or invalid.
pub fn wordmark_light_url_or_default(runtime_config: &RuntimeConfig) -> String {
    let value = read_or_default(runtime_config, &BRANDING_WORDMARK_LIGHT_URL);
    let text = value.as_str();
    if text.is_empty() {
        DEFAULT_BRANDING_WORDMARK_LIGHT_URL.to_string()
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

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
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_SITE.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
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
    fn invalid_branding_title_is_refused_and_keeps_the_default() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(BRANDING_TITLE_KEY, "  My\r\n\tDrive\u{7}  "));

        assert_eq!(title_or_default(&runtime_config), DEFAULT_BRANDING_TITLE);
    }
}
