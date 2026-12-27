//! Outcome handling of the commit effects at the flows #782 names: folder
//! trash, folder rename/move and account force-deletion.
//!
//! Each test drives the flow's `*_on` form inside Forge's `with_transaction_effects` and
//! ends the transaction three ways: a callback error (known rollback), an
//! injected unknown commit outcome (`fail_commit`), and a confirmed commit.
//! `fail_commit` is PostgreSQL only at Forge HEAD; these lib tests use SQLite, so the
//! unknown-outcome ending is exercised only when they run on PostgreSQL.

use aster_drive_model::entities::{file, file_blob, folder as folder_entity, user};
use aster_drive_model::types::{UserRole, UserStatus};
use aster_forge_api::NullablePatch;
use aster_forge_cache::CacheExt;
use aster_forge_db::transaction::{InTransaction, with_transaction_effects};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use tokio::sync::broadcast::error::TryRecvError;

use super::{CommitEffects, StorageCommitEffects};
use crate::db::repository::file_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::events::storage_change::{StorageChangeEvent, StorageChangeKind};
use crate::services::files::folder;
use crate::services::workspace::activity::ActivitySource;
use crate::services::workspace::scope::{WorkspaceAccessConstraints, WorkspaceStorageScope};
use crate::services::workspace::storage::tests::build_test_state;

/// How the transaction under test ends.
#[derive(Clone, Copy, Debug)]
enum Ending {
    CallbackError,
    UnknownCommitOutcome,
    Commit,
}

impl Ending {
    async fn apply(self, txn: &impl InTransaction) -> Result<()> {
        match self {
            Self::CallbackError => Err(AsterError::validation_error("abort the transaction")),
            Self::UnknownCommitOutcome => {
                Ok(aster_forge_db::testing::commit_failure::fail_commit(txn).await?)
            }
            Self::Commit => Ok(()),
        }
    }

    /// The endings this database backend can reproduce.
    fn applicable(backend: sea_orm::DbBackend) -> Vec<Self> {
        let mut endings = vec![Self::CallbackError];
        if backend == sea_orm::DbBackend::Postgres {
            endings.push(Self::UnknownCommitOutcome);
        }
        endings.push(Self::Commit);
        endings
    }

    fn assert_result<T: std::fmt::Debug>(self, result: &Result<T>) {
        match self {
            Self::CallbackError => {
                let error = result.as_ref().expect_err("callback error must fail");
                assert!(
                    error.to_string().contains("abort the transaction"),
                    "the operation must reach the injected error: {error}"
                );
                assert!(!error.database_commit_outcome_uncertain(), "{error}");
            }
            Self::UnknownCommitOutcome => {
                let error = result.as_ref().expect_err("rejected COMMIT must fail");
                assert!(error.database_commit_outcome_uncertain(), "{error}");
            }
            Self::Commit => {
                result.as_ref().expect("transaction should commit");
            }
        }
    }

    fn may_have_committed(self) -> bool {
        !matches!(self, Self::CallbackError)
    }
}

/// Inserts the folder row directly: the REST create path publishes an event
/// whose asynchronous cache invalidation would race the cached entry below.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_folder(state: &PrimaryAppState, user_id: i64, name: &str) -> folder_entity::Model {
    let now = Utc::now();
    folder_entity::ActiveModel {
        name: Set(name.to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(user_id)),
        created_by_user_id: Set(Some(user_id)),
        created_by_username: Set("tester".to_string()),
        policy_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("test folder should insert")
}

async fn cache_folder_path(state: &PrimaryAppState, folder_id: i64) {
    let lookup = state
        .cache()
        .lookup::<serde_json::Value>(
            &folder::folder_path_cache_group(),
            &folder::folder_path_cache_leaf(folder_id),
        )
        .await;
    let _stored = state
        .cache()
        .fill(
            lookup.fill,
            &serde_json::json!({ "chain_ids": [folder_id] }),
            Some(300),
        )
        .await;
}

async fn folder_path_cached(state: &PrimaryAppState, folder_id: i64) -> bool {
    state
        .cache()
        .lookup::<serde_json::Value>(
            &folder::folder_path_cache_group(),
            &folder::folder_path_cache_leaf(folder_id),
        )
        .await
        .value
        .is_some()
}

