//! What a COPY or MOVE step decides in its transaction: a destination that is or contains the
//! source (403), a destination that appeared under `Overwrite: F` (412), and planned replacements
//! of collections.

use crate::common;
use crate::lock_support::{personal, resolved_id};

use aster_drive::db::repository::{file_repo, folder_repo};
use aster_forge_db::interleave::Scenario;
use std::rc::Rc;

/// A planned replacement still works: the executor deletes the destination collection's members
/// in steps of their own, then the collection, then transfers.
#[actix_web::test]
async fn overwrite_replaces_an_existing_collection_with_a_file_or_a_collection() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "replace-planned").await;
    for (method, source_is_collection) in [
        ("COPY", false),
        ("MOVE", false),
        ("COPY", true),
        ("MOVE", true),
    ] {
        let source = if source_is_collection {
            "/webdav/src/"
        } else {
            "/webdav/src.txt"
        };
        let destination = if source_is_collection {
            "/webdav/dst/"
        } else {
            "/webdav/dst"
        };
        if source_is_collection {
            assert_eq!(dav!(app, auth, "MKCOL", "/webdav/src/").0, 201);
            assert_eq!(
                dav!(app, auth, "PUT", "/webdav/src/new.txt", [], "new").0,
                201
            );
        } else {
            assert_eq!(dav!(app, auth, "PUT", "/webdav/src.txt", [], "new").0, 201);
        }
        assert_eq!(dav!(app, auth, "MKCOL", "/webdav/dst/").0, 201);
        assert_eq!(dav!(app, auth, "MKCOL", "/webdav/dst/nested/").0, 201);
        assert_eq!(
            dav!(app, auth, "PUT", "/webdav/dst/nested/old.txt", [], "old").0,
            201
        );

        let (status, _, body) = dav!(
            app,
            auth,
            method,
            source,
            [
                ("Destination", destination.to_owned()),
                ("Overwrite", "T".to_owned())
            ]
        );
        assert_eq!(status, 204, "{method} {source}: {body}");
        assert_eq!(dav!(app, auth, "GET", "/webdav/dst/nested/old.txt").0, 404);
        let replaced = if source_is_collection {
            "/webdav/dst/new.txt"
        } else {
            "/webdav/dst"
        };
        let (status, _, body) = dav!(app, auth, "GET", replaced);
        assert_eq!((status, body.as_str()), (200, "new"), "{method} {source}");
        let source_left = dav!(app, auth, "PROPFIND", source, [("Depth", "0")]).0;
        assert_eq!(source_left, if method == "MOVE" { 404 } else { 207 });

        for path in ["/webdav/dst", "/webdav/src.txt", "/webdav/src/"] {
            let _ = dav!(app, auth, "DELETE", path);
        }
    }
}

/// Test 10. `Overwrite: F` is checked again when the step writes. Expected to fail on the old
/// code, which checked it only before planning.
#[actix_web::test]
async fn overwrite_f_loses_to_a_destination_created_after_planning() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let (_, auth) = personal(&state, "overwrite-race").await;
    assert_eq!(
        dav!(*app, auth, "PUT", "/webdav/source.txt", [], "source").0,
        201
    );

    for method in ["COPY", "MOVE"] {
        let scenario = Scenario::new();
        let before_step = scenario.arm("webdav_mutation.before_step").unwrap();
        let transfer = scenario.spawn_local("transfer", {
            let app = app.clone();
            let auth = auth.clone();
            async move {
                dav!(
                    *app,
                    auth,
                    method,
                    "/webdav/source.txt",
                    [("Destination", "/webdav/raced.txt"), ("Overwrite", "F")]
                )
                .0
            }
        });
        let paused = before_step.reached().await.unwrap();
        assert_eq!(
            dav!(*app, auth, "PUT", "/webdav/raced.txt", [], "raced").0,
            201
        );
        paused.release();
        let status = transfer.join().await.unwrap();
        assert_eq!(status, 412, "{method}");
        let (_, _, body) = dav!(*app, auth, "GET", "/webdav/raced.txt");
        assert_eq!(
            body, "raced",
            "{method} must leave the destination unchanged"
        );
        let (_, _, body) = dav!(*app, auth, "GET", "/webdav/source.txt");
        assert_eq!(body, "source");
        assert_eq!(dav!(*app, auth, "DELETE", "/webdav/raced.txt").0, 204);
    }
}

