//! External-auth provider client secrets at rest: sealed with the auth master key
//! (`auth.mfa_secret_key`) under a purpose-bound context and bound to their provider row by
//! authenticated data.
//!
//! The sealing purpose is a persistence contract: changing [`CLIENT_SECRET_CONTEXT`] or
//! [`client_secret_aad`] makes stored envelopes unreadable. The migration
//! `m20261231_000001_seal_external_auth_client_secrets` seals every non-empty legacy plaintext
//! `client_secret` into `sealed_client_secret` and drops the plaintext column; the runtime seals
//! secrets on create and update and opens them only when building a provider driver's
//! configuration.
//!
//! `OpenClientSecretError` never carries the secret or the envelope: its text only names the
//! provider id and the configured key the operator can fix.

use aster_forge_crypto::{CryptoError, MasterKey, SecretContext, SecretSealer};

/// The sealing purpose of external-auth provider client secrets. A persistence contract.
pub const CLIENT_SECRET_CONTEXT: SecretContext =
    SecretContext::new("com.astercosm.drive.external-auth/client-secret/v1");

/// The authenticated data binding a client-secret envelope to its provider row.
#[must_use]
pub fn client_secret_aad(provider_id: i64) -> String {
    format!("external_auth_providers:{provider_id}")
}

fn sealer(master_key: &MasterKey) -> SecretSealer {
    SecretSealer::new(CLIENT_SECRET_CONTEXT, master_key.clone())
}

/// Seals `secret` as the client secret of external-auth provider `provider_id`.
///
/// # Errors
///
/// The classified encryption error of the secret envelope primitives.
pub fn seal_client_secret(
    master_key: &MasterKey,
    provider_id: i64,
    secret: &str,
) -> Result<String, CryptoError> {
    sealer(master_key).seal(client_secret_aad(provider_id).as_bytes(), secret.as_bytes())
}

/// Why a stored provider client secret did not open.
#[derive(Debug)]
pub enum OpenClientSecretError {
    /// The envelope is well formed but the configured key does not open it: it was sealed with
    /// another `auth.mfa_secret_key`, or it belongs to another provider.
    WrongMasterKey {
        /// The provider row the envelope is bound to.
        provider_id: i64,
    },
    /// The stored value is not a secret envelope this version reads.
    Unreadable {
        /// The provider row the envelope belongs to.
        provider_id: i64,
        /// The classified envelope error.
        source: CryptoError,
    },
    /// The envelope opened, but to bytes that are not text: it was not sealed by this product.
    NotText {
        /// The provider row the envelope belongs to.
        provider_id: i64,
    },
}

impl std::fmt::Display for OpenClientSecretError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongMasterKey { provider_id } => write!(
                formatter,
                "auth.mfa_secret_key does not open the client secret of external auth provider \
                 #{provider_id}: it was sealed with another master key; start with that key, or \
                 save the secret again"
            ),
            Self::Unreadable { provider_id, .. } => write!(
                formatter,
                "the stored client secret of external auth provider #{provider_id} is not a \
                 readable secret envelope"
            ),
            Self::NotText { provider_id } => write!(
                formatter,
                "the stored client secret of external auth provider #{provider_id} opened to \
                 bytes that are not text"
            ),
        }
    }
}

impl std::error::Error for OpenClientSecretError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable { source, .. } => Some(source),
            Self::WrongMasterKey { .. } | Self::NotText { .. } => None,
        }
    }
}

/// Opens the stored envelope of external-auth provider `provider_id`.
///
/// # Errors
///
/// [`OpenClientSecretError::WrongMasterKey`] when the key does not open it (another key or
/// another provider's envelope), [`OpenClientSecretError::Unreadable`] for a malformed envelope,
/// [`OpenClientSecretError::NotText`] for an envelope of bytes.
pub fn open_client_secret(
    master_key: &MasterKey,
    provider_id: i64,
    envelope: &str,
) -> Result<String, OpenClientSecretError> {
    let opened = sealer(master_key)
        .open(client_secret_aad(provider_id).as_bytes(), envelope)
        .map_err(|source| match source {
            CryptoError::SecretEnvelopeAuthentication => {
                OpenClientSecretError::WrongMasterKey { provider_id }
            }
            source @ (CryptoError::MalformedPasswordHash(_)
            | CryptoError::InvalidPasswordHashParams(_)
            | CryptoError::UnsupportedPasswordHash(_)
            | CryptoError::PasswordHashing(_)
            | CryptoError::InvalidPasswordHashPolicy { .. }
            | CryptoError::PasswordHashVerificationLimit { .. }
            | CryptoError::MessageAuthentication(_)
            | CryptoError::MacMismatch
            | CryptoError::InvalidSecretEnvelopePolicy
            | CryptoError::InvalidSecretEnvelope
            | CryptoError::UnsupportedSecretEnvelopeVersion
            | CryptoError::SecretEnvelopeKeyDerivation
            | CryptoError::SecretEnvelopeEncryption) => OpenClientSecretError::Unreadable {
                provider_id,
                source,
            },
        })?;
    String::from_utf8(opened.into_plaintext().to_vec())
        .map_err(|_| OpenClientSecretError::NotText { provider_id })
}

#[cfg(test)]
mod tests;
