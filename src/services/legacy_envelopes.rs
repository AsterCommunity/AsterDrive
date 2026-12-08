//! Startup step resealing secrets sealed with a key `MasterKey` refuses.
//!
//! Before Drive adopted Forge master keys, MFA secrets and storage credentials were sealed with
//! the raw bytes of keys that had no validation. A deployment whose key fails
//! [`aster_forge_crypto::MasterKey::new`] moves that key to its `auth.legacy_*` setting and
//! configures a compliant one; on every start this step opens each stored envelope of the purpose
//! with the current key, and reseals under it what only the legacy key opens. The legacy key is
//! never an active key: it only decrypts here.
//!
//! Every purpose lists its sources (the tables or task payloads holding its envelopes). Rows are
//! named by the id an operator acts on (the user, the storage policy, the remote storage target,
//! the task), never by an internal row id.
//!
//! - A malformed row (a value that is not an envelope, a task payload that does not parse) can be
//!   resealed by no key: startup refuses, naming the rows to repair or delete.
//! - A persistent source whose envelopes open with neither key refuses startup when no legacy
//!   key is configured, naming the rows; with one configured they are listed with what to do
//!   about them and startup continues.
//! - Short-lived rows (pending setups and authorizations, in-progress uploads) whose envelopes
//!   no key opens never refuse startup: they are listed with what their users do instead. A
//!   malformed short-lived row refuses startup like any other.
//! - An obsolete row (one no release can use any more, holding no secret to reseal, such as a
//!   storage cleanup task written before v0.5.0) is listed once with what to do about it and
//!   never refuses startup.
//!
//! Idempotent: an envelope the current key opens is left alone, so a rerun changes nothing. Each
//! reseal is a conditional update on the value it read, so instances starting together never
//! overwrite each other or a newer secret.
//!
//! TODO(1.0): legacy MFA and storage credential envelope reseal; remove when every supported
//! upgrade path starts from a release that seals with MasterKey

mod coerced;
mod mfa;
mod storage;

use std::future::Future;

use aster_forge_crypto::{CryptoError, SecretContext, SecretSealer};
use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use std::sync::atomic::{AtomicBool, Ordering};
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
/// Refuses startup when any source holds a malformed row (a value that is not what the source
/// stores), or when a persistent source holds envelopes neither key opens and the purpose's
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

/// The keys of one purpose: the current sealer and, during the upgrade, the key bytes earlier
/// releases may have sealed with. Built once at startup.
pub(crate) struct EnvelopeKeys {
    setting: MasterKeySetting,
    context: SecretContext,
    current: SecretSealer,
    /// Whether the purpose's legacy setting is configured.
    legacy_configured: bool,
    /// The legacy setting's value as earlier releases used it, then its coerced form
    /// ([`coerced`]): an operator may have copied an environment value there.
    legacy: Vec<Zeroizing<Vec<u8>>>,
    /// The coerced form of the current key, when it has one: the key earlier releases used when
    /// it was set through the environment and never changed.
    coerced_current: Option<Zeroizing<Vec<u8>>>,
    /// Whether [`Self::coerced_current`] opened an envelope, for the one notice of
    /// [`finish`].
    coerced_current_opened: AtomicBool,
}

impl EnvelopeKeys {
    /// The keys of `setting` for envelopes sealed under `context`. The legacy key is used as the
    /// earlier release of the purpose sealed with it ([`MasterKeySetting::legacy_sealing_key`]).
    pub(crate) fn new(
        auth: &AuthConfig,
        setting: MasterKeySetting,
        context: SecretContext,
    ) -> Result<Self> {
        Ok(Self {
            setting,
            context,
            current: SecretSealer::new(context, master_key(setting, auth.envelope_key(setting))?),
            legacy_configured: auth.legacy_envelope_key(setting).is_some(),
            legacy: auth
                .legacy_envelope_key(setting)
                .into_iter()
                .flat_map(|legacy| {
                    let coerced = coerced::coerced_form(legacy);
                    [Some(setting.legacy_sealing_key(legacy).to_owned()), coerced]
                })
                .flatten()
                .map(|key| Zeroizing::new(key.into_bytes()))
                .collect(),
            coerced_current: coerced::coerced_form(auth.envelope_key(setting))
                .map(|key| Zeroizing::new(key.into_bytes())),
            coerced_current_opened: AtomicBool::new(false),
        })
    }

