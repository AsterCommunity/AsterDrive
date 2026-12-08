//! The whole-tree attempt of COPY and MOVE, and what the node-by-node path does when a tree
//! changes under it. Tests 11 (collections), 12 and 15 of the lock section of the adaptation
//! design, and AsterDrive#856.

use crate::common;
use crate::lock_support::{EXCLUSIVE, PROPPATCH, personal, resolved_id};

use aster_drive::db::repository::{file_repo, folder_repo, revision_repo};
use aster_forge_db::interleave::Scenario;
use std::rc::Rc;

async fn root_folder_id(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    name: &str,
) -> Option<i64> {
    folder_repo::find_by_name_in_parent(state.writer_db(), user_id, None, name)
        .await
        .unwrap()
        .map(|folder| folder.id)
}

/// Test 15 and AsterDrive#856: a MOVE onto the source under another spelling renames it in place,
/// whatever `Overwrite` says, and the renamed file and a file inside the renamed folder keep their
/// share, versions and dead properties. Where the spelling does not resolve to the source, it is
/// an ordinary MOVE to a new name. The WebDAV path resolver decides that: letter case resolves
/// only on a case-insensitive database, and another Unicode normalization of a personal folder
/// name does not resolve on SQLite and PostgreSQL today. AsterDrive#857 makes every spelling
/// resolve alike on every database.
#[actix_web::test]
async fn a_move_onto_the_source_under_another_spelling_renames_it_in_place() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "rename-in-place").await;

    for overwrite in ["T", "F"] {
        // A folder with members, then an empty folder, then a file.
        for (kind, source, destination, renamed) in [
            (
                "tree",
                "/webdav/caf%C3%A9/",
                "/webdav/cafe%CC%81/",
                "cafe\u{301}",
            ),
            ("empty", "/webdav/caf%C3%A9/", "/webdav/CAF%C3%89/", "CAFÉ"),
            (
                "file",
                "/webdav/caf%C3%A9.txt",
                "/webdav/cafe%CC%81.txt",
                "cafe\u{301}.txt",
            ),
        ] {
            match kind {
                "file" => assert_eq!(dav!(app, auth, "PUT", source, [], "body").0, 201),
                _ => {
                    assert_eq!(dav!(app, auth, "MKCOL", source).0, 201);
                    if kind == "tree" {
                        let member = format!("{source}member.txt");
                        assert_eq!(dav!(app, auth, "PUT", member.as_str(), [], "member").0, 201);
                    }
                }
            }
            let before = match kind {
                "file" => {
                    file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "café.txt")
                        .await
                        .unwrap()
                        .map(|file| file.id)
                }
                _ => root_folder_id(&state, user_id, "café").await,
            }
            .unwrap();
            // The file the rename carries (the file itself, or a member of the folder) gets one
            // share, one version besides its first, and one dead property.
            let carried = match kind {
                "file" => Some((before, source.to_owned(), destination.to_owned())),
                "tree" => Some((
                    file_repo::find_by_name_in_folder(
                        state.writer_db(),
                        user_id,
                        Some(before),
                        "member.txt",
                    )
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                    format!("{source}member.txt"),
                    format!("{destination}member.txt"),
                )),
                _ => None,
            };
            let mut extras = None;
            if let Some((file_id, path, _)) = &carried {
                let content = if kind == "file" { "body" } else { "member" };
                assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], content).0, 204);
                let (status, _, body) = dav!(
                    app,
                    auth,
                    "PROPPATCH",
                    path.as_str(),
                    [("Content-Type", "application/xml")],
                    PROPPATCH
                );
                assert_eq!(status, 207, "{body}");
                let versions: Vec<i64> =
                    revision_repo::find_by_file_id(state.writer_db(), *file_id)
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|revision| revision.id)
                        .collect();
                assert!(versions.len() >= 2, "{kind}: a second version");
                let share = aster_drive::services::share::create_share(
                    &state,
                    user_id,
                    aster_drive::services::share::ShareTarget::file(*file_id),
                    None,
                    None,
                    0,
                )
                .await
                .unwrap();
                extras = Some((versions, share.token));
            }
            let in_place = resolved_id(&state, user_id, destination).await == Some(before);

            let (status, _, body) = dav!(
                app,
                auth,
                "MOVE",
                source,
                [
                    ("Destination", destination.to_owned()),
                    ("Overwrite", overwrite.to_owned())
                ]
            );
            assert_eq!(status, 201, "{kind} with Overwrite {overwrite}: {body}");
            let after = match kind {
                "file" => {
                    file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, renamed)
                        .await
                        .unwrap()
                        .map(|file| (file.id, file.name))
                }
                _ => folder_repo::find_by_name_in_parent(state.writer_db(), user_id, None, renamed)
                    .await
                    .unwrap()
                    .map(|folder| (folder.id, folder.name)),
            }
            .expect("the new name is listed");
            if in_place {
                assert_eq!(
                    after,
                    (before, renamed.to_owned()),
                    "{kind}: the row and the spelling"
                );
            }
            if kind == "tree" {
                let member = format!("{destination}member.txt");
                let (status, _, body) = dav!(app, auth, "GET", member.as_str());
                assert_eq!((status, body.as_str()), (200, "member"));
            }
            if let (Some((file_id, _, moved)), Some((versions, share_token))) = (&carried, &extras)
            {
                aster_drive::services::share::get_share_info(&state, share_token)
                    .await
                    .unwrap_or_else(|error| panic!("{kind}: the share still resolves: {error}"));
                for version in versions {
                    assert!(
                        revision_repo::find_by_id_for_file(state.writer_db(), *file_id, *version)
                            .await
                            .unwrap()
                            .is_some(),
                        "{kind}: version {version} still resolves"
                    );
                }
                let (status, _, body) = dav!(
                    app,
                    auth,
                    "PROPFIND",
                    moved.as_str(),
                    [("Depth", "0"), ("Content-Type", "application/xml")],
                    r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:" xmlns:Z="urn:test"><D:prop><Z:note/></D:prop></D:propfind>"#
                );
                assert_eq!(status, 207);
                assert!(
                    body.contains("changed"),
                    "{kind}: the dead property: {body}"
                );
            }
            let _ = dav!(app, auth, "DELETE", destination);
        }
    }
}

