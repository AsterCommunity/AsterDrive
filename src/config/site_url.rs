//! Trusted public site origins (`public_site_url`) and derived public URL helpers.

use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_utils::url::{OriginWildcard, PublicSiteOrigins, RequestOrigin};

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_SITE, Product};
use crate::config::settings::{SettingValueError, SettingValueProblem};
use crate::errors::{AsterError, Result};

aster_forge_config::define_config_group! {
    /// The site origin settings.
    pub group Site: ConfigGroup<Product>;
    /// Trusted public HTTP(S) frontend origins as a JSON string array.
    pub const PUBLIC_SITE_URL: PublicSiteUrls = ("public_site_url", PublicSiteUrls::default)
        .i18n("settings_item_public_site_url_label", "settings_item_public_site_url_desc")
        .in_category(CONFIG_CATEGORY_SITE)
        .described("Trusted public HTTP(S) frontend origins as a JSON string array. They are used to generate share, preview, WebDAV, WOPI, and callback URLs, and they also extend exact-match trusted frontend origins for cookie-authenticated same-site CSRF checks. This is separate from CORS and mainly affects same-site subdomain deployments; do not add domains you do not control. The first origin is the fallback");
}

/// Key of [`PUBLIC_SITE_URL`].
pub const PUBLIC_SITE_URL_KEY: &str = PUBLIC_SITE_URL.key();

/// The request's origin as the client-address middleware resolved it from the
/// connection and trusted proxies, never from a client-supplied forwarding header.
///
/// # Errors
/// An internal error when `ClientAddressMiddleware` is not installed.
pub fn request_origin(req: &actix_web::HttpRequest) -> Result<RequestOrigin> {
    use actix_web::HttpMessage as _;
    req.extensions()
        .get::<RequestOrigin>()
        .cloned()
        .ok_or_else(|| AsterError::internal_error("ClientAddressMiddleware is not installed"))
}

/// The configured public origins as Forge's typed [`PublicSiteOrigins`].
pub fn public_site_origins(runtime_config: &RuntimeConfig) -> PublicSiteOrigins {
    PublicSiteOrigins::try_from(public_site_urls(runtime_config)).unwrap_or_default()
}

/// The configured public origin matching `request_origin` by host and port, else the first
/// configured origin; `None` when none is configured.
pub fn public_origin_for_request(
    runtime_config: &RuntimeConfig,
    request_origin: &RequestOrigin,
) -> Option<String> {
    pick_configured_origin(runtime_config, |candidate| request_origin.is(candidate))
}

/// Absolute URL for `path` on the public origin configured for `request_origin`.
pub fn public_app_url_for_origin(
    runtime_config: &RuntimeConfig,
    path: &str,
    request_origin: &RequestOrigin,
) -> Option<String> {
    let base = public_origin_for_request(runtime_config, request_origin)?;
    Some(join_origin_and_path(&base, path))
}

/// [`public_app_url_for_origin`] degrading to the bare `path` when no origin is configured.
pub fn public_app_url_or_path_for_origin(
    runtime_config: &RuntimeConfig,
    path: &str,
    request_origin: &RequestOrigin,
) -> String {
    public_app_url_for_origin(runtime_config, path, request_origin)
        .unwrap_or_else(|| path.to_string())
}

/// Trusted public site origins in configured order, stored as a JSON string array of origins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicSiteUrls(Vec<String>);

impl PublicSiteUrls {
    /// The origins in configured order.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl FromStr for PublicSiteUrls {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        parse_origins(value)
            .map(Self)
            .map_err(|problem| SettingValueError::new(PUBLIC_SITE_URL_KEY, problem))
    }
}

impl fmt::Display for PublicSiteUrls {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        serde_json::to_string(&self.0)
            .map_err(|_| fmt::Error)
            .and_then(|json| formatter.write_str(&json))
    }
}