    /// Opens one envelope sealed with `aad` with the current key, else the legacy key: for a
    /// startup step that must read a secret before the reseal ran. `None` when neither opens it.
    pub(crate) fn open(&self, aad: &[u8], envelope: &str) -> Option<Opened> {
        match self.try_open(aad, envelope) {
            Attempt::Opened(opened) => Some(opened),
            Attempt::Unreadable | Attempt::Malformed => None,
        }
    }

    /// Reseals one envelope sealed with `aad`. A value that is not an envelope (no version, nonce
    /// and ciphertext parts, or an unknown version) is [`Resealed::Malformed`]; a well-formed one
    /// that neither key authenticates is [`Resealed::Unreadable`].
    pub(crate) fn reseal(&self, aad: &[u8], envelope: &str) -> Result<Resealed> {
        match self.try_open(aad, envelope) {
            Attempt::Malformed => Ok(Resealed::Malformed),
            Attempt::Unreadable => Ok(Resealed::Unreadable),
            Attempt::Opened(Opened::Current(_)) => Ok(Resealed::Current),
            Attempt::Opened(Opened::Legacy(plaintext)) => self
                .current
                .seal(aad, &plaintext)
                .map(Resealed::Replaced)
                .map_aster_err_ctx(
                    "failed to reseal a legacy secret",
                    AsterError::internal_error,
                ),
        }
    }

    /// Opens with the current key, then, only when the current one fails to authenticate a
    /// well-formed envelope, with the legacy setting's forms and the current key's coerced form.
    /// A wrong candidate fails authentication, so trying each is safe.
    fn try_open(&self, aad: &[u8], envelope: &str) -> Attempt {
        match self.current.open(aad, envelope) {
            Ok(opened) => return Attempt::Opened(Opened::Current(opened.into_plaintext())),
            Err(CryptoError::SecretEnvelopeAuthentication) => {}
            Err(_) => return Attempt::Malformed,
        }
        let open_with = |key: &[u8]| {
            aster_forge_crypto::decrypt_secret(key, self.context.as_str().as_bytes(), aad, envelope)
                .ok()
                .map(|plaintext| Opened::Legacy(Zeroizing::new(plaintext)))
        };
        if let Some(opened) = self.legacy.iter().find_map(|key| open_with(key)) {
            return Attempt::Opened(opened);
        }
        match self.coerced_current.as_ref().and_then(|key| open_with(key)) {
            Some(opened) => {
                self.coerced_current_opened.store(true, Ordering::Relaxed);
                Attempt::Opened(opened)
            }
            None => Attempt::Unreadable,
        }
    }
}

/// What [`EnvelopeKeys::try_open`] found.
enum Attempt {
    Opened(Opened),
    Unreadable,
    Malformed,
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
    /// The value is not an envelope of this kind, so no key can open it.
    Malformed,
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
    /// The row does not hold what its source stores (a value that is not an envelope, a payload
    /// that does not parse); the row is left as it is.
    Malformed,
}

impl From<Resealed> for RowReseal<String> {
    /// A row holding exactly one envelope.
    fn from(resealed: Resealed) -> Self {
        match resealed {
            Resealed::Current => Self::Current,
            Resealed::Replaced(envelope) => Self::Replace(envelope),
            Resealed::Unreadable => Self::Unreadable,
            Resealed::Malformed => Self::Malformed,
        }
    }
}