/// Test 15, locks: a rename in place is never declined, so an unsatisfied lock is the answer;
/// with its token the rename commits and the lock, rooted at the old URL, is gone. Where the other
/// spelling is another name (personal folders on SQLite and PostgreSQL today, AsterDrive#857),
/// the MOVE is an ordinary one, and the locked member keeps the source where it is.
#[actix_web::test]
async fn a_rename_in_place_meets_the_locks_of_the_source_tree() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "rename-locked").await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/caf%C3%A9/m.txt", [], "m").0,
        201
    );
    let folder = root_folder_id(&state, user_id, "café").await.unwrap();
    let (_, token, _) = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/caf%C3%A9/m.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();
    let in_place = resolved_id(&state, user_id, "/webdav/cafe%CC%81/").await == Some(folder);

    let refused = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/caf%C3%A9/",
        [("Destination", "/webdav/cafe%CC%81/")]
    );
    if !in_place {
        assert_ne!(refused.0, 201, "{}", refused.2);
        let (status, _, body) = dav!(app, auth, "GET", "/webdav/caf%C3%A9/m.txt");
        assert_eq!((status, body.as_str()), (200, "m"));
        assert!(
            aster_drive::db::repository::lock_repo::find_by_token(state.writer_db(), &token)
                .await
                .unwrap()
                .is_some(),
            "the lock stays with the member it protects"
        );
        return;
    }
    assert_eq!(refused.0, 423);
    assert_eq!(root_folder_id(&state, user_id, "café").await, Some(folder));

    let renamed = dav!(
        app,
        auth,
        "MOVE",
        "/webdav/caf%C3%A9/",
        [
            ("Destination", "/webdav/cafe%CC%81/".to_owned()),
            ("If", format!("</webdav/caf%C3%A9/m.txt> (<{token}>)")),
        ]
    );
    assert_eq!(renamed.0, 201);
    assert_eq!(
        root_folder_id(&state, user_id, "cafe\u{301}").await,
        Some(folder)
    );
    assert!(
        aster_drive::db::repository::lock_repo::find_by_token(state.writer_db(), &token)
            .await
            .unwrap()
            .is_none(),
        "a lock does not move with its resource"
    );
}

