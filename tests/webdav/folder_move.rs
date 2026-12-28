//! A WebDAV MOVE of a folder keeps its row, so references to its id stay valid (#854).
//!
//! Finder and Windows Explorer rename folders through WebDAV MOVE. Anything that holds the
//! folder's id — a share, an upload session, a WebDAV account root — must still work after the
//! move.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;
use actix_web::test;
use aster_drive::db::repository::{file_repo, folder_repo};
use aster_drive::services::files::upload;
use aster_drive::services::share::{self as share_service, ShareTarget};
use aster_drive_model::entities::{share as share_entity, upload_session};
use sea_orm::EntityTrait;

async fn set_default_policy_chunk_size(
    state: &aster_drive::runtime::PrimaryAppState,
    chunk_size: i64,
) {
    use sea_orm::{ActiveModelTrait, Set};

    let policy = aster_drive::db::repository::policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist");
    let mut active: aster_drive_model::entities::storage_policy::ActiveModel = policy.into();
    active.chunk_size = Set(chunk_size);
    active.update(state.writer_db()).await.unwrap();
    state
        .driver_registry
        .reload_policy_snapshot(&state.policy_snapshot, state.writer_db())
        .await
        .unwrap();
}

async fn move_folder_via_webdav(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>,
        Error = impl std::fmt::Debug,
    >,
    auth: &str,
    source: &str,
    destination: &str,
) -> u16 {
    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.to_string()))
        .insert_header(("Destination", destination.to_string()))
        .to_request();
    test::call_service(app, req).await.status().as_u16()
}

