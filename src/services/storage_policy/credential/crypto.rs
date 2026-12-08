//! Storage policy credential token encryption and flow token hashing.

use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_crypto as hash;
use aster_forge_crypto::{SecretContext, SecretSealer};
use serde::{Deserialize, Serialize};

/// Context of every storage credential envelope; a persistence contract (changing it makes
/// stored credentials unreadable).
pub(crate) const STORAGE_CREDENTIAL_CONTEXT: SecretContext =
    SecretContext::new("asterdrive:storage-credential-token:v1");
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

/// The sealer of storage credentials under the configured
/// `auth.storage_credential_secret_key`, validated as a [`aster_forge_crypto::MasterKey`] (never
/// trimmed; startup refuses a non-compliant key).
fn sealer(master_key: &str) -> Result<SecretSealer> {
    Ok(SecretSealer::new(
        STORAGE_CREDENTIAL_CONTEXT,
        crate::config::auth_secrets::master_key(
            crate::config::auth_secrets::MasterKeySetting::StorageCredential,
            master_key,
        )?,
    ))
}

pub fn encrypt_token(master_key: &str, aad: &[u8], plaintext: &str) -> Result<String> {
    sealer(master_key)?
        .seal(aad, plaintext.as_bytes())
        .map_aster_err_ctx(
            "failed to encrypt storage credential token",
            AsterError::internal_error,
        )
}