impl SettingValue for PublicSiteUrls {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

/// Validates a stored `public_site_url` JSON array and returns its canonical
/// serialized form: trimmed, deduplicated, browser-style origin strings.
pub fn normalize_public_site_url_config_value(value: &str) -> Result<String> {
    let origins = parse_public_site_url_value(value)?;
    serde_json::to_string(&origins)
        .map_err(|_| AsterError::internal_error("failed to serialize public_site_url origins"))
}

fn parse_origins(value: &str) -> std::result::Result<Vec<String>, SettingValueProblem> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(SettingValueProblem::InvalidOriginList);
    }
    let entries = serde_json::from_str::<Vec<String>>(trimmed)
        .map_err(|_| SettingValueProblem::InvalidOriginList)?;
    let mut origins = Vec::new();
    for (index, origin) in entries.iter().enumerate() {
        let trimmed = origin.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = normalize_public_site_origin(trimmed)
            .map_err(|_| SettingValueProblem::InvalidOrigin { index })?;
        if !origins.contains(&normalized) {
            origins.push(normalized);
        }
    }
    Ok(origins)
}

fn normalize_public_site_origin(origin: &str) -> Result<String> {
    if origin.contains('*') {
        return Err(AsterError::validation_error(
            "public_site_url does not support wildcard origins",
        ));
    }
    let validated = aster_forge_utils::url::normalize_origin(origin, OriginWildcard::Refused)
        .map_err(|error| {
            AsterError::validation_error(format!("invalid public_site_url origin: {error}"))
        })?;
    // Preserve the strict origin-only validation above; URL origin serialization
    // additionally removes default ports and normalizes IPv6 as browsers do.
    url::Url::parse(&validated)
        .map(|url| url.origin().ascii_serialization())
        .map_err(|_| AsterError::validation_error("invalid public_site_url origin"))
}

/// Parses a `public_site_url` value into normalized origin strings.
///
/// Unlike the runtime reader, any invalid entry fails instead of being
/// skipped; entries keep their configured order and are deduplicated.
pub fn parse_public_site_url_value(value: &str) -> Result<Vec<String>> {
    parse_origins(value).map_err(|problem| {
        AsterError::validation_error(format!(
            "public_site_url must be a valid origin list: {problem}"
        ))
    })
}

/// Raw stored `public_site_url` value, or `None` when missing, blank, or empty.
pub fn public_site_url_config_value(runtime_config: &RuntimeConfig) -> Option<String> {
    match PUBLIC_SITE_URL.read(runtime_config.values()) {
        Ok(origins) if !origins.as_slice().is_empty() => Some(origins.to_string()),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(
                key = PUBLIC_SITE_URL_KEY,
                error = %error,
                "invalid runtime public_site_url config; ignoring configured public origins"
            );
            None
        }
    }
}

/// All configured public origins, in stored order.
///
/// Invalid stored values fall back to no origins with a warning instead of failing requests;
/// startup validation refuses them separately. A malformed list is ignored as a whole, while a
/// valid list keeps every valid entry and skips invalid ones individually.
pub fn public_site_urls(runtime_config: &RuntimeConfig) -> Vec<String> {
    runtime_config
        .get(PUBLIC_SITE_URL_KEY)
        .map(|value| runtime_public_site_urls(&value))
        .unwrap_or_default()
}

fn runtime_public_site_urls(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    let entries = if trimmed.is_empty() {
        None
    } else {
        serde_json::from_str::<Vec<String>>(trimmed).ok()
    };
    let Some(entries) = entries else {
        tracing::warn!(
            key = PUBLIC_SITE_URL_KEY,
            "invalid runtime public_site_url config; ignoring configured public origins"
        );
        return Vec::new();
    };

    let mut origins = Vec::new();
    for (index, origin) in entries.iter().enumerate() {
        let trimmed = origin.trim();
        if trimmed.is_empty() {
            continue;
        }
        match normalize_public_site_origin(trimmed) {
            Ok(normalized) => {
                if !origins.contains(&normalized) {
                    origins.push(normalized);
                }
            }
            Err(error) => {
                tracing::warn!(
                    key = PUBLIC_SITE_URL_KEY,
                    index,
                    error = %error,
                    "ignoring invalid runtime public_site_url entry"
                );
            }
        }
    }
    origins
}

/// The first configured public origin, or `None` when none is configured.
pub fn public_site_url(runtime_config: &RuntimeConfig) -> Option<String> {
    public_site_urls(runtime_config).into_iter().next()
}

/// The configured origin matching the request's authority, else the first configured origin;
/// `None` when none is configured.
fn pick_configured_origin(
    runtime_config: &RuntimeConfig,
    matches: impl Fn(&str) -> bool,
) -> Option<String> {
    let origins = public_site_urls(runtime_config);
    if origins.is_empty() {
        return None;
    }
    origins
        .iter()
        .find(|origin| {
            request_origin_candidates(origin)
                .iter()
                .any(|candidate| matches(candidate))
        })
        .or_else(|| origins.first())
        .cloned()
}

