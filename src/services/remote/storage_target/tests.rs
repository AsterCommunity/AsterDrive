#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use super::{
    create, delete,
    driver::{
        map_multipart_runtime_capability, remote_storage_target_connector_catalog,
        runtime_capabilities,
    },
    list,
    normalization::{normalize_create_input, normalize_update_input},
    paths::{normalize_relative_local_path, resolve_remote_storage_target_local_path},
    resolve_target_by_key, update,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{master_binding_repo, remote_storage_target_repo};
use crate::runtime::{FollowerRuntimeState, SharedRuntimeState, StorageConnectorRuntimeState};
use crate::services::auth::kernel::AccountKernel;
use crate::storage::remote_protocol::{
    RemoteCreateStorageTargetRequest, RemoteUpdateStorageTargetRequest,
};
use aster_drive_metrics::SharedMetricsRecorder;
use aster_drive_model::entities::{
    master_binding, remote_storage_target, remote_storage_target_credential,
};
use aster_drive_storage::{
    MultipartStorageCapabilities, MultipartStorageDriver, MultipartUploadMode,
    PresignedUploadRequest, Result as StorageResult, StorageErrorKind, UploadedMultipartPart,
};
use aster_forge_auth::accounts::AccountStore;
use async_trait::async_trait;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use std::fs;
use std::sync::Arc;

struct TestFollowerState {
    binding_health: crate::runtime::follower_health::FollowerBindingHealth,
    audit_writer: Arc<aster_forge_audit::AuditWriter>,
    audit_store: aster_forge_audit::AuditLogStore,
    account_store: AccountStore,
    account_kernel: Arc<AccountKernel>,
    audit_health_checkpoint: crate::runtime::AuditHealthCheckpoint,
    clock: aster_forge_db::clock::Clock,
    system_config: aster_forge_config::system::SystemConfigStore,
    db: DatabaseConnection,
    driver_registry: Arc<crate::storage::DriverRegistry>,
    runtime_config: Arc<crate::config::RuntimeConfig>,
    policy_snapshot: Arc<crate::storage::PolicySnapshot>,
    config: Arc<crate::config::Config>,
    cache: Arc<dyn aster_forge_cache::CacheBackend>,
    config_sync: aster_forge_config::system::ConfigSyncRuntime,
    metrics: SharedMetricsRecorder,
}

impl StorageConnectorRuntimeState for TestFollowerState {
    fn writer_db(&self) -> &DatabaseConnection {
        &self.db
    }

    fn driver_registry(&self) -> &Arc<crate::storage::DriverRegistry> {
        &self.driver_registry
    }

    fn runtime_config(&self) -> &Arc<crate::config::RuntimeConfig> {
        &self.runtime_config
    }

    fn config(&self) -> &Arc<crate::config::Config> {
        &self.config
    }
}

impl SharedRuntimeState for TestFollowerState {
    fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter> {
        &self.audit_writer
    }

    fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
        &self.audit_store
    }

    fn account_store(&self) -> &AccountStore {
        &self.account_store
    }

    fn account_kernel(&self) -> &AccountKernel {
        self.account_kernel.as_ref()
    }

    fn audit_health_checkpoint(&self) -> &crate::runtime::AuditHealthCheckpoint {
        &self.audit_health_checkpoint
    }

    fn clock(&self) -> &aster_forge_db::clock::Clock {
        &self.clock
    }

    fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
        &self.system_config
    }

    fn reader_db(&self) -> &DatabaseConnection {
        &self.db
    }

    fn policy_snapshot(&self) -> &Arc<crate::storage::PolicySnapshot> {
        &self.policy_snapshot
    }

    fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend> {
        &self.cache
    }

    fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }

    fn metrics(&self) -> &SharedMetricsRecorder {
        &self.metrics
    }
}

impl FollowerRuntimeState for TestFollowerState {
    fn binding_health(&self) -> &crate::runtime::follower_health::FollowerBindingHealth {
        &self.binding_health
    }
}

