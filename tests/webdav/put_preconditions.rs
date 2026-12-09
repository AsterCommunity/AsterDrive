//! A conditional PUT whose target appears or disappears after its headers were evaluated answers
//! 412 and writes nothing (RFC 9110 §13.1.1, §13.1.2), wherever the change falls in the request.

use crate::common;
use crate::lock_support::{TeamPrincipals, team_principals};

use aster_forge_db::interleave::Scenario;
use std::rc::Rc;

/// The target changes before the write is opened, or after the body was received.
const POINTS: [&str; 2] = ["webdav_put.before_open", "webdav_put.before_finish"];

/// Expected to fail on the old code: a target deleted before the open was created again for an
/// entity tag, and one deleted later answered 500.
#[actix_web::test]
async fn an_if_match_put_whose_file_is_deleted_meanwhile_creates_nothing() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals { alice, .. } = team_principals(&state).await;

    for point in POINTS {
        for any in [true, false] {
            assert_eq!(dav!(*app, alice, "PUT", "/webdav/f.txt", [], "one").0, 201);
            let request = actix_web::test::TestRequest::get()
                .uri("/webdav/f.txt")
                .insert_header(("Authorization", alice.clone()))
                .to_request();
            let response = actix_web::test::call_service(&*app, request).await;
            let etag = response
                .headers()
                .get("ETag")
                .and_then(|value| value.to_str().ok())
                .expect("a file has an entity tag")
                .to_owned();
            let if_match = if any { "*".to_owned() } else { etag };

            let scenario = Scenario::new();
            let changed_at = scenario.arm(point).unwrap();
            let put = scenario.spawn_local("put", {
                let app = app.clone();
                let alice = alice.clone();
                let if_match = if_match.clone();
                async move {
                    dav!(
                        *app,
                        alice,
                        "PUT",
                        "/webdav/f.txt",
                        [("If-Match", if_match)],
                        "two"
                    )
                }
            });
            let paused = changed_at.reached().await.unwrap();
            assert_eq!(dav!(*app, alice, "DELETE", "/webdav/f.txt").0, 204);
            paused.release();

            let (status, _, body) = put.join().await.unwrap();
            assert_eq!(status, 412, "If-Match {if_match} at {point}: {body}");
            assert_eq!(
                dav!(*app, alice, "GET", "/webdav/f.txt").0,
                404,
                "If-Match {if_match} at {point} must not create the file again"
            );
        }
    }
}

/// Expected to fail on the old code, which answered 409 or 500.
#[actix_web::test]
async fn an_if_none_match_put_whose_target_is_created_meanwhile_replaces_nothing() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals { alice, .. } = team_principals(&state).await;

    for point in POINTS {
        let scenario = Scenario::new();
        let changed_at = scenario.arm(point).unwrap();
        let put = scenario.spawn_local("put", {
            let app = app.clone();
            let alice = alice.clone();
            async move {
                dav!(
                    *app,
                    alice,
                    "PUT",
                    "/webdav/f.txt",
                    [("If-None-Match", "*")],
                    "late"
                )
            }
        });
        let paused = changed_at.reached().await.unwrap();
        assert_eq!(
            dav!(*app, alice, "PUT", "/webdav/f.txt", [], "first").0,
            201
        );
        paused.release();

        let (status, _, body) = put.join().await.unwrap();
        assert_eq!(status, 412, "at {point}: {body}");
        assert_eq!(dav!(*app, alice, "GET", "/webdav/f.txt").2, "first");
        assert_eq!(dav!(*app, alice, "DELETE", "/webdav/f.txt").0, 204);
    }
}
