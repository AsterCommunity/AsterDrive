//! Startup step resealing secrets sealed with a key `MasterKey` refuses.
//!
//! Before Drive adopted Forge master keys, MFA secrets and storage credentials were sealed with
//! the raw bytes of keys that had no validation. A deployment whose key fails
//! [`aster_forge_crypto::MasterKey::new`] moves that key to its `auth.legacy_*` setting and
//! configures a compliant one; on every start this step opens each stored envelope of the purpose
//! with the current key, and reseals under it what only the legacy key opens. The legacy key is
//! never an active key: it only decrypts here.
//!
//! Every purpose lists its sources (the tables or task payloads holding its envelopes). A
//! persistent source whose envelopes open with neither key refuses startup when no legacy key is
//! configured, naming the rows; with one configured they are listed and startup continues.
//! Short-lived sources (pending flows and in-progress uploads) never refuse startup: with a
//! legacy key configured their rows are listed so the operator knows what to restart.
//!
//! Idempotent: an envelope the current key opens is left alone, so a rerun changes nothing. Each
//! reseal is a conditional update on the value it read, so instances starting together never
//! overwrite each other or a newer secret.
//!
//! TODO(v1.0.0): remove legacy MFA and storage credential envelope migration

mod mfa;
mod storage;

use std::future::Future;

use aster_forge_crypto::{SecretContext, SecretSealer};
use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use zeroize::Zeroizing;

use crate::config::AuthConfig;
use crate::config::auth_secrets::{MasterKeySetting, master_key};
use crate::config::node_mode::NodeRuntimeMode;
use crate::errors::{AsterError, MapAsterErr, Result};

/// Rows read per page.
const PAGE_SIZE: u64 = 256;
/// Row ids named per source in a message; the rest are counted.
const MAX_LISTED_IDS: usize = 20;

/// Reseals the legacy envelopes of every purpose this node stores: MFA secrets on a primary,
/// storage credentials on every node. `now` (the stores' clock) decides which short-lived rows
/// are still in progress.
///
/// # Errors
///
/// Refuses startup when a persistent source holds envelopes neither key opens and the purpose's
/// legacy key is not configured; database and sealing failures are returned as they are.
pub(crate) async fn reseal_on_startup(
    db: &DatabaseConnection,
    auth: &AuthConfig,
    mode: NodeRuntimeMode,
    now: DateTime<Utc>,
) -> Result<()> {
    if matches!(mode, NodeRuntimeMode::Primary) {
        mfa::reseal(db, auth, now).await?;
    }
    storage::reseal(db, auth, now).await
}

/// The keys of one purpose: the current sealer and, during the upgrade, the legacy key bytes.
pub(crate) struct EnvelopeKeys {
    setting: MasterKeySetting,
    context: SecretContext,
    current: SecretSealer,
    legacy: Option<Zeroizing<Vec<u8>>>,
}

impl EnvelopeKeys {
    /// The keys of `setting` for envelopes sealed under `context`.
    pub(crate) fn new(
        auth: &AuthConfig,
        setting: MasterKeySetting,
        context: SecretContext,
    ) -> Result<Self> {
        Ok(Self {
            setting,
            context,
            current: SecretSealer::new(context, master_key(setting, auth.envelope_key(setting))?),
            legacy: auth
                .legacy_envelope_key(setting)
                .map(|legacy| Zeroizing::new(legacy.as_bytes().to_vec())),
        })
    }

    /// Opens one envelope sealed with `aad` with the current key, else the legacy key: for a
    /// startup step that must read a secret before the reseal ran. `None` when neither opens it.
    pub(crate) fn open(&self, aad: &[u8], envelope: &str) -> Option<Opened> {
        if let Ok(opened) = self.current.open(aad, envelope) {
            return Some(Opened::Current(opened.into_plaintext()));
        }
        let legacy = self.legacy.as_ref()?;
        aster_forge_crypto::decrypt_secret(legacy, self.context.as_str().as_bytes(), aad, envelope)
            .ok()
            .map(|plaintext| Opened::Legacy(Zeroizing::new(plaintext)))
    }

