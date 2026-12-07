use super::{
    ensure_default_config_exists, load_from_path, load_read_only_from_path,
    validate_environment_key_collisions,
};
use crate::config::paths::{
    DEFAULT_CONFIG_PATH, DEFAULT_SQLITE_DATABASE_PATH, DEFAULT_SQLITE_DATABASE_URL,
    DEFAULT_TEMP_DIR, DEFAULT_UPLOAD_TEMP_DIR,
};
use crate::config::{Config, DeploymentProfile, node_mode::NodeRuntimeMode};
use std::path::{Path, PathBuf};
use std::process::Command;

const ISOLATED_ENV_CHILD: &str = "ASTER_CONFIG_LOADER_ISOLATED_ENV_CHILD";
const AUTH_SECRET_ENV_NAMES: [&str; 8] = [
    "ASTER__AUTH__JWT_SECRET",
    "ASTER__AUTH__SHARE_COOKIE_SECRET",
    "ASTER__AUTH__DIRECT_LINK_SECRET",
    "ASTER__AUTH__MASTER_KEY",
    "ASTER__AUTH__MFA_SECRET_KEY",
    "ASTER__AUTH__LEGACY_MFA_SECRET_KEY",
    "ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY",
    "ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET",
];

fn make_temp_dir(test_name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "asterdrive-config-loader-{test_name}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn is_isolated_environment_child() -> bool {
    std::env::var_os(ISOLATED_ENV_CHILD).is_some()
}

