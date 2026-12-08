//! How environment overrides reach the configuration's fields.

use super::*;
use crate::config::loader::environment_source;

/// The default configuration file overridden by `variables`, the order the loader applies them
/// in.
fn from_environment(variables: &[(&str, &str)]) -> Config {
    let file = toml::to_string(&Config::default()).unwrap();
    let environment = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<std::collections::HashMap<_, _>>();
    config::Config::builder()
        .add_source(config::File::from_str(&file, config::FileFormat::Toml))
        .add_source(environment_source().source(Some(environment)))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap()
}

#[test]
fn string_settings_keep_the_environment_value_as_written() {
    let config = from_environment(&[
        ("ASTER__AUTH__SHARE_COOKIE_SECRET", "007123"),
        ("ASTER__AUTH__DIRECT_LINK_SECRET", "1.50"),
        ("ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET", "TRUE"),
        (
            "ASTER__DATABASE__URL__BASE_URL",
            "postgres://db.internal:5432/asterdrive",
        ),
        ("ASTER__DATABASE__URL__PASSWORD", "007123"),
    ]);

    assert_eq!(config.auth.share_cookie_secret, "007123");
    assert_eq!(config.auth.direct_link_secret, "1.50");
    assert_eq!(config.auth.webdav_auth_cache_secret, "TRUE");
    // The credentials form is an untagged enum: a value parsed into a number would match no
    // variant.
    assert!(matches!(
        config.database.url,
        Some(aster_forge_db::DatabaseUrl::Credentials { ref password, .. })
            if password.as_deref() == Some("007123")
    ));
}

#[test]
fn typed_settings_still_parse_from_the_environment() {
    let config = from_environment(&[
        ("ASTER__SERVER__PORT", "8081"),
        ("ASTER__DATABASE__POOL_SIZE", "7"),
        ("ASTER__RATE_LIMIT__ENABLED", "false"),
    ]);

    assert_eq!(config.server.port, 8081);
    assert_eq!(config.database.pool_size, 7);
    assert!(!config.rate_limit.enabled);
}