fn drain_events(
    receiver: &mut tokio::sync::broadcast::Receiver<StorageChangeEvent>,
) -> Vec<StorageChangeKind> {
    let mut kinds = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(event) => kinds.push(event.kind),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return kinds,
            Err(TryRecvError::Lagged(_)) => {}
        }
    }
}

#[tokio::test]
async fn folder_trash_invalidates_unless_the_transaction_rolled_back() {
    let (state, _root, _policy, user) = build_test_state().await;
    let scope = WorkspaceStorageScope::Personal { user_id: user.id };
    for ending in Ending::applicable(state.writer_db().get_database_backend()) {
        let target = create_folder(&state, user.id, &format!("trash-{ending:?}")).await;
        cache_folder_path(&state, target.id).await;
        let mut events = state.storage_change_bus.subscribe();

        let result = with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(&*state),
            async |txn, effects| {
                folder::delete_tree_on(
                    txn,
                    effects,
                    state.account_store(),
                    scope,
                    target.id,
                    None,
                    ActivitySource::Rest,
                    &WorkspaceAccessConstraints::default(),
                )
                .await?;
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        assert_eq!(
            !folder_path_cached(&state, target.id).await,
            ending.may_have_committed(),
            "{ending:?}: folder path chain invalidation"
        );
        let expected = if ending.may_have_committed() {
            vec![StorageChangeKind::FolderTrashed]
        } else {
            Vec::new()
        };
        assert_eq!(drain_events(&mut events), expected, "{ending:?}: events");
    }
}

#[tokio::test]
async fn folder_rename_invalidates_unless_the_transaction_rolled_back() {
    let (state, _root, _policy, user) = build_test_state().await;
    let scope = WorkspaceStorageScope::Personal { user_id: user.id };
    for ending in Ending::applicable(state.writer_db().get_database_backend()) {
        let target = create_folder(&state, user.id, &format!("rename-{ending:?}")).await;
        cache_folder_path(&state, target.id).await;
        let mut events = state.storage_change_bus.subscribe();

        let result = with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(&*state),
            async |txn, effects| {
                folder::update_in_scope_on(
                    txn,
                    effects,
                    state.account_store(),
                    scope,
                    target.id,
                    Some(format!("renamed-{ending:?}")),
                    NullablePatch::Absent,
                    NullablePatch::Absent,
                    ActivitySource::Rest,
                )
                .await?;
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        assert_eq!(
            !folder_path_cached(&state, target.id).await,
            ending.may_have_committed(),
            "{ending:?}: folder path chain invalidation"
        );
        let expected = if ending.may_have_committed() {
            vec![StorageChangeKind::FolderUpdated]
        } else {
            Vec::new()
        };
        assert_eq!(drain_events(&mut events), expected, "{ending:?}: events");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_user(state: &PrimaryAppState, name: &str) -> user::Model {
    let now = Utc::now();
    user::ActiveModel {
        username: Set(name.to_string()),
        email: Set(format!("{name}@example.com")),
        password_hash: Set("not-used".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("test user should insert")
}

/// A stored blob whose object exists in the local policy root.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_stored_blob(
    state: &PrimaryAppState,
    policy: &aster_drive_model::entities::storage_policy::Model,
    ref_count: i32,
) -> file_blob::Model {
    let now = Utc::now();
    let path = format!("files/{}", uuid::Uuid::new_v4());
    let blob = file_blob::ActiveModel {
        hash: Set(format!("blob-{}", uuid::Uuid::new_v4())),
        size: Set(5),
        policy_id: Set(policy.id),
        storage_path: Set(Some(path.clone())),
        thumbnail_path: Set(None),
        thumbnail_processor: Set(None),
        thumbnail_version: Set(None),
        ref_count: Set(ref_count),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("test blob should insert");
    state
        .driver_registry()
        .get_driver(policy)
        .expect("local driver")
        .put(&path, b"bytes")
        .await
        .expect("test object should be written");
    blob
}

async fn blob_object_exists(
    state: &PrimaryAppState,
    policy: &aster_drive_model::entities::storage_policy::Model,
    blob: &file_blob::Model,
) -> bool {
    state
        .driver_registry()
        .get_driver(policy)
        .expect("local driver")
        .exists(blob.storage_path.as_deref().expect("stored blob path"))
        .await
        .expect("existence probe")
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn force_delete_reloads_on_unknown_outcome_and_cleans_blobs_only_after_commit() {
    let (state, _root, policy, _owner) = build_test_state().await;
    state
        .driver_registry()
        .reload_policy_snapshot(state.policy_snapshot(), state.writer_db())
        .await
        .expect("policy snapshot should load");
    for ending in Ending::applicable(state.writer_db().get_database_backend()) {
        let victim = create_user(&state, &format!("victim-{ending:?}")).await;
        let target = create_folder(&state, victim.id, "victim-folder").await;
        cache_folder_path(&state, target.id).await;
        // A bogus assignment proves the snapshot was re-read from the writer.
        state
            .policy_snapshot()
            .set_user_policy_group(victim.id, i64::MAX);
        let file_blob = create_stored_blob(&state, &policy, 1).await;
        let now = Utc::now();
        let victim_file = file::ActiveModel {
            name: Set("victim.bin".to_string()),
            folder_id: Set(None),
            team_id: Set(None),
            blob_id: Set(file_blob.id),
            size: Set(file_blob.size),
            owner_user_id: Set(Some(victim.id)),
            created_by_user_id: Set(Some(victim.id)),
            created_by_username: Set(victim.username.clone()),
            mime_type: Set("application/octet-stream".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("test file should insert");
        crate::db::repository::revision_repo::create_initial(
            state.writer_db(),
            &victim_file,
            crate::db::repository::revision_repo::RevisionReason::Create,
        )
        .await
        .expect("test revision should insert");
        // An unrelated unreferenced generation makes blob cleanup observable
        // whatever the deletion itself left behind.
        let orphan = create_stored_blob(&state, &policy, 0).await;

        let (observed, notifier) = with_recording_notifier(&state);
        let result = with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(&observed),
            async |txn, effects| {
                crate::services::user::account::force_delete_on(
                    txn,
                    effects,
                    state.account_store(),
                    victim.id,
                )
                .await?;
                effects.cleanup_blobs_after_commit([orphan.id]);
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        let snapshot_refreshed = state
            .policy_snapshot()
            .resolve_default_policy_group_id(victim.id)
            != Some(i64::MAX);
        assert_eq!(
            snapshot_refreshed,
            ending.may_have_committed(),
            "{ending:?}: user policy group refresh"
        );
        assert_eq!(
            notifier.published(&user_policy_group_reload_key(victim.id)),
            ending.may_have_committed(),
            "{ending:?}: user policy group reload notification"
        );
        assert_eq!(
            !folder_path_cached(&state, target.id).await,
            ending.may_have_committed(),
            "{ending:?}: folder path chain invalidation"
        );
        let committed = matches!(ending, Ending::Commit);
        assert_eq!(
            file_repo::find_blob_by_id(state.writer_db(), orphan.id)
                .await
                .is_err(),
            committed,
            "{ending:?}: orphan blob row cleanup"
        );
        assert_eq!(
            !blob_object_exists(&state, &policy, &orphan).await,
            committed,
            "{ending:?}: orphan blob object cleanup"
        );
        assert_eq!(
            !blob_object_exists(&state, &policy, &file_blob).await,
            committed,
            "{ending:?}: released file blob object cleanup"
        );
        assert_eq!(
            crate::db::repository::user_repo::find_by_id(
                state.writer_db(),
                state.account_store(),
                victim.id,
            )
                .await
                .is_err(),
            committed,
            "{ending:?}: user row"
        );
    }
}

/// Records the keys of every published reload notification.
#[derive(Default)]
struct RecordingNotifier {
    keys: parking_lot::Mutex<Vec<String>>,
}

impl RecordingNotifier {
    fn published(&self, key: &str) -> bool {
        self.keys.lock().iter().any(|published| published == key)
    }
}

#[async_trait::async_trait]
impl aster_forge_config::system::ConfigChangeNotifier for RecordingNotifier {
    async fn publish_reload(
        &self,
        message: aster_forge_config::system::ConfigReloadMessage,
    ) -> aster_forge_config::Result<()> {
        self.keys.lock().extend(message.keys);
        Ok(())
    }

    async fn subscribe(
        &self,
    ) -> aster_forge_config::Result<aster_forge_config::system::ConfigNotification> {
        Err(aster_forge_config::ConfigNotificationError::ChannelClosed.into())
    }
}

/// A copy of `state` (sharing its database, caches and policy snapshot) whose
/// reload notifications are recorded.
fn with_recording_notifier(
    state: &PrimaryAppState,
) -> (PrimaryAppState, std::sync::Arc<RecordingNotifier>) {
    let notifier = std::sync::Arc::new(RecordingNotifier::default());
    let shared: aster_forge_config::system::SharedConfigChangeNotifier = notifier.clone();
    let mut observed = state.clone();
    observed.config_sync = crate::test_support::config_sync_with_notifier(shared);
    (observed, notifier)
}

fn user_policy_group_reload_key(user_id: i64) -> String {
    format!(
        "{}{user_id}",
        crate::services::ops::config::runtime::USER_POLICY_GROUP_RELOAD_KEY_PREFIX
    )
}

/// #795 review: a confirmed commit publishes the policy group assignment it
/// wrote without another writer read (that read could fail and leave the
/// snapshot without the group); an unknown outcome must not publish a value
/// that may never have committed, so it re-reads the writer instead. The ids
/// below have no rows, so the writer holds no assignment for them.
#[tokio::test]
async fn policy_group_effects_publish_committed_values_and_re_read_unknown_outcomes() {
    let (state, _root, _policy, _user) = build_test_state().await;
    const WRITTEN_GROUP: i64 = 7;
    const STALE_GROUP: i64 = 3;
    for (offset, ending) in Ending::applicable(state.writer_db().get_database_backend())
        .into_iter()
        .enumerate()
    {
        let missing_id = 9_000_000 + i64::try_from(offset).expect("small offset");
        state
            .policy_snapshot()
            .set_user_policy_group(missing_id, STALE_GROUP);
        let (observed, notifier) = with_recording_notifier(&state);

        let result = with_transaction_effects(
            state.writer_db(),
            CommitEffects::new(&observed),
            async |txn, effects| {
                effects.publish_user_policy_group(missing_id, Some(WRITTEN_GROUP), "test");
                effects.set_team_policy_group(missing_id, WRITTEN_GROUP);
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        let snapshot = state.policy_snapshot();
        let (user_group, team_group) = match ending {
            Ending::CallbackError => (Some(STALE_GROUP), None),
            Ending::UnknownCommitOutcome => (None, None),
            Ending::Commit => (Some(WRITTEN_GROUP), Some(WRITTEN_GROUP)),
        };
        assert_eq!(
            snapshot.resolve_default_policy_group_id(missing_id),
            user_group,
            "{ending:?}: user policy group"
        );
        assert_eq!(
            snapshot.resolve_team_policy_group_id(missing_id),
            team_group,
            "{ending:?}: team policy group"
        );
        assert_eq!(
            notifier.published(&user_policy_group_reload_key(missing_id)),
            ending.may_have_committed(),
            "{ending:?}: user policy group reload notification"
        );
    }
}

/// #795 review: a byte delta is only true if the commit happened. An unknown
/// outcome asks clients to re-read their usage instead; a rollback publishes
/// nothing.
#[tokio::test]
async fn storage_delta_events_refresh_quota_on_unknown_outcome() {
    let (state, _root, _policy, user) = build_test_state().await;
    let scope = WorkspaceStorageScope::Personal { user_id: user.id };
    for ending in Ending::applicable(state.writer_db().get_database_backend()) {
        let mut events = state.storage_change_bus.subscribe();
        let result = with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(&*state),
            async |txn, effects| {
                effects.publish_storage_change(
                    StorageChangeEvent::new(
                        StorageChangeKind::FileUpdated,
                        scope,
                        vec![1],
                        Vec::new(),
                        vec![None],
                    )
                    .with_storage_delta(-100),
                );
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        let mut published = Vec::new();
        while let Ok(event) = events.try_recv() {
            published.push((event.affects_quota, event.storage_delta));
        }
        let expected = match ending {
            Ending::CallbackError => Vec::new(),
            Ending::UnknownCommitOutcome => vec![(true, None)],
            Ending::Commit => vec![(true, Some(-100))],
        };
        assert_eq!(published, expected, "{ending:?}: storage change events");
    }
}