/// Normalized request origins that name the same configured host and port as `configured_origin`
/// under either scheme.
///
/// A TLS-terminating reverse proxy may reach the backend over `http`, so the requested scheme
/// is not trusted to select the configured origin; the configured origin is matched by its
/// authority instead, with default ports normalized the way browsers serialize them.
fn request_origin_candidates(configured_origin: &str) -> Vec<String> {
    let Some((scheme, authority)) = configured_origin.split_once("://") else {
        return Vec::new();
    };
    let Some((host, port)) = split_authority(authority) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut push = |candidate: String| {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    match (scheme, port) {
        ("https", None) => {
            push(format!("https://{host}"));
            push(format!("http://{host}"));
            // `Host: host:443` reaches a backend that detected `http` as `http://host:443`.
            push(format!("http://{host}:443"));
        }
        ("http", None) => {
            push(format!("http://{host}"));
            push(format!("https://{host}"));
            push(format!("https://{host}:80"));
        }
        (_, Some(port)) => {
            push(format!("http://{host}:{port}"));
            push(format!("https://{host}:{port}"));
            if port == 80 {
                push(format!("http://{host}"));
            }
            if port == 443 {
                push(format!("https://{host}"));
            }
        }
        _ => {}
    }
    candidates
}

/// Splits a normalized origin authority into its host (IPv6 brackets kept) and optional port.
fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host_end = end.saturating_add(2);
        let host = authority.get(..host_end)?;
        let remainder = authority.get(host_end..)?;
        if remainder.is_empty() {
            return Some((host, None));
        }
        let port = remainder.strip_prefix(':')?.parse().ok()?;
        return Some((host, Some(port)));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host, Some(port.parse().ok()?))),
        None => Some((authority, None)),
    }
}

/// Picks the public origin whose authority matches the incoming request, ignoring the request
/// scheme, else falls back to the first configured origin. Only configured origins are returned,
/// so absolute links never echo attacker-controlled hosts or forwarding headers.
pub fn public_site_url_for_request(
    runtime_config: &RuntimeConfig,
    scheme: &str,
    host: &str,
) -> Option<String> {
    let request_origin = normalize_public_site_origin(&format!("{scheme}://{host}")).ok();
    pick_configured_origin(runtime_config, |candidate| {
        request_origin.as_deref() == Some(candidate)
    })
}

/// Absolute URL for `path` on the first configured public origin, or `None`
/// when no origin is configured.
pub fn public_app_url(runtime_config: &RuntimeConfig, path: &str) -> Option<String> {
    let base = public_site_url(runtime_config)?;
    Some(join_origin_and_path(&base, path))
}

/// Like [`public_app_url`], but prefers the origin matching the incoming
/// request (see [`public_site_url_for_request`]).
pub fn public_app_url_for_request(
    runtime_config: &RuntimeConfig,
    path: &str,
    scheme: &str,
    host: &str,
) -> Option<String> {
    let base = public_site_url_for_request(runtime_config, scheme, host)?;
    Some(join_origin_and_path(&base, path))
}

/// [`public_app_url`] degrading to the bare `path` when no origin is
/// configured.
pub fn public_app_url_or_path(runtime_config: &RuntimeConfig, path: &str) -> String {
    public_app_url(runtime_config, path).unwrap_or_else(|| path.to_string())
}

/// [`public_app_url_for_request`] degrading to the bare `path` when no origin
/// is configured.
pub fn public_app_url_or_path_for_request(
    runtime_config: &RuntimeConfig,
    path: &str,
    scheme: &str,
    host: &str,
) -> String {
    public_app_url_for_request(runtime_config, path, scheme, host)
        .unwrap_or_else(|| path.to_string())
}

