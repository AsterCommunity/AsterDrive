//! 集成测试公共 helper。
#![expect(
    dead_code,
    reason = "shared integration-test support exposes helpers used by different test binaries"
)]

use aster_drive::runtime::PrimaryAppState;
use aster_forge_test::{
    fixture::{SuiteFixtureLock, SuiteFixtureState},
    mysql::MysqlTestContainer,
    postgres::PostgresTestContainer,
    suite::TestContainerSuite,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

pub mod request_defaults;
pub mod task_support;

thread_local! {
    static CSRF_LOOKUP_CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

fn csrf_registry() -> &'static Mutex<HashMap<String, String>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_csrf_registry() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    csrf_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

const TEST_DATABASE_BACKEND_ENV: &str = "ASTER_TEST_DATABASE_BACKEND";
// Keep the year within MySQL TIMESTAMP's supported range.
pub const TEST_FUTURE_SHARE_EXPIRY_RFC3339: &str = "2099-12-31T23:59:59Z";
pub const DELTAV_VERSION_HREF_PREFIX: &str = "/webdav/.asterdrive-deltav/versions/";

pub fn deltav_version_entries(xml: &str) -> Vec<(String, String)> {
    let document = aster_forge_xml::BorrowedDocument::parse(xml.as_bytes())
        .expect("DeltaV Multi-Status XML should parse");
    document
        .root()
        .child_elements()
        .filter(|element| element.name() == "response")
        .filter_map(|response| {
            let href = response
                .child_elements()
                .find(|element| element.name() == "href")
                .and_then(|element| element.text())
                .map(|text| text.into_owned())?;
            if !href.starts_with(DELTAV_VERSION_HREF_PREFIX) {
                return None;
            }
            let version_name = response
                .child_elements()
                .filter(|element| element.name() == "propstat")
                .filter_map(|propstat| {
                    propstat
                        .child_elements()
                        .find(|element| element.name() == "prop")
                })
                .flat_map(|property| property.child_elements())
                .filter(|property| property.name() == "version-name")
                .filter_map(|property| property.text())
                .map(|text| text.into_owned())
                .find(|value| !value.is_empty())?;
            Some((href, version_name))
        })
        .collect()
}

pub fn deltav_version_hrefs(xml: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    for (href, _) in deltav_version_entries(xml) {
        if !hrefs.contains(&href) {
            hrefs.push(href);
        }
    }
    hrefs
}

pub fn deltav_version_href_by_name(xml: &str, version_name: &str) -> Option<String> {
    deltav_version_entries(xml)
        .into_iter()
        .find_map(|(href, name)| (name == version_name).then_some(href))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestLocalConnectorConfigV1 {
    pub base_path: String,
    pub content_dedup: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestRemoteConnectorConfigV1 {
    pub base_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_node_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_storage_target_key: Option<String>,
    pub remote_download_strategy: aster_drive_model::types::RemoteDownloadStrategy,
    pub remote_upload_strategy: aster_drive_model::types::RemoteUploadStrategy,
    #[serde(default = "default_capacity_probe_timeout_secs")]
    pub capacity_probe_timeout_secs: u64,
}

fn default_capacity_probe_timeout_secs() -> u64 {
    10
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestS3ConnectorConfigV1 {
    pub endpoint: String,
    pub bucket: String,
    pub base_path: String,
    pub object_storage_upload_strategy: aster_drive_model::types::ObjectStorageUploadStrategy,
    pub object_storage_download_strategy: aster_drive_model::types::ObjectStorageDownloadStrategy,
    pub s3_path_style: bool,
    pub s3_region: String,
    pub s3_connect_timeout_secs: u64,
    pub s3_read_timeout_secs: u64,
    pub s3_operation_timeout_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestTencentCosConnectorConfigV1 {
    pub endpoint: String,
    pub bucket: String,
    pub base_path: String,
    pub object_storage_upload_strategy: aster_drive_model::types::ObjectStorageUploadStrategy,
    pub object_storage_download_strategy: aster_drive_model::types::ObjectStorageDownloadStrategy,
}

pub fn connector_envelope<T: Serialize>(
    connector_id: &'static str,
    values: T,
) -> aster_drive_storage::ConnectorConfigEnvelope {
    let values = serde_json::to_value(values)
        .and_then(serde_json::from_value)
        .expect("typed integration connector config should serialize as a field map");
    aster_drive_storage::ConnectorConfigEnvelope::new(
        aster_drive_storage::ConnectorId::new(connector_id),
        1,
        values,
    )
}

pub fn connector_envelope_with_schema<T: Serialize>(
    connector_id: &'static str,
    schema_version: u32,
    values: T,
) -> aster_drive_storage::ConnectorConfigEnvelope {
    let values = serde_json::to_value(values)
        .and_then(serde_json::from_value)
        .expect("typed integration connector config should serialize as a field map");
    aster_drive_storage::ConnectorConfigEnvelope::new(
        aster_drive_storage::ConnectorId::new(connector_id),
        schema_version,
        values,
    )
}

pub fn encoded_policy_config<T: Serialize>(
    connector_id: &'static str,
    values: T,
    behavior: aster_drive_storage::StoragePolicyBehaviorConfig,
) -> aster_drive_model::types::StoredStoragePolicyConfig {
    aster_drive_model::types::StoredStoragePolicyConfig(
        aster_drive_storage::encode_storage_policy_config(
            aster_drive_storage::ConnectorConfigEnvelope::new(
                aster_drive_storage::ConnectorId::new(connector_id),
                1,
                serde_json::to_value(values)
                    .expect("typed integration connector config should serialize"),
            ),
            behavior,
        )
        .expect("typed integration storage policy config should encode"),
    )
}

pub fn local_connection(
    base_path: impl Into<String>,
) -> aster_drive::storage::StoragePolicyConnectionInput {
    aster_drive::storage::StoragePolicyConnectionInput {
        storage: aster_drive::storage::StorageConnectionInput {
            connector_config: connector_envelope(
                "asterdrive.storage.local",
                TestLocalConnectorConfigV1 {
                    base_path: base_path.into(),
                    content_dedup: false,
                },
            ),
            credential: aster_drive::storage::StorageConnectorCredentialInput::None,
        },
        behavior: aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    }
}

pub fn local_connection_json(base_path: impl Into<String>) -> serde_json::Value {
    serde_json::to_value(local_connection(base_path))
        .expect("local integration connection should serialize")
}

pub fn s3_connection(
    endpoint: impl Into<String>,
    bucket: impl Into<String>,
    base_path: impl Into<String>,
    access_key: impl Into<String>,
    secret_key: impl Into<String>,
) -> aster_drive::storage::StoragePolicyConnectionInput {
    s3_connection_with_strategies(
        endpoint,
        bucket,
        base_path,
        access_key,
        secret_key,
        aster_drive_model::types::ObjectStorageUploadStrategy::RelayStream,
        aster_drive_model::types::ObjectStorageDownloadStrategy::RelayStream,
    )
}

pub fn s3_connection_json(
    endpoint: impl Into<String>,
    bucket: impl Into<String>,
    base_path: impl Into<String>,
    access_key: impl Into<String>,
    secret_key: impl Into<String>,
) -> serde_json::Value {
    serde_json::to_value(s3_connection(
        endpoint, bucket, base_path, access_key, secret_key,
    ))
    .expect("S3 integration connection should serialize")
}

pub fn s3_connection_with_strategies(
    endpoint: impl Into<String>,
    bucket: impl Into<String>,
    base_path: impl Into<String>,
    access_key: impl Into<String>,
    secret_key: impl Into<String>,
    upload_strategy: aster_drive_model::types::ObjectStorageUploadStrategy,
    download_strategy: aster_drive_model::types::ObjectStorageDownloadStrategy,
) -> aster_drive::storage::StoragePolicyConnectionInput {
    aster_drive::storage::StoragePolicyConnectionInput {
        storage: aster_drive::storage::StorageConnectionInput {
            connector_config: connector_envelope(
                "asterdrive.storage.s3",
                TestS3ConnectorConfigV1 {
                    endpoint: endpoint.into(),
                    bucket: bucket.into(),
                    base_path: base_path.into(),
                    object_storage_upload_strategy: upload_strategy,
                    object_storage_download_strategy: download_strategy,
                    s3_path_style: true,
                    s3_region: "us-east-1".to_string(),
                    s3_connect_timeout_secs: 5,
                    s3_read_timeout_secs: 30,
                    s3_operation_timeout_secs: 3_600,
                },
            ),
            credential: aster_drive::storage::StorageConnectorCredentialInput::Static(
                serde_json::to_value(TestS3StaticCredentialsV1 {
                    s3_access_key_id: access_key.into(),
                    s3_secret_access_key: secret_key.into(),
                })
                .expect("typed S3 integration credentials should serialize"),
            ),
        },
        behavior: aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    }
}

pub fn tencent_cos_connection(
    endpoint: impl Into<String>,
    bucket: impl Into<String>,
    base_path: impl Into<String>,
    secret_id: impl Into<String>,
    secret_key: impl Into<String>,
) -> aster_drive::storage::StoragePolicyConnectionInput {
    aster_drive::storage::StoragePolicyConnectionInput {
        storage: aster_drive::storage::StorageConnectionInput {
            connector_config: connector_envelope_with_schema(
                "asterdrive.storage.tencent_cos",
                1,
                TestTencentCosConnectorConfigV1 {
                    endpoint: endpoint.into(),
                    bucket: bucket.into(),
                    base_path: base_path.into(),
                    object_storage_upload_strategy:
                        aster_drive_model::types::ObjectStorageUploadStrategy::RelayStream,
                    object_storage_download_strategy:
                        aster_drive_model::types::ObjectStorageDownloadStrategy::RelayStream,
                },
            ),
            credential: aster_drive::storage::StorageConnectorCredentialInput::Static(
                serde_json::to_value(TestTencentCosStaticCredentialsV1 {
                    tencent_cos_secret_id: secret_id.into(),
                    tencent_cos_secret_key: secret_key.into(),
                })
                .expect("typed Tencent COS integration credentials should serialize"),
            ),
        },
        behavior: aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    }
}

pub fn remote_connection(
    base_path: impl Into<String>,
    remote_node_id: Option<i64>,
    remote_storage_target_key: Option<String>,
    remote_download_strategy: aster_drive_model::types::RemoteDownloadStrategy,
    remote_upload_strategy: aster_drive_model::types::RemoteUploadStrategy,
) -> aster_drive::storage::StoragePolicyConnectionInput {
    aster_drive::storage::StoragePolicyConnectionInput {
        storage: aster_drive::storage::StorageConnectionInput {
            connector_config: connector_envelope(
                "asterdrive.storage.remote",
                TestRemoteConnectorConfigV1 {
                    base_path: base_path.into(),
                    remote_node_id,
                    remote_storage_target_key,
                    remote_download_strategy,
                    remote_upload_strategy,
                    capacity_probe_timeout_secs: default_capacity_probe_timeout_secs(),
                },
            ),
            credential: aster_drive::storage::StorageConnectorCredentialInput::None,
        },
        behavior: aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    }
}

pub fn remote_connector_config(
    base_path: impl Into<String>,
    remote_node_id: Option<i64>,
    remote_storage_target_key: Option<String>,
    remote_download_strategy: aster_drive_model::types::RemoteDownloadStrategy,
    remote_upload_strategy: aster_drive_model::types::RemoteUploadStrategy,
) -> aster_drive_storage::ConnectorConfigEnvelope {
    connector_envelope(
        "asterdrive.storage.remote",
        TestRemoteConnectorConfigV1 {
            base_path: base_path.into(),
            remote_node_id,
            remote_storage_target_key,
            remote_download_strategy,
            remote_upload_strategy,
            capacity_probe_timeout_secs: default_capacity_probe_timeout_secs(),
        },
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestS3StaticCredentialsV1 {
    pub s3_access_key_id: String,
    pub s3_secret_access_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestTencentCosStaticCredentialsV1 {
    pub tencent_cos_secret_id: String,
    pub tencent_cos_secret_key: String,
}

pub fn local_policy_base_path(
    policy: &aster_drive_model::entities::storage_policy::Model,
) -> String {
    local_policy_config(policy).base_path
}

pub fn local_policy_config(
    policy: &aster_drive_model::entities::storage_policy::Model,
) -> TestLocalConnectorConfigV1 {
    aster_drive_storage::decode_storage_policy_config::<TestLocalConnectorConfigV1>(
        policy.storage_config.as_ref(),
        &aster_drive_storage::ConnectorId::new("asterdrive.storage.local"),
        1,
    )
    .expect("typed local integration policy should decode")
    .0
}

pub fn with_local_policy_base_path(
    policy: &aster_drive_model::entities::storage_policy::Model,
    base_path: impl Into<String>,
) -> aster_drive_model::types::StoredStoragePolicyConfig {
    let (mut config, behavior) =
        aster_drive_storage::decode_storage_policy_config::<TestLocalConnectorConfigV1>(
            policy.storage_config.as_ref(),
            &aster_drive_storage::ConnectorId::new("asterdrive.storage.local"),
            1,
        )
        .expect("typed local integration policy should decode");
    config.base_path = base_path.into();
    encoded_policy_config("asterdrive.storage.local", config, behavior)
}

pub fn with_local_content_dedup(
    policy: &aster_drive_model::entities::storage_policy::Model,
    enabled: bool,
) -> aster_drive_model::types::StoredStoragePolicyConfig {
    let (mut config, behavior) =
        aster_drive_storage::decode_storage_policy_config::<TestLocalConnectorConfigV1>(
            policy.storage_config.as_ref(),
            &aster_drive_storage::ConnectorId::new("asterdrive.storage.local"),
            1,
        )
        .expect("typed local integration policy should decode");
    config.content_dedup = enabled;
    encoded_policy_config("asterdrive.storage.local", config, behavior)
}

pub fn with_storage_policy_behavior(
    policy: &aster_drive_model::entities::storage_policy::Model,
    behavior: aster_drive_storage::StoragePolicyBehaviorConfig,
) -> aster_drive_model::types::StoredStoragePolicyConfig {
    let envelope: aster_drive_storage::StoragePolicyConfigEnvelope =
        serde_json::from_str(policy.storage_config.as_ref())
            .expect("typed integration storage policy envelope should decode");
    aster_drive_model::types::StoredStoragePolicyConfig(
        aster_drive_storage::encode_storage_policy_config(envelope.connector, behavior)
            .expect("typed integration storage policy config should encode"),
    )
}

pub fn s3_policy_base_path(policy: &aster_drive_model::entities::storage_policy::Model) -> String {
    aster_drive_storage::decode_storage_policy_config::<TestS3ConnectorConfigV1>(
        policy.storage_config.as_ref(),
        &aster_drive_storage::ConnectorId::new("asterdrive.storage.s3"),
        1,
    )
    .expect("typed S3 integration policy should decode")
    .0
    .base_path
}

/// Data repair migration for upload sessions marked failed after they
/// completed (#897, #922).
pub const UPLOAD_SESSION_REPAIR_MIGRATION: &str =
    "m20261217_000001_restore_completed_upload_sessions";

/// Runs `migration`'s `up` again on a fully migrated database.
///
/// Later migrations are irreversible (Forge adoption), so the whole history cannot be rolled
/// back to reapply a repair migration; applying the named migration again proves that it is
/// safe to rerun on already-repaired data.
pub async fn rerun_migration(db: &sea_orm::DatabaseConnection, migration: &str) {
    use aster_drive_migration::{CurrentMigrator, MigratorTrait as _};

    let migrations = CurrentMigrator::migrations();
    let target = migrations
        .into_iter()
        .find(|candidate| candidate.name() == migration)
        .unwrap_or_else(|| panic!("{migration} should be registered"));
    target
        .up(&aster_drive_migration::SchemaManager::new(db))
        .await
        .unwrap_or_else(|error| panic!("{migration} should apply again: {error}"));
}

/// rustfs credentials used by [`start_rustfs_bucket`] and S3 test policies.
pub const RUSTFS_ACCESS_KEY: &str = "rustfsadmin";
/// Secret paired with [`RUSTFS_ACCESS_KEY`].
pub const RUSTFS_SECRET_KEY: &str = "rustfsadmin123";
/// The MFA master key the integration-test runtime and its migration context share.
pub const TEST_MFA_SECRET_KEY: &str = "test-mfa-secret-key-for-integration-tests";

/// A rustfs S3 server in its own container, with one bucket created.
pub struct RustfsBucket {
    _container: testcontainers::ContainerAsync<testcontainers::GenericImage>,
    /// Endpoint URL of the server.
    pub endpoint: String,
    /// Name of the created bucket.
    pub bucket: String,
}

/// Starts rustfs and waits until `bucket` exists.
pub async fn start_rustfs_bucket(bucket: &str) -> RustfsBucket {
    use aws_sdk_s3::error::ProvideErrorMetadata;
    use testcontainers::{GenericImage, ImageExt, runners::AsyncRunner};

    let container = GenericImage::new("rustfs/rustfs", "1.0.0-alpha.90")
        .with_exposed_port(testcontainers::core::IntoContainerPort::tcp(9000))
        .with_env_var("RUSTFS_ACCESS_KEY", RUSTFS_ACCESS_KEY)
        .with_env_var("RUSTFS_SECRET_KEY", RUSTFS_SECRET_KEY)
        .start()
        .await
        .expect("failed to start rustfs container");
    let port = container.get_host_port_ipv4(9000).await.unwrap();
    let endpoint = format!("http://127.0.0.1:{port}");
    let client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_credential_types::Credentials::new(
                RUSTFS_ACCESS_KEY,
                RUSTFS_SECRET_KEY,
                None,
                None,
                "test",
            ))
            .endpoint_url(&endpoint)
            .force_path_style(true)
            .build(),
    );
    let mut last_error = String::new();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        loop {
            match client.create_bucket().bucket(bucket).send().await {
                Ok(_) => break,
                Err(error)
                    if matches!(
                        error.as_service_error().and_then(|error| error.code()),
                        Some("BucketAlreadyOwnedByYou" | "BucketAlreadyExists")
                    ) =>
                {
                    break;
                }
                Err(error) => last_error = error.to_string(),
            }
            // Readiness probe backoff; the condition is the bucket creation above.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
    .await;
    assert!(
        ready.is_ok(),
        "timed out waiting for bucket {bucket} at {endpoint}: {last_error}"
    );
    RustfsBucket {
        _container: container,
        endpoint,
        bucket: bucket.to_string(),
    }
}

/// Creates a relay S3 policy for `endpoint` with the rustfs credentials
/// through the admin service, which stores the credential encrypted with the
/// state's master key. Nothing needs to listen at `endpoint`.
pub async fn create_s3_policy_at(
    state: &PrimaryAppState,
    name: &str,
    endpoint: &str,
    bucket: &str,
    chunk_size: i64,
) -> aster_drive_model::entities::storage_policy::Model {
    let created = aster_drive::services::storage_policy::policy::create(
        state,
        aster_drive::services::storage_policy::policy::CreateStoragePolicyInput {
            name: name.to_string(),
            connection: s3_connection(
                endpoint,
                bucket,
                "uploads",
                RUSTFS_ACCESS_KEY,
                RUSTFS_SECRET_KEY,
            ),
            max_file_size: 0,
            chunk_size: Some(chunk_size),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect("S3 test policy should be created");
    state
        .driver_registry
        .reload_storage_policy_credentials(
            &aster_drive::services::storage_policy::credential::OauthCredentialPersistence::of(
                state,
            ),
            state.config(),
        )
        .await
        .expect("credentials should reload after creating the S3 test policy");
    aster_drive::db::repository::policy_repo::find_by_id(state.writer_db(), created.id)
        .await
        .expect("created S3 test policy should be readable")
}

pub fn remote_policy_config(
    policy: &aster_drive_model::entities::storage_policy::Model,
) -> TestRemoteConnectorConfigV1 {
    aster_drive_storage::decode_storage_policy_config::<TestRemoteConnectorConfigV1>(
        policy.storage_config.as_ref(),
        &aster_drive_storage::ConnectorId::new("asterdrive.storage.remote"),
        1,
    )
    .expect("typed remote integration policy should decode")
    .0
}

fn init_test_process_state() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {});
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
pub async fn set_foreign_key_checks(
    db: &sea_orm::DatabaseConnection,
    enabled: bool,
) -> Result<(), sea_orm::DbErr> {
    use sea_orm::ConnectionTrait;

    let sql = match (db.get_database_backend(), enabled) {
        (sea_orm::DbBackend::Sqlite, true) => "PRAGMA foreign_keys=ON;",
        (sea_orm::DbBackend::Sqlite, false) => "PRAGMA foreign_keys=OFF;",
        (sea_orm::DbBackend::Postgres, true) => "SET session_replication_role = origin;",
        (sea_orm::DbBackend::Postgres, false) => "SET session_replication_role = replica;",
        (sea_orm::DbBackend::MySql, true) => "SET FOREIGN_KEY_CHECKS = 1;",
        (sea_orm::DbBackend::MySql, false) => "SET FOREIGN_KEY_CHECKS = 0;",
        _ => return Ok(()),
    };

    db.execute_unprepared(sql).await.map(|_| ())
}

/// Installs a row trigger that runs `body` for each row matching `when` (`NEW`/`OLD` refer to
/// the row). Tests use it to land a row between a service's pre-check and its write, the way a
/// concurrent writer would. MySQL rejects a trigger body that writes the table that fired it.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
pub async fn install_row_trigger(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    event: &str,
    table: &str,
    when: &str,
    body: &str,
) {
    use sea_orm::ConnectionTrait;

    let sql = match db.get_database_backend() {
        sea_orm::DbBackend::Sqlite => format!(
            "CREATE TRIGGER {name} {event} ON {table} FOR EACH ROW WHEN {when} BEGIN {body}; END"
        ),
        sea_orm::DbBackend::Postgres => format!(
            "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             IF {when} THEN {body}; END IF; RETURN NEW; END $$; \
             CREATE TRIGGER {name} {event} ON {table} FOR EACH ROW EXECUTE FUNCTION {name}();"
        ),
        sea_orm::DbBackend::MySql => format!(
            "CREATE TRIGGER {name} {event} ON {table} FOR EACH ROW BEGIN \
             IF {when} THEN {body}; END IF; END"
        ),
        backend => panic!("unsupported test database backend: {backend:?}"),
    };
    db.execute_unprepared(&sql).await.unwrap();
}

/// Whether [`install_row_trigger`] bodies may write the table that fired them (not on MySQL).
pub fn supports_same_table_triggers(db: &sea_orm::DatabaseConnection) -> bool {
    db.get_database_backend() != sea_orm::DbBackend::MySql
}

/// A trigger statement failing with an error that is not a constraint violation.
pub fn injected_trigger_failure(db: &sea_orm::DatabaseConnection) -> &'static str {
    match db.get_database_backend() {
        sea_orm::DbBackend::Sqlite => "SELECT RAISE(ABORT, 'injected failure')",
        sea_orm::DbBackend::Postgres => "RAISE EXCEPTION 'injected failure'",
        sea_orm::DbBackend::MySql => {
            "SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected failure'"
        }
        backend => panic!("unsupported test database backend: {backend:?}"),
    }
}

pub async fn bind_policy_to_folder(
    state: &aster_drive::runtime::PrimaryAppState,
    folder_id: i64,
    policy_id: i64,
) {
    aster_drive::services::files::folder::admin_set_policy_with_audit(
        state,
        folder_id,
        Some(policy_id),
        &aster_drive::services::ops::audit::AuditContext::system(),
    )
    .await
    .expect("policy should bind to folder");
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TestDatabaseBackend {
    Sqlite,
    Postgres,
    MySql,
}

#[derive(Clone)]
struct MySqlSchemaTemplate {
    create_table_sql: Vec<String>,
    migration_rows: Vec<(String, i64)>,
}

static POSTGRES_TEST_CONTAINER: tokio::sync::OnceCell<PostgresTestContainer> =
    tokio::sync::OnceCell::const_new();
static MYSQL_TEST_CONTAINER: tokio::sync::OnceCell<MysqlTestContainer> =
    tokio::sync::OnceCell::const_new();
const POSTGRES_TEMPLATE_FIXTURE: &str = "postgres-template";
const MYSQL_TEMPLATE_FIXTURE: &str = "mysql-schema-template";
const TEST_FIXTURE_PRODUCER_VERSION: &str = env!("CARGO_PKG_VERSION");
const POSTGRES_TEST_SESSION_OPTIONS: &str =
    "-c max_parallel_workers_per_gather=0 -c max_parallel_maintenance_workers=0";
static MYSQL_SCHEMA_TEMPLATE_CACHE: tokio::sync::OnceCell<MySqlSchemaTemplate> =
    tokio::sync::OnceCell::const_new();

fn test_container_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterdrive"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn configure_mysql_test_user(admin_database_url: &str, username: &str, password: &str) {
    use sea_orm::ConnectionTrait;

    let admin_cfg = aster_drive::config::DatabaseConfig {
        url: admin_database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let admin_db =
        aster_drive::db::connect_with_metrics(&admin_cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("mysql test admin connection should succeed");

    let username = quote_mysql_string(username);
    let password = quote_mysql_string(password);
    admin_db
        .execute_unprepared(&format!(
            "CREATE USER IF NOT EXISTS {username}@'%' IDENTIFIED BY {password}"
        ))
        .await
        .expect("mysql test user should exist");
    admin_db
        .execute_unprepared(&format!(
            "ALTER USER {username}@'%' IDENTIFIED BY {password}"
        ))
        .await
        .expect("mysql test user password should be current");

    let grant_sql = format!("GRANT ALL PRIVILEGES ON *.* TO {username}@'%'");
    admin_db
        .execute_unprepared(&grant_sql)
        .await
        .expect("mysql test user grant should succeed");
    admin_db
        .close()
        .await
        .expect("mysql test user setup connection should close");
}

pub fn remember_csrf_token(session_token: &str, csrf_token: &str) {
    if session_token.is_empty() || csrf_token.is_empty() {
        return;
    }

    CSRF_LOOKUP_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(session_token.to_string(), csrf_token.to_string());
    });

    lock_csrf_registry().insert(session_token.to_string(), csrf_token.to_string());
}

pub fn seed_csrf_token(session_token: &str) -> String {
    // Forge HEAD moved its CSRF middleware into `aster_forge_auth`'s browser session; Drive's
    // product-side CSRF checks own the token until the browser session transport lands (#878).
    let csrf_token = format!("csrf-{}", uuid::Uuid::new_v4());
    remember_csrf_token(session_token, &csrf_token);
    csrf_token
}

#[track_caller]
pub fn expect_authenticated_login(
    completion: aster_drive::services::auth::mfa::PrimaryLoginCompletion,
) -> aster_drive::services::auth::local::LoginResult {
    match completion {
        aster_drive::services::auth::mfa::PrimaryLoginCompletion::Authenticated(login) => login,
        aster_drive::services::auth::mfa::PrimaryLoginCompletion::MfaRequired(_) => {
            panic!("expected login to complete without MFA challenge")
        }
    }
}

pub fn csrf_token_for(session_token: impl AsRef<str>) -> String {
    let session_token = session_token.as_ref();
    if let Some(token) = CSRF_LOOKUP_CACHE.with(|cache| cache.borrow().get(session_token).cloned())
    {
        return token;
    }

    lock_csrf_registry()
        .get(session_token)
        .cloned()
        .inspect(|csrf_token| {
            CSRF_LOOKUP_CACHE.with(|cache| {
                cache
                    .borrow_mut()
                    .insert(session_token.to_string(), csrf_token.clone());
            });
        })
        .unwrap_or_else(|| panic!("missing csrf token for session token: {session_token}"))
}

pub fn access_cookie_header(access_token: impl AsRef<str>) -> String {
    let access_token = access_token.as_ref();
    format!(
        "drive-access={access_token}; drive-csrf={}",
        csrf_token_for(access_token)
    )
}

pub fn refresh_cookie_header(refresh_token: impl AsRef<str>) -> String {
    let refresh_token = refresh_token.as_ref();
    format!(
        "drive-refresh={refresh_token}; drive-csrf={}",
        csrf_token_for(refresh_token)
    )
}

pub fn access_and_refresh_cookie_header(
    access_token: impl AsRef<str>,
    refresh_token: impl AsRef<str>,
) -> String {
    let access_token = access_token.as_ref();
    let refresh_token = refresh_token.as_ref();
    format!(
        "drive-access={access_token}; drive-refresh={refresh_token}; drive-csrf={}",
        csrf_token_for(access_token)
    )
}

pub fn csrf_header_for(session_token: impl AsRef<str>) -> (&'static str, String) {
    ("X-CSRF-Token", csrf_token_for(session_token))
}

fn configured_test_database_backend() -> TestDatabaseBackend {
    match std::env::var(TEST_DATABASE_BACKEND_ENV)
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("sqlite") => TestDatabaseBackend::Sqlite,
        Some("postgres") | Some("postgresql") => TestDatabaseBackend::Postgres,
        Some("mysql") => TestDatabaseBackend::MySql,
        Some(other) => panic!(
            "unsupported {TEST_DATABASE_BACKEND_ENV} value '{other}', expected sqlite/postgres/mysql"
        ),
    }
}

async fn start_mysql_test_container() -> MysqlTestContainer {
    let container = MysqlTestContainer::start(test_container_suite()).await;
    configure_mysql_test_user(container.root_url(), "aster", "asterpass").await;
    container
}

/// Disables PostgreSQL intra-query workers that can exhaust Docker's small default `/dev/shm`.
fn postgres_test_session_url(database_url: &str) -> String {
    let mut url = reqwest::Url::parse(database_url).expect("PostgreSQL test URL should parse");
    url.query_pairs_mut()
        .append_pair("options", POSTGRES_TEST_SESSION_OPTIONS);
    url.to_string()
}

/// Builds the product database URL with backend-specific test credentials and limits.
fn product_database_url(database_url: &str, backend: TestDatabaseBackend) -> String {
    let mut url = reqwest::Url::parse(database_url).expect("test database URL should parse");
    url.set_path("/asterdrive");
    if backend == TestDatabaseBackend::MySql {
        url.set_username("aster")
            .expect("MySQL test URL should accept a username");
        url.set_password(Some("asterpass"))
            .expect("MySQL test URL should accept a password");
    }
    let database_url = url.to_string();
    if backend == TestDatabaseBackend::Postgres {
        postgres_test_session_url(&database_url)
    } else {
        database_url
    }
}

async fn shared_test_database_urls(backend: TestDatabaseBackend) -> (String, String) {
    match backend {
        TestDatabaseBackend::Sqlite => {
            ("sqlite::memory:".to_string(), "sqlite::memory:".to_string())
        }
        TestDatabaseBackend::Postgres => {
            let container = POSTGRES_TEST_CONTAINER
                .get_or_init(|| PostgresTestContainer::start(test_container_suite()))
                .await;
            (
                container.admin_url().to_string(),
                product_database_url(container.admin_url(), backend),
            )
        }
        TestDatabaseBackend::MySql => {
            let container = MYSQL_TEST_CONTAINER
                .get_or_init(start_mysql_test_container)
                .await;
            (
                container.root_url().to_string(),
                product_database_url(container.root_url(), backend),
            )
        }
    }
}

fn sanitized_database_name_prefix(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();

    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "asterdrive".to_string()
    } else {
        trimmed.to_string()
    }
}

fn isolated_database_name(base_name: &str, max_len: usize) -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let reserved = "_it_".len() + suffix.len();
    let max_prefix_len = max_len.saturating_sub(reserved).max(1);
    let prefix: String = sanitized_database_name_prefix(base_name)
        .chars()
        .take(max_prefix_len)
        .collect();

    format!("{prefix}_it_{suffix}")
}

fn database_name_from_url(url: &reqwest::Url) -> Option<String> {
    url.path_segments()
        .and_then(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .rfind(|segment| !segment.is_empty())
                .map(str::to_string)
        })
        .filter(|value| !value.is_empty())
}

fn replace_database_name(mut url: reqwest::Url, database_name: &str) -> String {
    url.set_path(&format!("/{database_name}"));
    url.to_string()
}

fn quote_database_identifier(backend: sea_orm::DbBackend, database_name: &str) -> String {
    match backend {
        sea_orm::DbBackend::Postgres => format!("\"{}\"", database_name.replace('"', "\"\"")),
        sea_orm::DbBackend::MySql => format!("`{}`", database_name.replace('`', "``")),
        _ => database_name.to_string(),
    }
}

fn quote_mysql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn provision_isolated_test_database_url_with_template(
    admin_database_url: &str,
    database_url: &str,
    template_database_name: Option<&str>,
) -> String {
    if database_url == "sqlite::memory:" || database_url.starts_with("sqlite://") {
        return database_url.to_string();
    }

    let parsed_url = reqwest::Url::parse(database_url).unwrap();
    let base_name = database_name_from_url(&parsed_url).unwrap_or_else(|| "asterdrive".to_string());
    let backend = match parsed_url.scheme() {
        "postgres" | "postgresql" => sea_orm::DbBackend::Postgres,
        "mysql" => sea_orm::DbBackend::MySql,
        scheme => panic!("unsupported isolated test database URL scheme: {scheme}"),
    };

    let isolated_name = match backend {
        sea_orm::DbBackend::Postgres => isolated_database_name(&base_name, 63),
        sea_orm::DbBackend::MySql => isolated_database_name(&base_name, 64),
        _ => unreachable!("isolated database provisioning only supports postgres/mysql"),
    };

    match backend {
        sea_orm::DbBackend::Postgres => {
            let container = POSTGRES_TEST_CONTAINER
                .get_or_init(|| PostgresTestContainer::start(test_container_suite()))
                .await;
            let database = match template_database_name {
                Some(template) => {
                    container
                        .create_database_from_template(&isolated_name, template)
                        .await
                }
                None => container.create_database(&isolated_name).await,
            };
            postgres_test_session_url(database.url())
        }
        sea_orm::DbBackend::MySql => {
            use sea_orm::ConnectionTrait;

            let container = MYSQL_TEST_CONTAINER
                .get_or_init(start_mysql_test_container)
                .await;
            container.remember_resource(&aster_forge_test::state::TestResource::Database(
                isolated_name.clone(),
            ));

            let admin_cfg = aster_drive::config::DatabaseConfig {
                url: admin_database_url.into(),
                pool_size: 1,
                retry_count: 0,
            };
            let admin_db = aster_drive::db::connect_with_metrics(
                &admin_cfg,
                &aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .expect("MySQL test admin connection should succeed");
            admin_db
                .execute_unprepared(&format!(
                    "CREATE DATABASE {}",
                    quote_database_identifier(backend, &isolated_name)
                ))
                .await
                .expect("isolated MySQL test database should be created");
            admin_db
                .close()
                .await
                .expect("MySQL test admin connection should close");

            replace_database_name(parsed_url, &isolated_name)
        }
        _ => unreachable!("isolated database provisioning only supports postgres/mysql"),
    }
}

async fn provision_isolated_test_database_url(
    admin_database_url: &str,
    database_url: &str,
) -> String {
    provision_isolated_test_database_url_with_template(admin_database_url, database_url, None).await
}

fn database_fixture_fingerprint() -> String {
    env!("ASTER_TEST_SCHEMA_FINGERPRINT").to_string()
}

fn fixture_database_name(prefix: &str, fingerprint: &str, max_len: usize) -> String {
    let suffix: String = fingerprint
        .strip_prefix("migration-src-")
        .unwrap_or(fingerprint)
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .take(16)
        .map(char::from)
        .collect();
    let reserved = "_template_".len() + suffix.len();
    let prefix_len = max_len.saturating_sub(reserved).max(1);
    format!(
        "{}_template_{suffix}",
        sanitized_database_name_prefix(prefix)
            .chars()
            .take(prefix_len)
            .collect::<String>()
    )
}

async fn fixture_database_is_usable(database_url: &str) -> bool {
    use sea_orm::{ConnectionTrait, Statement};

    let db_cfg = aster_drive::config::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let Ok(db) =
        aster_drive::db::connect_with_metrics(&db_cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
    else {
        return false;
    };
    let backend = db.get_database_backend();
    let usable = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT 1 FROM seaql_migrations LIMIT 1",
        ))
        .await
        .is_ok();
    let closed = db.close().await.is_ok();
    usable && closed
}

async fn ensure_postgres_template_locked(
    container: &PostgresTestContainer,
    fixture_lock: &SuiteFixtureLock,
    fingerprint: &str,
) -> String {
    let container_identity = container.container_identity();
    if let Some(state) = fixture_lock.load() {
        if state.matches(
            POSTGRES_TEMPLATE_FIXTURE,
            container_identity,
            fingerprint,
            TEST_FIXTURE_PRODUCER_VERSION,
        ) && fixture_database_is_usable(&replace_database_name(
            reqwest::Url::parse(container.admin_url())
                .expect("PostgreSQL test admin URL should parse"),
            state.resource(),
        ))
        .await
        {
            return state.resource().to_string();
        }
        container.drop_shared_database(state.resource()).await;
        fixture_lock.clear();
    }

    let template_name = fixture_database_name("asterdrive_pg", fingerprint, 63);
    container.drop_shared_database(&template_name).await;
    let template = container.create_shared_database(&template_name).await;
    let db_cfg = aster_drive::config::DatabaseConfig {
        url: postgres_test_session_url(template.url()).into(),
        pool_size: 1,
        retry_count: 0,
    };
    let db =
        aster_drive::db::connect_with_metrics(&db_cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("postgres template database connection should succeed");
    use aster_drive_migration::Migrator;
    Migrator::up(&db, None)
        .await
        .expect("postgres template database migrations should succeed");
    db.close()
        .await
        .expect("postgres template database should close cleanly");

    fixture_lock.publish(&SuiteFixtureState::new(
        POSTGRES_TEMPLATE_FIXTURE,
        container_identity,
        fingerprint,
        &template_name,
        TEST_FIXTURE_PRODUCER_VERSION,
    ));
    template_name
}

async fn resolve_test_database_url_for(backend: TestDatabaseBackend) -> String {
    let (admin_database_url, database_url) = shared_test_database_urls(backend).await;
    match backend {
        TestDatabaseBackend::Postgres => {
            let container = POSTGRES_TEST_CONTAINER
                .get_or_init(|| PostgresTestContainer::start(test_container_suite()))
                .await;
            let fixture_lock =
                SuiteFixtureLock::acquire(test_container_suite(), POSTGRES_TEMPLATE_FIXTURE);
            let fingerprint = database_fixture_fingerprint();
            let template_name =
                ensure_postgres_template_locked(container, &fixture_lock, &fingerprint).await;
            provision_isolated_test_database_url_with_template(
                &admin_database_url,
                &database_url,
                Some(&template_name),
            )
            .await
        }
        _ => provision_isolated_test_database_url(&admin_database_url, &database_url).await,
    }
}

async fn resolve_test_database_url() -> String {
    resolve_test_database_url_for(configured_test_database_backend()).await
}

pub async fn postgres_test_database_url() -> String {
    resolve_test_database_url_for(TestDatabaseBackend::Postgres).await
}

pub async fn mysql_test_database_url() -> String {
    resolve_test_database_url_for(TestDatabaseBackend::MySql).await
}

pub async fn postgres_empty_test_database_url() -> String {
    let (admin_database_url, database_url) =
        shared_test_database_urls(TestDatabaseBackend::Postgres).await;
    provision_isolated_test_database_url(&admin_database_url, &database_url).await
}

pub async fn mysql_empty_test_database_url() -> String {
    let (admin_database_url, database_url) =
        shared_test_database_urls(TestDatabaseBackend::MySql).await;
    provision_isolated_test_database_url(&admin_database_url, &database_url).await
}

/// 构建一个干净的测试 PrimaryAppState。
///
/// 默认使用内存 SQLite。若设置 `ASTER_TEST_DATABASE_BACKEND=postgres|mysql`，
/// 会自动启动一个共享 testcontainers 容器，并为当前测试实例分配独立数据库。
pub async fn setup() -> PrimaryAppState {
    let (state, _mailbox) = setup_with_mailbox().await;
    state
}

/// 构建一个干净的测试 PrimaryAppState，并返回内存邮箱句柄，供断言已发送邮件。
pub async fn setup_with_mailbox() -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender)
{
    init_test_process_state();
    let database_url = resolve_test_database_url().await;
    setup_with_database_url_and_pool_size(&database_url, 1).await
}

/// 构建一个干净的测试 PrimaryAppState，并为支持并发连接的数据库配置 writer pool。
///
/// SQLite 的生产连接适配器会固定为单 writer connection；PostgreSQL/MySQL 使用调用方
/// 指定的连接数，以便集成测试覆盖真实并发事务。
pub async fn setup_with_pool_size(pool_size: u32) -> PrimaryAppState {
    setup_with_pool_size_with_mailbox(pool_size).await.0
}

/// 构建一个干净的测试 PrimaryAppState（指定 writer pool 大小），并返回内存邮箱句柄。
pub async fn setup_with_pool_size_with_mailbox(
    pool_size: u32,
) -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender) {
    init_test_process_state();
    let database_url = resolve_test_database_url().await;
    setup_with_database_url_and_pool_size(&database_url, pool_size).await
}

/// 构建使用内存缓存的测试 PrimaryAppState。
pub async fn setup_with_memory_cache() -> PrimaryAppState {
    let base = setup().await;
    let cache_config = aster_forge_cache::CacheConfig {
        backend: "memory".to_string(),
        default_ttl: 60,
        ..Default::default()
    };
    let cache = aster_forge_cache::create_cache(
        &cache_config,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("memory cache should build");

    PrimaryAppState {
        cache,
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        ..base
    }
}

/// Waits until at least `sessions` other sessions are blocked behind uncommitted writers. SQLite
/// has a single writer connection, so the blocked operations wait for the pool instead and only a
/// short pause is needed for them to queue.
pub async fn wait_for_lock_waits(state: &PrimaryAppState, sessions: i64) {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let db = state.writer_db();
    let probe = match db.get_database_backend() {
        DbBackend::Postgres => {
            "SELECT COUNT(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database()"
        }
        // InnoDB does not report this wait as `LOCK WAIT` in `innodb_trx`. The blocked
        // statement (an INSERT on the unique index, or a DELETE on the winner's next-key lock)
        // shows up as a statement that stays executing on another connection.
        DbBackend::MySql => {
            "SELECT COUNT(*) FROM information_schema.processlist WHERE db = DATABASE() \
             AND id <> CONNECTION_ID() AND command IN ('Execute', 'Query') AND info IS NOT NULL"
        }
        _ => {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    // A statement seen in several consecutive polls is blocked, not merely running.
    let mut consecutive = 0;
    loop {
        let row = db
            .query_one_raw(Statement::from_string(db.get_database_backend(), probe))
            .await
            .unwrap()
            .expect("count query returns one row");
        let waiting: i64 = row.try_get_by_index(0).unwrap();
        consecutive = if waiting >= sessions {
            consecutive + 1
        } else {
            0
        };
        if consecutive >= 10 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fewer than {sessions} sessions ever blocked behind the uncommitted writer"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

pub fn test_password_hash_policy(memory_kib: u32) -> aster_forge_crypto::PasswordHashPolicy {
    aster_forge_crypto::PasswordHashPolicy::new(
        aster_forge_crypto::PasswordHashWorkFactor::new(memory_kib, 1, 1, 32).unwrap(),
        aster_forge_crypto::PasswordHashVerificationLimits::new(64 * 1024, 3, 4, 32).unwrap(),
    )
    .unwrap()
}

pub async fn configure_test_password_hash_policy(state: &mut PrimaryAppState, memory_kib: u32) {
    configure_test_password_hash_runtime(state, memory_kib, 1).await;
}

pub async fn configure_test_password_hash_runtime(
    state: &mut PrimaryAppState,
    memory_kib: u32,
    max_concurrency: usize,
) {
    let runtime_config = std::sync::Arc::new(
        aster_drive::config::RuntimeConfig::with_password_hash_policy(
            max_concurrency,
            test_password_hash_policy(memory_kib),
        )
        .unwrap(),
    );
    runtime_config.reload(state.system_config()).await.unwrap();
    state.runtime_config = runtime_config;
    // The account kernel's credential verifiers hold a password-hash runtime built at connect;
    // reconnect the kernel so the newly configured policy also governs login and WebDAV
    // admission, matching the runtime config every other password path reads.
    let hooks_runtime = aster_drive::services::auth::account_runtime::AccountRuntimeHooks {
        writer: state.writer_db().clone(),
        driver_registry: std::sync::Arc::clone(&state.driver_registry),
        runtime_config: state.runtime_config.clone(),
        config: state.config.clone(),
        audit_writer: state.audit_writer.clone(),
        audit_store: state.audit_store.clone(),
        account_store: state.account_store.clone(),
        task_queue: state.task_queue.clone(),
        audit_health_checkpoint: state.audit_health_checkpoint.clone(),
        clock: state.clock.clone(),
        system_config: state.system_config.clone(),
        policy_snapshot: std::sync::Arc::clone(&state.policy_snapshot),
        cache: state.cache.clone(),
        config_sync: state.config_sync.clone(),
        metrics: state.metrics.clone(),
        storage_change_bus: state.storage_change_bus.clone(),
    };
    let (account_kernel, flow_worker) =
        aster_drive::services::auth::kernel::AccountKernel::connect(
            aster_drive::services::auth::kernel::AccountKernelInputs {
                db: state.writer_db(),
                runtime_config: state.runtime_config.clone(),
                config: state.config.as_ref(),
                cache: state.cache.clone(),
                audit_store: &state.audit_store,
                mail_wakeup: state.mail_outbox.wakeup().clone(),
                tasks: state.task_queue.clone(),
                runtime_id: state.config_sync.runtime_id().clone(),
                clock: state.clock.clone(),
                time_source: std::sync::Arc::new(aster_forge_utils::time::SystemClock),
                rate_limiter: None,
                hooks_runtime,
            },
        )
        .await
        .expect("the test account kernel should reconnect");
    tokio::spawn(flow_worker.run(std::future::pending::<()>()));
    state.account_kernel = account_kernel;
}

/// Creates a test account while respecting the production initialization lifecycle.
///
/// The first fixture account goes through `setup`; later fixture accounts use ordinary
/// registration. Tests that exercise setup/register behavior directly should call those service
/// functions themselves instead of this convenience helper.
pub async fn create_test_account(
    state: &PrimaryAppState,
    username: &str,
    email: &str,
    password: &str,
) -> aster_drive::errors::Result<aster_drive::services::auth::local::AuthUserInfo> {
    match aster_drive::services::system_setup::state(state.writer_db()).await? {
        aster_drive::services::system_setup::SystemSetupState::NeedsAdmin => {
            aster_drive::services::auth::local::setup(state, username, email, password).await
        }
        aster_drive::services::system_setup::SystemSetupState::Ready => {
            aster_drive::services::auth::local::create_user_by_admin(
                state, username, email, password, false,
            )
            .await
        }
        aster_drive::services::system_setup::SystemSetupState::NeedsStorage => {
            Err(aster_drive::errors::AsterError::internal_error(
                "test account helper requires storage setup to be complete",
            ))
        }
    }
}

async fn post_account_at_api_endpoint<S, B, E>(
    app: &S,
    endpoint: &str,
    username: &str,
    email: &str,
    password: &str,
) -> serde_json::Value
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    let request = actix_web::test::TestRequest::post()
        .uri(endpoint)
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        // Setup bootstraps the public site URL from the Origin header; registration links
        // (activation mail) require a configured public origin.
        .insert_header(("Origin", "http://localhost:8080"))
        .set_json(serde_json::json!({
            "username": username,
            "email": email,
            "password": password,
        }))
        .to_request();
    let response = actix_web::test::call_service(app, request).await;
    let status = response.status();
    let body: serde_json::Value = actix_web::test::read_body_json(response).await;
    assert_eq!(status, 201, "account creation should return 201: {body}");
    body
}

/// Creates the initial administrator through the public setup endpoint.
pub async fn setup_test_account_via_api<S, B, E>(
    app: &S,
    username: &str,
    email: &str,
    password: &str,
) -> i64
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    let body =
        post_account_at_api_endpoint(app, "/api/v1/auth/setup", username, email, password).await;
    body["data"]["id"]
        .as_i64()
        .expect("setup response should contain user id")
}

/// Creates an empty personal-workspace file through the canonical HTTP lifecycle.
pub async fn create_empty_file_via_api<S, B, E>(
    app: &S,
    access_token: &str,
    name: &str,
    folder_id: Option<i64>,
) -> i64
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    let request = actix_web::test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", access_cookie_header(access_token)))
        .insert_header(csrf_header_for(access_token))
        .set_json(serde_json::json!({
            "name": name,
            "folder_id": folder_id,
        }))
        .to_request();
    let response = actix_web::test::call_service(app, request).await;
    assert_eq!(
        response.status(),
        201,
        "empty file creation should return 201"
    );
    let body: serde_json::Value = actix_web::test::read_body_json(response).await;
    body["data"]["id"]
        .as_i64()
        .expect("empty file response should contain file id")
}

/// Creates an account through the production setup/register lifecycle and confirms registration
/// email when that policy is enabled.
pub async fn create_test_account_via_api<S, B, E>(
    app: &S,
    db: &sea_orm::DatabaseConnection,
    mail_sender: &std::sync::Arc<dyn aster_forge_mail::MailSender>,
    username: &str,
    email: &str,
    password: &str,
) -> i64
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    let setup_state = aster_drive::services::system_setup::state(db)
        .await
        .expect("test setup state should load");
    if setup_state == aster_drive::services::system_setup::SystemSetupState::NeedsAdmin {
        return setup_test_account_via_api(app, username, email, password).await;
    }
    assert_eq!(
        setup_state,
        aster_drive::services::system_setup::SystemSetupState::Ready,
        "test account helper requires storage setup to be complete"
    );

    let body =
        post_account_at_api_endpoint(app, "/api/v1/auth/register", username, email, password).await;
    if let Some(token) =
        extract_verification_token_from_mail_sender_or_outbox(db, mail_sender).await
    {
        activate_registered_account(app, &token, password).await;
    }
    if let Some(user_id) = body["data"]["id"].as_i64() {
        return user_id;
    }
    let forge = aster_drive::runtime::test_support::TestForgeStores::connect(db).await;
    aster_drive::db::repository::user_repo::find_by_username(db, &forge.account_store, username)
        .await
        .expect("registered account lookup should succeed")
        .expect("registered account should exist")
        .id
}

/// Activates a freshly registered account with its mailed activation link and password.
pub async fn activate_registered_account<S, B, E>(app: &S, link_or_token: &str, password: &str)
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    let token = aster_drive::services::auth::local::normalize_link_token(link_or_token);
    let request = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/register/activate")
        .set_json(serde_json::json!({
            "token": token,
            "password": password,
        }))
        .to_request();
    let response = actix_web::test::call_service(app, request).await;
    assert_eq!(
        response.status(),
        200,
        "activation should sign the account in"
    );
}

fn should_use_mysql_schema_template(database_url: &str) -> bool {
    database_url.starts_with("mysql://")
        && std::env::var("ASTER_TEST_DISABLE_MYSQL_SCHEMA_TEMPLATE").as_deref() != Ok("1")
}

async fn load_mysql_schema_template(db: &sea_orm::DatabaseConnection) -> MySqlSchemaTemplate {
    use sea_orm::{ConnectionTrait, Statement};

    let tables = db
        .query_all_raw(Statement::from_string(
            sea_orm::DbBackend::MySql,
            "SHOW FULL TABLES WHERE Table_type = 'BASE TABLE'",
        ))
        .await
        .expect("mysql schema template should list tables");

    let mut table_names: Vec<String> = tables
        .into_iter()
        .map(|row| {
            row.try_get_by_index(0)
                .expect("mysql schema template table name should exist")
        })
        .collect();
    table_names.sort();

    let mut create_table_sql = Vec::with_capacity(table_names.len());
    for table_name in &table_names {
        let ddl_row = db
            .query_one_raw(Statement::from_string(
                sea_orm::DbBackend::MySql,
                format!(
                    "SHOW CREATE TABLE {}",
                    quote_database_identifier(sea_orm::DbBackend::MySql, table_name)
                ),
            ))
            .await
            .expect("mysql schema template should load table ddl")
            .expect("mysql schema template show create table should return one row");

        let ddl: String = ddl_row
            .try_get_by_index(1)
            .expect("mysql schema template ddl should exist");
        create_table_sql.push(ddl);
    }

    let migration_rows = db
        .query_all_raw(Statement::from_string(
            sea_orm::DbBackend::MySql,
            "SELECT version, applied_at FROM seaql_migrations ORDER BY version",
        ))
        .await
        .expect("mysql schema template should load migration history")
        .into_iter()
        .map(|row| {
            let version = row
                .try_get_by_index(0)
                .expect("mysql schema template migration version should exist");
            let applied_at = row
                .try_get_by_index(1)
                .expect("mysql schema template migration timestamp should exist");
            (version, applied_at)
        })
        .collect();

    MySqlSchemaTemplate {
        create_table_sql,
        migration_rows,
    }
}

async fn ensure_mysql_schema_template_locked(
    container: &MysqlTestContainer,
    fixture_lock: &SuiteFixtureLock,
    fingerprint: &str,
) -> MySqlSchemaTemplate {
    let container_identity = container.container_identity();
    if let Some(state) = fixture_lock.load() {
        if state.matches(
            MYSQL_TEMPLATE_FIXTURE,
            container_identity,
            fingerprint,
            TEST_FIXTURE_PRODUCER_VERSION,
        ) && fixture_database_is_usable(&container.database_url(state.resource())).await
        {
            if let Some(template) = MYSQL_SCHEMA_TEMPLATE_CACHE.get() {
                return template.clone();
            }
            let db_cfg = aster_drive::config::DatabaseConfig {
                url: container.database_url(state.resource()).into(),
                pool_size: 1,
                retry_count: 0,
            };
            let db = aster_drive::db::connect_with_metrics(
                &db_cfg,
                &aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .expect("mysql schema template connection should succeed");
            let template = load_mysql_schema_template(&db).await;
            db.close()
                .await
                .expect("mysql schema template connection should close");
            let _ = MYSQL_SCHEMA_TEMPLATE_CACHE.set(template.clone());
            return template;
        }
        container.drop_shared_database(state.resource()).await;
        fixture_lock.clear();
    }

    let template_name = fixture_database_name("asterdrive_mysql", fingerprint, 64);
    container.drop_shared_database(&template_name).await;
    container.create_shared_database(&template_name).await;
    let db_cfg = aster_drive::config::DatabaseConfig {
        url: container.database_url(&template_name).into(),
        pool_size: 1,
        retry_count: 0,
    };
    let db =
        aster_drive::db::connect_with_metrics(&db_cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("mysql schema template connection should succeed");
    aster_drive_migration::Migrator::up(&db, None)
        .await
        .expect("mysql schema template migrations should succeed");
    let template = load_mysql_schema_template(&db).await;
    db.close()
        .await
        .expect("mysql schema template connection should close");
    fixture_lock.publish(&SuiteFixtureState::new(
        MYSQL_TEMPLATE_FIXTURE,
        container_identity,
        fingerprint,
        &template_name,
        TEST_FIXTURE_PRODUCER_VERSION,
    ));
    let _ = MYSQL_SCHEMA_TEMPLATE_CACHE.set(template.clone());
    template
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn clone_mysql_schema_from_template(db: &sea_orm::DatabaseConnection) {
    use sea_orm::ConnectionTrait;

    let container = MYSQL_TEST_CONTAINER
        .get_or_init(start_mysql_test_container)
        .await;
    let fixture_lock = SuiteFixtureLock::acquire(test_container_suite(), MYSQL_TEMPLATE_FIXTURE);
    let fingerprint = database_fixture_fingerprint();
    let template =
        ensure_mysql_schema_template_locked(container, &fixture_lock, &fingerprint).await;
    drop(fixture_lock);

    set_foreign_key_checks(db, false)
        .await
        .expect("mysql schema clone should disable foreign key checks");

    for ddl in &template.create_table_sql {
        db.execute_unprepared(ddl)
            .await
            .expect("mysql schema clone should create table");
    }

    if !template.migration_rows.is_empty() {
        let placeholders = std::iter::repeat_n("(?, ?)", template.migration_rows.len())
            .collect::<Vec<_>>()
            .join(", ");
        let values = template
            .migration_rows
            .iter()
            .flat_map(|(version, applied_at)| [version.clone().into(), (*applied_at).into()])
            .collect::<Vec<sea_orm::Value>>();
        db.execute_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::MySql,
            format!("INSERT INTO seaql_migrations (version, applied_at) VALUES {placeholders}"),
            values,
        ))
        .await
        .expect("mysql schema clone should restore seaql_migrations rows");
    }

    set_foreign_key_checks(db, true)
        .await
        .expect("mysql schema clone should restore foreign key checks");
}

/// 构建一个干净的测试 PrimaryAppState（指定数据库 URL）
pub async fn setup_with_database_url(database_url: &str) -> PrimaryAppState {
    setup_with_database_url_and_pool_size(database_url, 1)
        .await
        .0
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn setup_with_database_url_and_pool_size(
    database_url: &str,
    pool_size: u32,
) -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender) {
    init_test_process_state();
    let pool_size = if database_url.starts_with("sqlite:") {
        1
    } else {
        pool_size
    };
    let db_cfg = aster_drive::config::DatabaseConfig {
        url: database_url.into(),
        pool_size,
        retry_count: 0,
    };
    let writer = aster_drive::db::open(&db_cfg, &aster_drive_metrics::NoopMetrics::arc())
        .await
        .expect("test writer should open");

    // 跑迁移
    let used_mysql_schema_template = should_use_mysql_schema_template(database_url);
    if used_mysql_schema_template {
        clone_mysql_schema_from_template(writer.writer()).await;
    } else {
        let master_key = aster_forge_crypto::MasterKey::new(TEST_MFA_SECRET_KEY)
            .expect("test MFA master key should be valid");
        aster_drive_migration::Migrator::run(
            writer.writer(),
            aster_drive_migration::MigrationContext::new(
                master_key,
                None,
                aster_drive_migration::system_clock(),
            ),
        )
        .await
        .unwrap();
    }
    let db_handles = writer
        .attach_reader()
        .await
        .expect("test reader handle should attach");
    let db = db_handles.writer().clone();
    let forge = aster_drive::runtime::test_support::TestForgeStores::connect(&db).await;
    // 每个测试用独立临时目录避免并行竞争
    let test_dir = format!("/tmp/asterdrive-test-{}", uuid::Uuid::new_v4());
    let temp_dir = format!("{test_dir}/temp");
    let upload_temp_dir = format!("{test_dir}/uploads");
    let avatar_dir = format!("{test_dir}/avatar");
    std::fs::create_dir_all(&test_dir).unwrap();
    std::fs::create_dir_all(&temp_dir).unwrap();
    std::fs::create_dir_all(&upload_temp_dir).unwrap();
    std::fs::create_dir_all(&avatar_dir).unwrap();

    let config = std::sync::Arc::new(aster_drive::config::Config {
        server: aster_drive::config::ServerConfig {
            temp_dir,
            upload_temp_dir,
            follower: aster_drive::config::ServerFollowerConfig {
                master_readiness_timeout_secs: std::num::NonZeroU64::new(90).unwrap(),
                remote_storage_target_local_root: format!("{test_dir}/remote-storage-targets"),
            },
            ..Default::default()
        },
        auth: {
            let mut auth = aster_drive::config::AuthConfig::default();
            auth.jwt_secret = "test-secret-key-for-integration-tests".to_string();
            auth.share_cookie_secret = "test-share-cookie-secret-for-integration-tests".to_string();
            auth.direct_link_secret = "test-direct-link-secret-for-integration-tests".to_string();
            auth.webdav_auth_cache_secret =
                "test-webdav-auth-cache-secret-for-integration-tests".to_string();
            auth.password_hash_max_concurrency = 1;
            auth.set_envelope_key(
                aster_drive::config::MasterKeySetting::Master,
                aster_forge_crypto::MasterKey::new(TEST_MFA_SECRET_KEY)
                    .expect("test MFA master key should be valid"),
            );
            auth.set_envelope_key(
                aster_drive::config::MasterKeySetting::StorageCredential,
                aster_forge_crypto::MasterKey::new(
                    "test-storage-credential-secret-key-for-integration-tests".to_owned(),
                )
                .expect("test storage credential master key"),
            );
            auth
        },
        ..Default::default()
    });

    // 测试夹具显式创建默认本地存储策略；生产启动流程不会自动创建策略。
    use aster_drive_model::types::StoredStoragePolicyConfig;
    use aster_drive_storage::{
        ConnectorConfigEnvelope, ConnectorId, StoragePolicyBehaviorConfig,
        encode_storage_policy_config,
    };
    use chrono::Utc;
    use sea_orm::Set;
    let now = Utc::now();
    let storage_config = encode_storage_policy_config(
        ConnectorConfigEnvelope::new(
            ConnectorId::new("asterdrive.storage.local"),
            1,
            serde_json::json!({
                "base_path": test_dir.clone(),
                "content_dedup": false
            }),
        ),
        StoragePolicyBehaviorConfig::default(),
    )
    .expect("default local policy config should serialize");
    let _ = aster_drive::db::repository::policy_repo::create(
        &db,
        aster_drive_model::entities::storage_policy::ActiveModel {
            name: Set("Test Local".to_string()),
            connector_id: Set("asterdrive.storage.local".to_string()),
            storage_config: Set(StoredStoragePolicyConfig(storage_config)),
            max_file_size: Set(0),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes::empty()),
            is_default: Set(true),
            chunk_size: Set(5_242_880),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    aster_drive::services::storage_policy::policy::ensure_policy_groups_seeded(
        &forge.system_config,
        &db,
    )
    .await
    .unwrap();

    aster_drive::db::repository::config_repo::ensure_defaults_with_env(
        &forge.system_config,
        &db,
        &|_| None,
    )
    .await
    .unwrap();
    aster_drive::db::repository::config_repo::upsert(
        &forge.system_config,
        aster_drive::config::avatar::AVATAR_DIR_KEY,
        &avatar_dir,
        0,
    )
    .await
    .unwrap();

    // 测试用内存缓存。
    let cache_config = aster_forge_cache::CacheConfig::default();
    let cache = aster_forge_cache::create_cache(
        &cache_config,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("memory cache should build");

    // 初始化全局 config（WebDAV file.rs 内部调 get_config() 需要）
    // OnceLock 只设置一次，后续调用忽略
    let _ = aster_drive::config::set_config_for_test(config.clone());

    let password_hash_policy = test_password_hash_policy(8);
    let runtime_config = std::sync::Arc::new(
        aster_drive::config::RuntimeConfig::with_password_hash_policy(1, password_hash_policy)
            .unwrap(),
    );
    runtime_config.reload(&forge.system_config).await.unwrap();

    let driver_registry = std::sync::Arc::new(
        aster_drive::storage::DriverRegistry::noop().expect("built-in storage connector registry"),
    );
    let policy_snapshot = std::sync::Arc::new(aster_drive::storage::PolicySnapshot::new());
    driver_registry
        .reload_policy_snapshot(&policy_snapshot, &db)
        .await
        .unwrap();
    let mailbox = aster_forge_mail::testing::MemoryMailSender::default();
    let mail_sender = mailbox.sender();

    let storage_change_bus = aster_drive::services::events::storage_change::StorageChangeBus::new(
        aster_drive::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );

    let remote_protocol = aster_drive::runtime::PrimaryAppState::new_remote_protocol();
    remote_protocol.set_persistence_db(db.clone());
    driver_registry.set_remote_protocol(remote_protocol.clone());

    let mail_outbox = forge.mail_outbox(runtime_config.clone(), mail_sender.clone());
    let config_sync = aster_forge_config::system::ConfigSyncRuntime::disabled(
        aster_drive_migration::PRODUCT_NAMESPACE,
        aster_forge_utils::id::RuntimeId::generate(),
    );
    let hooks_runtime = aster_drive::services::auth::account_runtime::AccountRuntimeHooks {
        writer: db.clone(),
        driver_registry: std::sync::Arc::clone(&driver_registry),
        runtime_config: runtime_config.clone(),
        config: config.clone(),
        audit_writer: forge.audit_writer.clone(),
        audit_store: forge.audit_store.clone(),
        account_store: forge.account_store.clone(),
        task_queue: forge.task_queue.clone(),
        audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
        clock: forge.clock.clone(),
        system_config: forge.system_config.clone(),
        policy_snapshot: std::sync::Arc::clone(&policy_snapshot),
        cache: cache.clone(),
        config_sync: config_sync.clone(),
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        storage_change_bus: storage_change_bus.clone(),
    };
    let (account_kernel, flow_worker) =
        aster_drive::services::auth::kernel::AccountKernel::connect(
            aster_drive::services::auth::kernel::AccountKernelInputs {
                db: &db,
                runtime_config: runtime_config.clone(),
                config: config.as_ref(),
                cache: cache.clone(),
                audit_store: &forge.audit_store,
                mail_wakeup: mail_outbox.wakeup().clone(),
                tasks: forge.task_queue.clone(),
                runtime_id: config_sync.runtime_id().clone(),
                clock: forge.clock.clone(),
                time_source: std::sync::Arc::new(aster_forge_utils::time::SystemClock),
                rate_limiter: None,
                hooks_runtime,
            },
        )
        .await
        .expect("the test account kernel should connect");
    tokio::spawn(flow_worker.run(std::future::pending::<()>()));
    let state = PrimaryAppState {
        db_handles,
        clock: forge.clock.clone(),
        audit_writer: forge.audit_writer.clone(),
        audit_store: forge.audit_store.clone(),
        account_store: forge.account_store.clone(),
        account_kernel,
        audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
        system_config: forge.system_config.clone(),
        runtime_lease_store: forge.runtime_lease_store.clone(),
        scheduled_task_store: forge.scheduled_task_store.clone(),
        mail_outbox_store: forge.mail_outbox_store.clone(),
        mail_outbox,
        task_queue: forge.task_queue.clone(),
        driver_registry,
        runtime_config,
        policy_snapshot,
        config,
        cache,
        config_sync,
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        mail_sender,
        storage_change_bus,
        storage_event_streams: Default::default(),
        remote_protocol,
    };
    (state, mailbox)
}

/// Runs every due task on the product's real consumers, including Forge's
/// account-purge lane, and returns what ran.
pub async fn drain_tasks(state: &PrimaryAppState) -> aster_forge_tasks::DispatchStats {
    aster_drive::services::task::drain(state)
        .await
        .expect("due tasks should drain")
}

/// Retries one failed task through the queue and wakes consumers.
pub async fn retry_task(state: &PrimaryAppState, task_id: i64) -> aster_forge_tasks::RetryOutcome {
    let outcome = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        state
            .task_queue()
            .retry_in(txn, task_id)
            .await
            .map_err(|error| aster_drive::errors::AsterError::database_operation(error.to_string()))
    })
    .await
    .expect("task retry should commit");
    state.task_queue().wake();
    outcome
}

/// Drive the worker until one task reaches a terminal state, retaining all dispatch counters.
/// A single empty dispatch is not an idle proof: SKIP LOCKED may miss a due task while
/// another lane or a just-finished request is releasing its transaction.
pub async fn drain_task_to_terminal(
    state: &PrimaryAppState,
    task_id: i64,
) -> aster_forge_tasks::DispatchStats {
    let mut total = aster_forge_tasks::DispatchStats::default();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        total.add(
            aster_drive::services::task::drain(state)
                .await
                .expect("task dispatch should succeed"),
        );
        let task = state
            .task_queue()
            .find(task_id)
            .await
            .expect("drained task should remain observable")
            .expect("drained task row should exist");
        if task.is_terminal() {
            return total;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task did not terminate: {task:?}, dispatch: {total:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

pub async fn flush_mail_outbox(state: &PrimaryAppState) {
    drain_mail_outbox_with(state.mail_outbox(), state.mail_outbox_store()).await;
}

pub async fn flush_mail_outbox_with(
    db: &sea_orm::DatabaseConnection,
    runtime_config: &std::sync::Arc<aster_drive::config::RuntimeConfig>,
    mail_sender: &std::sync::Arc<dyn aster_forge_mail::MailSender>,
) {
    let forge = aster_drive::runtime::test_support::TestForgeStores::connect(db).await;
    let outbox = forge.mail_outbox(runtime_config.clone(), mail_sender.clone());
    drain_mail_outbox_with(&outbox, &forge.mail_outbox_store).await;
}

/// Steps the runtime's mail outbox consumer until no active row remains.
async fn drain_mail_outbox_with(
    outbox: &aster_drive::services::mail::outbox::MailOutbox,
    store: &aster_forge_mail::MailOutboxStore,
) {
    const MAX_ATTEMPTS: usize = 8;

    for attempt in 0..MAX_ATTEMPTS {
        outbox
            .dispatch_pass()
            .await
            .expect("mail outbox dispatch pass should succeed");

        let active = store
            .count_active()
            .await
            .expect("mail outbox active count should succeed");
        if active == 0 {
            return;
        }

        if attempt + 1 < MAX_ATTEMPTS {
            // 一次 dispatch 可能刚触发了同进程内的异步发送/落库链路，先让出一次调度，不再硬睡固定时长。
            tokio::task::yield_now().await;
        }
    }

    panic!("mail outbox should drain in tests");
}

/// 从 Set-Cookie header 提取指定 cookie 的值
pub fn extract_cookie<B>(resp: &actix_web::dev::ServiceResponse<B>, name: &str) -> Option<String> {
    let value = resp
        .response()
        .cookies()
        .find(|c| {
            c.name() == name
                && !c.value().is_empty()
                && c.max_age().is_none_or(|age| age.whole_seconds() != 0)
        })
        .map(|c| c.value().to_string())?;

    if matches!(name, "drive-access" | "drive-refresh")
        && let Some(csrf_token) = resp
            .response()
            .cookies()
            .find(|cookie| cookie.name() == "drive-csrf")
            .map(|cookie| cookie.value().to_string())
    {
        remember_csrf_token(&value, &csrf_token);
    }

    Some(value)
}

fn extract_token_from_content(content: &str, marker: &str) -> Option<String> {
    let (_, suffix) = content.split_once(marker)?;
    let encoded: String = suffix
        .chars()
        .take_while(|ch| !matches!(ch, '"' | '\'' | '<' | '>' | '&' | ' ' | '\r' | '\n'))
        .collect();
    if encoded.is_empty() {
        return None;
    }

    urlencoding::decode(&encoded)
        .ok()
        .map(|value| value.into_owned())
}

pub fn extract_token_from_mail_message(
    message: &aster_forge_mail::MailMessage,
    marker: &str,
) -> Option<String> {
    extract_token_from_content(&message.text_body, marker)
        .or_else(|| extract_token_from_content(&message.html_body, marker))
}

/// The verification token the activation mail for `templates` carries, read from the most
/// recently queued outbox row through the Forge store (Forge HEAD no longer exposes `as_any`
/// on its test sender, so tests read the durable outbox instead).
pub async fn extract_verification_token_from_outbox(
    db: &sea_orm::DatabaseConnection,
    templates: &[aster_forge_mail::MailTemplateCode],
) -> Option<String> {
    let store = aster_drive::runtime::test_support::TestForgeStores::connect(db)
        .await
        .mail_outbox_store;
    let row = store
        .find_latest(templates)
        .await
        .expect("mail outbox lookup should succeed")?;
    let payload: serde_json::Value = serde_json::from_str(row.payload_json.as_ref())
        .expect("mail outbox payload should be valid json");
    payload
        .get("token")
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

pub async fn extract_verification_token_from_mail_sender_or_outbox(
    db: &sea_orm::DatabaseConnection,
    _sender: &Arc<dyn aster_forge_mail::MailSender>,
) -> Option<String> {
    extract_verification_token_from_outbox(
        db,
        &[
            aster_drive::services::mail::template::MailTemplate::RegisterActivation.code(),
            aster_drive::services::mail::template::MailTemplate::ContactChangeConfirmation.code(),
        ],
    )
    .await
}

/// The most recent activation or email-change mail token queued in the outbox, when the test
/// has no mailbox handle; used by routes whose flows queue mail in the outbox.
pub async fn latest_mail_token(
    db: &sea_orm::DatabaseConnection,
    templates: &[aster_forge_mail::MailTemplateCode],
) -> Option<String> {
    extract_verification_token_from_outbox(db, templates).await
}

/// Configures a public site origin for flows that mail a link (activation, password reset,
/// email change). Tests that exercise the missing-origin refusal configure nothing.
pub fn configure_test_public_site_url(state: &PrimaryAppState) {
    state.runtime_config.apply(system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["http://localhost:8080"]"#,
    ));
}

/// Configures SMTP sender settings so external sign-in flows see mail as available.
pub fn configure_test_mail_delivery(state: &PrimaryAppState) {
    state.runtime_config.apply(system_config_model(
        aster_drive::config::mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.test",
    ));
    state.runtime_config.apply(system_config_model(
        aster_drive::config::mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.test",
    ));
}

/// Clears any public site origin bootstrapped by setup, for tests that exercise the
/// unconfigured-origin fallback or request-origin behavior.
pub fn clear_test_public_site_url(state: &PrimaryAppState) {
    state.runtime_config.apply(system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        "",
    ));
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub fn system_config_model(
    key: &str,
    value: &str,
) -> aster_forge_config::system::SystemConfigEntry {
    aster_forge_config::system::SystemConfigEntry {
        id: 0,
        key: key.to_string(),
        value: value.to_string(),
        value_type: aster_forge_config::system::ConfigValueType::String,
        requires_restart: false,
        is_sensitive: false,
        source: aster_forge_config::system::ConfigSource::System,
        visibility: aster_forge_config::system::ConfigVisibility::Private,
        namespace: String::new(),
        category: aster_drive::config::definitions::CONFIG_CATEGORY_SITE.to_string(),
        description: "test".to_string(),
        updated_at: chrono::Utc::now(),
        updated_by: None,
    }
}

/// Builds the `after_value`/`after_id` query fragment for a `StringIdCursor` page's
/// `next_cursor` object.
pub fn string_id_cursor_params(cursor: &serde_json::Value) -> String {
    let value = cursor["value"]
        .as_str()
        .expect("string id cursor should carry a value");
    let id = cursor["id"]
        .as_i64()
        .expect("string id cursor should carry an id");
    format!("after_value={}&after_id={id}", urlencoding::encode(value))
}

/// Builds the `after_created_at`/`after_id` query fragment for a `DateTimeIdCursor` page's
/// `next_cursor` object.
pub fn created_at_cursor_params(cursor: &serde_json::Value) -> String {
    let value = cursor["value"]
        .as_str()
        .expect("created-at cursor should carry a timestamp");
    let id = cursor["id"]
        .as_i64()
        .expect("created-at cursor should carry an id");
    format!(
        "after_created_at={}&after_id={id}",
        urlencoding::encode(value)
    )
}

/// Builds the `after_id` query fragment for an `IdCursor` page's `next_cursor` object.
pub fn id_cursor_params(cursor: &serde_json::Value) -> String {
    let id = cursor["id"].as_i64().expect("id cursor should carry an id");
    format!("after_id={id}")
}

/// Edits one live account's product profile (`account_profiles`) row.
///
/// Account identity columns moved to Forge's account table; tests that change product fields
/// (quota, role, policy group, preferences) update this row through its repository.
pub async fn update_test_account_profile(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    edit: impl FnOnce(&mut aster_drive_model::entities::account_profile::ActiveModel),
) -> aster_drive_model::entities::account_profile::Model {
    let profile = aster_drive::db::repository::account_profile_repo::find_by_id(db, user_id)
        .await
        .expect("test account profile lookup should succeed")
        .expect("test account profile should exist");
    let mut active: aster_drive_model::entities::account_profile::ActiveModel = profile.into();
    edit(&mut active);
    aster_drive::db::repository::account_profile_repo::update(db, active)
        .await
        .expect("test account profile update should succeed")
}

/// Sets one test account's storage quota (`0` = unlimited).
pub async fn set_test_user_quota(db: &sea_orm::DatabaseConnection, user_id: i64, quota: i64) {
    update_test_account_profile(db, user_id, |active| {
        active.storage_quota = sea_orm::Set(quota);
    })
    .await;
}

/// Sets one test account's attributed storage usage.
pub async fn set_test_user_storage_used(db: &sea_orm::DatabaseConnection, user_id: i64, used: i64) {
    update_test_account_profile(db, user_id, |active| {
        active.storage_used = sea_orm::Set(used);
    })
    .await;
}

/// Renames a test account through Forge's administrator flow (the product's admin API does not
/// expose username changes; account identity lives in Forge's account table).
pub async fn rename_test_account(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    user_id: i64,
    username: &str,
) {
    use aster_drive::errors::AsterError;
    use aster_forge_auth::accounts::lifecycle::AdminChange;
    use aster_forge_auth::sessions::{Actor, AdminLock, Recency};
    use aster_forge_auth::{AccountId, AuthConnection};
    use aster_forge_db::transaction::with_transaction;

    let username = aster_drive::services::auth::kernel::USERNAME_POLICY
        .parse(username)
        .expect("renamed test username should satisfy the product policy");
    let kernel = state.account_kernel();
    let info = aster_drive::services::ops::audit::AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> aster_drive::errors::Result<()> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(user_id), Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            let outcome = kernel
                .flows()
                .administer_in(held, &[AdminChange::Rename(&username)], &info)
                .await
                .map_err(aster_drive::services::auth::kernel::map_flow_error)?;
            assert!(
                matches!(
                    outcome.outcome(),
                    aster_forge_auth::flows::AdminOutcome::Done
                        | aster_forge_auth::flows::AdminOutcome::NothingToDo
                ),
                "account rename should succeed: {outcome:?}"
            );
            Ok(())
        },
    )
    .await
    .expect("account rename should commit");
}

/// Flushes the audit writer and reads matching entries newest-first (by id) through Forge's
/// audit store.
pub async fn forge_audit_entries(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    filter: aster_forge_audit::AuditLogFilter<'_>,
) -> Vec<aster_forge_audit::AuditLogEntry> {
    aster_drive::services::ops::audit::flush(state)
        .await
        .expect("audit flush should succeed");
    state
        .audit_store()
        .find_with_filters_cursor(aster_forge_audit::AuditLogQuery {
            filter,
            order: aster_forge_audit::AuditLogOrder {
                key: aster_forge_audit::AuditLogSortKey::Id,
                direction: aster_forge_api::SortOrder::Desc,
            },
            limit: aster_forge_api::PageLimit::new(
                aster_forge_audit::PAGE_LIMIT_MAX,
                aster_forge_audit::PAGE_LIMIT_MAX,
            ),
            cursor: None,
        })
        .await
        .expect("audit query should succeed")
        .items
}

/// Reads newest-first audit entries carrying `action` through Forge's audit store.
pub async fn forge_audit_entries_for_action(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    action: &str,
) -> Vec<aster_forge_audit::AuditLogEntry> {
    forge_audit_entries(
        state,
        aster_forge_audit::AuditLogFilter {
            action: Some(action),
            ..Default::default()
        },
    )
    .await
}

/// Reads newest-first audit entries carrying any of `actions` through Forge's audit store.
pub async fn forge_audit_entries_for_actions(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    actions: &[&str],
) -> Vec<aster_forge_audit::AuditLogEntry> {
    let mut entries = Vec::new();
    for action in actions {
        entries.extend(forge_audit_entries_for_action(state, action).await);
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.id));
    entries
}

/// Builds Drive's shared rate-limit tiers on an in-memory limiter for tests.
pub async fn test_rate_limits(
    config: &aster_drive::config::RateLimitConfig,
) -> aster_drive::api::middleware::rate_limit::RateLimits {
    let cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig::default(),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("memory cache should build");
    let limiter = aster_drive::api::middleware::rate_limit::start_rate_limiter(
        cache,
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("rate limiter should start");
    aster_drive::api::middleware::rate_limit::RateLimits::new(
        &limiter,
        config,
        &aster_forge_middleware::rate_limit::RateLimitMetrics::disabled(),
    )
    .expect("rate limits should build")
}

/// Builds the test app's shared rate-limit tiers: the auth per-IP tier is off so multi-step
/// auth tests exercise their flows instead of the five-request GCRA burst. Tests that assert
/// rate limiting call `test_rate_limits` with their own configuration.
pub async fn test_app_rate_limits(
    config: &aster_drive::config::RateLimitConfig,
) -> aster_drive::api::middleware::rate_limit::RateLimits {
    let mut config = config.clone();
    config.auth.enabled = false;
    test_rate_limits(&config).await
}

/// Wraps `$app` with the shared test client-address middleware and request defaults, using
/// `$state`'s trusted proxies. Manual `test::init_service(App::new()...)` fixtures use this
/// instead of repeating the two wraps; `$state` is any app state (or `web::Data` of one) with a
/// `config` field, and must still be live where the macro is expanded (before any move into app
/// data).
#[macro_export]
macro_rules! wrap_test_request_defaults {
    ($app:expr, $state:expr) => {
        $app.wrap(
            aster_forge_middleware::client_ip::actix::ClientAddressMiddleware::new(
                $state.config.network_trust.trusted_proxies.clone(),
            ),
        )
        .wrap(actix_web::middleware::from_fn(
            $crate::common::request_defaults::test_request_defaults,
        ))
    };
}

/// 创建标准测试 App
#[macro_export]
macro_rules! create_test_app {
    ($state:expr $(, $registry:expr)?) => {{
        use actix_web::{App, test, web};
        let state = $state;
        let db = state.writer_db().clone();
        let limits = common::test_app_rate_limits(&state.config.rate_limit).await;
        let app = wrap_test_request_defaults!(
            App::new().wrap(aster_forge_middleware::security_headers::actix::default_headers()),
            state
        );
        $(let app = app.app_data(web::Data::new($registry));)?
        test::init_service(
            app
                .app_data(web::PayloadConfig::new(
                    aster_drive::api::extractors::DEFAULT_PAYLOAD_LIMIT,
                ))
                .app_data(aster_drive::api::extractors::json_config(
                    aster_drive::api::extractors::DEFAULT_JSON_LIMIT,
                ))
                .app_data(web::Data::new(state))
                .configure(move |cfg| {
                    aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
                }),
        )
        .await
    }};
}

/// 兼容 `call_service` / `try_call_service` 两种返回路径的状态断言
#[macro_export]
macro_rules! assert_service_status {
    ($app:expr, $req:expr, $status:expr) => {{
        use actix_web::test;

        let result = test::try_call_service(&$app, $req).await;
        match result {
            Ok(resp) => assert_eq!(resp.status(), $status),
            Err(err) => {
                let resp = err.error_response();
                assert_eq!(resp.status(), $status);
            }
        }
    }};
    ($app:expr, $req:expr, $status:expr, $msg:expr) => {{
        use actix_web::test;

        let result = test::try_call_service(&$app, $req).await;
        match result {
            Ok(resp) => assert_eq!(resp.status(), $status, $msg),
            Err(err) => {
                let resp = err.error_response();
                assert_eq!(resp.status(), $status, $msg);
            }
        }
    }};
}

/// 注册 + 登录，返回 (access_cookie, refresh_cookie)
#[macro_export]
macro_rules! register_and_login {
    ($app:expr) => {{
        use actix_web::test;

        common::setup_test_account_via_api(
            &$app,
            "testuser",
            "test@example.com",
            "password123",
        )
        .await;

        // 登录
        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "identifier": "testuser",
                "password": "password123"
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200, "login should return 200");
        let access =
            common::extract_cookie(&resp, "drive-access").expect("access cookie missing");
        let refresh =
            common::extract_cookie(&resp, "drive-refresh").expect("refresh cookie missing");
        (access, refresh)
    }};
}

/// 管理员创建普通用户，返回 user_id
#[macro_export]
macro_rules! admin_create_user {
    ($app:expr, $admin_token:expr, $username:expr, $email:expr, $password:expr) => {{
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/users")
            .insert_header(("Cookie", common::access_cookie_header(&$admin_token)))
            .insert_header(common::csrf_header_for(&$admin_token))
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "username": $username,
                "email": $email,
                "password": $password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 201, "admin create user should return 201");
        let body: Value = test::read_body_json(resp).await;
        body["data"]["user"]["id"].as_i64().unwrap()
    }};
}

/// 使用用户名/邮箱登录，返回 (access_cookie, refresh_cookie)
#[macro_export]
macro_rules! login_user {
    ($app:expr, $identifier:expr, $password:expr) => {{
        use actix_web::test;

        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "identifier": $identifier,
                "password": $password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200, "login should return 200");
        let access =
            common::extract_cookie(&resp, "drive-access").expect("access cookie missing");
        let refresh =
            common::extract_cookie(&resp, "drive-refresh").expect("refresh cookie missing");
        (access, refresh)
    }};
}

#[macro_export]
/// Test helper: activate the latest registered account with its mailed link and password.
macro_rules! confirm_latest_contact_verification {
    ($app:expr, $db:expr, $mail_sender:expr, $password:expr) => {{
        if let Some(link) =
            common::extract_verification_token_from_mail_sender_or_outbox(&$db, &$mail_sender).await
        {
            common::activate_registered_account(&$app, &link, $password).await;
        }
    }};
}

/// 上传测试文件，返回 file_id
/// Drives server-owned stream/chunked data planes for integration fixtures.
/// Browser-owned presigned/provider transports require dedicated provider fixtures.
pub async fn upload_via_server_session(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    >,
    token: &str,
    files_uri: &str,
    filename: &str,
    mime_type: &str,
    content: &[u8],
) -> (actix_web::http::StatusCode, serde_json::Value) {
    use actix_web::test;

    let (files_uri, query) = files_uri.split_once('?').unwrap_or((files_uri, ""));
    let mut folder_id = None;
    let mut relative_path = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "folder_id" => folder_id = value.parse::<i64>().ok(),
            "relative_path" => {
                relative_path = urlencoding::decode(value)
                    .ok()
                    .map(|value| value.into_owned())
            }
            _ => {}
        }
    }

    let init_req = test::TestRequest::post()
        .uri(&format!("{files_uri}/upload/init"))
        .insert_header(("Cookie", access_cookie_header(token)))
        .insert_header(csrf_header_for(token))
        .set_json(serde_json::json!({
            "filename": filename,
            "mime_type": mime_type,
            "total_size": content.len(),
            "folder_id": folder_id,
            "relative_path": relative_path,
        }))
        .to_request();
    let init_resp = test::call_service(app, init_req).await;
    let init_status = init_resp.status();
    let init_body: serde_json::Value = test::read_body_json(init_resp).await;
    if init_status != actix_web::http::StatusCode::CREATED {
        return (init_status, init_body);
    }

    let upload_id = init_body["data"]["upload_id"]
        .as_str()
        .expect("non-empty upload init must return upload_id");
    let mode = init_body["data"]["mode"]
        .as_str()
        .expect("upload init must return mode");
    match mode {
        "stream" => {
            let body_req = test::TestRequest::put()
                .uri(&format!("{files_uri}/upload/{upload_id}/body"))
                .insert_header(("Cookie", access_cookie_header(token)))
                .insert_header(csrf_header_for(token))
                .insert_header(("Content-Type", "application/octet-stream"))
                .set_payload(content.to_vec())
                .to_request();
            let body_resp = test::call_service(app, body_req).await;
            let status = body_resp.status();
            return (status, test::read_body_json(body_resp).await);
        }
        "chunked" => {
            let chunk_size = usize::try_from(
                init_body["data"]["chunk_size"]
                    .as_u64()
                    .expect("chunked init must return chunk_size"),
            )
            .expect("chunk_size must fit usize");
            for (index, chunk) in content.chunks(chunk_size).enumerate() {
                let chunk_req = test::TestRequest::put()
                    .uri(&format!("{files_uri}/upload/{upload_id}/{index}"))
                    .insert_header(("Cookie", access_cookie_header(token)))
                    .insert_header(csrf_header_for(token))
                    .insert_header(("Content-Type", "application/octet-stream"))
                    .set_payload(chunk.to_vec())
                    .to_request();
                let chunk_resp = test::call_service(app, chunk_req).await;
                if chunk_resp.status() != actix_web::http::StatusCode::OK {
                    let status = chunk_resp.status();
                    return (status, test::read_body_json(chunk_resp).await);
                }
            }
        }
        other => {
            panic!("server-session test helper requires stream or chunked transport, got {other}")
        }
    }

    let complete_req = test::TestRequest::post()
        .uri(&format!("{files_uri}/upload/{upload_id}/complete"))
        .insert_header(("Cookie", access_cookie_header(token)))
        .insert_header(csrf_header_for(token))
        .to_request();
    let complete_resp = test::call_service(app, complete_req).await;
    let status = complete_resp.status();
    (status, test::read_body_json(complete_resp).await)
}

