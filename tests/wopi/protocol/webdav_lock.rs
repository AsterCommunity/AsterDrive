//! A WOPI lock seen from WebDAV: the lock has no WebDAV creator, so its token is listed but cannot
//! be used, even by the user who holds the WOPI session (test 5 of the lock section of the
//! adaptation design, WOPI half; the product lock half is in the WebDAV tests).

use base64::Engine;

use super::*;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

/// A WebDAV account of `user_id` on its personal workspace, as a `Basic` authorization value.
async fn webdav_account(db: &DatabaseConnection, user_id: i64) -> String {
    let now = SystemClock.now();
    let username = format!("dav-{}", uuid::Uuid::new_v4().simple());
    let password = format!("TEST_PASSWORD_{}", uuid::Uuid::new_v4().simple());
    aster_drive_model::entities::webdav_account::ActiveModel {
        user_id: Set(user_id),
        team_id: Set(None),
        username: Set(username.clone()),
        password_hash: Set(aster_forge_crypto::hash_password(&password).unwrap()),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    )
}

/// Sends one WebDAV request and returns its status and body.
macro_rules! dav {
    ($app:expr, $auth:expr, $method:literal, $path:expr, [$(($name:expr, $value:expr)),* $(,)?], $body:expr) => {{
        let req = test::TestRequest::with_uri($path)
            .method(actix_web::http::Method::from_bytes($method.as_bytes()).unwrap())
            .insert_header(("Authorization", $auth.clone()))
            $(.insert_header(($name, $value)))*
            .set_payload($body)
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status().as_u16();
        let body = test::read_body(resp).await;
        (status, String::from_utf8_lossy(&body).into_owned())
    }};
}

const LOCKDISCOVERY: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:"><D:prop><D:lockdiscovery/></D:prop></D:propfind>"#;

#[actix_web::test]
async fn a_wopi_lock_token_cannot_be_used_over_webdav() {
    let (app, state) = setup_with_webdav!(with_state);
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();

    let (user_id, access_cookie) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopidavholder",
        "wopidavholder@example.com",
        "password123"
    );
    let file_id = upload_test_file_named!(app, access_cookie, "held.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "held-by-wopi"))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    // The WOPI session's own user, over WebDAV.
    let auth = webdav_account(&db, user_id).await;
    let locks = lock_repo::find_all_by_entity(&db, EntityType::File, file_id)
        .await
        .unwrap();
    assert_eq!(locks.len(), 1, "the WOPI lock");
    let token = locks[0].token.clone();
    let submitted = format!("(<{token}>)");
    let path = "/webdav/held.docx";

    let (status, listing) = dav!(
        app,
        auth,
        "PROPFIND",
        path,
        [("Depth", "0"), ("Content-Type", "application/xml")],
        LOCKDISCOVERY
    );
    assert_eq!(status, 207);
    assert!(listing.contains(&token), "{listing}");

    let (status, _) = dav!(app, auth, "PUT", path, [("If", submitted.clone())], "x");
    assert_eq!(status, 423, "PUT with the WOPI lock's token");
    let (status, _) = dav!(
        app,
        auth,
        "LOCK",
        path,
        [("If", submitted.clone()), ("Timeout", "Second-600")],
        ""
    );
    assert_eq!(status, 403, "refresh of the WOPI lock");
    let (status, _) = dav!(
        app,
        auth,
        "UNLOCK",
        path,
        [("Lock-Token", format!("<{token}>"))],
        ""
    );
    assert_eq!(status, 403, "UNLOCK of the WOPI lock");
    let (status, _) = dav!(
        app,
        auth,
        "LOCK",
        path,
        [("Depth", "0"), ("Content-Type", "application/xml")],
        r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>test</D:owner>
</D:lockinfo>"#
    );
    assert_eq!(status, 423, "a new LOCK over the WOPI lock");

    let (status, listing) = dav!(
        app,
        auth,
        "PROPFIND",
        path,
        [("Depth", "0"), ("Content-Type", "application/xml")],
        LOCKDISCOVERY
    );
    assert_eq!(status, 207);
    assert!(listing.contains(&token), "{listing}");
}
