//! Workspace authorization reads its decision time after its authority locks: a WOPI session
//! that expires while the authorization waits for them is rejected.

use super::*;
use crate::services::workspace::scope::{
    WorkspaceAccessConstraints, WorkspaceOperation, authorize_workspace_on,
};
use aster_drive_model::entities::{file, file_blob, wopi_session};
use aster_forge_db::interleave::Scenario;
use aster_forge_file_classification::FileCategory;
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};

#[tokio::test]
async fn wopi_session_that_expires_while_authorization_waits_is_rejected() {
    let state = build_cached_state().await;
    let user = create_user(&state, "wopi-wait").await;
    let clock = ManualClock::new(SystemClock.now());
    let forge_clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone()));
    let now = clock.now();
    let policy = crate::storage::connectors::test_support::insertable_policy(
        crate::storage::connectors::test_support::local_policy("/tmp/wopi-wait-unused".to_string()),
    )
    .insert(state.writer_db())
    .await
    .unwrap();
    let blob = file_blob::ActiveModel {
        hash: Set("wopi-wait-blob".into()),
        size: Set(0),
        policy_id: Set(policy.id),
        storage_path: Set(Some("unused".into())),
        ref_count: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let document = file::ActiveModel {
        name: Set("doc.docx".into()),
        folder_id: Set(None),
        team_id: Set(None),
        blob_id: Set(blob.id),
        size: Set(0),
        owner_user_id: Set(Some(user.id)),
        created_by_user_id: Set(Some(user.id)),
        created_by_username: Set(user.username.clone()),
        mime_type: Set("application/octet-stream".into()),
        extension: Set("docx".into()),
        compound_extension: Set(None),
        file_category: Set(FileCategory::Document),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let session = wopi_session::ActiveModel {
        token_hash: Set("wopi-wait-token".into()),
        actor_user_id: Set(user.id),
        session_version: Set(user.session_version),
        team_id: Set(None),
        file_id: Set(document.id),
        app_key: Set("test-app".into()),
        expires_at: Set(now + chrono::Duration::seconds(30)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let scope = WorkspaceStorageScope::Personal { user_id: user.id };
    let constraints = WorkspaceAccessConstraints::for_wopi_session(
        session.id,
        session.session_version,
        document.id,
    );

    // Control: inside the session the lock operation is authorized.
    clock.advance(chrono::Duration::seconds(29));
    let txn = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    authorize_workspace_on(
        &txn,
        scope,
        WorkspaceOperation::ManageLock,
        &constraints,
        &forge_clock,
    )
    .await
    .unwrap();
    aster_forge_db::transaction::rollback(txn).await.unwrap();

    let scenario = Scenario::new();
    let before_locks = scenario
        .arm("workspace_authorization.before_locks")
        .unwrap();
    let authorization = scenario.spawn("authorize", {
        let db = state.writer_db().clone();
        let forge_clock = forge_clock.clone();
        let constraints = constraints.clone();
        async move {
            let txn = aster_forge_db::transaction::begin(&db).await.unwrap();
            let result = authorize_workspace_on(
                &txn,
                scope,
                WorkspaceOperation::ManageLock,
                &constraints,
                &forge_clock,
            )
            .await
            .map(|access| access.now());
            aster_forge_db::transaction::rollback(txn).await.unwrap();
            result
        }
    });
    let paused = before_locks.reached().await.unwrap();
    clock.advance(chrono::Duration::seconds(2));
    paused.release();
    let error = authorization
        .join()
        .await
        .unwrap()
        .expect_err("a WOPI session that expired during the wait must be rejected");
    assert_eq!(
        error.api_error_code(),
        crate::api::api_error_code::ApiErrorCode::WorkspaceScopeDenied
    );
}
