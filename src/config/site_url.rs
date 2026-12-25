//! 配置子模块：`site_url`。

use crate::config::RuntimeConfig;
use crate::config::cors;
use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

pub use crate::config::definitions::PUBLIC_SITE_URL_KEY;

/// The request's origin as the client-address middleware resolved it from the
/// connection and trusted proxies, never from a client-supplied forwarding header.
///
/// # Errors
///
/// An internal error when `ClientAddressMiddleware` is not installed.
pub fn request_origin(req: &actix_web::HttpRequest) -> Result<RequestOrigin> {
    use actix_web::HttpMessage as _;
    req.extensions()
        .get::<RequestOrigin>()
        .cloned()
        .ok_or_else(|| AsterError::internal_error("ClientAddressMiddleware is not installed"))
}

/// The configured public origins as Forge's typed [`PublicSiteOrigins`].
///
/// Invalid stored entries are skipped with a warning by [`public_site_urls`].
pub fn public_site_origins(runtime_config: &RuntimeConfig) -> PublicSiteOrigins {
    let origins = public_site_urls(runtime_config);
    match serde_json::to_string(&origins) {
        Ok(json) => json.parse::<PublicSiteOrigins>().unwrap_or_default(),
        Err(_) => PublicSiteOrigins::default(),
    }
}

/// The configured public origin matching `request_origin`, else the first configured
/// origin; `None` when none is configured.
pub fn public_origin_for_request(
    runtime_config: &RuntimeConfig,
    request_origin: &RequestOrigin,
) -> Option<String> {
    public_site_origins(runtime_config)
        .for_request(request_origin)
        .map(|origin| origin.as_str().to_string())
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

/// Validates a stored `public_site_url` JSON array and returns its canonical
/// serialized form: trimmed, deduplicated, browser-style origin strings.
pub fn normalize_public_site_url_config_value(value: &str) -> Result<String> {
    let origins = parse_public_site_url_value(value)?;
    serde_json::to_string(&origins).map_aster_err_ctx(
        "failed to serialize public_site_url origins",
        AsterError::internal_error,
    )
}

fn parse_public_site_url_entries(value: &str) -> Result<Vec<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AsterError::validation_error(
            "public_site_url must be a JSON array of origins",
        ));
    }

    let entries = serde_json::from_str::<Vec<String>>(trimmed).map_err(|err| {
        AsterError::validation_error(format!(
            "public_site_url must be a JSON array of origins: {err}"
        ))
    })?;

    Ok(entries
        .into_iter()
        .map(|origin| origin.trim().to_string())
        .filter(|origin| !origin.is_empty())
        .collect())
}

fn parse_public_site_url_origin(origin: &str) -> Result<String> {
    if origin.contains('*') {
        return Err(AsterError::validation_error(
            "public_site_url does not support wildcard origins",
        ));
    }

    let validated = cors::normalize_origin(origin, false).map_err(|err| {
        AsterError::validation_error(format!(
            "invalid public_site_url origin '{origin}': {}",
            err.message()
        ))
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
    let trimmed = value.trim();
    let mut origins = Vec::new();
    for origin in parse_public_site_url_entries(trimmed)? {
        let normalized = parse_public_site_url_origin(&origin)?;
        if !origins.contains(&normalized) {
            origins.push(normalized);
        }
    }

    Ok(origins)
}

/// Raw stored `public_site_url` value, or `None` when missing or blank.
pub fn public_site_url_config_value(runtime_config: &RuntimeConfig) -> Option<String> {
    runtime_config
        .get(PUBLIC_SITE_URL_KEY)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// All configured public origins, in stored order.
///
/// Invalid entries and unparseable stored values are skipped with a warning
/// instead of failing requests.
pub fn public_site_urls(runtime_config: &RuntimeConfig) -> Vec<String> {
    let Some(value) = public_site_url_config_value(runtime_config) else {
        return Vec::new();
    };

    let entries = match parse_public_site_url_entries(&value) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                error = %err,
                key = PUBLIC_SITE_URL_KEY,
                "invalid runtime public_site_url config; ignoring configured public origins"
            );
            return Vec::new();
        }
    };

    let mut origins = Vec::new();
    for origin in entries {
        match parse_public_site_url_origin(&origin) {
            Ok(normalized) => {
                if !origins.contains(&normalized) {
                    origins.push(normalized);
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    key = PUBLIC_SITE_URL_KEY,
                    entry = %origin,
                    "invalid runtime public_site_url origin; ignoring entry"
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

/// Picks the public origin matching the incoming request when the request's
/// own origin is configured; otherwise falls back to the first configured
/// origin, so absolute links never echo attacker-controlled hosts.
pub fn public_site_url_for_request(
    runtime_config: &RuntimeConfig,
    scheme: &str,
    host: &str,
) -> Option<String> {
    let origins = public_site_urls(runtime_config);
    if origins.is_empty() {
        return None;
    }

    let request_origin = parse_public_site_url_origin(&format!("{scheme}://{host}")).ok();
    if let Some(request_origin) = request_origin
        && origins.iter().any(|origin| origin == &request_origin)
    {
        return Some(request_origin);
    }

    origins.into_iter().next()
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
    use super::{
        PUBLIC_SITE_URL_KEY, normalize_public_site_url_config_value, parse_public_site_url_value,
        public_app_url, public_app_url_for_origin, public_app_url_for_request, public_site_url,
        public_site_url_for_request, public_site_urls,
    };
    use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
    use crate::config::RuntimeConfig;
    use aster_forge_db::system_config;
    use chrono::Utc;

    fn config_model(key: &str, value: &str) -> system_config::Model {
        system_config::Model {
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
            public_site_url_for_request(&runtime_config, "https", "evil.example.com").as_deref(),
            Some("https://drive.example.com")
        );
        assert_eq!(
            public_app_url_for_request(&runtime_config, "pv/token", "https", "panel.example.com")
                .as_deref(),
            Some("https://panel.example.com/pv/token")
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
    }
}
