use aster_forge_crypto::MasterKeyProblem;

use super::{MasterKeySetting, generate_secret, master_key, refuse_unusable_auth_keys};

/// The values the loader's environment source sets, by dotted key (`auth.master_key`).
fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn check(content: Option<&str>, env: Vec<(String, String)>) -> crate::errors::Result<()> {
    refuse_unusable_auth_keys(content, |key| {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    })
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
            env(&[("auth.master_key", "")]),
            MasterKeySetting::Master,
        ),
        (
            None,
            env(&[("auth.storage_credential_secret_key", "")]),
            MasterKeySetting::StorageCredential,
        ),
    ] {
        let error = check(content, variables)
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
            env(&[("auth.storage_credential_secret_key", "short-key")]),
            MasterKeySetting::StorageCredential,
        ),
        (
            None,
            env(&[("auth.master_key", &"a".repeat(40))]),
            MasterKeySetting::Master,
        ),
        // An empty override supersedes a compliant file value.
        (
            Some(&*format!("[auth]\nmaster_key = \"{COMPLIANT}\"\n")),
            env(&[("auth.master_key", "")]),
            MasterKeySetting::Master,
        ),
    ] {
        let error = check(content, variables)
            .expect_err("a non-compliant effective key must be refused before generation")
            .to_string();
        assert!(error.contains(setting.name()), "{error}");
        assert!(error.contains(setting.legacy_name()), "{error}");
        assert!(!error.contains("short-key"), "{error}");
    }
}

#[test]
fn non_string_file_keys_are_refused_unless_the_environment_supersedes_them() {
    // A key written as a TOML number is refused too, unless an override supersedes it.
    for content in [
        "[auth]\nmaster_key = 1234567890\n",
        "[auth]\nmaster_key = true\n",
    ] {
        let error = check(Some(content), env(&[]))
            .expect_err("a non-string key must be refused before generation")
            .to_string();
        assert!(
            error.contains("auth.master_key in config.toml is not a quoted string"),
            "{error}"
        );
        assert!(error.contains("auth.legacy_mfa_secret_key"), "{error}");
        check(Some(content), env(&[("auth.master_key", COMPLIANT)]))
            .expect("the environment override supersedes the file value");
    }
    // In the file the value is a TOML string and is loaded as written.
    check(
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
        check(Some(content), env(&[("auth.master_key", COMPLIANT)]))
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
            env(&[("auth.master_key", COMPLIANT)]),
        ),
        (
            Some(&*format!(
                "[auth]\nmaster_key = \"{COMPLIANT}\"\nstorage_credential_secret_key = \"{COMPLIANT}\"\n"
            )),
            env(&[]),
        ),
        (
            Some("[auth]\nlegacy_mfa_secret_key = \"\"\n"),
            env(&[("path", "")]),
        ),
        (
            Some("not toml ["),
            env(&[("auth.legacy_mfa_secret_key", "")]),
        ),
    ] {
        check(content, variables).expect("the current names are accepted");
    }
}

/// The environment value decides when both are set; an absent secret is generated later.
#[test]
fn a_short_effective_jwt_secret_is_refused_and_a_missing_one_is_not() {
    let compliant = format!("[auth]\njwt_secret = \"{COMPLIANT}\"\n");
    for (content, variables, length) in [
        (Some("[auth]\njwt_secret = \"\"\n"), env(&[]), 0),
        (Some("[auth]\njwt_secret = \"short\"\n"), env(&[]), 5),
        (Some(&*compliant), env(&[("auth.jwt_secret", "")]), 0),
        (None, env(&[("auth.jwt_secret", "")]), 0),
        (None, env(&[("auth.jwt_secret", "short")]), 5),
    ] {
        let error = check(content, variables)
            .expect_err("a short JWT secret must be refused before generation")
            .to_string();
        assert!(error.contains("auth.jwt_secret"), "{error}");
        assert!(error.contains(&format!("got {length} bytes")), "{error}");
    }

    for (content, variables) in [
        (None, env(&[])),
        (Some("[auth]\n"), env(&[])),
        (Some(&*compliant), env(&[])),
        (
            Some("[auth]\njwt_secret = \"\"\n"),
            env(&[("auth.jwt_secret", COMPLIANT)]),
        ),
    ] {
        check(content, variables).unwrap();
    }
}