async fn setup_state() -> TestFollowerState {
    let db = crate::db::connect_with_metrics(
        &crate::config::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    aster_drive_migration::Migrator::up(&db, None)
        .await
        .unwrap();

    let root = std::env::temp_dir().join(format!(
        "aster-remote-storage-target-service-root-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let config = Arc::new(crate::config::Config {
        server: crate::config::ServerConfig {
            follower: crate::config::ServerFollowerConfig {
                master_readiness_timeout_secs: std::num::NonZeroU64::new(90).unwrap(),
                remote_storage_target_local_root: root.to_string_lossy().into_owned(),
            },
            ..Default::default()
        },
        ..Default::default()
    });
    let cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            ..Default::default()
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("test memory cache should build");

    let forge = crate::runtime::test_support::TestForgeStores::connect(&db).await;
    let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
    let driver_registry = Arc::new(
        crate::storage::DriverRegistry::noop().expect("built-in storage connector registry"),
    );
    let policy_snapshot = Arc::new(crate::storage::PolicySnapshot::new());
    let config_sync = crate::test_support::disabled_config_sync();
    let metrics = aster_drive_metrics::NoopMetrics::arc();
    let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
        crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );
    let hooks_runtime = crate::services::auth::account_runtime::AccountRuntimeHooks {
        writer: db.clone(),
        driver_registry: Arc::clone(&driver_registry),
        runtime_config: runtime_config.clone(),
        config: config.clone(),
        audit_writer: forge.audit_writer.clone(),
        audit_store: forge.audit_store.clone(),
        account_store: forge.account_store.clone(),
        task_queue: forge.task_queue.clone(),
        audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
        clock: forge.clock.clone(),
        system_config: forge.system_config.clone(),
        policy_snapshot: Arc::clone(&policy_snapshot),
        cache: cache.clone(),
        config_sync: config_sync.clone(),
        metrics: metrics.clone(),
        storage_change_bus,
    };
    let (account_kernel, _flow_worker) = crate::services::auth::kernel::AccountKernel::connect(
        crate::services::auth::kernel::AccountKernelInputs {
            db: &db,
            runtime_config: runtime_config.clone(),
            config: config.as_ref(),
            cache: cache.clone(),
            audit_store: &forge.audit_store,
            mail_wakeup: aster_forge_tasks::TaskWakeup::default(),
            tasks: forge.task_queue.clone(),
            runtime_id: aster_forge_utils::id::RuntimeId::generate(),
            clock: forge.clock.clone(),
            time_source: Arc::new(aster_forge_utils::time::SystemClock),
            rate_limiter: None,
            hooks_runtime,
        },
    )
    .await
    .expect("the test account kernel should connect");
    TestFollowerState {
        binding_health: Default::default(),
        audit_writer: forge.audit_writer.clone(),
        audit_store: forge.audit_store.clone(),
        account_store: forge.account_store.clone(),
        account_kernel,
        audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
        clock: forge.clock.clone(),
        system_config: forge.system_config.clone(),
        db,
        driver_registry,
        runtime_config,
        policy_snapshot,
        config,
        cache,
        config_sync,
        metrics,
    }
}

struct CapabilityMultipartDriver {
    mode: MultipartUploadMode,
}

#[async_trait]
impl MultipartStorageDriver for CapabilityMultipartDriver {
    fn capabilities(&self) -> MultipartStorageCapabilities {
        MultipartStorageCapabilities {
            min_part_size: 100,
            max_part_size: Some(10_000),
            max_parts: 321,
            max_object_size: Some(9_999_999),
            upload_mode: self.mode,
        }
    }

    async fn create_multipart_upload(&self, _: &str) -> StorageResult<String> {
        Ok("upload".into())
    }

    async fn presigned_upload_part_request(
        &self,
        _: &str,
        _: &str,
        _: i32,
        _: std::time::Duration,
    ) -> StorageResult<PresignedUploadRequest> {
        Err(aster_drive_storage::storage_driver_error(
            StorageErrorKind::Unsupported,
            "not used",
        ))
    }

    async fn complete_multipart_upload(
        &self,
        _: &str,
        _: &str,
        _: Vec<(i32, String)>,
    ) -> StorageResult<()> {
        Ok(())
    }

    async fn upload_multipart_part(
        &self,
        _: &str,
        _: &str,
        _: i32,
        _: &[u8],
    ) -> StorageResult<String> {
        Ok("etag".into())
    }

