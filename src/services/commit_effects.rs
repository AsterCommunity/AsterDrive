//! Drive's side effects of a write transaction.
//!
//! The transaction boundary is Forge's
//! [`aster_forge_db::transaction::with_transaction_effects`]: the mutations run in one
//! writer transaction, a collector from this module lives outside the
//! transaction closure, and [`TransactionEffects::finish`] runs with the
//! [`TransactionOutcome`] the boundary observed. Code that takes part in a
//! larger operation exposes an `*_on(txn, effects, ..)` form so the caller can
//! compose it into its own transaction instead of committing a fragment early.
//!
//! This module owns what the effects are and how each one reacts to the
//! outcome:
//!
//! - cache invalidations, policy snapshot refreshes, reload signals and
//!   storage change events run when the commit succeeded **or** its outcome is
//!   unknown (the server may have committed although the client saw an
//!   error), so a committed-but-unreported change never leaves stale caches
//!   or projections behind. User policy group refreshes re-read the writer
//!   instead of assuming the new value, so they are also correct when nothing
//!   committed;
//! - physical cleanup (blob generations, upload session objects, avatar
//!   objects) runs only after a confirmed commit. An uncertain transaction
//!   keeps the objects; blobs are retried by the persistent blob lifecycle.
//!
//! A transaction known to have rolled back runs neither.
//!
//! Two collectors exist because the effects need different runtime
//! capabilities: [`CommitEffects`] needs only [`SharedRuntimeState`] and is
//! used by account, team, share and policy flows; [`StorageCommitEffects`]
//! adds storage change events and physical cleanup for file flows on the
//! primary runtime and embeds a [`CommitEffects`] for the shared part.
//!
//! The collectors own clones of the runtime handles instead of borrowing the
//! caller's state, so the effect future is `'static` and stays `Send` under
//! the higher-ranked lifetimes of spawned tasks and boxed WebDAV futures.

use std::collections::BTreeSet;

use crate::services::auth::kernel::AccountKernel;
use aster_drive_model::entities::{account_profile, upload_session};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_db::transaction::{TransactionEffects, TransactionOutcome};
use aster_forge_mail::MailOutboxWake;
use aster_forge_tasks::TaskWakeup;
use futures::{StreamExt, stream};

use std::sync::Arc;

use aster_drive_metrics::SharedMetricsRecorder;
use sea_orm::DatabaseConnection;

use crate::config::{Config, RuntimeConfig};
use crate::errors::AsterError;
use crate::runtime::{SharedRuntimeState, StorageChangeRuntimeState, StorageConnectorRuntimeState};
use crate::services::events::storage_change::{self, StorageChangeBus, StorageChangeEvent};
use crate::services::workspace::scope::WorkspaceResourceScope;
use crate::storage::{DriverRegistry, PolicySnapshot};

const BLOB_CLEANUP_CONCURRENCY: usize = 8;

/// Shared side effects recorded inside a write transaction.
///
/// Every effect is idempotent: recording one twice, or applying it for a row
/// that did not change, is harmless. Effects run in the order they were
/// recorded, which matters for storage topology reloads (a driver must be
/// invalidated before the policy snapshot is reloaded).
pub(crate) struct CommitEffects {
    handles: EffectHandles,
    effects: Vec<SharedEffect>,
    mail_wakeup: TaskWakeup,
    mail_wake: MailOutboxWake,
}

impl Clone for CommitEffects {
    fn clone(&self) -> Self {
        Self {
            handles: self.handles.clone(),
            effects: self.effects.clone(),
            mail_wakeup: self.mail_wakeup.clone(),
            mail_wake: MailOutboxWake::new(self.mail_wakeup.clone()),
        }
    }
}

/// Owned handles the effects run against once the transaction has ended.
/// Effects run after the transaction, so every database read uses the writer.
/// `B` is the storage change bus for file-storage effects, `()` otherwise.
#[derive(Clone)]
struct EffectHandles<B = ()> {
    writer: DatabaseConnection,
    driver_registry: Arc<DriverRegistry>,
    runtime_config: Arc<RuntimeConfig>,
    config: Arc<Config>,
    audit_writer: Arc<aster_forge_audit::AuditWriter>,
    audit_store: aster_forge_audit::AuditLogStore,
    account_store: AccountStore,
    account_kernel: AccountKernel,
    audit_health_checkpoint: crate::runtime::AuditHealthCheckpoint,
    clock: aster_forge_db::clock::Clock,
    system_config: aster_forge_config::system::SystemConfigStore,
    policy_snapshot: Arc<PolicySnapshot>,
    cache: Arc<dyn aster_forge_cache::CacheBackend>,
    config_sync: aster_forge_config::system::ConfigSyncRuntime,
    metrics: SharedMetricsRecorder,
    storage_change_bus: B,
}

