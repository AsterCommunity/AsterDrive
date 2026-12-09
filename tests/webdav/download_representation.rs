//! GET answers with the headers and the bytes of one version, even when that version goes away
//! between the plan and the open.

use crate::common;
use crate::lock_support::{TeamPrincipals, team_principals};

use aster_drive::db::repository::file_repo;
use aster_forge_db::interleave::Scenario;
use std::rc::Rc;

/// Expected to fail on the old code, which answered 404 when the planned bytes were gone.
#[actix_web::test]
async fn a_download_whose_version_disappears_is_planned_again_for_the_current_one() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals { alice, team_id, .. } = team_principals(&state).await;
    assert_eq!(dav!(*app, alice, "PUT", "/webdav/f.txt", [], "two").0, 201);
    let planned = file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, None, "f.txt")
        .await
        .unwrap()
        .unwrap();
    let planned_blob = file_repo::find_blob_by_id(state.writer_db(), planned.blob_id)
        .await
        .unwrap();

    let scenario = Scenario::new();
    let before_open = scenario.arm("webdav_download.before_open").unwrap();
    let download = scenario.spawn_local("download", {
        let app = app.clone();
        let alice = alice.clone();
        async move {
            let request = actix_web::test::TestRequest::get()
                .uri("/webdav/f.txt")
                .insert_header(("Authorization", alice))
                .to_request();
            let response = actix_web::test::call_service(&*app, request).await;
            let status = response.status().as_u16();
            let etag = response
                .headers()
                .get("ETag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = actix_web::test::read_body(response).await;
            (status, etag, String::from_utf8_lossy(&body).into_owned())
        }
    });
    let paused = before_open.reached().await.unwrap();
    // A new version replaces the planned one, whose bytes are then removed.
    before_open.pass(1);
    assert_eq!(
        dav!(*app, alice, "PUT", "/webdav/f.txt", [], "three").0,
        204
    );
    let policy = state
        .policy_snapshot
        .get_policy(planned_blob.policy_id)
        .unwrap();
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    driver
        .delete(planned_blob.storage_path_for_connector().unwrap())
        .await
        .unwrap();
    paused.release();

    let (status, etag, body) = download.join().await.unwrap();
    assert_eq!((status, body.as_str()), (200, "three"));
    let (_, _, current) = dav!(*app, alice, "PROPFIND", "/webdav/f.txt", [("Depth", "0")]);
    let etag = etag.expect("a 200 carries the entity tag of what it sent");
    assert!(current.contains(etag.trim_matches('"')), "{current}");
}

/// The `If` header is evaluated again for the version that replaced the planned one. A condition
/// that names the planned version's entity tag answers 412 rather than serve the new version; a
/// condition every version meets serves it. Without the replacement both download.
#[actix_web::test]
async fn an_if_condition_is_evaluated_again_for_the_replacing_version() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = Rc::new(app);
    let TeamPrincipals { alice, team_id, .. } = team_principals(&state).await;

    for names_the_planned_version in [true, false] {
        let created = dav!(*app, alice, "PUT", "/webdav/f.txt", [], "two").0;
        assert!(created == 201 || created == 204, "{created}");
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
        let condition = if names_the_planned_version {
            format!("([{etag}])")
        } else {
            "(Not <urn:uuid:00000000-0000-0000-0000-000000000000>)".to_owned()
        };
        let (status, _, body) = dav!(
            *app,
            alice,
            "GET",
            "/webdav/f.txt",
            [("If", condition.clone())]
        );
        assert_eq!((status, body.as_str()), (200, "two"), "{condition}");

        let planned =
            file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, None, "f.txt")
                .await
                .unwrap()
                .unwrap();
        let planned_blob = file_repo::find_blob_by_id(state.writer_db(), planned.blob_id)
            .await
            .unwrap();
        let scenario = Scenario::new();
        let before_open = scenario.arm("webdav_download.before_open").unwrap();
        let download = scenario.spawn_local("download", {
            let app = app.clone();
            let alice = alice.clone();
            let condition = condition.clone();
            async move { dav!(*app, alice, "GET", "/webdav/f.txt", [("If", condition)]) }
        });
        let paused = before_open.reached().await.unwrap();
        before_open.pass(1);
        assert_eq!(
            dav!(*app, alice, "PUT", "/webdav/f.txt", [], "three").0,
            204
        );
        let policy = state
            .policy_snapshot
            .get_policy(planned_blob.policy_id)
            .unwrap();
        let driver = state.driver_registry.get_driver(&policy).unwrap();
        driver
            .delete(planned_blob.storage_path_for_connector().unwrap())
            .await
            .unwrap();
        paused.release();

        let (status, _, body) = download.join().await.unwrap();
        if names_the_planned_version {
            assert_eq!(status, 412, "{condition}: {body}");
            assert!(!body.contains("three"), "{body}");
        } else {
            assert_eq!((status, body.as_str()), (200, "three"), "{condition}");
        }
    }
}
