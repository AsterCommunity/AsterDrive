//! Outcome handling of the commit effects at the flows #782 names: folder
//! trash, folder rename/move and storage change publishing.
//!
//! Each test drives the flow's `*_on` form inside Forge's `with_transaction_effects` and
//! ends the transaction three ways: a callback error (known rollback), an
//! injected unknown commit outcome (`fail_commit`), and a confirmed commit.
//! `fail_commit` is PostgreSQL only at Forge HEAD; these lib tests use SQLite, so the
//! unknown-outcome ending is exercised only when they run on PostgreSQL.

use aster_drive_model::entities::folder as folder_entity;
use aster_forge_api::NullablePatch;
use aster_forge_cache::CacheExt;
use aster_forge_db::transaction::{InTransaction, with_transaction_effects};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use tokio::sync::broadcast::error::TryRecvError;

use super::{CommitEffects, StorageCommitEffects};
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
        if aster_forge_db::testing::commit_failure::fail_commit_supported(backend) {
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
                    state.task_queue(),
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

/// A copy of `state` (sharing its database, caches and policy snapshot) whose
/// reload notifications are recorded.
fn with_scripted_notifier(
    state: &PrimaryAppState,
) -> (
    PrimaryAppState,
    aster_forge_config::testing::ScriptedConfigNotifier,
) {
    let notifier = aster_forge_config::testing::ScriptedConfigNotifier::default();
    let shared: aster_forge_config::system::SharedConfigChangeNotifier =
        std::sync::Arc::new(notifier.clone());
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
        let (observed, notifier) = with_scripted_notifier(&state);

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
        let expected_key = user_policy_group_reload_key(missing_id);
        assert_eq!(
            notifier
                .published()
                .iter()
                .any(|message| message.keys.contains(&expected_key)),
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

/// The mail outbox wake rides the CommitEffects boundary: a committed or unknown-outcome
/// transaction notifies the dispatcher, a known rollback does not.
#[tokio::test]
async fn mail_outbox_wake_notifies_only_when_the_outcome_may_have_committed() {
    let (state, _root, _policy, _user) = build_test_state().await;
    for ending in Ending::applicable(state.writer_db().get_database_backend()) {
        let mut observer = state.mail_outbox().wakeup().observe();
        let result = with_transaction_effects(
            state.writer_db(),
            CommitEffects::new(&*state),
            async |txn, effects| -> Result<()> {
                let request = aster_forge_mail::MailOutboxCreate {
                    idempotency_key: format!("commit-effects-wake-{ending:?}").to_ascii_lowercase(),
                    template_code: aster_forge_mail::MailTemplateCode::new("register_activation"),
                    to_address: "wake@example.com".to_string(),
                    to_name: None,
                    payload_json: aster_forge_mail::StoredMailPayload::cleared(),
                    supersede: aster_forge_mail::MailSupersede::Never,
                };
                let _outcome = state
                    .mail_outbox_store()
                    .create_in(txn, request, effects.mail_wake())
                    .await
                    .map_err(|error| AsterError::database_operation(error.to_string()))?;
                ending.apply(txn).await
            },
        )
        .await;

        ending.assert_result(&result);
        assert_eq!(
            observer.take(),
            ending.may_have_committed(),
            "{ending:?}: mail outbox wake"
        );
    }
}