/// One table or payload kind holding envelopes of one purpose.
pub(crate) trait EnvelopeSource {
    /// A row as read.
    type Row: Send + Sync;

    /// The source's name in messages (`mfa_factors`).
    const NAME: &'static str;

    /// What [`Self::reported_id`] is, in messages (`user_id`).
    const ID_NAME: &'static str;

    /// Whether unreadable rows refuse startup without a legacy key: the source holds data that
    /// is lost, or work that never runs, when its envelopes cannot be opened. Rows of a
    /// short-lived source expire on their own.
    const PERSISTENT: bool;

    /// What is done about rows whose envelopes open with neither key. For a persistent source,
    /// what lets the operator remove the legacy key; for a short-lived one, what the users do.
    const UNREADABLE_ADVICE: &'static str;

    /// The rows after `after_id`, in id order, at most `limit`.
    fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<Self::Row>>> + Send;

    /// The row's id, the paging cursor.
    fn id(row: &Self::Row) -> i64;

    /// The id the operator acts on: the user, the storage policy, the remote storage target or
    /// the task.
    fn reported_id(row: &Self::Row) -> i64;

    /// What is done about `row` when it is in a format no release can use any more and holds no
    /// secret to reseal: such a row is listed with this advice, never resealed, and never refuses
    /// startup. `None` for every row of most sources.
    fn obsolete(&self, row: &Self::Row) -> Option<&'static str> {
        let _ = row;
        None
    }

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

    /// What the listed ids are, in messages.
    const ID_NAME: &'static str;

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
    /// What the listed ids are.
    pub id_name: &'static str,
    /// Whether unreadable rows refuse startup without a legacy key.
    pub persistent: bool,
    /// What is done about unreadable rows.
    pub unreadable_advice: &'static str,
    /// What is done about the obsolete rows, given by the source that found them.
    pub obsolete_advice: Option<&'static str>,
    /// Rows resealed under the current key by this pass.
    pub resealed: u64,
    /// The reported ids of rows holding an envelope neither key opens, ascending, once each.
    pub unreadable: Vec<i64>,
    /// The reported ids of malformed rows, ascending, once each.
    pub malformed: Vec<i64>,
    /// The reported ids of obsolete rows, ascending, once each.
    pub obsolete: Vec<i64>,
}

impl SourceReport {
    /// `name (id_name 1, 2)`.
    fn rows(&self, ids: &[i64]) -> String {
        format!("{} ({})", self.name, listed_ids(self.id_name, ids))
    }
}

/// One short-lived source's in-progress rows.
pub(crate) struct ShortLivedReport {
    name: &'static str,
    id_name: &'static str,
    advice: &'static str,
    ids: Vec<String>,
}

/// Reseals every row of `source`.
pub(crate) async fn reseal_source<S: EnvelopeSource>(
    db: &DatabaseConnection,
    keys: &EnvelopeKeys,
    source: &S,
) -> Result<SourceReport> {
    let mut report = SourceReport {
        name: S::NAME,
        id_name: S::ID_NAME,
        persistent: S::PERSISTENT,
        unreadable_advice: S::UNREADABLE_ADVICE,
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
            if let Some(advice) = source.obsolete(row) {
                report.obsolete.push(S::reported_id(row));
                report.obsolete_advice = Some(advice);
                continue;
            }
            match source.reseal(keys, row)? {
                RowReseal::Current => {}
                RowReseal::Replace(replacement) => {
                    if source.replace(db, row, &replacement).await? {
                        report.resealed += 1;
                    }
                }
                RowReseal::Unreadable => report.unreadable.push(S::reported_id(row)),
                RowReseal::Malformed => report.malformed.push(S::reported_id(row)),
            }
        }
    }
    for ids in [
        &mut report.unreadable,
        &mut report.malformed,
        &mut report.obsolete,
    ] {
        ids.sort_unstable();
        ids.dedup();
    }
    Ok(report)
}

