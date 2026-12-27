//! Real multi-primary acceptance tests backed by PostgreSQL and Redis.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, Generate, KeyInit},
};
use aster_drive::runtime::test_support::TestForgeStores;
use aster_drive_migration::{Migrator, PRODUCT_NAMESPACE};
use aster_forge_mail::{
    MailOutboxCreate, MailOutboxEntry, MailOutboxStatus, MailOutboxStore, MailSupersede,
};
use aster_forge_runtime::RuntimeLeaseSnapshot;
use aster_forge_tasks::{ScheduledTaskStatus, TaskStatus as ForgeTaskStatus, TaskView};
use aster_forge_test::postgres::{PostgresTestContainer, PostgresTestDatabase};
use aster_forge_test::process::{TestProcess, available_loopback_port};
use aster_forge_test::redis::RedisTestContainer;
use aster_forge_test::smtp::SmtpTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use hkdf::Hkdf;
use reqwest::header::SET_COOKIE;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, Set,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::HashSet;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;
use tokio_util::sync::CancellationToken;

use aster_drive::storage::remote_protocol::tunnel::server::{
    REMOTE_TUNNEL_CONNECT_PATH, REMOTE_TUNNEL_PROXY_PATH_PREFIX, RemoteTunnelStreamFrame,
    RemoteTunnelStreamFrameKind, decode_stream_frame, encode_stream_frame,
};
use aster_drive::storage::remote_protocol::{
    INTERNAL_AUTH_ACCESS_KEY_HEADER, INTERNAL_AUTH_NONCE_HEADER, INTERNAL_AUTH_SIGNATURE_HEADER,
    INTERNAL_AUTH_TIMESTAMP_HEADER, INTERNAL_CONTENT_SHA256_HEADER, INTERNAL_STORAGE_BASE_PATH,
    RemoteStorageCapabilities, empty_body_sha256,
};

/// 测试辅助：签一个无 body 的内部协议请求（tunnel connect / proxy 探测）。
fn sign_internal_request(
    secret_key: &str,
    method: &str,
    path_and_query: &str,
    timestamp: i64,
    nonce: &str,
    content_length: Option<u64>,
) -> String {
    aster_drive::storage::remote_protocol::sign_internal_request(
        secret_key,
        method,
        path_and_query,
        timestamp,
        nonce,
        content_length,
        empty_body_sha256(),
    )
}

const RUNTIME_LEASE_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.background-tasks");
const ADMIN_PASSWORD: &str = "AsterDrive-E2E-Password-399!";
const POLICY_GROUP_USER_PASSWORD: &str = "AsterDrive-Policy-User-399!";
const SHARED_SECRET: &str = "asterdrive399abcdef0123456789abcdef0123456789abcdef0123456789abcd";
const INTERNAL_PROXY_SECRET: &str =
    "asterdrive399proxyabcdef0123456789abcdef0123456789abcdef012345";
const DATABASE_FAULT_ROLE_PASSWORD: &str = "AsterDriveDatabaseFault399";
const S3_CONNECTOR_ID: &str = "asterdrive.storage.s3";
const SFTP_CONNECTOR_ID: &str = "asterdrive.storage.sftp";
const LOCAL_CONNECTOR_ID: &str = "asterdrive.storage.local";
const CONNECTOR_SCHEMA_VERSION: u32 = 1;
const CONNECTOR_CREDENTIAL_FORMAT_VERSION: u32 = 1;
const STORAGE_CREDENTIAL_INFO: &[u8] = b"asterdrive:storage-credential-token:v1";
const CONNECTOR_CREDENTIAL_AAD_PREFIX: &str = "storage_policy_connector_credential";

// These test-owned mirrors keep process-level fixtures aligned with the private
// built-in connector schemas without widening production module visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiPrimaryS3ConnectorConfigV1 {
    endpoint: String,
    bucket: String,
    base_path: String,
    object_storage_upload_strategy: aster_drive_model::types::ObjectStorageUploadStrategy,
    object_storage_download_strategy: aster_drive_model::types::ObjectStorageDownloadStrategy,
    s3_path_style: bool,
    s3_region: String,
    s3_connect_timeout_secs: u64,
    s3_read_timeout_secs: u64,
    s3_operation_timeout_secs: u64,
}