pub fn decrypt_token(master_key: &str, aad: &[u8], ciphertext: &str) -> Result<String> {
    let opened = sealer(master_key)?
        .open(aad, ciphertext)
        .map_aster_err_ctx(
            "failed to decrypt storage credential token",
            AsterError::database_operation,
        )?;
    // Copies the plaintext out; the opened buffer is zeroed when it drops.
    String::from_utf8(opened.plaintext().to_vec()).map_aster_err_ctx(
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
    master_key: &str,
    policy_id: i64,
    connector_id: &str,
    schema_version: u32,
    plaintext: &str,
) -> Result<String> {
    let inner = encrypt_token(
        master_key,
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
    master_key: &str,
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
        master_key,
        connector_credential_aad(policy_id, connector_id, schema_version).as_bytes(),
        &envelope.ciphertext,
    )
}

/// Opens a connector credential ciphertext envelope (JSON) owned by `owner_id` with the current
/// or the legacy key, for a startup step that runs before the reseal of legacy envelopes. `None`
/// when neither key opens it.
// TODO(1.0): legacy storage credential envelope reseal; remove when every supported upgrade path
// starts from a release that seals with MasterKey
pub(crate) fn open_connector_credential(
    keys: &crate::services::legacy_envelopes::EnvelopeKeys,
    owner_id: i64,
    connector_id: &str,
    schema_version: u32,
    raw: &str,
) -> Option<String> {
    let envelope = serde_json::from_str::<ConnectorCredentialCiphertextEnvelope>(raw).ok()?;
    if envelope.format_version != CONNECTOR_CREDENTIAL_FORMAT_VERSION
        || envelope.connector_id != connector_id
        || envelope.schema_version != schema_version
    {
        return None;
    }
    let aad = connector_credential_aad(owner_id, connector_id, schema_version);
    let opened = keys.open(aad.as_bytes(), &envelope.ciphertext)?;
    String::from_utf8(opened.plaintext().to_vec()).ok()
}

/// Reseals the inner envelope of a connector credential ciphertext envelope (JSON) owned by
/// `owner_id` (a storage policy or a remote storage target), for the startup reseal of legacy
/// envelopes. A value that is not such an envelope is malformed: no key opens it.
// TODO(1.0): legacy storage credential envelope reseal; remove when every supported upgrade path
// starts from a release that seals with MasterKey
pub(crate) fn reseal_connector_credential(
    keys: &crate::services::legacy_envelopes::EnvelopeKeys,
    owner_id: i64,
    raw: &str,
) -> Result<crate::services::legacy_envelopes::Resealed> {
    use crate::services::legacy_envelopes::Resealed;

    let Ok(mut envelope) = serde_json::from_str::<ConnectorCredentialCiphertextEnvelope>(raw)
    else {
        return Ok(Resealed::Malformed);
    };
    let aad = connector_credential_aad(owner_id, &envelope.connector_id, envelope.schema_version);
    match keys.reseal(aad.as_bytes(), &envelope.ciphertext)? {
        Resealed::Replaced(inner) => {
            envelope.ciphertext = inner;
            serde_json::to_string(&envelope)
                .map(Resealed::Replaced)
                .map_aster_err_ctx(
                    "serialize storage connector credential ciphertext envelope",
                    AsterError::internal_error,
                )
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_ciphertext_round_trips_with_matching_aad() {
        let key = "storage-token-test-master-key-32bytes";
        let aad = token_aad(7, "microsoft_graph", "access");
        let encrypted = encrypt_token(key, aad.as_bytes(), "secret-token").unwrap();

        assert_ne!(encrypted, "secret-token");
        assert_eq!(
            decrypt_token(key, aad.as_bytes(), &encrypted).unwrap(),
            "secret-token"
        );
    }

    #[test]
    fn token_ciphertext_rejects_wrong_aad() {
        let key = "storage-token-test-master-key-32bytes";
        let encrypted = encrypt_token(key, b"aad-one", "secret-token").unwrap();

        assert!(decrypt_token(key, b"aad-two", &encrypted).is_err());
    }

    #[test]
    fn token_ciphertext_rejects_keys_master_key_rejects() {
        for key in [
            "short",
            " storage-token-test-master-key-32bytes ",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let error = encrypt_token(key, b"aad", "secret-token").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("auth.storage_credential_secret_key"),
                "{error}"
            );
        }
    }

    #[test]
    fn envelopes_sealed_under_a_trimmed_key_stay_readable_once_whitespace_is_removed() {
        // The previous wrapper trimmed its key before sealing, so this fixture was sealed under
        // the key without the padding an operator may have configured around it.
        let configured_before = "  forge-secret-envelope-test-master-key\n";
        let configured_after = configured_before.trim();
        let envelope = "v1:AAECAwQFBgcICQoL:lVf2A9KFG97Bm8ru8l9wF-i_taTNtAbZ-MYT3Kujr95sOUE";
        let aad = b"storage_policy_credential:9:microsoft_graph:access";

        assert!(decrypt_token(configured_before, aad, envelope).is_err());
        assert_eq!(
            decrypt_token(configured_after, aad, envelope).unwrap(),
            "opaque-access-token"
        );
    }

    #[test]
    fn connector_credential_envelope_binds_policy_connector_and_schema() {
        let key = "storage-static-test-master-key-32bytes";
        let encrypted =
            encrypt_connector_credential(key, 7, "asterdrive.storage.s3", 1, "{\"x\":1}").unwrap();
        assert!(encrypted.contains("format_version"));
        assert_eq!(
            decrypt_connector_credential(key, 7, "asterdrive.storage.s3", 1, &encrypted).unwrap(),
            "{\"x\":1}"
        );
        assert!(
            decrypt_connector_credential(key, 8, "asterdrive.storage.s3", 1, &encrypted).is_err()
        );
        assert!(
            decrypt_connector_credential(key, 7, "asterdrive.storage.sftp", 1, &encrypted).is_err()
        );
        assert!(
            decrypt_connector_credential(key, 7, "asterdrive.storage.s3", 2, &encrypted).is_err()
        );
    }

    #[test]
    fn existing_storage_v1_fixture_remains_readable_without_migration() {
        let plaintext = decrypt_token(
            "forge-secret-envelope-test-master-key",
            b"storage_policy_credential:9:microsoft_graph:access",
            "v1:AAECAwQFBgcICQoL:lVf2A9KFG97Bm8ru8l9wF-i_taTNtAbZ-MYT3Kujr95sOUE",
        )
        .expect("existing storage credential v1 fixture should decrypt");

        assert_eq!(plaintext, "opaque-access-token");
    }
}