fn run_in_isolated_environment(test_name: &str, removed: &[&str], values: &[(&str, &str)]) {
    let mut command = Command::new(
        std::env::current_exe().expect("current config loader test executable should resolve"),
    );
    command
        .args(["--exact", test_name, "--nocapture"])
        .env(ISOLATED_ENV_CHILD, "1");
    for name in removed {
        command.env_remove(name);
    }
    for (name, value) in values {
        command.env(name, value);
    }
    let output = command
        .output()
        .expect("isolated config loader test process should start");
    assert!(
        output.status.success(),
        "isolated config loader test failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn generated_config_is_private_and_backfill_rejects_link_aliases() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = make_temp_dir("private-config");
    let path = dir.join("config.toml");
    super::write_private_config(&path, "first", true).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    super::write_private_config(&path, "generated keys", false).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let alias = dir.join("link.toml");
    symlink(&path, &alias).unwrap();
    assert!(super::write_private_config(&alias, "overwrite", false).is_err());
    std::fs::remove_file(&alias).unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    assert!(super::write_private_config(&alias, "overwrite", false).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "generated keys");
    assert!(super::write_private_config(&path, "overwrite", true).is_err());
    let fifo = dir.join("config.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(super::write_private_config(&fifo, "overwrite", false).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn environment_paths_follow_parser_case_and_dot_normalization() {
    for alias in [
        "aster__auth__jwt_secret",
        "ASTER__AUTH.JWT_SECRET",
        "AsTeR__AuTh.Jwt_SeCrEt",
    ] {
        let source = config::Environment::with_prefix("ASTER")
            .separator("__")
            .source(Some(
                [(alias.to_string(), "alias-value".to_string())]
                    .into_iter()
                    .collect(),
            ));
        let parsed = config::Config::builder()
            .add_source(source)
            .build()
            .unwrap();
        assert_eq!(parsed.get_string("auth.jwt_secret").unwrap(), "alias-value");
        let error =
            validate_environment_key_collisions(["ASTER__AUTH__JWT_SECRET".into(), alias.into()])
                .unwrap_err();
        assert!(error.to_string().contains("auth.jwt_secret"));
    }
    validate_environment_key_collisions([
        "ASTER__AUTH__JWT_SECRET".into(),
        "ASTER__SERVER__PORT".into(),
        "UNRELATED_ENVIRONMENT".into(),
        "ASTER_CONFIG_FILE".into(),
    ])
    .unwrap();
}

#[test]
fn conflicting_environment_aliases_fail_closed_before_config_writes() {
    if !is_isolated_environment_child() {
        for alias in [
            "aster__auth__jwt_secret",
            "ASTER__AUTH.JWT_SECRET",
            "AsTeR__AuTh.Jwt_SeCrEt",
        ] {
            if cfg!(windows) && alias.eq_ignore_ascii_case("ASTER__AUTH__JWT_SECRET") {
                // Windows already collapses case-only environment names.
                continue;
            }
            run_in_isolated_environment(
                "config::loader::tests::conflicting_environment_aliases_fail_closed_before_config_writes",
                &AUTH_SECRET_ENV_NAMES,
                &[
                    (
                        "ASTER__AUTH__JWT_SECRET",
                        "canonical-secret-0123456789-0123456789",
                    ),
                    (alias, "attacker-secret-0123456789-0123456789"),
                ],
            );
        }
        return;
    }
    let dir = make_temp_dir("conflicting-env-alias");
    let path = dir.join(DEFAULT_CONFIG_PATH);
    for result in [
        load_from_path(&dir, &path, None, true).map(|loaded| loaded.config),
        load_read_only_from_path(&dir, &path, true),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("multiple environment variables normalize"));
        assert!(error.contains("auth.jwt_secret"));
        assert!(!error.contains("canonical-secret"));
        assert!(!error.contains("attacker-secret"));
    }
    assert!(
        !path.exists(),
        "rejected environment must not persist generated credentials"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn load_creates_default_config_under_data_dir() {
    let dir = make_temp_dir("create-default");

    let loaded = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap();
    let messages = loaded.report.messages();
    let cfg = loaded.config;
    let generated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );
    assert_eq!(cfg.deployment.profile, DeploymentProfile::Single);
    assert_eq!(cfg.server.start_mode, NodeRuntimeMode::Primary);
    assert_eq!(cfg.server.temp_dir, DEFAULT_TEMP_DIR);
    assert_eq!(cfg.server.upload_temp_dir, DEFAULT_UPLOAD_TEMP_DIR);
    assert_eq!(cfg.server.upload_temp_min_free_bytes, 256 * 1024 * 1024);
    assert_eq!(
        cfg.server.follower.remote_storage_target_local_root,
        "data/remote-storage-targets"
    );
    assert_eq!(
        cfg.network_trust.trusted_proxies,
        aster_forge_utils::net::TrustedProxies::default()
    );
    assert!(dir.join(DEFAULT_CONFIG_PATH).exists());
    assert!(generated.contains("[server]"));
    assert!(generated.contains("[deployment]"));
    assert!(generated.contains(r#"profile = "single""#));
    assert!(generated.contains(r#"start_mode = "primary""#));
    // The generated file leaves `[database] url` out: absent, it is the default SQLite
    // database beside the config file (resolved above).
    assert!(!generated.contains("sqlite://"));
    assert!(generated.contains(r#"temp_dir = ".tmp""#));
    assert!(generated.contains(r#"upload_temp_dir = ".uploads""#));
    assert!(generated.contains("upload_temp_min_free_bytes = 268435456"));
    assert!(generated.contains("[server.follower]"));
    assert!(generated.contains(r#"remote_storage_target_local_root = "remote-storage-targets""#));
    assert!(generated.contains("[network_trust]"));
    assert!(generated.contains(r#"trusted_proxies = []"#));
    assert!(generated.contains("jwt_secret"));
    assert!(generated.contains("share_cookie_secret"));
    assert!(generated.contains("direct_link_secret"));
    assert!(generated.contains("master_key"));
    assert!(generated.contains("storage_credential_secret_key"));
    assert!(generated.contains("webdav_auth_cache_secret"));
    assert!(generated.contains("password_hash_max_concurrency = 2"));
    assert_eq!(cfg.auth.password_hash_max_concurrency, 2);
    assert!(cfg.auth.bootstrap_insecure_cookies);
    assert!(generated.contains("bootstrap_insecure_cookies = true"));
    assert!(
        messages
            .iter()
            .any(|message| { message.starts_with("[INFO] Default configuration written to:") })
    );
    assert!(
        messages
            .iter()
            .any(|message| { message.starts_with("[INFO] Configuration loaded from:") })
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn read_only_load_uses_defaults_without_creating_config() {
    let dir = make_temp_dir("read-only-default");

    let config = load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), false).unwrap();

    assert_eq!(config.deployment.profile, DeploymentProfile::Single);
    assert!(!dir.join(DEFAULT_CONFIG_PATH).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn ensure_default_config_exists_can_seed_follower_mode() {
    let dir = make_temp_dir("create-follower-default");
    let config_path = dir.join(DEFAULT_CONFIG_PATH);
    let mut default = Config::default();
    default.server.start_mode = NodeRuntimeMode::Follower;

    ensure_default_config_exists(&config_path, &default).unwrap();

    let generated = std::fs::read_to_string(&config_path).unwrap();
    assert!(generated.contains(r#"start_mode = "follower""#));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_ignores_root_config_file_and_creates_data_config() {
    let dir = make_temp_dir("legacy-config");
    write(
        &dir.join("config.toml"),
        br#"[database]
url = "sqlite://custom.db?mode=rwc"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );
    assert!(dir.join("config.toml").exists());
    assert!(dir.join(DEFAULT_CONFIG_PATH).exists());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_ignores_root_sqlite_database_file_for_default_layout() {
    let dir = make_temp_dir("legacy-db");
    write(&dir.join("asterdrive.db"), b"legacy");

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );
    assert!(dir.join("asterdrive.db").exists());
    assert!(!dir.join(DEFAULT_SQLITE_DATABASE_PATH).exists());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_keeps_existing_data_prefixed_paths_without_double_data() {
    let dir = make_temp_dir("legacy-data-prefixed-values");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[database]
url = "sqlite://data/asterdrive.db?mode=rwc"

[server]
temp_dir = "data/.tmp"
upload_temp_dir = "data/.uploads"

[server.follower]
remote_storage_target_local_root = "data/remote-storage-targets"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );
    assert_eq!(cfg.server.temp_dir, DEFAULT_TEMP_DIR);
    assert_eq!(cfg.server.upload_temp_dir, DEFAULT_UPLOAD_TEMP_DIR);
    assert_eq!(
        cfg.server.follower.remote_storage_target_local_root,
        "data/remote-storage-targets"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_accepts_structured_infrastructure_credentials_without_exposing_secrets() {
    let dir = make_temp_dir("structured-infrastructure-credentials");
    let raw_username = "drive user";
    let raw_password = "raw#[]{}^+=*@:/?%secret";
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        format!(
            r#"[database]
url = {{ base_url = "postgres://database.internal:5432/asterdrive", username = "{raw_username}", password = "{raw_password}" }}

[cache]
backend = "redis"
endpoint = {{ base_url = "redis://cache.internal:6379/0", username = "{raw_username}", password = "{raw_password}" }}

[config_sync]
backend = "redis"
endpoint = {{ base_url = "redis://events.internal:6379/0", username = "{raw_username}", password = "{raw_password}" }}
topic = "aster_drive.config_reload"
"#
        )
        .as_bytes(),
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;
    assert_eq!(
        cfg.database.url,
        Some(aster_forge_db::DatabaseUrl::credentials(
            "postgres://database.internal:5432/asterdrive",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        ))
    );
    assert_eq!(
        cfg.cache.endpoint,
        aster_forge_cache::CacheEndpoint::credentials(
            "redis://cache.internal:6379/0",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        )
    );
    assert_eq!(
        cfg.config_sync.endpoint,
        aster_forge_config::ConfigSyncEndpoint::credentials(
            "redis://events.internal:6379/0",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        )
    );

    let debug = format!("{cfg:?}");
    assert!(!debug.contains(raw_username));
    assert!(!debug.contains(raw_password));
    let serialized = toml::to_string(&cfg).unwrap();
    assert!(!serialized.contains(raw_username));
    assert!(!serialized.contains(raw_password));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_keeps_legacy_string_infrastructure_endpoints() {
    let dir = make_temp_dir("legacy-string-infrastructure-endpoints");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[database]
url = "postgres://encoded-user:encoded-password@database.internal:5432/asterdrive"

[cache]
backend = "redis"
endpoint = "redis://encoded-user:encoded-password@cache.internal:6379/0"

[config_sync]
backend = "redis"
endpoint = "redis://encoded-user:encoded-password@events.internal:6379/0"
topic = "aster_drive.config_reload"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;
    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some("postgres://encoded-user:encoded-password@database.internal:5432/asterdrive")
    );
    assert_eq!(
        cfg.cache.endpoint,
        aster_forge_cache::CacheEndpoint::url(
            "redis://encoded-user:encoded-password@cache.internal:6379/0"
        )
    );
    assert_eq!(
        cfg.config_sync.endpoint,
        aster_forge_config::ConfigSyncEndpoint::url(
            "redis://encoded-user:encoded-password@events.internal:6379/0"
        )
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_accepts_structured_infrastructure_credentials_from_environment() {
    let raw_username = "env user";
    let raw_password = "env#[]{}^+=*@:/?%secret";
    let values = [
        (
            "ASTER__DATABASE__URL__BASE_URL",
            "postgres://database.internal:5432/asterdrive",
        ),
        ("ASTER__DATABASE__URL__USERNAME", raw_username),
        ("ASTER__DATABASE__URL__PASSWORD", raw_password),
        ("ASTER__CACHE__BACKEND", "redis"),
        (
            "ASTER__CACHE__ENDPOINT__BASE_URL",
            "redis://cache.internal:6379/0",
        ),
        ("ASTER__CACHE__ENDPOINT__USERNAME", raw_username),
        ("ASTER__CACHE__ENDPOINT__PASSWORD", raw_password),
        ("ASTER__CONFIG_SYNC__BACKEND", "redis"),
        (
            "ASTER__CONFIG_SYNC__ENDPOINT__BASE_URL",
            "redis://events.internal:6379/0",
        ),
        ("ASTER__CONFIG_SYNC__ENDPOINT__USERNAME", raw_username),
        ("ASTER__CONFIG_SYNC__ENDPOINT__PASSWORD", raw_password),
    ];
    if !is_isolated_environment_child() {
        let removed: Vec<_> = values.iter().map(|(name, _)| *name).collect();
        run_in_isolated_environment(
            "config::loader::tests::load_accepts_structured_infrastructure_credentials_from_environment",
            &removed,
            &values,
        );
        return;
    }

    let dir = make_temp_dir("structured-infrastructure-env");
    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, true)
        .unwrap()
        .config;
    assert_eq!(
        cfg.database.url,
        Some(aster_forge_db::DatabaseUrl::credentials(
            "postgres://database.internal:5432/asterdrive",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        ))
    );
    assert_eq!(
        cfg.cache.endpoint,
        aster_forge_cache::CacheEndpoint::credentials(
            "redis://cache.internal:6379/0",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        )
    );
    assert_eq!(
        cfg.config_sync.endpoint,
        aster_forge_config::ConfigSyncEndpoint::credentials(
            "redis://events.internal:6379/0",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        )
    );
    let debug = format!("{cfg:?}");
    assert!(!debug.contains(raw_username));
    assert!(!debug.contains(raw_password));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_accepts_legacy_nested_managed_ingress_root_alias() {
    let dir = make_temp_dir("legacy-nested-managed-ingress-root");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[server.follower]
managed_ingress_local_root = "data/remote-storage-targets"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;

    assert_eq!(
        cfg.server.follower.remote_storage_target_local_root,
        "data/remote-storage-targets"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_resolves_relative_database_override_under_data_dir() {
    let dir = make_temp_dir("env-db-url-relative");
    write(&dir.join("asterdrive.db"), b"legacy");

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        Some("sqlite://custom.db?mode=rwc"),
        false,
    )
    .unwrap()
    .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some("sqlite://data/custom.db?mode=rwc")
    );
    assert!(dir.join(DEFAULT_CONFIG_PATH).exists());
    assert!(dir.join("asterdrive.db").exists());
    assert!(!dir.join(DEFAULT_SQLITE_DATABASE_PATH).exists());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_keeps_data_prefixed_database_override_without_double_data() {
    let dir = make_temp_dir("env-db-url-legacy-root-relative");

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        Some("sqlite://data/custom.db?mode=rwc"),
        false,
    )
    .unwrap()
    .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some("sqlite://data/custom.db?mode=rwc")
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_accepts_root_sqlite_database_for_relative_default_override() {
    let dir = make_temp_dir("env-db-url-relative-default");
    write(&dir.join("asterdrive.db"), b"legacy");

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        Some("sqlite://asterdrive.db?mode=rwc"),
        false,
    )
    .unwrap()
    .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_accepts_root_sqlite_database_for_data_prefixed_default_override() {
    let dir = make_temp_dir("env-db-url-data-prefixed-default");
    write(&dir.join("asterdrive.db"), b"legacy");

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        Some("sqlite://data/asterdrive.db?mode=rwc"),
        false,
    )
    .unwrap()
    .config;

    assert_eq!(
        cfg.database
            .url
            .as_ref()
            .and_then(aster_forge_db::DatabaseUrl::as_url),
        Some(DEFAULT_SQLITE_DATABASE_URL)
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_rejects_relative_paths_outside_base_dir() {
    let dir = make_temp_dir("path-outside-base-dir");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[server]
temp_dir = "../../outside/.tmp"
"#,
    );

    let err = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap_err();
    assert!(
        err.message()
            .contains(&aster_forge_utils::UtilsError::PathOutsideBaseDir.to_string()),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_rejects_sqlite_url_outside_base_dir() {
    let dir = make_temp_dir("sqlite-url-outside-base-dir");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[database]
url = "sqlite://../../outside/asterdrive.db?mode=rwc"
"#,
    );

    let err = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap_err();
    assert!(
        err.message()
            .contains(&aster_forge_utils::UtilsError::PathOutsideBaseDir.to_string()),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_rejects_zero_rate_limit_values() {
    let dir = make_temp_dir("invalid-rate-limit-zero");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[rate_limit]
enabled = true

[rate_limit.auth]
seconds_per_request = 0
burst_size = 5
"#,
    );

    let err = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap_err();
    assert!(err.to_string().contains("invalid static configuration"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_rejects_zero_rate_limit_burst_size() {
    let dir = make_temp_dir("invalid-rate-limit-burst-zero");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[rate_limit]
enabled = true

[rate_limit.auth]
seconds_per_request = 1
burst_size = 0
"#,
    );

    let err = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap_err();
    assert!(err.to_string().contains("invalid static configuration"));

    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(feature = "metrics")]
#[test]
fn metrics_credentials_survive_default_backfill_and_reload() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("observability"),
        "loader observability test",
    );
    let hash = aster_forge_crypto::hash_password("scrape:secret").unwrap();
    let content = format!(
        "[observability.prometheus]\nenabled = true\n[observability.prometheus.basic_auth]\nenabled = true\nusername = 'scraper'\npassword_hash = '{hash}'\n"
    );
    write(&dir.path().join(DEFAULT_CONFIG_PATH), content.as_bytes());
    let first = load_from_path(
        dir.path(),
        &dir.path().join(DEFAULT_CONFIG_PATH),
        None,
        false,
    )
    .unwrap();
    assert!(first.report.stable_defaults_added);
    assert_eq!(
        first
            .config
            .observability
            .prometheus
            .basic_auth
            .as_ref()
            .unwrap()
            .password_hash,
        hash
    );
    let persisted = std::fs::read_to_string(dir.path().join(DEFAULT_CONFIG_PATH)).unwrap();
    assert!(persisted.contains(&hash));
    let second = load_from_path(
        dir.path(),
        &dir.path().join(DEFAULT_CONFIG_PATH),
        None,
        false,
    )
    .unwrap();
    assert!(!second.report.stable_defaults_added);
    assert_eq!(
        second
            .config
            .observability
            .prometheus
            .basic_auth
            .as_ref()
            .unwrap()
            .username,
        "scraper"
    );
    assert_eq!(
        second
            .config
            .observability
            .prometheus
            .basic_auth
            .as_ref()
            .unwrap()
            .password_hash,
        hash
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(DEFAULT_CONFIG_PATH)).unwrap(),
        persisted
    );
}

#[test]
fn malformed_observability_values_are_redacted_in_both_load_paths() {
    for content in [
        "[observability.prometheus.basic_auth]\nenabled = 'credential-marker'\n",
        "[observability.otlp_metrics]\nheaders = 'credential-marker'\n",
        "[observability.prometheus.basic_auth]\npassword_hash = \"credential-marker\n",
        "[observability.prometheus.basic_auth]\npassword_has = 'credential-marker'\n",
    ] {
        let dir = aster_forge_utils::raii::TempDirGuard::new(
            make_temp_dir("observability"),
            "loader observability test",
        );
        write(&dir.path().join(DEFAULT_CONFIG_PATH), content.as_bytes());
        let error = load_from_path(
            dir.path(),
            &dir.path().join(DEFAULT_CONFIG_PATH),
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(!error.contains("credential-marker"), "{error}");
        let error =
            load_read_only_from_path(dir.path(), &dir.path().join(DEFAULT_CONFIG_PATH), false)
                .unwrap_err()
                .to_string();
        assert!(!error.contains("credential-marker"), "{error}");
    }
}

#[test]
fn forge_validation_errors_remain_configuration_errors_and_redact_values() {
    let directory = aster_forge_test::temp::TestTempDir::new("observability-error-code");
    let path = directory.path().join(DEFAULT_CONFIG_PATH);
    write(
        &path,
        b"[observability.prometheus]\nenabled = 'credential-marker'\n",
    );
    let error = load_from_path(directory.path(), &path, None, false).unwrap_err();
    assert_eq!(error.code(), "E003");
    assert!(!error.to_string().contains("credential-marker"));
}

#[test]
fn worker_section_errors_precede_cross_section_validation() {
    let directory = aster_forge_test::temp::TestTempDir::new("config-validation-order");
    let path = directory.path().join("config.toml");
    let cluster = "[deployment]\nprofile = 'cluster'\n[database]\nurl = 'sqlite::memory:'\n";
    std::fs::write(
        &path,
        format!("{cluster}[worker]\ndrain_timeout_secs = 86400\ncancellation_timeout_secs = 1\n"),
    )
    .unwrap();

    let error = load_from_path(directory.path(), &path, None, false).unwrap_err();
    assert_eq!(error.code(), "E003");
    assert!(error.message().contains("worker shutdown budget"));
    assert!(!error.message().contains("invalid deployment profile"));

    std::fs::write(&path, cluster).unwrap();
    let error = load_from_path(directory.path(), &path, None, false).unwrap_err();
    assert_eq!(error.code(), "E003");
    assert!(
        error
            .message()
            .contains("invalid deployment profile 'cluster'")
    );
}

#[test]
fn strict_unknown_fields_keep_safe_keys_and_parse_errors_keep_positions_without_values() {
    for (content, field) in [
        ("legacy_unused = 'credential-marker'\n", "legacy_unused"),
        (
            "[observability.prometheus.basic_auth]\npassword_has = 'credential-marker'\n",
            "password_has",
        ),
        (
            "[metrics.basic_auth]\nenabled = true\npassword_hash = 'credential-marker'\n",
            "metrics",
        ),
    ] {
        let dir = aster_forge_utils::raii::TempDirGuard::new(
            make_temp_dir("strict-fields"),
            "loader strict fields test",
        );
        write(&dir.path().join(DEFAULT_CONFIG_PATH), content.as_bytes());
        for error in [
            load_from_path(
                dir.path(),
                &dir.path().join(DEFAULT_CONFIG_PATH),
                None,
                false,
            )
            .unwrap_err()
            .to_string(),
            load_read_only_from_path(dir.path(), &dir.path().join(DEFAULT_CONFIG_PATH), false)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(error.contains(field), "{error}");
            assert!(!error.contains("credential-marker"), "{error}");
        }
    }
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("parse-position"),
        "loader parse position test",
    );
    write(
        &dir.path().join(DEFAULT_CONFIG_PATH),
        b"[observability]\nenvironment = \"credential-marker\n",
    );
    for error in [
        load_from_path(
            dir.path(),
            &dir.path().join(DEFAULT_CONFIG_PATH),
            None,
            false,
        )
        .unwrap_err()
        .to_string(),
        load_read_only_from_path(dir.path(), &dir.path().join(DEFAULT_CONFIG_PATH), false)
            .unwrap_err()
            .to_string(),
    ] {
        assert!(error.contains("bytes "), "{error}");
        assert!(!error.contains("credential-marker"), "{error}");
    }
    let error = super::map_static_config_error(config::ConfigError::FileParse {
        uri: None,
        cause: Box::new(std::io::Error::other("credential-marker")),
    })
    .to_string();
    assert!(error.contains("<inline>") && error.contains("position unavailable"));
    assert!(!error.contains("credential-marker"));
}

mod secrets;
