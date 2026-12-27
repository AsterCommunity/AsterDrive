//! MFA secret sealing and token hashing.

use crate::config::MasterKeySetting;
use crate::errors::{AsterError, Result};
use aster_forge_crypto::SecretContext;

/// The purpose-bound context of MFA secret envelopes. A persistence contract: changing it makes
/// existing envelopes unreadable.
pub const MFA_SECRET_CONTEXT: SecretContext = MasterKeySetting::Master.secret_context();

/// Opens an MFA envelope sealed by an earlier release with the raw configured key bytes (padded
/// or short keys included), for the one-time legacy reseal.
///
/// # Errors
/// Returns a configuration error when `legacy_key` cannot open `ciphertext`.
pub fn open_with_legacy_key(legacy_key: &str, aad: &[u8], ciphertext: &str) -> Result<Vec<u8>> {
    aster_forge_crypto::decrypt_secret(
        legacy_key.as_bytes(),
        MFA_SECRET_CONTEXT.as_str().as_bytes(),
        aad,
        ciphertext,
    )
    .map_err(|_| {
        AsterError::config_error(
            "a legacy MFA envelope cannot be opened with auth.legacy_mfa_secret_key",
        )
    })
}

pub fn factor_aad(user_id: i64, method: &str) -> String {
    format!("mfa_factor:{user_id}:{method}")
}

pub fn setup_flow_aad(user_id: i64) -> String {
    format!("mfa_totp_setup:{user_id}")
}

#[cfg(test)]
mod tests {
    use super::{MFA_SECRET_CONTEXT, factor_aad};
    use aster_forge_crypto::{MasterKey, SecretSealer};

    const TEST_MASTER_KEY: &str = "forge-secret-envelope-test-master-key";
    const TEST_SECRET: &[u8] = b"JBSWY3DPEHPK3PXP";

    fn test_sealer() -> SecretSealer {
        SecretSealer::new(
            MFA_SECRET_CONTEXT,
            MasterKey::new(TEST_MASTER_KEY.to_owned()).expect("fixture master key"),
        )
    }

    #[test]
    fn mfa_secret_round_trips_only_with_matching_factor_aad() {
        let sealer = test_sealer();
        let aad = factor_aad(7, "totp");
        let ciphertext = sealer
            .seal(aad.as_bytes(), TEST_SECRET)
            .expect("MFA secret should encrypt");

        assert_eq!(
            sealer
                .open(aad.as_bytes(), &ciphertext)
                .expect("matching MFA factor AAD should decrypt")
                .plaintext(),
            TEST_SECRET
        );
        assert!(
            sealer
                .open(factor_aad(8, "totp").as_bytes(), &ciphertext)
                .is_err(),
            "another user's factor AAD must not decrypt the secret"
        );
        assert!(
            sealer
                .open(factor_aad(7, "recovery_code").as_bytes(), &ciphertext)
                .is_err(),
            "another factor method's AAD must not decrypt the secret"
        );
    }

    #[test]
    fn existing_mfa_v1_fixture_remains_readable_without_migration() {
        let opened = test_sealer()
            .open(
                b"mfa_factor:7:totp",
                "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
            )
            .expect("existing MFA v1 fixture should decrypt");

        assert_eq!(MFA_SECRET_CONTEXT.as_str(), "asterdrive:mfa-secret:v1");
        assert_eq!(opened.plaintext(), TEST_SECRET);
    }

    #[test]
    fn mfa_key_outside_the_master_key_rule_is_refused() {
        let error = MasterKey::new("short".to_owned()).expect_err("short key must be refused");
        assert!(error.to_string().contains("shorter than 32 bytes"));
        let error = MasterKey::new(" padded-master-key-for-mfa-envelopes ".to_owned())
            .expect_err("padded key must be refused");
        assert!(error.to_string().contains("whitespace"));
    }
}
