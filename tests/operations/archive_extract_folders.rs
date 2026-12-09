//! Folders created by an archive extraction follow the same rules as any other new member.
//!
//! Each test accepts an extraction into a folder, changes something before the task runs, and
//! checks which folders exist afterwards.

use crate::common;

use actix_web::test;
use aster_drive::db::repository::folder_repo;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::files::lock;
use aster_drive_model::entities::{folder, user};
use aster_drive_model::types::{EntityType, UserStatus};
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use serde_json::Value;
use std::io::Write;

const OUTPUT: &str = "output";

fn zip_with_directory() -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    writer.add_directory("docs/", options).unwrap();
    writer.start_file("docs/note.txt", options).unwrap();
    writer.write_all(b"note").unwrap();
    writer.finish().unwrap().into_inner()
}

struct Extraction {
    state: PrimaryAppState,
    token: String,
    user_id: i64,
    target_id: i64,
    task_id: i64,
}

/// Builds `depth` nested folders below the workspace root and returns the deepest.
async fn nested_folders(state: &PrimaryAppState, user_id: i64, depth: usize) -> i64 {
    let username = aster_drive::db::repository::user_repo::find_by_id(state.writer_db(), user_id)
        .await
        .unwrap()
        .username;
    let now = SystemClock.now();
    let mut parent_id = None;
    for level in 0..depth {
        let created = folder_repo::create(
            state.writer_db(),
            folder::ActiveModel {
                name: Set(format!("level-{level}")),
                parent_id: Set(parent_id),
                owner_user_id: Set(Some(user_id)),
                created_by_user_id: Set(Some(user_id)),
                created_by_username: Set(username.clone()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        parent_id = Some(created.id);
    }
    parent_id.expect("at least one level")
}

/// Uploads an archive and asks for its extraction into `target`, or into a new root folder
/// named `target` when `nested_depth` is `None`. The task is accepted but not run.
async fn accept_extraction(nested_depth: Option<usize>) -> Extraction {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let user_id =
        aster_drive::db::repository::user_repo::find_by_username(state.writer_db(), "testuser")
            .await
            .unwrap()
            .expect("registered user")
            .id;

    let target_id = match nested_depth {
        Some(depth) => nested_folders(&state, user_id, depth).await,
        None => {
            let req = test::TestRequest::post()
                .uri("/api/v1/folders")
                .insert_header(("Cookie", common::access_cookie_header(&token)))
                .insert_header(common::csrf_header_for(&token))
                .set_json(serde_json::json!({ "name": "target", "parent_id": null }))
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), 201);
            let body: Value = test::read_body_json(resp).await;
            body["data"]["id"].as_i64().unwrap()
        }
    };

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
            "output_folder_name": OUTPUT
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    Extraction {
        state,
        token,
        user_id,
        target_id,
        task_id,
    }
}

async fn child_names(state: &PrimaryAppState, user_id: i64, parent_id: i64) -> Vec<String> {
    folder_repo::find_children(state.writer_db(), user_id, Some(parent_id))
        .await
        .unwrap()
        .into_iter()
        .map(|folder| folder.name)
        .collect()
}

async fn child_named(state: &PrimaryAppState, user_id: i64, parent_id: i64, name: &str) -> i64 {
    folder_repo::find_children(state.writer_db(), user_id, Some(parent_id))
        .await
        .unwrap()
        .into_iter()
        .find(|folder| folder.name == name)
        .unwrap_or_else(|| panic!("folder {name} should exist"))
        .id
}

async fn lock_folder(state: &PrimaryAppState, user_id: i64, folder_id: i64) {
    lock::lock(
        state,
        EntityType::Folder,
        folder_id,
        Some(user_id),
        None,
        None,
    )
    .await
    .unwrap();
}

/// Expected to fail on the old code, which created the output folder without looking at locks.
#[actix_web::test]
async fn extraction_creates_no_folder_in_a_locked_target() {
    let run = accept_extraction(None).await;
    lock_folder(&run.state, run.user_id, run.target_id).await;

    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 0);
    assert!(
        child_names(&run.state, run.user_id, run.target_id)
            .await
            .is_empty(),
        "the locked folder must not gain a member"
    );
}

/// Expected to fail on the old code, which inserted the output folder below a trashed target.
#[actix_web::test]
async fn extraction_creates_no_folder_in_a_trashed_target() {
    let run = accept_extraction(None).await;
    folder_repo::soft_delete_many(run.state.writer_db(), &[run.target_id], SystemClock.now())
        .await
        .unwrap();

    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 0);
    assert!(
        child_names(&run.state, run.user_id, run.target_id)
            .await
            .is_empty(),
        "a folder in the trash must not gain a live member"
    );
}

#[actix_web::test]
async fn extraction_creates_no_folder_after_the_actor_lost_access() {
    let run = accept_extraction(None).await;
    let actor =
        aster_drive::db::repository::user_repo::find_by_id(run.state.writer_db(), run.user_id)
            .await
            .unwrap();
    let mut actor: user::ActiveModel = actor.into_active_model();
    actor.status = Set(UserStatus::Disabled);
    actor.update(run.state.writer_db()).await.unwrap();

    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 0);
    assert!(
        child_names(&run.state, run.user_id, run.target_id)
            .await
            .is_empty(),
        "a disabled actor must not create folders"
    );
}

/// Expected to fail on the old code: the output folder fits at the last allowed level, and the
/// old code then created `docs/` one level below it.
#[actix_web::test]
async fn extraction_creates_no_folder_beyond_the_depth_limit() {
    let maximum = aster_drive_model::types::folder::MAX_FOLDER_DEPTH;
    let run = accept_extraction(Some(maximum - 1)).await;

    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 0);
    let output = child_named(&run.state, run.user_id, run.target_id, OUTPUT).await;
    assert!(
        child_names(&run.state, run.user_id, output)
            .await
            .is_empty(),
        "no folder may be created below the last allowed level"
    );
}

/// A retried extraction gets back the folders an earlier run published, even when the target
/// has been locked since. File publication behaves the same way.
#[actix_web::test]
async fn resumed_extraction_returns_the_folders_it_published() {
    let run = accept_extraction(None).await;
    let db = run.state.writer_db();
    common::install_failing_trigger(db, "fail_extracted_file", "INSERT", "files", "1 = 1").await;
    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 0);
    common::drop_failing_trigger(db, "fail_extracted_file", "files").await;

    // The premise: the first run published both folders before its file failed.
    let output = child_named(&run.state, run.user_id, run.target_id, OUTPUT).await;
    let docs = child_named(&run.state, run.user_id, output, "docs").await;

    lock_folder(&run.state, run.user_id, run.target_id).await;
    let app = create_test_app!(run.state.clone());
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{}/retry", run.task_id))
        .insert_header(("Cookie", common::access_cookie_header(&run.token)))
        .insert_header(common::csrf_header_for(&run.token))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let stats = aster_drive::services::task::drain(&run.state)
        .await
        .unwrap();
    assert_eq!(stats.succeeded, 1);
    assert_eq!(
        child_names(&run.state, run.user_id, run.target_id).await,
        vec![OUTPUT.to_owned()]
    );
    assert_eq!(
        child_named(&run.state, run.user_id, run.target_id, OUTPUT).await,
        output
    );
    assert_eq!(
        child_named(&run.state, run.user_id, output, "docs").await,
        docs
    );
}
