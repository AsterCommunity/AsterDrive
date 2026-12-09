//! A collection MOVE keeps the folder's row (AsterDrive#854): as one tree, and node by node when the
//! tree attempt declines.

use crate::common;
use crate::lock_support::{
    EXCLUSIVE, PROPPATCH, TeamPrincipals, account, personal, team_principals,
};

use aster_drive::db::repository::{file_repo, folder_repo, lock_repo, property_repo, user_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::files::upload;
use aster_drive::services::share::{self, ShareTarget};
use aster_drive_model::entities::{file, folder};
use aster_drive_model::types::EntityType;
use aster_forge_db::interleave::Scenario;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DbBackend, EntityTrait, Set};
use std::io::Write;
use std::rc::Rc;

const XML: (&str, &str) = ("Content-Type", "application/xml");
const NOTE: &str = r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:" xmlns:Z="urn:test"><D:prop><Z:note/></D:prop></D:propfind>"#;

/// Runs MOVE /a/ to /b/ node by node up to its last step, the one that finishes /a/. /a/ holds
/// f.txt only. Its lock declines the whole-tree attempt and is released before f.txt has its step.
macro_rules! move_to_last_step {
    ($app:expr, $auth:expr, $scenario:expr) => {{
        let token = dav!(
            *$app,
            $auth,
            "LOCK",
            "/webdav/a/f.txt",
            [("Depth", "0"), XML],
            EXCLUSIVE
        )
        .1
        .unwrap();
        // PrepareCollection, MoveFile, DeleteCollection.
        let before_step = $scenario.arm("webdav_mutation.before_step").unwrap();
        let transfer = $scenario.spawn_local("move", {
            let app = $app.clone();
            let auth = $auth.clone();
            async move {
                dav!(
                    *app,
                    auth,
                    "MOVE",
                    "/webdav/a/",
                    [("Destination", "/webdav/b/")]
                )
            }
        });
        let first = before_step.reached().await.unwrap();
        assert_eq!(
            dav!(
                *$app,
                $auth,
                "UNLOCK",
                "/webdav/a/f.txt",
                [("Lock-Token", format!("<{token}>"))]
            )
            .0,
            204
        );
        before_step.pass(1);
        first.release();
        (before_step.reached().await.unwrap(), transfer)
    }};
}

async fn folder_named(
    state: &PrimaryAppState,
    user_id: i64,
    parent: Option<i64>,
    name: &str,
) -> Option<folder::Model> {
    folder_repo::find_by_name_in_parent(state.writer_db(), user_id, parent, name)
        .await
        .unwrap()
}

/// Whether nothing at all is in the trash.
async fn trash_is_empty(state: &PrimaryAppState) -> bool {
    let folders = folder::Entity::find().all(state.writer_db()).await.unwrap();
    let files = file::Entity::find().all(state.writer_db()).await.unwrap();
    folders.iter().all(|folder| folder.deleted_at.is_none())
        && files.iter().all(|file| file.deleted_at.is_none())
}

async fn folder_share(state: &PrimaryAppState, user_id: i64, folder_id: i64) -> String {
    share::create_share(
        state,
        user_id,
        ShareTarget::folder(folder_id),
        None,
        None,
        0,
    )
    .await
    .unwrap()
    .token
}

