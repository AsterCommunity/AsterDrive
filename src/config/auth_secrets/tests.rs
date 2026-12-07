use aster_forge_crypto::MasterKeyProblem;

use super::{MasterKeySetting, generate_secret, master_key, refuse_unusable_auth_keys};

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn rejected_keys_name_the_setting_and_a_fix_matching_the_problem() {
    for (setting, configured, problem) in [
        (
            MasterKeySetting::Master,
            "too-short-mfa-key",
            MasterKeyProblem::TooShort,
        ),
        (
            MasterKeySetting::StorageCredential,
            " padded-storage-credential-key-0123456789abcdef ",
            MasterKeyProblem::SurroundingWhitespace,
        ),
        (
            MasterKeySetting::Master,
            " padded-master-key-0123456789abcdef0123 ",
            MasterKeyProblem::SurroundingWhitespace,
        ),
        (
            MasterKeySetting::StorageCredential,
            &"a".repeat(64),
            MasterKeyProblem::Weak,
        ),
    ] {
        let message = master_key(setting, configured)
            .expect_err("non-compliant key must be refused")
            .to_string();
        assert!(message.contains(setting.name()), "{message}");
        assert!(message.contains(&setting.fix(problem)), "{message}");
        assert!(message.contains(setting.legacy_name()), "{message}");
        assert!(
            message.contains("same value on every instance"),
            "{message}"
        );
        assert!(!message.contains(configured.trim()), "{message}");
        let trim_hint = message.contains("remove the surrounding whitespace");
        assert_eq!(
            trim_hint,
            setting == MasterKeySetting::StorageCredential
                && problem == MasterKeyProblem::SurroundingWhitespace,
            "only a padded storage key may be fixed by trimming: {message}"
        );
    }
}

#[test]
fn generated_keys_are_compliant_master_keys() {
    for setting in MasterKeySetting::ALL {
        master_key(setting, &generate_secret()).expect("generated key is compliant");
    }
}

#[test]
fn renamed_master_key_is_refused_in_the_file_and_the_environment() {
    let renamed = "auth.mfa_secret_key was renamed to auth.master_key";
    for content in [
        "[auth]\nmfa_secret_key = \"x\"\n",
        "auth = { mfa_secret_key = \"x\", master_key = \"y\" }\n",
    ] {
        let error = refuse_unusable_auth_keys(Some(content), Vec::new()).unwrap_err();
        assert!(error.to_string().contains(renamed), "{error}");
        assert!(!error.to_string().contains("\"x\""), "{error}");
    }
    for name in [
        "ASTER__AUTH__MFA_SECRET_KEY",
        "aster__auth__mfa_secret_key",
        "ASTER__AUTH.MFA_SECRET_KEY",
    ] {
        let error = refuse_unusable_auth_keys(None, env(&[(name, "old-value")])).unwrap_err();
        assert!(error.to_string().contains(renamed), "{error}");
        assert!(!error.to_string().contains("old-value"), "{error}");
    }
}

#[test]
fn empty_envelope_keys_are_refused_in_the_file_and_the_environment() {
    for (content, variables, setting) in [
        (
            Some("[auth]\nmaster_key = \"\"\n"),
            env(&[]),
            MasterKeySetting::Master,
        ),
        (
            Some("auth = { storage_credential_secret_key = \"\" }\n"),
            env(&[]),
            MasterKeySetting::StorageCredential,
        ),
        (
            None,
            env(&[("ASTER__AUTH__MASTER_KEY", "")]),
            MasterKeySetting::Master,
        ),
        (
            None,
            env(&[("aster__auth__storage_credential_secret_key", "")]),
            MasterKeySetting::StorageCredential,
        ),
    ] {
        let error = refuse_unusable_auth_keys(content, variables)
            .expect_err("an empty envelope key must be refused before generation")
            .to_string();
        assert!(
            error.contains(&format!("{} is empty", setting.name())),
            "{error}"
        );
        assert!(error.contains(setting.legacy_name()), "{error}");
    }
}

const COMPLIANT: &str = "0123456789abcdef0123456789abcdef-compliant";

