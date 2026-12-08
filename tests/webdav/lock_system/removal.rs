//! UNLOCK and refresh over HTTP: a refresh must name the lock in `If` and target what it covers.

use crate::common;
use crate::lock_support::{EXCLUSIVE, account};

use aster_drive::db::repository::lock_repo;

#[actix_web::test]
async fn a_refresh_renews_a_lock_on_what_it_covers_and_nowhere_else() {
    let (app, state) = setup_with_webdav!(with_state);
    let user = common::create_test_account(
        &state,
        "lock-refresh",
        "lock-refresh@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let auth = account(&state, user.id, None, None).await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/projects/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/projects/note.txt", [], "n").0,
        201
    );
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/unrelated.txt", [], "u").0,
        201
    );
    let (status, token, _) = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/projects/",
        [
            ("Depth", "infinity"),
            ("Content-Type", "application/xml"),
            ("Timeout", "Second-120")
        ],
        EXCLUSIVE
    );
    assert_eq!(status, 200);
    let token = token.unwrap();
    let before = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap()
        .unwrap()
        .timeout_at
        .unwrap();

    let (status, _, body) = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/projects/note.txt",
        [
            ("If", format!("(<{token}>)")),
            ("Timeout", "Second-30".to_owned())
        ]
    );
    assert_eq!(
        status, 200,
        "a deep lock is refreshed through a member: {body}"
    );
    assert!(body.contains("Second-30"), "{body}");
    let after = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap()
        .unwrap()
        .timeout_at
        .unwrap();
    assert!(after < before, "the new timeout replaces the old one");

    let unrelated = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/unrelated.txt",
        [
            ("If", format!("(<{token}>)")),
            ("Timeout", "Second-30".to_owned())
        ]
    );
    assert_eq!(unrelated.0, 412);

    let unlock = dav!(
        app,
        auth,
        "UNLOCK",
        "/webdav/projects/",
        [("Lock-Token", format!("<{token}>"))]
    );
    assert_eq!(unlock.0, 204);
    assert!(
        lock_repo::find_by_token(state.writer_db(), &token)
            .await
            .unwrap()
            .is_none()
    );
}

#[actix_web::test]
async fn an_encoded_request_path_refreshes_and_removes_the_same_lock() {
    let (app, state) = setup_with_webdav!(with_state);
    let user = common::create_test_account(
        &state,
        "lock-encoded",
        "lock-encoded@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let auth = account(&state, user.id, None, None).await;
    let folder = "/webdav/%E7%9B%AE%E5%BD%95%20%E7%A9%BA%E9%97%B4/";
    assert_eq!(dav!(app, auth, "MKCOL", folder).0, 201);
    let (_, token, _) = dav!(
        app,
        auth,
        "LOCK",
        folder,
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();
    let refresh = dav!(
        app,
        auth,
        "LOCK",
        folder,
        [
            ("If", format!("(<{token}>)")),
            ("Timeout", "Second-30".to_owned())
        ]
    );
    assert_eq!(refresh.0, 200);
    assert_eq!(
        dav!(
            app,
            auth,
            "UNLOCK",
            folder,
            [("Lock-Token", format!("<{token}>"))]
        )
        .0,
        204
    );
    assert!(
        lock_repo::find_by_token(state.writer_db(), &token)
            .await
            .unwrap()
            .is_none()
    );
}
