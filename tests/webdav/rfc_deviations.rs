//! RFC 4918 / 3253 / 9110 deviations of the WebDAV adapter (#853).
//!
//! - Item 2 (RFC 3253 §1.7): COPY onto an existing file updates it in place, keeping its id
//!   and appending a revision instead of deleting and recreating it.
//! - Item 3 (RFC 4918 §11.3, §16): a 423 with `DAV:lock-token-submitted` names the lock root.
//! - Item 4 (RFC 4918 §10.6): COPY and MOVE authorize before evaluating `If` and `Overwrite`.

use crate::common;
use actix_web::test;
use aster_drive::db::repository::revision_repo;

/// COPY onto an existing file keeps the file's id and history: the copy becomes its next
/// revision (RFC 3253 §1.7: "an existing resource of the same type MUST NOT be deleted, but
/// updated").
#[actix_web::test]
async fn test_webdav_copy_onto_existing_file_updates_it_in_place() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    for (uri, body) in [
        ("/webdav/copy-inplace-source.txt", "source content"),
        ("/webdav/copy-inplace-target.txt", "old target content"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let target_before = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "copy-inplace-target.txt",
    )
    .await
    .expect("lookup")
    .expect("target file exists");
    let target_id = target_before.id;

    let req = test::TestRequest::with_uri("/webdav/copy-inplace-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-inplace-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 204,
        "COPY onto an existing file should answer 204, got {}",
        resp.status()
    );

    let target_after = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "copy-inplace-target.txt",
    )
    .await
    .expect("lookup")
    .expect("target file exists");
    assert_eq!(
        target_after.id, target_id,
        "COPY onto an existing file must keep its row and id (RFC 3253 §1.7)"
    );
    assert_eq!(target_after.size, "source content".len() as i64);

    let revisions = revision_repo::find_by_file_id(state.writer_db(), target_id)
        .await
        .expect("revision history lookup");
    assert!(
        revisions.iter().any(|r| r.reason == "copy"),
        "the copy should append a copy revision to the file's history: {revisions:?}"
    );
    assert!(
        revisions.iter().any(|r| r.reason == "create"),
        "the original creation revision should remain in the file's history"
    );
}

/// COPY onto an existing file still copies the source's dead properties and replaces the
/// destination's own (RFC 3253 §1.7: the destination gets "the content and dead properties"
/// of the source).
#[actix_web::test]
async fn test_webdav_copy_onto_existing_file_replaces_dead_properties() {
    let (app, _state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (uri, body) in [
        ("/webdav/copy-props-source.txt", "source"),
        ("/webdav/copy-props-target.txt", "old target"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }
    for (uri, value) in [
        ("/webdav/copy-props-source.txt", "from-source"),
        ("/webdav/copy-props-target.txt", "on-target"),
    ] {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:color>{value}</A:color>
    </D:prop>
  </D:set>
</D:propertyupdate>"#
        );
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 207);
    }

    let req = test::TestRequest::with_uri("/webdav/copy-props-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-props-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 204,
        "COPY should answer 204, got {}",
        resp.status()
    );

    let propfind = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:color />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/copy-props-target.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let xml = String::from_utf8_lossy(&test::read_body(resp).await).into_owned();
    assert!(
        xml.contains(">from-source<"),
        "the destination must get the source's dead properties: {xml}"
    );
    assert!(
        !xml.contains(">on-target<"),
        "the destination's own dead properties must be replaced: {xml}"
    );
}

/// COPY onto an existing file keeps its lock if the token was submitted: the lock root survives
/// the in-place update.
#[actix_web::test]
async fn test_webdav_copy_onto_locked_existing_file_keeps_its_lock() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    for (uri, body) in [
        ("/webdav/copy-locked-source.txt", "copy content"),
        ("/webdav/copy-locked-target.txt", "locked target"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }
    let target = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "copy-locked-target.txt",
    )
    .await
    .expect("lookup")
    .expect("target exists");

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/copy-locked-target.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK should return Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/copy-locked-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-target.txt"))
        .insert_header((
            "If",
            format!("</webdav/copy-locked-target.txt> (<{lock_token}>)"),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 204,
        "COPY with the destination lock token should answer 204, got {}",
        resp.status()
    );

    let target_after = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "copy-locked-target.txt",
    )
    .await
    .expect("lookup")
    .expect("target exists");
    assert_eq!(target_after.id, target.id);

    // The lock still protects the file: a later PUT without the token answers 423.
    let req = test::TestRequest::put()
        .uri("/webdav/copy-locked-target.txt")
        .insert_header(("Authorization", auth))
        .set_payload("blocked")
        .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        423,
        "the destination lock must survive the in-place COPY"
    );
}

