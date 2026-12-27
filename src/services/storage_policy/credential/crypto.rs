//! Storage policy credential token encryption and flow token hashing.

use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_crypto as hash;
use aster_forge_crypto::SecretSealer;
use serde::{Deserialize, Serialize};

const CONNECTOR_CREDENTIAL_FORMAT_VERSION: u32 = 1;
const CONNECTOR_CREDENTIAL_AAD_PREFIX: &str = "storage_policy_connector_credential";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorCredentialCiphertextEnvelope {
    pub format_version: u32,
    pub connector_id: String,
    pub schema_version: u32,
    pub ciphertext: String,
}

pub fn token_hash(token: &str) -> String {
    hash::sha256_hex(token.as_bytes())
}

pub fn encrypt_token(sealer: &SecretSealer, aad: &[u8], plaintext: &str) -> Result<String> {
    sealer.seal(aad, plaintext.as_bytes()).map_aster_err_ctx(
        "failed to encrypt storage credential token",
        AsterError::internal_error,
    )
}

pub fn decrypt_token(sealer: &SecretSealer, aad: &[u8], ciphertext: &str) -> Result<String> {
    let opened = sealer.open(aad, ciphertext).map_aster_err_ctx(
        "failed to decrypt storage credential token",
        AsterError::database_operation,
    )?;
    String::from_utf8(opened.into_plaintext().to_vec()).map_aster_err_ctx(
        "storage credential token plaintext is not UTF-8",
        AsterError::database_operation,
    )
}

pub fn token_aad(policy_id: i64, provider: &str, token_name: &str) -> String {
    format!("storage_policy_credential:{policy_id}:{provider}:{token_name}")
}

pub fn connector_credential_aad(policy_id: i64, connector_id: &str, schema_version: u32) -> String {
    format!("{CONNECTOR_CREDENTIAL_AAD_PREFIX}:{policy_id}:{connector_id}:{schema_version}")
}

pub fn encrypt_connector_credential(
    sealer: &SecretSealer,
    policy_id: i64,
    connector_id: &str,
    schema_version: u32,
    plaintext: &str,
) -> Result<String> {
    let inner = encrypt_token(
        sealer,
        connector_credential_aad(policy_id, connector_id, schema_version).as_bytes(),
        plaintext,
    )?;
    serde_json::to_string(&ConnectorCredentialCiphertextEnvelope {
        format_version: CONNECTOR_CREDENTIAL_FORMAT_VERSION,
        connector_id: connector_id.to_string(),
        schema_version,
        ciphertext: inner,
    })
    .map_aster_err_ctx(
        "serialize storage connector credential ciphertext envelope",
        AsterError::internal_error,
    )
}