/// Finishes one purpose: refuses startup for malformed rows, and for unreadable persistent rows
/// without a legacy key; otherwise logs what was resealed, what stays unreadable and which
/// short-lived rows to restart.
pub(crate) fn finish(
    keys: &EnvelopeKeys,
    reports: &[SourceReport],
    short_lived: &[ShortLivedReport],
) -> Result<()> {
    let setting = keys.setting.name();
    let legacy = keys.setting.legacy_name();
    let malformed = reports
        .iter()
        .filter(|report| !report.malformed.is_empty())
        .map(|report| report.rows(&report.malformed))
        .collect::<Vec<_>>();
    if !malformed.is_empty() {
        return Err(AsterError::config_error(format!(
            "stored values meant to hold secrets sealed under {setting} are malformed, so no key \
             can open them: {rows}. Repair or delete these rows, then start again",
            rows = malformed.join("; "),
        )));
    }
    let unreadable_persistent = reports
        .iter()
        .filter(|report| report.persistent && !report.unreadable.is_empty())
        .map(|report| report.rows(&report.unreadable))
        .collect::<Vec<_>>();
    if !keys.legacy_configured && !unreadable_persistent.is_empty() {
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
    for report in reports.iter().filter(|report| !report.obsolete.is_empty()) {
        tracing::warn!(
            setting,
            source = report.name,
            count = report.obsolete.len(),
            ids = %listed_ids(report.id_name, &report.obsolete),
            "{}",
            report.obsolete_advice.unwrap_or_default()
        );
    }
    for report in reports
        .iter()
        .filter(|report| !report.unreadable.is_empty())
    {
        let ids = listed_ids(report.id_name, &report.unreadable);
        let advice = report.unreadable_advice;
        if report.persistent {
            tracing::warn!(
                setting,
                source = report.name,
                count = report.unreadable.len(),
                %ids,
                "stored secrets open with neither the current nor the legacy key; {advice}, then \
                 remove {legacy}"
            );
        } else {
            tracing::warn!(
                setting,
                source = report.name,
                count = report.unreadable.len(),
                %ids,
                "secrets of work started before the upgrade cannot be opened with {setting}; \
                 {advice}"
            );
        }
    }
    if keys.coerced_current_opened.load(Ordering::Relaxed) {
        tracing::info!(
            setting,
            "{setting} was set through the environment, and earlier releases read it as a \
             number or a boolean; the secrets they sealed are resealed under {setting} as configured"
        );
    }
    if keys.legacy_configured {
        for short in short_lived.iter().filter(|short| !short.ids.is_empty()) {
            tracing::warn!(
                setting,
                source = short.name,
                count = short.ids.len(),
                ids = %listed_ids(short.id_name, &short.ids),
                "{}",
                short.advice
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

/// Collects the in-progress ids of a short-lived source; only with a legacy key configured, as
/// only then can such rows hold envelopes the current key does not open.
pub(crate) async fn list_short_lived<S: ShortLivedSource>(
    db: &DatabaseConnection,
    keys: &EnvelopeKeys,
    source: &S,
) -> Result<ShortLivedReport> {
    let ids = if keys.legacy_configured {
        source.in_progress_ids(db).await?
    } else {
        Vec::new()
    };
    Ok(ShortLivedReport {
        name: S::NAME,
        id_name: S::ID_NAME,
        advice: S::ADVICE,
        ids,
    })
}

/// `id_name 1, 2 and 3 more`.
fn listed_ids(id_name: &str, ids: &[impl std::fmt::Display]) -> String {
    let listed = ids
        .iter()
        .take(MAX_LISTED_IDS)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match ids.len().saturating_sub(MAX_LISTED_IDS) {
        0 => format!("{id_name} {listed}"),
        more => format!("{id_name} {listed} and {more} more"),
    }
}

#[cfg(test)]
mod tests;
