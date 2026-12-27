//! 集成测试：`maintenance`。

use crate::common;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, PaginatorTrait, Set};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
struct DirModeGuard {
    path: std::path::PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl DirModeGuard {
    fn set_read_only(path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let metadata = std::fs::metadata(&path).unwrap();
        let mode = metadata.permissions().mode();
        let mut perms = metadata.permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&path, perms).unwrap();
        Self { path, mode }
    }
}

#[cfg(unix)]
impl Drop for DirModeGuard {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::metadata(&self.path) {
            let mut perms = metadata.permissions();
            perms.set_mode(self.mode);
            let _ = std::fs::set_permissions(&self.path, perms);
        }
    }
}

async fn default_policy(
    state: &aster_drive::runtime::PrimaryAppState,
) -> aster_drive_model::entities::storage_policy::Model {
    aster_drive::db::repository::policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist in test setup")
}

struct UploadSessionSpec<'a> {
    team_id: Option<i64>,
    upload_id: &'a str,
    status: aster_drive_model::types::UploadSessionStatus,
    expires_at: chrono::DateTime<chrono::Utc>,
    object_temp_key: Option<&'a str>,
    object_multipart_id: Option<&'a str>,
    file_id: Option<i64>,
}

impl<'a> UploadSessionSpec<'a> {
    fn new(
        upload_id: &'a str,
        status: aster_drive_model::types::UploadSessionStatus,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        Self {
            team_id: None,
            upload_id,
            status,
            expires_at,
            object_temp_key: None,
            object_multipart_id: None,
            file_id: None,
        }
    }

    fn team(mut self, team_id: i64) -> Self {
        self.team_id = Some(team_id);
        self
    }

    fn object_upload(
        mut self,
        object_temp_key: Option<&'a str>,
        object_multipart_id: Option<&'a str>,
    ) -> Self {
        self.object_temp_key = object_temp_key;
        self.object_multipart_id = object_multipart_id;
        self
    }

    fn file_id(mut self, file_id: i64) -> Self {
        self.file_id = Some(file_id);
        self
    }
}

/// Build an upload-session fixture with required placement bindings and the state under test.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_upload_session(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    spec: UploadSessionSpec<'_>,
) {
    use aster_drive::db::repository::upload_session_repo;

    let policy = default_policy(state).await;
    let now = chrono::Utc::now();
    upload_session_repo::create(
        state.writer_db(),
        aster_drive_model::entities::upload_session::ActiveModel {
            id: Set(spec.upload_id.to_string()),
            user_id: Set(user_id),
            team_id: Set(spec.team_id),
            frontend_client_id: Set(None),
            filename: Set("manual-upload.bin".to_string()),
            mime_type: Set("application/octet-stream".to_string()),
            total_size: Set(10),
            chunk_size: Set(5),
            total_chunks: Set(2),
            received_count: Set(2),
            folder_id: Set(None),
            policy_id: Set(policy.id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_string()),
            status: Set(spec.status),
            session_kind: Set(match (spec.object_temp_key, spec.object_multipart_id) {
                (Some(_), Some(_)) => {
                    aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart
                }
                (Some(_), None) => {
                    aster_drive_model::types::UploadSessionKind::ProviderPresignedSingle
                }
                (None, None) => aster_drive_model::types::UploadSessionKind::OffsetStaging,
                (None, Some(_)) => panic!("multipart upload fixture requires a temp key"),
            }),
            object_temp_key: Set(spec.object_temp_key.map(str::to_string)),
            object_multipart_id: Set(spec.object_multipart_id.map(str::to_string)),
            provider_session_ciphertext: Set(None),
            file_id: Set(spec.file_id),
            created_at: Set(now),
            expires_at: Set(spec.expires_at),
            updated_at: Set(now),
        },
    )
    .await
    .unwrap();
}

async fn store_test_file(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    filename: &str,
    bytes: &[u8],
) -> aster_drive::services::workspace::models::FileInfo {
    let temp_path = aster_forge_utils::paths::join_path(
        &state.config.server.temp_dir,
        &uuid::Uuid::new_v4().to_string(),
    );
    tokio::fs::create_dir_all(&state.config.server.temp_dir)
        .await
        .unwrap();
    tokio::fs::write(&temp_path, bytes).await.unwrap();

    aster_drive::services::files::file::store_from_temp(
        state,
        user_id,
        aster_drive::services::files::file::StoreFromTempRequest::new(
            None,
            filename,
            &temp_path,
            bytes.len() as i64,
        ),
    )
    .await
    .unwrap()
}

fn thumb_path(blob_hash: &str) -> String {
    format!(
        "_thumb/images/1/{}/{}/{}.webp",
        &blob_hash[..2],
        &blob_hash[2..4],
        blob_hash
    )
}