/// The three references of AsterDrive#854, plus creation date and properties at two levels.
/// Expected to fail on the old code, which left all of them on a folder in the trash.
#[actix_web::test]
async fn a_folder_rename_keeps_shares_uploads_account_roots_and_properties() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "tree-move-refs").await;
    for path in ["/webdav/a/", "/webdav/a/sub/"] {
        assert_eq!(dav!(app, auth, "MKCOL", path).0, 201);
        assert_eq!(dav!(app, auth, "PROPPATCH", path, [XML], PROPPATCH).0, 207);
    }
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/a/sub/f.txt", [], "f").0,
        201
    );
    let before = folder_named(&state, user_id, None, "a").await.unwrap();
    let sub = folder_named(&state, user_id, Some(before.id), "sub")
        .await
        .unwrap();
    let shared = folder_share(&state, user_id, before.id).await;
    let mounted = account(&state, user_id, None, Some(before.id)).await;
    let size = 10_485_760_usize;
    let upload_id = upload::init_upload(
        &state,
        user_id,
        "big.bin",
        i64::try_from(size).unwrap(),
        Some(before.id),
        None,
    )
    .await
    .unwrap()
    .upload_id
    .expect("a chunked upload session");

    let (status, _, body) = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/a/",
        [("Destination", "/webdav/b/")]
    );
    assert_eq!(status, 201, "{body}");

    let after = folder_named(&state, user_id, None, "b").await.unwrap();
    assert_eq!((after.id, after.created_at), (before.id, before.created_at));
    assert_eq!(
        folder_named(&state, user_id, Some(after.id), "sub")
            .await
            .map(|folder| folder.id),
        Some(sub.id)
    );
    assert!(trash_is_empty(&state).await);

    let request = actix_web::test::TestRequest::get()
        .uri(&format!("/api/v1/s/{shared}/content"))
        .to_request();
    let response = actix_web::test::call_service(&app, request).await;
    assert_eq!(response.status(), 200, "the share still opens");
    let listing = actix_web::test::read_body(response).await;
    assert!(String::from_utf8_lossy(&listing).contains("sub"));

    let (status, _, body) = dav!(app, mounted, "GET", "/webdav/sub/f.txt");
    assert_eq!((status, body.as_str()), (200, "f"), "the mounted account");

    for chunk in 0..2 {
        upload::upload_chunk(&state, &upload_id, chunk, user_id, &vec![b'A'; size / 2])
            .await
            .unwrap();
    }
    let uploaded = upload::complete_upload(&state, &upload_id, user_id, None)
        .await
        .expect("the upload session can be completed");
    let uploaded = file_repo::find_by_id(state.writer_db(), uploaded.id)
        .await
        .unwrap();
    assert_eq!(uploaded.folder_id, Some(before.id));

    for path in ["/webdav/b/", "/webdav/b/sub/"] {
        let (_, _, body) = dav!(app, auth, "PROPFIND", path, [("Depth", "0"), XML], NOTE);
        assert!(body.contains("changed"), "{path}: {body}");
    }
}

/// RFC 4918 §9.9.3 and §7.6: the replaced collection goes to the trash with its members and
/// properties, and the lock at its URL stays and covers the collection that arrived.
#[actix_web::test]
async fn a_tree_move_replaces_a_collection_and_keeps_the_lock_at_its_url() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "tree-replace").await;
    for path in ["/webdav/a/", "/webdav/b/"] {
        assert_eq!(dav!(app, auth, "MKCOL", path).0, 201);
    }
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/a/new.txt", [], "new").0,
        201
    );
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/b/old.txt", [], "old").0,
        201
    );
    assert_eq!(
        dav!(app, auth, "PROPPATCH", "/webdav/b/", [XML], PROPPATCH).0,
        207
    );
    let source = folder_named(&state, user_id, None, "a").await.unwrap();
    let replaced = folder_named(&state, user_id, None, "b").await.unwrap();
    let replaced_member =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, Some(replaced.id), "old.txt")
            .await
            .unwrap()
            .unwrap();
    let token = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/b/",
        [("Depth", "infinity"), XML],
        EXCLUSIVE
    )
    .1
    .unwrap();

    let (status, _, body) = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/a/",
        [
            ("Destination", "/webdav/b/".to_owned()),
            ("If", format!("</webdav/b/> (<{token}>)")),
        ]
    );
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        folder_named(&state, user_id, None, "b")
            .await
            .map(|folder| folder.id),
        Some(source.id)
    );
    assert_eq!(dav!(app, auth, "GET", "/webdav/b/new.txt").2, "new");
    assert_eq!(dav!(app, auth, "GET", "/webdav/b/old.txt").0, 404);
    let (_, _, body) = dav!(
        app,
        auth,
        "PROPFIND",
        "/webdav/b/",
        [("Depth", "0"), XML],
        NOTE
    );
    assert!(
        !body.contains("changed"),
        "the old property is gone: {body}"
    );
    // The replaced collection, its member and its property are in the trash, not purged.
    assert!(
        folder_repo::find_by_id(state.writer_db(), replaced.id)
            .await
            .unwrap()
            .deleted_at
            .is_some(),
        "the replaced collection is in the trash"
    );
    assert!(
        file_repo::find_by_id(state.writer_db(), replaced_member.id)
            .await
            .unwrap()
            .deleted_at
            .is_some(),
        "its member is in the trash"
    );
    assert!(
        property_repo::find_by_key(
            state.writer_db(),
            EntityType::Folder,
            replaced.id,
            "urn:test",
            "note"
        )
        .await
        .unwrap()
        .is_some(),
        "its property stays with it"
    );
    let lock = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap()
        .expect("the lock stays with its URL");
    assert_eq!(lock.root_folder_id, Some(source.id));
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/b/new.txt", [], "refused").0,
        423
    );
}