/// Test 11, collections, and a destination inside the source under another spelling: 403 before
/// anything else, for MOVE and for a COPY with members. Only where the spelling resolves to the
/// source, as the WebDAV path resolver says: elsewhere it is another name (letter case on a
/// case-sensitive database; another Unicode normalization of a personal folder name on SQLite
/// and PostgreSQL today, AsterDrive#857), and the request creates that second folder or, below a
/// folder that does not exist, answers 409.
#[actix_web::test]
async fn a_collection_cannot_go_into_itself_under_any_spelling() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "into-itself").await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/").0, 201);
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/x/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/caf%C3%A9/x/f.txt", [], "f").0,
        201
    );
    let folder = root_folder_id(&state, user_id, "café").await.unwrap();

    // The source, the destination, and the other spelling of the folder the destination names.
    let cases = [
        // The destination is the folder that contains the source.
        (
            "/webdav/caf%C3%A9/x/",
            "/webdav/cafe%CC%81/",
            "/webdav/cafe%CC%81/",
        ),
        (
            "/webdav/caf%C3%A9/x/",
            "/webdav/CAF%C3%89/",
            "/webdav/CAF%C3%89/",
        ),
        // The destination lies inside the source.
        (
            "/webdav/caf%C3%A9/",
            "/webdav/cafe%CC%81/x/inner/",
            "/webdav/cafe%CC%81/",
        ),
        (
            "/webdav/caf%C3%A9/",
            "/webdav/CAF%C3%89/inner/",
            "/webdav/CAF%C3%89/",
        ),
    ];
    for method in ["MOVE", "COPY"] {
        for overwrite in ["T", "F"] {
            for (source, destination, spelling) in cases {
                let resolves = resolved_id(&state, user_id, spelling).await == Some(folder);
                let (status, _, body) = dav!(
                    app,
                    auth,
                    method,
                    source,
                    [
                        ("Destination", destination.to_owned()),
                        ("Overwrite", overwrite.to_owned()),
                        ("Depth", "infinity".to_owned()),
                    ]
                );
                if resolves {
                    assert_eq!(status, 403, "{method} {source} to {destination}: {body}");
                } else if destination == spelling {
                    // A second folder with the other spelling; undo the request.
                    assert_eq!(status, 201, "{method} {source} to {destination}: {body}");
                    let second = resolved_id(&state, user_id, spelling).await;
                    assert!(
                        second.is_some_and(|id| id != folder),
                        "{method} to {destination}"
                    );
                    if method == "MOVE" {
                        let back = dav!(
                            app,
                            auth,
                            "MOVE",
                            destination,
                            [("Destination", source.to_owned())]
                        );
                        assert_eq!(back.0, 201, "{}", back.2);
                    } else {
                        assert_eq!(dav!(app, auth, "DELETE", destination).0, 204);
                    }
                } else {
                    // Below a folder that does not exist.
                    assert_eq!(status, 409, "{method} {source} to {destination}: {body}");
                }
                let (status, _, body) = dav!(app, auth, "GET", "/webdav/caf%C3%A9/x/f.txt");
                assert_eq!(
                    (status, body.as_str()),
                    (200, "f"),
                    "{method} {source} to {destination}"
                );
                assert_eq!(root_folder_id(&state, user_id, "café").await, Some(folder));
            }
        }
    }
}

/// A `Depth: 0` COPY of a collection into itself copies the collection alone, which is valid.
#[actix_web::test]
async fn a_depth_zero_copy_into_the_source_creates_one_empty_collection() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "depth-zero").await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/dir/").0, 201);
    assert_eq!(dav!(app, auth, "PUT", "/webdav/dir/f.txt", [], "f").0, 201);
    let (status, _, body) = dav!(
        app,
        auth,
        "COPY",
        "/webdav/dir/",
        [("Destination", "/webdav/dir/sub/"), ("Depth", "0")]
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        dav!(app, auth, "PROPFIND", "/webdav/dir/sub/", [("Depth", "0")]).0,
        207
    );
    assert_eq!(dav!(app, auth, "GET", "/webdav/dir/sub/f.txt").0, 404);
}