    /// Reseals one envelope sealed with `aad`.
    pub(crate) fn reseal(&self, aad: &[u8], envelope: &str) -> Result<Resealed> {
        match self.open(aad, envelope) {
            None => Ok(Resealed::Unreadable),
            Some(Opened::Current(_)) => Ok(Resealed::Current),
            Some(Opened::Legacy(plaintext)) => self
                .current
                .seal(aad, &plaintext)
                .map(Resealed::Replaced)
                .map_aster_err_ctx(
                    "failed to reseal a legacy secret",
                    AsterError::internal_error,
                ),
        }
    }
}

/// A secret [`EnvelopeKeys::open`] opened, zeroed when it drops.
pub(crate) enum Opened {
    /// The current key opened it.
    Current(Zeroizing<Vec<u8>>),
    /// Only the legacy key opened it.
    Legacy(Zeroizing<Vec<u8>>),
}

impl Opened {
    /// The plaintext.
    pub(crate) fn plaintext(&self) -> &[u8] {
        match self {
            Self::Current(plaintext) | Self::Legacy(plaintext) => plaintext,
        }
    }
}

/// What [`EnvelopeKeys::reseal`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resealed {
    /// The current key opens it.
    Current,
    /// Only the legacy key opened it: this envelope holds the same secret under the current key.
    Replaced(String),
    /// Neither key opens it.
    Unreadable,
}

/// What a row with one or more envelopes needs, after each was resealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowReseal<T> {
    /// Every envelope opens with the current key.
    Current,
    /// Store `T`, in which every envelope is sealed with the current key.
    Replace(T),
    /// An envelope opens with neither key; the row is left as it is.
    Unreadable,
}

impl From<Resealed> for RowReseal<String> {
    /// A row holding exactly one envelope.
    fn from(resealed: Resealed) -> Self {
        match resealed {
            Resealed::Current => Self::Current,
            Resealed::Replaced(envelope) => Self::Replace(envelope),
            Resealed::Unreadable => Self::Unreadable,
        }
    }
}

/// One table or payload kind holding envelopes of one purpose.
pub(crate) trait EnvelopeSource {
    /// A row as read.
    type Row: Send + Sync;

    /// The source's name in messages (`mfa_factors`).
    const NAME: &'static str;

    /// Whether unreadable rows refuse startup without a legacy key: the source holds data that
    /// is lost, or work that never runs, when its envelopes cannot be opened.
    const PERSISTENT: bool;

    /// The rows after `after_id`, in id order, at most `limit`.
    fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<Self::Row>>> + Send;

    /// The row's id.
    fn id(row: &Self::Row) -> i64;

    /// The stored value with every envelope resealed, when one needs it.
    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>>;

    /// Stores `replacement` while the row still holds what was read; whether it did.
    fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> impl Future<Output = Result<bool>> + Send;
}

/// Short-lived rows that may hold envelopes: they are not resealed, only listed when a legacy key
/// is configured, so the operator knows which in-progress work to restart.
pub(crate) trait ShortLivedSource {
    /// The source's name in messages.
    const NAME: &'static str;

    /// What the operator does about the listed rows.
    const ADVICE: &'static str;

    /// The ids of the rows still in progress.
    fn in_progress_ids(
        &self,
        db: &DatabaseConnection,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;
}

/// What one source's pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SourceReport {
    /// The source's name.
    pub name: &'static str,
    /// Whether unreadable rows refuse startup without a legacy key.
    pub persistent: bool,
    /// Rows resealed under the current key by this pass.
    pub resealed: u64,
    /// Rows holding an envelope neither key opens.
    pub unreadable: Vec<i64>,
}

