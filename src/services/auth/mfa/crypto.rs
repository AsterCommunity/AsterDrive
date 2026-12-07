//! MFA secret 加密与 token hash。

use crate::config::AuthConfig;
use crate::config::auth_secrets::{MasterKeySetting, master_key};
use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_crypto as hash;
use aster_forge_crypto::{SecretContext, SecretSealer};
use zeroize::Zeroizing;

/// Context of every MFA secret envelope; a persistence contract (changing it makes stored
/// secrets unreadable).
pub(crate) const MFA_SECRET_CONTEXT: SecretContext = SecretContext::new("asterdrive:mfa-secret:v1");

pub fn token_hash(token: &str) -> String {
    hash::sha256_hex(token.as_bytes())
}

/// The sealer of MFA secrets under `auth.master_key`.
fn sealer(auth: &AuthConfig) -> Result<SecretSealer> {
    Ok(SecretSealer::new(
        MFA_SECRET_CONTEXT,
        master_key(
            MasterKeySetting::Master,
            auth.envelope_key(MasterKeySetting::Master),
        )?,
    ))
}

pub fn encrypt_secret(auth: &AuthConfig, aad: &[u8], plaintext: &[u8]) -> Result<String> {
    sealer(auth)?
        .seal(aad, plaintext)
        .map_aster_err_ctx("failed to encrypt MFA secret", AsterError::internal_error)
}

/// The secret, zeroed when the returned buffer drops.
pub fn decrypt_secret(
    auth: &AuthConfig,
    aad: &[u8],
    ciphertext: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    sealer(auth)?
        .open(aad, ciphertext)
        .map(aster_forge_crypto::OpenedSecret::into_plaintext)
        .map_aster_err_ctx(
            "failed to decrypt MFA secret",
            AsterError::database_operation,
        )
}

pub fn factor_aad(user_id: i64, method: &str) -> String {
    format!("mfa_factor:{user_id}:{method}")
}

pub fn setup_flow_aad(user_id: i64) -> String {
    format!("mfa_totp_setup:{user_id}")
}

#[cfg(test)]
mod tests {
    use super::{MFA_SECRET_CONTEXT, decrypt_secret, encrypt_secret, factor_aad};
    use crate::config::AuthConfig;
    use crate::config::auth_secrets::{MasterKeySetting, master_key};

    const TEST_MASTER_KEY: &str = "forge-secret-envelope-test-master-key";
    const TEST_SECRET: &[u8] = b"JBSWY3DPEHPK3PXP";

    fn auth(master_key: &str) -> AuthConfig {
        AuthConfig {
            master_key: master_key.to_string(),
            ..AuthConfig::default()
        }
    }

    #[test]
    fn mfa_secret_round_trips_only_with_matching_factor_aad() {
        let auth = auth(TEST_MASTER_KEY);
        let aad = factor_aad(7, "totp");
        let ciphertext =
            encrypt_secret(&auth, aad.as_bytes(), TEST_SECRET).expect("MFA secret should encrypt");

        assert_eq!(
            decrypt_secret(&auth, aad.as_bytes(), &ciphertext)
                .expect("matching MFA factor AAD should decrypt")
                .as_slice(),
            TEST_SECRET
        );
        assert!(
            decrypt_secret(&auth, factor_aad(8, "totp").as_bytes(), &ciphertext).is_err(),
            "another user's factor AAD must not decrypt the secret"
        );
        assert!(
            decrypt_secret(
                &auth,
                factor_aad(7, "recovery_code").as_bytes(),
                &ciphertext
            )
            .is_err(),
            "another factor method's AAD must not decrypt the secret"
        );
    }

    #[test]
    fn existing_mfa_v1_fixture_remains_readable_without_migration() {
        let plaintext = decrypt_secret(
            &auth(TEST_MASTER_KEY),
            b"mfa_factor:7:totp",
            "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
        )
        .expect("existing MFA v1 fixture should decrypt");

        assert_eq!(MFA_SECRET_CONTEXT.as_str(), "asterdrive:mfa-secret:v1");
        assert_eq!(plaintext.as_slice(), TEST_SECRET);
    }

    #[test]
    fn mfa_wrapper_refuses_a_key_master_key_rejects() {
        let error = encrypt_secret(&auth("short-mfa-key"), b"aad", TEST_SECRET)
            .expect_err("a short MFA key must be refused");
        assert!(error.to_string().contains("auth.master_key"), "{error}");
    }
}
