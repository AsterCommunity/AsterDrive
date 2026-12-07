//! Startup step resealing MFA secrets sealed with a key `MasterKey` refuses.
//!
//! Before Drive adopted Forge master keys, MFA secrets were sealed with the raw bytes of the
//! configured key, which had no validation. A deployment whose key fails
//! [`aster_forge_crypto::MasterKey::new`] moves that key to `auth.legacy_mfa_secret_key` and
//! configures a compliant `auth.master_key`; this step then opens every envelope the current
//! key cannot open with the legacy key bytes and reseals it under the current key.
//!
//! The step runs on every primary start and is idempotent: an envelope the current key opens is
//! left alone, so a rerun does nothing. Each reseal is a conditional update on the envelope it
//! read, so instances starting together never overwrite each other or a newer secret.
//!
//! TODO(v1.0.0): remove legacy MFA envelope migration

use chrono::Utc;
use sea_orm::DatabaseConnection;

use crate::config::AuthConfig;
use crate::db::repository::{mfa_factor_repo, mfa_totp_setup_flow_repo};
use crate::errors::{AsterError, MapAsterErr, Result};

use super::crypto;

/// Rows read per page.
const PAGE_SIZE: u64 = 256;
/// Unreadable ids named in a startup error; the rest are counted.
const MAX_LISTED_IDS: usize = 20;

/// What [`migrate_legacy_mfa_envelopes`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LegacyMfaEnvelopeReport {
    /// Factors resealed under the current key by this run.
    pub resealed_factors: u64,
    /// Pending TOTP setup flows resealed under the current key by this run.
    pub resealed_setup_flows: u64,
    /// Factors neither key opens: their users must enroll MFA again.
    pub unreadable_factor_ids: Vec<i64>,
    /// Pending setup flows neither key opens: they expire on their own, and the user starts
    /// the setup again.
    pub unreadable_setup_flow_ids: Vec<i64>,
}

/// One envelope as stored, with the AAD it was sealed with.
struct StoredEnvelope {
    id: i64,
    aad: String,
    ciphertext: String,
}

enum Resealed {
    /// The current key opens it already.
    Current,
    /// The legacy key opened it; this is the envelope sealed under the current key.
    Replacement(String),
    /// Neither key opens it.
    Unreadable,
}

/// Reseals legacy MFA envelopes; see the module documentation.
///
/// # Errors
///
/// Refuses startup when a factor's envelope does not open with `auth.master_key` and no
/// `auth.legacy_mfa_secret_key` is configured, naming the fix. Database and sealing failures are
/// returned as they are.
pub(crate) async fn migrate_legacy_mfa_envelopes(
    db: &DatabaseConnection,
    auth: &AuthConfig,
) -> Result<LegacyMfaEnvelopeReport> {
    let mut report = LegacyMfaEnvelopeReport::default();
    let legacy_key = auth.legacy_mfa_secret_key.as_deref();

    let mut after_id = 0;
    loop {
        let page = mfa_factor_repo::find_page_after(db, after_id, PAGE_SIZE).await?;
        let Some(last) = page.last() else {
            break;
        };
        after_id = last.id;
        for factor in page {
            let envelope = StoredEnvelope {
                id: factor.id,
                aad: crypto::factor_aad(
                    factor.user_id,
                    super::persistent_factor_method_label(factor.method),
                ),
                ciphertext: factor.secret_ciphertext,
            };
            match reseal(auth, legacy_key, &envelope)? {
                Resealed::Current => {}
                Resealed::Replacement(replacement) => {
                    if mfa_factor_repo::replace_secret_ciphertext(
                        db,
                        envelope.id,
                        &envelope.ciphertext,
                        &replacement,
                    )
                    .await?
                    {
                        report.resealed_factors += 1;
                    }
                }
                Resealed::Unreadable => report.unreadable_factor_ids.push(envelope.id),
            }
        }
    }

    let now = Utc::now();
    let mut after_id = 0;
    loop {
        let page =
            mfa_totp_setup_flow_repo::find_active_page_after(db, after_id, PAGE_SIZE, now).await?;
        let Some(last) = page.last() else {
            break;
        };
        after_id = last.id;
        for flow in page {
            let envelope = StoredEnvelope {
                id: flow.id,
                aad: crypto::setup_flow_aad(flow.user_id),
                ciphertext: flow.secret_ciphertext,
            };
            match reseal(auth, legacy_key, &envelope)? {
                Resealed::Current => {}
                Resealed::Replacement(replacement) => {
                    if mfa_totp_setup_flow_repo::replace_secret_ciphertext(
                        db,
                        envelope.id,
                        &envelope.ciphertext,
                        &replacement,
                    )
                    .await?
                    {
                        report.resealed_setup_flows += 1;
                    }
                }
                Resealed::Unreadable => report.unreadable_setup_flow_ids.push(envelope.id),
            }
        }
    }

    if legacy_key.is_none() && !report.unreadable_factor_ids.is_empty() {
        return Err(AsterError::config_error(format!(
            "{} MFA factor(s) cannot be opened with auth.master_key (ids: {}). They were sealed \
             with the key configured before this upgrade: set auth.legacy_mfa_secret_key to that \
             previous value and start again, and they are resealed under auth.master_key. If the \
             previous key is lost, set auth.legacy_mfa_secret_key to any value: startup then \
             lists these factors as unreadable and continues, and their users enroll MFA again \
             after an administrator resets it",
            report.unreadable_factor_ids.len(),
            listed_ids(&report.unreadable_factor_ids),
        )));
    }
    log_report(&report);
    Ok(report)
}