/// RFC 4918 §8.8: the MOVE dates every member, and a later date stays.
#[actix_web::test]
async fn a_tree_move_never_moves_last_modified_back() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "tree-move-dates").await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/a/").0, 201);
    let parent = folder_named(&state, user_id, None, "a").await.unwrap().id;
    let started = Utc::now() - Duration::seconds(5);
    let future = Utc::now() + Duration::days(1);
    for (name, date) in [
        ("old.txt", started - Duration::days(1)),
        ("new.txt", future),
    ] {
        let path = format!("/webdav/a/{name}");
        assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], name).0, 201);
        let mut active: file::ActiveModel =
            file_repo::find_by_name_in_folder(state.writer_db(), user_id, Some(parent), name)
                .await
                .unwrap()
                .unwrap()
                .into();
        active.updated_at = Set(date);
        active.update(state.writer_db()).await.unwrap();
    }
    assert_eq!(
        dav!(
            app,
            auth,
            "MOVE",
            "/webdav/a/",
            [("Destination", "/webdav/b/")]
        )
        .0,
        201
    );
    for (name, earliest) in [
        ("old.txt", started),
        ("new.txt", future - Duration::seconds(1)),
    ] {
        let moved =
            file_repo::find_by_name_in_folder(state.writer_db(), user_id, Some(parent), name)
                .await
                .unwrap()
                .unwrap();
        assert!(moved.updated_at >= earliest, "{name}: {}", moved.updated_at);
    }
}

/// A failure after the folder row changed rolls everything back and is the answer: no step runs.
#[actix_web::test]
async fn a_failed_tree_move_leaves_both_trees_untouched() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "tree-rollback").await;
    for (folder, name) in [("a", "new"), ("b", "old")] {
        let path = format!("/webdav/{folder}/");
        assert_eq!(dav!(app, auth, "MKCOL", path.as_str()).0, 201);
        let path = format!("{path}{name}.txt");
        assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], name).0, 201);
    }
    let source = folder_named(&state, user_id, None, "a").await.unwrap();
    let replaced = folder_named(&state, user_id, None, "b").await.unwrap();

    // The activity of the moved folder is written after its row and its members' dates.
    let db = state.writer_db();
    let id = source.id;
    db.execute_unprepared(&match db.get_database_backend() {
        DbBackend::Postgres => format!(
            "CREATE FUNCTION fail_tree_move() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.entity_type = 'folder' AND NEW.entity_id = {id} THEN RAISE EXCEPTION 'injected tree move failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_tree_move BEFORE INSERT ON workspace_activities FOR EACH ROW EXECUTE FUNCTION fail_tree_move();"
        ),
        DbBackend::MySql => format!(
            "CREATE TRIGGER fail_tree_move BEFORE INSERT ON workspace_activities FOR EACH ROW BEGIN IF NEW.entity_type = 'folder' AND NEW.entity_id = {id} THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected tree move failure'; END IF; END"
        ),
        _ => format!(
            "CREATE TRIGGER fail_tree_move BEFORE INSERT ON workspace_activities WHEN NEW.entity_type = 'folder' AND NEW.entity_id = {id} BEGIN SELECT RAISE(ABORT, 'injected tree move failure'); END"
        ),
    })
    .await
    .unwrap();
    let (status, _, body) = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/a/",
        [("Destination", "/webdav/b/")]
    );
    db.execute_unprepared(match db.get_database_backend() {
        DbBackend::Postgres => {
            "DROP TRIGGER fail_tree_move ON workspace_activities; DROP FUNCTION fail_tree_move();"
        }
        _ => "DROP TRIGGER fail_tree_move",
    })
    .await
    .unwrap();

    assert_eq!(status, 500, "{body}");
    assert_eq!(
        folder_named(&state, user_id, None, "a").await,
        Some(source),
        "the source row is unchanged"
    );
    assert_eq!(
        folder_named(&state, user_id, None, "b").await,
        Some(replaced)
    );
    assert_eq!(dav!(app, auth, "GET", "/webdav/a/new.txt").2, "new");
    assert_eq!(dav!(app, auth, "GET", "/webdav/b/old.txt").2, "old");
    assert!(trash_is_empty(&state).await);
}