    async fn abort_multipart_upload(&self, _: &str, _: &str) -> StorageResult<()> {
        Ok(())
    }

    async fn list_uploaded_part_details(
        &self,
        _: &str,
        _: &str,
    ) -> StorageResult<Vec<UploadedMultipartPart>> {
        Ok(Vec::new())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_binding(state: &TestFollowerState, access_key: &str) -> master_binding::Model {
    let now = Utc::now();
    master_binding_repo::create(
        state.writer_db(),
        master_binding::ActiveModel {
            name: Set(format!("binding-{access_key}")),
            master_url: Set("https://primary.example.com".to_string()),
            access_key: Set(access_key.to_string()),
            secret_key: Set(format!("secret-{access_key}")),
            storage_namespace: Set(format!("ns-{access_key}")),
            is_enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

fn local_create(name: &str, base_path: &str) -> RemoteCreateStorageTargetRequest {
    RemoteCreateStorageTargetRequest {
        name: name.to_string(),
        connection: crate::storage::StorageConnectionInput {
            connector_config: aster_drive_storage::ConnectorConfigEnvelope::new(
                aster_drive_storage::ConnectorId::new("asterdrive.storage.local"),
                1,
                [("base_path".to_string(), serde_json::json!(base_path))]
                    .into_iter()
                    .collect(),
            ),
            credential: crate::storage::StorageConnectorCredentialInput::None,
        },
    }
}

fn s3_create(
    name: &str,
    endpoint: &str,
    bucket: &str,
    base_path: &str,
) -> RemoteCreateStorageTargetRequest {
    RemoteCreateStorageTargetRequest {
        name: name.to_string(),
        connection: crate::storage::StorageConnectionInput {
            connector_config: aster_drive_storage::ConnectorConfigEnvelope::new(
                aster_drive_storage::ConnectorId::new("asterdrive.storage.s3"),
                1,
                [
                    ("endpoint".to_string(), serde_json::json!(endpoint)),
                    ("bucket".to_string(), serde_json::json!(bucket)),
                    ("base_path".to_string(), serde_json::json!(base_path)),
                ]
                .into_iter()
                .collect(),
            ),
            credential: crate::storage::StorageConnectorCredentialInput::Static(
                serde_json::json!({
                    "s3_access_key_id": "access",
                    "s3_secret_access_key": "secret"
                }),
            ),
        },
    }
}

/// Build a connector-owned S3 target fixture without retired flat configuration fields.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn s3_model() -> remote_storage_target::Model {
    let now = Utc::now();
    remote_storage_target::Model {
        id: 1,
        master_binding_id: 1,
        target_key: "rst_test".to_string(),
        name: "test".to_string(),
        connector_id: Some("asterdrive.storage.s3".to_string()),
        connector_config: Some(
            aster_drive_storage::encode_connector_config(
                aster_drive_storage::ConnectorId::new("asterdrive.storage.s3"),
                1,
                serde_json::json!({
                    "endpoint": "https://s3.example.test",
                    "bucket": "bucket",
                    "base_path": "profile"
                }),
            )
            .unwrap(),
        ),
        desired_revision: 1,
        applied_revision: 1,
        last_error: String::new(),
        created_at: now,
        updated_at: now,
    }
}

fn expect_aster_err<T>(result: crate::errors::Result<T>) -> crate::errors::AsterError {
    match result {
        Ok(_) => panic!("expected AsterError"),
        Err(error) => error,
    }
}

#[test]
fn normalize_relative_local_path_keeps_normal_segments() {
    let normalized = normalize_relative_local_path(" archive/2026 ").unwrap();
    assert_eq!(normalized, "archive/2026");
}

#[test]
fn normalize_relative_local_path_rejects_escape_attempts() {
    let error = normalize_relative_local_path("../secret").unwrap_err();
    assert!(
        error
            .message()
            .contains("server.follower.remote_storage_target_local_root")
    );
}

#[test]
fn normalize_relative_local_path_rejects_backslash_escape_attempts() {
    let error = normalize_relative_local_path("..\\secret").unwrap_err();
    assert!(
        error
            .message()
            .contains("server.follower.remote_storage_target_local_root")
    );
}

#[test]
fn resolve_remote_storage_target_local_path_allows_missing_child_inside_root() {
    let root = std::env::temp_dir().join(format!(
        "aster-remote-storage-target-root-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();

    let resolved =
        resolve_remote_storage_target_local_path(root.to_str().unwrap(), "profiles/new").unwrap();
    assert_eq!(
        resolved,
        fs::canonicalize(&root)
            .unwrap()
            .join("profiles")
            .join("new")
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn resolve_remote_storage_target_local_path_rejects_symlink_escape() {
    let root = std::env::temp_dir().join(format!(
        "aster-remote-storage-target-root-{}",
        uuid::Uuid::new_v4()
    ));
    let outside = std::env::temp_dir().join(format!(
        "aster-remote-storage-target-outside-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

    let error = resolve_remote_storage_target_local_path(root.to_str().unwrap(), "escape/profile")
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("server.follower.remote_storage_target_local_root")
    );

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn normalize_relative_local_path_collapses_current_dir_segments_to_dot() {
    assert_eq!(normalize_relative_local_path("././").unwrap(), ".");
    assert_eq!(
        normalize_relative_local_path("assets/./photos").unwrap(),
        "assets/photos"
    );
}

#[test]
fn normalize_relative_local_path_rejects_blank_values() {
    let error = normalize_relative_local_path(" \t ").unwrap_err();
    assert!(error.message().contains("base_path cannot be blank"));
}

#[test]
fn resolve_remote_storage_target_local_path_rejects_empty_root() {
    let error = resolve_remote_storage_target_local_path("   ", "profile").unwrap_err();
    assert!(
        error
            .message()
            .contains("remote_storage_target_local_root cannot be empty")
    );
}

#[tokio::test]
async fn normalize_create_input_uses_connector_validation_and_envelope() {
    let state = setup_state().await;
    let normalized = normalize_create_input(&state, local_create(" Local ", " ./dropbox/ "))
        .await
        .unwrap();
    assert_eq!(normalized.name, "Local");
    let connection = normalized.connection.unwrap();
    assert_eq!(
        connection.connector_config.connector_id.as_str(),
        "asterdrive.storage.local"
    );
    assert_eq!(connection.connector_config.values["base_path"], "dropbox");
}

#[tokio::test]
async fn runtime_capabilities_reflect_resolved_target_driver() {
    let state = setup_state().await;
    let binding = create_binding(&state, "runtime-capabilities").await;
    let target = create(
        &state,
        &binding,
        local_create("Local", "runtime-capabilities"),
    )
    .await
    .expect("local target should be created");

    let capabilities = runtime_capabilities(&state, &binding)
        .await
        .expect("target capabilities should resolve");
    let capability = capabilities
        .into_iter()
        .find(|capability| capability.target_key == target.target_key)
        .expect("created target capability should be returned");
    assert_eq!(capability.connector_id, "asterdrive.storage.local");
    assert!(capability.range_read);
    assert!(capability.stream_upload);
    assert!(capability.multipart.is_none());
}

#[test]
fn multipart_runtime_capability_maps_native_and_buffered_modes() {
    let native = CapabilityMultipartDriver {
        mode: MultipartUploadMode::NativeStreaming,
    };
    let native = map_multipart_runtime_capability(Some(&native)).expect("native capability");
    assert_eq!(native.min_part_size, 100);
    assert_eq!(native.max_part_size, Some(10_000));
    assert_eq!(native.max_parts, 321);
    assert!(native.native_reader_upload);
    assert_eq!(native.buffered_reader_max_size, None);

    let buffered = CapabilityMultipartDriver {
        mode: MultipartUploadMode::Buffered { max_size: 4096 },
    };
    let buffered = map_multipart_runtime_capability(Some(&buffered)).expect("buffered capability");
    assert!(!buffered.native_reader_upload);
    assert_eq!(buffered.buffered_reader_max_size, Some(4096));
    assert!(map_multipart_runtime_capability(None).is_none());
}

#[tokio::test]
async fn normalize_create_input_rejects_invalid_connector_values() {
    let state = setup_state().await;
    let error = normalize_create_input(&state, s3_create("S3", "https://s3.example.com", "", ""))
        .await
        .unwrap_err();
    assert!(error.message().contains("bucket"));
}

#[tokio::test]
async fn normalize_update_input_keeps_connection_opaque_when_omitted() {
    let state = setup_state().await;
    let existing = s3_model();
    let normalized = normalize_update_input(
        &state,
        &existing,
        RemoteUpdateStorageTargetRequest {
            connection: None,
            name: Some(" Updated ".to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(normalized.name, "Updated");
    assert!(normalized.connection.is_none());
}

#[tokio::test]
async fn normalize_update_input_rejects_connector_changes() {
    let state = setup_state().await;
    let existing = s3_model();
    let error = normalize_update_input(
        &state,
        &existing,
        RemoteUpdateStorageTargetRequest {
            connection: Some(local_create("Local", "other").connection),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(error.message().contains("connector is immutable"));
}

#[tokio::test]
async fn normalize_update_input_merges_partial_static_credentials_from_saved_connection() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-credential-merge").await;
    let created = create(
        &state,
        &binding,
        s3_create("Archive", "https://s3.example.test", "bucket", "prefix"),
    )
    .await
    .unwrap();
    let existing = remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &created.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let connector_config = created.connector_config;

    let normalized = normalize_update_input(
        &state,
        &existing,
        RemoteUpdateStorageTargetRequest {
            connection: Some(crate::storage::StorageConnectionInput {
                connector_config,
                credential: crate::storage::StorageConnectorCredentialInput::Static(
                    serde_json::json!({"s3_access_key_id": "rotated"}),
                ),
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let crate::storage::StorageConnectorCredentialInput::Static(values) =
        normalized.connection.unwrap().credential
    else {
        panic!("S3 credential should remain static")
    };
    assert_eq!(values["s3_access_key_id"], "rotated");
    assert_eq!(values["s3_secret_access_key"], "secret");
}

#[tokio::test]
async fn normalize_update_input_allows_complete_credentials_when_saved_ciphertext_is_unreadable() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-credential-corrupt").await;
    let created = create(
        &state,
        &binding,
        s3_create("Archive", "https://s3.example.test", "bucket", "prefix"),
    )
    .await
    .unwrap();
    let existing = remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &created.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let credential = crate::db::repository::remote_storage_target_credential_repo::find_by_target(
        state.writer_db(),
        existing.id,
    )
    .await
    .unwrap()
    .unwrap();
    let mut corrupted: remote_storage_target_credential::ActiveModel = credential.into();
    corrupted.ciphertext = Set("corrupted-ciphertext".to_string());
    corrupted.update(state.writer_db()).await.unwrap();

    let normalized = normalize_update_input(
        &state,
        &existing,
        RemoteUpdateStorageTargetRequest {
            connection: Some(crate::storage::StorageConnectionInput {
                connector_config: created.connector_config,
                credential: crate::storage::StorageConnectorCredentialInput::Static(
                    serde_json::json!({
                        "s3_access_key_id": "replacement-access",
                        "s3_secret_access_key": "replacement-secret"
                    }),
                ),
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let Some(crate::storage::StorageConnectionInput {
        credential: crate::storage::StorageConnectorCredentialInput::Static(values),
        ..
    }) = normalized.connection
    else {
        panic!("complete replacement credential should remain static")
    };
    assert_eq!(values["s3_access_key_id"], "replacement-access");
    assert_eq!(values["s3_secret_access_key"], "replacement-secret");
}

#[tokio::test]
async fn reconciliation_does_not_apply_stale_desired_revision_result() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-reconcile-stale").await;
    let created = create(&state, &binding, local_create("Target", "target"))
        .await
        .unwrap();
    let existing = remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &created.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let mut updated: remote_storage_target::ActiveModel = existing.clone().into();
    updated.desired_revision = Set(existing.desired_revision + 1);
    updated.last_error = Set(String::new());
    remote_storage_target_repo::update(state.writer_db(), updated)
        .await
        .unwrap();

    let latest = remote_storage_target_repo::update_reconciliation_if_revision(
        state.writer_db(),
        existing.id,
        existing.desired_revision,
        Some(existing.desired_revision),
        "stale validation result",
    )
    .await
    .unwrap();
    assert_eq!(latest.desired_revision, existing.desired_revision + 1);
    assert_eq!(latest.applied_revision, existing.applied_revision);
    assert_eq!(latest.last_error, "");
}

#[test]
fn remote_storage_target_registry_contains_supported_builtin_connectors() {
    let registry = crate::storage::connectors::builtin_storage_connector_registry().unwrap();
    let catalog = remote_storage_target_connector_catalog(
        &registry,
        &aster_drive_model::types::LocaleTag::parse("en").unwrap(),
    )
    .unwrap();
    assert_eq!(
        catalog
            .descriptors
            .into_iter()
            .map(|descriptor| descriptor.connector_id.to_string())
            .collect::<Vec<_>>(),
        vec![
            "asterdrive.storage.local",
            "asterdrive.storage.s3",
            "asterdrive.storage.alibaba_oss",
            "asterdrive.storage.sftp",
            "asterdrive.storage.azure_blob",
            "asterdrive.storage.huawei_obs",
            "asterdrive.storage.tencent_cos",
            "asterdrive.storage.qiniu",
        ]
    );
}

#[test]
fn remote_storage_target_connector_descriptors_cover_builtin_fields() {
    let registry = crate::storage::connectors::builtin_storage_connector_registry().unwrap();
    let catalog = remote_storage_target_connector_catalog(
        &registry,
        &aster_drive_model::types::LocaleTag::parse("zh-CN").unwrap(),
    )
    .expect("registered remote storage target catalog should build");
    let descriptors = catalog.descriptors;
    assert_eq!(descriptors.len(), 8);
    assert_eq!(catalog.localizations.requested_locale.as_str(), "zh-CN");
    assert_eq!(catalog.localizations.resources.len(), descriptors.len());
    assert!(catalog.localizations.resources.iter().all(|resource| {
        resource.resolved_locale.as_str() == "zh"
            && resource.namespace == resource.connector_id.as_str()
            && descriptors
                .iter()
                .any(|descriptor| descriptor.connector_id == resource.connector_id)
    }));

    let local = descriptors
        .iter()
        .find(|descriptor| descriptor.connector_id.as_str() == "asterdrive.storage.local")
        .expect("local remote storage target descriptor should be registered");
    assert!(local.fields.iter().any(|field| field.name == "base_path"));
    let local_messages = catalog
        .localizations
        .resources
        .iter()
        .find(|resource| resource.connector_id == local.connector_id)
        .expect("local connector localization should be returned");
    assert_eq!(
        local_messages.messages.get(&local.ui.label_key),
        Some(&"本机".to_string())
    );
    local
        .fields
        .iter()
        .find(|field| field.name == "base_path")
        .expect("local base_path descriptor should exist");

    let s3 = descriptors
        .iter()
        .find(|descriptor| descriptor.connector_id.as_str() == "asterdrive.storage.s3")
        .expect("s3 remote storage target descriptor should be registered");
    for field in ["endpoint", "bucket", "base_path"] {
        assert!(s3.fields.iter().any(|candidate| candidate.name == field));
    }
    assert!(s3.fields.iter().any(|field| field.secret));
    s3.fields
        .iter()
        .find(|field| field.name == "base_path")
        .expect("s3 base_path descriptor should exist");
}

#[tokio::test]
async fn provider_target_registration_normalizes_through_the_same_contract() {
    let state = setup_state().await;
    let normalized = normalize_create_input(
        &state,
        RemoteCreateStorageTargetRequest {
            name: " SFTP archive ".to_string(),
            connection: crate::storage::StorageConnectionInput {
                connector_config: aster_drive_storage::ConnectorConfigEnvelope::new(
                    aster_drive_storage::ConnectorId::new("asterdrive.storage.sftp"),
                    1,
                    [
                        ("endpoint".to_string(), serde_json::json!("sftp://HOST:22")),
                        ("base_path".to_string(), serde_json::json!("incoming/")),
                    ]
                    .into_iter()
                    .collect(),
                ),
                credential: crate::storage::StorageConnectorCredentialInput::Static(
                    serde_json::json!({
                        "sftp_username": "user",
                        "sftp_password": "password"
                    }),
                ),
            },
        },
    )
    .await
    .expect("provider adapter should use generic target normalization");
    assert_eq!(normalized.name, "SFTP archive");
    let connection = normalized.connection.unwrap();
    assert_eq!(
        connection.connector_config.connector_id.as_str(),
        "asterdrive.storage.sftp"
    );
}

#[tokio::test]
async fn connector_envelope_rejects_unknown_provider_without_s3_fallback() {
    let state = setup_state().await;
    let request = RemoteCreateStorageTargetRequest {
        name: "Future".to_string(),
        connection: crate::storage::StorageConnectionInput {
            connector_config: aster_drive_storage::ConnectorConfigEnvelope::new(
                aster_drive_storage::ConnectorId::new("com.example.future"),
                1,
                serde_json::from_value(serde_json::json!({"endpoint": "https://HOST"})).unwrap(),
            ),
            credential: crate::storage::StorageConnectorCredentialInput::None,
        },
    };
    let error = normalize_create_input(&state, request).await.unwrap_err();
    assert!(error.message().contains("com.example.future"));
}

#[tokio::test]
async fn create_applies_local_target_without_binding_default_state() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-first").await;

    let profile = create(&state, &binding, local_create(" First ", " first/profile "))
        .await
        .unwrap();

    assert!(profile.target_key.starts_with("rst_"));
    assert_eq!(profile.name, "First");
    assert_eq!(
        profile.connector_config.values["base_path"],
        "first/profile"
    );
    assert_eq!(profile.desired_revision, 1);
    assert_eq!(profile.applied_revision, 1);
    assert_eq!(profile.last_error, "");
}

#[tokio::test]
async fn update_changes_one_explicit_target_and_increments_revision() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-update").await;
    let _first = create(&state, &binding, local_create("First", "first"))
        .await
        .unwrap();
    let second = create(&state, &binding, local_create("Second", "second"))
        .await
        .unwrap();

    let updated = update(
        &state,
        &binding,
        &second.target_key,
        RemoteUpdateStorageTargetRequest {
            connection: Some(local_create("Promoted", " promoted ").connection),
            name: Some(" Promoted ".to_string()),
        },
    )
    .await
    .unwrap();

    assert_eq!(updated.name, "Promoted");
    assert_eq!(updated.connector_config.values["base_path"], "promoted");
    assert_eq!(updated.desired_revision, 2);
    assert_eq!(updated.applied_revision, 2);

    let profiles = list(&state, &binding).await.unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].target_key, updated.target_key);
}

#[tokio::test]
async fn delete_removes_any_explicit_target_without_replacement() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-delete").await;
    let first = create(&state, &binding, local_create("First", "first"))
        .await
        .unwrap();
    let second = create(&state, &binding, local_create("Second", "second"))
        .await
        .unwrap();

    delete(&state, &binding, &first.target_key).await.unwrap();

    let targets = list(&state, &binding).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].target_key, second.target_key);
}

#[tokio::test]
async fn resolve_target_by_key_reports_missing_error_and_unready_states() {
    let state = setup_state().await;
    let binding = create_binding(&state, "ak-resolve-key").await;

    let missing_error =
        expect_aster_err(resolve_target_by_key(&state, &binding, "rst_missing").await);
    assert_eq!(
        missing_error.api_error_code_override(),
        Some(ApiErrorCode::RemoteStorageTargetNotFound)
    );

    let profile = create(&state, &binding, local_create("Keyed", "keyed"))
        .await
        .unwrap();
    let stored = remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &profile.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let mut active: remote_storage_target::ActiveModel = stored.into();
    active.last_error = Set("apply failed".to_string());
    remote_storage_target_repo::update(state.writer_db(), active)
        .await
        .unwrap();
    let error =
        expect_aster_err(resolve_target_by_key(&state, &binding, &profile.target_key).await);
    assert_eq!(
        error.api_error_code_override(),
        Some(ApiErrorCode::RemoteStorageTargetUnavailable)
    );

    let stored = remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &profile.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let mut active: remote_storage_target::ActiveModel = stored.into();
    active.last_error = Set(String::new());
    active.applied_revision = Set(0);
    active.desired_revision = Set(1);
    remote_storage_target_repo::update(state.writer_db(), active)
        .await
        .unwrap();
    let error =
        expect_aster_err(resolve_target_by_key(&state, &binding, &profile.target_key).await);
    assert_eq!(
        error.api_error_code_override(),
        Some(ApiErrorCode::RemoteStorageTargetNotApplied)
    );
}