fn reseal(
    auth: &AuthConfig,
    legacy_key: Option<&str>,
    envelope: &StoredEnvelope,
) -> Result<Resealed> {
    let aad = envelope.aad.as_bytes();
    if crypto::decrypt_secret(auth, aad, &envelope.ciphertext).is_ok() {
        return Ok(Resealed::Current);
    }
    let Some(legacy_key) = legacy_key else {
        return Ok(Resealed::Unreadable);
    };
    let Ok(plaintext) = aster_forge_crypto::decrypt_secret(
        legacy_key.as_bytes(),
        crypto::MFA_SECRET_CONTEXT.as_str().as_bytes(),
        aad,
        &envelope.ciphertext,
    ) else {
        return Ok(Resealed::Unreadable);
    };
    let replacement = crypto::sealer(auth)?
        .seal(aad, &plaintext)
        .map_aster_err_ctx(
            "failed to reseal legacy MFA secret",
            AsterError::internal_error,
        )?;
    Ok(Resealed::Replacement(replacement))
}

fn listed_ids(ids: &[i64]) -> String {
    let listed = ids
        .iter()
        .take(MAX_LISTED_IDS)
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match ids.len().saturating_sub(MAX_LISTED_IDS) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

fn log_report(report: &LegacyMfaEnvelopeReport) {
    if report.resealed_factors > 0 || report.resealed_setup_flows > 0 {
        tracing::info!(
            resealed_factors = report.resealed_factors,
            resealed_setup_flows = report.resealed_setup_flows,
            "resealed legacy MFA secrets under auth.master_key; remove auth.legacy_mfa_secret_key \
             once every instance runs this release"
        );
    }
    if !report.unreadable_factor_ids.is_empty() {
        tracing::warn!(
            count = report.unreadable_factor_ids.len(),
            factor_ids = %listed_ids(&report.unreadable_factor_ids),
            "MFA factors open with neither auth.master_key nor auth.legacy_mfa_secret_key; \
             an administrator resets MFA for their users, who then enroll again"
        );
    }
    if !report.unreadable_setup_flow_ids.is_empty() {
        tracing::warn!(
            count = report.unreadable_setup_flow_ids.len(),
            setup_flow_ids = %listed_ids(&report.unreadable_setup_flow_ids),
            "pending TOTP setups open with neither key; they expire and the users start again"
        );
    }
}

#[cfg(test)]
mod tests;
