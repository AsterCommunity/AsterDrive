use aster_forge_utils::time::{SystemClock, TimeSource as _};
use std::collections::HashSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use tokio::io::{AsyncRead, empty};

use super::*;
use crate::config::{Config, RuntimeConfig};
use crate::db::repository::file_repo;
use crate::runtime::PrimaryAppState;
use crate::services::files::file::deletion::blob_cleanup::BlobCleanupOutcome;
use crate::services::mail::sender;
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::storage::{DriverRegistry, PolicySnapshot};
use aster_drive_model::entities::{file, file_blob, storage_policy, user};
use aster_drive_model::types::{UserRole, UserStatus};
use aster_drive_storage::{BlobMetadata, StorageDriver};
use aster_forge_cache as cache;
use aster_forge_cache::CacheConfig;
use aster_forge_db::DatabaseConfig;

#[derive(Clone, Default)]
struct TrackingDeleteDriver {
    objects: Arc<Mutex<HashSet<String>>>,
    fail_delete_paths: Arc<Mutex<HashSet<String>>>,
    delete_attempts: Arc<Mutex<Vec<String>>>,
    delete_calls: Arc<AtomicUsize>,
}

#[derive(Default)]
struct CleanupMetrics(Mutex<Vec<(aster_drive_metrics::CleanupOutcome, u64)>>);

impl aster_drive_metrics::MetricsRecorder for CleanupMetrics {
    fn enabled(&self) -> bool {
        true
    }

    fn blob_cleanup(&self, outcome: aster_drive_metrics::CleanupOutcome, bytes: u64) {
        self.0.lock().unwrap().push((outcome, bytes));
    }
}

#[tokio::test]
async fn cleanup_metrics_distinguish_failed_retry_and_retire_backing_bytes_once() {
    let (mut state, _user, policy, driver) = build_deletion_test_state().await;
    let metrics = Arc::new(CleanupMetrics::default());
    state.metrics = metrics.clone();
    let blob = create_blob(
        state.writer_db(),
        policy.id,
        "files/metrics-retry.bin",
        9,
        0,
    )
    .await;
    let path = blob.storage_path.as_deref().unwrap();
    driver.insert_object(path);
    driver.fail_delete_for(path);
    assert_eq!(
        cleanup_unreferenced_blob(&state, &blob).await,
        BlobCleanupOutcome::Failed
    );
    assert_eq!(
        crate::db::repository::observability_repo::blob_backlog(state.writer_db())
            .await
            .unwrap()
            .count,
        1
    );
    driver.fail_delete_paths.lock().unwrap().remove(path);
    let mut retry: file_blob::ActiveModel = file_repo::find_blob_by_id(state.writer_db(), blob.id)
        .await
        .unwrap()
        .into();
    retry.updated_at = Set(SystemClock.now() - chrono::Duration::minutes(11));
    retry.update(state.writer_db()).await.unwrap();

    assert_eq!(
        cleanup_unreferenced_blob(&state, &blob).await,
        BlobCleanupOutcome::Cleaned
    );
    assert_eq!(
        crate::db::repository::observability_repo::blob_backlog(state.writer_db())
            .await
            .unwrap()
            .count,
        0
    );
    let _ = cleanup_unreferenced_blob(&state, &blob).await;
    assert_eq!(
        *metrics.0.lock().unwrap(),
        vec![
            (aster_drive_metrics::CleanupOutcome::Failure, 0),
            (aster_drive_metrics::CleanupOutcome::Deleted, 9),
        ]
    );
}