/// RFC 4918 §7.6: a lock below the destination stays for the member that arrives at its URL, which
/// only the steps can do. The tree attempt declines although every token was submitted.
#[actix_web::test]
async fn a_lock_below_the_destination_declines_the_tree_move() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "tree-lock-below").await;
    for (folder, content) in [("a", "new"), ("b", "old")] {
        let path = format!("/webdav/{folder}/");
        assert_eq!(dav!(app, auth, "MKCOL", path.as_str()).0, 201);
        let path = format!("{path}f.txt");
        assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], content).0, 201);
    }
    let token = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/b/f.txt",
        [("Depth", "0"), XML],
        EXCLUSIVE
    )
    .1
    .unwrap();
    let (status, _, body) = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/a/",
        [
            ("Destination", "/webdav/b/".to_owned()),
            ("If", format!("</webdav/b/f.txt> (<{token}>)")),
        ]
    );
    assert_eq!(status, 204, "{body}");
    assert_eq!(dav!(app, auth, "GET", "/webdav/b/f.txt").2, "new");
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/b/f.txt", [], "refused").0,
        423,
        "the lock covers the file that arrived"
    );
}

/// A locked member declines the tree attempt. It is unlocked before its own step, so the MOVE
/// completes node by node. The source row still takes the new place, with what was attached to the
/// folder the MOVE created. Expected to fail on the old code.
#[actix_web::test]
async fn a_node_by_node_move_keeps_the_row_and_adopts_what_the_new_folder_got() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (user_id, auth) = personal(&state, "node-move-row").await;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/a/").0, 201);
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/a/f.txt", [], "f").0, 201);
    let before = folder_named(&state, user_id, None, "a").await.unwrap();
    let shared_before = folder_share(&state, user_id, before.id).await;
    let scenario = Scenario::new();
    let (last, transfer) = move_to_last_step!(app, auth, scenario);

    let created = folder_named(&state, user_id, None, "b").await.unwrap();
    assert_ne!(created.id, before.id);
    let shared_meanwhile = folder_share(&state, user_id, created.id).await;
    let mounted = account(&state, user_id, None, Some(created.id)).await;
    assert_eq!(
        dav!(*app, auth, "PROPPATCH", "/webdav/b/", [XML], PROPPATCH).0,
        207
    );
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/b/late/").0, 201);
    last.release();
    let (status, _, body) = transfer.join().await.unwrap();
    assert_eq!(status, 201, "{body}");

    let after = folder_named(&state, user_id, None, "b").await.unwrap();
    assert_eq!((after.id, after.created_at), (before.id, before.created_at));
    assert!(
        folder::Entity::find_by_id(created.id)
            .one(state.writer_db())
            .await
            .unwrap()
            .is_none(),
        "the created row is removed"
    );
    assert!(trash_is_empty(&state).await);
    assert!(
        folder_named(&state, user_id, Some(after.id), "late")
            .await
            .is_some(),
        "no member fell into the workspace root"
    );
    for token in [shared_before, shared_meanwhile] {
        assert_eq!(
            share::get_share_info(&state, &token).await.unwrap().name,
            "b"
        );
    }
    assert_eq!(dav!(*app, mounted, "GET", "/webdav/f.txt").2, "f");
    let (_, _, body) = dav!(
        *app,
        auth,
        "PROPFIND",
        "/webdav/b/",
        [("Depth", "0"), XML],
        NOTE
    );
    assert!(body.contains("changed"), "{body}");
}