fn current_thumb_path(blob_hash: &str) -> String {
    format!(
        "_thumb/images/1/{}/{}/{}.webp",
        &blob_hash[..2],
        &blob_hash[2..4],
        blob_hash
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_blob(
    state: &aster_drive::runtime::PrimaryAppState,
    hash: &str,
    storage_path: &str,
    bytes: &[u8],
    ref_count: i32,
) -> aster_drive_model::entities::file_blob::Model {
    use aster_drive::db::repository::file_repo;

    let policy = default_policy(state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    driver.put(storage_path, bytes).await.unwrap();

    let now = Utc::now();
    file_repo::create_blob(
        state.writer_db(),
        aster_drive_model::entities::file_blob::ActiveModel {
            hash: Set(hash.to_string()),
            size: Set(bytes.len() as i64),
            policy_id: Set(policy.id),
            storage_path: Set(Some(storage_path.to_string())),
            ref_count: Set(ref_count),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_wopi_session(
    state: &aster_drive::runtime::PrimaryAppState,
    actor_user_id: i64,
    file_id: i64,
    token: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
) {
    use aster_drive::db::repository::wopi_session_repo;

    wopi_session_repo::create(
        state.writer_db(),
        aster_drive_model::entities::wopi_session::ActiveModel {
            token_hash: Set(aster_forge_crypto::sha256_hex(token.as_bytes())),
            actor_user_id: Set(actor_user_id),
            session_version: Set(1),
            team_id: Set(None),
            file_id: Set(file_id),
            app_key: Set("onlyoffice".to_string()),
            expires_at: Set(expires_at),
            created_at: Set(Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_removes_broken_temp_object() {
    use aster_drive::db::repository::upload_session_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "maintuser1", "maint1@test.com", "password123")
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let temp_key = "tmp/broken-completed.bin";
    driver.put(temp_key, b"stale upload").await.unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "broken-completed",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .object_upload(Some(temp_key), None),
    )
    .await;

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 1);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "broken-completed")
            .await
            .is_err()
    );
    assert!(!driver.exists(temp_key).await.unwrap());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_removes_broken_completed_multipart_object()
{
    use aster_drive::db::repository::upload_session_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintuser1b", "maint1b@test.com", "password123")
            .await
            .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let temp_key = "tmp/broken-completed-multipart.bin";
    driver
        .put(temp_key, b"stale completed multipart")
        .await
        .unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "broken-completed-multipart",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .object_upload(Some(temp_key), Some("already-completed-upload")),
    )
    .await;

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 1);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "broken-completed-multipart")
            .await
            .is_err()
    );
    assert!(!driver.exists(temp_key).await.unwrap());
}

#[cfg(unix)]
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_keeps_session_when_temp_delete_fails() {
    use aster_drive::db::repository::upload_session_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintfail1", "maintfail1@test.com", "password123")
            .await
            .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let temp_key = "tmp/delete-fails/broken-completed.bin";
    driver.put(temp_key, b"stale upload").await.unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "broken-completed-delete-fails",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .object_upload(Some(temp_key), None),
    )
    .await;

    let object_parent = std::path::Path::new(&common::local_policy_base_path(&policy))
        .join(temp_key)
        .parent()
        .unwrap()
        .to_path_buf();
    let guard = DirModeGuard::set_read_only(object_parent);

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 0);
    assert_eq!(stats.broken_completed_sessions_deleted, 0);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "broken-completed-delete-fails")
            .await
            .is_ok(),
        "session row must remain so the stale remote object has a retry handle"
    );
    assert!(driver.exists(temp_key).await.unwrap());

    drop(guard);

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 1);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "broken-completed-delete-fails")
            .await
            .is_err()
    );
    assert!(!driver.exists(temp_key).await.unwrap());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_keeps_live_blob() {
    use aster_drive::db::repository::{file_repo, upload_session_repo};
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "maintuser2", "maint2@test.com", "password123")
        .await
        .unwrap();
    let file = store_test_file(&state, user.id, "kept.txt", b"kept blob").await;
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "completed-with-file",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .object_upload(
            Some(blob.storage_path_for_connector().expect("stored blob path")),
            None,
        )
        .file_id(file.id),
    )
    .await;

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 0);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "completed-with-file")
            .await
            .is_err()
    );
    assert!(
        file_repo::find_by_id(state.writer_db(), file.id)
            .await
            .is_ok()
    );
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .is_ok()
    );
    assert!(
        driver
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .unwrap()
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_removes_stale_temp_for_completed_file() {
    use aster_drive::db::repository::{file_repo, upload_session_repo};
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintuser2b", "maint2b@test.com", "password123")
            .await
            .unwrap();
    let file = store_test_file(&state, user.id, "presigned-kept.txt", b"kept blob").await;
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let temp_key = "tmp/completed-file-stale-temp.bin";
    driver.put(temp_key, b"stale temp").await.unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "completed-file-stale-temp",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .object_upload(Some(temp_key), None)
        .file_id(file.id),
    )
    .await;

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 0);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "completed-file-stale-temp")
            .await
            .is_err()
    );
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .is_ok()
    );
    assert!(
        driver
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .unwrap()
    );
    assert!(!driver.exists(temp_key).await.unwrap());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_wopi_sessions_removes_only_expired_rows() {
    use aster_drive::db::repository::wopi_session_repo;
    use aster_drive::services::preview::wopi;
    use aster_drive_model::entities::wopi_session;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "wopimaint1", "wopimaint1@test.com", "password123")
            .await
            .unwrap();
    let file = store_test_file(&state, user.id, "wopi-cleanup.txt", b"cleanup").await;

    create_wopi_session(
        &state,
        user.id,
        file.id,
        "expired-wopi-token",
        Utc::now() - Duration::minutes(10),
    )
    .await;
    create_wopi_session(
        &state,
        user.id,
        file.id,
        "live-wopi-token",
        Utc::now() + Duration::minutes(10),
    )
    .await;

    let count = wopi::cleanup_expired(&state).await.unwrap();
    assert_eq!(count, 1);

    assert!(
        wopi_session_repo::find_by_token_hash(
            state.writer_db(),
            &aster_forge_crypto::sha256_hex(b"expired-wopi-token"),
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        wopi_session_repo::find_by_token_hash(
            state.writer_db(),
            &aster_forge_crypto::sha256_hex(b"live-wopi-token"),
        )
        .await
        .unwrap()
        .is_some()
    );

    assert_eq!(
        wopi_session::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        1
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_processes_all_batches() {
    use aster_drive::services::ops::maintenance;
    use aster_drive_model::entities::upload_session::Entity as UploadSession;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintbatch", "maintbatch@test.com", "password123")
            .await
            .unwrap();

    for i in 0..1001 {
        let upload_id = format!("batch-session-{i:04}");
        let file_id = if i % 2 == 0 { None } else { Some(i as i64 + 1) };
        create_upload_session(
            &state,
            user.id,
            file_id.map_or_else(
                || {
                    UploadSessionSpec::new(
                        &upload_id,
                        aster_drive_model::types::UploadSessionStatus::Completed,
                        Utc::now() - Duration::hours(1),
                    )
                },
                |file_id| {
                    UploadSessionSpec::new(
                        &upload_id,
                        aster_drive_model::types::UploadSessionStatus::Completed,
                        Utc::now() - Duration::hours(1),
                    )
                    .file_id(file_id)
                },
            ),
        )
        .await;
    }

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1001);
    assert_eq!(stats.broken_completed_sessions_deleted, 501);
    assert_eq!(
        UploadSession::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        0
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_completed_upload_maintenance_prunes_only_expired_file_create_idempotencies() {
    use aster_drive::services::ops::maintenance;
    use aster_drive_model::entities::file_create_idempotency;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "idem-maint",
        "idempotency-maintenance@test.com",
        "password123",
    )
    .await
    .unwrap();
    let now = Utc::now();
    for index in 0..=1_001 {
        let (key_hash, expires_at) = if index == 1_001 {
            ("retained-key".to_string(), now + Duration::hours(1))
        } else {
            (format!("expired-key-{index}"), now - Duration::seconds(1))
        };
        file_create_idempotency::ActiveModel {
            actor_user_id: Set(user.id),
            workspace_kind: Set("personal".to_string()),
            workspace_id: Set(user.id),
            key_hash: Set(key_hash.clone()),
            request_fingerprint: Set(format!("{key_hash}-fingerprint")),
            result_file_id: Set(None),
            created_at: Set(now - Duration::hours(1)),
            expires_at: Set(expires_at),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .unwrap();
    }

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.file_create_idempotencies_deleted, 1_001);
    let retained = file_create_idempotency::Entity::find()
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].key_hash, "retained-key");
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_completed_upload_sessions_cleans_team_sessions() {
    use aster_drive::db::repository::upload_session_repo;
    use aster_drive::services::{ops::maintenance, workspace::team};

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintteam1", "maintteam1@test.com", "password123")
            .await
            .unwrap();
    let team = team::create_team(
        &state,
        user.id,
        team::CreateTeamInput {
            name: "Maintenance Team".to_string(),
            description: None,
        },
    )
    .await
    .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let temp_key = "tmp/team-broken-completed.bin";
    driver.put(temp_key, b"stale upload").await.unwrap();

    create_upload_session(
        &state,
        user.id,
        UploadSessionSpec::new(
            "team-broken-completed",
            aster_drive_model::types::UploadSessionStatus::Completed,
            Utc::now() - Duration::hours(1),
        )
        .team(team.id)
        .object_upload(Some(temp_key), None),
    )
    .await;

    let stats = maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();

    assert_eq!(stats.completed_sessions_deleted, 1);
    assert_eq!(stats.broken_completed_sessions_deleted, 1);
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "team-broken-completed")
            .await
            .is_err()
    );
    assert!(!driver.exists(temp_key).await.unwrap());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_reconcile_blob_state_deletes_orphans_and_fixes_ref_counts() {
    use aster_drive::db::repository::{file_repo, revision_repo};
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "maintuser3", "maint3@test.com", "password123")
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();

    let live_file = store_test_file(&state, user.id, "live.txt", b"live blob").await;
    let live_blob = file_repo::find_blob_by_id(state.writer_db(), live_file.blob_id)
        .await
        .unwrap();
    let mut live_blob_active: aster_drive_model::entities::file_blob::ActiveModel =
        live_blob.clone().into();
    live_blob_active.ref_count = Set(7);
    live_blob_active.updated_at = Set(Utc::now());
    live_blob_active.update(state.writer_db()).await.unwrap();

    let version_hash = "b".repeat(64);
    let version_blob = create_blob(
        &state,
        &version_hash,
        "versions/version-only.bin",
        b"version blob",
        9,
    )
    .await;
    let history = revision_repo::find_history_by_file_id(state.writer_db(), live_file.id)
        .await
        .unwrap();
    let version_txn = aster_forge_db::transaction::begin_write(state.writer_db())
        .await
        .unwrap();
    revision_repo::append(
        &version_txn,
        live_file.id,
        history.current_revision_id,
        revision_repo::NewRevision {
            blob_id: version_blob.id,
            logical_size: version_blob.size,
            mime_type: "application/octet-stream",
            content_sha256: Some(&version_hash),
            creator_user_id: Some(user.id),
            creator_display_name: &user.username,
            comment: None,
            reason: revision_repo::RevisionReason::Overwrite,
            created_at: Utc::now(),
            etag: None,
        },
    )
    .await
    .unwrap();
    aster_forge_db::transaction::commit(version_txn)
        .await
        .unwrap();
    let mut history_after = revision_repo::find_history_by_file_id(state.writer_db(), live_file.id)
        .await
        .unwrap()
        .into_active_model();
    history_after.current_revision_id = Set(history.current_revision_id);
    history_after.update(state.writer_db()).await.unwrap();

    let orphan_hash = "c".repeat(64);
    let orphan_path = "orphans/orphan.bin";
    let orphan_blob = create_blob(&state, &orphan_hash, orphan_path, b"orphan blob", 1).await;
    let orphan_thumb = thumb_path(&orphan_hash);
    driver.put(&orphan_thumb, b"thumb").await.unwrap();

    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();

    assert_eq!(stats.ref_count_fixed, 3);
    assert_eq!(stats.orphan_blobs_deleted, 1);

    let live_blob_after = file_repo::find_blob_by_id(state.writer_db(), live_blob.id)
        .await
        .unwrap();
    assert_eq!(live_blob_after.ref_count, 1);

    let version_blob_after = file_repo::find_blob_by_id(state.writer_db(), version_blob.id)
        .await
        .unwrap();
    assert_eq!(version_blob_after.ref_count, 1);

    assert!(
        file_repo::find_blob_by_id(state.writer_db(), orphan_blob.id)
            .await
            .is_err()
    );
    assert!(!driver.exists(orphan_path).await.unwrap());
    assert!(!driver.exists(&orphan_thumb).await.unwrap());
}