#[macro_export]
/// Test helper: create a file with content in the given folder and return its row.
macro_rules! upload_test_file {
    ($app:expr, $token:expr) => {{
        let (status, body) = common::upload_via_server_session(
            &$app,
            &$token,
            "/api/v1/files",
            "test.txt",
            "text/plain",
            b"test content",
        )
        .await;
        assert_eq!(status, 201, "upload should return 201");
        body["data"]["id"].as_i64().unwrap()
    }};
}

/// 上传指定名称测试文件，返回 file_id
#[macro_export]
macro_rules! upload_test_file_named {
    ($app:expr, $token:expr, $name:expr) => {{
        let (status, body) = common::upload_via_server_session(
            &$app,
            &$token,
            "/api/v1/files",
            $name,
            "text/plain",
            b"test content",
        )
        .await;
        assert_eq!(status, 201, "upload should return 201");
        body["data"]["id"].as_i64().unwrap()
    }};
}

/// 上传测试文件到指定文件夹，返回 file_id
#[macro_export]
macro_rules! upload_test_file_to_folder {
    ($app:expr, $token:expr, $folder_id:expr) => {{
        let uri = format!("/api/v1/files?folder_id={}", $folder_id);
        let (status, body) = common::upload_via_server_session(
            &$app,
            &$token,
            &uri,
            "test-in-folder.txt",
            "text/plain",
            b"test content in folder",
        )
        .await;
        assert_eq!(status, 201, "upload to folder should return 201");
        body["data"]["id"].as_i64().unwrap()
    }};
}

