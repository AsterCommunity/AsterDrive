use super::{
    ENV_PREFIX, ensure_default_config_exists, load_from_path, load_read_only_from_path,
    refuse_environment_collisions,
};
use aster_forge_config::environment::EnvironmentKeys;

/// The environment this test process runs with, as the loader reads it.
fn process_environment() -> EnvironmentKeys {
    EnvironmentKeys::from_process(ENV_PREFIX)
}
use crate::config::paths::{
    DEFAULT_CONFIG_PATH, DEFAULT_SQLITE_DATABASE_PATH, DEFAULT_SQLITE_DATABASE_URL,
    DEFAULT_TEMP_DIR, DEFAULT_UPLOAD_TEMP_DIR,
};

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
use crate::config::{Config, DeploymentProfile, node_mode::NodeRuntimeMode};
use std::path::{Path, PathBuf};
use std::process::Command;

const ISOLATED_ENV_CHILD: &str = "ASTER_CONFIG_LOADER_ISOLATED_ENV_CHILD";
const AUTH_SECRET_ENV_NAMES: [&str; 6] = [
    "ASTER__AUTH__JWT_SECRET",
    "ASTER__AUTH__SHARE_COOKIE_SECRET",
    "ASTER__AUTH__DIRECT_LINK_SECRET",
    "ASTER__AUTH__MFA_SECRET_KEY",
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
        let error = refuse_environment_collisions(&EnvironmentKeys::from_names(
            ENV_PREFIX,
            ["ASTER__AUTH__JWT_SECRET", alias],
        ))
        .unwrap_err();
        assert!(error.to_string().contains("auth.jwt_secret"), "{error}");
        assert!(error.to_string().contains(alias), "{error}");
    }
    refuse_environment_collisions(&EnvironmentKeys::from_names(
        ENV_PREFIX,
        [
            "ASTER__AUTH__JWT_SECRET",
            "ASTER__SERVER__PORT",
            "UNRELATED_ENVIRONMENT",
            "ASTER_CONFIG_FILE",
        ],
    ))
    .unwrap();
    // A key and a key below it collide too: config-rs would apply them in random order.
    refuse_environment_collisions(&EnvironmentKeys::from_names(
        ENV_PREFIX,
        ["ASTER__AUTH", "ASTER__AUTH__JWT_SECRET"],
    ))
    .unwrap_err();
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
        load_from_path(&dir, &path, None, Some(&process_environment())).map(|loaded| loaded.config),
        load_read_only_from_path(&dir, &path, Some(&process_environment())),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("collide on"), "{error}");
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

    let loaded = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None).unwrap();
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
    assert!(generated.contains("mfa_secret_key"));
    assert!(generated.contains("storage_credential_secret_key"));
    assert!(generated.contains("webdav_auth_cache_secret"));
    assert!(generated.contains("password_hash_max_concurrency = 2"));
    assert_eq!(cfg.auth.password_hash_max_concurrency.get(), 2);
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

    let config = load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None).unwrap();

    assert_eq!(config.deployment.profile, DeploymentProfile::Single);
    assert!(!dir.join(DEFAULT_CONFIG_PATH).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn jwt_secret_file_validation_uses_bytes_and_preserves_explicit_values() {
    for secret in [
        String::new(),
        "short-private-key".to_string(),
        "x".repeat(31),
        "x".repeat(32),
        "x".repeat(33),
        "猫".repeat(10),
        format!("{}ab", "猫".repeat(10)),
        "猫".repeat(11),
        "0123456789abcdef0123456789abcdef".to_string(),
    ] {
        let dir = make_temp_dir("jwt-secret-file-validation");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        let mut config = Config::default();
        config.auth.jwt_secret = secret.clone();
        let original = toml::to_string_pretty(&config).unwrap();
        write(&path, original.as_bytes());

        for result in [
            load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
                .map(|loaded| loaded.config),
            load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None),
        ] {
            if secret.len() < 32 {
                let error = result.expect_err("short JWT secret must fail").to_string();
                assert!(error.contains("auth.jwt_secret"));
                assert!(error.contains("at least 32 bytes for HS256"));
                assert!(error.contains(&format!("got {} bytes", secret.len())));
                if !secret.is_empty() {
                    assert!(!error.contains(&secret));
                }
            } else {
                assert_eq!(result.unwrap().auth.jwt_secret, secret);
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_refused_password_hash_concurrency_names_the_key_and_the_range() {
    let field = "password_hash_max_concurrency = ";
    for value in ["0", "65", "-1", "\"many\""] {
        let dir = make_temp_dir("password-hash-concurrency");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        let valid = toml::to_string_pretty(&Config::default()).unwrap();
        let refused = valid.replace(&format!("{field}2"), &format!("{field}{value}"));
        write(&path, refused.as_bytes());
        let error = load_read_only_from_path(&dir, &path, None).unwrap_err();
        let expected = "auth.password_hash_max_concurrency must be a whole number from 1 to 64";
        assert!(error.to_string().contains(expected), "{value}: {error}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn jwt_secret_environment_is_validated_after_overriding_file() {
    if !is_isolated_environment_child() {
        for secret in ["", "short-private-key", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"] {
            run_in_isolated_environment(
                "config::loader::tests::jwt_secret_environment_is_validated_after_overriding_file",
                &AUTH_SECRET_ENV_NAMES,
                &[("ASTER__AUTH__JWT_SECRET", secret)],
            );
        }
        return;
    }
    let dir = make_temp_dir("jwt-secret-environment-validation");
    let path = dir.join(DEFAULT_CONFIG_PATH);
    let original = toml::to_string_pretty(&Config::default()).unwrap();
    write(&path, original.as_bytes());
    let secret = std::env::var("ASTER__AUTH__JWT_SECRET").unwrap();
    for result in [
        load_from_path(
            &dir,
            &dir.join(DEFAULT_CONFIG_PATH),
            None,
            Some(&process_environment()),
        )
        .map(|loaded| loaded.config),
        load_read_only_from_path(
            &dir,
            &dir.join(DEFAULT_CONFIG_PATH),
            Some(&process_environment()),
        ),
    ] {
        let error = result
            .expect_err("short environment secret must fail")
            .to_string();
        assert!(error.contains("auth.jwt_secret"));
        assert!(error.contains(&format!("got {} bytes", secret.len())));
        if !secret.is_empty() {
            assert!(!error.contains(&secret));
        }
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn valid_jwt_secret_environment_override_accepts_short_file_value() {
    const SECRET: &str = "0123456789abcdef0123456789abcdef";
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::valid_jwt_secret_environment_override_accepts_short_file_value",
            &AUTH_SECRET_ENV_NAMES,
            &[("ASTER__AUTH__JWT_SECRET", SECRET)],
        );
        return;
    }
    let dir = make_temp_dir("valid-jwt-secret-environment-override");
    let path = dir.join(DEFAULT_CONFIG_PATH);
    let mut config = Config::default();
    config.auth.jwt_secret = "short-file-secret".into();
    let original = toml::to_string_pretty(&config).unwrap();
    write(&path, original.as_bytes());
    assert_eq!(
        load_from_path(
            &dir,
            &dir.join(DEFAULT_CONFIG_PATH),
            None,
            Some(&process_environment())
        )
        .unwrap()
        .config
        .auth
        .jwt_secret,
        SECRET
    );
    assert_eq!(
        load_read_only_from_path(
            &dir,
            &dir.join(DEFAULT_CONFIG_PATH),
            Some(&process_environment())
        )
        .unwrap()
        .auth
        .jwt_secret,
        SECRET
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn load_backfills_missing_auth_secrets_without_reusing_existing_jwt_secret() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::load_backfills_missing_auth_secrets_without_reusing_existing_jwt_secret",
            &AUTH_SECRET_ENV_NAMES,
            &[],
        );
        return;
    }

    let dir = make_temp_dir("backfill-auth-secrets");
    let legacy_jwt_secret = "legacy-jwt-secret-at-least-32-bytes";
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        format!(
            r#"[auth]
jwt_secret = "{legacy_jwt_secret}"
"#
        )
        .as_bytes(),
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
        .unwrap()
        .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert_eq!(cfg.auth.jwt_secret, legacy_jwt_secret);
    assert!(!cfg.auth.share_cookie_secret.is_empty());
    assert!(!cfg.auth.direct_link_secret.is_empty());
    assert!(!cfg.auth.mfa_secret_key.is_empty());
    assert!(!cfg.auth.storage_credential_secret_key.is_empty());
    assert!(!cfg.auth.webdav_auth_cache_secret.is_empty());
    assert_ne!(cfg.auth.share_cookie_secret, legacy_jwt_secret);
    assert_ne!(cfg.auth.direct_link_secret, legacy_jwt_secret);
    assert_ne!(cfg.auth.mfa_secret_key, legacy_jwt_secret);
    assert_ne!(cfg.auth.storage_credential_secret_key, legacy_jwt_secret);
    assert_ne!(cfg.auth.webdav_auth_cache_secret, legacy_jwt_secret);
    assert!(updated.contains("share_cookie_secret"));
    assert!(updated.contains("direct_link_secret"));
    assert!(updated.contains("mfa_secret_key"));
    assert!(updated.contains("storage_credential_secret_key"));
    assert!(updated.contains("webdav_auth_cache_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_backfills_jwt_secret_when_auth_table_is_missing() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::load_backfills_jwt_secret_when_auth_table_is_missing",
            &AUTH_SECRET_ENV_NAMES,
            &[],
        );
        return;
    }

    let dir = make_temp_dir("backfill-missing-auth-table");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[database]
url = "sqlite://asterdrive.db?mode=rwc"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
        .unwrap()
        .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert!(!cfg.auth.jwt_secret.is_empty());
    assert!(!cfg.auth.share_cookie_secret.is_empty());
    assert!(!cfg.auth.direct_link_secret.is_empty());
    assert!(!cfg.auth.mfa_secret_key.is_empty());
    assert!(!cfg.auth.storage_credential_secret_key.is_empty());
    assert!(!cfg.auth.webdav_auth_cache_secret.is_empty());
    assert!(updated.contains("[auth]"));
    assert!(updated.contains("jwt_secret"));
    assert!(updated.contains("share_cookie_secret"));
    assert!(updated.contains("direct_link_secret"));
    assert!(updated.contains("mfa_secret_key"));
    assert!(updated.contains("storage_credential_secret_key"));
    assert!(updated.contains("webdav_auth_cache_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_does_not_backfill_secret_supplied_by_environment() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::load_does_not_backfill_secret_supplied_by_environment",
            &AUTH_SECRET_ENV_NAMES,
            &[("ASTER__AUTH__DIRECT_LINK_SECRET", "env-direct-link-secret")],
        );
        return;
    }

    let dir = make_temp_dir("skip-env-auth-secret-backfill");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[auth]
jwt_secret = "file-jwt-secret-at-least-32-bytes"
share_cookie_secret = "file-share-secret"
mfa_secret_key = "file-mfa-secret"
"#,
    );

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        None,
        Some(&process_environment()),
    )
    .unwrap()
    .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert_eq!(cfg.auth.direct_link_secret, "env-direct-link-secret");
    assert!(!updated.contains("direct_link_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_does_not_backfill_secret_supplied_by_a_dotted_lowercase_name() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::load_does_not_backfill_secret_supplied_by_a_dotted_lowercase_name",
            &AUTH_SECRET_ENV_NAMES,
            &[("aster__auth.direct_link_secret", "env-direct-link-secret")],
        );
        return;
    }

    let dir = make_temp_dir("skip-dotted-env-auth-secret-backfill");
    write(
        &dir.join(DEFAULT_CONFIG_PATH),
        br#"[auth]
jwt_secret = "file-jwt-secret-at-least-32-bytes"
"#,
    );

    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        None,
        Some(&process_environment()),
    )
    .unwrap()
    .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    // config-rs reads the name in any case and with `.`; the probe asks the same question.
    assert_eq!(cfg.auth.direct_link_secret, "env-direct-link-secret");
    assert!(!updated.contains("direct_link_secret"));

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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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
"#
            )
            .as_bytes(),
        );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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
    let cfg = load_from_path(
        &dir,
        &dir.join(DEFAULT_CONFIG_PATH),
        None,
        Some(&process_environment()),
    )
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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, None)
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
        None,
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
        None,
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
        None,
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
        None,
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

mod environment;
mod migrations;
mod validation;