#[test]
fn non_compliant_effective_keys_are_refused_before_generation() {
    for (content, variables, setting) in [
        (
            Some("[auth]\nmaster_key = \"short-key\"\n"),
            env(&[]),
            MasterKeySetting::Master,
        ),
        (
            Some(&*format!(
                "[auth]\nstorage_credential_secret_key = \"{COMPLIANT}\"\n"
            )),
            env(&[("ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY", "short-key")]),
            MasterKeySetting::StorageCredential,
        ),
        (
            None,
            env(&[("aster__auth__master_key", &"a".repeat(40))]),
            MasterKeySetting::Master,
        ),
        // An empty override supersedes a compliant file value.
        (
            Some(&*format!("[auth]\nmaster_key = \"{COMPLIANT}\"\n")),
            env(&[("ASTER__AUTH__MASTER_KEY", "")]),
            MasterKeySetting::Master,
        ),
    ] {
        let error = refuse_unusable_auth_keys(content, variables)
            .expect_err("a non-compliant effective key must be refused before generation")
            .to_string();
        assert!(error.contains(setting.name()), "{error}");
        assert!(error.contains(setting.legacy_name()), "{error}");
        assert!(!error.contains("short-key"), "{error}");
    }
}

#[test]
fn environment_keys_the_loader_would_read_as_numbers_are_refused() {
    for value in [
        format!("{}123456789", "0".repeat(24)),
        "1".repeat(64),
        format!("{}e5", "9".repeat(40)),
    ] {
        let error = refuse_unusable_auth_keys(
            None,
            env(&[("ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY", &value)]),
        )
        .expect_err("a key the environment source parses must be refused before generation")
        .to_string();
        assert!(
            error.contains("auth.storage_credential_secret_key from the environment"),
            "{error}"
        );
        assert!(!error.contains(&value), "{error}");
        assert!(
            error.contains("ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY"),
            "{error}"
        );
        assert!(
            error.contains("auth.legacy_storage_credential_secret_key"),
            "{error}"
        );
    }
    // A key written as a TOML number is refused too, unless an override supersedes it.
    for content in [
        "[auth]\nmaster_key = 1234567890\n",
        "[auth]\nmaster_key = true\n",
    ] {
        let error = refuse_unusable_auth_keys(Some(content), env(&[]))
            .expect_err("a non-string key must be refused before generation")
            .to_string();
        assert!(
            error.contains("auth.master_key in config.toml is not a quoted string"),
            "{error}"
        );
        assert!(error.contains("auth.legacy_mfa_secret_key"), "{error}");
        refuse_unusable_auth_keys(
            Some(content),
            env(&[("ASTER__AUTH__MASTER_KEY", COMPLIANT)]),
        )
        .expect("the environment override supersedes the file value");
    }
    // In the file the value is a TOML string and is loaded as written.
    refuse_unusable_auth_keys(
        Some(&format!(
            "[auth]\nmaster_key = \"{}abcdefgh\"\n",
            "1".repeat(32)
        )),
        env(&[]),
    )
    .expect("a quoted file value is a string");
}

#[test]
fn a_valid_environment_override_supersedes_an_unusable_file_value() {
    for content in [
        "[auth]\nmaster_key = \"\"\n",
        "[auth]\nmaster_key = \"short-key\"\n",
    ] {
        refuse_unusable_auth_keys(
            Some(content),
            env(&[("ASTER__AUTH__MASTER_KEY", COMPLIANT)]),
        )
        .expect("the environment override is the effective key");
    }
}

#[test]
fn only_the_storage_legacy_key_is_trimmed_like_earlier_releases_sealed() {
    let padded = "  padded-legacy-key\n";
    assert_eq!(
        MasterKeySetting::StorageCredential.legacy_sealing_key(padded),
        "padded-legacy-key"
    );
    assert_eq!(MasterKeySetting::Master.legacy_sealing_key(padded), padded);
    let hint = master_key(
        MasterKeySetting::StorageCredential,
        &format!(" {COMPLIANT} "),
    )
    .unwrap_err()
    .to_string();
    assert!(hint.contains("move the trimmed value to"), "{hint}");
}

#[test]
fn current_names_and_values_are_accepted() {
    for (content, variables) in [
        (
            Some("[auth]\nmaster_key = \"y\"\n"),
            env(&[("ASTER__AUTH__MASTER_KEY", COMPLIANT)]),
        ),
        (
            Some(&*format!(
                "[auth]\nmaster_key = \"{COMPLIANT}\"\nstorage_credential_secret_key = \"{COMPLIANT}\"\n"
            )),
            env(&[]),
        ),
        (
            Some("[auth]\nlegacy_mfa_secret_key = \"\"\n"),
            env(&[("PATH", "")]),
        ),
        (
            Some("not toml ["),
            env(&[("ASTER__AUTH__LEGACY_MFA_SECRET_KEY", "")]),
        ),
        (None, env(&[("ASTER_AUTH_MFA_SECRET_KEY", "x")])),
        (None, env(&[("ASTER__AUTH__JWT_SECRET", "")])),
    ] {
        refuse_unusable_auth_keys(content, variables).expect("the current names are accepted");
    }
}