impl EffectHandles {
    fn new(state: &impl SharedRuntimeState) -> Self {
        Self {
            writer: state.writer_db().clone(),
            driver_registry: Arc::clone(state.driver_registry()),
            runtime_config: Arc::clone(state.runtime_config()),
            config: Arc::clone(state.config()),
            audit_writer: Arc::clone(state.audit_writer()),
            audit_store: state.audit_store().clone(),
            account_store: state.account_store().clone(),
            account_kernel: state.account_kernel().clone(),
            audit_health_checkpoint: state.audit_health_checkpoint().clone(),
            clock: state.clock().clone(),
            system_config: state.system_config().clone(),
            policy_snapshot: Arc::clone(state.policy_snapshot()),
            cache: Arc::clone(state.cache()),
            config_sync: state.config_sync().clone(),
            metrics: state.metrics().clone(),
            storage_change_bus: (),
        }
    }

    fn with_storage_change_bus(
        self,
        storage_change_bus: StorageChangeBus,
    ) -> EffectHandles<StorageChangeBus> {
        EffectHandles {
            writer: self.writer,
            driver_registry: self.driver_registry,
            runtime_config: self.runtime_config,
            config: self.config,
            audit_writer: self.audit_writer,
            audit_store: self.audit_store,
            account_store: self.account_store,
            account_kernel: self.account_kernel,
            audit_health_checkpoint: self.audit_health_checkpoint,
            clock: self.clock,
            system_config: self.system_config,
            policy_snapshot: self.policy_snapshot,
            cache: self.cache,
            config_sync: self.config_sync,
            metrics: self.metrics,
            storage_change_bus,
        }
    }
}

impl<B> StorageConnectorRuntimeState for EffectHandles<B> {
    fn writer_db(&self) -> &DatabaseConnection {
        &self.writer
    }

    fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.driver_registry
    }

    fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.runtime_config
    }

    fn config(&self) -> &Arc<Config> {
        &self.config
    }
}

impl<B> SharedRuntimeState for EffectHandles<B> {
    fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter> {
        &self.audit_writer
    }

    fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
        &self.audit_store
    }

    fn account_store(&self) -> &AccountStore {
        &self.account_store
    }

    fn account_kernel(&self) -> &AccountKernel {
        &self.account_kernel
    }

    fn audit_health_checkpoint(&self) -> &crate::runtime::AuditHealthCheckpoint {
        &self.audit_health_checkpoint
    }

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.clock
    }

    fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
        &self.system_config
    }

    fn reader_db(&self) -> &DatabaseConnection {
        &self.writer
    }

    fn policy_snapshot(&self) -> &Arc<PolicySnapshot> {
        &self.policy_snapshot
    }

    fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend> {
        &self.cache
    }

    fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }

    fn metrics(&self) -> &SharedMetricsRecorder {
        &self.metrics
    }
}

impl StorageChangeRuntimeState for EffectHandles<StorageChangeBus> {
    fn storage_change_bus(&self) -> &StorageChangeBus {
        &self.storage_change_bus
    }
}

#[derive(Clone)]
enum SharedEffect {
    TeamAccessForMember {
        team_id: i64,
        user_id: i64,
    },
    WebdavAuthForTeamMember {
        team_id: i64,
        user_id: i64,
        operation: &'static str,
    },
    WebdavAuthForUsernames(Vec<String>),
    ShareTargets(WorkspaceResourceScope),
    ShareTokens(Vec<String>),
    AllShareTokens,
    FolderPathChains(Vec<i64>),
    AllFolderPathChains,
    UserPolicyGroup {
        user_id: i64,
        /// The assignment the transaction wrote; `None` clears it.
        assignment: Option<i64>,
        mutation: &'static str,
    },
    TeamPolicyGroup {
        team_id: i64,
        group_id: i64,
    },
    StorageTopology(StorageTopologyReload),
}

