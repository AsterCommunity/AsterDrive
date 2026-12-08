//! Rendition task ensure contract (thumbnail and image preview) through the request path: every
//! outcome of the Forge `ensure_active_task` matrix as the product maps it.

use crate::common;

use actix_web::test;
use aster_drive::db::repository::{background_task_repo, file_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::entities::background_task;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use serde_json::{Value, json};

/// A 1x1 red PNG.
fn tiny_png() -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let encoder = image::codecs::png::PngEncoder::new(&mut buf);
    image::ImageEncoder::write_image(encoder, &[255, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
        .unwrap();
    buf.into_inner()
}

#[derive(Clone, Copy, Debug)]
enum Rendition {
    Thumbnail,
    ImagePreview,
}

impl Rendition {
    const ALL: [Self; 2] = [Self::Thumbnail, Self::ImagePreview];

    fn kind(self) -> BackgroundTaskKind {
        match self {
            Self::Thumbnail => BackgroundTaskKind::ThumbnailGenerate,
            Self::ImagePreview => BackgroundTaskKind::ImagePreviewGenerate,
        }
    }

    fn uri(self, file_id: i64) -> String {
        match self {
            Self::Thumbnail => format!("/api/v1/files/{file_id}/thumbnail"),
            Self::ImagePreview => format!("/api/v1/files/{file_id}/image-preview"),
        }
    }
}

macro_rules! request_rendition {
    ($app:expr, $token:expr, $rendition:expr, $file_id:expr) => {{
        let req = test::TestRequest::get()
            .uri(&$rendition.uri($file_id))
            .insert_header(("Cookie", common::access_cookie_header(&$token)))
            .insert_header(common::csrf_header_for(&$token))
            .to_request();
        test::call_service(&$app, req).await
    }};
}

async fn rendition_tasks(
    state: &PrimaryAppState,
    rendition: Rendition,
    file_id: i64,
) -> Vec<background_task::Model> {
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .unwrap();
    let blob_marker = format!("blob #{} ", file.blob_id);
    background_task_repo::list_recent(state.writer_db(), 64)
        .await
        .unwrap()
        .into_iter()
        .filter(|task| task.kind == rendition.kind() && task.display_name.contains(&blob_marker))
        .collect()
}

async fn set_status(
    state: &PrimaryAppState,
    task: background_task::Model,
    status: BackgroundTaskStatus,
) {
    let mut active = task.into_active_model();
    active.status = Set(status);
    active.update(state.writer_db()).await.unwrap();
}

#[actix_web::test]
async fn every_latest_task_state_maps_to_the_ensure_outcome() {
    for rendition in Rendition::ALL {
        for status in [
            BackgroundTaskStatus::Pending,
            BackgroundTaskStatus::Processing,
            BackgroundTaskStatus::Canceling,
            BackgroundTaskStatus::Retry,
            BackgroundTaskStatus::Succeeded,
            BackgroundTaskStatus::Failed,
            BackgroundTaskStatus::Canceled,
        ] {
            let state = common::setup().await;
            let app = create_test_app!(state.clone());
            let (token, _) = register_and_login!(app);
            let (status_code, body) = common::upload_via_server_session(
                &app,
                &token,
                "/api/v1/files",
                "ensure.png",
                "image/png",
                tiny_png().as_ref(),
            )
            .await;
            assert_eq!(status_code, 201, "upload should return 201");
            let file_id = body["data"]["id"].as_i64().unwrap();

            let first = request_rendition!(app, token, rendition, file_id);
            assert_eq!(first.status(), 202, "{rendition:?}: no task enqueues one");
            let tasks = rendition_tasks(&state, rendition, file_id).await;
            assert_eq!(tasks.len(), 1, "{rendition:?}");
            set_status(&state, tasks.into_iter().next().unwrap(), status).await;

            let mut wakeup = state.background_task_dispatch_wakeup.observe();
            let response = request_rendition!(app, token, rendition, file_id);
            let tasks = rendition_tasks(&state, rendition, file_id).await;
            match status {
                BackgroundTaskStatus::Pending
                | BackgroundTaskStatus::Processing
                | BackgroundTaskStatus::Canceling
                | BackgroundTaskStatus::Retry => {
                    assert_eq!(response.status(), 202, "{rendition:?} {status:?}");
                    assert_eq!(
                        tasks.len(),
                        1,
                        "{rendition:?} {status:?}: active task is kept"
                    );
                    assert!(wakeup.take(), "{rendition:?} {status:?}: dispatcher woken");
                }
                BackgroundTaskStatus::Failed => {
                    assert_eq!(response.status(), 404, "{rendition:?}");
                    let body: Value = test::read_body_json(response).await;
                    assert_eq!(body["code"], json!("not_found"));
                    assert_eq!(
                        tasks.len(),
                        1,
                        "{rendition:?}: a failed task is not rebuilt"
                    );
                    assert!(!wakeup.take(), "{rendition:?}: a failed task wakes nobody");
                }
                BackgroundTaskStatus::Succeeded | BackgroundTaskStatus::Canceled => {
                    assert_eq!(response.status(), 202, "{rendition:?} {status:?}");
                    assert_eq!(
                        tasks.len(),
                        2,
                        "{rendition:?} {status:?}: a new task is enqueued"
                    );
                    assert_eq!(
                        tasks
                            .iter()
                            .filter(|task| task.status == BackgroundTaskStatus::Pending)
                            .count(),
                        1,
                        "{rendition:?} {status:?}"
                    );
                    assert!(wakeup.take(), "{rendition:?} {status:?}: dispatcher woken");
                }
            }
        }
    }
}

#[actix_web::test]
async fn failed_rendition_task_is_not_recreated_by_repeated_requests() {
    for rendition in Rendition::ALL {
        let state = common::setup().await;
        let app = create_test_app!(state.clone());
        let (token, _) = register_and_login!(app);
        let (status_code, body) = common::upload_via_server_session(
            &app,
            &token,
            "/api/v1/files",
            "broken.png",
            "image/png",
            b"not-a-real-png".as_ref(),
        )
        .await;
        assert_eq!(status_code, 201);
        let file_id = body["data"]["id"].as_i64().unwrap();

        assert_eq!(
            request_rendition!(app, token, rendition, file_id).status(),
            202
        );
        aster_drive::services::task::drain(&state).await.unwrap();
        let tasks = rendition_tasks(&state, rendition, file_id).await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].status,
            BackgroundTaskStatus::Failed,
            "{rendition:?}"
        );

        for _ in 0..3 {
            assert_eq!(
                request_rendition!(app, token, rendition, file_id).status(),
                404
            );
        }
        assert_eq!(rendition_tasks(&state, rendition, file_id).await.len(), 1);
    }
}