/// 构建带 WebDAV 路由的测试 App
#[macro_export]
macro_rules! setup_with_webdav {
    () => {{
        let (app, _state) = setup_with_webdav!(with_state);
        app
    }};
    (with_state) => {{
        use actix_web::{App, test, web};
        let state = common::setup().await;
        let db1 = state.writer_db().clone();
        let db2 = state.writer_db().clone();
        let webdav_config = aster_drive::config::WebDavConfig::default();
        let limits = common::test_app_rate_limits(&state.config.rate_limit).await;
        let app = test::init_service(
            wrap_test_request_defaults!(
                App::new().wrap(aster_forge_middleware::security_headers::actix::default_headers()),
                state
            )
            .app_data(web::PayloadConfig::new(
                aster_drive::api::extractors::DEFAULT_PAYLOAD_LIMIT,
            ))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(cfg, &db1, &Default::default(), &limits);
            }),
        )
        .await;
        (app, state)
    }};
}

#[macro_export]
/// Test helper: bootstrap an app state with WebDAV enabled and a stub mail sender.
macro_rules! setup_with_webdav_and_mail {
    () => {{
        use actix_web::{App, test, web};

        let state = common::setup().await;
        let db = state.writer_db().clone();
        let mail_sender = state.mail_sender.clone();
        let db1 = state.writer_db().clone();
        let db2 = state.writer_db().clone();
        let webdav_config = aster_drive::config::WebDavConfig::default();
        let limits = common::test_app_rate_limits(&state.config.rate_limit).await;
        let app = test::init_service(
            wrap_test_request_defaults!(
                App::new().wrap(aster_forge_middleware::security_headers::actix::default_headers()),
                state
            )
            .app_data(web::PayloadConfig::new(
                aster_drive::api::extractors::DEFAULT_PAYLOAD_LIMIT,
            ))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(cfg, &db1, &Default::default(), &limits);
            }),
        )
        .await;
        (app, db, mail_sender, state)
    }};
}