/// A committed change of the storage topology (policies, policy groups,
/// credentials, team placement): the local refresh steps it needs, followed
/// by the cross-instance reload notification.
///
/// Local steps run in a fixed order: credentials, driver invalidation, policy
/// snapshot, public media caches. Invalidating the driver before reloading
/// the snapshot keeps readers from pairing a new policy model with an old
/// cached driver.
#[derive(Clone)]
pub(crate) struct StorageTopologyReload {
    mutation: &'static str,
    entity_kind: &'static str,
    entity_id: i64,
    reload_credentials: bool,
    invalidate_driver: Option<i64>,
    reload_policy_snapshot: bool,
    invalidate_public_media_caches: bool,
}

impl StorageTopologyReload {
    /// A topology change that only notifies other instances.
    pub(crate) fn notify(
        mutation: &'static str,
        entity_kind: &'static str,
        entity_id: i64,
    ) -> Self {
        Self {
            mutation,
            entity_kind,
            entity_id,
            reload_credentials: false,
            invalidate_driver: None,
            reload_policy_snapshot: false,
            invalidate_public_media_caches: false,
        }
    }

    /// Also reloads storage policy credentials from the writer.
    pub(crate) fn reload_credentials(mut self, reload: bool) -> Self {
        self.reload_credentials = reload;
        self
    }

    /// Also drops the cached driver of `policy_id`.
    pub(crate) fn invalidate_driver(mut self, policy_id: i64) -> Self {
        self.invalidate_driver = Some(policy_id);
        self
    }

    /// Also reloads the local policy snapshot from the writer.
    pub(crate) fn reload_policy_snapshot(mut self) -> Self {
        self.reload_policy_snapshot = true;
        self
    }

    /// Also drops the public thumbnail and media-data support caches.
    pub(crate) fn invalidate_public_media_caches(mut self) -> Self {
        self.invalidate_public_media_caches = true;
        self
    }
}

impl CommitEffects {
    /// Starts an empty collector whose effects run against `state`'s handles.
    pub(crate) fn new(state: &impl SharedRuntimeState) -> Self {
        let mail_wakeup = state.mail_wakeup().cloned().unwrap_or_default();
        Self {
            handles: EffectHandles::new(state),
            effects: Vec::new(),
            mail_wake: MailOutboxWake::new(mail_wakeup.clone()),
            mail_wakeup,
        }
    }

    /// The transaction's mail outbox wake, for Forge flows and outbox enqueues that can send
    /// mail; the boundary notifies the dispatcher only when the outcome may have committed.
    pub(crate) fn mail_wake(&mut self) -> &mut MailOutboxWake {
        &mut self.mail_wake
    }

    /// Evicts a member's cached team access.
    pub(crate) fn invalidate_team_access_for_member(&mut self, team_id: i64, user_id: i64) {
        self.effects
            .push(SharedEffect::TeamAccessForMember { team_id, user_id });
    }

    /// Evicts the cached WebDAV authentication of a member's team accounts.
    pub(crate) fn invalidate_webdav_auth_for_team_member(
        &mut self,
        team_id: i64,
        user_id: i64,
        operation: &'static str,
    ) {
        self.effects.push(SharedEffect::WebdavAuthForTeamMember {
            team_id,
            user_id,
            operation,
        });
    }

    /// Evicts the cached WebDAV authentication of the named accounts. Use it
    /// when the transaction deletes the accounts, so they cannot be looked up
    /// afterwards.
    pub(crate) fn invalidate_webdav_auth_for_usernames(&mut self, usernames: Vec<String>) {
        if !usernames.is_empty() {
            self.effects
                .push(SharedEffect::WebdavAuthForUsernames(usernames));
        }
    }

    /// Evicts the cached active share targets of a workspace.
    pub(crate) fn invalidate_share_targets(&mut self, scope: impl Into<WorkspaceResourceScope>) {
        self.effects.push(SharedEffect::ShareTargets(scope.into()));
    }

    /// Evicts the cached share records of the given tokens.
    pub(crate) fn invalidate_share_tokens(&mut self, tokens: Vec<String>) {
        if !tokens.is_empty() {
            self.effects.push(SharedEffect::ShareTokens(tokens));
        }
    }

    /// Evicts every cached share record.
    pub(crate) fn invalidate_all_share_tokens(&mut self) {
        self.effects.push(SharedEffect::AllShareTokens);
    }

    /// Evicts the cached path chains of the given folders.
    pub(crate) fn invalidate_folder_path_chains(&mut self, folder_ids: Vec<i64>) {
        if !folder_ids.is_empty() {
            self.effects
                .push(SharedEffect::FolderPathChains(folder_ids));
        }
    }