pub fn decrypt_connector_credential(
    sealer: &SecretSealer,
    policy_id: i64,
    connector_id: &str,
    schema_version: u32,
    raw: &str,
) -> Result<String> {
    let envelope: ConnectorCredentialCiphertextEnvelope = serde_json::from_str(raw)
        .map_aster_err_ctx(
            "invalid storage connector credential ciphertext envelope",
            AsterError::database_operation,
        )?;
    if envelope.format_version != CONNECTOR_CREDENTIAL_FORMAT_VERSION
        || envelope.connector_id != connector_id
        || envelope.schema_version != schema_version
    {
        return Err(AsterError::database_operation(
            "storage connector credential ciphertext envelope does not match connector schema",
        ));
    }
    decrypt_token(
        sealer,
        connector_credential_aad(policy_id, connector_id, schema_version).as_bytes(),
        &envelope.ciphertext,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MasterKeySetting;
    use aster_forge_crypto::MasterKey;

    fn context() -> aster_forge_crypto::SecretContext {
        MasterKeySetting::StorageCredential.secret_context()
    }

    fn test_sealer(key: &str) -> SecretSealer {
        SecretSealer::new(
            context(),
            MasterKey::new(key.to_owned()).expect("fixture master key"),
        )
    }

    #[test]
    fn token_ciphertext_round_trips_with_matching_aad() {
        let sealer = test_sealer("storage-token-test-master-key-32bytes");
        let aad = token_aad(7, "microsoft_graph", "access");
        let encrypted = encrypt_token(&sealer, aad.as_bytes(), "secret-token").unwrap();

        assert_ne!(encrypted, "secret-token");
        assert_eq!(
            decrypt_token(&sealer, aad.as_bytes(), &encrypted).unwrap(),
            "secret-token"
        );
    }

    #[test]
    fn one_sealer_is_reusable_across_envelopes() {
        let sealer = test_sealer("storage-token-test-master-key-32bytes");
        assert_eq!(sealer.context(), context());
        let access_aad = token_aad(7, "microsoft_graph", "access");
        let refresh_aad = token_aad(7, "microsoft_graph", "refresh");
        let access = encrypt_token(&sealer, access_aad.as_bytes(), "access-token").unwrap();
        let refresh = encrypt_token(&sealer, refresh_aad.as_bytes(), "refresh-token").unwrap();

        assert_eq!(
            decrypt_token(&sealer, access_aad.as_bytes(), &access).unwrap(),
            "access-token"
        );
        assert_eq!(
            decrypt_token(&sealer, refresh_aad.as_bytes(), &refresh).unwrap(),
            "refresh-token"
        );
        assert!(decrypt_token(&sealer, access_aad.as_bytes(), &refresh).is_err());
    }

    #[test]
    fn token_ciphertext_rejects_wrong_aad() {
        let sealer = test_sealer("storage-token-test-master-key-32bytes");
        let encrypted = encrypt_token(&sealer, b"aad-one", "secret-token").unwrap();

        assert!(decrypt_token(&sealer, b"aad-two", &encrypted).is_err());
    }

    #[test]
    fn token_ciphertext_rejects_short_master_key() {
        let error = MasterKey::new("short".to_owned()).expect_err("short key must be refused");

        assert!(error.to_string().contains("shorter than 32 bytes"));
    }

    #[test]
    fn connector_credential_envelope_binds_policy_connector_and_schema() {
        let sealer = test_sealer("storage-static-test-master-key-32bytes");
        let encrypted =
            encrypt_connector_credential(&sealer, 7, "asterdrive.storage.s3", 1, "{\"x\":1}")
                .unwrap();
        assert!(encrypted.contains("format_version"));
        assert_eq!(
            decrypt_connector_credential(&sealer, 7, "asterdrive.storage.s3", 1, &encrypted)
                .unwrap(),
            "{\"x\":1}"
        );
        assert!(
            decrypt_connector_credential(&sealer, 8, "asterdrive.storage.s3", 1, &encrypted)
                .is_err()
        );
        assert!(
            decrypt_connector_credential(&sealer, 7, "asterdrive.storage.sftp", 1, &encrypted)
                .is_err()
        );
        assert!(
            decrypt_connector_credential(&sealer, 7, "asterdrive.storage.s3", 2, &encrypted)
                .is_err()
        );
    }

    #[test]
    fn storage_credentials_sealed_with_a_trimmed_key_stay_readable() {
        // Earlier releases trimmed the configured key before sealing; a key configured with
        // surrounding whitespace now fails the master-key rule at startup, and after the
        // operator removes the whitespace the stored envelopes open under the trimmed key.
        let trimmed_key = "storage-token-test-master-key-32bytes";
        let padded_key = " storage-token-test-master-key-32bytes ";
        let aad = token_aad(7, "microsoft_graph", "access");
        let legacy = aster_forge_crypto::encrypt_secret(
            trimmed_key.as_bytes(),
            context().as_str().as_bytes(),
            aad.as_bytes(),
            b"opaque-access-token",
        )
        .unwrap();
        let sealer = test_sealer(trimmed_key);
        assert_eq!(
            decrypt_token(&sealer, aad.as_bytes(), &legacy).unwrap(),
            "opaque-access-token"
        );
        assert!(MasterKey::new(padded_key.to_owned()).is_err());
    }

    #[test]
    fn existing_storage_v1_fixture_remains_readable_without_migration() {
        let sealer = test_sealer("forge-secret-envelope-test-master-key");
        let plaintext = decrypt_token(
            &sealer,
            b"storage_policy_credential:9:microsoft_graph:access",
            "v1:AAECAwQFBgcICQoL:lVf2A9KFG97Bm8ru8l9wF-i_taTNtAbZ-MYT3Kujr95sOUE",
        )
        .expect("existing storage credential v1 fixture should decrypt");

        assert_eq!(plaintext, "opaque-access-token");
    }
}
