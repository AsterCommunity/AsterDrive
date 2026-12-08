//! Folders created by an archive extraction follow the same rules as any other new member.

use crate::common;

use actix_web::test;
use aster_drive::db::repository::folder_repo;
use aster_drive::services::files::lock;
use aster_drive_model::types::EntityType;
use serde_json::Value;
use std::io::Write;

fn zip_with_directory() -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    writer.add_directory("docs/", options).unwrap();
    writer.start_file("docs/note.txt", options).unwrap();
    writer.write_all(b"note").unwrap();
    writer.finish().unwrap().into_inner()
}

/// Expected to fail on the old code, which created the output folder without looking at locks.
#[actix_web::test]
async fn extraction_creates_no_folder_in_a_locked_target() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "target", "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let target_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "docs.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(zip_with_directory())
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "target_folder_id": target_id,
            "output_folder_name": "output"
        }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    // The lock arrives after the request was accepted and before the task runs.
    let target = folder_repo::find_by_id(state.writer_db(), target_id)
        .await
        .unwrap();
    lock::lock(
        &state,
        EntityType::Folder,
        target_id,
        target.owner_user_id,
        None,
        None,
    )
    .await
    .unwrap();

    let stats = aster_drive::services::task::drain(&state).await.unwrap();
    assert_eq!(stats.succeeded, 0);
    let owner = target.owner_user_id.unwrap();
    let children = folder_repo::find_children(state.writer_db(), owner, Some(target_id))
        .await
        .unwrap();
    assert!(
        children.is_empty(),
        "the locked folder must not gain a member"
    );
}