#[tokio::test]
async fn cleanup_pending_interval_survives_retries_and_resets_only_after_referencing() {
    let (state, _user, policy, _driver) = build_deletion_test_state().await;
    let db = state.writer_db();
    let blob = create_blob(db, policy.id, "files/pending-interval.bin", 9, 2).await;
    assert!(blob.cleanup_pending_since.is_none());
    file_repo::decrement_blob_ref_counts_by(
        db,
        &[(blob.id, 1)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since
            .is_none()
    );
    file_repo::decrement_blob_ref_counts_by(
        db,
        &[(blob.id, 1)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    let pending = file_repo::find_blob_by_id(db, blob.id)
        .await
        .unwrap()
        .cleanup_pending_since
        .unwrap();
    assert!(
        file_repo::claim_blob_cleanup(
            db,
            blob.id,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );
    assert!(
        file_repo::set_blob_ref_count(
            db,
            blob.id,
            0,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );
    file_repo::decrement_blob_ref_counts_by(
        db,
        &[(blob.id, 1)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    file_repo::set_blob_ref_count(
        db,
        blob.id,
        0,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    file_repo::set_blob_ref_count(
        db,
        blob.id,
        0,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since,
        Some(pending)
    );
    file_repo::increment_blob_ref_count(
        db,
        blob.id,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since
            .is_none()
    );
    file_repo::increment_blob_ref_count_by(
        db,
        blob.id,
        2,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    file_repo::increment_blob_ref_counts_by(
        db,
        &[(blob.id, 2)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    file_repo::decrement_blob_ref_counts_by(
        db,
        &[(blob.id, 4)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since
            .is_none()
    );
    file_repo::decrement_blob_ref_counts_by(
        db,
        &[(blob.id, 1)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    let pending_again = file_repo::find_blob_by_id(db, blob.id)
        .await
        .unwrap()
        .cleanup_pending_since
        .unwrap();
    assert!(pending_again >= pending);
    file_repo::increment_blob_ref_counts_by(
        db,
        &[(blob.id, 1)],
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since
            .is_none()
    );
    file_repo::set_blob_ref_count(
        db,
        blob.id,
        0,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .cleanup_pending_since
            .is_some()
    );
}

impl TrackingDeleteDriver {
    fn insert_object(&self, path: &str) {
        self.objects
            .lock()
            .expect("tracking delete driver lock should succeed")
            .insert(path.to_string());
    }

    fn fail_delete_for(&self, path: &str) {
        self.fail_delete_paths
            .lock()
            .expect("tracking delete driver lock should succeed")
            .insert(path.to_string());
    }

    fn delete_calls(&self) -> usize {
        self.delete_calls.load(Ordering::SeqCst)
    }

    fn delete_attempts(&self) -> Vec<String> {
        self.delete_attempts
            .lock()
            .expect("tracking delete driver lock should succeed")
            .clone()
    }

    fn contains(&self, path: &str) -> bool {
        self.objects
            .lock()
            .expect("tracking delete driver lock should succeed")
            .contains(path)
    }
}

#[async_trait]
impl StorageDriver for TrackingDeleteDriver {
    async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
        self.insert_object(path);
        Ok(path.to_string())
    }

    async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    async fn get_stream(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
        Ok(Box::new(empty()))
    }

    async fn delete(&self, path: &str) -> aster_drive_storage::Result<()> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        self.delete_attempts
            .lock()
            .expect("tracking delete driver lock should succeed")
            .push(path.to_string());
        if self
            .fail_delete_paths
            .lock()
            .expect("tracking delete driver lock should succeed")
            .contains(path)
        {
            return Err(aster_drive_storage::StorageError::new(
                aster_drive_storage::StorageErrorKind::Transient,
                format!("forced delete failure for {path}"),
            ));
        }
        self.objects
            .lock()
            .expect("tracking delete driver lock should succeed")
            .remove(path);
        Ok(())
    }

    async fn exists(&self, path: &str) -> aster_drive_storage::Result<bool> {
        Ok(self.contains(path))
    }

    async fn metadata(&self, path: &str) -> aster_drive_storage::Result<BlobMetadata> {
        Ok(BlobMetadata {
            size: if self.contains(path) { 1 } else { 0 },
            content_type: Some("application/octet-stream".to_string()),
        })
    }
}

async fn build_deletion_test_state() -> (
    PrimaryAppState,
    user::Model,
    storage_policy::Model,
    TrackingDeleteDriver,
) {
    let temp_root = std::env::temp_dir().join(format!(
        "asterdrive-deletion-service-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_root).expect("deletion test temp root should exist");

    let db = crate::db::connection::open(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("deletion test DB should connect")
    .writer()
    .clone();
    let forge_stores =
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

    let now = SystemClock.now();
    let mut policy = crate::storage::connectors::test_support::local_policy(
        temp_root.join("uploads").to_string_lossy().into_owned(),
    );
    policy.name = "Deletion Test Policy".to_string();
    policy.is_default = true;
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(&db)
        .await
        .expect("deletion test policy should insert");

    let user = user::ActiveModel {
        username: Set(format!("deletion-user-{}", uuid::Uuid::new_v4())),
        email: Set(format!("deletion-{}@example.com", uuid::Uuid::new_v4())),
        password_hash: Set("not-used".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("deletion test user should insert");

    let runtime_config = Arc::new(RuntimeConfig::new());
    let cache = cache::create_cache(
        &CacheConfig {
            ..Default::default()
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");
    let mut config = Config::default();
    config.server.temp_dir = temp_root.join(".tmp").to_string_lossy().into_owned();
    config.server.upload_temp_dir = temp_root.join(".uploads").to_string_lossy().into_owned();

    let driver = TrackingDeleteDriver::default();
    let driver_registry = Arc::new(
        DriverRegistry::noop(crate::storage::test_clock())
            .expect("built-in storage connector registry"),
    );
    driver_registry.insert_for_test(policy.id, Arc::new(driver.clone()));
    let policy_snapshot = Arc::new(PolicySnapshot::new());
    driver_registry
        .reload_policy_snapshot(&policy_snapshot, &db)
        .await
        .expect("policy snapshot should reload");

    let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
        crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );

    let state = PrimaryAppState {
        audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
        db_handles: aster_forge_db::DbHandles::single(db),
        forge_stores: forge_stores.clone(),
        rate_limiter: crate::runtime::test_support::memory_rate_limiter().await,
        driver_registry,
        runtime_config: runtime_config.clone(),
        policy_snapshot,
        config: Arc::new(config),
        cache,
        config_sync: aster_forge_config::ConfigSyncRuntime::disabled_for_test(
            crate::config::PRODUCT_NAMESPACE,
        ),
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        mail_sender: sender::runtime_sender(runtime_config),
        storage_change_bus,
        storage_event_streams: Default::default(),
        background_task_dispatch_wakeup: aster_forge_tasks::TaskWakeup::default(),
        remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(
            forge_stores.clock.clone(),
        ),
    };

    (state, user, policy, driver)
}

async fn create_blob(
    db: &sea_orm::DatabaseConnection,
    policy_id: i64,
    storage_path: &str,
    size: i64,
    ref_count: i32,
) -> file_blob::Model {
    let now = SystemClock.now();
    // Through the production insert, so a claimed fixture (`ref_count = -1`)
    // leaves the dedup key (`adoptable = NULL`) exactly as a real claim does.
    file_repo::create_blob(
        db,
        file_blob::ActiveModel {
            hash: Set(format!("blob-{}", uuid::Uuid::new_v4())),
            size: Set(size),
            policy_id: Set(policy_id),
            storage_path: Set(Some(storage_path.to_string())),
            backing: Set(aster_drive_model::types::file_blob::FileBlobBacking::Stored),
            thumbnail_path: Set(None),
            thumbnail_processor: Set(None),
            thumbnail_version: Set(None),
            ref_count: Set(ref_count),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        now,
    )
    .await
    .expect("test blob should insert")
}

async fn create_file(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    blob_id: i64,
    size: i64,
    name: &str,
) -> file::Model {
    let now = SystemClock.now();
    let file = file::ActiveModel {
        name: Set(name.to_string()),
        folder_id: Set(None),
        team_id: Set(None),
        blob_id: Set(blob_id),
        size: Set(size),
        owner_user_id: Set(Some(user_id)),
        created_by_user_id: Set(Some(user_id)),
        created_by_username: Set("tester".to_string()),
        mime_type: Set("application/octet-stream".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("test file should insert");
    crate::db::repository::revision_repo::create_initial(
        db,
        &file,
        crate::db::repository::revision_repo::RevisionReason::Create,
    )
    .await
    .expect("test file revision should insert");
    file
}

#[tokio::test]
async fn cleanup_retires_only_its_metadata_when_legacy_policies_share_a_physical_key() {
    for other_refs in [0, 1, file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT] {
        let (state, _user, policy, driver) = build_deletion_test_state().await;
        let other_policy = storage_policy::ActiveModel {
            id: sea_orm::NotSet,
            name: Set("Legacy shared root".to_string()),
            is_default: Set(false),
            ..policy.clone().into()
        }
        .insert(state.writer_db())
        .await
        .unwrap();
        state
            .driver_registry()
            .insert_for_test(other_policy.id, Arc::new(driver.clone()));
        let blob = create_blob(state.writer_db(), policy.id, "files/legacy-shared", 9, 0).await;
        let other = create_blob(
            state.writer_db(),
            other_policy.id,
            "files/legacy-shared",
            9,
            other_refs,
        )
        .await;
        driver.insert_object("files/legacy-shared");

        assert_eq!(
            cleanup_unreferenced_blob(&state, &blob).await,
            BlobCleanupOutcome::Cleaned
        );
        assert!(
            file_repo::find_blob_by_id(state.writer_db(), blob.id)
                .await
                .is_err()
        );
        assert_eq!(
            file_repo::find_blob_by_id(state.writer_db(), other.id)
                .await
                .unwrap()
                .ref_count,
            other_refs
        );
        assert!(
            driver.contains("files/legacy-shared"),
            "another metadata owner keeps physical bytes even before acquiring a reference"
        );
        assert_eq!(driver.delete_calls(), 0);
    }
}

#[tokio::test]
async fn cleanup_resolves_local_aliases_without_retaining_unrelated_roots() {
    for shared_root in [true, false] {
        let (state, _user, policy, _tracking) = build_deletion_test_state().await;
        let local = crate::storage::connectors::resolve_local_filesystem_projection(
            state.driver_registry().connectors(),
            &policy,
        )
        .unwrap()
        .unwrap();
        let first_driver = Arc::new(
            crate::storage::drivers::local::LocalDriver::new(
                &local.base_path,
                crate::storage::test_clock(),
            )
            .unwrap(),
        );
        state
            .driver_registry()
            .insert_for_test(policy.id, first_driver.clone());
        let other_model = match shared_root {
            true => policy.clone(),
            false => crate::storage::connectors::test_support::local_policy(
                std::path::Path::new(&local.base_path)
                    .join("unrelated-root")
                    .to_string_lossy()
                    .into_owned(),
            ),
        };
        let other_policy = storage_policy::ActiveModel {
            id: sea_orm::NotSet,
            name: Set("Other physical root".to_string()),
            is_default: Set(false),
            ..other_model.into()
        }
        .insert(state.writer_db())
        .await
        .unwrap();
        let other_local = crate::storage::connectors::resolve_local_filesystem_projection(
            state.driver_registry().connectors(),
            &other_policy,
        )
        .unwrap()
        .unwrap();
        let other_driver = Arc::new(
            crate::storage::drivers::local::LocalDriver::new(
                &other_local.base_path,
                crate::storage::test_clock(),
            )
            .unwrap(),
        );
        state
            .driver_registry()
            .insert_for_test(other_policy.id, other_driver.clone());
        state
            .driver_registry()
            .reload_policy_snapshot(&state.policy_snapshot, state.writer_db())
            .await
            .unwrap();
        let path = "files/legacy-shared-local";
        first_driver.put(path, b"shared bytes").await.unwrap();
        other_driver.put(path, b"shared bytes").await.unwrap();
        let blob = create_blob(state.writer_db(), policy.id, path, 12, 0).await;
        let other = create_blob(state.writer_db(), other_policy.id, path, 12, 1).await;
        assert_eq!(
            cleanup_unreferenced_blob(&state, &blob).await,
            BlobCleanupOutcome::Cleaned
        );
        assert_eq!(first_driver.exists(path).await.unwrap(), shared_root);
        assert_eq!(other_driver.get(path).await.unwrap(), b"shared bytes");
        file_repo::set_blob_ref_count(
            state.writer_db(),
            other.id,
            0,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            cleanup_unreferenced_blob(&state, &other).await,
            BlobCleanupOutcome::Cleaned
        );
        assert!(!other_driver.exists(path).await.unwrap());
    }
}

#[tokio::test]
async fn stale_cleanup_cannot_retire_a_different_physical_generation() {
    let (state, _user, policy, _driver) = build_deletion_test_state().await;
    let old = create_blob(state.writer_db(), policy.id, "files/old-generation", 9, -1).await;
    let mut changed: file_blob::ActiveModel = old.clone().into();
    changed.storage_path = Set(Some("files/new-generation".to_string()));
    changed.update(state.writer_db()).await.unwrap();
    assert!(
        !file_repo::delete_claimed_blob_generation(state.writer_db(), &old)
            .await
            .unwrap()
    );
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), old.id)
            .await
            .unwrap()
            .storage_path
            .as_deref(),
        Some("files/new-generation")
    );
}

async fn set_user_storage_used(
    db: &sea_orm::DatabaseConnection,
    user_model: &user::Model,
    storage_used: i64,
) {
    let mut active: user::ActiveModel = user_model.clone().into();
    active.storage_used = Set(storage_used);
    active.updated_at = Set(SystemClock.now());
    active
        .update(db)
        .await
        .expect("test user storage should update");
}

#[tokio::test]
async fn ensure_blob_cleanup_if_unreferenced_deletes_zero_ref_blob() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(state.writer_db(), policy.id, "files/orphan.bin", 7, 0).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));

    let cleaned = ensure_blob_cleanup_if_unreferenced(&state, blob.id).await;

    assert!(cleaned, "zero-ref blob should be cleaned");
    assert_eq!(driver.delete_calls(), 1, "object delete should run once");
    assert!(
        !driver.contains(blob.storage_path.as_deref().expect("stored fixture path")),
        "blob object should be removed from the mock driver"
    );
    assert!(
        file_blob::Entity::find_by_id(blob.id)
            .one(state.writer_db())
            .await
            .expect("blob lookup should succeed")
            .is_none(),
        "blob row should be deleted after cleanup"
    );
}

#[tokio::test]
async fn ensure_blob_cleanup_if_unreferenced_deletes_virtual_empty_metadata_only() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let now = SystemClock.now();
    let blob = file_blob::ActiveModel {
        hash: Set(file_blob::Model::EMPTY_SHA256.to_string()),
        size: Set(0),
        policy_id: Set(policy.id),
        storage_path: Set(None),
        backing: Set(aster_drive_model::types::file_blob::FileBlobBacking::VirtualEmpty),
        thumbnail_path: Set(None),
        thumbnail_processor: Set(None),
        thumbnail_version: Set(None),
        ref_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("virtual empty test blob should insert");

    let cleaned = ensure_blob_cleanup_if_unreferenced(&state, blob.id).await;

    assert!(cleaned);
    assert_eq!(driver.delete_calls(), 0);
    assert!(
        file_blob::Entity::find_by_id(blob.id)
            .one(state.writer_db())
            .await
            .expect("blob lookup should succeed")
            .is_none()
    );
}

/// #787 gap 2: a stored count that drifted to zero while a file still
/// references the blob must not authorize deleting the object. Both cleanup
/// entry points claim only after the locked recount, which also repairs the
/// count.
#[tokio::test]
async fn drifted_zero_count_with_a_live_reference_does_not_delete_the_object() {
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let db = state.writer_db();
    let blob = create_blob(db, policy.id, "files/drifted-live.bin", 9, 1).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));
    create_file(db, user.id, blob.id, 9, "drifted-live.bin").await;

    assert!(
        file_repo::set_blob_ref_count(
            db,
            blob.id,
            0,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );
    assert!(
        ensure_blob_cleanup_if_unreferenced(&state, blob.id).await,
        "a live reference means no cleanup is needed"
    );
    assert_eq!(driver.delete_calls(), 0, "live object must not be deleted");
    assert_eq!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .ref_count,
        1,
        "the recount repairs the drifted count"
    );

    assert!(
        file_repo::set_blob_ref_count(
            db,
            blob.id,
            0,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );
    let drifted = file_repo::find_blob_by_id(db, blob.id).await.unwrap();
    assert_eq!(
        cleanup_unreferenced_blob(&state, &drifted).await,
        BlobCleanupOutcome::Skipped,
        "maintenance cleanup must refuse a referenced blob"
    );
    assert_eq!(driver.delete_calls(), 0, "live object must not be deleted");
    assert_eq!(
        file_repo::find_blob_by_id(db, blob.id)
            .await
            .unwrap()
            .ref_count,
        1
    );
}

#[tokio::test]
async fn ensure_blob_cleanup_if_unreferenced_skips_referenced_blob() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(state.writer_db(), policy.id, "files/in-use.bin", 9, 2).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));

    let cleaned = ensure_blob_cleanup_if_unreferenced(&state, blob.id).await;

    assert!(
        cleaned,
        "positive ref_count should be treated as no cleanup needed"
    );
    assert_eq!(
        driver.delete_calls(),
        0,
        "referenced blob must not be deleted"
    );
    assert!(
        file_blob::Entity::find_by_id(blob.id)
            .one(state.writer_db())
            .await
            .expect("blob lookup should succeed")
            .is_some(),
        "referenced blob row must remain"
    );
}

#[tokio::test]
async fn ensure_blob_cleanup_if_unreferenced_skips_cleanup_claimed_blob() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(
        state.writer_db(),
        policy.id,
        "files/claimed.bin",
        9,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT,
    )
    .await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));

    let cleaned = ensure_blob_cleanup_if_unreferenced(&state, blob.id).await;

    assert!(
        cleaned,
        "cleanup-claimed blob should be treated as already handled by another worker"
    );
    assert_eq!(
        driver.delete_calls(),
        0,
        "cleanup-claimed blob must not be deleted by a competing cleanup path"
    );
    let reloaded_blob = file_blob::Entity::find_by_id(blob.id)
        .one(state.writer_db())
        .await
        .expect("blob lookup should succeed")
        .expect("cleanup-claimed blob row should remain");
    assert_eq!(
        reloaded_blob.ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
}

#[tokio::test]
async fn cleanup_unreferenced_blob_skips_cleanup_claimed_blob() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(
        state.writer_db(),
        policy.id,
        "files/reconcile-claimed.bin",
        9,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT,
    )
    .await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));

    let cleaned = cleanup_unreferenced_blob(&state, &blob).await;

    assert_eq!(
        cleaned,
        BlobCleanupOutcome::Skipped,
        "maintenance cleanup should not count a cleanup-claimed blob as deleted"
    );
    assert_eq!(
        driver.delete_calls(),
        0,
        "cleanup-claimed blob must not be deleted by a competing cleanup path"
    );
    let reloaded_blob = file_blob::Entity::find_by_id(blob.id)
        .one(state.writer_db())
        .await
        .expect("blob lookup should succeed")
        .expect("cleanup-claimed blob row should remain");
    assert_eq!(
        reloaded_blob.ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
}

#[tokio::test]
async fn cleanup_unreferenced_blob_keeps_row_and_primary_object_when_thumbnail_delete_fails() {
    let (state, _user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(
        state.writer_db(),
        policy.id,
        "files/thumbnail-delete-failed.bin",
        9,
        0,
    )
    .await;
    let thumbnail_path = "thumbs/thumbnail-delete-failed.webp";
    let mut active_blob: file_blob::ActiveModel = blob.clone().into();
    active_blob.thumbnail_path = Set(Some(thumbnail_path.to_string()));
    let blob = active_blob
        .update(state.writer_db())
        .await
        .expect("test blob thumbnail metadata should update");
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));
    driver.insert_object(thumbnail_path);
    driver.fail_delete_for(thumbnail_path);

    let cleaned = cleanup_unreferenced_blob(&state, &blob).await;

    assert_eq!(
        cleaned,
        BlobCleanupOutcome::Failed,
        "cleanup must report failure when a derived thumbnail object cannot be deleted"
    );
    let reloaded_blob = file_blob::Entity::find_by_id(blob.id)
        .one(state.writer_db())
        .await
        .expect("blob lookup should succeed")
        .expect("blob row should remain for a later cleanup retry");
    assert_eq!(
        reloaded_blob.ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT,
        "failed cleanup must retain its generation claim until a safe retry retires it"
    );
    assert_eq!(
        reloaded_blob.thumbnail_path.as_deref(),
        Some(thumbnail_path),
        "thumbnail metadata should remain so the next cleanup retry still knows the derived object"
    );
    assert!(
        driver.contains(blob.storage_path.as_deref().expect("stored fixture path")),
        "primary blob object must remain when thumbnail cleanup fails"
    );
    assert!(
        driver.contains(thumbnail_path),
        "failed thumbnail object should remain tracked for retry"
    );
    let attempts = driver.delete_attempts();
    assert!(
        attempts.iter().any(|path| path == thumbnail_path),
        "cleanup should attempt to delete the thumbnail object first"
    );
    assert!(
        !attempts
            .iter()
            .any(|path| Some(path.as_str()) == blob.storage_path.as_deref()),
        "primary object delete must not be attempted after thumbnail cleanup fails"
    );
}

/// #787 gap 1: with a drifted count, a cleanup claim can coexist with a live
/// reference. Releasing that reference must not reopen the claimed generation
/// (`-1 -> 0`), or a later upload could adopt the row while the claim's worker
/// deletes its object.
#[tokio::test]
async fn purge_releasing_a_reference_to_a_claimed_blob_keeps_the_claim() {
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let db = state.writer_db();
    let blob = create_blob(db, policy.id, "files/claimed-live.bin", 7, 1).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));
    let file = create_file(db, user.id, blob.id, 7, "claimed-live.bin").await;
    set_user_storage_used(db, &user, 7).await;
    // Drift the count to zero while the file still references the blob, then
    // let a cleanup worker claim it.
    assert!(
        file_repo::set_blob_ref_count(
            db,
            blob.id,
            0,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );
    assert!(
        file_repo::claim_blob_cleanup(
            db,
            blob.id,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .unwrap()
        )
        .await
        .unwrap()
    );

    let purged = batch_purge_in_scope(
        &state,
        WorkspaceStorageScope::Personal { user_id: user.id },
        vec![file.clone()],
    )
    .await
    .expect("the purge itself must still succeed");

    assert_eq!(purged, 1);
    let claimed = file_repo::find_blob_by_id(db, blob.id)
        .await
        .expect("the claimed row stays for its cleanup worker");
    assert_eq!(claimed.ref_count, file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT);
    assert_eq!(
        driver.delete_calls(),
        0,
        "the purge must not run the claimed generation's cleanup itself"
    );
}

#[tokio::test]
async fn batch_purge_in_scope_deletes_last_blob_reference() {
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(state.writer_db(), policy.id, "files/last-ref.bin", 11, 1).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));
    let file = create_file(state.writer_db(), user.id, blob.id, 11, "last-ref.bin").await;
    set_user_storage_used(state.writer_db(), &user, 11).await;

    let purged = batch_purge_in_scope(
        &state,
        WorkspaceStorageScope::Personal { user_id: user.id },
        vec![file.clone()],
    )
    .await
    .expect("batch purge should succeed");

    assert_eq!(purged, 1);
    assert_eq!(
        driver.delete_calls(),
        1,
        "last blob reference should delete object"
    );
    assert!(
        file::Entity::find_by_id(file.id)
            .one(state.writer_db())
            .await
            .expect("file lookup should succeed")
            .is_none(),
        "file row should be deleted"
    );
    assert!(
        file_blob::Entity::find_by_id(blob.id)
            .one(state.writer_db())
            .await
            .expect("blob lookup should succeed")
            .is_none(),
        "blob row should be deleted when the last reference is purged"
    );
    let reloaded_user = user::Entity::find_by_id(user.id)
        .one(state.writer_db())
        .await
        .expect("user lookup should succeed")
        .expect("user should remain");
    assert_eq!(
        reloaded_user.storage_used, 0,
        "purge should reclaim user storage"
    );
}

#[tokio::test]
async fn batch_purge_in_scope_keeps_blob_when_other_file_still_references_it() {
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let blob = create_blob(state.writer_db(), policy.id, "files/shared.bin", 13, 2).await;
    driver.insert_object(blob.storage_path.as_deref().expect("stored fixture path"));
    let file_a = create_file(state.writer_db(), user.id, blob.id, 13, "shared-a.bin").await;
    let _file_b = create_file(state.writer_db(), user.id, blob.id, 13, "shared-b.bin").await;
    set_user_storage_used(state.writer_db(), &user, 26).await;

    let purged = batch_purge_in_scope(
        &state,
        WorkspaceStorageScope::Personal { user_id: user.id },
        vec![file_a.clone()],
    )
    .await
    .expect("batch purge should succeed");

    assert_eq!(purged, 1);
    assert_eq!(
        driver.delete_calls(),
        0,
        "shared blob must not be deleted while another file still references it"
    );
    let reloaded_blob = file_blob::Entity::find_by_id(blob.id)
        .one(state.writer_db())
        .await
        .expect("blob lookup should succeed")
        .expect("shared blob should remain");
    assert_eq!(
        reloaded_blob.ref_count, 1,
        "shared blob ref_count should decrement to 1"
    );
    let reloaded_user = user::Entity::find_by_id(user.id)
        .one(state.writer_db())
        .await
        .expect("user lookup should succeed")
        .expect("user should remain");
    assert_eq!(
        reloaded_user.storage_used, 13,
        "only one file's bytes should be reclaimed"
    );
}

#[tokio::test]
async fn batch_purge_aggregates_repeated_revision_blob_refs_and_logical_quota_once() {
    use crate::db::repository::revision_repo::{self, NewRevision, RevisionReason};
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let db = state.writer_db();
    let mut files = Vec::new();
    let mut logical_bytes = 0;
    for index in 1..=16 {
        let size = index * 3;
        let path = format!("files/budget-{index}");
        let blob = create_blob(db, policy.id, &path, size, 3).await;
        driver.insert_object(&path);
        let file = create_file(db, user.id, blob.id, size, &format!("file-{index}")).await;
        for _ in 0..2 {
            let txn = aster_forge_db::transaction::begin(db).await.unwrap();
            revision_repo::append(
                &txn,
                file.id,
                None,
                NewRevision {
                    blob_id: blob.id,
                    logical_size: size,
                    mime_type: "application/octet-stream",
                    content_sha256: None,
                    creator_user_id: Some(user.id),
                    creator_display_name: "tester",
                    comment: None,
                    reason: RevisionReason::Overwrite,
                    created_at: SystemClock.now(),
                    etag: None,
                },
            )
            .await
            .unwrap();
            aster_forge_db::transaction::commit(txn).await.unwrap();
        }
        logical_bytes += size * 3;
        files.push(file);
    }
    set_user_storage_used(db, &user, logical_bytes).await;
    assert_eq!(
        batch_purge_in_scope(
            &state,
            WorkspaceStorageScope::Personal { user_id: user.id },
            files
        )
        .await
        .unwrap(),
        16
    );
    assert_eq!(driver.delete_calls(), 16);
    assert_eq!(
        user::Entity::find_by_id(user.id)
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .storage_used,
        0
    );
    assert!(file_blob::Entity::find().all(db).await.unwrap().is_empty());
}