/// Each integration fixture owns and explicitly starts its audit worker.
pub async fn audit_writer(db: &sea_orm::DatabaseConnection) -> Arc<aster_forge_audit::AuditWriter> {
    aster_drive::runtime::test_support::TestForgeStores::connect(db)
        .await
        .audit_writer
}

/// Initialize governed administrator content access through the production service contract.
/// Storage/protocol tests share this fixture; route/auth rejection matrices live in operations.
pub async fn admin_download_init(
    state: &PrimaryAppState,
    token: &str,
    owner_user_id: i64,
    file_id: i64,
    revision_id: Option<i64>,
) -> aster_drive::services::ops::content_access::AdminDownloadInfo {
    use aster_drive::services::ops::{audit::AuditContext, content_access::*};
    aster_drive::db::repository::config_repo::upsert(
        state.system_config(),
        "admin_workspace_content_access_enabled",
        "true",
        0,
    )
    .await
    .unwrap();
    let (claims, _) = aster_drive::services::auth::local::authenticate_access_token(state, token)
        .await
        .unwrap();
    let ctx = AuditContext {
        user_id: claims.user_id,
        ip_address: None,
        user_agent: None,
    };
    let access = create(
        state,
        &claims,
        &ctx,
        &CreateAdminContentAccess {
            scope_kind: AdminScopeKind::Personal,
            target_id: owner_user_id,
            reason: Some(AdminAccessReason::DataRecovery),
            remark: None,
        },
    )
    .await
    .unwrap();
    init_download(
        state,
        &claims,
        &ctx,
        file_id,
        &AdminDownloadInitRequest {
            access_id: Some(access.id),
            revision_id,
        },
    )
    .await
    .unwrap()
}