/// A folder share still opens and shows the folder's content after its folder was moved.
#[actix_web::test]
async fn test_webdav_folder_move_keeps_folder_share_working() {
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

    let req = test::TestRequest::with_uri("/webdav/shared-before-move/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let req = test::TestRequest::put()
        .uri("/webdav/shared-before-move/doc.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("share content")
        .to_request();
    assert!(matches!(
        test::call_service(&app, req).await.status().as_u16(),
        201 | 204
    ));

    let folder =
        folder_repo::find_by_name_in_parent(state.writer_db(), user.id, None, "shared-before-move")
            .await
            .expect("folder lookup")
            .expect("folder exists");
    let created = share_service::create_share(
        &state,
        user.id,
        ShareTarget::folder(folder.id),
        None,
        None,
        0,
    )
    .await
    .expect("folder share should be created");

    let status = move_folder_via_webdav(
        &app,
        &auth,
        "/webdav/shared-before-move/",
        "/webdav/shared-after-move/",
    )
    .await;
    assert!(
        status == 201 || status == 204,
        "folder MOVE should succeed, got {status}"
    );

    // The share's row still points at the same folder id.
    let share_row = share_entity::Entity::find_by_id(created.id)
        .one(state.writer_db())
        .await
        .expect("share lookup")
        .expect("share row exists");
    assert_eq!(share_row.folder_id, Some(folder.id));

    // The share still opens and lists the folder's content: list the shared folder by token.
    let query: aster_drive::api::pagination::FolderListQuery =
        serde_json::from_value(serde_json::json!({})).expect("empty query should parse");
    let params = aster_drive::services::files::folder::FolderListParams::from_query(&query)
        .expect("empty list query should parse");
    let contents = share_service::list_shared_folder(&state, &created.token, &params)
        .await
        .expect("the shared folder should still open after the move");
    assert_eq!(
        contents.files_total, 1,
        "the moved folder's content should still be listed through the share"
    );
}

/// An upload session opened on the folder can still complete after the folder was moved.
#[actix_web::test]
async fn test_webdav_folder_move_keeps_upload_session_working() {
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
    set_default_policy_chunk_size(&state, 8).await;

    let req = test::TestRequest::with_uri("/webdav/upload-session-folder/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let folder = folder_repo::find_by_name_in_parent(
        state.writer_db(),
        user.id,
        None,
        "upload-session-folder",
    )
    .await
    .expect("folder lookup")
    .expect("folder exists");

    let content = b"uploaded after folder move";
    let init = upload::init_upload(
        &state,
        user.id,
        "session-file.txt",
        content.len() as i64,
        Some(folder.id),
        None,
    )
    .await
    .expect("upload session should initialize");
    let upload_id = init.upload_id.expect("chunked upload has an id");
    let session_before = upload_session::Entity::find_by_id(upload_id.clone())
        .one(state.writer_db())
        .await
        .expect("session lookup")
        .expect("session exists");
    assert_eq!(session_before.folder_id, Some(folder.id));

    let status = move_folder_via_webdav(
        &app,
        &auth,
        "/webdav/upload-session-folder/",
        "/webdav/upload-session-folder-moved/",
    )
    .await;
    assert!(
        status == 201 || status == 204,
        "folder MOVE should succeed, got {status}"
    );

    let total_chunks = init.total_chunks.expect("chunked upload has chunks");
    let chunk_size =
        usize::try_from(init.chunk_size.expect("chunk size")).expect("chunk size fits in usize");
    for chunk_number in 0..total_chunks {
        let chunk_index = usize::try_from(chunk_number).expect("chunk number fits in usize");
        let start = chunk_index * chunk_size;
        let end = ((chunk_index + 1) * chunk_size).min(content.len());
        upload::upload_chunk(
            &state,
            &upload_id,
            chunk_number,
            user.id,
            &content[start..end],
        )
        .await
        .expect("chunk upload should succeed");
    }
    let file = upload::complete_upload(&state, &upload_id, user.id, None)
        .await
        .expect("upload session should still complete after the folder move");
    assert_eq!(file.name, "session-file.txt");
    assert_eq!(file.folder_id, Some(folder.id));

    // The file landed in the moved folder at its new path.
    let moved = folder_repo::find_by_name_in_parent(
        state.writer_db(),
        user.id,
        None,
        "upload-session-folder-moved",
    )
    .await
    .expect("folder lookup")
    .expect("moved folder exists");
    assert_eq!(moved.id, folder.id);
    assert!(
        file_repo::find_by_name_in_folder(
            state.writer_db(),
            user.id,
            Some(moved.id),
            "session-file.txt"
        )
        .await
        .expect("file lookup")
        .is_some()
    );
}

/// A WebDAV account rooted at the folder still works after its folder was moved.
#[actix_web::test]
async fn test_webdav_folder_move_keeps_webdav_account_root_working() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let user = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("user lookup")
    .expect("test user exists");

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "account-root" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = test::read_body_json(resp).await;
    let root_id = body["data"]["id"].as_i64().expect("folder id");

    let username = "move-account-root";
    let password = accounts_password("MOVE_ACCOUNT_ROOT");
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": username,
            "password": &password,
            "root_folder_id": root_id,
        }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let auth = common::webdav_basic_auth_header(username, &password);

    // Create a file through the WebDAV account.
    let req = test::TestRequest::put()
        .uri("/webdav/rooted.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("rooted content")
        .to_request();
    assert!(matches!(
        test::call_service(&app, req).await.status().as_u16(),
        201 | 204
    ));

    // Rename the folder through another account that sees it by path.
    let admin_auth = create_webdav_basic_auth!(app, token);
    let status = move_folder_via_webdav(
        &app,
        &admin_auth,
        "/webdav/account-root/",
        "/webdav/account-root-renamed/",
    )
    .await;
    assert!(
        status == 201 || status == 204,
        "folder MOVE should succeed, got {status}"
    );

    // The rooted account still reads its file, and the folder's id survived the move.
    let req = test::TestRequest::get()
        .uri("/webdav/rooted.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "the WebDAV account rooted at the moved folder should still see its file"
    );
    assert_eq!(test::read_body(resp).await.as_ref(), b"rooted content");
    let moved = folder_repo::find_by_name_in_parent(
        state.writer_db(),
        user.id,
        None,
        "account-root-renamed",
    )
    .await
    .expect("folder lookup")
    .expect("moved folder exists");
    assert_eq!(
        moved.id, root_id,
        "the folder row (and id) must survive the move"
    );
    let _ = user;
}

fn accounts_password(label: &str) -> String {
    format!("TEST_PASSWORD_{label}")
}