#[actix_web::test]
async fn test_reconcile_blob_state_processes_all_batches_without_skipping() {
    use aster_drive::services::ops::maintenance;
    use aster_drive_model::entities::file_blob::Entity as FileBlob;

    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();

    for i in 0..1001u64 {
        let hash = format!("{i:064x}");
        let storage_path = format!("paging/blob-{i:04}.bin");
        create_blob(&state, &hash, &storage_path, b"x", 1).await;
    }

    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();

    assert_eq!(stats.ref_count_fixed, 1001);
    assert_eq!(stats.orphan_blobs_deleted, 1001);
    assert_eq!(FileBlob::find().count(state.writer_db()).await.unwrap(), 0);
    assert!(!driver.exists("paging/blob-0000.bin").await.unwrap());
    assert!(!driver.exists("paging/blob-1000.bin").await.unwrap());
}

#[actix_web::test]
async fn test_reconcile_blob_state_skips_fresh_cleanup_claim() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let storage_path = "claims/fresh.bin";
    let blob = create_blob(
        &state,
        &"d".repeat(64),
        storage_path,
        b"fresh cleanup claim",
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT,
    )
    .await;

    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();

    assert_eq!(stats.ref_count_fixed, 0);
    assert_eq!(stats.orphan_blobs_deleted, 0);
    let reloaded_blob = file_repo::find_blob_by_id(state.writer_db(), blob.id)
        .await
        .unwrap();
    assert_eq!(
        reloaded_blob.ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
    assert!(driver.exists(storage_path).await.unwrap());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_reconcile_blob_state_recovers_stale_cleanup_claim() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let storage_path = "claims/stale.bin";
    let blob = create_blob(
        &state,
        &"e".repeat(64),
        storage_path,
        b"stale cleanup claim",
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT,
    )
    .await;
    let mut active: aster_drive_model::entities::file_blob::ActiveModel = blob.clone().into();
    active.updated_at = Set(Utc::now() - Duration::minutes(11));
    active.update(state.writer_db()).await.unwrap();

    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();

    assert_eq!(
        stats.ref_count_fixed, 0,
        "cleanup retries never reopen a claimed generation for adoption"
    );
    assert_eq!(stats.orphan_blobs_deleted, 1);
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .is_err()
    );
    assert!(!driver.exists(storage_path).await.unwrap());
}