/// Another user's lock on the folder the MOVE created leaves that folder alone: the emptied source
/// goes to the trash instead, and the lock still works.
#[actix_web::test]
async fn a_foreign_lock_on_the_created_folder_keeps_that_folder() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals {
        alice,
        bob,
        team_id,
        ..
    } = team_principals(&state).await;
    assert_eq!(dav!(*app, alice, "MKCOL", "/webdav/a/").0, 201);
    assert_eq!(dav!(*app, alice, "PUT", "/webdav/a/f.txt", [], "f").0, 201);
    let source = folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, None, "a")
        .await
        .unwrap()
        .unwrap();
    let scenario = Scenario::new();
    let (last, transfer) = move_to_last_step!(app, alice, scenario);
    let created = folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, None, "b")
        .await
        .unwrap()
        .unwrap();
    let bobs = dav!(
        *app,
        bob,
        "LOCK",
        "/webdav/b/",
        [("Depth", "0"), XML],
        EXCLUSIVE
    )
    .1
    .unwrap();
    last.release();
    let (status, _, body) = transfer.join().await.unwrap();
    assert_eq!(status, 201, "{body}");

    let current = folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, None, "b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.id, created.id);
    let lock = lock_repo::find_by_token(state.writer_db(), &bobs)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lock.root_folder_id, Some(created.id));
    assert!(
        folder_repo::find_by_id(state.writer_db(), source.id)
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );
    assert_eq!(dav!(*app, alice, "GET", "/webdav/b/f.txt").2, "f");
}

/// Both folders had a share when the rows were swapped. Both links were handed out, so both keep
/// working, and each can be listed, changed and deleted on its own.
#[actix_web::test]
async fn two_shares_of_a_kept_folder_work_independently() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (user_id, auth) = personal(&state, "node-move-shares").await;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/a/").0, 201);
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/a/f.txt", [], "f").0, 201);
    let kept = folder_named(&state, user_id, None, "a").await.unwrap();
    let first = folder_share(&state, user_id, kept.id).await;
    let scenario = Scenario::new();
    let (last, transfer) = move_to_last_step!(app, auth, scenario);
    let created = folder_named(&state, user_id, None, "b").await.unwrap();
    let second = folder_share(&state, user_id, created.id).await;
    // Caches the share's record with the folder that is about to go away.
    share::get_share_info(&state, &second).await.unwrap();
    last.release();
    assert_eq!(transfer.join().await.unwrap().0, 201);

    let create = async |folder_id| {
        share::create_share(
            &state,
            user_id,
            ShareTarget::folder(folder_id),
            None,
            None,
            0,
        )
        .await
    };
    assert!(
        create(created.id).await.is_err(),
        "the removed folder cannot be shared"
    );
    for token in [&first, &second] {
        assert_eq!(
            share::get_share_info(&state, token).await.unwrap().name,
            "b"
        );
    }
    let listed = share::list_my_shares_paginated(&state, user_id, 10, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|share| share.resource_id == kept.id));
    let id_of = |token: &str| listed.iter().find(|share| share.token == token).unwrap().id;

    share::update_share(&state, id_of(&first), user_id, None, None, 7)
        .await
        .unwrap();
    let limits = share::list_my_shares_paginated(&state, user_id, 10, 0)
        .await
        .unwrap()
        .items;
    for (token, limit) in [(&first, 7), (&second, 0)] {
        let share = limits.iter().find(|share| &share.token == token).unwrap();
        assert_eq!(share.max_downloads, limit);
    }

    share::delete_share(&state, id_of(&first), user_id)
        .await
        .unwrap();
    assert!(share::get_share_info(&state, &first).await.is_err());
    assert!(share::get_share_info(&state, &second).await.is_ok());
    assert!(
        create(kept.id).await.is_err(),
        "the other share is still the folder's active one"
    );
    share::delete_share(&state, id_of(&second), user_id)
        .await
        .unwrap();
    assert!(create(kept.id).await.is_ok());
}