/// A DELETE of a locked resource answers 423 with `DAV:lock-token-submitted` naming the lock
/// root (RFC 4918 §11.3, §16), never `/`.
#[actix_web::test]
async fn test_webdav_delete_locked_resource_names_the_lock_root() {
    let (app, _state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/delete-locked-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/delete-locked-target.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let req = test::TestRequest::delete()
        .uri("/webdav/delete-locked-target.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "DELETE of a locked file must answer 423"
    );
    let xml = String::from_utf8_lossy(&test::read_body(resp).await).into_owned();
    assert!(
        xml.contains("lock-token-submitted"),
        "the 423 must carry DAV:lock-token-submitted: {xml}"
    );
    assert!(
        xml.contains("/webdav/delete-locked-target.txt"),
        "the 423 must name the locked resource: {xml}"
    );
    assert!(
        !xml.contains("<D:href>/</D:href>") && !xml.contains("href=\"/\""),
        "the 423 must not name the mount root as the locked resource: {xml}"
    );
}

/// COPY and MOVE authorize before evaluating `If` and `Overwrite`: an unauthenticated or
/// unauthorized request is refused for authorization, not for a precondition
/// (RFC 4918 §10.6).
#[actix_web::test]
async fn test_webdav_copy_move_authorize_before_preconditions() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    for uri in [
        "/webdav/auth-before-source.txt",
        "/webdav/auth-before-target.txt",
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload("content")
            .to_request();
        assert!(matches!(
            test::call_service(&app, req).await.status().as_u16(),
            201 | 204
        ));
    }

    // Make the WebDAV account read-only through the product edit route: every mutating COPY/MOVE
    // is refused with 403 for the account-level ceiling, even when the request also has a failing
    // precondition (`If-Match`).
    let account = aster_drive::db::repository::webdav_account_repo::find_all_by_user(
        state.writer_db(),
        user.id,
    )
    .await
    .expect("account lookup")
    .into_iter()
    .next()
    .expect("webdav account exists");
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{}", account.id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "the WebDAV account should become read-only"
    );

    for method in ["COPY", "MOVE"] {
        let req = test::TestRequest::with_uri("/webdav/auth-before-source.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", "/webdav/auth-before-target.txt"))
            .insert_header(("If-Match", "\"definitely-wrong\""))
            .insert_header(("Overwrite", "F"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "{method} with a read-only account must be refused by authorization (403) before \
             its preconditions (412), got {}",
            resp.status()
        );
    }
}

/// A MOVE that only changes the case or Unicode form of a name is an in-place rename: the
/// file keeps its id (RFC 4918 §9.9.4; AsterCommunity/AsterDrive#856).
#[actix_web::test]
async fn test_webdav_move_case_only_renames_file_in_place() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    let req = test::TestRequest::put()
        .uri("/webdav/case-rename.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("case content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);
    let original = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "case-rename.txt",
    )
    .await
    .expect("lookup")
    .expect("file exists");

    for (overwrite, expected_status) in
        [(Some("T"), 201_u16), (Some("F"), 201_u16), (None, 201_u16)]
    {
        // Recreate the lowercase file for each row.
        let req = test::TestRequest::put()
            .uri("/webdav/case-rename.txt")
            .insert_header(("Authorization", auth.clone()))
            .set_payload("case content")
            .to_request();
        assert!(matches!(
            test::call_service(&app, req).await.status().as_u16(),
            201 | 204
        ));
        let source_id = aster_drive::db::repository::file_repo::find_by_name_in_folder(
            state.writer_db(),
            user.id,
            None,
            "case-rename.txt",
        )
        .await
        .expect("lookup")
        .expect("file exists")
        .id;

        let mut request = test::TestRequest::with_uri("/webdav/case-rename.txt")
            .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", "/webdav/CASE-RENAME.txt"));
        if let Some(overwrite) = overwrite {
            request = request.insert_header(("Overwrite", overwrite));
        }
        let resp = test::call_service(&app, request.to_request()).await;
        assert_eq!(
            resp.status().as_u16(),
            expected_status,
            "case-only MOVE with Overwrite={overwrite:?} should answer {expected_status}"
        );

        let renamed = aster_drive::db::repository::file_repo::find_by_name_in_folder(
            state.writer_db(),
            user.id,
            None,
            "CASE-RENAME.txt",
        )
        .await
        .expect("lookup")
        .expect("renamed file exists");
        assert_eq!(
            renamed.id, source_id,
            "a case-only rename must keep the file id (Overwrite={overwrite:?})"
        );
        let old = aster_drive::db::repository::file_repo::find_by_name_in_folder(
            state.writer_db(),
            user.id,
            None,
            "case-rename.txt",
        )
        .await
        .expect("lookup");
        assert!(
            old.is_none() || old.as_ref().map(|f| f.id) == Some(source_id),
            "the old spelling must not remain as a second file (Overwrite={overwrite:?})"
        );

        // Reset the name to the lowercase spelling for the next row.
        let resp = test::call_service(
            &app,
            test::TestRequest::with_uri("/webdav/CASE-RENAME.txt")
                .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
                .insert_header(("Authorization", auth.clone()))
                .insert_header(("Destination", "/webdav/case-rename.txt"))
                .to_request(),
        )
        .await;
        assert!(
            resp.status() == 201 || resp.status() == 204,
            "reset rename should succeed, got {}",
            resp.status()
        );
        let _ = original.id;
    }
}