/// Installs a trigger that makes every `event` (`UPDATE` or `DELETE`) of `table`
/// rows matching `condition` (written against the old row as `OLD`) fail, on
/// every supported backend. Tests use it to inject a database error at one
/// precise statement.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
pub async fn install_failing_trigger(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    event: &str,
    table: &str,
    condition: &str,
) {
    use sea_orm::ConnectionTrait;

    let returned = if event == "DELETE" { "OLD" } else { "NEW" };
    let statements: Vec<String> = match db.get_database_backend() {
        sea_orm::DbBackend::Sqlite => vec![format!(
            "CREATE TRIGGER {name} BEFORE {event} ON {table} WHEN {condition} \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END"
        )],
        sea_orm::DbBackend::Postgres => vec![
            format!(
                "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN IF {condition} THEN RAISE EXCEPTION 'injected failure'; END IF; \
                 RETURN {returned}; END $$"
            ),
            format!(
                "CREATE TRIGGER {name} BEFORE {event} ON {table} \
                 FOR EACH ROW EXECUTE FUNCTION {name}()"
            ),
        ],
        sea_orm::DbBackend::MySql => vec![format!(
            "CREATE TRIGGER {name} BEFORE {event} ON {table} FOR EACH ROW \
             BEGIN IF {condition} THEN \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected failure'; END IF; END"
        )],
        backend => panic!("unsupported test backend {backend:?}"),
    };
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .expect("failure trigger should install");
    }
}