async fn lock_exists(state: &PrimaryAppState, token: &str) -> bool {
    lock_repo::find_by_token(state.writer_db(), token)
        .await
        .unwrap()
        .is_some()
}

/// A member locked after the check before a DELETE: the transaction refuses the whole tree.
#[actix_web::test]
async fn a_member_locked_before_the_delete_commits_keeps_the_tree() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (user_id, auth) = personal(&state, "delete-late-lock").await;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/a/").0, 201);
    for name in ["f.txt", "other.txt"] {
        let path = format!("/webdav/a/{name}");
        assert_eq!(dav!(*app, auth, "PUT", path.as_str(), [], name).0, 201);
    }
    let before = folder_named(&state, user_id, None, "a").await;

    let scenario = Scenario::new();
    let before_transaction = scenario.arm("webdav_delete.before_transaction").unwrap();
    let delete = scenario.spawn_local("delete", {
        let app = app.clone();
        let auth = auth.clone();
        async move { dav!(*app, auth, "DELETE", "/webdav/a/") }
    });
    let paused = before_transaction.reached().await.unwrap();
    let token = dav!(
        *app,
        auth,
        "LOCK",
        "/webdav/a/f.txt",
        [("Depth", "0"), XML],
        EXCLUSIVE
    )
    .1
    .unwrap();
    paused.release();

    let (status, _, body) = delete.join().await.unwrap();
    assert_eq!(status, 423, "{body}");
    assert!(body.contains("/webdav/a/f.txt"), "{body}");
    assert_eq!(folder_named(&state, user_id, None, "a").await, before);
    assert!(trash_is_empty(&state).await);
    assert!(lock_exists(&state, &token).await);
}

/// The emptied source folder is locked before the last step, which finishes it: by keeping its row
/// when the MOVE created the destination, by deleting it when the destination existed. Both refuse.
#[actix_web::test]
async fn a_lock_on_the_emptied_source_keeps_it_where_it_is() {
    for destination_exists in [false, true] {
        let (app, state) = setup_with_webdav!(with_state);
        let app = Rc::new(app);
        let (user_id, auth) = personal(&state, "source-late-lock").await;
        assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/a/").0, 201);
        assert_eq!(dav!(*app, auth, "PUT", "/webdav/a/f.txt", [], "f").0, 201);
        if destination_exists {
            assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/b/").0, 201);
        }
        let scenario = Scenario::new();
        let (last, transfer) = move_to_last_step!(app, auth, scenario);
        let source = folder_named(&state, user_id, None, "a").await;
        let destination = folder_named(&state, user_id, None, "b").await;
        assert!(source.is_some() && destination.is_some());
        let token = dav!(
            *app,
            auth,
            "LOCK",
            "/webdav/a/",
            [("Depth", "0"), XML],
            EXCLUSIVE
        )
        .1
        .unwrap();
        last.release();

        let (status, _, body) = transfer.join().await.unwrap();
        assert_eq!(status, 207, "{destination_exists}: {body}");
        assert!(
            body.contains("/webdav/a/") && body.contains("423"),
            "{destination_exists}: {body}"
        );
        assert_eq!(folder_named(&state, user_id, None, "a").await, source);
        assert_eq!(folder_named(&state, user_id, None, "b").await, destination);
        assert!(trash_is_empty(&state).await);
        assert!(lock_exists(&state, &token).await);
        assert_eq!(dav!(*app, auth, "GET", "/webdav/b/f.txt").2, "f");
    }
}

