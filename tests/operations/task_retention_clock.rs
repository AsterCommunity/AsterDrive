//! Task artifact retention reads the state clock: a terminal task's temp directory survives
//! until that clock reaches the task's `expires_at`, without sleeping.

use crate::common;
use aster_drive::db::repository::background_task_repo;
use aster_drive::services::task;
use aster_drive_model::entities::background_task;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus, StoredTaskPayload};
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};
use chrono::Duration;
use sea_orm::Set;
use std::sync::Arc;

#[actix_web::test]
async fn task_artifacts_are_removed_once_the_state_clock_reaches_their_expiry() {
    let clock = ManualClock::new(SystemClock.now());
    let state = common::setup_with_clock(Arc::new(clock.clone())).await;
    let now = clock.now();
    let task = background_task_repo::create(
        state.writer_db(),
        background_task::ActiveModel {
            kind: Set(BackgroundTaskKind::ArchiveCompress),
            status: Set(BackgroundTaskStatus::Succeeded),
            creator_user_id: Set(None),
            team_id: Set(None),
            share_id: Set(None),
            display_name: Set("retained-task".to_string()),
            payload_json: Set(StoredTaskPayload("{}".to_string())),
            result_json: Set(None),
            steps_json: Set(None),
            progress_current: Set(1),
            progress_total: Set(1),
            status_text: Set(Some("finished".to_string())),
            attempt_count: Set(0),
            max_attempts: Set(1),
            next_run_at: Set(now),
            processing_started_at: Set(None),
            last_heartbeat_at: Set(None),
            started_at: Set(Some(now)),
            finished_at: Set(Some(now)),
            last_error: Set(None),
            expires_at: Set(now + Duration::hours(1)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("terminal task should be inserted");
    let task_temp_dir = aster_forge_tasks::task_temp_dir(&state.config.server.temp_dir, task.id);
    std::fs::create_dir_all(&task_temp_dir).expect("task temp dir should be created");
    std::fs::write(format!("{task_temp_dir}/artifact.tmp"), b"retained")
        .expect("task temp artifact should be written");

    clock.advance(Duration::hours(1) - Duration::seconds(1));
    assert_eq!(task::cleanup_expired(&state).await.unwrap(), 0);
    assert!(std::path::Path::new(&task_temp_dir).exists());

    clock.advance(Duration::seconds(2));
    assert_eq!(task::cleanup_expired(&state).await.unwrap(), 1);
    assert!(!std::path::Path::new(&task_temp_dir).exists());
}
