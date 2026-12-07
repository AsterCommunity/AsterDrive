//! Loader refusals: previous keys, paths outside the data directory, invalid values.

use super::*;

#[test]
fn load_refuses_the_previous_logging_keys() {
    for content in [
        "[logging]\nformat = 'json'\n",
        "[logging]\nfile = 'asterdrive.log'\n",
        "[logging]\nenable_rotation = true\n",
        "[logging]\nmax_backups = 3\n",
    ] {
        let dir = aster_forge_utils::raii::TempDirGuard::new(
            make_temp_dir("legacy-logging"),
            "loader legacy logging test",
        );
        write(&dir.path().join(DEFAULT_CONFIG_PATH), content.as_bytes());
        let error = load_from_path(
            dir.path(),
            &dir.path().join(DEFAULT_CONFIG_PATH),
            None,
            false,
        )
        .expect_err("a previous [logging] key must refuse the configuration");
        assert_eq!(error.code(), "E003", "{content}: {error}");
        let key = content
            .lines()
            .nth(1)
            .and_then(|line| line.split_once(' '))
            .map(|(key, _)| key)
            .unwrap();
        assert!(
            error.message().contains(&format!("`logging.{key}`"))
                && error.message().contains("[[logging.outputs]]"),
            "{error}"
        );
    }
}

#[test]
fn load_resolves_relative_log_file_outputs_against_the_config_directory() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("log-file-output"),
        "loader log file output test",
    );
    write(
        &dir.path().join(DEFAULT_CONFIG_PATH),
        b"[[logging.outputs]]\nkind = 'file'\npath = 'logs/asterdrive.log'\n",
    );
    let cfg = load_from_path(
        dir.path(),
        &dir.path().join(DEFAULT_CONFIG_PATH),
        None,
        false,
    )
    .unwrap()
    .config;

    let paths: Vec<_> = cfg
        .logging
        .outputs
        .iter()
        .filter_map(|output| match output {
            aster_forge_logging::OutputConfig::File { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(paths, vec![PathBuf::from("data/logs/asterdrive.log")]);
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
    let error = crate::config::loader::map_static_config_error(config::ConfigError::FileParse {
        uri: None,
        cause: Box::new(std::io::Error::other("credential-marker")),
    })
    .to_string();
    assert!(error.contains("<inline>") && error.contains("position unavailable"));
    assert!(!error.contains("credential-marker"));
}
