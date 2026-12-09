//! A lock that first shows up in the writing transaction answers like the check before it would
//! have: 423 naming the lock root when the token was not submitted, a bare 423 when it was but the
//! principal may not use the lock.

use crate::common;
use crate::lock_support::{EXCLUSIVE, TeamPrincipals, team_principals};

use aster_drive::db::repository::{folder_repo, lock_namespace_repo, lock_repo};
use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::{LockDepth, LockMode, LockOrigin, LockRootKind, LockWorkspaceType};
use aster_forge_db::interleave::Scenario;
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use sea_orm::Set;
use std::rc::Rc;

/// Expected to fail on the old code, which answered 403 for a lock first found in the MKCOL
/// transaction.
#[actix_web::test]
async fn mkcol_answers_423_for_a_lock_that_appears_after_its_check() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals {
        alice,
        bob,
        bob_id,
        team_id,
        ..
    } = team_principals(&state).await;
    for collection in ["/webdav/first/", "/webdav/second/"] {
        assert_eq!(dav!(*app, alice, "MKCOL", collection).0, 201);
    }

    // Without the token: Bob locks the parent while Alice's MKCOL waits.
    let scenario = Scenario::new();
    let before = scenario.arm("webdav_mkcol.before_transaction").unwrap();
    let mkcol = scenario.spawn_local("mkcol", {
        let app = app.clone();
        let alice = alice.clone();
        async move { dav!(*app, alice, "MKCOL", "/webdav/first/new/") }
    });
    let paused = before.reached().await.unwrap();
    let locked = dav!(
        *app,
        bob,
        "LOCK",
        "/webdav/first/",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    assert_eq!(locked.0, 200);
    paused.release();
    let (status, _, body) = mkcol.join().await.unwrap();
    assert_eq!(status, 423);
    assert!(
        body.contains("lock-token-submitted") && body.contains("/webdav/first/"),
        "{body}"
    );
    assert_eq!(
        dav!(
            *app,
            alice,
            "PROPFIND",
            "/webdav/first/new/",
            [("Depth", "0")]
        )
        .0,
        404
    );

    // With the token: Alice's If names it (and holds, since the lock does not exist yet); the lock
    // that appears is Bob's, so she may not use it.
    let token = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let second =
        folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, None, "second")
            .await
            .unwrap()
            .unwrap();
    let namespace =
        lock_namespace_repo::find_by_workspace(state.writer_db(), LockWorkspaceType::Team, team_id)
            .await
            .unwrap()
            .expect("Bob's lock created the namespace");
    let scenario = Scenario::new();
    let before = scenario.arm("webdav_mkcol.before_transaction").unwrap();
    let mkcol = scenario.spawn_local("mkcol", {
        let app = app.clone();
        let alice = alice.clone();
        let condition = format!("(Not <{token}>)");
        async move {
            dav!(
                *app,
                alice,
                "MKCOL",
                "/webdav/second/new/",
                [("If", condition)]
            )
        }
    });
    let paused = before.reached().await.unwrap();
    lock_repo::create(
        state.writer_db(),
        resource_lock::ActiveModel {
            token: Set(token.clone()),
            namespace_id: Set(namespace.id),
            root_kind: Set(LockRootKind::Folder),
            root_folder_id: Set(Some(second.id)),
            root_file_id: Set(None),
            depth: Set(LockDepth::Resource),
            mode: Set(LockMode::Exclusive),
            origin: Set(LockOrigin::WebDav),
            holder_user_id: Set(Some(bob_id)),
            owner_info: Set(None),
            timeout_at: Set(None),
            lockroot_path: Set(Some("/second/".to_owned())),
            created_at: Set(SystemClock.now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    paused.release();
    let (status, _, body) = mkcol.join().await.unwrap();
    assert_eq!(status, 423);
    assert!(
        !body.contains("lock-token-submitted"),
        "a submitted token is not asked for again: {body}"
    );
    assert_eq!(
        dav!(
            *app,
            alice,
            "PROPFIND",
            "/webdav/second/new/",
            [("Depth", "0")]
        )
        .0,
        404
    );
}
