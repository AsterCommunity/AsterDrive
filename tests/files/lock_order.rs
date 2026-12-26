//! Lock-order interleavings for #862: creating a share or an upload session while a folder is
//! moved must not deadlock on PostgreSQL or MySQL.
//!
//! Both operations take the workspace lock namespace, then the user/team row, then the target
//! folder row (see `authorize_workspace_on`); the share/session insert checks its user/team
//! foreign key after those rows are locked. Before the fix, the share and session transactions
//! locked the folder row first and only then touched the user/team row through the insert's
//! foreign key, while a folder move took the user/team row first — opposite orders, a deadlock.
//!
//! On SQLite there is one writer; the test still runs and asserts both operations succeed.

use crate::common;

use aster_drive::services::files::{folder, upload};
use aster_drive::services::share::{self, ShareTarget};
use aster_forge_db::testing::interleave::Scenario;

/// Runs `first` (which pauses at `pause` while holding the folder row) and a folder move of the
/// same folder concurrently, releasing `first` only after the move is waiting on the rows it
/// holds. Both must succeed.
async fn move_interleaves_with(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    found_folder: i64,
    pause: &'static str,
    first: impl std::future::Future<Output = aster_drive::errors::Result<()>> + Send + 'static,
) {
    // The move target must exist before `first` starts: once `first` holds the workspace's
    // namespace and user rows, creating a folder would wait on them.
    let move_target = folder::create(state, user_id, "move-target", None)
        .await
        .expect("move target folder should be created");

    let scenario = Scenario::new();
    let first_paused = scenario.arm(pause).expect("the pause point arms");
    let first = scenario.spawn("first", first);
    let held = first_paused
        .reached()
        .await
        .expect("first reaches its pause");

    let move_state = aster_drive::runtime::PrimaryAppState::clone(state);
    let moving = scenario.spawn("move", async move {
        folder::move_folder(&move_state, found_folder, user_id, Some(move_target.id)).await
    });
    common::wait_for_lock_waits(state, 1).await;

    held.release();
    let first_result = first.join().await.expect("first task joins");
    first_result.expect("the first operation must not deadlock");
    let moved = moving.join().await.expect("move task joins");
    let moved = moved.expect("the folder move must not deadlock");
    assert_eq!(moved.parent_id, Some(move_target.id));
}

#[actix_web::test]
async fn creating_a_share_on_a_folder_while_moving_it_does_not_deadlock() {
    let state = common::setup_with_pool_size(4).await;
    let user =
        common::create_test_account(&state, "sharemove", "sharemove@example.com", "pass1234")
            .await
            .unwrap();
    let target = folder::create(&state, user.id, "shared", None)
        .await
        .unwrap();
    let share_state = state.clone();
    let folder_id = target.id;
    let actor = user.id;

    move_interleaves_with(
        &state,
        user.id,
        folder_id,
        "share.create.after_resource_lock",
        async move {
            share::create_share(
                &share_state,
                actor,
                ShareTarget::folder(folder_id),
                None,
                None,
                0,
            )
            .await
            .map(|_| ())
        },
    )
    .await;
}

#[actix_web::test]
async fn creating_an_upload_session_in_a_folder_while_moving_it_does_not_deadlock() {
    let state = common::setup_with_pool_size(4).await;
    let user =
        common::create_test_account(&state, "uploadmove", "uploadmove@example.com", "pass1234")
            .await
            .unwrap();
    let target = folder::create(&state, user.id, "uploads", None)
        .await
        .unwrap();
    let upload_state = state.clone();
    let folder_id = target.id;
    let actor = user.id;

    move_interleaves_with(
        &state,
        user.id,
        folder_id,
        "upload_session.create.after_folder_lock",
        async move {
            let response = upload::init_upload(
                &upload_state,
                actor,
                "payload.bin",
                4,
                Some(folder_id),
                None,
            )
            .await?;
            assert!(response.upload_id.is_some(), "the upload session persists");
            Ok(())
        },
    )
    .await;
}