/// Drops a trigger installed by [`install_failing_trigger`].
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
pub async fn drop_failing_trigger(db: &sea_orm::DatabaseConnection, name: &str, table: &str) {
    use sea_orm::ConnectionTrait;

    let statements = match db.get_database_backend() {
        sea_orm::DbBackend::Postgres => vec![
            format!("DROP TRIGGER {name} ON {table}"),
            format!("DROP FUNCTION {name}()"),
        ],
        _ => vec![format!("DROP TRIGGER {name}")],
    };
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .expect("failure trigger should drop");
    }
}

/// WebDAV test basic-auth header for one account's credentials.
pub fn webdav_basic_auth_header(username: &str, password: &str) -> String {
    use base64::Engine as _;

    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    )
}

/// A unique username for a WebDAV test account.
pub fn webdav_test_username(label: &str) -> String {
    format!("webdav-{label}-{}", uuid::Uuid::new_v4().simple())
}

/// A unique password for a WebDAV test account.
pub fn webdav_test_password(label: &str) -> String {
    format!("TEST_PASSWORD_{label}_{}", uuid::Uuid::new_v4().simple())
}

/// Creates a WebDAV account on the signed-in app state and returns its basic-auth header.
#[macro_export]
macro_rules! create_webdav_basic_auth {
    ($app:expr, $token:expr) => {{
        let username = common::webdav_test_username("basic");
        let password = common::webdav_test_password("BASIC");
        let req = actix_web::test::TestRequest::post()
            .uri("/api/v1/webdav-accounts")
            .insert_header(("Cookie", common::access_cookie_header(&$token)))
            .insert_header(common::csrf_header_for(&$token))
            .set_json(serde_json::json!({
                "username": &username,
                "password": &password
            }))
            .to_request();
        let resp = actix_web::test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 201, "create WebDAV account should return 201");
        common::webdav_basic_auth_header(&username, &password)
    }};
}
