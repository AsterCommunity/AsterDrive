//! Drive's runtime context for one upgrade run: the master key (MFA secrets, legacy TOTP import
//! and external-auth provider client secrets) and the clock. Forge's
//! [`ProductContext`](aster_forge_db_migration::ProductContext) carries it to the preflight and
//! to the migrations that read it.
//!
//! TODO(1.0): the legacy TOTP import part is removed with the TOTP import when the history is
//! squashed into a baseline that starts after the adoption (0.1.0).

use std::fmt;

use aster_forge_auth::mfa::MfaSecretKeys;
use aster_forge_crypto::{MasterKey, SecretContext, SecretSealer, decrypt_secret};
use aster_forge_db::clock::Clock;

/// The purpose-bound context of Drive's pre-Forge MFA envelopes. A persistence contract, kept in
/// sync with `src/services/auth/mfa/crypto.rs`.
pub(crate) const LEGACY_MFA_SECRET_CONTEXT: SecretContext =
    SecretContext::new("asterdrive:mfa-secret:v1");

/// The AAD of a pre-Forge `mfa_factors` envelope: its account and method.
pub(crate) fn legacy_factor_aad(user_id: i64, method: &str) -> String {
    format!("mfa_factor:{user_id}:{method}")
}

/// Why a legacy factor envelope could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LegacySecretOpenError {
    /// The run carried no MFA master key (a schema-only or test run).
    MissingKey,
    /// Neither the current nor the configured legacy key opened the envelope.
    Unreadable,
}

#[derive(Clone)]
struct MfaMaterial {
    master_key: MasterKey,
    keys: MfaSecretKeys,
    legacy_mfa_secret_key: Option<String>,
}

/// Drive's runtime context for one migration run.
///
/// `Debug` never shows a key. [`MigrationContext::without_master_key`] is for schema-only runs and
/// tests on fresh databases; a run that has to import legacy TOTP factors needs the MFA keys.
#[derive(Clone)]
pub struct MigrationContext {
    clock: Clock,
    mfa: Option<MfaMaterial>,
}

impl MigrationContext {
    /// The context for a real upgrade: the validated MFA master key, Drive's old MFA key when the
    /// envelopes were sealed with one outside Forge's master-key rule, and the process clock.
    #[must_use]
    pub fn new(master_key: MasterKey, legacy_mfa_secret_key: Option<String>, clock: Clock) -> Self {
        let keys = MfaSecretKeys::new(master_key.clone());
        Self {
            clock,
            mfa: Some(MfaMaterial {
                master_key,
                keys,
                legacy_mfa_secret_key,
            }),
        }
    }

    /// A context without the master key, for runs that create a fresh schema or only step
    /// migrations. A legacy TOTP factor or plaintext provider client secret present when its
    /// migration runs is refused rather than sealed with a guessed key.
    #[must_use]
    pub fn without_master_key(clock: Clock) -> Self {
        Self { clock, mfa: None }
    }

    /// The process clock the migration reads and seals timestamps with.
    #[must_use]
    pub(crate) fn clock(&self) -> Clock {
        self.clock.clone()
    }

    /// The keys Forge's `TotpImport` seals the imported factors with, when the run has them.
    pub(crate) fn mfa_keys(&self) -> Option<MfaSecretKeys> {
        self.mfa.as_ref().map(|material| material.keys.clone())
    }

    /// The master key that seals migrated product secrets, when the run has it.
    pub(crate) fn master_key(&self) -> Option<&MasterKey> {
        self.mfa.as_ref().map(|material| &material.master_key)
    }

    /// Opens one legacy `mfa_factors` envelope: with the current key through the purpose-bound
    /// sealer first, then with the raw legacy key bytes when one was configured.
    pub(crate) fn open_legacy_mfa_secret(
        &self,
        aad: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, LegacySecretOpenError> {
        let Some(material) = self.mfa.as_ref() else {
            return Err(LegacySecretOpenError::MissingKey);
        };
        let sealer = SecretSealer::new(LEGACY_MFA_SECRET_CONTEXT, material.master_key.clone());
        if let Ok(opened) = sealer.open(aad.as_bytes(), ciphertext) {
            return Ok(opened.into_plaintext().to_vec());
        }
        if let Some(legacy_key) = material.legacy_mfa_secret_key.as_deref()
            && let Ok(plaintext) = decrypt_secret(
                legacy_key.as_bytes(),
                LEGACY_MFA_SECRET_CONTEXT.as_str().as_bytes(),
                aad.as_bytes(),
                ciphertext,
            )
        {
            return Ok(plaintext);
        }
        Err(LegacySecretOpenError::Unreadable)
    }
}

impl fmt::Debug for MigrationContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MigrationContext")
            .field("has_mfa_key", &self.mfa.is_some())
            .finish_non_exhaustive()
    }
}