#[cfg(unix)]
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_purge_keeps_blob_row_when_storage_delete_fails_then_maintenance_retries() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::{files::file, ops::maintenance};

    let state = common::setup().await;
    let user = common::create_test_account(&state, "maintuser4", "maint4@test.com", "password123")
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();

    let file = store_test_file(&state, user.id, "retry.txt", b"retry blob").await;
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();

    let object_parent = std::path::Path::new(&common::local_policy_base_path(&policy))
        .join(blob.storage_path_for_connector().expect("stored blob path"))
        .parent()
        .unwrap()
        .to_path_buf();
    let _guard = DirModeGuard::set_read_only(object_parent);

    file::purge(&state, file.id, user.id).await.unwrap();

    assert!(
        file_repo::find_by_id(state.writer_db(), file.id)
            .await
            .is_err()
    );
    let blob_after_purge = file_repo::find_blob_by_id(state.writer_db(), blob.id)
        .await
        .unwrap();
    assert_eq!(
        blob_after_purge.ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
    assert!(
        driver
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .unwrap()
    );

    let age_claim = |blob: aster_drive_model::entities::file_blob::Model| {
        let mut retry: aster_drive_model::entities::file_blob::ActiveModel = blob.into();
        retry.updated_at = Set(Utc::now() - Duration::minutes(11));
        retry
    };
    age_claim(blob_after_purge)
        .update(state.writer_db())
        .await
        .unwrap();

    // While the object still cannot be deleted, the sweep reports the blob as
    // failed rather than silently skipping it (#795 review).
    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();
    assert_eq!(stats.orphan_blobs_deleted, 0);
    assert_eq!(stats.failed_blobs, 1);

    drop(_guard);
    age_claim(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .unwrap(),
    )
    .update(state.writer_db())
    .await
    .unwrap();

    let stats = maintenance::reconcile_blob_state(&state).await.unwrap();

    assert_eq!(stats.orphan_blobs_deleted, 1);
    assert_eq!(stats.failed_blobs, 0);
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .is_err()
    );
    assert!(
        !driver
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .unwrap()
    );
}