/// Test 11, files. A destination spelled differently from the folder that contains the source
/// still resolves to it, and replacing it would delete the source: 403 and nothing changes. A
/// spelling that does not resolve to the folder is an ordinary destination, and the request
/// creates it. Whether a spelling resolves is asked of the WebDAV path resolver: on SQLite and
/// PostgreSQL another Unicode normalization of a personal folder name is another name today.
/// AsterDrive#857 makes every spelling resolve alike on every database.
#[actix_web::test]
async fn a_file_cannot_replace_the_folder_that_contains_it_under_any_spelling() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "contains-source").await;
    // "é" composed; the NFD request spelling is "e" followed by a combining acute accent.
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/caf%C3%A9/x", [], "x").0,
        201
    );
    let folder = folder_repo::find_by_name_in_parent(state.writer_db(), user_id, None, "café")
        .await
        .unwrap()
        .unwrap();

    for method in ["COPY", "MOVE"] {
        for overwrite in ["T", "F"] {
            for destination in [
                "/webdav/caf%C3%A9/",
                "/webdav/cafe%CC%81/",
                "/webdav/CAF%C3%89/",
            ] {
                let resolves = resolved_id(&state, user_id, destination).await == Some(folder.id);
                let (status, _, _) = dav!(
                    app,
                    auth,
                    method,
                    "/webdav/caf%C3%A9/x",
                    [
                        ("Destination", destination.to_owned()),
                        ("Overwrite", overwrite.to_owned())
                    ]
                );
                if resolves {
                    assert_eq!(
                        status, 403,
                        "{method} to {destination} with Overwrite {overwrite}"
                    );
                } else {
                    assert_eq!(
                        status, 201,
                        "{method} to {destination} with Overwrite {overwrite}"
                    );
                }
                let (status_x, _, body) = dav!(app, auth, "GET", "/webdav/caf%C3%A9/x");
                if resolves || method == "COPY" {
                    assert_eq!(
                        (status_x, body.as_str()),
                        (200, "x"),
                        "{method} to {destination}"
                    );
                } else if status_x == 404 {
                    // The spelling named another resource: the file moved there; put it back.
                    let moved = destination.trim_end_matches('/');
                    let back = dav!(
                        app,
                        auth,
                        "MOVE",
                        moved,
                        [("Destination", "/webdav/caf%C3%A9/x")]
                    );
                    assert_eq!(back.0, 201);
                }
                if !resolves && method == "COPY" {
                    let _ = dav!(app, auth, "DELETE", destination.trim_end_matches('/'));
                }
                assert!(
                    folder_repo::find_by_id(state.writer_db(), folder.id)
                        .await
                        .unwrap()
                        .deleted_at
                        .is_none()
                );
            }
        }
    }
}

/// `Overwrite: F` to another spelling of the folder that contains the source: 403, as for the
/// composed spelling, not the 412 an unrelated existing destination gets. It runs only where the
/// other spelling resolves to that folder (MySQL today, AsterDrive#857).
#[actix_web::test]
async fn overwrite_f_to_another_spelling_of_the_containing_folder_is_refused() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "contains-f").await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/").0, 201);
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/caf%C3%A9/x/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/caf%C3%A9/x/f.txt", [], "f").0,
        201
    );
    let folder = resolved_id(&state, user_id, "/webdav/caf%C3%A9/").await;
    if resolved_id(&state, user_id, "/webdav/cafe%CC%81/").await != folder {
        return;
    }
    for (method, source) in [
        ("COPY", "/webdav/caf%C3%A9/x/f.txt"),
        ("MOVE", "/webdav/caf%C3%A9/x/f.txt"),
        ("COPY", "/webdav/caf%C3%A9/x/"),
        ("MOVE", "/webdav/caf%C3%A9/x/"),
    ] {
        for destination in ["/webdav/caf%C3%A9/", "/webdav/cafe%CC%81/"] {
            let (status, _, body) = dav!(
                app,
                auth,
                method,
                source,
                [
                    ("Destination", destination.to_owned()),
                    ("Overwrite", "F".to_owned()),
                    ("Depth", "infinity".to_owned()),
                ]
            );
            assert_eq!(status, 403, "{method} {source} to {destination}: {body}");
        }
    }
    let (status, _, body) = dav!(app, auth, "GET", "/webdav/caf%C3%A9/x/f.txt");
    assert_eq!((status, body.as_str()), (200, "f"));
}

/// COPY onto the source itself under another spelling copies a resource onto itself: 403, and the
/// file stays, its row included.
#[actix_web::test]
async fn copy_onto_the_source_under_another_spelling_is_refused() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "copy-onto-self").await;
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/caf%C3%A9.txt", [], "body").0,
        201
    );
    let file = file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "café.txt")
        .await
        .unwrap()
        .unwrap();

    for destination in ["/webdav/cafe%CC%81.txt", "/webdav/CAF%C3%89.txt"] {
        let resolves_to_source = file_repo::find_by_name_in_folder(
            state.writer_db(),
            user_id,
            None,
            &percent_decoded_name(destination),
        )
        .await
        .unwrap()
        .is_some_and(|found| found.id == file.id);
        let (status, _, _) = dav!(
            app,
            auth,
            "COPY",
            "/webdav/caf%C3%A9.txt",
            [
                ("Destination", destination.to_owned()),
                ("Overwrite", "T".to_owned())
            ]
        );
        if resolves_to_source {
            assert_eq!(status, 403, "COPY to {destination}");
        } else {
            let _ = dav!(app, auth, "DELETE", destination);
        }
        let current = file_repo::find_by_id(state.writer_db(), file.id)
            .await
            .unwrap();
        assert!(
            current.deleted_at.is_none(),
            "COPY to {destination} must keep the source"
        );
        let (status, _, body) = dav!(app, auth, "GET", "/webdav/caf%C3%A9.txt");
        assert_eq!((status, body.as_str()), (200, "body"));
    }
}

fn percent_decoded_name(path: &str) -> String {
    let segment = path.trim_start_matches("/webdav/").trim_end_matches('/');
    percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .unwrap()
        .into_owned()
}