/// Test 12: a member added to a collection while a node-by-node MOVE empties it had no step of its
/// own. The collection stays with it, and the 207 names it with 409. Expected to fail on the old
/// code, which deleted the whole tree in the last step.
#[actix_web::test]
async fn a_member_added_during_a_node_by_node_move_keeps_its_collection() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (_, auth) = personal(&state, "late-member").await;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/src/").0, 201);
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/src/f.txt", [], "f").0, 201);

    // A locked member declines the whole-tree attempt. It is unlocked before its own step.
    let token = dav!(
        *app,
        auth,
        "LOCK",
        "/webdav/src/f.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    )
    .1
    .unwrap();

    // The steps of MOVE /src/ to /dst/: PrepareCollection, MoveFile, then DeleteCollection.
    let scenario = Scenario::new();
    let before_step = scenario.arm("webdav_mutation.before_step").unwrap();
    let transfer = scenario.spawn_local("move", {
        let app = app.clone();
        let auth = auth.clone();
        async move {
            dav!(
                *app,
                auth,
                "MOVE",
                "/webdav/src/",
                [("Destination", "/webdav/dst/")]
            )
        }
    });
    let first = before_step.reached().await.unwrap();
    assert_eq!(
        dav!(
            *app,
            auth,
            "UNLOCK",
            "/webdav/src/f.txt",
            [("Lock-Token", format!("<{token}>"))]
        )
        .0,
        204
    );
    before_step.pass(1);
    first.release();
    let paused = before_step.reached().await.unwrap();
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/src/late.txt", [], "late").0,
        201
    );
    paused.release();
    let (status, _, body) = transfer.join().await.unwrap();
    assert_eq!(status, 207, "{body}");
    assert!(
        body.contains("/webdav/src/") && body.contains("409"),
        "{body}"
    );
    assert_eq!(dav!(*app, auth, "GET", "/webdav/src/late.txt").2, "late");
    assert_eq!(dav!(*app, auth, "GET", "/webdav/dst/f.txt").2, "f");
}

/// The twin of the test above without a reason to decline: one commit moves the collection, so no
/// step runs in which a member could be missed.
#[actix_web::test]
async fn an_unlocked_collection_moves_without_steps() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (_, auth) = personal(&state, "no-steps").await;
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/src/").0, 201);
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/src/f.txt", [], "f").0, 201);
    let scenario = Scenario::new();
    let before_step = scenario.arm("webdav_mutation.before_step").unwrap();
    let transfer = scenario.spawn_local("move", {
        let app = app.clone();
        let auth = auth.clone();
        async move {
            dav!(
                *app,
                auth,
                "MOVE",
                "/webdav/src/",
                [("Destination", "/webdav/dst/")]
            )
        }
    });
    let (status, _, body) = transfer.join().await.unwrap();
    assert_eq!(status, 201, "{body}");
    assert_eq!(before_step.hits(), 0);
    assert_eq!(dav!(*app, auth, "GET", "/webdav/dst/f.txt").2, "f");
}

/// Test 12, replacement: a member added to a destination collection that a file replaces keeps
/// the collection, and the file is not transferred.
#[actix_web::test]
async fn a_member_added_to_a_replaced_collection_keeps_it() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (_, auth) = personal(&state, "late-replaced").await;
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/file.txt", [], "file").0,
        201
    );
    assert_eq!(dav!(*app, auth, "MKCOL", "/webdav/dst/").0, 201);
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/dst/old.txt", [], "old").0,
        201
    );

    // The steps: DeleteFile of old.txt, DeleteCollection of /dst/, then MoveFile.
    let scenario = Scenario::new();
    let before_step = scenario.arm("webdav_mutation.before_step").unwrap();
    before_step.pass(1);
    let transfer = scenario.spawn_local("replace", {
        let app = app.clone();
        let auth = auth.clone();
        async move {
            dav!(
                *app,
                auth,
                "MOVE",
                "/webdav/file.txt",
                [("Destination", "/webdav/dst"), ("Overwrite", "T")]
            )
        }
    });
    let paused = before_step.reached().await.unwrap();
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/dst/late.txt", [], "late").0,
        201
    );
    paused.release();
    let (status, _, body) = transfer.join().await.unwrap();
    assert_eq!(status, 207, "{body}");
    assert!(body.contains("409"), "{body}");
    assert_eq!(dav!(*app, auth, "GET", "/webdav/dst/late.txt").2, "late");
    assert_eq!(dav!(*app, auth, "GET", "/webdav/file.txt").2, "file");
}