/// A MOVE onto a collection with locked members, without their tokens: neither the member it would
/// replace nor the one it would delete changes. The rest moves.
#[actix_web::test]
async fn locked_members_of_the_destination_survive_a_move_without_their_tokens() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "dest-locks").await;
    for path in ["/webdav/a/", "/webdav/b/"] {
        assert_eq!(dav!(app, auth, "MKCOL", path).0, 201);
    }
    for (path, content) in [
        ("/webdav/a/f.txt", "new"),
        ("/webdav/a/open.txt", "open"),
        ("/webdav/b/f.txt", "old"),
        ("/webdav/b/old.txt", "old"),
    ] {
        assert_eq!(dav!(app, auth, "PUT", path, [], content).0, 201);
    }
    let locked = ["/webdav/b/f.txt", "/webdav/b/old.txt"];
    let mut tokens = Vec::new();
    for path in locked {
        let lock = dav!(app, auth, "LOCK", path, [("Depth", "0"), XML], EXCLUSIVE);
        tokens.push(lock.1.unwrap());
    }

    let (status, _, body) = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/a/",
        [("Destination", "/webdav/b/")]
    );
    assert_eq!(status, 207, "{body}");
    for (path, token) in locked.into_iter().zip(&tokens) {
        assert!(body.contains(path), "{path}: {body}");
        assert_eq!(dav!(app, auth, "GET", path).2, "old", "{path}");
        assert!(lock_exists(&state, token).await, "{path}");
    }
    assert_eq!(dav!(app, auth, "GET", "/webdav/a/f.txt").2, "new");
    assert_eq!(dav!(app, auth, "GET", "/webdav/b/open.txt").2, "open");
    assert!(trash_is_empty(&state).await);
}

/// A background task that targets the created folder fails once that folder is gone. It must not
/// write to the workspace root, or anywhere else.
#[actix_web::test]
async fn an_extraction_into_the_created_folder_writes_nothing_after_the_swap() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (session, _) = register_and_login!(*app);
    let user_id = user_repo::find_by_username(state.writer_db(), "testuser")
        .await
        .unwrap()
        .unwrap()
        .id;
    let auth = account(&state, user_id, None, None).await;
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    archive
        .start_file("note.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.write_all(b"note").unwrap();
    let archive = archive.finish().unwrap().into_inner();
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/notes.zip", [], archive).0,
        201
    );
    let archive_id =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "notes.zip")
            .await
            .unwrap()
            .unwrap()
            .id;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/a/").0, 201);
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/a/f.txt", [], "f").0, 201);

    let scenario = Scenario::new();
    let (last, transfer) = move_to_last_step!(app, auth, scenario);
    let created = folder_named(&state, user_id, None, "b").await.unwrap();
    let request = actix_web::test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&session)))
        .insert_header(common::csrf_header_for(&session))
        .set_json(serde_json::json!({
            "target_folder_id": created.id,
            "output_folder_name": "output"
        }))
        .to_request();
    let response = actix_web::test::call_service(&*app, request).await;
    assert_eq!(response.status(), 200);
    last.release();
    assert_eq!(transfer.join().await.unwrap().0, 201);

    let stats = aster_drive::services::task::drain(&state).await.unwrap();
    assert!(stats.claimed > 0, "the task ran");
    assert_eq!(stats.succeeded, 0);
    let folders = folder::Entity::find().all(state.writer_db()).await.unwrap();
    assert_eq!(
        folders
            .iter()
            .map(|folder| (folder.name.as_str(), folder.parent_id))
            .collect::<Vec<_>>(),
        [("b", None)]
    );
    let mut files = file::Entity::find()
        .all(state.writer_db())
        .await
        .unwrap()
        .into_iter()
        .map(|file| (file.name, file.folder_id))
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(
        files,
        [
            ("f.txt".to_owned(), Some(folders[0].id)),
            ("notes.zip".to_owned(), None)
        ]
    );
}