/// A MOVE that only changes the Unicode form of a name (NFC to NFD) is an in-place rename: the
/// file keeps its id (#856). The lookup falls back to an NFC comparison, so the destination
/// resolves to the source entity.
#[actix_web::test]
async fn test_webdav_move_unicode_form_only_renames_file_in_place() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    // "café" as NFC (U+00E9) and as NFD (e + U+0301). HTTP request targets carry the
    // percent-encoded UTF-8 forms the WebDAV client sends.
    let nfc = "/webdav/caf%C3%A9-form.txt";
    let nfd = "/webdav/cafe%CC%81-form.txt";

    let req = test::TestRequest::put()
        .uri(nfc)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("unicode content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);
    let source = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "caf\u{00e9}-form.txt",
    )
    .await
    .expect("lookup")
    .expect("file exists");

    for overwrite in ["T", "F"] {
        let request = test::TestRequest::with_uri(nfc)
            .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", nfd))
            .insert_header(("Overwrite", overwrite));
        let resp = test::call_service(&app, request.to_request()).await;
        assert_eq!(
            resp.status().as_u16(),
            201,
            "unicode-form-only MOVE with Overwrite={overwrite} should answer 201, got {}",
            resp.status()
        );
        let renamed = aster_drive::db::repository::file_repo::find_by_name_in_folder(
            state.writer_db(),
            user.id,
            None,
            "cafe\u{0301}-form.txt",
        )
        .await
        .expect("lookup")
        .expect("renamed file exists");
        assert_eq!(
            renamed.id, source.id,
            "a unicode-form-only rename must keep the file id"
        );

        // Move back to NFC for the next row.
        let back = test::TestRequest::with_uri(nfd)
            .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", nfc));
        assert!(matches!(
            test::call_service(&app, back.to_request())
                .await
                .status()
                .as_u16(),
            201 | 204
        ));
    }
}

/// A MOVE or COPY to the exact same path is forbidden (RFC 4918 §9.9.4); a COPY onto itself
/// must not delete the source (#856).
#[actix_web::test]
async fn test_webdav_same_path_copy_move_is_forbidden() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    let req = test::TestRequest::put()
        .uri("/webdav/same-path.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("same path content")
        .to_request();
    assert!(matches!(
        test::call_service(&app, req).await.status().as_u16(),
        201 | 204
    ));
    let original = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "same-path.txt",
    )
    .await
    .expect("lookup")
    .expect("file exists");

    for method in ["COPY", "MOVE"] {
        let req = test::TestRequest::with_uri("/webdav/same-path.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", "/webdav/same-path.txt"))
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            403,
            "{method} to the same path must be 403"
        );
    }

    // The COPY onto itself left the source intact (not deleted).
    let still = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "same-path.txt",
    )
    .await
    .expect("lookup")
    .expect("file still exists");
    assert_eq!(still.id, original.id);
}
