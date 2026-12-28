//! WebDAV dead-property names that the REST API and PROPFIND accept (#863).

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::common;
use actix_web::test;
use aster_drive::db::repository::{file_repo, folder_repo, property_repo};
use aster_drive_model::types::EntityType;
use aster_forge_xml::BorrowedDocument;

fn parse_xml(xml: &str) -> BorrowedDocument<'_> {
    BorrowedDocument::parse(xml.as_bytes()).expect("WebDAV XML should parse")
}

/// A stored property whose local name or namespace is not valid XML must not break PROPFIND
/// (RFC 4918 §9.1): Forge leaves it out and logs a warning (#863).
#[actix_web::test]
async fn test_webdav_propfind_skips_xml_invalid_stored_property_names() {
    use aster_drive::services::auth::local;

    let (app, state) = setup_with_webdav!(with_state);

    let (token, _) = register_and_login!(app);
    let (claims, _) = local::authenticate_access_token(&state, &token)
        .await
        .expect("access token should verify");
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/xml-names.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("xml names")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let file =
        file_repo::find_by_name_in_folder(state.writer_db(), claims.user_id, None, "xml-names.txt")
            .await
            .expect("file lookup should succeed")
            .expect("uploaded file should exist");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:invalid",
        "my prop",
        Some("<bad/>"),
    )
    .await
    .expect("invalid stored property should be writable through the repo");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:valid",
        "good",
        Some("ok"),
    )
    .await
    .expect("valid stored property should be writable");

    for body in [
        r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#,
        r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#,
    ] {
        let req = test::TestRequest::with_uri("/webdav/xml-names.txt")
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        parse_xml(&xml);
        assert!(
            xml.contains("good"),
            "valid dead property should still be listed: {xml}"
        );
        assert!(
            !xml.contains("my prop"),
            "invalid stored property name should be left out: {xml}"
        );
    }
}

/// The parent listing of a file with an XML-invalid stored property must still render (#863).
#[actix_web::test]
async fn test_webdav_propfind_parent_lists_xml_invalid_property_child() {
    use aster_drive::services::auth::local;

    let (app, state) = setup_with_webdav!(with_state);

    let (token, _) = register_and_login!(app);
    let (claims, _) = local::authenticate_access_token(&state, &token)
        .await
        .expect("access token should verify");
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .uri("/webdav/xml-names-child/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/xml-names-child/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("xml names")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let folder = folder_repo::find_by_name_in_parent(
        state.writer_db(),
        claims.user_id,
        None,
        "xml-names-child",
    )
    .await
    .expect("folder lookup should succeed")
    .expect("created folder should exist");
    let file = file_repo::find_by_name_in_folder(
        state.writer_db(),
        claims.user_id,
        Some(folder.id),
        "file.txt",
    )
    .await
    .expect("file lookup should succeed")
    .expect("uploaded file should exist");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:invalid",
        "1abc",
        Some("<bad/>"),
    )
    .await
    .expect("invalid stored property should be writable");

    let req = test::TestRequest::with_uri("/webdav/xml-names-child/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "1"))
        .set_payload(r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    parse_xml(&xml);
    assert!(xml.contains("file.txt"), "child must be listed: {xml}");
}

/// The REST API refuses stored property names that XML cannot express, and still lists and
/// deletes properties already stored under an invalid name (#863).
#[actix_web::test]
async fn test_properties_rest_validates_xml_names_and_keeps_existing_rows() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file!(app, token);

    let invalid_body = [
        ("aster:", "my prop"),
        ("urn:aster:valid", "1abc"),
        ("urn:aster:invalid ns", "color"),
    ];
    for (namespace, name) in invalid_body {
        let req = test::TestRequest::put()
            .uri(&format!("/api/v1/properties/file/{file_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "namespace": namespace,
                "name": name,
                "value": "red"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "namespace {namespace:?} and name {name:?} are not valid XML"
        );
        let body: serde_json::Value = test::read_body_json(resp).await;
        let message = body["msg"].as_str().unwrap_or_default();
        let expected = if name == "my prop" || name == "1abc" {
            "property name is not a valid XML local name"
        } else {
            "property namespace is not a valid XML namespace name"
        };
        assert_eq!(message, expected);
    }

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/properties/file/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "namespace": "urn:aster:valid",
            "name": "color",
            "value": "blue"
        }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    // Rows stored before validation local names keep listing and deleting through REST.
    let stored = property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file_id,
        "urn:aster:legacy",
        "my prop",
        Some("old"),
    )
    .await
    .expect("legacy invalid property should be writable through the repo");
    assert!(stored.id > 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/properties/file/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = test::read_body_json(resp).await;
    let listed = body["data"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|item| item["namespace"] == "urn:aster:legacy" && item["name"] == "my prop"),
        "stored invalid name should list: {listed:?}"
    );

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/properties/file/{file_id}/urn:aster:legacy/my%20prop"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "stored invalid name should delete");
}