    /// Evicts every cached folder path chain.
    pub(crate) fn invalidate_all_folder_path_chains(&mut self) {
        self.effects.push(SharedEffect::AllFolderPathChains);
    }

    /// Publishes the user's policy group assignment (`None` clears it) to
    /// the local snapshot and notifies other instances. A confirmed commit
    /// publishes `assignment` as written; an unknown outcome re-reads the
    /// writer instead, because the value may never have committed.
    pub(crate) fn publish_user_policy_group(
        &mut self,
        user_id: i64,
        assignment: Option<i64>,
        mutation: &'static str,
    ) {
        self.effects.push(SharedEffect::UserPolicyGroup {
            user_id,
            assignment,
            mutation,
        });
    }

    /// Publishes a team's policy group assignment to the local snapshot. A
    /// confirmed commit publishes `group_id` as written; an unknown outcome
    /// re-reads the writer, so a later assignment is never overwritten by a
    /// value that may not have committed.
    pub(crate) fn set_team_policy_group(&mut self, team_id: i64, group_id: i64) {
        self.effects
            .push(SharedEffect::TeamPolicyGroup { team_id, group_id });
    }

    /// Applies a storage topology change locally and notifies other instances.
    pub(crate) fn reload_storage_topology(&mut self, reload: StorageTopologyReload) {
        self.effects.push(SharedEffect::StorageTopology(reload));
    }
}

async fn apply_shared_effects<S>(state: &S, effects: Vec<SharedEffect>, committed: bool)
where
    S: SharedRuntimeState + Sync,
{
    for effect in effects {
        apply_shared_effect(state, effect, committed).await;
    }
}

impl TransactionEffects for CommitEffects {
    async fn finish(self, outcome: TransactionOutcome) {
        if outcome.may_have_committed() && !self.effects.is_empty() {
            // Boxed: the effect future is large and would otherwise be inlined
            // into the future of every transaction that uses this collector.
            Box::pin(apply_shared_effects(
                &self.handles,
                self.effects,
                outcome.is_committed(),
            ))
            .await;
        }
        TransactionEffects::finish(self.mail_wake, outcome).await;
    }
}

async fn apply_shared_effect<S>(state: &S, effect: SharedEffect, committed: bool)
where
    S: SharedRuntimeState + Sync,
{
    match effect {
        SharedEffect::TeamAccessForMember { team_id, user_id } => {
            crate::services::workspace::scope::invalidate_team_access_cache_for_member(
                state, team_id, user_id,
            )
            .await;
        }
        SharedEffect::WebdavAuthForTeamMember {
            team_id,
            user_id,
            operation,
        } => {
            // The account lookup is a writer read; retry once before giving up,
            // because a stale WebDAV credential keeps a removed member's access.
            for attempt in 1..=2 {
                match crate::webdav::auth::invalidate_webdav_auth_for_team_member(
                    state, team_id, user_id,
                )
                .await
                {
                    Ok(()) => break,
                    Err(error) if attempt == 1 => tracing::warn!(
                        team_id,
                        member_user_id = user_id,
                        operation,
                        "failed to invalidate WebDAV auth cache after team member change, retrying: {error}"
                    ),
                    Err(error) => tracing::error!(
                        team_id,
                        member_user_id = user_id,
                        operation,
                        "failed to invalidate WebDAV auth cache after retry: {error}"
                    ),
                }
            }
        }
        SharedEffect::WebdavAuthForUsernames(usernames) => {
            for username in &usernames {
                crate::webdav::auth::invalidate_webdav_auth_for_username(state, username).await;
            }
        }
        SharedEffect::ShareTargets(scope) => {
            crate::services::share::invalidate_active_share_target_cache_for_resource_scope(
                state, scope,
            )
            .await;
        }
        SharedEffect::ShareTokens(tokens) => {
            for token in &tokens {
                crate::services::share::cache::invalidate_share_token_record_cache(state, token)
                    .await;
            }
        }
        SharedEffect::AllShareTokens => {
            crate::services::share::invalidate_all_share_token_record_cache(state).await;
        }
        SharedEffect::FolderPathChains(folder_ids) => {
            crate::services::files::folder::invalidate_folder_path_chains(state, &folder_ids).await;
        }
        SharedEffect::AllFolderPathChains => {
            crate::services::files::folder::invalidate_all_folder_path_chains(state).await;
        }
        SharedEffect::UserPolicyGroup {
            user_id,
            assignment,
            mutation,
        } => {
            if committed {
                match assignment {
                    Some(group_id) => state
                        .policy_snapshot()
                        .set_user_policy_group(user_id, group_id),
                    None => state.policy_snapshot().remove_user_policy_group(user_id),
                }
            } else if let Err(error) =
                crate::services::ops::config::runtime::refresh_user_policy_group(state, user_id)
                    .await
            {
                tracing::error!(
                    user_id,
                    mutation,
                    "commit outcome unknown and the user policy group could not be re-read; \
                     the local snapshot keeps its previous assignment until the next reload: {error}"
                );
            }
            crate::services::ops::config::runtime::publish_user_policy_group_reload_after_commit(
                state, mutation, user_id,
            )
            .await;
        }
        SharedEffect::TeamPolicyGroup { team_id, group_id } => {
            if committed {
                state
                    .policy_snapshot()
                    .set_team_policy_group(team_id, group_id);
            } else {
                match crate::db::repository::team_repo::find_by_id(state.writer_db(), team_id).await
                {
                    Ok(team) => {
                        if let Some(group_id) = team.policy_group_id {
                            state
                                .policy_snapshot()
                                .set_team_policy_group(team_id, group_id);
                        }
                    }
                    // The creation did not commit: there is no team to route.
                    Err(AsterError::RecordNotFound(_)) => {}
                    Err(error) => tracing::error!(
                        team_id,
                        "commit outcome unknown and the team policy group could not be re-read; \
                         the local snapshot keeps its previous assignment until the next reload: {error}"
                    ),
                }
            }
        }
        SharedEffect::StorageTopology(reload) => apply_storage_topology_reload(state, reload).await,
    }
}

