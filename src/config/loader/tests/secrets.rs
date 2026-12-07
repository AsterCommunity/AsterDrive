//! `[auth]` secrets: validation, generation and write-back, and the renamed master key.

use super::*;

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
            load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
                .map(|loaded| loaded.config),
            load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), false),
        ] {
            if secret.is_empty() {
                // An empty secret counts as missing: it is generated and written back.
                assert_eq!(result.unwrap().auth.jwt_secret.len(), 64);
            } else if secret.len() < 32 {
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
        if !secret.is_empty() {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn jwt_secret_environment_is_validated_after_overriding_file() {
    if !is_isolated_environment_child() {
        for secret in ["", "short-private-key", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"] {
            run_in_isolated_environment(
                "config::loader::tests::secrets::jwt_secret_environment_is_validated_after_overriding_file",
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
        load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, true)
            .map(|loaded| loaded.config),
        load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), true),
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
            "config::loader::tests::secrets::valid_jwt_secret_environment_override_accepts_short_file_value",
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
        load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, true)
            .unwrap()
            .config
            .auth
            .jwt_secret,
        SECRET
    );
    assert_eq!(
        load_read_only_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), true)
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
            "config::loader::tests::secrets::load_backfills_missing_auth_secrets_without_reusing_existing_jwt_secret",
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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert_eq!(cfg.auth.jwt_secret, legacy_jwt_secret);
    assert!(!cfg.auth.share_cookie_secret.is_empty());
    assert!(!cfg.auth.direct_link_secret.is_empty());
    assert!(!cfg.auth.master_key.is_empty());
    assert!(!cfg.auth.storage_credential_secret_key.is_empty());
    assert!(!cfg.auth.webdav_auth_cache_secret.is_empty());
    assert_ne!(cfg.auth.share_cookie_secret, legacy_jwt_secret);
    assert_ne!(cfg.auth.direct_link_secret, legacy_jwt_secret);
    assert_ne!(cfg.auth.master_key, legacy_jwt_secret);
    assert_ne!(cfg.auth.storage_credential_secret_key, legacy_jwt_secret);
    assert_ne!(cfg.auth.webdav_auth_cache_secret, legacy_jwt_secret);
    assert!(updated.contains("share_cookie_secret"));
    assert!(updated.contains("direct_link_secret"));
    assert!(updated.contains("master_key"));
    assert!(updated.contains("storage_credential_secret_key"));
    assert!(updated.contains("webdav_auth_cache_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_backfills_jwt_secret_when_auth_table_is_missing() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::secrets::load_backfills_jwt_secret_when_auth_table_is_missing",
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

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false)
        .unwrap()
        .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert!(!cfg.auth.jwt_secret.is_empty());
    assert!(!cfg.auth.share_cookie_secret.is_empty());
    assert!(!cfg.auth.direct_link_secret.is_empty());
    assert!(!cfg.auth.master_key.is_empty());
    assert!(!cfg.auth.storage_credential_secret_key.is_empty());
    assert!(!cfg.auth.webdav_auth_cache_secret.is_empty());
    assert!(updated.contains("[auth]"));
    assert!(updated.contains("jwt_secret"));
    assert!(updated.contains("share_cookie_secret"));
    assert!(updated.contains("direct_link_secret"));
    assert!(updated.contains("master_key"));
    assert!(updated.contains("storage_credential_secret_key"));
    assert!(updated.contains("webdav_auth_cache_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_does_not_backfill_secret_supplied_by_environment() {
    if !is_isolated_environment_child() {
        run_in_isolated_environment(
            "config::loader::tests::secrets::load_does_not_backfill_secret_supplied_by_environment",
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
master_key = "file-master-key-0123456789abcdef0123456789"
"#,
    );

    let cfg = load_from_path(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, true)
        .unwrap()
        .config;
    let updated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();

    assert_eq!(cfg.auth.direct_link_secret, "env-direct-link-secret");
    assert!(!updated.contains("direct_link_secret"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn renamed_master_key_in_the_file_refuses_before_any_secret_is_generated() {
    let dir = make_temp_dir("renamed-master-key-file");
    let path = dir.join(DEFAULT_CONFIG_PATH);
    // Only the old name, so a generated `master_key` would orphan the MFA secrets.
    let original = b"[auth]\nmfa_secret_key = \"old-mfa-key-value-0123456789abcdef\"\n";
    write(&path, original);

    for result in [
        load_from_path(&dir, &path, None, false).map(|loaded| loaded.config),
        load_read_only_from_path(&dir, &path, false),
    ] {
        let error = result
            .expect_err("the renamed key must refuse startup")
            .to_string();
        assert!(
            error.contains("auth.mfa_secret_key was renamed to auth.master_key"),
            "{error}"
        );
        assert!(!error.contains("old-mfa-key-value"), "{error}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(
        !dir.join(format!("{DEFAULT_CONFIG_PATH}.lock")).exists(),
        "the refusal comes before ensure_generated_secrets takes its lock"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn renamed_master_key_in_the_environment_refuses_before_config_writes() {
    if !is_isolated_environment_child() {
        for name in ["ASTER__AUTH__MFA_SECRET_KEY", "aster__auth__mfa_secret_key"] {
            run_in_isolated_environment(
                "config::loader::tests::secrets::renamed_master_key_in_the_environment_refuses_before_config_writes",
                &AUTH_SECRET_ENV_NAMES,
                &[(name, "old-mfa-key-value-0123456789abcdef")],
            );
        }
        return;
    }
    let dir = make_temp_dir("renamed-master-key-env");
    let path = dir.join(DEFAULT_CONFIG_PATH);

    let error = load_from_path(&dir, &path, None, true)
        .expect_err("the renamed environment variable must refuse startup")
        .to_string();
    assert!(
        error.contains("auth.mfa_secret_key was renamed to auth.master_key"),
        "{error}"
    );
    assert!(
        !path.exists(),
        "no configuration is created before the refusal"
    );
    let error = load_read_only_from_path(&dir, &path, true)
        .expect_err("the read-only load refuses too")
        .to_string();
    assert!(error.contains("ASTER__AUTH__MASTER_KEY"), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn non_compliant_envelope_keys_refuse_startup_naming_the_setting_and_fix() {
    for (key, value, expected) in [
        (
            "master_key",
            "short-master-key",
            "auth.legacy_mfa_secret_key",
        ),
        (
            "master_key",
            " padded-master-key-0123456789abcdef0123 ",
            "starts or ends with whitespace",
        ),
        (
            "storage_credential_secret_key",
            " padded-storage-key-0123456789abcdef0123 ",
            "earlier releases trimmed this key",
        ),
        (
            "storage_credential_secret_key",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "fewer than 8 distinct characters",
        ),
    ] {
        let dir = make_temp_dir("non-compliant-master-key");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        let mut table = toml::Table::try_from(Config::default()).unwrap();
        let Some(toml::Value::Table(auth)) = table.get_mut("auth") else {
            panic!("default configuration has an auth table");
        };
        auth.insert(key.to_string(), toml::Value::String(value.to_string()));
        let original = toml::to_string_pretty(&table).unwrap();
        write(&path, original.as_bytes());

        for result in [
            load_from_path(&dir, &path, None, false).map(|loaded| loaded.config),
            load_read_only_from_path(&dir, &path, false),
        ] {
            let error = result
                .expect_err("non-compliant key must refuse")
                .to_string();
            // The operator detail names the setting and the fix, never the key.
            assert!(error.contains(&format!("auth.{key}")), "{error}");
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(value.trim()), "{error}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn generated_master_keys_are_compliant_and_the_legacy_key_is_never_generated() {
    let dir = make_temp_dir("generated-master-keys");
    let path = dir.join(DEFAULT_CONFIG_PATH);

    let loaded = load_from_path(&dir, &path, None, false).unwrap();
    let generated = std::fs::read_to_string(&path).unwrap();

    aster_forge_crypto::MasterKey::new(loaded.config.auth.master_key.clone())
        .expect("generated master key is compliant");
    aster_forge_crypto::MasterKey::new(loaded.config.auth.storage_credential_secret_key.clone())
        .expect("generated storage credential key is compliant");
    assert!(generated.contains(&loaded.config.auth.master_key));
    assert!(!generated.contains("legacy_mfa_secret_key"));
    assert!(!generated.contains("mfa_secret_key"));
    assert_eq!(loaded.config.auth.legacy_mfa_secret_key, None);
    let reloaded = load_from_path(&dir, &path, None, false).unwrap();
    assert_eq!(
        reloaded.config.auth.master_key,
        loaded.config.auth.master_key
    );
    assert!(
        !reloaded
            .report
            .messages()
            .iter()
            .any(|message| message.contains("Added generated"))
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn empty_envelope_keys_in_the_file_refuse_before_any_secret_is_generated() {
    for key in ["master_key", "storage_credential_secret_key"] {
        let dir = make_temp_dir("empty-envelope-key");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        let original = format!("[auth]\n{key} = \"\"\n");
        write(&path, original.as_bytes());

        let error = load_from_path(&dir, &path, None, false)
            .expect_err("an empty envelope key must refuse startup")
            .to_string();

        assert!(error.contains(&format!("auth.{key} is empty")), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!dir.join(format!("{DEFAULT_CONFIG_PATH}.lock")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_non_compliant_envelope_key_refuses_before_missing_secrets_are_generated() {
    for key in ["master_key", "storage_credential_secret_key"] {
        let dir = make_temp_dir("non-compliant-key-before-generation");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        // Every other secret is missing, so generation would write the file.
        let original = format!("[auth]\n{key} = \"short-envelope-key\"\n");
        write(&path, original.as_bytes());

        for result in [
            load_from_path(&dir, &path, None, false).map(|loaded| loaded.config),
            load_read_only_from_path(&dir, &path, false),
        ] {
            let error = result
                .expect_err("a non-compliant envelope key must refuse startup")
                .to_string();
            assert!(error.contains(&format!("auth.{key}")), "{error}");
            assert!(!error.contains("short-envelope-key"), "{error}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            !dir.join(format!("{DEFAULT_CONFIG_PATH}.lock")).exists(),
            "the refusal comes before ensure_generated_secrets takes its lock"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
