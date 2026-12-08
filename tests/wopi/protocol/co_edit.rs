//! Two members edit one team file through WOPI with one lock value. The value is what the lock
//! is shared by; who opened the session is not compared (test 4 of the lock section of the
//! adaptation design).

use super::*;

#[actix_web::test]
async fn two_members_co_edit_under_one_wopi_lock_value() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "coeditowner",
        "coeditowner@example.com",
        "password123"
    );
    let (member_id, member_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "coeditmember",
        "coeditmember@example.com",
        "password123"
    );
    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "Co-edit Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "user_id": member_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "shared.docx",
        "first",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let open = format!("/api/v1/teams/{team_id}/files/{file_id}/wopi/open");
    let owner_launch = open_wopi_session!(app, owner_token, &open, TEST_WOPI_APP_KEY);
    let member_launch = open_wopi_session!(app, member_token, &open, TEST_WOPI_APP_KEY);
    let owner_access = owner_launch["data"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let member_access = member_launch["data"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, &owner_access))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "shared-lock"))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    for (access, content) in [(&member_access, "by member"), (&owner_access, "by owner")] {
        let req = test::TestRequest::post()
            .uri(&wopi_contents_query(file_id, access))
            .insert_header(("Origin", TEST_WOPI_ORIGIN))
            .insert_header(("X-WOPI-Override", "PUT"))
            .insert_header(("X-WOPI-Lock", "shared-lock"))
            .set_payload(content)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "PutFile with the shared lock value: {content}"
        );
        let req = test::TestRequest::get()
            .uri(&wopi_contents_query(file_id, access))
            .insert_header(("Origin", TEST_WOPI_ORIGIN))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(&test::read_body(resp).await[..], content.as_bytes());
    }
}
