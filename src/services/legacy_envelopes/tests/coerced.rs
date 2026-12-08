//! Keys earlier releases read through config-rs's `try_parsing`: the reseal opens what they
//! sealed with the coerced text, with no operator action for an unchanged environment key.

use super::{CURRENT_KEY, SECRET, legacy_mfa_seal};
use crate::config::AuthConfig;
use crate::config::auth_secrets::MasterKeySetting;
use crate::services::auth::mfa::crypto;
use crate::services::legacy_envelopes::{EnvelopeKeys, Resealed};

fn keys(current: &str, legacy: Option<&str>) -> EnvelopeKeys {
    EnvelopeKeys::new(
        &AuthConfig {
            master_key: current.to_owned(),
            storage_credential_secret_key: CURRENT_KEY.to_owned(),
            legacy_mfa_secret_key: legacy.map(str::to_owned),
            ..AuthConfig::default()
        },
        MasterKeySetting::Master,
        crypto::MFA_SECRET_CONTEXT,
    )
    .expect("test keys are valid")
}

fn reopens_under(current: &str, resealed: &Resealed) {
    let Resealed::Replaced(envelope) = resealed else {
        panic!("the legacy envelope must be resealed: {resealed:?}");
    };
    let auth = AuthConfig {
        master_key: current.to_owned(),
        ..AuthConfig::default()
    };
    assert_eq!(
        crypto::decrypt_secret(&auth, b"aad", envelope)
            .unwrap()
            .as_slice(),
        SECRET
    );
}

/// A legacy setting copied from an environment variable: the earlier release sealed with the
/// coerced text, a boolean-like or an integer one.
#[test]
fn a_legacy_setting_opens_what_its_coerced_form_sealed() {
    for (configured, sealed_with) in [("TRUE", "true"), ("0071234", "71234")] {
        let keys = keys(CURRENT_KEY, Some(configured));
        let resealed = keys
            .reseal(b"aad", &legacy_mfa_seal(sealed_with, "aad"))
            .unwrap();
        reopens_under(CURRENT_KEY, &resealed);
    }
}

/// A legacy setting from `config.toml` was never coerced: it opens what it sealed as written.
#[test]
fn a_file_sourced_numeric_legacy_key_opens_verbatim() {
    let keys = keys(CURRENT_KEY, Some("0071234"));
    let resealed = keys
        .reseal(b"aad", &legacy_mfa_seal("0071234", "aad"))
        .unwrap();
    reopens_under(CURRENT_KEY, &resealed);
}

/// An unchanged all-digit environment key longer than an `i64`: the earlier release sealed with
/// its lossy `f64` text. With no legacy setting at all, the reseal opens and reseals it under the
/// key as configured now.
#[test]
fn an_unchanged_long_numeric_key_is_migrated_without_a_legacy_setting() {
    let current = "1234567890123456789012345678901234567890";
    let sealed_with = "1234567890123456800000000000000000000000";
    let keys = keys(current, None);

    let resealed = keys
        .reseal(b"aad", &legacy_mfa_seal(sealed_with, "aad"))
        .unwrap();

    reopens_under(current, &resealed);
    // A key sealed with neither form stays unreadable.
    assert_eq!(
        keys.reseal(b"aad", &legacy_mfa_seal("another-key-entirely", "aad"))
            .unwrap(),
        Resealed::Unreadable
    );
}
