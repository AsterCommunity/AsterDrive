//! Lock-order interleavings for #862: creating a share or an upload session while a folder is
//! moved must not deadlock on PostgreSQL or MySQL.
//!
//! Both operations take the workspace lock namespace, then the user/team row, then the target
//! folder row (see `authorize_workspace_on`); the share/session insert checks its user/team
//! foreign key after those rows are locked. Before the fix, the share and session transactions
//! locked the folder row first and only then touched the user/team row through the insert's
//! foreign key, while a folder move took the user/team row first — opposite orders, a deadlock.
//!
//! Two interleavings are checked, one per direction of the race:
//!
//! - `creation_first`: the creation holds the folder row and the move starts afterwards.
//! - `move_first`: the move holds the user/team row (before it locks the folder row) and the
//!   creation starts afterwards. On the old lock order this is the deadlock: the creation takes
//!   the free folder row, then waits on the move's user/team row while the move waits on the
//!   creation's folder row.
//!
//! PostgreSQL and MySQL write transactions run at READ COMMITTED; the row locks and foreign-key
//! checks still serialize in this order, so the order remains required.
//!
//! On SQLite there is one writer; the tests still run and assert both operations succeed.

use crate::common;

use aster_drive::services::files::{folder, upload};
use aster_drive::services::share::{self, ShareTarget};
use aster_forge_db::testing::interleave::Scenario;

/// The creation `first` holds the folder row and pauses at `pause`; the move starts afterwards
/// and blocks on the rows `first` holds. Both must succeed.
async fn run_creation_first<F>(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    folder_id: i64,
    pause: &'static str,
    first: F,
) where
    F: std::future::Future<Output = aster_drive::errors::Result<()>> + Send + 'static,
{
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
        folder::move_folder(&move_state, folder_id, user_id, Some(move_target.id)).await
    });
    common::wait_for_lock_waits(state, 1).await;

    held.release();
    let first_result = first.join().await.expect("first task joins");
    first_result.expect("the first operation must not deadlock");
    let moved = moving.join().await.expect("move task joins");
    let moved = moved.expect("the folder move must not deadlock");
    assert_eq!(moved.parent_id, Some(move_target.id));
}

/// The move of `folder_id` pauses at `folder.move.before_resource_lock` (holding the user/team
/// row, before locking the folder row); the creation starts afterwards. Both must succeed.
async fn run_move_first<F>(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    folder_id: i64,
    creation: F,
) where
    F: std::future::Future<Output = aster_drive::errors::Result<()>> + Send + 'static,
{
    let move_target = folder::create(state, user_id, "move-target", None)
        .await
        .expect("move target folder should be created");

    let scenario = Scenario::new();
    let move_paused = scenario
        .arm("folder.move.before_resource_lock")
        .expect("the move pause point arms");
    let move_state = aster_drive::runtime::PrimaryAppState::clone(state);
    let moving = scenario.spawn("move", async move {
        folder::move_folder(&move_state, folder_id, user_id, Some(move_target.id)).await
    });
    let held = move_paused
        .reached()
        .await
        .expect("the move reaches its pause before locking the folder row");

    let creating = scenario.spawn("create", creation);
    common::wait_for_lock_waits(state, 1).await;

    held.release();
    let moved = moving.join().await.expect("move task joins");
    let moved = moved.expect("the folder move must not deadlock");
    assert_eq!(moved.parent_id, Some(move_target.id));
    let created = creating.join().await.expect("creation task joins");
    created.expect("the creation must not deadlock");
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

    run_creation_first(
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
async fn moving_a_folder_while_creating_a_share_on_it_does_not_deadlock() {
    let state = common::setup_with_pool_size(4).await;
    let user =
        common::create_test_account(&state, "sharemove2", "sharemove2@example.com", "pass1234")
            .await
            .unwrap();
    let target = folder::create(&state, user.id, "shared", None)
        .await
        .unwrap();
    let share_state = state.clone();
    let folder_id = target.id;
    let actor = user.id;

    run_move_first(&state, user.id, folder_id, async move {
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
    })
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

    run_creation_first(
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

#[actix_web::test]
async fn moving_a_folder_while_creating_an_upload_session_in_it_does_not_deadlock() {
    let state = common::setup_with_pool_size(4).await;
    let user =
        common::create_test_account(&state, "uploadmove2", "uploadmove2@example.com", "pass1234")
            .await
            .unwrap();
    let target = folder::create(&state, user.id, "uploads", None)
        .await
        .unwrap();
    let upload_state = state.clone();
    let folder_id = target.id;
    let actor = user.id;

    run_move_first(&state, user.id, folder_id, async move {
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
    })
    .await;
}