/// Reseals every row of `source`.
pub(crate) async fn reseal_source<S: EnvelopeSource>(
    db: &DatabaseConnection,
    keys: &EnvelopeKeys,
    source: &S,
) -> Result<SourceReport> {
    let mut report = SourceReport {
        name: S::NAME,
        persistent: S::PERSISTENT,
        ..SourceReport::default()
    };
    let mut after_id = 0;
    loop {
        let page = source.page(db, after_id, PAGE_SIZE).await?;
        let Some(last) = page.last() else {
            break;
        };
        after_id = S::id(last);
        for row in &page {
            match source.reseal(keys, row)? {
                RowReseal::Current => {}
                RowReseal::Replace(replacement) => {
                    if source.replace(db, row, &replacement).await? {
                        report.resealed += 1;
                    }
                }
                RowReseal::Unreadable => report.unreadable.push(S::id(row)),
            }
        }
    }
    Ok(report)
}

/// Finishes one purpose: refuses startup for unreadable persistent rows without a legacy key,
/// otherwise logs what was resealed, what stays unreadable and which short-lived rows to restart.
pub(crate) fn finish(
    keys: &EnvelopeKeys,
    reports: &[SourceReport],
    short_lived: &[(&'static str, &'static str, Vec<String>)],
) -> Result<()> {
    let setting = keys.setting.name();
    let legacy = keys.setting.legacy_name();
    let unreadable_persistent = reports
        .iter()
        .filter(|report| report.persistent && !report.unreadable.is_empty())
        .map(|report| format!("{} ({})", report.name, listed_ids(&report.unreadable)))
        .collect::<Vec<_>>();
    if keys.legacy.is_none() && !unreadable_persistent.is_empty() {
        return Err(AsterError::config_error(format!(
            "stored secrets cannot be opened with {setting}: {rows}. They were sealed with the \
             key configured before this upgrade: set {legacy} to that previous value and start \
             again, and they are resealed under {setting}. If the previous key is lost, set \
             {legacy} to any value: startup then lists these rows as unreadable and continues, \
             and their secrets have to be entered again",
            rows = unreadable_persistent.join("; "),
        )));
    }
    let resealed: u64 = reports.iter().map(|report| report.resealed).sum();
    if resealed > 0 {
        tracing::info!(
            setting,
            resealed,
            sources = %reports
                .iter()
                .filter(|report| report.resealed > 0)
                .map(|report| format!("{}={}", report.name, report.resealed))
                .collect::<Vec<_>>()
                .join(", "),
            "resealed legacy secrets under the current key"
        );
    }
    for report in reports
        .iter()
        .filter(|report| !report.unreadable.is_empty())
    {
        tracing::warn!(
            setting,
            source = report.name,
            count = report.unreadable.len(),
            ids = %listed_ids(&report.unreadable),
            "stored secrets open with neither the current nor the legacy key; keep {legacy} \
             configured until their secrets are entered again (for MFA, an administrator resets \
             it for the users), then remove it"
        );
    }
    if keys.legacy.is_some() {
        for (name, advice, ids) in short_lived.iter().filter(|(_, _, ids)| !ids.is_empty()) {
            tracing::warn!(
                setting,
                source = name,
                count = ids.len(),
                ids = %listed_ids(ids),
                "{advice}"
            );
        }
        if reports.iter().all(|report| report.unreadable.is_empty()) {
            tracing::info!(
                setting,
                "every stored secret opens with {setting}; remove {legacy} once every instance \
                 runs this release"
            );
        }
    }
    Ok(())
}

/// Collects the in-progress ids of a short-lived source.
pub(crate) async fn list_short_lived<S: ShortLivedSource>(
    db: &DatabaseConnection,
    keys: &EnvelopeKeys,
    source: &S,
) -> Result<(&'static str, &'static str, Vec<String>)> {
    let ids = if keys.legacy.is_some() {
        source.in_progress_ids(db).await?
    } else {
        Vec::new()
    };
    Ok((S::NAME, S::ADVICE, ids))
}

fn listed_ids(ids: &[impl std::fmt::Display]) -> String {
    let listed = ids
        .iter()
        .take(MAX_LISTED_IDS)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match ids.len().saturating_sub(MAX_LISTED_IDS) {
        0 => format!("ids {listed}"),
        more => format!("ids {listed} and {more} more"),
    }
}

#[cfg(test)]
mod tests;