async fn apply_storage_topology_reload<S>(state: &S, reload: StorageTopologyReload)
where
    S: SharedRuntimeState + Sync,
{
    let StorageTopologyReload {
        mutation,
        entity_kind,
        entity_id,
        reload_credentials,
        invalidate_driver,
        reload_policy_snapshot,
        invalidate_public_media_caches,
    } = reload;
    if reload_credentials
        && let Err(error) = state
            .driver_registry()
            .reload_storage_policy_credentials(
                &crate::services::storage_policy::credential::OauthCredentialPersistence::of(state),
                state.config(),
            )
            .await
    {
        // Nothing reloads credentials periodically: the drivers of this
        // instance keep the previous credentials until the next credential
        // change or a restart.
        tracing::error!(
            mutation,
            entity_kind,
            entity_id,
            "committed a storage credential change but failed to reload credentials locally; \
             this instance keeps the previous credentials until the next reload or restart: {error}"
        );
    }
    if let Some(policy_id) = invalidate_driver {
        state.driver_registry().invalidate(policy_id);
    }
    if reload_policy_snapshot
        && let Err(error) = state
            .driver_registry()
            .reload_policy_snapshot(state.policy_snapshot(), state.writer_db())
            .await
    {
        tracing::warn!(
            mutation,
            entity_kind,
            entity_id,
            "failed to reload the policy snapshot after commit; it stays stale until the \
             next snapshot reload (periodic only when config sync is enabled): {error}"
        );
    }
    if invalidate_public_media_caches {
        crate::services::ops::config::invalidate_public_thumbnail_support_cache();
        crate::services::ops::config::invalidate_public_media_data_support_cache();
    }
    crate::services::ops::config::runtime::publish_storage_topology_reload_after_commit(
        state,
        mutation,
        entity_kind,
        entity_id,
    )
    .await;
}

/// Side effects of a file-storage transaction on the primary runtime: the
/// shared effects plus storage change events and physical cleanup.
/// Cloning an empty collector is how retried transactions get a fresh one per
/// attempt without borrowing the caller's state.
#[derive(Clone)]
pub struct StorageCommitEffects {
    shared: CommitEffects,
    storage_change_bus: StorageChangeBus,
    storage_changes: Vec<StorageChangeEvent>,
    blob_cleanups: BTreeSet<i64>,
    detached_upload_sessions: Vec<upload_session::Model>,
    avatar_uploads: Vec<account_profile::Model>,
}