#[actix_web::test]
async fn test_purge_releases_all_versioned_storage_used() {
    use aster_drive::db::repository::{revision_repo, user_repo};
    use aster_drive::services::files::file;
    use aster_drive_model::entities::{file_revision, file_revision_history};
    use sea_orm::{ColumnTrait, QueryFilter};

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintquota1", "maintquota1@test.com", "password123")
            .await
            .unwrap();

    let initial_bytes = b"first-version";
    let updated_bytes = b"second-version-kept";
    let file = store_test_file(&state, user.id, "quota-purge.txt", initial_bytes).await;

    file::update_content(
        &state,
        file.id,
        user.id,
        actix_web::web::Bytes::from_static(updated_bytes),
        None,
    )
    .await
    .unwrap();

    let before_purge = user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
        .await
        .unwrap();
    assert_eq!(
        before_purge.storage_used,
        initial_bytes.len() as i64 + updated_bytes.len() as i64
    );
    let history_before = revision_repo::find_history_by_file_id(state.writer_db(), file.id)
        .await
        .unwrap();
    let revisions_before = revision_repo::find_by_file_id(state.writer_db(), file.id)
        .await
        .unwrap()
        .into_iter()
        .map(|revision| {
            (
                revision.id,
                revision.public_id,
                revision.sequence,
                revision.etag,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(revisions_before.len(), 2);

    file::purge(&state, file.id, user.id).await.unwrap();

    let after_purge = user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
        .await
        .unwrap();
    assert_eq!(after_purge.storage_used, 0);

    let history_after = file_revision_history::Entity::find_by_id(history_before.id)
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(history_after.public_id, history_before.public_id);
    assert!(history_after.file_id.is_none());
    assert!(history_after.current_revision_id.is_none());
    assert!(history_after.retired_at.is_some());
    let revisions_after = file_revision::Entity::find()
        .filter(file_revision::Column::HistoryId.eq(history_before.id))
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(revisions_after.len(), 2);
    assert_eq!(
        revisions_after
            .iter()
            .map(|revision| {
                (
                    revision.id,
                    revision.public_id.clone(),
                    revision.sequence,
                    revision.etag.clone(),
                )
            })
            .collect::<std::collections::BTreeSet<_>>(),
        revisions_before
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert!(revisions_after.iter().all(|revision| {
        revision.blob_id.is_none() && revision.retired_at.is_some() && revision.purged_at.is_some()
    }));
}

#[actix_web::test]
async fn test_batch_purge_releases_all_versioned_storage_used() {
    use aster_drive::db::repository::{file_repo, user_repo};
    use aster_drive::services::files::file;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "maintquota2", "maintquota2@test.com", "password123")
            .await
            .unwrap();

    let file_a_v1 = b"alpha-version-one";
    let file_a_v2 = b"alpha-version-two-long";
    let file_b_v1 = b"beta-version-one";
    let file_b_v2 = b"beta-version-two-even-longer";

    let file_a = store_test_file(&state, user.id, "quota-a.txt", file_a_v1).await;
    let file_b = store_test_file(&state, user.id, "quota-b.txt", file_b_v1).await;

    file::update_content(
        &state,
        file_a.id,
        user.id,
        actix_web::web::Bytes::from_static(file_a_v2),
        None,
    )
    .await
    .unwrap();
    file::update_content(
        &state,
        file_b.id,
        user.id,
        actix_web::web::Bytes::from_static(file_b_v2),
        None,
    )
    .await
    .unwrap();

    let before_purge = user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
        .await
        .unwrap();
    assert_eq!(
        before_purge.storage_used,
        (file_a_v1.len() + file_a_v2.len() + file_b_v1.len() + file_b_v2.len()) as i64
    );

    let files = file_repo::find_by_ids(state.writer_db(), &[file_a.id, file_b.id])
        .await
        .unwrap();
    let purged = file::batch_purge(&state, files, user.id).await.unwrap();
    assert_eq!(purged, 2);

    let after_purge = user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
        .await
        .unwrap();
    assert_eq!(after_purge.storage_used, 0);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_integrity_audit_detects_storage_and_tree_inconsistencies() {
    use aster_drive::db::repository::{file_repo, folder_repo, revision_repo, user_repo};
    use aster_drive::services::ops::integrity;
    use aster_drive_model::entities::{
        file, file_blob, file_revision, file_revision_history, folder,
    };

    let state = common::setup().await;
    let user = common::create_test_account(&state, "audituser1", "audit1@test.com", "password123")
        .await
        .unwrap();
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();

    let live_file = store_test_file(&state, user.id, "audit.txt", b"audit blob").await;
    let live_blob = file_repo::find_blob_by_id(state.writer_db(), live_file.blob_id)
        .await
        .unwrap();
    assert!(
        integrity::audit_revision_ledger(state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );

    let persisted_file = file::Entity::find_by_id(live_file.id)
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    let mut mismatched_file: file::ActiveModel = persisted_file.into();
    mismatched_file.size = Set(live_file.size + 1);
    mismatched_file.update(state.writer_db()).await.unwrap();
    let ledger_issues = integrity::audit_revision_ledger(state.writer_db())
        .await
        .unwrap();
    assert!(ledger_issues.iter().any(|issue| {
        issue.file_id == Some(live_file.id)
            && issue.detail == "files projection does not match current revision"
    }));

    let history = revision_repo::find_history_by_file_id(state.writer_db(), live_file.id)
        .await
        .unwrap();
    let current_id = history.current_revision_id.unwrap();
    let mut current: file_revision::ActiveModel = file_revision::Entity::find_by_id(current_id)
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap()
        .into();
    current.predecessor_revision_id = Set(Some(999_999));
    current.update(state.writer_db()).await.unwrap();
    let ledger_issues = integrity::audit_revision_ledger(state.writer_db())
        .await
        .unwrap();
    assert!(ledger_issues.iter().any(|issue| {
        issue.revision_id == Some(current_id) && issue.detail == "predecessor pointer is dangling"
    }));

    let mut dangling_history: file_revision_history::ActiveModel = history.into();
    dangling_history.current_revision_id = Set(Some(999_998));
    dangling_history.update(state.writer_db()).await.unwrap();
    let ledger_issues = integrity::audit_revision_ledger(state.writer_db())
        .await
        .unwrap();
    assert!(ledger_issues.iter().any(|issue| {
        issue.file_id == Some(live_file.id) && issue.detail == "history current pointer is dangling"
    }));

    let mut user_active: aster_drive_model::entities::user::ActiveModel =
        user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
            .await
            .unwrap()
            .into();
    user_active.storage_used = Set(999);
    user_active.update(state.writer_db()).await.unwrap();

    let mut blob_active: file_blob::ActiveModel = live_blob.clone().into();
    blob_active.ref_count = Set(7);
    blob_active.updated_at = Set(Utc::now());
    blob_active.update(state.writer_db()).await.unwrap();

    driver
        .delete(
            live_blob
                .storage_path_for_connector()
                .expect("stored blob path"),
        )
        .await
        .unwrap();
    driver.put("stray/untracked.bin", b"stray").await.unwrap();

    let orphan_thumb_hash = "d".repeat(64);
    driver
        .put(&current_thumb_path(&orphan_thumb_hash), b"thumb")
        .await
        .unwrap();
    let live_thumb_path = current_thumb_path(&live_blob.hash);
    driver.put(&live_thumb_path, b"live thumb").await.unwrap();
    let virtual_empty_txn = aster_forge_db::transaction::begin_write(state.writer_db())
        .await
        .unwrap();
    let virtual_empty = file_repo::find_or_create_virtual_empty_blob(
        &virtual_empty_txn,
        file_blob::Model::EMPTY_SHA256,
        policy.id,
    )
    .await
    .unwrap()
    .model;
    aster_forge_db::transaction::commit(virtual_empty_txn)
        .await
        .unwrap();
    let virtual_empty_orphan_thumb = current_thumb_path(&virtual_empty.hash);
    driver
        .put(&virtual_empty_orphan_thumb, b"legacy virtual-empty thumb")
        .await
        .unwrap();

    let now = Utc::now();
    common::set_foreign_key_checks(state.writer_db(), false)
        .await
        .unwrap();
    let dangling_folder = folder_repo::create(
        state.writer_db(),
        folder::ActiveModel {
            name: Set("dangling".to_string()),
            parent_id: Set(Some(999_999)),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    common::set_foreign_key_checks(state.writer_db(), true)
        .await
        .unwrap();

    let cycle_a = folder_repo::create(
        state.writer_db(),
        folder::ActiveModel {
            name: Set("cycle-a".to_string()),
            parent_id: Set(None),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let cycle_b = folder_repo::create(
        state.writer_db(),
        folder::ActiveModel {
            name: Set("cycle-b".to_string()),
            parent_id: Set(Some(cycle_a.id)),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let mut cycle_a_active: folder::ActiveModel = cycle_a.clone().into();
    cycle_a_active.parent_id = Set(Some(cycle_b.id));
    cycle_a_active.updated_at = Set(Utc::now());
    cycle_a_active.update(state.writer_db()).await.unwrap();

    let usage_drifts = integrity::audit_storage_usage(state.writer_db())
        .await
        .unwrap();
    assert!(usage_drifts.iter().any(|drift| {
        drift.owner_kind == integrity::StorageOwnerKind::User
            && drift.owner_id == user.id
            && drift.recorded_bytes == 999
    }));

    let blob_drifts = integrity::audit_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    assert!(blob_drifts.iter().any(|drift| {
        drift.blob_id == live_blob.id
            && drift.recorded_ref_count == 7
            && drift.actual_ref_count == 2
    }));

    let storage_report = integrity::audit_storage_objects(
        state.writer_db(),
        state.driver_registry.as_ref(),
        None,
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
    )
    .await
    .unwrap();
    assert!(
        storage_report
            .missing_blob_objects
            .iter()
            .any(|issue| issue.blob_id == Some(live_blob.id))
    );
    assert!(
        storage_report
            .missing_blob_objects
            .iter()
            .all(|issue| issue.blob_id != Some(virtual_empty.id)),
        "virtual-empty blobs must not be audited as missing connector objects"
    );
    assert!(
        storage_report
            .untracked_objects
            .iter()
            .any(|issue| issue.path == "stray/untracked.bin")
    );
    assert!(
        storage_report
            .orphan_thumbnails
            .iter()
            .any(|issue| issue.path == current_thumb_path(&orphan_thumb_hash))
    );
    assert!(
        storage_report
            .orphan_thumbnails
            .iter()
            .any(|issue| issue.path == virtual_empty_orphan_thumb)
    );
    assert!(
        storage_report
            .orphan_thumbnails
            .iter()
            .all(|issue| issue.path != live_thumb_path),
        "known thumbnail path must not be reported as orphan"
    );

    let bounded_storage_report = integrity::audit_storage_objects_with_finding_limit(
        state.writer_db(),
        state.driver_registry.as_ref(),
        None,
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
        Some(0),
    )
    .await
    .unwrap();
    assert!(bounded_storage_report.findings_truncated);
    assert!(bounded_storage_report.missing_blob_objects.is_empty());
    assert!(bounded_storage_report.untracked_objects.is_empty());
    assert!(bounded_storage_report.orphan_thumbnails.is_empty());
    assert!(bounded_storage_report.missing_blob_objects_total > 0);
    assert!(bounded_storage_report.untracked_objects_total > 0);
    assert!(bounded_storage_report.orphan_thumbnails_total > 0);

    let folder_issues = integrity::audit_folder_tree(state.writer_db())
        .await
        .unwrap();
    assert!(folder_issues.iter().any(|issue| {
        issue.kind == integrity::FolderTreeIssueKind::MissingParent
            && issue.folder_id == dangling_folder.id
    }));
    assert!(
        folder_issues
            .iter()
            .any(|issue| issue.kind == integrity::FolderTreeIssueKind::Cycle)
    );

    let usage_summary = integrity::audit_storage_usage_with_limit(state.writer_db(), 0)
        .await
        .unwrap();
    assert_eq!(usage_summary.samples.len(), 0);
    assert_eq!(usage_summary.total, 1);
    let ref_summary = integrity::audit_blob_ref_counts_with_limit(state.writer_db(), None, 0)
        .await
        .unwrap();
    assert_eq!(ref_summary.samples.len(), 0);
    assert!(ref_summary.total >= 1);
    let ledger_summary = integrity::audit_revision_ledger_with_limit(state.writer_db(), 0)
        .await
        .unwrap();
    assert_eq!(ledger_summary.samples.len(), 0);
    assert!(ledger_summary.total >= 1);

    let bounded_folder_report = integrity::audit_folder_tree_with_limit(state.writer_db(), 1)
        .await
        .unwrap();
    assert!(bounded_folder_report.total >= 2);
    assert_eq!(bounded_folder_report.samples.len(), 1);

    let other_user = common::create_test_account(
        &state,
        "audituser1-other",
        "audit1-other@test.com",
        "password123",
    )
    .await
    .unwrap();
    let foreign_parent = folder_repo::create(
        state.writer_db(),
        folder::ActiveModel {
            name: Set("foreign-parent".to_string()),
            parent_id: Set(None),
            team_id: Set(None),
            owner_user_id: Set(Some(other_user.id)),
            created_by_user_id: Set(Some(other_user.id)),
            created_by_username: Set(other_user.username.clone()),
            policy_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let cross_scope_child = folder_repo::create(
        state.writer_db(),
        folder::ActiveModel {
            name: Set("cross-scope-child".to_string()),
            parent_id: Set(Some(foreign_parent.id)),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let folder_issues = integrity::audit_folder_tree(state.writer_db())
        .await
        .unwrap();
    assert!(folder_issues.iter().any(|issue| {
        issue.kind == integrity::FolderTreeIssueKind::CrossScopeParent
            && issue.folder_id == cross_scope_child.id
            && issue.parent_id == Some(foreign_parent.id)
    }));
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_integrity_fix_repairs_storage_usage_and_blob_ref_counts() {
    use aster_drive::db::repository::{file_repo, user_repo};
    use aster_drive::services::ops::integrity;
    use aster_drive_model::entities::file_blob;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "audituser2", "audit2@test.com", "password123")
        .await
        .unwrap();
    let file = store_test_file(&state, user.id, "repair.txt", b"repair blob").await;
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();

    let mut user_active: aster_drive_model::entities::user::ActiveModel =
        user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
            .await
            .unwrap()
            .into();
    user_active.storage_used = Set(0);
    user_active.update(state.writer_db()).await.unwrap();

    let mut blob_active: file_blob::ActiveModel = blob.clone().into();
    blob_active.ref_count = Set(0);
    blob_active.updated_at = Set(Utc::now());
    blob_active.update(state.writer_db()).await.unwrap();

    let usage_drifts = integrity::audit_storage_usage(state.writer_db())
        .await
        .unwrap();
    assert_eq!(usage_drifts.len(), 1);
    integrity::repair_storage_usage(state.writer_db())
        .await
        .unwrap();
    assert!(
        integrity::audit_storage_usage(state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );

    let blob_drifts = integrity::audit_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    assert_eq!(blob_drifts.len(), 1);
    integrity::repair_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    assert!(
        integrity::audit_blob_ref_counts(state.writer_db(), None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_repair_recounts_after_a_concurrent_upload_commits() {
    use aster_drive::db::repository::user_repo;
    use aster_drive::services::ops::integrity;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let state = common::setup_with_pool_size(4).await;
    if state.writer_db().get_database_backend() == sea_orm::DbBackend::Sqlite {
        eprintln!(
            "concurrent quota interleaving requires PostgreSQL/MySQL; SQLite has one writer connection"
        );
        return;
    }
    let user =
        common::create_test_account(&state, "quotarace", "quotarace@example.com", "pass1234")
            .await
            .unwrap();
    store_test_file(&state, user.id, "first.txt", b"first").await;
    aster_drive::db::repository::account_profile_repo::set_storage_used(
        state.writer_db(),
        user.id,
        0,
    )
    .await
    .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let paused = Arc::new(AtomicBool::new(false));
    let gate = paused.clone();
    let mut db = state.writer_db().clone();
    db.set_metric_callback(move |info| {
        let sql = info.statement.sql.to_ascii_lowercase();
        if sql.contains("sum(")
            && sql.contains("files")
            && !sql.contains("file_revisions")
            && !gate.swap(true, Ordering::SeqCst)
        {
            entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
        }
    });
    // Keep the synchronous metric gate off the runtime's worker threads. The
    // observed connection is private to repair; uploads use the unobserved clone.
    let handle = tokio::runtime::Handle::current();
    let repair = std::thread::spawn(move || {
        handle.block_on(async move { integrity::repair_storage_usage(&db).await })
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), entered_rx)
        .await
        .unwrap()
        .unwrap();
    let upload = store_test_file(&state, user.id, "later.txt", b"later upload").await;
    release_tx.send(()).unwrap();
    assert!(repair.join().unwrap().is_ok());
    assert!(paused.load(Ordering::SeqCst));
    assert_eq!(upload.size, 12);
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
            .await
            .unwrap()
            .storage_used,
        17,
        "reconciliation must lock then recount current files, not replace a charge with a pre-lock total"
    );
    assert!(
        integrity::audit_storage_usage(state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn healthy_quota_repair_keeps_query_count_constant_with_more_owners() {
    use aster_drive::services::ops::integrity;
    use aster_drive_model::{
        entities::user,
        types::{UserRole, UserStatus},
    };
    use std::sync::{Arc, Mutex};
    let mut count = None;
    for owners in [1, 64] {
        let state = common::setup().await;
        for i in 0..owners {
            user::ActiveModel {
                username: Set(format!("healthy-{i}")),
                email: Set(format!("healthy-{i}@example.com")),
                password_hash: Set("unused".into()),
                role: Set(UserRole::User),
                status: Set(UserStatus::Active),
                storage_used: Set(0),
                storage_quota: Set(0),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(state.writer_db())
            .await
            .unwrap();
        }
        let observed = Arc::new(Mutex::new(Vec::new()));
        let queries = observed.clone();
        let mut db = state.writer_db().clone();
        db.set_metric_callback(move |info| {
            queries.lock().unwrap().push(info.statement.sql.clone())
        });
        assert_eq!(integrity::repair_storage_usage(&db).await.unwrap(), 0);
        let queries = observed.lock().unwrap();
        assert!(queries.iter().all(|sql| !sql.starts_with("UPDATE")));
        match count {
            Some(previous) => assert_eq!(
                queries.len(),
                previous,
                "healthy pages must not run one recount per owner"
            ),
            None => count = Some(queries.len()),
        }
        eprintln!("healthy_quota_owners={owners} queries={}", queries.len());
    }
}

#[tokio::test]
async fn quota_repair_reconciles_team_and_personal_owners_even_above_quota() {
    use aster_drive::db::repository::{file_repo, team_repo, user_repo};
    use aster_drive::services::{ops::integrity, workspace::team};

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "quotateam", "quotateam@example.com", "pass1234")
            .await
            .unwrap();
    let team = team::create_team(
        &state,
        user.id,
        team::CreateTeamInput {
            name: "Quota repair team".into(),
            description: None,
        },
    )
    .await
    .unwrap();
    let stored = store_test_file(&state, user.id, "team.txt", b"team contents").await;
    // Simulate an owner migration whose counters were left out of sync.
    let mut file = file_repo::find_by_id(state.writer_db(), stored.id)
        .await
        .unwrap()
        .into_active_model();
    file.owner_user_id = Set(None);
    file.team_id = Set(Some(team.id));
    file.update(state.writer_db()).await.unwrap();
    let mut active = team_repo::find_by_id(state.writer_db(), team.id)
        .await
        .unwrap()
        .into_active_model();
    active.storage_quota = Set(1);
    active.storage_used = Set(99);
    let team = active.update(state.writer_db()).await.unwrap();

    assert_eq!(
        integrity::repair_storage_usage(state.writer_db())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        team_repo::find_by_id(state.writer_db(), team.id)
            .await
            .unwrap()
            .storage_used,
        13
    );
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), state.account_store(), user.id)
            .await
            .unwrap()
            .storage_used,
        0
    );
    assert_eq!(
        integrity::repair_storage_usage(state.writer_db())
            .await
            .unwrap(),
        0
    );
}

#[actix_web::test]
async fn test_integrity_ref_count_repair_recounts_after_audited_snapshot() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::ops::integrity;
    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let mut policy_update: aster_drive_model::entities::storage_policy::ActiveModel =
        policy.clone().into();
    policy_update.storage_config = Set(common::with_local_content_dedup(&policy, true));
    policy_update.update(state.writer_db()).await.unwrap();
    state
        .driver_registry()
        .reload_policy_snapshot(&state.policy_snapshot, state.writer_db())
        .await
        .unwrap();
    let user =
        common::create_test_account(&state, "freshrepair", "freshrepair@test.com", "password123")
            .await
            .unwrap();
    let first = store_test_file(&state, user.id, "first.txt", b"fresh reference truth").await;
    file_repo::set_blob_ref_count(state.writer_db(), first.blob_id, 0)
        .await
        .unwrap();
    let snapshot = integrity::audit_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    assert_eq!(snapshot[0].actual_ref_count, 1);

    // A later successful publication changes the truth after doctor produced its report.
    let second = store_test_file(&state, user.id, "second.txt", b"fresh reference truth").await;
    assert_eq!(first.blob_id, second.blob_id);
    integrity::repair_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    let current = file_repo::find_blob_by_id(state.writer_db(), first.blob_id)
        .await
        .unwrap();
    assert_eq!(
        current.ref_count, 2,
        "repair must recount under the blob lock instead of writing the old audit count"
    );
    assert!(
        integrity::audit_blob_ref_counts(state.writer_db(), None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_integrity_ref_count_repair_preserves_cleanup_claims() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::ops::integrity;
    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let now = Utc::now();
    let blob = aster_drive_model::entities::file_blob::ActiveModel {
        hash: Set("repair-cleanup-claim".to_string()),
        size: Set(1),
        policy_id: Set(policy.id),
        storage_path: Set(Some("files/claim".to_string())),
        ref_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    file_repo::set_blob_ref_count(state.writer_db(), blob.id, 0)
        .await
        .unwrap();
    assert!(
        file_repo::claim_blob_cleanup(state.writer_db(), blob.id)
            .await
            .unwrap()
    );
    integrity::repair_blob_ref_counts(state.writer_db(), None)
        .await
        .unwrap();
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .unwrap()
            .ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
    assert_eq!(
        integrity::repair_blob_ref_counts(state.writer_db(), None)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .unwrap()
            .ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
}

#[actix_web::test]
async fn test_integrity_storage_scan_bounds_path_batch_and_keeps_exact_totals() {
    use aster_drive::services::ops::integrity::{
        self, StorageObjectFinding, StorageObjectFindingSink,
    };

    struct FindingCollector(usize);

    impl StorageObjectFindingSink for FindingCollector {
        fn record(&mut self, _finding: StorageObjectFinding) -> aster_drive::errors::Result<()> {
            self.0 += 1;
            Ok(())
        }
    }

    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    for index in 0..300 {
        driver
            .put(&format!("bounded-untracked/{index:04}.bin"), b"stray")
            .await
            .unwrap();
    }

    let report = integrity::audit_storage_objects_with_finding_limit(
        state.writer_db(),
        state.driver_registry.as_ref(),
        Some(policy.id),
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
        Some(5),
    )
    .await
    .unwrap();

    assert_eq!(report.untracked_objects.len(), 5);
    assert!(report.untracked_objects_total >= 300);
    assert!(report.findings_truncated);
    assert!(report.peak_path_batch <= 256);

    let mut collector = FindingCollector(0);
    let streamed = integrity::audit_storage_objects_with_sink(
        state.writer_db(),
        state.driver_registry.as_ref(),
        Some(policy.id),
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
        &mut collector,
    )
    .await
    .unwrap();
    assert_eq!(collector.0, streamed.untracked_objects_total);
    assert_eq!(
        report.untracked_objects_total,
        streamed.untracked_objects_total
    );
    assert_eq!(streamed.missing_blob_objects.len(), 0);
    assert_eq!(streamed.untracked_objects.len(), 0);
}

/// #787 gap 4: one blob whose reconcile fails with a database error is
/// logged and counted; the sweep still repairs and cleans the next blob.
#[actix_web::test]
async fn test_reconcile_blob_state_continues_past_a_failing_blob() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::ops::maintenance;

    let state = common::setup().await;
    let policy = default_policy(&state).await;
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let failing = create_blob(&state, &"d".repeat(64), "sweep/failing.bin", b"x", 3).await;
    let healthy = create_blob(&state, &"e".repeat(64), "sweep/healthy.bin", b"y", 3).await;
    assert!(failing.id < healthy.id, "the failing blob is reached first");
    common::install_failing_trigger(
        state.writer_db(),
        "reject_blob_sweep_update",
        "UPDATE",
        "file_blobs",
        &format!("OLD.id = {}", failing.id),
    )
    .await;

    let stats = maintenance::reconcile_blob_state(&state)
        .await
        .expect("a per-blob failure must not fail the sweep");

    assert_eq!(stats.failed_blobs, 1);
    assert_eq!(stats.ref_count_fixed, 1);
    assert_eq!(stats.orphan_blobs_deleted, 1);
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), failing.id)
            .await
            .unwrap()
            .ref_count,
        3
    );
    assert!(driver.exists("sweep/failing.bin").await.unwrap());
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), healthy.id)
            .await
            .is_err()
    );
    assert!(!driver.exists("sweep/healthy.bin").await.unwrap());
}

/// #787 gap 4: the expired upload-session sweep keeps going when moving one
/// stale assembling session to failed hits a database error.
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn test_expired_upload_sweep_continues_past_a_failing_session() {
    use aster_drive::db::repository::upload_session_repo;
    use aster_drive_model::types::UploadSessionStatus;
    use sea_orm::ConnectionTrait;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "sweepuser", "sweep@test.com", "password123")
        .await
        .unwrap();
    // The sweep visits sessions by expiry, so the failing one comes first.
    for (upload_id, expired_hours) in [("a-sweep-failing", 3), ("b-sweep-healthy", 2)] {
        create_upload_session(
            &state,
            user.id,
            UploadSessionSpec::new(
                upload_id,
                UploadSessionStatus::Assembling,
                Utc::now() - Duration::hours(expired_hours),
            ),
        )
        .await;
    }
    // Both assembly leases are stale.
    state
        .writer_db()
        .execute_unprepared(
            "UPDATE upload_sessions SET updated_at = '2020-01-01 00:00:00' \
             WHERE id IN ('a-sweep-failing', 'b-sweep-healthy')",
        )
        .await
        .unwrap();
    common::install_failing_trigger(
        state.writer_db(),
        "reject_upload_sweep_update",
        "UPDATE",
        "upload_sessions",
        "OLD.id = 'a-sweep-failing'",
    )
    .await;

    let error = aster_drive::services::files::upload::cleanup_expired(&state)
        .await
        .expect_err("the run reports the failed session after finishing the sweep");
    assert!(
        error.to_string().contains("cleaned 1 sessions and left 1"),
        "{error}"
    );
    assert!(
        upload_session_repo::find_by_id(state.writer_db(), "b-sweep-healthy")
            .await
            .is_err()
    );
    let kept = upload_session_repo::find_by_id(state.writer_db(), "a-sweep-failing")
        .await
        .expect("the failing session stays for the next run");
    assert_eq!(kept.status, UploadSessionStatus::Assembling);
}
