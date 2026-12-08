//! The declared `config.toml` migrations: keys earlier releases wrote.

use super::*;

const PREVIOUS_LOGGING: &str =
    "[logging]\nlevel = 'info'\nformat = 'json'\nfile = 'asterdrive.log'\n";

fn backups(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("config.toml.bak-"))
        })
        .collect()
}

#[test]
fn load_migrates_the_previous_logging_keys_and_keeps_a_backup() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("migrate-logging"),
        "loader logging migration test",
    );
    let path = dir.path().join(DEFAULT_CONFIG_PATH);
    write(&path, PREVIOUS_LOGGING.as_bytes());

    let loaded = load_from_path(dir.path(), &path, None, None).unwrap();

    let migrated = std::fs::read_to_string(&path).unwrap();
    assert!(migrated.contains("[[logging.outputs]]"), "{migrated}");
    assert!(!migrated.contains("format = 'json'\nfile"), "{migrated}");
    assert!(matches!(
        loaded.config.logging.outputs.as_slice(),
        [aster_forge_logging::OutputConfig::File { .. }]
    ));
    let backups = backups(path.parent().unwrap());
    assert_eq!(backups.len(), 1, "one backup of the previous file");
    assert_eq!(
        std::fs::read_to_string(&backups[0]).unwrap(),
        PREVIOUS_LOGGING
    );
    let messages = loaded.report.messages();
    assert!(
        messages.iter().any(|message| message.contains("Migrated")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains(&backups[0].display().to_string())),
        "{messages:?}"
    );

    // The next start finds the new shape and leaves the file alone.
    load_from_path(dir.path(), &path, None, None).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), migrated);
    assert_eq!(backups(path.parent().unwrap()).len(), 1);
}

#[test]
fn load_removes_the_config_sync_topic() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("migrate-config-sync-topic"),
        "loader config sync topic migration test",
    );
    let path = dir.path().join(DEFAULT_CONFIG_PATH);
    write(&path, b"[config_sync]\ntopic = 'aster_drive.config'\n");

    load_from_path(dir.path(), &path, None, None).unwrap();

    let migrated = std::fs::read_to_string(&path).unwrap();
    assert!(!migrated.contains("topic"), "{migrated}");
    assert_eq!(backups(path.parent().unwrap()).len(), 1);
}

#[test]
fn read_only_load_reads_a_previous_file_as_migrated_without_changing_it() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("read-only-migration"),
        "loader read-only migration test",
    );
    let path = dir.path().join(DEFAULT_CONFIG_PATH);
    write(&path, PREVIOUS_LOGGING.as_bytes());

    let config = load_read_only_from_path(dir.path(), &path, None).unwrap();

    assert!(matches!(
        config.logging.outputs.as_slice(),
        [aster_forge_logging::OutputConfig::File { .. }]
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PREVIOUS_LOGGING);
    assert!(backups(path.parent().unwrap()).is_empty());
}

#[test]
fn an_environment_variable_of_a_removed_key_refuses_in_any_spelling() {
    for name in [
        "ASTER__CONFIG_SYNC__TOPIC",
        "aster__config_sync.topic",
        "Aster__Config_Sync__Topic",
    ] {
        let dir = aster_forge_utils::raii::TempDirGuard::new(
            make_temp_dir("removed-key-environment"),
            "loader removed key environment test",
        );
        let path = dir.path().join(DEFAULT_CONFIG_PATH);
        write(&path, b"[config_sync]\ntopic = 'aster_drive.config'\n");
        let environment = EnvironmentKeys::from_names(ENV_PREFIX, [name]);

        for error in [
            load_from_path(dir.path(), &path, None, Some(&environment)).map(|_| ()),
            load_read_only_from_path(dir.path(), &path, Some(&environment)).map(|_| ()),
        ] {
            let error = error.expect_err("an old key set by the environment must refuse");
            assert_eq!(error.code(), "E003", "{name}: {error}");
            assert!(
                error.message().contains("config_sync.topic")
                    && error.message().contains("ASTER__CONFIG_SYNC__TOPIC"),
                "{name}: {error}"
            );
        }
        assert!(
            backups(path.parent().unwrap()).is_empty(),
            "{name}: a refusal changes nothing"
        );
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("topic"),
            "{name}: a refusal changes nothing"
        );
    }
}

#[test]
fn load_renames_the_previous_follower_root_key() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("migrate-follower-root"),
        "loader follower root rename test",
    );
    let path = dir.path().join(DEFAULT_CONFIG_PATH);
    write(
        &path,
        b"[server.follower]\n# where targets live\nmanaged_ingress_local_root = 'targets'\n",
    );

    load_from_path(dir.path(), &path, None, None).unwrap();

    let migrated = std::fs::read_to_string(&path).unwrap();
    assert!(
        migrated.contains("remote_storage_target_local_root = 'targets'")
            && !migrated.contains("managed_ingress_local_root"),
        "{migrated}"
    );
    assert!(migrated.contains("# where targets live"), "{migrated}");
    assert_eq!(backups(path.parent().unwrap()).len(), 1);
}

#[test]
fn a_renamed_key_set_twice_or_by_the_environment_refuses() {
    let dir = aster_forge_utils::raii::TempDirGuard::new(
        make_temp_dir("follower-root-refusals"),
        "loader follower root refusal test",
    );
    let path = dir.path().join(DEFAULT_CONFIG_PATH);
    let both = "[server.follower]\nmanaged_ingress_local_root = 'old'\n\
                remote_storage_target_local_root = 'new'\n";
    write(&path, both.as_bytes());
    let error = load_from_path(dir.path(), &path, None, None).unwrap_err();
    assert!(
        error
            .message()
            .contains("server.follower.managed_ingress_local_root"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), both);

    write(
        &path,
        b"[server.follower]\nremote_storage_target_local_root = 'new'\n",
    );
    let environment = EnvironmentKeys::from_names(
        ENV_PREFIX,
        ["aster__server__follower.managed_ingress_local_root"],
    );
    let error = load_from_path(dir.path(), &path, None, Some(&environment)).unwrap_err();
    assert!(
        error
            .message()
            .contains("ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT"),
        "the refusal names the replacement variable: {error}"
    );
    assert!(backups(path.parent().unwrap()).is_empty());
}