impl StorageCommitEffects {
    /// Starts an empty collector whose effects run against `state`'s handles.
    pub(crate) fn new(state: &impl StorageChangeRuntimeState) -> Self {
        Self {
            shared: CommitEffects::new(state),
            storage_change_bus: state.storage_change_bus().clone(),
            storage_changes: Vec::new(),
            blob_cleanups: BTreeSet::new(),
            detached_upload_sessions: Vec::new(),
            avatar_uploads: Vec::new(),
        }
    }

    /// The shared effects of this transaction, for `*_on` code that records
    /// only cache invalidations and reload signals.
    pub(crate) fn shared(&mut self) -> &mut CommitEffects {
        &mut self.shared
    }

    /// The process clock shared by the transaction's runtime state.
    pub(crate) fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.shared.handles.clock
    }

    /// Publishes a storage change event (client refresh and the WebDAV/folder
    /// path cache invalidation it carries).
    pub(crate) fn publish_storage_change(&mut self, event: StorageChangeEvent) {
        self.storage_changes.push(event);
    }

    /// Releases blob generations whose last reference this transaction
    /// dropped, once the commit is confirmed. Uncertain commits leave them to
    /// the persistent blob maintenance sweep.
    pub(crate) fn cleanup_blobs_after_commit(&mut self, blob_ids: impl IntoIterator<Item = i64>) {
        self.blob_cleanups.extend(blob_ids);
    }

    /// Deletes the remote and local temporary state of upload sessions whose
    /// rows this transaction deleted, once the commit is confirmed.
    pub(crate) fn cleanup_detached_upload_sessions(
        &mut self,
        sessions: impl IntoIterator<Item = upload_session::Model>,
    ) {
        self.detached_upload_sessions.extend(sessions);
    }

    /// Deletes the uploaded avatar objects of a profile this transaction
    /// deleted, once the commit is confirmed.
    pub(crate) fn cleanup_avatar_upload(&mut self, profile: account_profile::Model) {
        self.avatar_uploads.push(profile);
    }

    fn has_physical_cleanup(&self) -> bool {
        !self.blob_cleanups.is_empty()
            || !self.detached_upload_sessions.is_empty()
            || !self.avatar_uploads.is_empty()
    }
}

impl TransactionEffects for StorageCommitEffects {
    async fn finish(self, outcome: TransactionOutcome) {
        if outcome.may_have_committed() {
            // Boxed: blob cleanup makes this future large, and it would
            // otherwise be inlined into every storage transaction's future.
            Box::pin(self.apply(outcome)).await;
        } else {
            TransactionEffects::finish(self.shared.mail_wake, outcome).await;
        }
    }
}

impl StorageCommitEffects {
    async fn apply(self, outcome: TransactionOutcome) {
        let has_physical_cleanup = self.has_physical_cleanup();
        let CommitEffects {
            handles,
            effects,
            mail_wakeup: _,
            mail_wake,
        } = self.shared;
        let state = &handles.with_storage_change_bus(self.storage_change_bus);
        apply_shared_effects(state, effects, outcome.is_committed()).await;
        let committed = outcome.is_committed();
        for event in self.storage_changes {
            // A byte delta is only true if the commit happened; when unsure,
            // clients re-read their usage instead of applying it.
            let event = if !committed && event.affects_quota {
                event.with_quota_refresh()
            } else {
                event
            };
            storage_change::publish(state, event);
        }
        if !committed {
            if has_physical_cleanup {
                tracing::warn!(
                    blob_count = self.blob_cleanups.len(),
                    upload_session_count = self.detached_upload_sessions.len(),
                    avatar_count = self.avatar_uploads.len(),
                    "commit outcome unknown; physical cleanup deferred to the maintenance sweeps"
                );
            }
            TransactionEffects::finish(mail_wake, outcome).await;
            return;
        }
        stream::iter(self.blob_cleanups)
            .for_each_concurrent(BLOB_CLEANUP_CONCURRENCY, |blob_id| async move {
                if !crate::services::files::file::ensure_blob_cleanup_if_unreferenced(
                    state, blob_id,
                )
                .await
                {
                    tracing::warn!(
                        blob_id,
                        "left blob row for retry because object cleanup was incomplete"
                    );
                }
            })
            .await;
        for session in &self.detached_upload_sessions {
            crate::services::files::upload::cleanup_detached_upload_session(state, session).await;
        }
        for profile in &self.avatar_uploads {
            crate::services::user::profile::delete_avatar_upload(state, profile).await;
        }
        TransactionEffects::finish(mail_wake, outcome).await;
    }
}

#[cfg(test)]
mod tests;