impl Default for MultiPrimaryS3ConnectorConfigV1 {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:9000".to_string(),
            bucket: "asterdrive-e2e".to_string(),
            base_path: String::new(),
            object_storage_upload_strategy:
                aster_drive_model::types::ObjectStorageUploadStrategy::RelayStream,
            object_storage_download_strategy:
                aster_drive_model::types::ObjectStorageDownloadStrategy::RelayStream,
            s3_path_style: true,
            s3_region: "auto".to_string(),
            s3_connect_timeout_secs: 5,
            s3_read_timeout_secs: 30,
            s3_operation_timeout_secs: 3_600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiPrimaryS3StaticCredentialsV1 {
    s3_access_key_id: String,
    s3_secret_access_key: String,
}

impl Default for MultiPrimaryS3StaticCredentialsV1 {
    fn default() -> Self {
        Self {
            s3_access_key_id: "e2e-access".to_string(),
            s3_secret_access_key: "e2e-secret".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiPrimarySftpConnectorConfigV1 {
    endpoint: String,
    base_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sftp_host_key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiPrimaryLocalConnectorConfigV1 {
    base_path: String,
    content_dedup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiPrimaryConnectorCredentialCiphertextEnvelope {
    format_version: u32,
    connector_id: String,
    schema_version: u32,
    ciphertext: String,
}

// Multi-primary processes decrypt this stable persistence format at startup.
// Encoding it outside the application crate makes the E2E fixture exercise the
// same boundary as an already-populated database instead of calling internals.
fn encode_multi_primary_policy_config<T: Serialize>(
    connector_id: &str,
    config: T,
) -> aster_drive_model::types::StoredStoragePolicyConfig {
    let values = serde_json::to_value(config).expect("serialize multi-primary connector config");
    let encoded = aster_drive_storage::encode_storage_policy_config(
        aster_drive_storage::ConnectorConfigEnvelope::new(
            aster_drive_storage::ConnectorId::parse(connector_id)
                .expect("multi-primary connector id should be valid"),
            CONNECTOR_SCHEMA_VERSION,
            values,
        ),
        aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    )
    .expect("encode multi-primary storage policy config");
    aster_drive_model::types::StoredStoragePolicyConfig::from(encoded)
}

fn connector_credential_aad(policy_id: i64, connector_id: &str, schema_version: u32) -> String {
    format!("{CONNECTOR_CREDENTIAL_AAD_PREFIX}:{policy_id}:{connector_id}:{schema_version}")
}

fn multi_primary_credential_cipher() -> Aes256Gcm {
    let hk = Hkdf::<Sha256>::new(None, SHARED_SECRET.as_bytes());
    let mut key = [0_u8; 32];
    hk.expand(STORAGE_CREDENTIAL_INFO, &mut key)
        .expect("derive multi-primary storage credential encryption key");
    Aes256Gcm::new_from_slice(&key).expect("construct multi-primary storage credential cipher")
}

fn encrypt_multi_primary_connector_credential<T: Serialize>(
    policy_id: i64,
    connector_id: &str,
    payload: &T,
) -> String {
    let plaintext = serde_json::to_string(payload)
        .expect("serialize multi-primary connector credential payload");
    let nonce = Nonce::generate();
    let aad = connector_credential_aad(policy_id, connector_id, CONNECTOR_SCHEMA_VERSION);
    let ciphertext = multi_primary_credential_cipher()
        .encrypt(
            &nonce,
            aes_gcm::aead::Payload {
                msg: plaintext.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .expect("encrypt multi-primary connector credential payload");
    serde_json::to_string(&MultiPrimaryConnectorCredentialCiphertextEnvelope {
        format_version: CONNECTOR_CREDENTIAL_FORMAT_VERSION,
        connector_id: connector_id.to_string(),
        schema_version: CONNECTOR_SCHEMA_VERSION,
        ciphertext: format!(
            "v1:{}:{}",
            URL_SAFE_NO_PAD.encode(nonce),
            URL_SAFE_NO_PAD.encode(ciphertext)
        ),
    })
    .expect("serialize multi-primary connector credential ciphertext envelope")
}

fn decrypt_multi_primary_connector_credential<T: for<'de> Deserialize<'de>>(
    policy_id: i64,
    connector_id: &str,
    schema_version: u32,
    raw: &str,
) -> Result<T, String> {
    let envelope: MultiPrimaryConnectorCredentialCiphertextEnvelope =
        serde_json::from_str(raw).map_err(|error| error.to_string())?;
    if envelope.format_version != CONNECTOR_CREDENTIAL_FORMAT_VERSION
        || envelope.connector_id != connector_id
        || envelope.schema_version != schema_version
    {
        return Err("connector credential ciphertext envelope identity mismatch".to_string());
    }
    let mut parts = envelope.ciphertext.split(':');
    if parts.next() != Some("v1") {
        return Err("connector credential ciphertext version mismatch".to_string());
    }
    let nonce = parts
        .next()
        .ok_or_else(|| "connector credential ciphertext nonce is missing".to_string())?;
    let ciphertext = parts
        .next()
        .ok_or_else(|| "connector credential ciphertext body is missing".to_string())?;
    if parts.next().is_some() {
        return Err("connector credential ciphertext has trailing fields".to_string());
    }
    let nonce = URL_SAFE_NO_PAD
        .decode(nonce)
        .map_err(|error| error.to_string())?;
    let nonce: [u8; 12] = nonce
        .try_into()
        .map_err(|_| "connector credential nonce length mismatch".to_string())?;
    let nonce = Nonce::try_from(nonce.as_slice())
        .map_err(|_| "connector credential nonce length mismatch".to_string())?;
    let ciphertext = URL_SAFE_NO_PAD
        .decode(ciphertext)
        .map_err(|error| error.to_string())?;
    let aad = connector_credential_aad(policy_id, connector_id, schema_version);
    let plaintext = multi_primary_credential_cipher()
        .decrypt(
            &nonce,
            aes_gcm::aead::Payload {
                msg: &ciphertext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&plaintext).map_err(|error| error.to_string())
}

async fn persist_multi_primary_connector_credential<T: Serialize>(
    database: &DatabaseConnection,
    policy_id: i64,
    connector_id: &str,
    payload: &T,
) -> aster_drive_model::entities::storage_policy_connector_credential::Model {
    let ciphertext = encrypt_multi_primary_connector_credential(policy_id, connector_id, payload);
    aster_drive::db::repository::storage_policy_connector_credential_repo::upsert(
        database,
        policy_id,
        connector_id.to_string(),
        i32::try_from(CONNECTOR_SCHEMA_VERSION)
            .expect("connector schema version should fit database column"),
        ciphertext,
    )
    .await
    .expect("persist multi-primary connector credential")
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_multi_primary_s3_policy(
    database: &DatabaseConnection,
    name: &str,
    max_file_size: i64,
    is_default: bool,
) -> aster_drive_model::entities::storage_policy::Model {
    let now = Utc::now();
    let policy = aster_drive::db::repository::policy_repo::create(
        database,
        aster_drive_model::entities::storage_policy::ActiveModel {
            name: Set(name.to_string()),
            connector_id: Set(S3_CONNECTOR_ID.to_string()),
            storage_config: Set(encode_multi_primary_policy_config(
                S3_CONNECTOR_ID,
                MultiPrimaryS3ConnectorConfigV1::default(),
            )),
            max_file_size: Set(max_file_size),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes::empty()),
            is_default: Set(is_default),
            chunk_size: Set(5_242_880),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create multi-primary S3 storage policy");
    let credential = persist_multi_primary_connector_credential(
        database,
        policy.id,
        S3_CONNECTOR_ID,
        &MultiPrimaryS3StaticCredentialsV1::default(),
    )
    .await;
    assert_eq!(credential.revision, 1);
    policy
}

#[test]
fn multi_primary_policy_fixtures_encode_current_connector_contracts() {
    let s3_config = MultiPrimaryS3ConnectorConfigV1::default();
    let encoded_s3 = encode_multi_primary_policy_config(S3_CONNECTOR_ID, s3_config.clone());
    let (decoded_s3, behavior) =
        aster_drive_storage::decode_storage_policy_config::<MultiPrimaryS3ConnectorConfigV1>(
            encoded_s3.as_ref(),
            &aster_drive_storage::ConnectorId::new(S3_CONNECTOR_ID),
            CONNECTOR_SCHEMA_VERSION,
        )
        .expect("decode multi-primary S3 policy fixture");
    assert_eq!(decoded_s3, s3_config);
    assert_eq!(
        behavior,
        aster_drive_storage::StoragePolicyBehaviorConfig::default()
    );
    assert!(!encoded_s3.as_ref().contains("s3_access_key_id"));
    assert!(!encoded_s3.as_ref().contains("s3_secret_access_key"));

    let sftp_config = MultiPrimarySftpConnectorConfigV1 {
        endpoint: "sftp://127.0.0.1:22".to_string(),
        base_path: String::new(),
        sftp_host_key_fingerprint: None,
    };
    let encoded_sftp = encode_multi_primary_policy_config(SFTP_CONNECTOR_ID, sftp_config.clone());
    let (decoded_sftp, _) =
        aster_drive_storage::decode_storage_policy_config::<MultiPrimarySftpConnectorConfigV1>(
            encoded_sftp.as_ref(),
            &aster_drive_storage::ConnectorId::new(SFTP_CONNECTOR_ID),
            CONNECTOR_SCHEMA_VERSION,
        )
        .expect("decode multi-primary SFTP policy fixture");
    assert_eq!(decoded_sftp, sftp_config);
    assert!(!encoded_sftp.as_ref().contains("sftp_username"));
    assert!(!encoded_sftp.as_ref().contains("sftp_password"));
}

#[test]
fn multi_primary_connector_credential_fixture_encrypts_and_binds_identity() {
    let credentials = MultiPrimaryS3StaticCredentialsV1::default();
    let encrypted = encrypt_multi_primary_connector_credential(7, S3_CONNECTOR_ID, &credentials);

    assert!(!encrypted.contains(&credentials.s3_access_key_id));
    assert!(!encrypted.contains(&credentials.s3_secret_access_key));
    assert_eq!(
        decrypt_multi_primary_connector_credential::<MultiPrimaryS3StaticCredentialsV1>(
            7,
            S3_CONNECTOR_ID,
            CONNECTOR_SCHEMA_VERSION,
            &encrypted,
        )
        .expect("decrypt matching multi-primary connector credential fixture"),
        credentials
    );
    assert!(
        decrypt_multi_primary_connector_credential::<MultiPrimaryS3StaticCredentialsV1>(
            8,
            S3_CONNECTOR_ID,
            CONNECTOR_SCHEMA_VERSION,
            &encrypted,
        )
        .is_err(),
        "credential ciphertext must be bound to its policy"
    );
    assert!(
        decrypt_multi_primary_connector_credential::<MultiPrimaryS3StaticCredentialsV1>(
            7,
            SFTP_CONNECTOR_ID,
            CONNECTOR_SCHEMA_VERSION,
            &encrypted,
        )
        .is_err(),
        "credential envelope must reject a different connector"
    );
    assert!(
        decrypt_multi_primary_connector_credential::<MultiPrimaryS3StaticCredentialsV1>(
            7,
            S3_CONNECTOR_ID,
            CONNECTOR_SCHEMA_VERSION + 1,
            &encrypted,
        )
        .is_err(),
        "credential envelope must reject a different schema version"
    );

    let mut tampered: MultiPrimaryConnectorCredentialCiphertextEnvelope =
        serde_json::from_str(&encrypted).expect("decode encrypted fixture envelope");
    tampered.ciphertext.push('A');
    let tampered = serde_json::to_string(&tampered).expect("encode tampered fixture envelope");
    assert!(
        decrypt_multi_primary_connector_credential::<MultiPrimaryS3StaticCredentialsV1>(
            7,
            S3_CONNECTOR_ID,
            CONNECTOR_SCHEMA_VERSION,
            &tampered,
        )
        .is_err(),
        "credential ciphertext must reject tampering"
    );
}

struct DatabaseFaultRole {
    name: String,
    url: String,
}

struct SharedServices {
    postgres: PostgresTestContainer,
    database: PostgresTestDatabase,
    redis: RedisTestContainer,
    smtp: SmtpTestContainer,
    database_url: String,
    redis_url: String,
    config_topic: String,
    filesystem_root: PathBuf,
    upload_temp_dir: PathBuf,
}

impl SharedServices {
    async fn start() -> Self {
        Self::start_with_seeded_database_in_suite(true, test_suite()).await
    }

    async fn start_empty() -> Self {
        Self::start_with_seeded_database_in_suite(false, test_suite()).await
    }

    async fn start_for_redis_readiness_outage() -> Self {
        Self::start_with_seeded_database_in_suite(true, redis_readiness_test_suite()).await
    }

    async fn start_with_seeded_database_in_suite(
        seed_database: bool,
        suite: &TestContainerSuite,
    ) -> Self {
        let postgres = PostgresTestContainer::start(suite).await;
        let smtp = SmtpTestContainer::start(suite).await;
        smtp.clear_messages().await;
        let database_name = format!("asterdrive_multi_primary_{}", uuid::Uuid::new_v4().simple());
        let test_database = postgres.create_database(&database_name).await;
        let database_url = test_database.url().to_string();
        let database = test_database.connect().await;
        if seed_database {
            Migrator::run(
                &database,
                aster_drive_migration::MigrationContext::without_mfa_key(
                    aster_drive_migration::system_clock(),
                ),
            )
            .await
            .expect("apply migrations to isolated multi-primary database");
            let forge = forge_stores(&database).await;
            create_multi_primary_s3_policy(&database, "E2E Shared Object Storage", 0, true).await;
            aster_drive::services::storage_policy::policy::ensure_policy_groups_seeded(
                &forge.system_config,
                &database,
            )
            .await
            .expect("seed default E2E storage policy group");
            seed_runtime_config(&database, smtp.smtp_address().port()).await;
        }
        database
            .close()
            .await
            .expect("close isolated database seed connection");

        let redis = RedisTestContainer::start(suite).await;
        let filesystem_root = std::env::temp_dir().join(format!(
            "asterdrive-multi-primary-filesystem-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let upload_temp_dir = std::env::temp_dir().join(format!(
            "asterdrive-multi-primary-staging-{}",
            uuid::Uuid::new_v4().simple()
        ));
        tokio::fs::create_dir_all(&filesystem_root)
            .await
            .expect("create shared filesystem policy root");
        tokio::fs::create_dir_all(&upload_temp_dir)
            .await
            .expect("create shared upload staging root");

        Self {
            database_url,
            database: test_database,
            redis_url: redis.url().to_string(),
            postgres,
            redis,
            smtp,
            config_topic: format!(
                "aster_drive.multi_primary_e2e.{}",
                uuid::Uuid::new_v4().simple()
            ),
            filesystem_root,
            upload_temp_dir,
        }
    }

    async fn connect_database(&self) -> DatabaseConnection {
        self.database.connect().await
    }

    async fn cleanup_database(&self) {
        self.database.cleanup().await;
        let _ = tokio::fs::remove_dir_all(&self.filesystem_root).await;
        let _ = tokio::fs::remove_dir_all(&self.upload_temp_dir).await;
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
    )]
    async fn create_database_fault_role(&self) -> DatabaseFaultRole {
        let name = format!("asterdrive_fault_{}", uuid::Uuid::new_v4().simple());
        let database_name = self.database.name();
        let admin = Database::connect(self.postgres.admin_url())
            .await
            .expect("connect to PostgreSQL admin database for fault role");
        admin
            .execute_unprepared(&format!(
                "CREATE ROLE {name} LOGIN PASSWORD '{DATABASE_FAULT_ROLE_PASSWORD}'; \
                 GRANT CONNECT ON DATABASE {database_name} TO {name};"
            ))
            .await
            .expect("create isolated PostgreSQL fault role");
        admin
            .close()
            .await
            .expect("close PostgreSQL admin connection after creating fault role");

        let database = self.connect_database().await;
        database
            .execute_unprepared(&format!(
                "GRANT USAGE, CREATE ON SCHEMA public TO {name}; \
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {name}; \
                 GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO {name}; \
                 GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO {name};"
            ))
            .await
            .expect("grant database access to isolated PostgreSQL fault role");
        database
            .close()
            .await
            .expect("close fault role grant connection");

        let mut url = url::Url::parse(&self.database_url)
            .expect("multi-primary PostgreSQL URL should be valid");
        url.set_username(&name)
            .expect("fault role username should be URL-safe");
        url.set_password(Some(DATABASE_FAULT_ROLE_PASSWORD))
            .expect("fault role password should be URL-safe");
        DatabaseFaultRole {
            name,
            url: url.into(),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
    )]
    async fn set_database_fault_role_login(&self, role: &DatabaseFaultRole, enabled: bool) {
        let admin = Database::connect(self.postgres.admin_url())
            .await
            .expect("connect to PostgreSQL admin database for fault injection");
        let login = if enabled { "LOGIN" } else { "NOLOGIN" };
        admin
            .execute_unprepared(&format!("ALTER ROLE {} {login}", role.name))
            .await
            .expect("update PostgreSQL fault role login state");
        if !enabled {
            admin
                .execute_unprepared(&format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                     WHERE usename = '{}' AND pid <> pg_backend_pid()",
                    role.name
                ))
                .await
                .expect("terminate isolated PostgreSQL fault role sessions");
        }
        admin
            .close()
            .await
            .expect("close PostgreSQL fault injection connection");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
    )]
    async fn drop_database_fault_role(&self, role: &DatabaseFaultRole) {
        let admin = Database::connect(self.postgres.admin_url())
            .await
            .expect("connect to PostgreSQL admin database to drop fault role");
        admin
            .execute_unprepared(&format!("DROP ROLE IF EXISTS {}", role.name))
            .await
            .expect("drop isolated PostgreSQL fault role");
        admin
            .close()
            .await
            .expect("close PostgreSQL admin connection after dropping fault role");
    }
}

async fn seed_runtime_config(database: &DatabaseConnection, smtp_port: u16) {
    let forge = forge_stores(database).await;
    aster_drive::db::repository::config_repo::ensure_defaults_with_env(
        &forge.system_config,
        database,
        &|_| None::<String>,
    )
    .await
    .expect("seed runtime config defaults");

    let values = [
        (
            aster_drive::config::definitions::MAIL_OUTBOX_DISPATCH_INTERVAL_SECS_KEY,
            "1".to_string(),
        ),
        (
            aster_drive::config::definitions::BACKGROUND_TASK_DISPATCH_INTERVAL_SECS_KEY,
            "1".to_string(),
        ),
        (
            aster_drive::config::definitions::BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS_KEY,
            "1".to_string(),
        ),
        (
            aster_drive::config::definitions::REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS_KEY,
            "1".to_string(),
        ),
        (
            aster_drive::config::definitions::MAIL_SMTP_HOST_KEY,
            "127.0.0.1".to_string(),
        ),
        (
            aster_drive::config::definitions::MAIL_SMTP_PORT_KEY,
            smtp_port.to_string(),
        ),
        (
            aster_drive::config::definitions::MAIL_FROM_ADDRESS_KEY,
            "asterdrive-e2e@example.com".to_string(),
        ),
        (
            aster_drive::config::definitions::MAIL_FROM_NAME_KEY,
            "AsterDrive E2E".to_string(),
        ),
        (
            aster_drive::config::definitions::MAIL_SECURITY_KEY,
            "false".to_string(),
        ),
    ];
    for (key, value) in values {
        aster_drive::db::repository::config_repo::upsert_with_actor(
            &forge.system_config,
            key,
            &value,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("seed runtime config {key}: {error}"));
    }
}

async fn configure_default_local_policy(
    database: &DatabaseConnection,
    base_path: &std::path::Path,
    content_dedup: bool,
) -> i64 {
    let policy = aster_drive::db::repository::policy_repo::find_default(database)
        .await
        .expect("load default E2E storage policy")
        .expect("default E2E storage policy should exist");
    let policy_id = policy.id;
    let mut active: aster_drive_model::entities::storage_policy::ActiveModel = policy.into();
    active.connector_id = Set(LOCAL_CONNECTOR_ID.to_string());
    active.storage_config = Set(encode_multi_primary_policy_config(
        LOCAL_CONNECTOR_ID,
        MultiPrimaryLocalConnectorConfigV1 {
            base_path: base_path.to_string_lossy().into_owned(),
            content_dedup,
        },
    ));
    active
        .update(database)
        .await
        .expect("configure default local policy for cluster filesystem E2E");
    aster_drive::db::repository::storage_policy_connector_credential_repo::delete_by_policy(
        database, policy_id,
    )
    .await
    .expect("remove previous object-storage credentials from local policy");
    policy_id
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterdrive-multi-primary"))
}

fn redis_readiness_test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterdrive-redis-readiness"))
}

fn e2e_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct ServerProcess {
    port: u16,
    process: TestProcess,
}

impl ServerProcess {
    fn spawn(name: &str, services: &SharedServices) -> Self {
        Self::spawn_with_database_pool_size(name, services, 5)
    }

    fn spawn_with_database_pool_size(
        name: &str,
        services: &SharedServices,
        database_pool_size: u32,
    ) -> Self {
        Self::spawn_with_database_url(name, services, database_pool_size, &services.database_url)
    }

    fn spawn_with_database_url(
        name: &str,
        services: &SharedServices,
        database_pool_size: u32,
        database_url: &str,
    ) -> Self {
        Self::spawn_role_with_database_url(name, services, database_pool_size, database_url, "all")
    }

    fn spawn_role(name: &str, services: &SharedServices, role: &str) -> Self {
        Self::spawn_role_with_database_url(name, services, 5, &services.database_url, role)
    }

    fn spawn_role_with_database_url(
        name: &str,
        services: &SharedServices,
        database_pool_size: u32,
        database_url: &str,
        role: &str,
    ) -> Self {
        let port = available_loopback_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aster_drive"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ASTER__") {
                command.env_remove(key);
            }
        }
        command
            .args(["serve", role])
            .env("ASTER__DEPLOYMENT__PROFILE", "cluster")
            .env(
                "ASTER__DEPLOYMENT__INTERNAL_ENDPOINT",
                format!("http://127.0.0.1:{port}"),
            )
            .env(
                "ASTER__DEPLOYMENT__INTERNAL_PROXY_SECRET",
                INTERNAL_PROXY_SECRET,
            )
            .env("ASTER__SERVER__HOST", "127.0.0.1")
            .env("ASTER__SERVER__PORT", port.to_string())
            .env("ASTER__SERVER__WORKERS", "1")
            .env("ASTER__SERVER__UPLOAD_TEMP_DIR", &services.upload_temp_dir)
            .env("ASTER__DATABASE__URL", database_url)
            .env("ASTER__DATABASE__POOL_SIZE", database_pool_size.to_string())
            .env("ASTER__CACHE__BACKEND", "redis")
            .env("ASTER__CACHE__ENDPOINT", &services.redis_url)
            .env("ASTER__CONFIG_SYNC__BACKEND", "redis")
            .env("ASTER__CONFIG_SYNC__ENDPOINT", &services.redis_url)
            .env("ASTER__CONFIG_SYNC__TOPIC", &services.config_topic)
            .env("ASTER__AUTH__JWT_SECRET", SHARED_SECRET)
            .env("ASTER__AUTH__SHARE_COOKIE_SECRET", SHARED_SECRET)
            .env("ASTER__AUTH__DIRECT_LINK_SECRET", SHARED_SECRET)
            .env("ASTER__AUTH__MFA_SECRET_KEY", SHARED_SECRET)
            .env("ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY", SHARED_SECRET)
            .env("ASTER__AUTH__BOOTSTRAP_INSECURE_COOKIES", "true")
            .env("ASTER__LOGGING__LEVEL", "warn");
        let process = TestProcess::spawn(name, &mut command);

        Self { port, process }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn name(&self) -> &str {
        self.process.name()
    }

    fn terminate(&mut self) {
        self.process.terminate();
    }

    #[cfg(unix)]
    fn terminate_gracefully(&mut self) {
        assert!(
            self.process.terminate_gracefully(Duration::from_secs(20)),
            "primary {} did not stop after SIGTERM\n{}",
            self.name(),
            self.diagnostics()
        );
    }

    fn assert_running(&mut self) {
        self.process.assert_running();
    }

    fn diagnostics(&self) -> String {
        self.process.diagnostics()
    }
}

async fn wait_for_health(client: &aster_forge_http::HttpClient, server: &mut ServerProcess) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        server.assert_running();
        if let Ok(response) = client
            .get(format!("{}/health", server.base_url()))
            .send()
            .await
            && response.status().is_success()
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary {} did not become healthy\n{}",
                server.name(),
                server.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_ready_code(
    client: &aster_forge_http::HttpClient,
    server: &mut ServerProcess,
    expected_code: &str,
    timeout: Duration,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server.assert_running();
        let last_response = match client
            .get(format!("{}/health/ready", server.base_url()))
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status();
                match response.json::<Value>().await {
                    Ok(body) if body["code"] == expected_code => return body,
                    Ok(body) => format!("{status}: {body}"),
                    Err(error) => format!("{status}: {error}"),
                }
            }
            Err(error) => error.to_string(),
        };

        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for readiness code {expected_code} from {}: {}",
            server.name(),
            last_response
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_ready_status(
    client: &aster_forge_http::HttpClient,
    server: &mut ServerProcess,
    expected_status: reqwest::StatusCode,
    timeout: Duration,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server.assert_running();
        let response = client
            .get(format!("{}/health/ready", server.base_url()))
            .send()
            .await;
        let last_response = match response {
            Ok(response) => {
                let status = response.status();
                match response.json::<Value>().await {
                    Ok(body) if status == expected_status => return body,
                    Ok(body) => format!("{status}: {body}"),
                    Err(error) => format!("{status}: {error}"),
                }
            }
            Err(error) => error.to_string(),
        };

        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for readiness status {expected_status} from {}: {}",
            server.name(),
            last_response
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn setup_and_login(client: &aster_forge_http::HttpClient, server: &ServerProcess) -> String {
    let setup_response = client
        .post(format!("{}/api/v1/auth/setup", server.base_url()))
        .json(&json!({
            "username": "admin",
            "email": "admin@example.com",
            "password": ADMIN_PASSWORD,
        }))
        .send()
        .await
        .expect("send initial admin setup request");
    let setup_status = setup_response.status();
    let setup_body = setup_response.text().await.expect("read setup response");
    assert_eq!(
        setup_status.as_u16(),
        201,
        "admin setup failed: {setup_body}"
    );

    login(client, server, "admin", ADMIN_PASSWORD).await
}

async fn login(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    identifier: &str,
    password: &str,
) -> String {
    let login_response = client
        .post(format!("{}/api/v1/auth/login", server.base_url()))
        .json(&json!({
            "identifier": identifier,
            "password": password,
        }))
        .send()
        .await
        .expect("send login request");
    let login_status = login_response.status();
    let access_token = cookie_value(&login_response, "drive-access");
    let login_body = login_response.text().await.expect("read login response");
    assert!(
        login_status.is_success(),
        "login for {identifier} failed with {login_status}: {login_body}"
    );
    access_token.unwrap_or_else(|| {
        panic!("login response for {identifier} omitted drive-access: {login_body}")
    })
}

async fn init_chunked_upload(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    filename: &str,
    total_size: usize,
) -> Value {
    let response = client
        .post(format!("{}/api/v1/files/upload/init", server.base_url()))
        .bearer_auth(access_token)
        .json(&json!({
            "filename": filename,
            "total_size": i64::try_from(total_size).expect("test upload size should fit i64"),
        }))
        .send()
        .await
        .expect("send cluster filesystem upload init");
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .expect("decode cluster filesystem upload init response");
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["mode"], "chunked", "{body}");
    body["data"].clone()
}

async fn put_upload_chunk(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    upload_id: &str,
    chunk_number: i32,
    body: Vec<u8>,
) -> Value {
    let response = client
        .put(format!(
            "{}/api/v1/files/upload/{upload_id}/{chunk_number}",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(body)
        .send()
        .await
        .expect("send cluster filesystem upload chunk");
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .expect("decode cluster filesystem chunk response");
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    body["data"].clone()
}

async fn upload_progress(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    upload_id: &str,
) -> (reqwest::StatusCode, Value) {
    let response = client
        .get(format!(
            "{}/api/v1/files/upload/{upload_id}",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .send()
        .await
        .expect("query cluster filesystem upload progress");
    let status = response.status();
    let body = response
        .json()
        .await
        .expect("decode cluster filesystem upload progress");
    (status, body)
}

async fn complete_upload_request(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    upload_id: &str,
) -> (reqwest::StatusCode, Value) {
    let response = client
        .post(format!(
            "{}/api/v1/files/upload/{upload_id}/complete",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .json(&json!({}))
        .send()
        .await
        .expect("complete cluster filesystem upload");
    let status = response.status();
    let body = response
        .json()
        .await
        .expect("decode cluster filesystem completion response");
    (status, body)
}

async fn download_file(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    file_id: i64,
) -> Vec<u8> {
    let response = client
        .get(format!(
            "{}/api/v1/files/{file_id}/download",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .send()
        .await
        .expect("download cluster filesystem file");
    let status = response.status();
    let body = response
        .bytes()
        .await
        .expect("read cluster filesystem download body");
    assert_eq!(status, reqwest::StatusCode::OK, "{body:?}");
    body.to_vec()
}

fn cookie_value(response: &reqwest::Response, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            value
                .strip_prefix(&prefix)
                .and_then(|value| value.split(';').next())
                .map(str::to_string)
        })
}

async fn set_registration_enabled(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    enabled: bool,
) {
    let response = client
        .put(format!(
            "{}/api/v1/admin/config/auth_allow_user_registration",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .json(&json!({ "value": enabled.to_string() }))
        .send()
        .await
        .expect("send runtime config mutation");
    let status = response.status();
    let body = response
        .text()
        .await
        .expect("read config mutation response");
    assert!(
        status.is_success(),
        "config mutation failed with {status}: {body}"
    );
}

async fn registration_enabled(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
) -> bool {
    let response = client
        .post(format!("{}/api/v1/auth/check", server.base_url()))
        .send()
        .await
        .expect("send public runtime config probe");
    let status = response.status();
    let body: Value = response.json().await.expect("decode public config probe");
    assert!(status.is_success(), "public config probe failed: {body}");
    body["data"]["allow_user_registration"]
        .as_bool()
        .expect("allow_user_registration should be boolean")
}

async fn wait_for_registration_enabled(
    client: &aster_forge_http::HttpClient,
    server: &mut ServerProcess,
    expected: bool,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server.assert_running();
        if registration_enabled(client, server).await == expected {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary {} did not reconcile allow_user_registration={expected}\n{}",
                server.name(),
                server.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn forge_stores(database: &DatabaseConnection) -> TestForgeStores {
    TestForgeStores::connect(database).await
}

async fn wait_for_runtime_lease(
    forge: &TestForgeStores,
    server: &mut ServerProcess,
) -> RuntimeLeaseSnapshot {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        server.assert_running();
        if let Some(lease) = forge
            .runtime_lease_store
            .find(&RUNTIME_LEASE_ID)
            .await
            .expect("query runtime lease")
        {
            return lease;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary {} did not acquire runtime lease\n{}",
                server.name(),
                server.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn load_single_runtime_lease(forge: &TestForgeStores) -> RuntimeLeaseSnapshot {
    forge
        .runtime_lease_store
        .find(&RUNTIME_LEASE_ID)
        .await
        .expect("query runtime lease")
        .expect("runtime lease should exist")
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn assert_single_live_runtime_lease(forge: &TestForgeStores) -> RuntimeLeaseSnapshot {
    let lease = load_single_runtime_lease(forge).await;
    assert!(!lease.is_released(), "runtime lease must not be released");
    assert!(
        lease.owner.expires_at > Utc::now(),
        "active runtime lease must not be expired"
    );
    lease
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn wait_for_new_runtime_owner(
    forge: &TestForgeStores,
    server: &mut ServerProcess,
    previous_owner: &str,
    timeout: Duration,
) -> RuntimeLeaseSnapshot {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server.assert_running();
        if let Some(lease) = forge
            .runtime_lease_store
            .find(&RUNTIME_LEASE_ID)
            .await
            .expect("query runtime lease during takeover")
            && lease.owner.owner_id != previous_owner
        {
            assert!(
                lease.owner.expires_at > Utc::now(),
                "new runtime lease owner must publish a live expiration"
            );
            return lease;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary {} did not take over the runtime lease\n{}",
                server.name(),
                server.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn create_trash_purge_task(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
) -> i64 {
    let response = client
        .delete(format!("{}/api/v1/trash", server.base_url()))
        .bearer_auth(access_token)
        .send()
        .await
        .expect("create trash purge task");
    let status = response.status();
    let body: Value = response.json().await.expect("decode trash purge response");
    assert!(status.is_success(), "trash purge request failed: {body}");
    body["data"]["id"]
        .as_i64()
        .expect("trash purge response should include task id")
}

fn task_status(view: &TaskView) -> ForgeTaskStatus {
    view.lifecycle().phase.status()
}

fn task_token(view: &TaskView) -> i64 {
    view.lifecycle().token.get()
}

async fn wait_for_background_task(
    forge: &TestForgeStores,
    task_id: i64,
    server_a: &mut ServerProcess,
    server_b: &mut ServerProcess,
    timeout: Duration,
) -> TaskView {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server_a.assert_running();
        server_b.assert_running();
        let task = forge
            .task_queue
            .find(task_id)
            .await
            .expect("query background task")
            .expect("background task should exist");
        let status = task_status(&task);
        if matches!(
            status,
            ForgeTaskStatus::Succeeded | ForgeTaskStatus::Failed | ForgeTaskStatus::Canceled
        ) {
            return task;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "background task {task_id} did not finish: {status:?}\n{}\n{}",
                server_a.diagnostics(),
                server_b.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn create_due_invitation_mail(store: &MailOutboxStore, database: &DatabaseConnection) -> i64 {
    let payload = aster_drive::services::mail::template::MailTemplatePayload::user_invitation(
        "e2e@example.com",
        "https://drive.example.com/invite/e2e",
        "AsterDrive E2E",
        "1 hour",
    )
    .to_stored()
    .expect("serialize E2E mail payload");
    let request = MailOutboxCreate {
        idempotency_key: format!("e2e-invitation-{}", uuid::Uuid::new_v4()),
        template_code: aster_drive::services::mail::template::MailTemplate::UserInvitation.code(),
        to_address: "e2e@example.com".to_string(),
        to_name: Some("E2E Recipient".to_string()),
        payload_json: payload,
        supersede: MailSupersede::Never,
    };
    aster_forge_db::transaction::with_transaction(database, async |txn| {
        store
            .create_in(txn, request)
            .await
            .map_err(|error| aster_drive::errors::AsterError::database_operation(error.to_string()))
            .map(|outcome| outcome.into_entry().id)
    })
    .await
    .expect("create E2E mail outbox row")
}

async fn wait_for_mail_outbox_sent(
    store: &MailOutboxStore,
    outbox_id: i64,
    services: &SharedServices,
    server_a: &mut ServerProcess,
    server_b: &mut ServerProcess,
) -> MailOutboxEntry {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        server_a.assert_running();
        server_b.assert_running();
        let row = store
            .find(outbox_id)
            .await
            .expect("query mail outbox row")
            .expect("mail outbox row should exist");
        let messages = services.smtp.message_count().await;
        if row.status == MailOutboxStatus::Sent && messages >= 1 {
            return row;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "mail outbox row {outbox_id} did not send: status={:?}, accepted={}\n{}\n{}",
                row.status,
                messages,
                server_a.diagnostics(),
                server_b.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn scheduled_task_statuses(forge: &TestForgeStores) -> Vec<ScheduledTaskStatus> {
    forge
        .scheduled_task_store
        .statuses(&PRODUCT_NAMESPACE)
        .await
        .expect("query scheduled task statuses")
}

fn assert_single_scheduled_catalog_entry(statuses: &[ScheduledTaskStatus]) {
    let names: HashSet<&str> = statuses.iter().map(|status| status.name.as_str()).collect();
    assert_eq!(
        names.len(),
        statuses.len(),
        "the scheduled task catalog must hold one row per task name"
    );
}

struct SyntheticTunnelFollower {
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl SyntheticTunnelFollower {
    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("synthetic tunnel follower should stop before timeout")
            .expect("synthetic tunnel follower task should join");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn seed_reverse_tunnel_node(
    database: &DatabaseConnection,
) -> aster_drive_model::entities::managed_follower::Model {
    let now = Utc::now();
    let node = aster_drive_model::entities::managed_follower::ActiveModel {
        name: Set("multi-primary reverse tunnel follower".to_string()),
        base_url: Set(String::new()),
        access_key: Set(format!("e2e-access-{}", uuid::Uuid::new_v4().simple())),
        secret_key: Set(format!("e2e-secret-{}", uuid::Uuid::new_v4().simple())),
        is_enabled: Set(true),
        transport_mode: Set(aster_drive_model::types::RemoteNodeTransportMode::ReverseTunnel),
        last_capabilities: Set("{}".to_string()),
        last_probe_error: Set(String::new()),
        last_probe_at: Set(None),
        tunnel_runtime_error: Set(String::new()),
        tunnel_last_handshake_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(database)
    .await
    .expect("insert reverse tunnel E2E remote node");

    aster_drive_model::entities::follower_enrollment_session::ActiveModel {
        managed_follower_id: Set(node.id),
        token_hash: Set(format!("e2e-token-{}", uuid::Uuid::new_v4().simple())),
        ack_token_hash: Set(format!("e2e-ack-{}", uuid::Uuid::new_v4().simple())),
        expires_at: Set(now + chrono::Duration::minutes(30)),
        redeemed_at: Set(Some(now)),
        acked_at: Set(Some(now)),
        invalidated_at: Set(None),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(database)
    .await
    .expect("mark reverse tunnel E2E enrollment complete");
    node
}

async fn defer_remote_node_health_tests(database: &DatabaseConnection) {
    let forge = forge_stores(database).await;
    aster_drive::db::repository::config_repo::upsert_with_actor(
        &forge.system_config,
        aster_drive::config::definitions::REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS_KEY,
        "3600",
        None,
    )
    .await
    .expect("defer automatic remote-node health tests during tunnel routing E2E");
}

fn spawn_synthetic_tunnel_follower(
    primary_url: String,
    remote_node: aster_drive_model::entities::managed_follower::Model,
) -> SyntheticTunnelFollower {
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        while !worker_shutdown.is_cancelled() {
            let result = run_synthetic_tunnel_connection(
                &primary_url,
                &remote_node,
                worker_shutdown.clone(),
            )
            .await;
            if worker_shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = result {
                tracing::debug!("synthetic reverse tunnel reconnecting after: {error}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    SyntheticTunnelFollower { shutdown, task }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn run_synthetic_tunnel_connection(
    primary_url: &str,
    remote_node: &aster_drive_model::entities::managed_follower::Model,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let ws_url = format!(
        "{}{}",
        primary_url.replacen("http://", "ws://", 1),
        REMOTE_TUNNEL_CONNECT_PATH
    );
    let timestamp = Utc::now().timestamp();
    let nonce = uuid::Uuid::new_v4().to_string();
    let signature = sign_internal_request(
        &remote_node.secret_key,
        "GET",
        REMOTE_TUNNEL_CONNECT_PATH,
        timestamp,
        &nonce,
        None,
    );
    let mut request = ws_url
        .into_client_request()
        .map_err(|error| format!("build synthetic tunnel websocket request: {error}"))?;
    let headers = request.headers_mut();
    headers.insert(
        INTERNAL_AUTH_ACCESS_KEY_HEADER,
        HeaderValue::from_str(&remote_node.access_key)
            .map_err(|error| format!("set synthetic tunnel access key: {error}"))?,
    );
    headers.insert(
        INTERNAL_AUTH_TIMESTAMP_HEADER,
        HeaderValue::from_str(&timestamp.to_string())
            .map_err(|error| format!("set synthetic tunnel timestamp: {error}"))?,
    );
    headers.insert(
        INTERNAL_AUTH_NONCE_HEADER,
        HeaderValue::from_str(&nonce)
            .map_err(|error| format!("set synthetic tunnel nonce: {error}"))?,
    );
    headers.insert(
        INTERNAL_AUTH_SIGNATURE_HEADER,
        HeaderValue::from_str(&signature)
            .map_err(|error| format!("set synthetic tunnel signature: {error}"))?,
    );
    headers.insert(
        INTERNAL_CONTENT_SHA256_HEADER,
        HeaderValue::from_static(empty_body_sha256()),
    );

    let (socket, _) = connect_async(request)
        .await
        .map_err(|error| format!("connect synthetic tunnel websocket: {error}"))?;
    let (mut writer, mut reader) = socket.split();
    loop {
        let message = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            message = reader.next() => message,
        };
        let Some(message) = message else {
            return Ok(());
        };
        match message.map_err(|error| format!("read synthetic tunnel websocket: {error}"))? {
            WsMessage::Binary(bytes) => {
                let start = decode_stream_frame(bytes)
                    .map_err(|error| format!("decode synthetic tunnel frame: {error}"))?;
                if start.kind != RemoteTunnelStreamFrameKind::RequestStart {
                    return Err(format!(
                        "synthetic tunnel expected request_start, got {:?}",
                        start.kind
                    ));
                }
                drain_synthetic_request_body(&start.request_id, &mut reader, &mut writer).await?;
                send_synthetic_capabilities_response(&start.request_id, &mut writer).await?;
            }
            WsMessage::Ping(bytes) => writer
                .send(WsMessage::Pong(bytes))
                .await
                .map_err(|error| format!("send synthetic tunnel pong: {error}"))?,
            WsMessage::Close(_) => return Ok(()),
            _ => {}
        }
    }
}

async fn drain_synthetic_request_body<R, W>(
    request_id: &str,
    reader: &mut R,
    writer: &mut W,
) -> Result<(), String>
where
    R: futures::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    loop {
        let message = reader
            .next()
            .await
            .ok_or_else(|| "synthetic tunnel closed before request_end".to_string())?
            .map_err(|error| format!("read synthetic tunnel request body: {error}"))?;
        match message {
            WsMessage::Binary(bytes) => {
                let frame = decode_stream_frame(bytes)
                    .map_err(|error| format!("decode synthetic request body frame: {error}"))?;
                if frame.request_id != request_id {
                    return Err("synthetic tunnel received interleaved request".to_string());
                }
                match frame.kind {
                    RemoteTunnelStreamFrameKind::RequestBody => {}
                    RemoteTunnelStreamFrameKind::RequestEnd => return Ok(()),
                    RemoteTunnelStreamFrameKind::Error => return Ok(()),
                    other => {
                        return Err(format!(
                            "synthetic tunnel received unexpected request frame {other:?}"
                        ));
                    }
                }
            }
            WsMessage::Ping(bytes) => writer
                .send(WsMessage::Pong(bytes))
                .await
                .map_err(|error| format!("send synthetic tunnel body pong: {error}"))?,
            WsMessage::Close(_) => {
                return Err("synthetic tunnel closed before request_end".to_string());
            }
            _ => {}
        }
    }
}

async fn send_synthetic_capabilities_response<W>(
    request_id: &str,
    writer: &mut W,
) -> Result<(), String>
where
    W: futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let body = serde_json::to_vec(&json!({
        "code": "success",
        "msg": "",
        "data": RemoteStorageCapabilities::current(),
    }))
    .map_err(|error| format!("encode synthetic tunnel capabilities: {error}"))?;
    let frames = [
        RemoteTunnelStreamFrame {
            kind: RemoteTunnelStreamFrameKind::ResponseStart,
            request_id: request_id.to_string(),
            method: None,
            path_and_query: None,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            content_length: Some(body.len() as u64),
            status: Some(200),
            message: None,
            body: bytes::Bytes::new(),
        },
        RemoteTunnelStreamFrame {
            kind: RemoteTunnelStreamFrameKind::ResponseBody,
            request_id: request_id.to_string(),
            method: None,
            path_and_query: None,
            headers: Vec::new(),
            content_length: None,
            status: None,
            message: None,
            body: bytes::Bytes::copy_from_slice(&body[..body.len() / 2]),
        },
        RemoteTunnelStreamFrame {
            kind: RemoteTunnelStreamFrameKind::ResponseBody,
            request_id: request_id.to_string(),
            method: None,
            path_and_query: None,
            headers: Vec::new(),
            content_length: None,
            status: None,
            message: None,
            body: bytes::Bytes::copy_from_slice(&body[body.len() / 2..]),
        },
        RemoteTunnelStreamFrame {
            kind: RemoteTunnelStreamFrameKind::ResponseEnd,
            request_id: request_id.to_string(),
            method: None,
            path_and_query: None,
            headers: Vec::new(),
            content_length: None,
            status: None,
            message: None,
            body: bytes::Bytes::new(),
        },
    ];
    for frame in frames {
        writer
            .send(WsMessage::Binary(encode_stream_frame(&frame).map_err(
                |error| format!("encode synthetic response frame: {error}"),
            )?))
            .await
            .map_err(|error| format!("send synthetic response frame: {error}"))?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn wait_for_tunnel_owner(
    database: &DatabaseConnection,
    remote_node_id: i64,
    expected_endpoint: &str,
    server: &mut ServerProcess,
    timeout: Duration,
) -> aster_drive_model::entities::remote_tunnel_owner::Model {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        server.assert_running();
        if let Some(owner) =
            aster_drive_model::entities::remote_tunnel_owner::Entity::find_by_id(remote_node_id)
                .one(database)
                .await
                .expect("query reverse tunnel owner directory")
            && owner.internal_endpoint == expected_endpoint
            && owner.lease_expires_at > Utc::now()
        {
            return owner;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "reverse tunnel owner did not become {expected_endpoint}\n{}",
                server.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn test_remote_node_through(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    access_token: &str,
    remote_node_id: i64,
) -> Value {
    let response = client
        .post(format!(
            "{}/api/v1/admin/remote-nodes/{remote_node_id}/test",
            server.base_url()
        ))
        .bearer_auth(access_token)
        .send()
        .await
        .expect("send reverse tunnel remote-node probe");
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .expect("decode reverse tunnel remote-node probe");
    assert!(
        status.is_success(),
        "reverse tunnel probe through {} failed with {status}: {body}\n{}",
        server.name(),
        server.diagnostics()
    );
    body
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn stale_fencing_proxy_response(
    client: &aster_forge_http::HttpClient,
    server: &ServerProcess,
    remote_node_id: i64,
    stale_fencing_token: &str,
) -> (reqwest::StatusCode, String) {
    let mut url = reqwest::Url::parse(&format!(
        "{}{REMOTE_TUNNEL_PROXY_PATH_PREFIX}/{remote_node_id}",
        server.base_url()
    ))
    .expect("build stale fencing proxy URL");
    url.query_pairs_mut()
        .append_pair("method", "GET")
        .append_pair(
            "path_and_query",
            &format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities"),
        )
        .append_pair("fencing_token", stale_fencing_token)
        .append_pair("runtime_id", "stale-e2e-runtime")
        .append_pair("headers", "W10");
    let request_target = format!("{}?{}", url.path(), url.query().unwrap_or_default());
    let timestamp = Utc::now().timestamp();
    let nonce = uuid::Uuid::new_v4().to_string();
    let signature = sign_internal_request(
        INTERNAL_PROXY_SECRET,
        "POST",
        &request_target,
        timestamp,
        &nonce,
        Some(0),
    );
    let response = client
        .post(url)
        .header(INTERNAL_AUTH_ACCESS_KEY_HEADER, "stale-e2e-runtime")
        .header(INTERNAL_AUTH_TIMESTAMP_HEADER, timestamp.to_string())
        .header(INTERNAL_AUTH_NONCE_HEADER, nonce)
        .header(INTERNAL_AUTH_SIGNATURE_HEADER, signature)
        .header(reqwest::header::CONTENT_LENGTH, "0")
        .body(Vec::new())
        .send()
        .await
        .expect("send stale fencing proxy request");
    let status = response.status();
    let body = response
        .text()
        .await
        .expect("read stale fencing proxy response");
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn cluster_local_filesystem_upload_is_cross_primary_and_race_safe() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let policy_id =
        configure_default_local_policy(&database, &services.filesystem_root, true).await;
    let forge = forge_stores(&database).await;
    aster_drive::db::repository::config_repo::upsert_with_actor(
        &forge.system_config,
        aster_drive::config::definitions::MAINTENANCE_CLEANUP_INTERVAL_SECS_KEY,
        "60",
        None,
    )
    .await
    .expect("accelerate upload cleanup for cluster filesystem E2E");
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build cluster upload E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;
    let chunk_size = 5_242_880usize;
    let payload = [vec![b'A'; chunk_size], vec![b'B'; chunk_size]].concat();
    let init = init_chunked_upload(
        &client,
        &primary_a,
        &access_token,
        "cross-primary-local.bin",
        payload.len(),
    )
    .await;
    let upload_id = init["upload_id"]
        .as_str()
        .expect("chunked init should return upload_id");
    assert_eq!(init["chunk_size"], i64::try_from(chunk_size).unwrap());
    assert_eq!(init["total_chunks"], 2);

    let duplicate_a = put_upload_chunk(
        &client,
        &primary_a,
        &access_token,
        upload_id,
        0,
        payload[..chunk_size].to_vec(),
    );
    let duplicate_b = put_upload_chunk(
        &client,
        &primary_b,
        &access_token,
        upload_id,
        0,
        payload[..chunk_size].to_vec(),
    );
    let (duplicate_a, duplicate_b) = tokio::join!(duplicate_a, duplicate_b);
    assert_eq!(duplicate_a["total_chunks"], 2);
    assert_eq!(duplicate_b["total_chunks"], 2);
    let (progress_status, progress) =
        upload_progress(&client, &primary_b, &access_token, upload_id).await;
    assert_eq!(progress_status, reqwest::StatusCode::OK, "{progress}");
    assert_eq!(progress["data"]["received_count"], 1);
    assert_eq!(progress["data"]["chunks_on_disk"], json!([0]));

    primary_a.terminate();
    put_upload_chunk(
        &client,
        &primary_b,
        &access_token,
        upload_id,
        1,
        payload[chunk_size..].to_vec(),
    )
    .await;
    let (complete_status, completed) =
        complete_upload_request(&client, &primary_b, &access_token, upload_id).await;
    assert_eq!(complete_status, reqwest::StatusCode::CREATED, "{completed}");
    let first_file_id = completed["data"]["id"]
        .as_i64()
        .expect("completion should return file id");
    let first_blob_id = completed["data"]["blob_id"]
        .as_i64()
        .expect("completion should return blob id");
    assert_eq!(
        download_file(&client, &primary_b, &access_token, first_file_id).await,
        payload
    );

    let mut primary_a_replacement = ServerProcess::spawn("primary-a-replacement", &services);
    wait_for_health(&client, &mut primary_a_replacement).await;
    let second_init = init_chunked_upload(
        &client,
        &primary_b,
        &access_token,
        "cross-primary-local-dedup.bin",
        payload.len(),
    )
    .await;
    let second_upload_id = second_init["upload_id"]
        .as_str()
        .expect("second chunked init should return upload_id");
    put_upload_chunk(
        &client,
        &primary_b,
        &access_token,
        second_upload_id,
        0,
        payload[..chunk_size].to_vec(),
    )
    .await;
    put_upload_chunk(
        &client,
        &primary_a_replacement,
        &access_token,
        second_upload_id,
        1,
        payload[chunk_size..].to_vec(),
    )
    .await;

    let complete_a = complete_upload_request(
        &client,
        &primary_a_replacement,
        &access_token,
        second_upload_id,
    );
    let complete_b = complete_upload_request(&client, &primary_b, &access_token, second_upload_id);
    let (complete_a, complete_b) = tokio::join!(complete_a, complete_b);
    let completion_results = [complete_a, complete_b];
    assert!(
        completion_results.iter().all(|(status, _)| {
            *status == reqwest::StatusCode::CREATED || *status == reqwest::StatusCode::CONFLICT
        }),
        "concurrent completion should either publish or observe the active assembly: {completion_results:?}"
    );
    let created = completion_results
        .into_iter()
        .filter(|(status, _)| *status == reqwest::StatusCode::CREATED)
        .collect::<Vec<_>>();
    assert!(!created.is_empty(), "one completion request must publish");
    let authoritative_file_id = created[0].1["data"]["id"]
        .as_i64()
        .expect("concurrent completion should return file id");
    assert!(
        created
            .iter()
            .all(|(_, body)| body["data"]["id"] == authoritative_file_id),
        "idempotent completion responses must identify one authoritative file"
    );
    let retry = complete_upload_request(
        &client,
        &primary_a_replacement,
        &access_token,
        second_upload_id,
    )
    .await;
    assert_eq!(retry.0, reqwest::StatusCode::CREATED, "{}", retry.1);
    assert_eq!(retry.1["data"]["blob_id"], first_blob_id);
    assert_eq!(
        download_file(
            &client,
            &primary_a_replacement,
            &access_token,
            retry.1["data"]["id"].as_i64().expect("retry file id"),
        )
        .await,
        payload,
        "deduplicated completion must preserve the uploaded bytes"
    );

    let canceled = init_chunked_upload(
        &client,
        &primary_b,
        &access_token,
        "cross-primary-canceled.bin",
        chunk_size * 2,
    )
    .await;
    let canceled_upload_id = canceled["upload_id"]
        .as_str()
        .expect("canceled session upload id");
    put_upload_chunk(
        &client,
        &primary_a_replacement,
        &access_token,
        canceled_upload_id,
        0,
        vec![b'C'; chunk_size],
    )
    .await;
    let cancel_response = client
        .delete(format!(
            "{}/api/v1/files/upload/{canceled_upload_id}",
            primary_b.base_url()
        ))
        .bearer_auth(&access_token)
        .send()
        .await
        .expect("cancel cross-primary staged upload");
    assert_eq!(cancel_response.status(), reqwest::StatusCode::OK);
    assert!(
        tokio::fs::metadata(
            aster_drive::services::files::upload::temp_layout::session_dir(
                services.upload_temp_dir.to_string_lossy().as_ref(),
                canceled_upload_id,
            )
        )
        .await
        .is_err(),
        "cancellation on another Primary should remove shared staging"
    );

    let expired = init_chunked_upload(
        &client,
        &primary_a_replacement,
        &access_token,
        "cross-primary-expired.bin",
        chunk_size * 2,
    )
    .await;
    let expired_upload_id = expired["upload_id"]
        .as_str()
        .expect("expired session upload id");
    put_upload_chunk(
        &client,
        &primary_b,
        &access_token,
        expired_upload_id,
        0,
        vec![b'D'; chunk_size],
    )
    .await;
    let session =
        aster_drive::db::repository::upload_session_repo::find_by_id(&database, expired_upload_id)
            .await
            .expect("load session before forcing expiry");
    let mut expired_session: aster_drive_model::entities::upload_session::ActiveModel =
        session.into();
    expired_session.expires_at = Set(Utc::now() - chrono::Duration::seconds(1));
    expired_session
        .update(&database)
        .await
        .expect("force cluster filesystem upload expiry");
    // Primary A may have owned the scheduler lease when it was terminated above.
    // Allow standby takeover plus the cleanup task's configured jitter before
    // treating missing expiry cleanup as a failure.
    let expiry_deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        let (status, _) = upload_progress(
            &client,
            &primary_a_replacement,
            &access_token,
            expired_upload_id,
        )
        .await;
        let staging_exists = tokio::fs::metadata(
            aster_drive::services::files::upload::temp_layout::session_dir(
                services.upload_temp_dir.to_string_lossy().as_ref(),
                expired_upload_id,
            ),
        )
        .await
        .is_ok();
        if status == reqwest::StatusCode::NOT_FOUND && !staging_exists {
            break;
        }
        assert!(
            tokio::time::Instant::now() < expiry_deadline,
            "cluster upload cleanup did not remove the expired session and shared staging"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        aster_drive::db::repository::upload_session_repo::count_by_policy(&database, policy_id)
            .await
            .expect("count cluster staging sessions"),
        2,
        "only the two completed sessions should remain"
    );

    primary_b.terminate();
    primary_a_replacement.terminate();
    database
        .close()
        .await
        .expect("close cluster upload E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn fresh_postgres_concurrent_primaries_share_startup_and_setup_state_machine() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start_empty().await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build concurrent startup E2E HTTP client");

    let mut primary_a = ServerProcess::spawn_with_database_pool_size("primary-a", &services, 1);
    let mut primary_b = ServerProcess::spawn_with_database_pool_size("primary-b", &services, 1);
    let ((), ()) = tokio::join!(
        wait_for_health(&client, &mut primary_a),
        wait_for_health(&client, &mut primary_b),
    );
    let (ready_a, ready_b) = tokio::join!(
        wait_for_ready_status(
            &client,
            &mut primary_a,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
        wait_for_ready_status(
            &client,
            &mut primary_b,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
    );
    assert_eq!(ready_a["data"]["status"], "needs_admin");
    assert_eq!(ready_b["data"]["status"], "needs_admin");

    let access_token = setup_and_login(&client, &primary_a).await;
    let (needs_storage_a, needs_storage_b) = tokio::join!(
        wait_for_ready_status(
            &client,
            &mut primary_a,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
        wait_for_ready_status(
            &client,
            &mut primary_b,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
    );
    assert_eq!(needs_storage_a["data"]["status"], "needs_storage");
    assert_eq!(needs_storage_b["data"]["status"], "needs_storage");

    let setup_catalog: Value = client
        .get(format!(
            "{}/api/v1/admin/policies/storage-drivers?context=setup",
            primary_a.base_url()
        ))
        .bearer_auth(&access_token)
        .send()
        .await
        .expect("list cluster setup storage connector catalog")
        .error_for_status()
        .expect("cluster setup storage connector catalog should succeed")
        .json()
        .await
        .expect("decode cluster setup storage connector catalog");
    let setup_connectors = setup_catalog["data"]
        .as_array()
        .expect("cluster setup connector list");
    assert!(
        setup_connectors
            .iter()
            .any(|connector| connector["connector_id"] == "asterdrive.storage.s3")
    );
    let setup_local = setup_connectors
        .iter()
        .find(|connector| connector["connector_id"] == "asterdrive.storage.local")
        .expect("cluster setup catalog should expose deployment-managed filesystem storage");
    assert_eq!(setup_local["deployment_scope"], "deployment_managed");
    let setup_onedrive = setup_connectors
        .iter()
        .find(|connector| connector["connector_id"] == "asterdrive.storage.onedrive")
        .expect("initial setup catalog should describe OneDrive as unavailable");
    assert_eq!(setup_onedrive["supports_initial_setup"], false);

    let manage_catalog: Value = client
        .get(format!(
            "{}/api/v1/admin/policies/storage-drivers?context=manage",
            primary_b.base_url()
        ))
        .bearer_auth(&access_token)
        .send()
        .await
        .expect("list cluster management storage connector catalog")
        .error_for_status()
        .expect("cluster management storage connector catalog should succeed")
        .json()
        .await
        .expect("decode cluster management storage connector catalog");
    assert!(
        manage_catalog["data"]
            .as_array()
            .expect("cluster management connector list")
            .iter()
            .any(|connector| connector["connector_id"] == "asterdrive.storage.local"),
        "management catalog must retain Local metadata for existing-policy inspection"
    );

    let create_initial_policy = |primary: &ServerProcess, name: &str| {
        client
            .post(format!("{}/api/v1/admin/policies", primary.base_url()))
            .bearer_auth(&access_token)
            .json(&json!({
                "name": name,
                "connection": {
                    "connector_config": {
                        "format_version": 1,
                        "connector_id": "asterdrive.storage.s3",
                        "schema_version": 1,
                        "values": {
                            "endpoint": "http://127.0.0.1:9000",
                            "bucket": "asterdrive-fresh-e2e",
                            "base_path": "",
                            "object_storage_upload_strategy": "presigned",
                            "object_storage_download_strategy": "relay_stream",
                            "s3_path_style": true,
                            "s3_region": "us-east-1",
                            "s3_connect_timeout_secs": 5,
                            "s3_read_timeout_secs": 30,
                            "s3_operation_timeout_secs": 3600
                        }
                    },
                    "behavior": {},
                    "credential": {
                        "mode": "static",
                        "values": {
                            "s3_access_key_id": "e2e-access",
                            "s3_secret_access_key": "e2e-secret"
                        }
                    }
                },
                "max_file_size": 0,
                "chunk_size": 5_242_880,
                "is_default": true
            }))
            .send()
    };
    let (create_policy_a, create_policy_b) = tokio::join!(
        create_initial_policy(&primary_a, "Fresh Shared Default A"),
        create_initial_policy(&primary_b, "Fresh Shared Default B"),
    );
    let initial_policy_responses = [
        create_policy_a.expect("create initial shared policy through primary A"),
        create_policy_b.expect("create initial shared policy through primary B"),
    ];
    let mut created_count = 0;
    let mut rejected_response = None;
    for response in initial_policy_responses {
        if response.status() == reqwest::StatusCode::CREATED {
            created_count += 1;
        } else {
            assert!(
                rejected_response.is_none(),
                "only one concurrent initial policy request may be rejected"
            );
            rejected_response = Some(response);
        }
    }
    assert_eq!(
        created_count, 1,
        "exactly one concurrent initial policy request must commit"
    );
    let rejected_response =
        rejected_response.expect("one concurrent initial policy request must be rejected");
    assert_eq!(
        rejected_response.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "the losing initial policy request must return a stable validation error"
    );
    let rejected_body: Value = rejected_response
        .json()
        .await
        .expect("decode rejected concurrent initial policy response");
    assert_eq!(
        rejected_body["code"], "validation.system_already_initialized",
        "the loser must observe the completed initial setup transition"
    );

    let (ready_a, ready_b) = tokio::join!(
        wait_for_ready_status(
            &client,
            &mut primary_a,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
        wait_for_ready_status(
            &client,
            &mut primary_b,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        ),
    );
    assert_eq!(ready_a["data"]["status"], "ready");
    assert_eq!(ready_b["data"]["status"], "ready");

    let database = services.connect_database().await;
    let history = aster_drive_migration::inspect_migration_history(&database)
        .await
        .expect("inspect migration history after concurrent startup");
    assert_eq!(
        history.track,
        aster_drive_migration::MigrationTrack::Current
    );
    assert!(history.pending_current.is_empty());
    assert!(history.unknown_applied.is_empty());
    assert_eq!(
        history.applied,
        aster_drive_migration::current_migration_names()
    );
    assert_eq!(
        aster_drive::db::repository::policy_repo::find_all(&database)
            .await
            .expect("list policies after setup")
            .len(),
        1,
        "concurrent Primary startup and setup must produce one storage policy"
    );
    let default_group =
        aster_drive::db::repository::policy_group_repo::find_default_group(&database)
            .await
            .expect("load default policy group after setup")
            .expect("default policy group should exist after setup");
    let forge = forge_stores(&database).await;
    let admin = aster_drive::db::repository::user_repo::find_by_username(
        &database,
        &forge.account_store,
        "admin",
    )
    .await
    .expect("load setup administrator")
    .expect("setup administrator should exist");
    assert_eq!(admin.policy_group_id, Some(default_group.id));

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close concurrent startup E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn concurrent_primary_startup_reconciles_one_default_policy_group() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    aster_drive_model::entities::storage_policy_group_rule::Entity::delete_many()
        .exec(&database)
        .await
        .expect("remove seeded policy group items");
    aster_drive_model::entities::storage_policy_group::Entity::delete_many()
        .exec(&database)
        .await
        .expect("remove seeded policy groups");
    database
        .close()
        .await
        .expect("close policy group setup database connection");

    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build policy group reconciliation E2E HTTP client");
    let mut primary_a = ServerProcess::spawn_with_database_pool_size("primary-a", &services, 1);
    let mut primary_b = ServerProcess::spawn_with_database_pool_size("primary-b", &services, 1);
    let ((), ()) = tokio::join!(
        wait_for_health(&client, &mut primary_a),
        wait_for_health(&client, &mut primary_b),
    );

    let database = services.connect_database().await;
    let groups = aster_drive_model::entities::storage_policy_group::Entity::find()
        .all(&database)
        .await
        .expect("list reconciled policy groups");
    assert_eq!(groups.len(), 1);
    assert!(groups[0].is_default);
    let items = aster_drive_model::entities::storage_policy_group_rule::Entity::find()
        .all(&database)
        .await
        .expect("list reconciled policy placement rules");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].group_id, groups[0].id);

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close reconciled policy group database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and a real AsterDrive primary process"]
async fn redis_outage_only_marks_cluster_readiness_unavailable_and_recovers() {
    let _guard = e2e_lock().lock().await;
    for role in ["all", "api", "worker"] {
        let services = SharedServices::start_for_redis_readiness_outage().await;
        let client = aster_forge_http::HttpClient::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build Redis readiness E2E HTTP client");
        let mut primary = ServerProcess::spawn_role("primary-redis-readiness", &services, role);
        wait_for_health(&client, &mut primary).await;
        if role == "worker" {
            let mut bootstrap = ServerProcess::spawn_role("redis-bootstrap-api", &services, "api");
            wait_for_health(&client, &mut bootstrap).await;
            setup_and_login(&client, &bootstrap).await;
            bootstrap.terminate();
        } else {
            setup_and_login(&client, &primary).await;
        }

        let initial_ready = wait_for_ready_status(
            &client,
            &mut primary,
            reqwest::StatusCode::OK,
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(initial_ready["data"]["status"], "ready");

        services.redis.stop().await;
        let unavailable = wait_for_ready_code(
            &client,
            &mut primary,
            "config.error",
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(unavailable["msg"], "Cache unavailable");
        assert!(
            client
                .get(format!("{}/health", primary.base_url()))
                .send()
                .await
                .expect("request liveness during Redis outage")
                .status()
                .is_success(),
            "Redis outage must not make the liveness endpoint fail"
        );

        services.redis.restart().await;
        let recovered = wait_for_ready_status(
            &client,
            &mut primary,
            reqwest::StatusCode::OK,
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(recovered["data"]["status"], "ready");
        assert!(
            client
                .get(format!("{}/health", primary.base_url()))
                .send()
                .await
                .expect("request liveness after Redis recovery")
                .status()
                .is_success(),
            "liveness endpoint must remain healthy after Redis recovery"
        );

        primary.terminate();
        services.cleanup_database().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn storage_policy_update_propagates_to_second_primary_without_restart() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let policy_id = aster_drive::db::repository::policy_repo::find_default(&database)
        .await
        .expect("load default E2E storage policy")
        .expect("default E2E storage policy should exist")
        .id;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build storage topology E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    let response = client
        .patch(format!(
            "{}/api/v1/admin/policies/{policy_id}",
            primary_a.base_url()
        ))
        .bearer_auth(&access_token)
        .json(&json!({ "max_file_size": 1 }))
        .send()
        .await
        .expect("update storage policy through primary A");
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .expect("decode storage policy update response");
    assert!(
        status.is_success(),
        "policy update failed with {status}: {body}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        primary_b.assert_running();
        let response = client
            .post(format!("{}/api/v1/files/upload/init", primary_b.base_url()))
            .bearer_auth(&access_token)
            .json(&json!({
                "filename": "cross-primary-policy-limit.bin",
                "total_size": 2,
            }))
            .send()
            .await
            .expect("send upload init through primary B");
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .expect("decode upload init response from primary B");
        if status == reqwest::StatusCode::BAD_REQUEST
            && (body["code"] == "file.too_large"
                || body.to_string().contains("placement_no_eligible_target"))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary B did not reload the updated policy, last response {status}: {body}\n{}",
                primary_b.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close storage topology E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn user_policy_group_assignment_propagates_to_second_primary_without_restart() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let now = Utc::now();
    let constrained_policy =
        create_multi_primary_s3_policy(&database, "E2E User Policy Group Limit", 1, false).await;
    let constrained_group = aster_drive::db::repository::policy_group_repo::create_group(
        &database,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set("E2E User Policy Group".to_string()),
            description: Set("Targeted config-sync E2E fixture".to_string()),
            is_enabled: Set(true),
            is_default: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create constrained E2E policy group");
    let rule = aster_drive::db::repository::policy_placement_repo::create_rule(
        &database,
        aster_drive_model::entities::storage_policy_group_rule::ActiveModel {
            group_id: Set(constrained_group.id),
            name: Set("Rule 1".to_string()),
            description: Set(String::new()),
            priority: Set(1),
            is_enabled: Set(true),
            matcher: Set(serde_json::json!({"format_version":1,"schema_version":1,"values":{"min_file_size":0,"max_file_size":0,"extensions":[],"compound_extensions":[],"extensionless":null,"categories":[]}}).to_string()),
            selection_mode: Set("first_available".to_string()),
            unavailable_behavior: Set("next_rule".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    ).await.expect("add constrained placement rule");
    aster_drive::db::repository::policy_placement_repo::create_target(
        &database,
        aster_drive_model::entities::storage_policy_group_rule_target::ActiveModel {
            rule_id: Set(rule.id),
            policy_id: Set(constrained_policy.id),
            weight: Set(100),
            accepting_new_writes: Set(true),
            stable_order: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("add constrained placement target");
    database
        .close()
        .await
        .expect("close user policy group E2E fixture database connection");

    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build user policy group E2E HTTP client");
    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let admin_access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    let response = client
        .post(format!("{}/api/v1/admin/users", primary_a.base_url()))
        .bearer_auth(&admin_access_token)
        .json(&json!({
            "username": "policy-user",
            "email": "policy-user@example.com",
            "password": POLICY_GROUP_USER_PASSWORD,
            "must_change_password": false,
        }))
        .send()
        .await
        .expect("create user on primary A");
    let status = response.status();
    let body: Value = response.json().await.expect("decode created user response");
    assert!(
        status.is_success(),
        "user creation failed with {status}: {body}"
    );
    let user_id = body["data"]["user"]["id"]
        .as_i64()
        .expect("created user response should contain an id");

    let user_access_token = login(
        &client,
        &primary_b,
        "policy-user",
        POLICY_GROUP_USER_PASSWORD,
    )
    .await;
    let baseline = client
        .post(format!("{}/api/v1/files/upload/init", primary_b.base_url()))
        .bearer_auth(&user_access_token)
        .json(&json!({
            "filename": "targeted-user-policy-group-limit.bin",
            "total_size": 2,
        }))
        .send()
        .await
        .expect("send baseline user upload init through primary B");
    let baseline_body: Value = baseline
        .json()
        .await
        .expect("decode baseline user upload init response from primary B");
    assert!(
        !baseline_body
            .to_string()
            .contains("placement_no_eligible_target"),
        "primary B user baseline must have an eligible placement target: {baseline_body}"
    );

    let response = client
        .patch(format!(
            "{}/api/v1/admin/users/{user_id}",
            primary_a.base_url()
        ))
        .bearer_auth(&admin_access_token)
        .json(&json!({ "policy_group_id": constrained_group.id }))
        .send()
        .await
        .expect("assign constrained policy group on primary A");
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .expect("decode updated user policy group response");
    assert!(
        status.is_success(),
        "policy group assignment failed with {status}: {body}"
    );
    assert_eq!(body["data"]["policy_group_id"], constrained_group.id);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        primary_b.assert_running();
        let response = client
            .post(format!("{}/api/v1/files/upload/init", primary_b.base_url()))
            .bearer_auth(&user_access_token)
            .json(&json!({
                "filename": "targeted-user-policy-group-limit.bin",
                "total_size": 2,
            }))
            .send()
            .await
            .expect("send user upload init through primary B");
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .expect("decode user upload init response from primary B");
        if status == reqwest::StatusCode::BAD_REQUEST
            && (body["code"] == "file.too_large"
                || body.to_string().contains("placement_no_eligible_target"))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary B did not apply the targeted user policy group update, last response \
                 {status}: {body}\n{}",
                primary_b.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    primary_a.terminate();
    primary_b.terminate();
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn config_sync_propagates_and_reconciles_after_redis_outage() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build E2E HTTP client");
    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;

    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;
    assert!(registration_enabled(&client, &primary_b).await);
    tokio::time::sleep(Duration::from_secs(1)).await;

    set_registration_enabled(&client, &primary_a, &access_token, false).await;
    wait_for_registration_enabled(&client, &mut primary_b, false, Duration::from_secs(15)).await;

    services.redis.stop().await;
    let database = services.connect_database().await;
    let forge = forge_stores(&database).await;
    aster_drive::db::repository::config_repo::upsert(
        &forge.system_config,
        "auth_allow_user_registration",
        "true",
        1,
    )
    .await
    .expect("update authoritative config while notification transport is offline");
    tokio::time::sleep(Duration::from_millis(750)).await;
    assert!(
        !registration_enabled(&client, &primary_b).await,
        "primary B must keep its old snapshot until reconnect reconciliation"
    );

    services.redis.restart().await;
    wait_for_registration_enabled(&client, &mut primary_a, true, Duration::from_secs(60)).await;
    wait_for_registration_enabled(&client, &mut primary_b, true, Duration::from_secs(60)).await;

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close config E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn scheduler_has_one_owner_and_standby_takes_over_after_owner_crash() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build E2E HTTP client");
    let database = services.connect_database().await;
    let forge = forge_stores(&database).await;

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let initial_lease = wait_for_runtime_lease(&forge, &mut primary_a).await;

    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let renewed_lease = assert_single_live_runtime_lease(&forge).await;
    assert_eq!(
        renewed_lease.owner.owner_id, initial_lease.owner.owner_id,
        "standby primary must not steal a live lease"
    );
    assert!(
        renewed_lease.last_renewed_at > initial_lease.last_renewed_at,
        "active owner should renew while both primaries are healthy"
    );

    primary_a.terminate();
    let lease_after_crash = load_single_runtime_lease(&forge).await;
    assert_eq!(
        lease_after_crash.owner.owner_id,
        initial_lease.owner.owner_id
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
    loop {
        primary_b.assert_running();
        let lease = load_single_runtime_lease(&forge).await;
        if lease.owner.owner_id != initial_lease.owner.owner_id {
            assert!(
                lease.owner.expires_at > Utc::now(),
                "new runtime lease owner must publish a live expiration"
            );
            assert!(
                lease.last_renewed_at >= lease_after_crash.owner.expires_at,
                "standby must acquire only after the crashed owner's lease expires"
            );
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "primary B did not take over the expired scheduler lease\n{}",
                primary_b.diagnostics()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    primary_b.terminate();
    database
        .close()
        .await
        .expect("close scheduler E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, PostgreSQL fault injection, and two real AsterDrive primary processes"]
async fn partitioned_runtime_owner_is_fenced_after_database_access_recovers() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let fault_role = services.create_database_fault_role().await;
    let database = services.connect_database().await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build database partition E2E HTTP client");

    let forge = forge_stores(&database).await;
    let mut primary_a =
        ServerProcess::spawn_with_database_url("primary-a", &services, 5, &fault_role.url);
    wait_for_health(&client, &mut primary_a).await;
    let initial_lease = wait_for_runtime_lease(&forge, &mut primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    tokio::time::sleep(Duration::from_secs(12)).await;
    let lease_before_partition = assert_single_live_runtime_lease(&forge).await;
    assert_eq!(
        lease_before_partition.owner.owner_id,
        initial_lease.owner.owner_id
    );
    assert!(lease_before_partition.last_renewed_at > initial_lease.last_renewed_at);

    services
        .set_database_fault_role_login(&fault_role, false)
        .await;
    let unavailable = wait_for_ready_code(
        &client,
        &mut primary_a,
        "database.error",
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(unavailable["msg"], "Database unavailable");
    let takeover = wait_for_new_runtime_owner(
        &forge,
        &mut primary_b,
        &initial_lease.owner.owner_id,
        Duration::from_secs(50),
    )
    .await;
    assert!(
        takeover.last_renewed_at >= lease_before_partition.owner.expires_at,
        "standby must acquire only after the partitioned owner's lease expires"
    );

    services
        .set_database_fault_role_login(&fault_role, true)
        .await;
    let recovered = wait_for_ready_status(
        &client,
        &mut primary_a,
        reqwest::StatusCode::OK,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(recovered["data"]["status"], "needs_admin");

    tokio::time::sleep(Duration::from_secs(12)).await;
    let lease_after_recovery = assert_single_live_runtime_lease(&forge).await;
    assert_eq!(
        lease_after_recovery.owner.owner_id, takeover.owner.owner_id,
        "recovered stale owner must remain standby"
    );
    assert!(
        lease_after_recovery.last_renewed_at > takeover.last_renewed_at,
        "new owner must keep renewing after the stale owner reconnects"
    );

    let store = forge.mail_outbox_store.clone();
    let outbox_id = create_due_invitation_mail(&store, &database).await;
    wait_for_mail_outbox_sent(&store, outbox_id, &services, &mut primary_a, &mut primary_b).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        services.smtp.message_count().await,
        1,
        "partition recovery must not create duplicate mail side effects"
    );
    let statuses = scheduled_task_statuses(&forge).await;
    assert_single_scheduled_catalog_entry(&statuses);

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close database partition E2E connection");
    services.cleanup_database().await;
    services.drop_database_fault_role(&fault_role).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn mail_outbox_consumer_has_one_delivery_across_primaries() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let forge = forge_stores(&database).await;
    let store = forge.mail_outbox_store.clone();
    let outbox_id = create_due_invitation_mail(&store, &database).await;

    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build E2E HTTP client");
    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    let sent =
        wait_for_mail_outbox_sent(&store, outbox_id, &services, &mut primary_a, &mut primary_b)
            .await;
    assert_eq!(
        sent.payload_json.as_ref(),
        aster_forge_mail::StoredMailPayload::CLEARED_JSON
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(services.smtp.message_count().await, 1);

    let statuses = scheduled_task_statuses(&forge).await;
    assert_single_scheduled_catalog_entry(&statuses);

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close mail E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn background_task_claim_is_fenced_across_primaries() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let forge = forge_stores(&database).await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    let task_id = create_trash_purge_task(&client, &primary_a, &access_token).await;
    let task = wait_for_background_task(
        &forge,
        task_id,
        &mut primary_a,
        &mut primary_b,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(task_status(&task), ForgeTaskStatus::Succeeded);
    assert_eq!(task_token(&task), 1);
    assert_eq!(task.lifecycle().attempts, 0);
    assert!(task.lifecycle().phase.finished_at().is_some());
    assert!(task.lifecycle().phase.lease_expires_at().is_none());

    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close background task E2E database connection");
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two real AsterDrive primary processes"]
async fn graceful_primary_shutdown_releases_lease_for_standby() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    let forge = forge_stores(&database).await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let initial_lease = wait_for_runtime_lease(&forge, &mut primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;

    primary_a.terminate_gracefully();
    let takeover = wait_for_new_runtime_owner(
        &forge,
        &mut primary_b,
        &initial_lease.owner.owner_id,
        Duration::from_secs(20),
    )
    .await;
    assert_ne!(takeover.owner.owner_id, initial_lease.owner.owner_id);

    primary_b.terminate();
    database
        .close()
        .await
        .expect("close graceful shutdown E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, two real AsterDrive primaries, and a synthetic tunnel follower"]
async fn reverse_tunnel_request_hitting_non_owner_primary_streams_through_owner() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    defer_remote_node_health_tests(&database).await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build reverse tunnel E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;
    let remote_node = seed_reverse_tunnel_node(&database).await;

    let follower = spawn_synthetic_tunnel_follower(primary_a.base_url(), remote_node.clone());
    let owner = wait_for_tunnel_owner(
        &database,
        remote_node.id,
        &primary_a.base_url(),
        &mut primary_a,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(owner.remote_node_id, remote_node.id);

    let probe = test_remote_node_through(&client, &primary_b, &access_token, remote_node.id).await;
    assert_eq!(
        probe["data"]["capabilities"]["protocol_version"],
        RemoteStorageCapabilities::current().protocol_version
    );
    assert_eq!(probe["data"]["tunnel"]["status"], "online");

    // Auto + empty base URL must select the same cross-primary owner broker, not B's local
    // registry (which has no follower connection). A capability request proves actual I/O.
    assert!(remote_node.base_url.is_empty());
    let mut auto_node: aster_drive_model::entities::managed_follower::ActiveModel =
        remote_node.clone().into();
    auto_node.transport_mode = Set(aster_drive_model::types::RemoteNodeTransportMode::Auto);
    auto_node.update(&database).await.unwrap();
    let auto_probe =
        test_remote_node_through(&client, &primary_b, &access_token, remote_node.id).await;
    assert_eq!(
        auto_probe["data"]["capabilities"]["protocol_version"],
        RemoteStorageCapabilities::current().protocol_version
    );
    assert_eq!(auto_probe["data"]["tunnel"]["status"], "online");
    let owner_after_auto = wait_for_tunnel_owner(
        &database,
        remote_node.id,
        &primary_a.base_url(),
        &mut primary_a,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        owner_after_auto.fencing_token, owner.fencing_token,
        "Auto probe must reach A's existing follower; B must not claim the tunnel"
    );

    follower.stop().await;
    let follower_b = spawn_synthetic_tunnel_follower(primary_b.base_url(), remote_node.clone());
    let owner_b = wait_for_tunnel_owner(
        &database,
        remote_node.id,
        &primary_b.base_url(),
        &mut primary_b,
        Duration::from_secs(10),
    )
    .await;
    assert_ne!(
        owner_b.fencing_token, owner.fencing_token,
        "a clean tunnel disconnect should release ownership for immediate takeover"
    );
    let direct_probe =
        test_remote_node_through(&client, &primary_b, &access_token, remote_node.id).await;
    assert_eq!(
        direct_probe["data"]["capabilities"]["protocol_version"],
        RemoteStorageCapabilities::current().protocol_version
    );

    follower_b.stop().await;
    primary_a.terminate();
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close reverse tunnel routing E2E database connection");
    services.cleanup_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, two real AsterDrive primaries, and a synthetic tunnel follower"]
async fn reverse_tunnel_owner_failover_fences_stale_primary() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let database = services.connect_database().await;
    defer_remote_node_health_tests(&database).await;
    let client = aster_forge_http::HttpClient::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build reverse tunnel failover E2E HTTP client");

    let mut primary_a = ServerProcess::spawn("primary-a", &services);
    wait_for_health(&client, &mut primary_a).await;
    let access_token = setup_and_login(&client, &primary_a).await;
    let mut primary_b = ServerProcess::spawn("primary-b", &services);
    wait_for_health(&client, &mut primary_b).await;
    let remote_node = seed_reverse_tunnel_node(&database).await;

    let follower_a = spawn_synthetic_tunnel_follower(primary_a.base_url(), remote_node.clone());
    let owner_a = wait_for_tunnel_owner(
        &database,
        remote_node.id,
        &primary_a.base_url(),
        &mut primary_a,
        Duration::from_secs(15),
    )
    .await;
    primary_a.terminate();
    follower_a.stop().await;
    let follower_b = spawn_synthetic_tunnel_follower(primary_b.base_url(), remote_node.clone());
    let owner_b = wait_for_tunnel_owner(
        &database,
        remote_node.id,
        &primary_b.base_url(),
        &mut primary_b,
        Duration::from_secs(65),
    )
    .await;
    assert_ne!(owner_b.fencing_token, owner_a.fencing_token);

    let probe = test_remote_node_through(&client, &primary_b, &access_token, remote_node.id).await;
    assert_eq!(probe["data"]["tunnel"]["status"], "online");
    let (stale_status, stale_body) =
        stale_fencing_proxy_response(&client, &primary_b, remote_node.id, &owner_a.fencing_token)
            .await;
    assert!(
        !stale_status.is_success() && stale_body.contains("fencing token is stale"),
        "stale owner token should be rejected, got {stale_status}: {stale_body}"
    );

    follower_b.stop().await;
    primary_b.terminate();
    database
        .close()
        .await
        .expect("close reverse tunnel failover E2E database connection");
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and two API plus two worker processes"]
async fn split_roles_isolate_consumption_and_recover_a_zero_worker_backlog() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let db = services.connect_database().await;
    let forge = forge_stores(&db).await;
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut api_a = ServerProcess::spawn_role("split-api-a", &services, "api");
    wait_for_health(&client, &mut api_a).await;
    let token = setup_and_login(&client, &api_a).await;
    for (key, value) in [
        ("cors_enabled", "true"),
        ("cors_allowed_origins", r#"["https://allowed.example.com"]"#),
    ] {
        aster_drive::db::repository::config_repo::upsert_with_actor(
            &forge.system_config,
            key,
            value,
            None,
        )
        .await
        .unwrap();
    }
    let mut api_b = ServerProcess::spawn_role("split-api-b", &services, "api");
    wait_for_health(&client, &mut api_b).await;
    // Exercise the production component's outer middleware on a CORS short circuit.
    let rejected = client
        .get(format!("{}/api/v1/auth/config", api_b.base_url()))
        .header("Origin", "https://blocked.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(uuid::Uuid::parse_str(rejected.headers()["X-Request-ID"].to_str().unwrap()).is_ok());
    assert_eq!(rejected.headers()["X-Content-Type-Options"], "nosniff");
    assert!(
        !rejected
            .headers()
            .contains_key("Access-Control-Allow-Origin")
    );
    assert_eq!(rejected.json::<Value>().await.unwrap()["code"], "forbidden");
    login(&client, &api_b, "admin", ADMIN_PASSWORD).await;
    let task_a = create_trash_purge_task(&client, &api_a, &token).await;
    let task_b = create_trash_purge_task(&client, &api_b, &token).await;
    let store = forge.mail_outbox_store.clone();
    let mail_id = create_due_invitation_mail(&store, &db).await;
    for _ in 0..10 {
        for id in [task_a, task_b] {
            let task = forge
                .task_queue
                .find(id)
                .await
                .expect("query pending task")
                .expect("pending task should exist");
            assert_eq!(task_status(&task), ForgeTaskStatus::Pending);
            assert_eq!(task_token(&task), 0);
        }
        assert!(
            forge
                .runtime_lease_store
                .find(&RUNTIME_LEASE_ID)
                .await
                .expect("query runtime lease")
                .is_none(),
            "API must not become scheduler leader"
        );
        assert_eq!(
            services.smtp.message_count().await,
            0,
            "API must not dispatch the mail outbox"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut worker_a = ServerProcess::spawn_role("split-worker-a", &services, "worker");
    let mut worker_b = ServerProcess::spawn_role("split-worker-b", &services, "worker");
    wait_for_health(&client, &mut worker_a).await;
    wait_for_health(&client, &mut worker_b).await;
    wait_for_ready_status(
        &client,
        &mut worker_a,
        reqwest::StatusCode::OK,
        Duration::from_secs(30),
    )
    .await;
    wait_for_ready_status(
        &client,
        &mut worker_b,
        reqwest::StatusCode::OK,
        Duration::from_secs(30),
    )
    .await;
    for worker in [&worker_a, &worker_b] {
        for path in ["/", "/api/v1/auth/login", "/api/v1/tasks", "/webdav"] {
            assert_eq!(
                client
                    .get(format!("{}{path}", worker.base_url()))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                reqwest::StatusCode::NOT_FOUND
            );
        }
    }
    for id in [task_a, task_b] {
        let task = wait_for_background_task(
            &forge,
            id,
            &mut worker_a,
            &mut worker_b,
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(task_status(&task), ForgeTaskStatus::Succeeded);
        assert_eq!(task_token(&task), 1);
    }
    wait_for_mail_outbox_sent(&store, mail_id, &services, &mut worker_a, &mut worker_b).await;
    assert_single_live_runtime_lease(&forge).await;
    worker_a.terminate_gracefully();
    worker_b.terminate_gracefully();
    let queued = create_trash_purge_task(&client, &api_b, &token).await;
    let pending_mail_id = create_due_invitation_mail(&store, &db).await;
    // API shutdown may flush process-owned state, but may not consume durable queues.
    api_a.terminate_gracefully();
    let queued_task = forge
        .task_queue
        .find(queued)
        .await
        .expect("query queued task")
        .expect("queued task should exist");
    assert_eq!(task_status(&queued_task), ForgeTaskStatus::Pending);
    assert_eq!(services.smtp.message_count().await, 1);
    assert!(
        client
            .get(format!("{}/health/ready", api_b.base_url()))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let mut resumed = ServerProcess::spawn_role("split-worker-resumed", &services, "worker");
    wait_for_health(&client, &mut resumed).await;
    let finished = wait_for_background_task(
        &forge,
        queued,
        &mut resumed,
        &mut api_b,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(task_status(&finished), ForgeTaskStatus::Succeeded);
    wait_for_mail_outbox_sent(&store, pending_mail_id, &services, &mut resumed, &mut api_b).await;
    resumed.terminate_gracefully();
    api_b.terminate_gracefully();
    db.close().await.unwrap();
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, PostgreSQL coordination and real role processes"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn split_workers_execute_concurrently_outside_the_scheduler_lease() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let db = services.connect_database().await;
    let forge = forge_stores(&db).await;
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut api = ServerProcess::spawn_role("concurrency-api", &services, "api");
    wait_for_health(&client, &mut api).await;
    let token = setup_and_login(&client, &api).await;
    aster_drive::db::repository::config_repo::upsert_with_actor(
        &forge.system_config,
        "background_task_max_concurrency",
        "1",
        None,
    )
    .await
    .unwrap();
    let ids = vec![
        create_trash_purge_task(&client, &api, &token).await,
        create_trash_purge_task(&client, &api, &token).await,
    ];
    let mut options = sea_orm::ConnectOptions::new(services.database_url.clone());
    options.max_connections(1).min_connections(1);
    let gate = Database::connect(options).await.unwrap();
    gate.execute_unprepared("SELECT pg_advisory_lock(63401)")
        .await
        .unwrap();
    db.execute_unprepared("CREATE FUNCTION role_completion_gate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.status = 'succeeded' AND OLD.kind = 'trash_purge_all' THEN PERFORM pg_advisory_xact_lock(63401); END IF; RETURN NEW; END $$; CREATE TRIGGER role_completion_gate BEFORE UPDATE ON aster_forge_tasks FOR EACH ROW EXECUTE FUNCTION role_completion_gate();").await.unwrap();
    let mut a = ServerProcess::spawn_role("concurrency-worker-a", &services, "worker");
    let mut b = ServerProcess::spawn_role("concurrency-worker-b", &services, "worker");
    wait_for_health(&client, &mut a).await;
    wait_for_health(&client, &mut b).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            a.assert_running();
            b.assert_running();
            let mut processing = 0_u32;
            for id in &ids {
                let task = forge
                    .task_queue
                    .find(*id)
                    .await
                    .expect("query task state")
                    .expect("task should exist");
                if task_status(&task) == ForgeTaskStatus::Processing {
                    processing += 1;
                }
            }
            if processing == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect(
        "both workers must hold a task concurrently even though only one holds the scheduler lease",
    );
    gate.execute_unprepared("SELECT pg_advisory_unlock(63401)")
        .await
        .unwrap();
    for id in ids {
        let task =
            wait_for_background_task(&forge, id, &mut a, &mut b, Duration::from_secs(30)).await;
        assert_eq!(task_status(&task), ForgeTaskStatus::Succeeded);
    }
    a.terminate_gracefully();
    b.terminate_gracefully();
    api.terminate_gracefully();
    gate.close().await.unwrap();
    db.close().await.unwrap();
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, shared PostgreSQL/Redis/S3 and real role processes; waits for lease expiry"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn split_archive_reuses_a_committed_s3_output_after_worker_sigkill() {
    use aster_drive_model::entities::{
        file, file_blob, storage_policy, task_resource_publication, user,
    };
    use sea_orm::IntoActiveModel;
    use testcontainers::{GenericImage, ImageExt, runners::AsyncRunner};
    let _guard = e2e_lock().lock().await;
    let s3 = GenericImage::new("rustfs/rustfs", "1.0.0-alpha.90")
        .with_exposed_port(testcontainers::core::IntoContainerPort::tcp(9000))
        .with_env_var("RUSTFS_ACCESS_KEY", "rustfsadmin")
        .with_env_var("RUSTFS_SECRET_KEY", "rustfsadmin123")
        .start()
        .await
        .unwrap();
    let endpoint = format!(
        "http://127.0.0.1:{}",
        s3.get_host_port_ipv4(9000).await.unwrap()
    );
    let bucket = format!("roles-{}", uuid::Uuid::new_v4().simple());
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("us-east-1"))
        .credentials_provider(aws_credential_types::Credentials::new(
            "rustfsadmin",
            "rustfsadmin123",
            None,
            None,
            "fixture",
        ))
        .endpoint_url(&endpoint)
        .force_path_style(true)
        .build();
    let s3_client = aws_sdk_s3::Client::from_conf(config);
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                s3_client.create_bucket().bucket(&bucket).send(),
            )
            .await;
            if tokio::time::timeout(
                Duration::from_secs(3),
                s3_client.head_bucket().bucket(&bucket).send(),
            )
            .await
            .is_ok_and(|result| result.is_ok())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("S3 fixture must accept bucket operations");
    let services = SharedServices::start().await;
    let db = services.connect_database().await;
    let forge = forge_stores(&db).await;
    let policy = storage_policy::Entity::find()
        .filter(storage_policy::Column::IsDefault.eq(true))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let policy_id = policy.id;
    let mut active = policy.into_active_model();
    active.storage_config = Set(encode_multi_primary_policy_config(
        S3_CONNECTOR_ID,
        MultiPrimaryS3ConnectorConfigV1 {
            endpoint,
            bucket: bucket.clone(),
            s3_region: "us-east-1".into(),
            ..Default::default()
        },
    ));
    active.update(&db).await.unwrap();
    persist_multi_primary_connector_credential(
        &db,
        policy_id,
        S3_CONNECTOR_ID,
        &MultiPrimaryS3StaticCredentialsV1 {
            s3_access_key_id: "rustfsadmin".into(),
            s3_secret_access_key: "rustfsadmin123".into(),
        },
    )
    .await;
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let mut api_a = ServerProcess::spawn_role("s3-api-a", &services, "api");
    wait_for_health(&client, &mut api_a).await;
    let token = setup_and_login(&client, &api_a).await;
    let mut api_b = ServerProcess::spawn_role("s3-api-b", &services, "api");
    wait_for_health(&client, &mut api_b).await;
    let source = b"a durable archive source across API and worker processes";
    let init: Value = client
        .post(format!("{}/api/v1/files/upload/init", api_a.base_url()))
        .bearer_auth(&token)
        .json(&json!({"filename":"source.txt","total_size":source.len()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(init["data"]["mode"], "stream", "{init}");
    let upload_id = init["data"]["upload_id"].as_str().unwrap();
    let response = client
        .put(format!(
            "{}/api/v1/files/upload/{upload_id}/body",
            api_b.base_url()
        ))
        .bearer_auth(&token)
        .header("Content-Type", "application/octet-stream")
        .body(source.to_vec())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let uploaded: Value = response.json().await.unwrap();
    let source_id = uploaded["data"]["id"].as_i64().unwrap();
    assert_eq!(
        download_file(&client, &api_a, &token, source_id).await,
        source
    );
    let response = client
        .post(format!(
            "{}/api/v1/batch/archive-compress",
            api_b.base_url()
        ))
        .bearer_auth(&token)
        .json(&json!({"file_ids":[source_id],"folder_ids":[],"archive_name":"durable.zip"}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let task: Value = response.json().await.unwrap();
    let task_id = task["data"]["id"].as_i64().unwrap();
    let mut opts = sea_orm::ConnectOptions::new(services.database_url.clone());
    opts.min_connections(1).max_connections(1);
    let gate = Database::connect(opts).await.unwrap();
    gate.execute_unprepared("SELECT pg_advisory_lock(63402)")
        .await
        .unwrap();
    db.execute_unprepared("CREATE FUNCTION archive_terminal_gate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.status = 'succeeded' AND OLD.kind = 'archive_compress' THEN PERFORM pg_advisory_xact_lock(63402); END IF; RETURN NEW; END $$; CREATE TRIGGER archive_terminal_gate BEFORE UPDATE ON aster_forge_tasks FOR EACH ROW EXECUTE FUNCTION archive_terminal_gate();").await.unwrap();
    // Lease takeover deliberately outlives the HTTP factory's control deadline.
    // read_sse_until owns the bounded event wait; retain the stream across the takeover.
    let sse_client = aster_forge_http::HttpClient::builder()
        .without_total_timeout()
        .without_read_timeout()
        .no_proxy()
        .build()
        .unwrap();
    let response = sse_client
        .get(format!("{}/api/v1/auth/events/storage", api_a.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let mut events = response.bytes_stream();
    let mut first = ServerProcess::spawn_role("archive-worker-first", &services, "worker");
    wait_for_health(&client, &mut first).await;
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            first.assert_running();
            if task_resource_publication::Entity::find()
                .filter(task_resource_publication::Column::TaskId.eq(task_id))
                .count(&db)
                .await
                .unwrap()
                == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("archive file and publication receipt must commit before the terminal gate");
    assert_eq!(file::Entity::find().count(&db).await.unwrap(), 2);
    let claimed = forge
        .task_queue
        .find(task_id)
        .await
        .expect("query claimed archive task")
        .expect("archive task should exist");
    assert_eq!(task_status(&claimed), ForgeTaskStatus::Processing);
    // SIGKILL does not cancel an already submitted PostgreSQL statement while
    // its backend is blocked. End that dead client's session before opening the
    // gate, so this case specifically exercises output-committed/terminal-lost.
    first.terminate();
    db.execute_unprepared("SELECT pg_terminate_backend(pid) FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND locktype='advisory' AND objid=63402 AND NOT granted").await.unwrap();
    let mut replacement =
        ServerProcess::spawn_role("archive-worker-replacement", &services, "worker");
    wait_for_health(&client, &mut replacement).await;
    gate.execute_unprepared("SELECT pg_advisory_unlock(63402)")
        .await
        .unwrap();
    let completed = wait_for_background_task(
        &forge,
        task_id,
        &mut replacement,
        &mut api_a,
        Duration::from_secs(95),
    )
    .await;
    assert_eq!(task_status(&completed), ForgeTaskStatus::Succeeded);
    assert_eq!(task_token(&completed), task_token(&claimed) + 1);
    assert_eq!(
        file::Entity::find().count(&db).await.unwrap(),
        2,
        "takeover must reuse the first logical archive"
    );
    let files = file::Entity::find().all(&db).await.unwrap();
    let used: i64 = files.iter().map(|file| file.size).sum();
    let owner = user::Entity::find()
        .filter(user::Column::Username.eq("admin"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        owner.storage_used, used,
        "quota must be charged once per published file"
    );
    for blob in file_blob::Entity::find().all(&db).await.unwrap() {
        assert_eq!(
            i64::from(blob.ref_count),
            i64::try_from(files.iter().filter(|file| file.blob_id == blob.id).count()).unwrap()
        );
    }
    let archive = files
        .iter()
        .find(|file| file.name == "durable.zip")
        .unwrap();
    let bytes = download_file(&client, &api_b, &token, archive.id).await;
    assert!(!bytes.is_empty());
    assert_eq!(
        task_resource_publication::Entity::find()
            .filter(task_resource_publication::Column::TaskId.eq(task_id))
            .count(&db)
            .await
            .unwrap(),
        1
    );
    super::storage_events::read_sse_until(
        &mut events,
        "worker output on another API's SSE",
        |data| {
            data.lines()
                .filter_map(|line| {
                    line.strip_prefix("data: ")
                        .or_else(|| line.strip_prefix("data:"))
                })
                .filter_map(|json| serde_json::from_str::<Value>(json).ok())
                .any(|event| {
                    event["kind"] == "file.created"
                        && event["file_ids"]
                            .as_array()
                            .is_some_and(|ids| ids.contains(&json!(archive.id)))
                })
        },
    )
    .await;
    replacement.terminate_gracefully();
    api_a.terminate_gracefully();
    api_b.terminate_gracefully();
    gate.close().await.unwrap();
    db.close().await.unwrap();
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and real API/worker processes; verifies live cancel and SIGKILL takeover"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn split_running_cancellation_is_acknowledged_and_survives_worker_sigkill() {
    use aster_drive_model::entities::{folder, folder_tree_operation_member};
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let db = services.connect_database().await;
    let forge = forge_stores(&db).await;
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mut api_a = ServerProcess::spawn_role("cancel-api-a", &services, "api");
    wait_for_health(&client, &mut api_a).await;
    let token = setup_and_login(&client, &api_a).await;
    let mut api_b = ServerProcess::spawn_role("cancel-api-b", &services, "api");
    wait_for_health(&client, &mut api_b).await;
    let mut opts = sea_orm::ConnectOptions::new(services.database_url.clone());
    opts.min_connections(1).max_connections(1);
    let gate = Database::connect(opts).await.unwrap();
    db.execute_unprepared("CREATE FUNCTION cancel_staging_gate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(63403); RETURN NEW; END $$; CREATE TRIGGER cancel_staging_gate BEFORE INSERT ON folder_tree_operation_members FOR EACH ROW EXECUTE FUNCTION cancel_staging_gate();").await.unwrap();
    for kill in [false, true] {
        let response = client
            .post(format!("{}/api/v1/folders", api_a.base_url()))
            .bearer_auth(&token)
            .json(&json!({"name":format!("cancel-{kill}"),"parent_id":null}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let created: Value = response.json().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::CREATED, "{created}");
        let root_id = created["data"]["id"]
            .as_i64()
            .expect("root folder must be created");
        // Root + 10,000 children exceeds the synchronous mutation budget.
        db.execute_unprepared(&format!("INSERT INTO folders (name,parent_id,team_id,owner_user_id,created_by_user_id,created_by_username,created_at,updated_at,icon_kind) SELECT 'child-'||n, {root_id}, NULL, owner_user_id,created_by_user_id,created_by_username,created_at,updated_at,'default' FROM folders CROSS JOIN generate_series(1,10000) n WHERE id={root_id}")).await.unwrap();
        let response = client
            .delete(format!("{}/api/v1/folders/{root_id}", api_a.base_url()))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
        let queued: Value = response.json().await.unwrap();
        let task_id = queued["data"]["id"].as_i64().unwrap();
        gate.execute_unprepared("SELECT pg_advisory_lock(63403)")
            .await
            .unwrap();
        let mut worker = ServerProcess::spawn_role("cancel-worker", &services, "worker");
        wait_for_health(&client, &mut worker).await;
        tokio::time::timeout(Duration::from_secs(30),async {
            loop {
                worker.assert_running();
                let blocked = db.query_one_raw(sea_orm::Statement::from_string(sea_orm::DbBackend::Postgres,
                    "SELECT COUNT(*) AS count FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND locktype='advisory' AND objid=63403 AND NOT granted".to_string())).await.unwrap().unwrap().try_get::<i64>("","count").unwrap();
                if blocked > 0 { break; }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("worker must enter the staging transaction before cancellation");
        let claimed = forge
            .task_queue
            .find(task_id)
            .await
            .expect("query claimed folder task")
            .expect("folder task should exist");
        assert_eq!(task_status(&claimed), ForgeTaskStatus::Processing);
        let response = client
            .post(format!(
                "{}/api/v1/tasks/{task_id}/cancel",
                api_b.base_url()
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let canceling: Value = response.json().await.unwrap();
        assert_eq!(canceling["data"]["status"], "canceling");
        assert_eq!(canceling["data"]["can_retry"], false);
        if kill {
            worker.terminate();
        }
        gate.execute_unprepared("SELECT pg_advisory_unlock(63403)")
            .await
            .unwrap();
        if kill {
            worker = ServerProcess::spawn_role("cancel-replacement", &services, "worker");
            wait_for_health(&client, &mut worker).await;
        }
        let canceled = wait_for_background_task(
            &forge,
            task_id,
            &mut worker,
            &mut api_b,
            Duration::from_secs(95),
        )
        .await;
        assert_eq!(task_status(&canceled), ForgeTaskStatus::Canceled);
        assert_eq!(
            task_token(&canceled),
            task_token(&claimed) + i64::from(kill)
        );
        assert!(canceled.lifecycle().phase.lease_expires_at().is_none());
        assert!(
            folder::Entity::find_by_id(root_id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .deleted_at
                .is_none(),
            "cancellation must stop before publishing the folder mutation"
        );
        assert_eq!(
            folder_tree_operation_member::Entity::find()
                .filter(folder_tree_operation_member::Column::TaskId.eq(task_id))
                .count(&db)
                .await
                .unwrap(),
            0
        );
        // The namespace lock must have been removed together with cancellation acknowledgement.
        let renamed = client
            .patch(format!("{}/api/v1/folders/{root_id}", api_a.base_url()))
            .bearer_auth(&token)
            .json(&json!({"name":format!("canceled-{kill}")}))
            .send()
            .await
            .unwrap();
        assert!(
            renamed.status().is_success(),
            "{}",
            renamed.text().await.unwrap()
        );
        worker.terminate_gracefully();
    }
    api_a.terminate_gracefully();
    api_b.terminate_gracefully();
    gate.close().await.unwrap();
    db.close().await.unwrap();
    services.cleanup_database().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and real roles; measures a fixed six-task fixture at local concurrency one"]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn split_worker_scaling_measures_throughput_and_queue_wait() {
    let _guard = e2e_lock().lock().await;
    let services = SharedServices::start().await;
    let db = services.connect_database().await;
    let forge = forge_stores(&db).await;
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut api = ServerProcess::spawn_role("scaling-api", &services, "api");
    wait_for_health(&client, &mut api).await;
    let token = setup_and_login(&client, &api).await;
    aster_drive::db::repository::config_repo::upsert_with_actor(
        &forge.system_config,
        "background_task_max_concurrency",
        "1",
        None,
    )
    .await
    .unwrap();
    // A fixed one-second database gate gives each otherwise empty task identical
    // work. This measures queue scheduling, not archive/storage performance.
    db.execute_unprepared("CREATE FUNCTION scaling_work_fixture() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.status='succeeded' AND OLD.kind='trash_purge_all' THEN PERFORM pg_sleep(1); END IF; RETURN NEW; END $$; CREATE TRIGGER scaling_work_fixture BEFORE UPDATE ON aster_forge_tasks FOR EACH ROW EXECUTE FUNCTION scaling_work_fixture();").await.unwrap();
    let mut first = ServerProcess::spawn_role("scaling-worker-a", &services, "worker");
    wait_for_health(&client, &mut first).await;
    let mut measurements = Vec::new();
    let mut second = None;
    for workers in [1, 2] {
        if workers == 2 {
            let mut worker = ServerProcess::spawn_role("scaling-worker-b", &services, "worker");
            wait_for_health(&client, &mut worker).await;
            second = Some(worker);
        }
        let started = std::time::Instant::now();
        let mut ids = Vec::new();
        for _ in 0..6 {
            ids.push(create_trash_purge_task(&client, &api, &token).await);
        }
        for id in &ids {
            let task = wait_for_background_task(
                &forge,
                *id,
                &mut first,
                &mut api,
                Duration::from_secs(30),
            )
            .await;
            assert_eq!(task_status(&task), ForgeTaskStatus::Succeeded);
        }
        let elapsed = started.elapsed().as_secs_f64();
        let mut total_wait_seconds = 0.0;
        for id in &ids {
            let task = forge
                .task_queue
                .find(*id)
                .await
                .expect("query scaling task")
                .expect("scaling task should exist");
            assert_eq!(task_token(&task), 1);
            total_wait_seconds += (task.started_at().expect("claimed task records its start")
                - task.created_at())
            .to_std()
            .unwrap()
            .as_secs_f64();
        }
        let mean_queue_wait_seconds = total_wait_seconds / 6.0;
        measurements.push(json!({"workers":workers,"local_concurrency":1,"tasks":6,"fixture_work_seconds":1,"elapsed_seconds":elapsed,"tasks_per_second":6.0/elapsed,"mean_queue_wait_seconds":mean_queue_wait_seconds}));
    }
    eprintln!("split worker controlled scaling: {}", json!(measurements));
    // Timings are reported, not used as a flaky host-speed assertion. The gate
    // test separately proves simultaneous ownership outside the scheduler lease.
    if let Some(mut worker) = second {
        worker.terminate_gracefully();
    }
    first.terminate_gracefully();
    api.terminate_gracefully();
    db.close().await.unwrap();
    services.cleanup_database().await;
}