/// Joins an origin with an absolute `path`, adding the leading slash when the
/// caller omitted it.
pub fn join_origin_and_path(base: &str, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };

    format!("{base}{normalized_path}")
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::{
        PUBLIC_SITE_URL, PUBLIC_SITE_URL_KEY, normalize_public_site_url_config_value,
        parse_public_site_url_value, public_app_url, public_app_url_for_origin,
        public_app_url_for_request, public_origin_for_request, public_site_url,
        public_site_url_for_request, public_site_urls,
    };
    use crate::config::RuntimeConfig;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};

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
    fn public_origins_match_browser_serialization_and_deduplicate_default_ports() {
        assert_eq!(
            parse_public_site_url_value(
                r#"["https://DRIVE.example.test:443/","https://drive.example.test","http://drive.example.test:80","https://drive.example.test:8443","https://[2001:db8::1]:443","http://[::1]:8080"]"#,
            ).unwrap(),
            vec!["https://drive.example.test", "http://drive.example.test", "https://drive.example.test:8443", "https://[2001:db8::1]", "http://[::1]:8080"],
        );
    }

    #[test]
    fn normalize_public_site_url_accepts_empty_and_valid_origins() {
        assert!(normalize_public_site_url_config_value("   ").is_err());
        assert_eq!(
            normalize_public_site_url_config_value(r#"[" HTTPS://Drive.EXAMPLE.com/ "]"#).unwrap(),
            r#"["https://drive.example.com"]"#
        );
        assert_eq!(
            normalize_public_site_url_config_value(r#"["http://drive.example.com:8080"]"#).unwrap(),
            r#"["http://drive.example.com:8080"]"#
        );
    }

    #[test]
    fn normalize_public_site_url_accepts_ordered_origin_lists() {
        assert_eq!(
            normalize_public_site_url_config_value(
                r#"[" HTTPS://Drive.EXAMPLE.com/ ","https://Panel.example.com","https://drive.example.com"]"#
            )
            .unwrap(),
            r#"["https://drive.example.com","https://panel.example.com"]"#
        );
        assert_eq!(
            normalize_public_site_url_config_value(
                r#"["https://drive.example.com","https://panel.example.com"]"#
            )
            .unwrap(),
            r#"["https://drive.example.com","https://panel.example.com"]"#
        );
        assert_eq!(
            parse_public_site_url_value(
                r#"["https://drive.example.com","","https://api.example.com"]"#
            )
            .unwrap(),
            vec![
                "https://drive.example.com".to_string(),
                "https://api.example.com".to_string()
            ]
        );
    }

    #[test]
    fn normalize_public_site_url_rejects_paths_and_non_http_schemes() {
        assert!(
            normalize_public_site_url_config_value(r#"["https://drive.example.com/app"]"#).is_err()
        );
        assert!(normalize_public_site_url_config_value(r#"["ftp://drive.example.com"]"#).is_err());
        assert!(normalize_public_site_url_config_value(r#"["*.example.com"]"#).is_err());
        assert!(normalize_public_site_url_config_value(r#"["*"]"#).is_err());
        assert!(normalize_public_site_url_config_value(r#"["https://*.example.com"]"#).is_err());
        assert!(
            normalize_public_site_url_config_value(r#"["https://example.com:65536"]"#).is_err()
        );
        assert!(normalize_public_site_url_config_value(r#""https://drive.example.com""#).is_err());
    }

    #[test]
    fn public_app_url_joins_configured_origin_with_root_paths() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com"]"#,
        ));

        assert_eq!(
            public_site_url(&runtime_config).as_deref(),
            Some("https://drive.example.com")
        );
        assert_eq!(
            public_site_urls(&runtime_config),
            vec!["https://drive.example.com".to_string()]
        );
        assert_eq!(
            public_app_url(&runtime_config, "/pv/token/report.docx").as_deref(),
            Some("https://drive.example.com/pv/token/report.docx")
        );
    }

    #[test]
    fn public_site_url_for_request_uses_matching_configured_origin_only() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com"]"#,
        ));

        assert_eq!(
            public_site_url_for_request(&runtime_config, "https", "panel.example.com").as_deref(),
            Some("https://panel.example.com")
        );
        assert_eq!(
            public_site_url_for_request(&runtime_config, "https", "panel.example.com:443")
                .as_deref(),
            Some("https://panel.example.com")
        );
        assert_eq!(
            public_site_url_for_request(&runtime_config, "http", "panel.example.com").as_deref(),
            Some("https://panel.example.com")
        );
        assert_eq!(
            public_site_url_for_request(&runtime_config, "http", "panel.example.com:8443")
                .as_deref(),
            Some("https://drive.example.com")
        );
        assert_eq!(
            public_site_url_for_request(&runtime_config, "https", "evil.example.com").as_deref(),
            Some("https://drive.example.com")
        );
        assert_eq!(
            public_app_url_for_request(&runtime_config, "pv/token", "https", "panel.example.com")
                .as_deref(),
            Some("https://panel.example.com/pv/token")
        );

        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com:8443"]"#,
        ));
        assert_eq!(
            public_site_url_for_request(&runtime_config, "http", "panel.example.com:8443")
                .as_deref(),
            Some("https://panel.example.com:8443")
        );
        assert_eq!(
            public_site_url_for_request(&runtime_config, "http", "panel.example.com").as_deref(),
            Some("https://drive.example.com")
        );
    }

    #[test]
    fn public_urls_come_from_configuration_not_request_host_or_forwarded_headers() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com"]"#,
        ));
        let trusted = TrustedProxies::default();
        let peer = "192.0.2.10".parse().unwrap();
        let origin = |host: &str, forwarded_host: Option<&str>| {
            trusted.request_origin(
                peer,
                OriginFields {
                    scheme: Scheme::Http,
                    host: Some(host),
                    forwarded_proto: None,
                    forwarded_host,
                },
            )
        };
        assert_eq!(
            public_app_url_for_origin(
                &runtime_config,
                "/pv/token",
                &origin("panel.example.com", None)
            )
            .as_deref(),
            Some("https://panel.example.com/pv/token")
        );
        // An untrusted Host or Forwarded value selects no origin and never appears in a URL.
        assert_eq!(
            public_app_url_for_origin(
                &runtime_config,
                "/pv/token",
                &origin("evil.example.com", Some("evil.example.com"))
            )
            .as_deref(),
            Some("https://drive.example.com/pv/token")
        );
        assert_eq!(
            public_app_url_for_origin(
                &runtime_config,
                "/pv/token",
                &origin("drive.example.com", None)
            )
            .as_deref(),
            Some("https://drive.example.com/pv/token")
        );
        // A default https port in the request Host still names the configured panel origin.
        assert_eq!(
            public_app_url_for_origin(
                &runtime_config,
                "/pv/token",
                &origin("panel.example.com:443", None)
            )
            .as_deref(),
            Some("https://panel.example.com/pv/token")
        );
    }

    #[test]
    fn public_origin_for_request_matches_configured_authority_with_port() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com:8443"]"#,
        ));
        let trusted = TrustedProxies::default();
        let peer = "192.0.2.10".parse().unwrap();
        let origin = |host: &str| {
            trusted.request_origin(
                peer,
                OriginFields {
                    scheme: Scheme::Http,
                    host: Some(host),
                    forwarded_proto: None,
                    forwarded_host: None,
                },
            )
        };
        assert_eq!(
            public_origin_for_request(&runtime_config, &origin("panel.example.com:8443"))
                .as_deref(),
            Some("https://panel.example.com:8443")
        );
        assert_eq!(
            public_origin_for_request(&runtime_config, &origin("panel.example.com")).as_deref(),
            Some("https://drive.example.com")
        );
    }

    #[test]
    fn public_site_urls_ignores_invalid_runtime_entries_individually() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com/app","https://api.example.com"]"#,
        ));

        assert_eq!(
            public_site_urls(&runtime_config),
            vec![
                "https://drive.example.com".to_string(),
                "https://api.example.com".to_string(),
            ]
        );

        runtime_config.apply(config_model(
            PUBLIC_SITE_URL_KEY,
            r#"[" https://drive.example.com ","https://panel.example.com/app","https://drive.example.com","https://api.example.com"]"#,
        ));
        assert_eq!(
            public_site_urls(&runtime_config),
            vec![
                "https://drive.example.com".to_string(),
                "https://api.example.com".to_string(),
            ]
        );

        runtime_config.apply(config_model(PUBLIC_SITE_URL_KEY, "not a json list"));
        assert!(public_site_urls(&runtime_config).is_empty());
    }

    #[test]
    fn key_type_declares_string_array_shape() {
        use aster_forge_config::system::SettingValue;
        assert_eq!(
            <super::PublicSiteUrls as SettingValue>::VALUE_TYPE,
            ConfigValueType::StringArray
        );
        assert_eq!(PUBLIC_SITE_URL.key(), PUBLIC_SITE_URL_KEY);
    }
}
