//! Background task integration tests

use crate::common;

use actix_web::{App, test, web};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, Set,
};
use serde_json::Value;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::io::{AsyncRead, empty};
use tokio::sync::broadcast;

use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::config::operations::{
    BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY_KEY, BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY_KEY,
    OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER_KEY,
    OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY, OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY,
    OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY, OFFLINE_DOWNLOAD_ARIA2_SPLIT_KEY,
    OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY, OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES_KEY,
    OFFLINE_DOWNLOAD_MAX_MB_PER_SEC_KEY, OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS_KEY,
    OFFLINE_DOWNLOAD_TEMP_DIR_KEY,
};
use aster_drive::db::repository::{file_repo, policy_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::task;
use aster_drive_model::entities::{background_task_owner, file_blob};
use aster_drive_model::types::BackgroundTaskStatus;
use aster_drive_storage::{BlobMetadata, StorageDriver};
use aster_forge_api::PageLimit;
use aster_forge_tasks::testing::task_token_temp_dir;
use aster_forge_tasks::{
    NewTask, ProcessingToken, TaskEntry, TaskFilter, TaskKind, TaskKindFilter, TaskKindName,
    TaskStatus as ForgeTaskStatus, TaskView,
};

macro_rules! test_task_kind {
    ($name:ident, $wire:literal, [$($key:literal),* $(,)?]) => {
        struct $name;

        impl TaskKind for $name {
            const KIND: TaskKindName = TaskKindName::new($wire);
            const STEPS: &'static [aster_forge_tasks::TaskStepSpec] = &[
                $(aster_forge_tasks::TaskStepSpec {
                    key: $key,
                    title: $key,
                },)*
            ];
            type Payload = Value;
            type Output = Value;
        }
    };
}

test_task_kind!(
    ArchiveCompressTestKind,
    "archive_compress",
    [
        "waiting",
        "prepare_sources",
        "build_archive",
        "store_result"
    ]
);
test_task_kind!(
    ThumbnailGenerateTestKind,
    "thumbnail_generate",
    [
        "waiting",
        "inspect_source",
        "render_thumbnail",
        "persist_thumbnail"
    ]
);
test_task_kind!(
    StoragePolicyForcedPurgeTestKind,
    "storage_policy_forced_purge",
    [
        "waiting",
        "prepare_sources",
        "purge_files",
        "cleanup_objects",
        "finish"
    ]
);
test_task_kind!(
    BlobMaintenanceTestKind,
    "blob_maintenance",
    [
        "waiting",
        "scan_blobs",
        "check_blobs",
        "reconcile_refs",
        "cleanup_objects",
        "finish"
    ]
);
test_task_kind!(
    OfflineDownloadTestKind,
    "offline_download",
    [
        "waiting",
        "validate_source",
        "download_source",
        "verify_source",
        "store_result"
    ]
);

fn drive_task_status(status: ForgeTaskStatus) -> BackgroundTaskStatus {
    match status {
        ForgeTaskStatus::Pending => BackgroundTaskStatus::Pending,
        ForgeTaskStatus::Processing => BackgroundTaskStatus::Processing,
        ForgeTaskStatus::Canceling => BackgroundTaskStatus::Canceling,
        ForgeTaskStatus::Retry => BackgroundTaskStatus::Retry,
        ForgeTaskStatus::Succeeded => BackgroundTaskStatus::Succeeded,
        ForgeTaskStatus::Failed => BackgroundTaskStatus::Failed,
        ForgeTaskStatus::Canceled => BackgroundTaskStatus::Canceled,
    }
}

async fn find_task(state: &PrimaryAppState, id: i64) -> TaskView {
    state
        .task_queue()
        .find(id)
        .await
        .expect("task lookup should succeed")
        .expect("task should exist")
}

fn task_error(view: &TaskView) -> Option<&str> {
    view.error().map(|(_, message)| message)
}

fn task_output<K: TaskKind<Output = Value>>(view: &TaskView) -> Option<Value> {
    view.output::<K>().expect("task output should decode")
}

fn task_steps_json(view: &TaskView) -> Value {
    serde_json::to_value(view.steps().expect("task steps should decode"))
        .expect("task steps should serialize")
}

/// Enqueues a Drive task through the Forge queue with an optional ownership row.
async fn enqueue_test_task<K: TaskKind<Payload = Value>>(
    state: &PrimaryAppState,
    display_name: &str,
    payload: Value,
    creator_user_id: Option<i64>,
    team_id: Option<i64>,
) -> i64 {
    let subject = team_id
        .map(|team_id| format!("team:{team_id}"))
        .or_else(|| creator_user_id.map(|user_id| format!("user:{user_id}")));
    let view = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        let mut task = NewTask::<K>::new(display_name, payload);
        if let Some(subject) = &subject {
            task = task.subject(subject.clone());
        }
        let enqueued = state.task_queue().enqueue_in(txn, task).await?;
        let view = match enqueued {
            aster_forge_tasks::Enqueued::Created(view)
            | aster_forge_tasks::Enqueued::Deduplicated(view) => view,
        };
        background_task_owner::ActiveModel {
            task_id: Set(view.id()),
            creator_user_id: Set(creator_user_id),
            team_id: Set(team_id),
            share_id: Set(None),
        }
        .insert(txn)
        .await?;
        Ok::<_, aster_drive::errors::AsterError>(view.id())
    })
    .await
    .expect("task fixture should enqueue");
    state.task_queue().wake();
    view
}

/// Updates columns of a fixture task in Forge's queue table.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk query update (`sea_orm::sea_query::Query::update`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn update_test_task(
    state: &PrimaryAppState,
    task_id: i64,
    values: impl FnOnce(&mut sea_orm::sea_query::UpdateStatement),
) {
    let mut query = Query::update();
    query.table(Alias::new("aster_forge_tasks"));
    values(&mut query);
    query.and_where(Expr::col(Alias::new("id")).eq(task_id));
    state
        .writer_db()
        .execute(&query)
        .await
        .expect("task fixture update should succeed");
}

async fn count_tasks_of_kind(state: &PrimaryAppState, kind: &'static str) -> u64 {
    state
        .task_queue()
        .count(&TaskFilter {
            kind: TaskKindFilter::Only(TaskKindName::new(kind)),
            statuses: &[],
            subject: None,
        })
        .await
        .expect("task count should succeed")
}

async fn latest_task_of_kind(state: &PrimaryAppState, kind: &'static str) -> TaskView {
    let page = state
        .task_queue()
        .list(
            &TaskFilter {
                kind: TaskKindFilter::Only(TaskKindName::new(kind)),
                statuses: &[],
                subject: None,
            },
            PageLimit::new(10, 100),
            None,
        )
        .await
        .expect("task list should succeed");
    page.items
        .into_iter()
        .find_map(|entry| match entry {
            TaskEntry::Task(view) => Some(view),
            TaskEntry::Undecodable { .. } => None,
        })
        .expect("task of kind should exist")
}

const OLD_BACKGROUND_TASK_DISPLAY_NAME_LIMIT: usize = 255;
const EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT: usize = 512;
const ARIA2_TEST_IMAGE_TAG: &str = "latest";

struct Aria2TestContext {
    _container: testcontainers::ContainerAsync<testcontainers::GenericImage>,
    rpc_url: String,
    rpc_secret: String,
}

#[derive(Default)]
struct MetadataCountingDriver {
    metadata_calls: AtomicUsize,
}

impl MetadataCountingDriver {
    fn metadata_calls(&self) -> usize {
        self.metadata_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StorageDriver for MetadataCountingDriver {
    async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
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

    async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
        Ok(())
    }

    async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
        Ok(true)
    }

    async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
        self.metadata_calls.fetch_add(1, Ordering::SeqCst);
        Ok(BlobMetadata {
            size: 11,
            content_type: Some("application/octet-stream".to_string()),
        })
    }
}

macro_rules! register_user {
    ($app:expr, $db:expr, $mail_sender:expr, $username:expr, $email:expr, $password:expr) => {{
        common::create_test_account_via_api(
            &$app,
            &$db,
            &$mail_sender,
            $username,
            $email,
            $password,
        )
        .await;
    }};
}

macro_rules! login_user {
    ($app:expr, $identifier:expr, $password:expr) => {{
        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "identifier": $identifier,
                "password": $password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200);
        common::extract_cookie(&resp, "drive-access").unwrap()
    }};
}

async fn set_user_role(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    role: aster_drive_model::types::UserRole,
) {
    aster_drive::services::user::account::update(
        state,
        aster_drive::services::user::account::UpdateUserInput {
            id: user_id,
            email_verified: None,
            role: Some(role),
            status: None,
            must_change_password: None,
            storage_quota: None,
            policy_group_id: None,
        },
    )
    .await
    .expect("test user role update should succeed");
}

macro_rules! multipart_request {
    ($app:expr, $uri:expr, $token:expr, $filename:expr, $content:expr $(,)?) => {{
        common::upload_via_server_session(
            &$app,
            &$token,
            $uri,
            $filename,
            "text/plain",
            ($content).as_bytes(),
        )
        .await
    }};
}

fn zip_entry_names(bytes: &[u8]) -> Vec<String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes.to_vec())).expect("zip archive should be readable");
    let mut names = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        names.push(
            archive
                .by_index(index)
                .expect("zip entry should exist")
                .name()
                .expect("zip entry name should decode")
                .into_owned(),
        );
    }
    names.sort();
    names
}

fn read_zip_entry_text(bytes: &[u8], name: &str) -> String {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes.to_vec())).expect("zip archive should be readable");
    let mut entry = archive.by_name(name).expect("zip entry should exist");
    let mut content = String::new();
    entry
        .read_to_string(&mut content)
        .expect("zip entry should be readable as utf-8 text");
    content
}

fn zip_central_entry_flags(bytes: &[u8]) -> Vec<(String, u16)> {
    let central_signature = [0x50, 0x4B, 0x01, 0x02];
    let mut entries = Vec::new();
    let mut index = 0;

    while index + 46 <= bytes.len() {
        if !bytes[index..].starts_with(&central_signature) {
            index += 1;
            continue;
        }

        let flags = u16::from_le_bytes([bytes[index + 8], bytes[index + 9]]);
        let name_len = u16::from_le_bytes([bytes[index + 28], bytes[index + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[index + 30], bytes[index + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[index + 32], bytes[index + 33]]) as usize;
        let name_start = index + 46;
        let name_end = name_start + name_len;
        if name_end > bytes.len() {
            break;
        }

        entries.push((
            String::from_utf8_lossy(&bytes[name_start..name_end]).to_string(),
            flags,
        ));
        index = name_end + extra_len + comment_len;
    }

    entries
}

fn read_archive_download_path(body: &Value) -> String {
    body["data"]["token"]
        .as_str()
        .expect("ticket token should exist");
    body["data"]["download_path"]
        .as_str()
        .expect("download path should exist")
        .to_string()
}

fn read_task_result(body: &Value) -> Value {
    body["data"]["result"].clone()
}

fn assert_expanded_task_display_name(body: &Value, expected: &str, context: &str) {
    let display_name = body["data"]["display_name"]
        .as_str()
        .expect("task response should include display_name");

    assert_eq!(display_name, expected);
    assert!(
        display_name.len() > OLD_BACKGROUND_TASK_DISPLAY_NAME_LIMIT,
        "{context} task display name should exceed the old {OLD_BACKGROUND_TASK_DISPLAY_NAME_LIMIT}-byte column limit"
    );
    assert!(
        display_name.len() <= EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT,
        "{context} task display name should fit the expanded {EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT}-byte column limit"
    );
}

fn read_task_steps(body: &Value) -> Vec<(String, String)> {
    body["data"]["steps"]
        .as_array()
        .expect("task steps should exist")
        .iter()
        .map(|step| {
            (
                step["key"]
                    .as_str()
                    .expect("task step key should exist")
                    .to_string(),
                step["status"]
                    .as_str()
                    .expect("task step status should exist")
                    .to_string(),
            )
        })
        .collect()
}

fn assert_task_steps(body: &Value, expected: &[(&str, &str)]) {
    let actual = read_task_steps(body);
    let expected = expected
        .iter()
        .map(|(key, status)| (key.to_string(), status.to_string()))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

async fn start_aria2_context(temp_dir: &str) -> Aria2TestContext {
    use testcontainers::{
        GenericImage, ImageExt,
        core::{IntoContainerPort, Mount},
        runners::AsyncRunner,
    };

    let host_temp_dir = std::fs::canonicalize(temp_dir).unwrap_or_else(|_| temp_dir.into());
    let rpc_secret = format!("asterdrive-{}", uuid::Uuid::new_v4().simple());
    let config_dir = prepare_aria2_test_config(&host_temp_dir, &rpc_secret)
        .expect("aria2 test config should be created");
    // Private staging requires the engine to run as the test service identity.
    // Docker bind mounts preserve numeric ownership on Linux CI.
    #[cfg(unix)]
    let (uid, gid) = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    #[cfg(not(unix))]
    let (uid, gid) = (0_u32, 0_u32);
    let container = GenericImage::new("p3terx/aria2-pro", ARIA2_TEST_IMAGE_TAG)
        .with_exposed_port(IntoContainerPort::tcp(6800))
        .with_env_var("PUID", uid.to_string())
        .with_env_var("PGID", gid.to_string())
        .with_env_var("UMASK_SET", "022")
        .with_env_var("RPC_SECRET", rpc_secret.as_str())
        .with_env_var("UPDATE_TRACKERS", "false")
        .with_mount(Mount::bind_mount(
            config_dir.to_string_lossy().to_string(),
            "/config",
        ))
        .with_mount(Mount::bind_mount(
            host_temp_dir.to_string_lossy().to_string(),
            temp_dir.to_string(),
        ))
        .start()
        .await
        .expect("failed to start aria2 test container");

    let port = container
        .get_host_port_ipv4(IntoContainerPort::tcp(6800))
        .await
        .expect("aria2 RPC port should resolve");
    let rpc_url = format!("http://127.0.0.1:{port}/jsonrpc");
    if let Err(last_error) = wait_for_aria2_rpc(&rpc_url, &rpc_secret).await {
        let stdout = container.stdout_to_vec().await.unwrap_or_default();
        let stderr = container.stderr_to_vec().await.unwrap_or_default();
        panic!(
            "aria2 RPC did not become ready at {rpc_url}: {last_error}; stdout={}; stderr={}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    }

    #[cfg(unix)]
    {
        let output = container
            .exec(testcontainers::core::ExecCommand::new([
                "id", "-u", "p3terx",
            ]))
            .await
            .expect("aria2 service user should be inspectable")
            .stdout_to_vec()
            .await
            .expect("aria2 service UID should be readable");
        assert_eq!(
            String::from_utf8(output).unwrap().trim(),
            uid.to_string(),
            "aria2 must adopt the test service UID before creating private staging files"
        );
    }

    Aria2TestContext {
        _container: container,
        rpc_url,
        rpc_secret,
    }
}

fn prepare_aria2_test_config(temp_dir: &Path, rpc_secret: &str) -> std::io::Result<PathBuf> {
    let config_dir = temp_dir.join("aria2-test-config");
    let script_dir = config_dir.join("script");
    std::fs::create_dir_all(&script_dir)?;
    std::fs::write(
        config_dir.join("aria2.conf"),
        format!(
            "dir=/downloads\nenable-rpc=true\nrpc-listen-all=true\nrpc-listen-port=6800\nrpc-secret={rpc_secret}\nfile-allocation=none\nconsole-log-level=warn\nlog-level=warn\n"
        ),
    )?;

    // The image downloads every missing profile during startup. Supplying the
    // unused profiles keeps this fixture independent from its public CDNs.
    for path in [
        config_dir.join("script.conf"),
        config_dir.join("aria2.session"),
        config_dir.join("dht.dat"),
        config_dir.join("dht6.dat"),
        config_dir.join("LICENSE"),
        script_dir.join("core"),
        script_dir.join("delete.sh"),
        script_dir.join("clean.sh"),
    ] {
        std::fs::write(path, [])?;
    }

    Ok(config_dir)
}

async fn wait_for_aria2_rpc(rpc_url: &str, rpc_secret: &str) -> Result<(), String> {
    let client = aster_forge_http::HttpClient::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .expect("aria2 wait client should build");
    let mut last_error = "RPC probe was not attempted".to_string();

    for _ in 0..60 {
        let response = client
            .post(rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": "asterdrive-test-wait",
                "method": "aria2.getVersion",
                "params": [format!("token:{rpc_secret}")]
            }))
            .send()
            .await;

        match response {
            Ok(response) => {
                let status = response.status();
                match response.text().await {
                    Ok(raw_body) => match serde_json::from_str::<Value>(&raw_body) {
                        Ok(body) if status.is_success() && body.get("result").is_some() => {
                            return Ok(());
                        }
                        Ok(_) => {
                            last_error = format!("HTTP {status} returned {raw_body}");
                        }
                        Err(error) => {
                            last_error = format!(
                                "HTTP {status} returned invalid JSON: {error}; body={raw_body}"
                            );
                        }
                    },
                    Err(error) => {
                        last_error = format!("HTTP {status} body read failed: {error}");
                    }
                }
            }
            Err(error) => {
                last_error = error.to_string();
            }
        }

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    Err(last_error)
}

#[actix_web::test]
async fn aria2_test_config_is_self_contained_and_scopes_rpc_secret() {
    let temp_dir = std::env::temp_dir().join(format!(
        "asterdrive-aria2-config-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let config_dir = prepare_aria2_test_config(&temp_dir, "fixture-secret")
        .expect("aria2 test config should be created");
    let config =
        std::fs::read_to_string(config_dir.join("aria2.conf")).expect("config should be readable");

    assert!(config.contains("rpc-secret=fixture-secret\n"));
    assert!(!config.contains("rpc-secret=another-secret"));
    for relative_path in [
        "script.conf",
        "aria2.session",
        "dht.dat",
        "dht6.dat",
        "LICENSE",
        "script/core",
        "script/delete.sh",
        "script/clean.sh",
    ] {
        assert!(
            config_dir.join(relative_path).is_file(),
            "missing self-contained aria2 profile {relative_path}"
        );
    }

    std::fs::remove_dir_all(temp_dir).expect("aria2 test config should be removable");
}

async fn drain_storage_change_events(
    rx: &mut tokio::sync::broadcast::Receiver<
        aster_drive::services::events::storage_change::StorageChangeEvent,
    >,
) {
    while let Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) =
        tokio::time::timeout(std::time::Duration::from_millis(10), rx.recv()).await
    {}
}

fn create_zip_bytes(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let file_options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let dir_options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    for (path, content) in entries {
        match content {
            Some(bytes) => {
                zip.start_file(*path, file_options)
                    .expect("zip entry should start");
                zip.write_all(bytes).expect("zip entry should be writable");
            }
            None => {
                zip.add_directory(*path, dir_options)
                    .expect("zip directory should be writable");
            }
        }
    }

    zip.finish().expect("zip writer should finish").into_inner()
}

fn create_stored_zip_bytes(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    for (path, content) in entries {
        match content {
            Some(bytes) => {
                zip.start_file(*path, options)
                    .expect("zip entry should start");
                zip.write_all(bytes).expect("zip entry should be writable");
            }
            None => {
                zip.add_directory(*path, options)
                    .expect("zip directory should be writable");
            }
        }
    }

    zip.finish().expect("zip writer should finish").into_inner()
}

fn create_stored_zip_bytes_with_raw_name(
    placeholder_name: &str,
    raw_name: &[u8],
    content: &[u8],
) -> Vec<u8> {
    assert_eq!(
        placeholder_name.len(),
        raw_name.len(),
        "test helper patches ZIP names in place"
    );
    let mut bytes = create_stored_zip_bytes(&[(placeholder_name, Some(content))]);
    patch_zip_entry_raw_name(&mut bytes, placeholder_name.as_bytes(), raw_name);
    bytes
}

fn patch_zip_entry_raw_name(bytes: &mut [u8], placeholder_name: &[u8], raw_name: &[u8]) {
    patch_zip_entry_raw_name_in_header(
        bytes,
        &[0x50, 0x4b, 0x03, 0x04],
        6,
        26,
        30,
        placeholder_name,
        raw_name,
    );
    patch_zip_entry_raw_name_in_header(
        bytes,
        &[0x50, 0x4b, 0x01, 0x02],
        8,
        28,
        46,
        placeholder_name,
        raw_name,
    );
}

fn patch_zip_entry_raw_name_in_header(
    bytes: &mut [u8],
    signature: &[u8; 4],
    flag_offset: usize,
    name_len_offset: usize,
    name_offset: usize,
    placeholder_name: &[u8],
    raw_name: &[u8],
) {
    let mut patched = false;
    for index in 0..bytes.len().saturating_sub(signature.len()) {
        if !bytes[index..].starts_with(signature) || index + name_offset > bytes.len() {
            continue;
        }
        let name_len = u16::from_le_bytes([
            bytes[index + name_len_offset],
            bytes[index + name_len_offset + 1],
        ]) as usize;
        let name_start = index + name_offset;
        let name_end = name_start + name_len;
        if name_end > bytes.len() || &bytes[name_start..name_end] != placeholder_name {
            continue;
        }

        assert_eq!(name_len, raw_name.len());
        bytes[name_start..name_end].copy_from_slice(raw_name);
        let flags =
            u16::from_le_bytes([bytes[index + flag_offset], bytes[index + flag_offset + 1]]);
        bytes[index + flag_offset..index + flag_offset + 2]
            .copy_from_slice(&(flags & !0x0800).to_le_bytes());
        patched = true;
        break;
    }

    assert!(patched, "ZIP entry header should be patched");
}

fn patch_zip_central_external_attrs(bytes: &mut [u8], path: &str, external_attrs: u32) {
    let path = path.as_bytes();
    let central_signature = [0x50, 0x4B, 0x01, 0x02];
    let mut patched = false;

    for index in 0..bytes.len().saturating_sub(central_signature.len()) {
        if !bytes[index..].starts_with(&central_signature) {
            continue;
        }
        let name_len = u16::from_le_bytes([bytes[index + 28], bytes[index + 29]]) as usize;
        let name_start = index + 46;
        let name_end = name_start + name_len;
        if name_end <= bytes.len() && &bytes[name_start..name_end] == path {
            bytes[index + 38..index + 42].copy_from_slice(&external_attrs.to_le_bytes());
            // Mark "version made by" as Unix so readers do not treat the entry as DOS-only.
            bytes[index + 5] = 3;
            patched = true;
            break;
        }
    }

    assert!(patched, "central directory entry should exist");
}

fn find_zip_local_header(bytes: &[u8], path: &str) -> usize {
    let path = path.as_bytes();
    let local_signature = [0x50, 0x4B, 0x03, 0x04];

    for index in 0..bytes.len().saturating_sub(local_signature.len()) {
        if !bytes[index..].starts_with(&local_signature) || index + 30 > bytes.len() {
            continue;
        }
        let name_len = u16::from_le_bytes([bytes[index + 26], bytes[index + 27]]) as usize;
        let name_start = index + 30;
        let name_end = name_start + name_len;
        if name_end <= bytes.len() && &bytes[name_start..name_end] == path {
            return index;
        }
    }

    panic!("local zip entry header should exist");
}

fn find_zip_central_header(bytes: &[u8], path: &str) -> usize {
    let path = path.as_bytes();
    let central_signature = [0x50, 0x4B, 0x01, 0x02];

    for index in 0..bytes.len().saturating_sub(central_signature.len()) {
        if !bytes[index..].starts_with(&central_signature) || index + 46 > bytes.len() {
            continue;
        }
        let name_len = u16::from_le_bytes([bytes[index + 28], bytes[index + 29]]) as usize;
        let name_start = index + 46;
        let name_end = name_start + name_len;
        if name_end <= bytes.len() && &bytes[name_start..name_end] == path {
            return index;
        }
    }

    panic!("central zip entry header should exist");
}

fn patch_zip_entry_general_purpose_flag(bytes: &mut [u8], path: &str, flag_mask: u16) {
    let local_header = find_zip_local_header(bytes, path);
    let local_flags = u16::from_le_bytes([bytes[local_header + 6], bytes[local_header + 7]]);
    bytes[local_header + 6..local_header + 8]
        .copy_from_slice(&(local_flags | flag_mask).to_le_bytes());

    let central_header = find_zip_central_header(bytes, path);
    let central_flags = u16::from_le_bytes([bytes[central_header + 8], bytes[central_header + 9]]);
    bytes[central_header + 8..central_header + 10]
        .copy_from_slice(&(central_flags | flag_mask).to_le_bytes());
}

fn patch_zip_entry_compression_method(bytes: &mut [u8], path: &str, method: u16) {
    let local_header = find_zip_local_header(bytes, path);
    bytes[local_header + 8..local_header + 10].copy_from_slice(&method.to_le_bytes());

    let central_header = find_zip_central_header(bytes, path);
    bytes[central_header + 10..central_header + 12].copy_from_slice(&method.to_le_bytes());
}

fn create_symlink_zip_bytes(path: &str, target: &str) -> Vec<u8> {
    let mut bytes = create_stored_zip_bytes(&[(path, Some(target.as_bytes()))]);
    patch_zip_central_external_attrs(&mut bytes, path, 0o120777_u32 << 16);
    bytes
}

fn create_special_file_zip_bytes(path: &str) -> Vec<u8> {
    let mut bytes = create_stored_zip_bytes(&[(path, Some(b""))]);
    patch_zip_central_external_attrs(&mut bytes, path, 0o060666_u32 << 16);
    bytes
}

fn create_encrypted_flag_zip_bytes(path: &str, content: &[u8]) -> Vec<u8> {
    let mut bytes = create_stored_zip_bytes(&[(path, Some(content))]);
    patch_zip_entry_general_purpose_flag(&mut bytes, path, 0x0001);
    bytes
}

fn create_unsupported_method_zip_bytes(path: &str, content: &[u8]) -> Vec<u8> {
    let mut bytes = create_stored_zip_bytes(&[(path, Some(content))]);
    patch_zip_entry_compression_method(&mut bytes, path, 12);
    bytes
}

#[cfg(unix)]
fn set_directory_writable(path: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;

    let mode = if writable { 0o755 } else { 0o555 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("test storage directory permissions should update");
}

#[cfg(not(unix))]
fn set_directory_writable(path: &Path, writable: bool) {
    let mut permissions = std::fs::metadata(path)
        .expect("test storage directory metadata should exist")
        .permissions();
    permissions.set_readonly(!writable);
    std::fs::set_permissions(path, permissions)
        .expect("test storage directory permissions should update");
}

fn set_storage_data_directories_writable(
    storage_root: &Path,
    writable: bool,
    writable_subtrees: &[&Path],
) {
    let mut pending = vec![storage_root.to_path_buf()];
    let mut directories = Vec::new();

    while let Some(current) = pending.pop() {
        let is_writable_subtree = writable_subtrees
            .iter()
            .any(|subtree| current == *subtree || current.starts_with(subtree));
        if current != storage_root && is_writable_subtree {
            continue;
        }
        directories.push(current.clone());

        let Ok(children) = std::fs::read_dir(&current) else {
            continue;
        };
        for child in children.flatten() {
            let Ok(file_type) = child.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                pending.push(child.path());
            }
        }
    }

    for directory in directories {
        set_directory_writable(&directory, writable);
    }
}

async fn run_failing_personal_archive_extract(
    archive_bytes: Vec<u8>,
    config_overrides: Vec<(&str, String)>,
) -> Value {
    run_failing_personal_archive_extract_with_options(archive_bytes, config_overrides, false).await
}

async fn run_failing_personal_archive_extract_with_options(
    archive_bytes: Vec<u8>,
    config_overrides: Vec<(&str, String)>,
    assert_retry_rejected: bool,
) -> Value {
    run_failing_personal_archive_extract_with_filename(
        archive_bytes,
        "security-check.zip",
        config_overrides,
        assert_retry_rejected,
    )
    .await
}

async fn run_failing_personal_archive_extract_with_filename(
    archive_bytes: Vec<u8>,
    file_name: &str,
    config_overrides: Vec<(&str, String)>,
    assert_retry_rejected: bool,
) -> Value {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());

    for (key, value) in config_overrides {
        aster_drive::services::ops::config::set(&state, key, value.as_str(), 1)
            .await
            .expect("archive extract limit config should update");
    }

    let (token, _) = register_and_login!(app);
    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": file_name, "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["attempt_count"], 1);
    assert_eq!(body["data"]["can_retry"], false);
    if assert_retry_rejected {
        let req = test::TestRequest::post()
            .uri(&format!("/api/v1/tasks/{task_id}/retry"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(body["code"], ApiErrorCode::TaskRetryNotAllowed.as_str());
    }

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    assert!(
        !task_temp_dir.exists(),
        "failed extract task should cleanup temp dir"
    );

    body
}

fn create_zip_bytes_with_tampered_declared_size(
    path: &str,
    actual_content: &[u8],
    declared_size: u32,
) -> Vec<u8> {
    let mut bytes = create_zip_bytes(&[(path, Some(actual_content))]);
    let local_signature = [0x50, 0x4B, 0x03, 0x04];
    let central_signature = [0x50, 0x4B, 0x01, 0x02];
    let local_header = bytes
        .windows(local_signature.len())
        .position(|window| window == local_signature)
        .expect("local file header should exist");
    let central_header = bytes
        .windows(central_signature.len())
        .position(|window| window == central_signature)
        .expect("central directory header should exist");
    let declared_size_bytes = declared_size.to_le_bytes();
    bytes[local_header + 22..local_header + 26].copy_from_slice(&declared_size_bytes);
    bytes[central_header + 24..central_header + 28].copy_from_slice(&declared_size_bytes);
    bytes
}

async fn assert_response_status(
    resp: actix_web::dev::ServiceResponse,
    expected: actix_web::http::StatusCode,
) -> actix_web::dev::ServiceResponse {
    let status = resp.status();
    if status != expected {
        let body = test::read_body(resp).await;
        panic!(
            "expected status {}, got {} with body: {}",
            expected,
            status,
            String::from_utf8_lossy(&body)
        );
    }
    resp
}

#[actix_web::test]
async fn test_offline_download_disabled_registry_rejects_task_creation() {
    let state = common::setup().await;
    aster_drive::services::ops::config::set(
        &state,
        OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY,
        r#"{"version":1,"engines":[{"kind":"builtin","enabled":false},{"kind":"aria2","enabled":false}]}"#,
        1,
    )
    .await
    .expect("offline download registry should update");

    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let req = test::TestRequest::post()
        .uri("/api/v1/tasks/offline-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "url": "https://example.com/",
            "filename": "disabled.html"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let resp = assert_response_status(resp, actix_web::http::StatusCode::BAD_REQUEST).await;
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .is_some_and(|message| message.contains("no download engine is enabled")),
        "disabled offline download should return a clear validation error: {body}"
    );
    assert_eq!(
        state
            .task_queue()
            .count(&TaskFilter::default())
            .await
            .expect("background task count should load"),
        0
    );
}

#[actix_web::test]
async fn test_offline_download_cleans_selected_scratch_roots_across_config_changes() {
    const CONTENT: &[u8] = b"offline download cleanup fixture";
    let scratch = aster_forge_test::temp::TestTempDir::new("offline-cleanup");
    let scratch_path = scratch.path().to_path_buf();
    let mut state = common::setup().await;
    Arc::make_mut(&mut state.config).server.temp_dir = scratch_path.to_str().unwrap().to_string();
    let changed_root = scratch.join("reconfigured");
    let switch_config = Arc::new(AtomicBool::new(false));
    // Isolated RPC fixture writes the requested output itself; no source download or
    // external DNS is involved, while the production task/storage lifecycle still runs.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let rpc_calls = Arc::new(AtomicUsize::new(0));
    let calls = rpc_calls.clone();
    let rpc_state = state.clone();
    let rpc_switch = switch_config.clone();
    let rpc_root = changed_root.clone();
    let rpc = actix_web::HttpServer::new(move || {
        let calls = calls.clone();
        let state = rpc_state.clone();
        let switch_config = rpc_switch.clone();
        let changed_root = rpc_root.clone();
        App::new().default_service(web::to(move |request: web::Json<Value>| {
            let calls = calls.clone();
            let state = state.clone();
            let switch_config = switch_config.clone();
            let changed_root = changed_root.clone();
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "aria2.addUri" => {
                        let options = request["params"].as_array().unwrap().last().unwrap();
                        let output = Path::new(options["dir"].as_str().unwrap())
                            .join(options["out"].as_str().unwrap());
                        tokio::fs::write(output, CONTENT).await.unwrap();
                        if switch_config.load(Ordering::SeqCst) {
                            // Change the live config after the attempt directory is in use.
                            aster_drive::services::ops::config::set(
                                &state,
                                OFFLINE_DOWNLOAD_TEMP_DIR_KEY,
                                changed_root.to_str().unwrap(),
                                1,
                            )
                            .await
                            .unwrap();
                        }
                        calls.fetch_add(1, Ordering::SeqCst);
                        serde_json::json!("cleanup-fixture")
                    }
                    "aria2.tellStatus" => serde_json::json!({
                        "status":"complete", "totalLength":CONTENT.len().to_string(),
                        "completedLength":CONTENT.len().to_string()
                    }),
                    "aria2.removeDownloadResult" => serde_json::json!("OK"),
                    method => panic!("unexpected fixture RPC method {method}"),
                };
                actix_web::HttpResponse::Ok().json(serde_json::json!({
                    "jsonrpc":"2.0", "id":request["id"], "result":result
                }))
            }
        }))
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let rpc_handle = rpc.handle();
    actix_web::rt::spawn(rpc);
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    for (key, value) in [
        (OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY, r#"{"version":1,"engines":[{"kind":"aria2","enabled":true},{"kind":"builtin","enabled":false}]}"#.to_string()),
        (OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY, format!("http://127.0.0.1:{port}/jsonrpc")),
    ] {
        aster_drive::services::ops::config::set(&state, key, &value, 1).await.unwrap();
    }
    let main_root = state.config.server.temp_dir.as_str();
    let custom_root = Path::new(main_root).join("offline-attempts");
    for (root, preserve_newer, change_config, fail_checksum) in [
        (main_root, false, false, false),
        (custom_root.to_str().unwrap(), false, false, false),
        (custom_root.to_str().unwrap(), true, false, false),
        (main_root, false, true, false),
        (custom_root.to_str().unwrap(), true, true, false),
        (custom_root.to_str().unwrap(), false, true, true),
        (custom_root.to_str().unwrap(), true, true, true),
    ] {
        switch_config.store(change_config, Ordering::SeqCst);
        aster_drive::services::ops::config::set(&state, OFFLINE_DOWNLOAD_TEMP_DIR_KEY, root, 1)
            .await
            .unwrap();
        let response = test::call_service(&app, test::TestRequest::post()
            .uri("/api/v1/tasks/offline-download")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({"url":"https://1.1.1.1/cleanup-fixture", "filename":"cleanup-fixture.txt", "expected_sha256":fail_checksum.then(|| "0".repeat(64))}))
            .to_request()).await;
        assert_eq!(response.status(), 200);
        let created: Value = test::read_body_json(response).await;
        let id = created["data"]["id"].as_i64().unwrap();
        for scratch_root in [main_root, root] {
            let attempt = task_token_temp_dir(Path::new(scratch_root), id, ProcessingToken::new(1));
            tokio::fs::create_dir_all(&attempt).await.unwrap();
            tokio::fs::write(Path::new(&attempt).join("metadata"), b"current")
                .await
                .unwrap();
            if preserve_newer {
                let newer =
                    task_token_temp_dir(Path::new(scratch_root), id, ProcessingToken::new(2));
                tokio::fs::create_dir_all(&newer).await.unwrap();
                tokio::fs::write(Path::new(&newer).join("metadata"), b"newer")
                    .await
                    .unwrap();
            }
        }
        let unrelated = task_token_temp_dir(&changed_root, id, ProcessingToken::new(1));
        if change_config {
            tokio::fs::create_dir_all(&unrelated).await.unwrap();
            tokio::fs::write(Path::new(&unrelated).join("metadata"), b"unrelated")
                .await
                .unwrap();
        }
        let stats = task::dispatch_due(&state).await.unwrap();
        let completed = find_task(&state, id).await;
        assert_eq!(
            stats.succeeded,
            usize::from(!fail_checksum),
            "{completed:?}"
        );
        assert_eq!(stats.failed, usize::from(fail_checksum), "{completed:?}");
        assert_eq!(
            drive_task_status(completed.lifecycle().phase.status()),
            if fail_checksum {
                assert!(
                    task_error(&completed)
                        .expect("failed download should record its error")
                        .contains("sha256 mismatch")
                );
                BackgroundTaskStatus::Failed
            } else {
                BackgroundTaskStatus::Succeeded
            }
        );
        if change_config {
            assert_eq!(
                state
                    .runtime_config
                    .get(OFFLINE_DOWNLOAD_TEMP_DIR_KEY)
                    .as_deref(),
                changed_root.to_str(),
                "the fixture must change the live config before cleanup",
            );
            assert_eq!(
                tokio::fs::read(Path::new(&unrelated).join("metadata"))
                    .await
                    .unwrap(),
                b"unrelated",
                "cleanup must not follow the changed config into an unrelated directory",
            );
        }
        assert_eq!(completed.lifecycle().token.get(), 1);
        for scratch_root in [main_root, root] {
            let attempt = task_token_temp_dir(Path::new(scratch_root), id, ProcessingToken::new(1));
            assert!(
                !Path::new(&attempt).exists(),
                "own attempt must be removed from {scratch_root}"
            );
            let parent = aster_forge_tasks::task_temp_dir(Path::new(scratch_root), id);
            if scratch_root == main_root {
                // Forge owns the queue temp root and removes the task directory once the task
                // is terminal, regardless of other token directories present.
                assert!(
                    !Path::new(&parent).exists(),
                    "Forge should remove its terminal task directory under {scratch_root}"
                );
                continue;
            }
            assert_eq!(
                Path::new(&parent).exists(),
                preserve_newer,
                "only empty task parents may be removed"
            );
            if preserve_newer {
                let newer =
                    task_token_temp_dir(Path::new(scratch_root), id, ProcessingToken::new(2));
                assert_eq!(
                    tokio::fs::read(Path::new(&newer).join("metadata"))
                        .await
                        .unwrap(),
                    b"newer"
                );
            }
        }
    }
    assert_eq!(
        rpc_calls.load(Ordering::SeqCst),
        7,
        "all success and failure paths must execute"
    );
    rpc_handle.stop(true).await;
    drop(scratch);
    assert!(
        !scratch_path.exists(),
        "including preserved token 2 test files"
    );
}

#[actix_web::test]
async fn test_offline_download_aria2_engine_imports_example_com_e2e() {
    let state = common::setup().await;
    let aria2 = start_aria2_context(&state.config.server.temp_dir).await;

    for (key, value) in [
        (
            OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY,
            r#"{"version":1,"engines":[{"kind":"aria2","enabled":true},{"kind":"builtin","enabled":false}]}"#,
        ),
        (OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY, aria2.rpc_url.as_str()),
        (
            OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY,
            aria2.rpc_secret.as_str(),
        ),
        (OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY, "5"),
        (OFFLINE_DOWNLOAD_ARIA2_SPLIT_KEY, "1"),
        (OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER_KEY, "1"),
        (OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES_KEY, "1048576"),
        (OFFLINE_DOWNLOAD_MAX_MB_PER_SEC_KEY, "0"),
        (OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS_KEY, "30"),
    ] {
        aster_drive::services::ops::config::set(&state, key, value, 1)
            .await
            .expect("offline download aria2 config should update");
    }

    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let req = test::TestRequest::post()
        .uri("/api/v1/tasks/offline-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "url": "https://example.com/",
            "filename": "aria2-example.html"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let created: Value = test::read_body_json(resp).await;
    let task_id = created["data"]["id"]
        .as_i64()
        .expect("created task id should exist");

    let stats = task::drain(&state)
        .await
        .expect("aria2 offline download task should drain");
    let task = find_task(&state, task_id).await;
    // This E2E intentionally downloads from the public Internet through a real
    // aria2 container. Local TUN/VPN/proxy DNS setups can rewrite example.com to
    // private, loopback, documentation, or other reserved ranges; AsterDrive's
    // SSRF guard correctly rejects those as "blocked address", so the test may
    // fail in that environment even though the aria2 integration is fine.
    let last_error = task_error(&task).map(ToOwned::to_owned);
    if stats.succeeded == 0
        && stats.failed == 1
        && last_error
            .as_deref()
            .is_some_and(|error| error.contains("blocked address"))
    {
        eprintln!("aria2 public-network E2E skipped: example.com resolves to a blocked address");
        return;
    }
    assert_eq!(
        stats.succeeded, 1,
        "aria2 E2E should succeed unless the local network maps example.com to a blocked address; last_error={last_error:?}"
    );
    assert_eq!(
        stats.failed, 0,
        "aria2 E2E failed; last_error={last_error:?}"
    );
    assert_eq!(stats.retried, 0);
    assert_eq!(
        drive_task_status(task.lifecycle().phase.status()),
        BackgroundTaskStatus::Succeeded
    );
    assert_eq!(
        task.display_name(),
        "Import aria2-example.html from link via aria2"
    );
    let runtime: Value = task
        .saved_state()
        .expect("saved task state should parse")
        .expect("aria2 task should persist its saved runtime state");
    assert!(
        runtime["aria2"]["gid"]
            .as_str()
            .is_some_and(|gid| !gid.is_empty()),
        "aria2 GID should be persisted in the saved runtime state"
    );
    assert!(
        runtime["aria2"]["processing_token"]
            .as_i64()
            .is_some_and(|token| token > 0),
        "aria2 saved runtime state should include the processing token"
    );

    let result = task_output::<OfflineDownloadTestKind>(&task)
        .expect("aria2 task should persist its result");
    assert_eq!(result["file_name"], "aria2-example.html");
    assert!(
        result["content_length"]
            .as_i64()
            .is_some_and(|length| length > 0)
    );
    assert!(
        result["sha256"]
            .as_str()
            .is_some_and(|sha256| sha256.len() == 64)
    );
    assert_eq!(result["download_engine"], "aria2");
    let file_id = result["file_id"]
        .as_i64()
        .expect("offline download result should include file_id");

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{file_id}/download"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let downloaded = test::read_body(resp).await;
    let downloaded = String::from_utf8_lossy(&downloaded);
    assert!(downloaded.contains("Example Domain"));

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let task_info: Value = test::read_body_json(resp).await;
    assert_eq!(task_info["data"]["status"], "succeeded");
    assert_eq!(
        task_info["data"]["presentation"]["title"]["code"],
        "task_name_offline_download_source_with_engine"
    );
    assert_eq!(
        task_info["data"]["presentation"]["title"]["params"]["engine"],
        "aria2"
    );
    assert!(
        task_info["data"].get("runtime_json").is_none(),
        "runtime_json is internal state and should not leak through TaskInfo"
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_processing_task_claimability_requires_explicit_lease_expiry() {
    // A processing row without a lease (imported from the legacy table) is
    // claimable at once: Forge treats the missing lease as already ended. The
    // heartbeat timestamp alone never makes a row claimable or blocked.
    let state = common::setup().await;
    let now = Utc::now();
    let processing_started_at = now - Duration::seconds(180);
    let no_lease =
        enqueue_test_task::<ArchiveCompressTestKind>(&state, "no-lease", Value::Null, None, None)
            .await;
    update_test_task(&state, no_lease, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(Alias::new("processing_started_at"), processing_started_at)
            .value(Alias::new("last_heartbeat_at"), now - Duration::seconds(5))
            .value(
                Alias::new("lease_expires_at"),
                None::<chrono::DateTime<Utc>>,
            );
    })
    .await;
    let with_lease =
        enqueue_test_task::<ArchiveCompressTestKind>(&state, "with-lease", Value::Null, None, None)
            .await;
    update_test_task(&state, with_lease, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(Alias::new("processing_started_at"), processing_started_at)
            .value(Alias::new("last_heartbeat_at"), now - Duration::seconds(5))
            .value(Alias::new("lease_expires_at"), now + Duration::seconds(60));
    })
    .await;

    let stats = task::dispatch_due(&state).await.unwrap();
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);

    let reclaimed = find_task(&state, no_lease).await;
    assert_eq!(
        drive_task_status(reclaimed.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    let fresh = find_task(&state, with_lease).await;
    assert_eq!(
        drive_task_status(fresh.lifecycle().phase.status()),
        BackgroundTaskStatus::Processing
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_processing_task_claimability_prefers_explicit_lease_expiry_when_present() {
    let state = common::setup().await;
    let now = Utc::now();

    let fresh_lease = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "fresh-lease",
        Value::Null,
        None,
        None,
    )
    .await;
    update_test_task(&state, fresh_lease, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(
                Alias::new("processing_started_at"),
                now - Duration::seconds(180),
            )
            .value(
                Alias::new("last_heartbeat_at"),
                now - Duration::seconds(120),
            )
            .value(Alias::new("lease_expires_at"), now + Duration::seconds(30));
    })
    .await;
    let expired_lease = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "expired-lease",
        Value::Null,
        None,
        None,
    )
    .await;
    update_test_task(&state, expired_lease, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(
                Alias::new("processing_started_at"),
                now - Duration::seconds(30),
            )
            .value(Alias::new("last_heartbeat_at"), now - Duration::seconds(5))
            .value(Alias::new("lease_expires_at"), now - Duration::seconds(1));
    })
    .await;

    let stats = task::dispatch_due(&state).await.unwrap();
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);

    let fresh = find_task(&state, fresh_lease).await;
    assert_eq!(
        drive_task_status(fresh.lifecycle().phase.status()),
        BackgroundTaskStatus::Processing
    );
    let expired = find_task(&state, expired_lease).await;
    assert_eq!(
        drive_task_status(expired.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(expired.lifecycle().token.get(), 2);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_reclaimed_processing_task_clears_heartbeat_and_lease_on_finish() {
    let state = common::setup().await;
    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "heartbeat-test",
        Value::Null,
        None,
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(
                Alias::new("processing_started_at"),
                now - Duration::seconds(30),
            )
            .value(Alias::new("last_heartbeat_at"), now - Duration::seconds(30))
            .value(
                Alias::new("lease_expires_at"),
                None::<chrono::DateTime<Utc>>,
            )
            .value(Alias::new("next_run_at"), now - Duration::seconds(120));
    })
    .await;
    // Forge owns lease renewal; a row without a live lease is claimed, runs
    // and ends the attempt, clearing the heartbeat and lease columns.
    let stats = task::drain(&state).await.unwrap();
    assert_eq!(stats.claimed, 1, "claimable task should be claimed");

    let row = state
        .writer_db()
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT status, last_heartbeat_at, lease_expires_at, processing_token FROM aster_forge_tasks WHERE id = ?",
            [task_id.into()],
        ))
        .await
        .unwrap()
        .expect("task row should exist");
    let status: String = row.try_get_by_index(0).unwrap();
    let last_heartbeat_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(1).unwrap();
    let lease_expires_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(2).unwrap();
    let token: i64 = row.try_get_by_index(3).unwrap();
    assert_eq!(status, "failed");
    assert_eq!(token, 2);
    assert!(
        last_heartbeat_at.is_none(),
        "a finished task keeps no heartbeat"
    );
    assert!(lease_expires_at.is_none(), "a finished task keeps no lease");
}

#[actix_web::test]
async fn test_outcome_writes_atomically_fence_cancellation_and_processing_token() {
    // Forge's lifecycle owns task outcome writes: a failure or release with a
    // stale processing token, or while a cancellation is requested, must not
    // overwrite the committed state.
    let state = common::setup().await;
    let pending = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "canceled-before-claim",
        Value::Null,
        None,
        None,
    )
    .await;
    let cancelled = state.task_queue().find(pending).await.unwrap().unwrap();
    assert_eq!(
        drive_task_status(cancelled.lifecycle().phase.status()),
        BackgroundTaskStatus::Pending
    );
    let outcome = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        state.task_queue().cancel_in(txn, pending).await
    })
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        aster_forge_tasks::CancelOutcome::Requested(_)
    ));
    let stats = task::drain(&state).await.unwrap();
    assert_eq!(stats.canceled, 1);
    let cancelled = state.task_queue().find(pending).await.unwrap().unwrap();
    assert_eq!(
        drive_task_status(cancelled.lifecycle().phase.status()),
        BackgroundTaskStatus::Canceled
    );
    assert_eq!(cancelled.lifecycle().token.get(), 1);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_processing_token_fences_stale_worker_updates_after_reclaim() {
    let state = common::setup().await;
    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "fencing-test",
        serde_json::json!({
            "file_ids": [],
            "folder_ids": [],
            "archive_name": "fencing.zip",
            "target_folder_id": null
        }),
        None,
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(
                Alias::new("processing_started_at"),
                now - Duration::seconds(180),
            )
            .value(
                Alias::new("last_heartbeat_at"),
                now - Duration::seconds(120),
            )
            .value(Alias::new("lease_expires_at"), now - Duration::seconds(1));
    })
    .await;

    let stats = task::drain(&state).await.unwrap();
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(stored.lifecycle().token.get(), 2);
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_dispatch_due_reclaims_stale_processing_task_with_new_token() {
    let state = common::setup().await;
    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "stale-dispatch-test",
        serde_json::json!({
            "file_ids": [],
            "folder_ids": [],
            "archive_name": "stale-dispatch.zip",
            "target_folder_id": null
        }),
        Some(1),
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 4_i64)
            .value(
                Alias::new("processing_started_at"),
                now - Duration::seconds(180),
            )
            .value(
                Alias::new("last_heartbeat_at"),
                now - Duration::seconds(120),
            )
            .value(Alias::new("lease_expires_at"), now - Duration::seconds(1));
    })
    .await;

    let stats = task::dispatch_due(&state)
        .await
        .expect("dispatch should reclaim stale processing task");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(stored.lifecycle().token.get(), 5);
    assert_eq!(stored.lifecycle().attempts, 1);
    assert_eq!(
        stored.failure_retry(),
        Some(aster_forge_tasks::TaskFailureRetry::Never)
    );
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
    assert!(stored.error().is_some());
    let row = state
        .writer_db()
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT processing_started_at, last_heartbeat_at FROM aster_forge_tasks WHERE id = ?",
            [task_id.into()],
        ))
        .await
        .unwrap()
        .expect("task row should exist");
    let processing_started_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(0).unwrap();
    let last_heartbeat_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(1).unwrap();
    assert!(processing_started_at.is_none());
    assert!(last_heartbeat_at.is_none());
}

#[actix_web::test]
async fn test_dispatch_pass_respects_thumbnail_capacity() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY_KEY,
        "5",
    ));

    for index in 0..5 {
        enqueue_test_task::<ThumbnailGenerateTestKind>(
            &state,
            &format!("thumbnail-fast-continue-{index}"),
            serde_json::json!({}),
            None,
            None,
        )
        .await;
    }

    let stats = task::drain(&state)
        .await
        .expect("dispatch should process the thumbnail lane backlog");

    assert_eq!(stats.claimed, 5);
    assert_eq!(stats.failed, 5);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.succeeded, 0);
}

#[actix_web::test]
async fn test_dispatch_pass_respects_archive_capacity_with_backlog() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY_KEY,
        "2",
    ));

    for index in 0..3 {
        enqueue_test_task::<ArchiveCompressTestKind>(
            &state,
            &format!("archive-fast-continue-backlog-{index}"),
            serde_json::json!({}),
            None,
            None,
        )
        .await;
    }

    // Forge's run_due claims in batches bounded by the archive lane's two
    // local slots and repeats until the queue is idle, so the backlog drains.
    let stats = task::dispatch_due(&state)
        .await
        .expect("dispatch should process the archive backlog");

    assert_eq!(stats.claimed, 3);
    assert_eq!(stats.failed, 3);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.succeeded, 0);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_blob_maintenance_integrity_check_reports_missing_and_size_mismatch() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-integrity.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let healthy_blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let now = Utc::now();
    let missing_blob = file_blob::ActiveModel {
        hash: Set("missing-integrity-hash".to_string()),
        size: Set(12),
        policy_id: Set(healthy_blob.policy_id),
        storage_path: Set(Some("admin-maintenance/missing.bin".to_string())),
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
    .expect("missing blob should insert");
    let mismatch_blob = file_blob::ActiveModel {
        hash: Set("mismatch-integrity-hash".to_string()),
        size: Set(999),
        policy_id: Set(healthy_blob.policy_id),
        storage_path: Set(healthy_blob.storage_path.clone()),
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
    .expect("mismatch blob should insert");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "integrity_check",
            "blob_ids": [healthy_blob.id, missing_blob.id, mismatch_blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    let task = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(task.lifecycle().phase.status()),
        BackgroundTaskStatus::Succeeded
    );
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["action"], "integrity_check");
    assert_eq!(result["scanned_blobs"], 3);
    assert_eq!(result["checked_objects"], 3);
    assert_eq!(result["missing_objects"], 1);
    assert_eq!(result["size_mismatches"], 1);
    assert_eq!(result["ref_counts_fixed"], 0);
    assert_eq!(result["orphan_blobs_deleted"], 0);
}

#[actix_web::test]
async fn test_blob_maintenance_uses_uncached_driver_without_replacing_existing_handles() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-driver-release.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let policy = policy_repo::find_by_id(state.writer_db(), blob.policy_id)
        .await
        .expect("blob policy should load");
    let driver_before = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve before maintenance");
    assert!(
        driver_before
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .expect("old driver should read object before maintenance")
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "integrity_check",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    let driver_after = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve after maintenance");
    assert!(
        std::sync::Arc::ptr_eq(&driver_before, &driver_after),
        "blob maintenance must not evict or replace an existing cached driver"
    );
    assert!(
        driver_before
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .expect("old Arc handle should remain usable after registry invalidation"),
        "registry invalidation must not break in-flight users that already cloned the driver"
    );
    assert!(
        driver_after
            .exists(blob.storage_path_for_connector().expect("stored blob path"))
            .await
            .expect("cached driver should read object after maintenance"),
        "cached driver should keep working after maintenance"
    );
}

#[actix_web::test]
async fn test_blob_maintenance_reuses_existing_shared_driver_cache() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-driver-cache-hit.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let counting_driver = Arc::new(MetadataCountingDriver::default());
    state
        .driver_registry
        .insert_for_test(blob.policy_id, counting_driver.clone());

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "integrity_check",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        counting_driver.metadata_calls(),
        1,
        "maintenance should reuse an already-cached shared driver Arc"
    );
}

#[actix_web::test]
async fn test_blob_maintenance_keeps_cached_policy_drivers_stable() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-driver-release-one-policy.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let touched_policy = policy_repo::find_by_id(state.writer_db(), blob.policy_id)
        .await
        .expect("blob policy should load");
    let untouched_policy_root = std::env::temp_dir().join(format!(
        "asterdrive-untouched-policy-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&untouched_policy_root)
        .expect("untouched policy root should be created");
    let untouched_policy = aster_drive::services::storage_policy::policy::create(
        &state,
        aster_drive::services::storage_policy::policy::CreateStoragePolicyInput {
            name: "Untouched maintenance policy".to_string(),
            connection: common::local_connection(
                untouched_policy_root.to_string_lossy().into_owned(),
            ),
            max_file_size: 0,
            chunk_size: Some(0),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect("untouched policy should be created through connector service");
    let untouched_policy = policy_repo::find_by_id(state.writer_db(), untouched_policy.id)
        .await
        .expect("untouched policy should be queryable");

    let touched_driver_before = state
        .driver_registry
        .get_driver(&touched_policy)
        .expect("touched driver should resolve before maintenance");
    let untouched_driver_before = state
        .driver_registry
        .get_driver(&untouched_policy)
        .expect("untouched driver should resolve before maintenance");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "integrity_check",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    let touched_driver_after = state
        .driver_registry
        .get_driver(&touched_policy)
        .expect("touched driver should be recreated after maintenance");
    let untouched_driver_after = state
        .driver_registry
        .get_driver(&untouched_policy)
        .expect("untouched driver should still resolve after maintenance");

    assert!(
        std::sync::Arc::ptr_eq(&touched_driver_before, &touched_driver_after),
        "maintenance should leave existing cached drivers in place"
    );
    assert!(
        std::sync::Arc::ptr_eq(&untouched_driver_before, &untouched_driver_after),
        "maintenance must not evict drivers for policies it did not touch"
    );
}

#[actix_web::test]
async fn test_blob_maintenance_integrity_check_does_not_warm_shared_driver_cache() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-driver-cache-cold.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let policy = policy_repo::find_by_id(state.writer_db(), blob.policy_id)
        .await
        .expect("blob policy should load");
    state.driver_registry.invalidate(policy.id);
    assert!(
        !state.driver_registry.has_cached_driver_for_test(policy.id),
        "test must start with a cold shared driver cache"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "integrity_check",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);
    assert!(
        !state.driver_registry.has_cached_driver_for_test(policy.id),
        "blob maintenance should use task-local drivers instead of warming the shared driver cache"
    );

    let driver_after = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should be built on demand after maintenance");
    let driver_again = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should be cached after explicit registry access");
    assert!(
        std::sync::Arc::ptr_eq(&driver_after, &driver_again),
        "maintenance should not pre-warm the shared cache; explicit access should create the first cached driver"
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_blob_maintenance_orphan_cleanup_does_not_warm_shared_driver_cache() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .expect("default policy query should succeed")
        .expect("default policy should exist");
    let blob_path = format!("admin-maintenance/cache-cold-{}.txt", uuid::Uuid::new_v4());
    let driver = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve for fixture setup");
    driver
        .put(&blob_path, b"orphan")
        .await
        .expect("orphan object should be written");
    let now = Utc::now();
    let blob = file_blob::ActiveModel {
        hash: Set(format!("orphan-cache-cold-{}", uuid::Uuid::new_v4())),
        size: Set(6),
        policy_id: Set(policy.id),
        storage_path: Set(Some(blob_path)),
        ref_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("orphan blob should insert");
    state.driver_registry.invalidate(policy.id);
    assert!(
        !state.driver_registry.has_cached_driver_for_test(policy.id),
        "test must start with a cold shared driver cache"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "orphan_cleanup",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);
    assert!(
        !state.driver_registry.has_cached_driver_for_test(policy.id),
        "orphan cleanup should delete through task-local drivers, not the shared cache"
    );
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), blob.id)
            .await
            .is_err(),
        "orphan blob row should be deleted"
    );
}

#[actix_web::test]
async fn test_blob_maintenance_empty_scan_keeps_untouched_cached_driver() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .expect("default policy query should succeed")
        .expect("default policy should exist");
    let driver_before = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve before empty maintenance");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "ref_count_reconcile"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("empty blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    let driver_after = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should still resolve after empty maintenance");
    assert!(
        std::sync::Arc::ptr_eq(&driver_before, &driver_after),
        "empty maintenance should not evict storage drivers it did not touch"
    );
}

#[actix_web::test]
async fn test_blob_maintenance_ref_count_reconcile_fixes_current_and_version_refs() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-reconcile.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let mut blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load")
        .into_active_model();
    blob.ref_count = Set(7);
    let blob = blob
        .update(state.writer_db())
        .await
        .expect("blob ref_count should update");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "ref_count_reconcile",
            "blob_ids": [blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    let fixed = file_repo::find_blob_by_id(state.writer_db(), blob.id)
        .await
        .expect("blob should remain");
    assert_eq!(fixed.ref_count, 1);
    let task = latest_task_of_kind(&state, "blob_maintenance").await;
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["action"], "ref_count_reconcile");
    assert_eq!(result["ref_counts_fixed"], 1);
    assert_eq!(result["orphan_blobs_deleted"], 0);
}

#[actix_web::test]
async fn test_blob_maintenance_ref_count_reconcile_without_targets_scans_all_blobs() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let first_file_id = upload_test_file_named!(app, token, "blob-reconcile-all-a.txt");
    let second_file_id = upload_test_file_named!(app, token, "blob-reconcile-all-b.txt");
    let first_file = file_repo::find_by_id(state.writer_db(), first_file_id)
        .await
        .expect("first uploaded file should load");
    let second_file = file_repo::find_by_id(state.writer_db(), second_file_id)
        .await
        .expect("second uploaded file should load");

    for blob_id in [first_file.blob_id, second_file.blob_id] {
        let mut blob = file_repo::find_blob_by_id(state.writer_db(), blob_id)
            .await
            .expect("uploaded blob should load")
            .into_active_model();
        blob.ref_count = Set(9);
        blob.update(state.writer_db())
            .await
            .expect("blob ref_count should update");
    }

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "ref_count_reconcile"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    for blob_id in [first_file.blob_id, second_file.blob_id] {
        let fixed = file_repo::find_blob_by_id(state.writer_db(), blob_id)
            .await
            .expect("blob should remain");
        assert_eq!(fixed.ref_count, 1);
    }

    let task = latest_task_of_kind(&state, "blob_maintenance").await;
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["action"], "ref_count_reconcile");
    assert_eq!(result["scanned_blobs"], 2);
    assert_eq!(result["ref_counts_fixed"], 2);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_blob_maintenance_orphan_cleanup_removes_unreferenced_blob_only() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "blob-orphan-keep.txt");
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .expect("uploaded file should load");
    let referenced_blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .expect("uploaded blob should load");
    let policy = state
        .policy_snapshot
        .get_policy_or_err(referenced_blob.policy_id)
        .expect("default policy should load");
    let driver = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve");
    let orphan_path = "admin-maintenance/orphan-cleanup.txt";
    driver
        .put(orphan_path, b"orphan content")
        .await
        .expect("orphan object should be stored");
    let now = Utc::now();
    let orphan_blob = file_blob::ActiveModel {
        hash: Set("orphan-cleanup-hash".to_string()),
        size: Set(14),
        policy_id: Set(referenced_blob.policy_id),
        storage_path: Set(Some(orphan_path.to_string())),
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
    .expect("orphan blob should insert");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "orphan_cleanup",
            "blob_ids": [orphan_blob.id, referenced_blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = task::drain(&state)
        .await
        .expect("blob maintenance task should drain");
    assert_eq!(stats.succeeded, 1);
    assert_eq!(stats.failed, 0);

    assert!(
        matches!(
            file_repo::find_blob_by_id(state.writer_db(), orphan_blob.id).await,
            Err(aster_drive::errors::AsterError::RecordNotFound(_))
        ),
        "orphan blob row should be deleted"
    );
    assert!(
        !driver
            .exists(orphan_path)
            .await
            .expect("orphan object existence should be checkable"),
        "orphan object should be deleted"
    );
    assert!(
        file_repo::find_blob_by_id(state.writer_db(), referenced_blob.id)
            .await
            .is_ok(),
        "referenced blob should remain"
    );

    let task = latest_task_of_kind(&state, "blob_maintenance").await;
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["action"], "orphan_cleanup");
    assert_eq!(result["ref_counts_fixed"], 0);
    assert_eq!(result["orphan_blobs_deleted"], 1);
    assert_eq!(result["skipped_blobs"], 1);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_keeps_terminal_task_records() {
    let state = common::setup().await;
    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "expired-task",
        Value::Null,
        None,
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "succeeded")
            .value(Alias::new("progress_current"), 1_i64)
            .value(Alias::new("status_text"), "finished")
            .value(Alias::new("started_at"), now - Duration::hours(48))
            .value(Alias::new("finished_at"), now - Duration::hours(48))
            .value(Alias::new("created_at"), now - Duration::hours(48))
            .value(Alias::new("updated_at"), now - Duration::hours(48));
    })
    .await;

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    std::fs::create_dir_all(&task_temp_dir).expect("task temp dir should be created");
    std::fs::write(task_temp_dir.join("artifact.tmp"), b"expired")
        .expect("task temp artifact should be written");

    let cleaned = task::cleanup_expired(&state)
        .await
        .expect("task cleanup should succeed");
    assert_eq!(cleaned, 1);
    assert!(
        !task_temp_dir.exists(),
        "expired task temp dir should be removed"
    );

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Succeeded
    );

    let cleaned_again = task::cleanup_expired(&state)
        .await
        .expect("repeated task cleanup should still succeed");
    assert_eq!(cleaned_again, 0);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cleanup_expired_scans_offline_download_temp_dir() {
    let state = common::setup().await;
    let custom_temp_root = std::env::temp_dir().join(format!(
        "aster-drive-offline-task-cleanup-{}",
        aster_forge_utils::id::new_uuid()
    ));
    let custom_temp_root = custom_temp_root.to_string_lossy().to_string();
    state.runtime_config.apply(common::system_config_model(
        OFFLINE_DOWNLOAD_TEMP_DIR_KEY,
        &custom_temp_root,
    ));

    let now = Utc::now();
    let task_id = enqueue_test_task::<OfflineDownloadTestKind>(
        &state,
        "expired-offline-download",
        serde_json::json!({}),
        None,
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "failed")
            .value(Alias::new("attempt_count"), 1_i32)
            .value(Alias::new("status_text"), "failed")
            .value(Alias::new("started_at"), now - Duration::hours(48))
            .value(Alias::new("finished_at"), now - Duration::hours(48))
            .value(Alias::new("error_code"), "failed")
            .value(Alias::new("last_error"), "failed")
            .value(Alias::new("failure_retry"), "manual")
            .value(Alias::new("created_at"), now - Duration::hours(48))
            .value(Alias::new("updated_at"), now - Duration::hours(48));
    })
    .await;

    let task_temp_dir = aster_forge_tasks::task_temp_dir(Path::new(&custom_temp_root), task_id);
    std::fs::create_dir_all(&task_temp_dir).expect("offline download temp dir should be created");
    std::fs::write(task_temp_dir.join("source"), b"expired")
        .expect("offline download temp artifact should be written");

    let cleaned = task::cleanup_expired(&state)
        .await
        .expect("task cleanup should succeed");
    assert_eq!(cleaned, 1);
    assert!(
        !task_temp_dir.exists(),
        "offline download temp dir should be removed from custom root"
    );

    let _ = std::fs::remove_dir_all(&custom_temp_root);
}

#[actix_web::test]
async fn test_dispatch_due_marks_manual_retryable_task_failed_without_auto_retry() {
    let state = common::setup().await;
    let task_id = enqueue_test_task::<StoragePolicyForcedPurgeTestKind>(
        &state,
        "forced purge missing policy",
        serde_json::json!({
            "policy_id": 999_999,
            "policy_name": "missing-policy",
            "policy_updated_at": "2026-01-01T00:00:00Z",
            "impact_digest": "digest",
            "reason": "retry authority fixture",
        }),
        None,
        None,
    )
    .await;

    let stats = task::dispatch_due(&state)
        .await
        .expect("dispatch should succeed");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(stored.lifecycle().attempts, 1);
    assert_eq!(
        stored.failure_retry(),
        Some(aster_forge_tasks::TaskFailureRetry::Manual)
    );
    assert!(stored.lifecycle().phase.finished_at().is_some());
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
    assert!(stored.error().is_some());
    let row = state
        .writer_db()
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT processing_started_at, last_heartbeat_at FROM aster_forge_tasks WHERE id = ?",
            [task_id.into()],
        ))
        .await
        .unwrap()
        .expect("task row should exist");
    let processing_started_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(0).unwrap();
    let last_heartbeat_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(1).unwrap();
    assert!(processing_started_at.is_none());
    assert!(last_heartbeat_at.is_none());
}

#[actix_web::test]
async fn test_dispatch_due_marks_task_failed_after_max_attempts() {
    let state = common::setup().await;
    let task_id = enqueue_test_task::<StoragePolicyForcedPurgeTestKind>(
        &state,
        "forced purge exhausted attempts",
        serde_json::json!({
            "policy_id": 999_998,
            "policy_name": "missing-policy",
            "policy_updated_at": "2026-01-01T00:00:00Z",
            "impact_digest": "digest",
            "reason": "attempt budget fixture",
        }),
        None,
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query.value(Alias::new("attempt_count"), 2);
    })
    .await;

    let stats = task::dispatch_due(&state)
        .await
        .expect("dispatch should succeed");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(stored.lifecycle().attempts, 3);
    assert_eq!(
        stored.failure_retry(),
        Some(aster_forge_tasks::TaskFailureRetry::Manual)
    );
    assert!(stored.lifecycle().phase.finished_at().is_some());
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
    assert!(stored.error().is_some());
    let row = state
        .writer_db()
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT processing_started_at, last_heartbeat_at FROM aster_forge_tasks WHERE id = ?",
            [task_id.into()],
        ))
        .await
        .unwrap()
        .expect("task row should exist");
    let processing_started_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(0).unwrap();
    let last_heartbeat_at: Option<chrono::DateTime<Utc>> = row.try_get_by_index(1).unwrap();
    assert!(processing_started_at.is_none());
    assert!(last_heartbeat_at.is_none());
}

#[actix_web::test]
async fn test_dispatch_due_marks_undecodable_payload_task_failed_without_auto_retry() {
    let state = common::setup().await;
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "undecodable payload",
        Value::Null,
        None,
        None,
    )
    .await;

    let stats = task::dispatch_due(&state)
        .await
        .expect("dispatch should succeed");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(stored.lifecycle().attempts, 1);
    assert_eq!(
        stored.failure_retry(),
        Some(aster_forge_tasks::TaskFailureRetry::Never)
    );
    assert!(stored.lifecycle().phase.finished_at().is_some());
    assert!(stored.error().is_some());
}

#[actix_web::test]
async fn test_personal_archive_stream_preserves_empty_folders() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "taskowner",
        "taskowner@example.com",
        "password123"
    );
    let token = login_user!(app, "taskowner", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "bundle", "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let bundle_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "docs", "parent_id": bundle_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let docs_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "empty", "parent_id": bundle_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, _body) = multipart_request!(
        app,
        &format!("/api/v1/files?folder_id={docs_id}"),
        &token,
        "note.txt",
        "hello from archive task",
    );
    assert_eq!(status, 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [],
            "folder_ids": [bundle_id],
            "archive_name": "bundle-export"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let download_path = read_archive_download_path(&body);

    let req = test::TestRequest::get()
        .uri(&download_path)
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = assert_response_status(
        test::call_service(&app, req).await,
        actix_web::http::StatusCode::OK,
    )
    .await;
    assert_eq!(
        resp.headers()
            .get("Content-Type")
            .and_then(|value| value.to_str().ok()),
        Some("application/zip")
    );
    assert_eq!(
        resp.headers()
            .get("Content-Disposition")
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename*=UTF-8''bundle%2Dexport.zip")
    );
    let zip_bytes = test::read_body(resp).await;
    let names = zip_entry_names(&zip_bytes);
    assert_eq!(
        names,
        vec![
            "bundle/",
            "bundle/docs/",
            "bundle/docs/note.txt",
            "bundle/empty/",
        ]
    );
    assert_eq!(
        read_zip_entry_text(&zip_bytes, "bundle/docs/note.txt"),
        "hello from archive task"
    );
}

#[actix_web::test]
async fn test_personal_archive_stream_marks_chinese_names_as_utf8() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "utf8zip",
        "utf8zip@example.com",
        "password123"
    );
    let token = login_user!(app, "utf8zip", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "资料", "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let folder_id = body["data"]["id"].as_i64().unwrap();

    let (status, _body) = multipart_request!(
        app,
        &format!("/api/v1/files?folder_id={folder_id}"),
        &token,
        "说明.txt",
        "中文 archive payload",
    );
    assert_eq!(status, 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [],
            "folder_ids": [folder_id],
            "archive_name": "中文导出"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let download_path = read_archive_download_path(&body);

    let req = test::TestRequest::get()
        .uri(&download_path)
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = assert_response_status(
        test::call_service(&app, req).await,
        actix_web::http::StatusCode::OK,
    )
    .await;
    assert_eq!(
        resp.headers()
            .get("Content-Disposition")
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87%E5%AF%BC%E5%87%BA.zip")
    );
    let zip_bytes = test::read_body(resp).await;
    let names = zip_entry_names(&zip_bytes);
    assert_eq!(names, vec!["资料/", "资料/说明.txt"]);
    assert_eq!(
        read_zip_entry_text(&zip_bytes, "资料/说明.txt"),
        "中文 archive payload"
    );

    let flags = zip_central_entry_flags(&zip_bytes);
    assert_eq!(flags.len(), 2);
    for (name, flag) in flags {
        assert_ne!(
            flag & 0x0800,
            0,
            "ZIP entry {name} should set the UTF-8 filename flag"
        );
    }
}

#[actix_web::test]
async fn test_team_archive_stream_is_scoped_to_team_routes() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "teamowner",
        "teamowner@example.com",
        "password123"
    );
    let token = login_user!(app, "teamowner", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "Ops Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let (status, body) = multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &token,
        "team.txt",
        "team archive payload",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/batch/archive-download"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "ops-export"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let download_path = read_archive_download_path(&body);

    let req = test::TestRequest::get()
        .uri(&download_path)
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = assert_response_status(
        test::call_service(&app, req).await,
        actix_web::http::StatusCode::OK,
    )
    .await;
    let zip_bytes = test::read_body(resp).await;
    assert_eq!(zip_entry_names(&zip_bytes), vec!["team.txt"]);
    assert_eq!(
        read_zip_entry_text(&zip_bytes, "team.txt"),
        "team archive payload"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "should-fail"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn test_personal_archive_compress_task_creates_workspace_file() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "compressor",
        "compressor@example.com",
        "password123"
    );
    let token = login_user!(app, "compressor", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "bundle", "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let bundle_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "docs", "parent_id": bundle_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let docs_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "empty", "parent_id": bundle_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, _body) = multipart_request!(
        app,
        &format!("/api/v1/files?folder_id={docs_id}"),
        &token,
        "note.txt",
        "hello from archive compress task",
    );
    assert_eq!(status, 201);

    let mut wakeup = state.task_queue().wakeup().observe();
    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [],
            "folder_ids": [bundle_id],
            "archive_name": "bundle-export"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(
        wakeup.take(),
        "archive task creation should wake the queue consumers"
    );
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();
    assert_eq!(
        body["data"]["max_attempts"], 3,
        "Forge handlers expose their fixed attempt budget"
    );
    assert_task_steps(
        &body,
        &[
            ("waiting", "active"),
            ("prepare_sources", "pending"),
            ("build_archive", "pending"),
            ("store_result", "pending"),
        ],
    );

    let stats = aster_drive::services::task::drain(state.get_ref())
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "succeeded");
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("prepare_sources", "succeeded"),
            ("build_archive", "succeeded"),
            ("store_result", "succeeded"),
        ],
    );

    let result = read_task_result(&body);
    assert_eq!(result["kind"], "archive_compress");
    let archive_file_id = result["target_file_id"].as_i64().unwrap();
    assert_eq!(result["target_folder_id"], Value::Null);
    assert_eq!(result["target_path"], "/bundle-export.zip");
    let steps = body["data"]["steps"].as_array().unwrap();
    for (key, detail) in [
        ("waiting", "Worker claimed task"),
        ("prepare_sources", "Archive sources are ready"),
        ("build_archive", "Archive file created"),
        ("store_result", "Archive is ready"),
    ] {
        let step = steps.iter().find(|step| step["key"] == key).unwrap();
        assert_eq!(
            step["detail"], detail,
            "normal completion must preserve {key} detail"
        );
    }

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{archive_file_id}/download"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = assert_response_status(
        test::call_service(&app, req).await,
        actix_web::http::StatusCode::OK,
    )
    .await;
    let zip_bytes = test::read_body(resp).await;
    assert_eq!(
        zip_entry_names(&zip_bytes),
        vec![
            "bundle/",
            "bundle/docs/",
            "bundle/docs/note.txt",
            "bundle/empty/",
        ]
    );
    assert_eq!(
        read_zip_entry_text(&zip_bytes, "bundle/docs/note.txt"),
        "hello from archive compress task"
    );
}

#[actix_web::test]
async fn test_archive_compress_disabled_rejects_personal_task_without_creating_record() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    aster_drive::services::ops::config::set(&state, "archive_compress_enabled", "false", 1)
        .await
        .expect("archive compress enabled config should update");
    let (token, _) = register_and_login!(app);

    let (status, body) = multipart_request!(app, "/api/v1/files", &token, "source.txt", "payload");
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "disabled"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "archive_compress.disabled");
    assert_eq!(count_tasks_of_kind(&state, "archive_compress").await, 0);

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [9_999_999],
            "folder_ids": [],
            "archive_name": "disabled-before-lookup"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "archive_compress.disabled");
    assert_eq!(count_tasks_of_kind(&state, "archive_compress").await, 0);
}

#[actix_web::test]
async fn test_archive_compress_disabled_rejects_team_task_without_creating_record() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    aster_drive::services::ops::config::set(
        state.get_ref(),
        "archive_compress_enabled",
        "false",
        1,
    )
    .await
    .expect("archive compress enabled config should update");

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "teamcompressor",
        "teamcompressor@example.com",
        "password123"
    );
    let token = login_user!(app, "teamcompressor", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "Archive Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let (status, body) = multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &token,
        "team-source.txt",
        "payload",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/batch/archive-compress"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "team-disabled"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "archive_compress.disabled");
    assert_eq!(count_tasks_of_kind(&state, "archive_compress").await, 0);
}

#[actix_web::test]
async fn test_archive_compress_task_keeps_long_conflict_copy_name_within_limit() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let long_folder_name = "a".repeat(255);
    let initial_archive_name = format!("{}.zip", "a".repeat(251));
    let expected_copy_name = format!("{} (1).zip", "a".repeat(247));
    let expected_display_name = format!("Compress {initial_archive_name}");

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": initial_archive_name, "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": long_folder_name, "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let folder_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [],
            "folder_ids": [folder_id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_expanded_task_display_name(&body, &expected_display_name, "archive compress");
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "succeeded");

    let result = read_task_result(&body);
    assert_eq!(result["target_file_name"], expected_copy_name);
    assert_eq!(
        result["target_file_name"].as_str().unwrap().len(),
        255,
        "copy archive name should stay within common filesystem component limits"
    );
}

#[actix_web::test]
async fn test_archive_compress_task_rejects_expanded_selection_too_large() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    aster_drive::services::ops::config::set(&state, "archive_build_max_entries", "2", 1)
        .await
        .expect("archive build max entries config should update");
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "many", "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let folder_id = body["data"]["id"].as_i64().unwrap();

    for index in 0..2 {
        let (status, _body) = multipart_request!(
            app,
            &format!("/api/v1/files?folder_id={folder_id}"),
            &token,
            &format!("file-{index}.txt"),
            "payload",
        );
        assert_eq!(status, 201);
    }

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [],
            "folder_ids": [folder_id],
            "archive_name": "too-many"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("expands to 3 entries"),
        "expanded selection entry limit should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_compress_task_rejects_quota_before_building_archive() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let (status, body) = multipart_request!(app, "/api/v1/files", &token, "source.txt", "payload");
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");
    common::set_test_user_quota(state.writer_db(), owner.id, owner.storage_used).await;

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "quota-fail"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["can_retry"], true);
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("prepare_sources", "failed"),
            ("build_archive", "pending"),
            ("store_result", "pending"),
        ],
    );
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("quota"),
        "quota fast-fail should be surfaced"
    );

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    assert!(
        !std::path::Path::new(&task_temp_dir).exists(),
        "failed archive compress task should not leave temp dir"
    );
}

#[actix_web::test]
async fn test_archive_download_rejects_expanded_selection_source_too_large() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    aster_drive::services::ops::config::set(&state, "archive_build_max_total_source_bytes", "4", 1)
        .await
        .expect("archive build source size config should update");
    let (token, _) = register_and_login!(app);

    let (status, body) = multipart_request!(app, "/api/v1/files", &token, "large.txt", "12345");
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "source-limit"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .expect("error response should have msg")
            .contains("source size"),
        "source-size limit should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_download_rejects_estimated_output_too_large() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    aster_drive::services::ops::config::set(&state, "archive_build_max_temp_bytes", "100", 1)
        .await
        .expect("archive build temp size config should update");
    let (token, _) = register_and_login!(app);

    let (status, body) = multipart_request!(app, "/api/v1/files", &token, "tiny.txt", "1");
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/batch/archive-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "file_ids": [file_id],
            "folder_ids": [],
            "archive_name": "temp-limit"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .expect("error response should have msg")
            .contains("estimated output size"),
        "estimated output-size limit should be surfaced"
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn manual_retry_of_administrative_task_rechecks_current_authority() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (_initial_token, _) = register_and_login!(app);
    let actor_id = common::create_test_account_via_api(
        &app,
        state.writer_db(),
        &state.mail_sender,
        "formeradmin",
        "formeradmin@example.test",
        "password123",
    )
    .await;
    let actor = aster_drive::db::repository::user_repo::find_by_id(
        state.writer_db(),
        state.account_store(),
        actor_id,
    )
    .await
    .unwrap();
    set_user_role(&state, actor.id, aster_drive_model::types::UserRole::Admin).await;
    let token = login_user!(app, "formeradmin", "password123");
    let now = Utc::now();
    let task_id = enqueue_test_task::<StoragePolicyForcedPurgeTestKind>(
        &state,
        "retry-bundle.zip",
        serde_json::json!({
            "policy_id": 1,
            "policy_name": "Lost policy",
            "policy_updated_at": now,
            "impact_digest": "fixture-digest",
            "reason": "fixture confirmation",
        }),
        Some(actor.id),
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "failed")
            .value(Alias::new("attempt_count"), 1)
            .value(Alias::new("next_run_at"), now - Duration::seconds(1))
            .value(Alias::new("started_at"), now - Duration::minutes(2))
            .value(Alias::new("finished_at"), now - Duration::minutes(1))
            .value(Alias::new("error_code"), "failed")
            .value(Alias::new("last_error"), "transient failure")
            .value(Alias::new("failure_retry"), "manual")
            .value(Alias::new("updated_at"), now - Duration::minutes(1));
    })
    .await;

    set_user_role(&state, actor.id, aster_drive_model::types::UserRole::User).await;
    let before = find_task(&state, task_id).await;
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/api/v1/tasks/{}/retry", task_id))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request(),
    )
    .await;
    assert_eq!(
        response.status(),
        403,
        "creator ownership must not retain administrator authority"
    );
    let body: Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "auth.admin_required");
    assert_eq!(
        find_task(&state, task_id).await,
        before,
        "denied retry must not reset task state, lease, attempts or timestamps"
    );
    set_user_role(&state, actor.id, aster_drive_model::types::UserRole::Admin).await;
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/api/v1/tasks/{}/retry", task_id))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request(),
    )
    .await;
    assert_eq!(
        response.status(),
        200,
        "current administrator retains explicit retry authority"
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_retry_task_uses_forge_kind_max_attempts() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");

    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "retry-bundle.zip",
        serde_json::json!({
            "file_ids": [],
            "folder_ids": [],
            "archive_name": "retry-bundle.zip",
            "target_folder_id": null,
        }),
        Some(owner.id),
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "failed")
            .value(Alias::new("attempt_count"), 1)
            .value(Alias::new("next_run_at"), now - Duration::seconds(1))
            .value(Alias::new("started_at"), now - Duration::minutes(2))
            .value(Alias::new("finished_at"), now - Duration::minutes(1))
            .value(Alias::new("error_code"), "failed")
            .value(Alias::new("last_error"), "transient failure")
            .value(Alias::new("failure_retry"), "manual")
            .value(Alias::new("updated_at"), now - Duration::minutes(1));
    })
    .await;

    let mut wakeup = state.task_queue().wakeup().observe();
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{}/retry", task_id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(
        wakeup.take(),
        "manual task retry should wake the queue consumers"
    );
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "pending");
    assert_eq!(body["data"]["attempt_count"], 0);
    assert_eq!(body["data"]["max_attempts"], 3);

    let stored = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(stored.lifecycle().phase.status()),
        BackgroundTaskStatus::Pending
    );
    assert_eq!(stored.lifecycle().attempts, 0);
}

#[actix_web::test]
async fn test_retry_task_rejects_non_failed_task_with_stable_code() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");

    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "pending-task.zip",
        serde_json::json!({
            "file_ids": [],
            "folder_ids": [],
            "archive_name": "pending-task.zip",
            "target_folder_id": null,
        }),
        Some(owner.id),
        None,
    )
    .await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{}/retry", task_id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], ApiErrorCode::TaskRetryStatusConflict.as_str());
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_retry_task_rejects_non_retryable_failure_with_stable_code() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");

    let now = Utc::now();
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "non-retryable-task.zip",
        serde_json::json!({
            "file_ids": [],
            "folder_ids": [],
            "archive_name": "non-retryable-task.zip",
            "target_folder_id": null,
        }),
        Some(owner.id),
        None,
    )
    .await;
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "failed")
            .value(Alias::new("attempt_count"), 1)
            .value(Alias::new("next_run_at"), now - Duration::seconds(1))
            .value(Alias::new("started_at"), now - Duration::minutes(2))
            .value(Alias::new("finished_at"), now - Duration::minutes(1))
            .value(Alias::new("error_code"), "failed")
            .value(Alias::new("last_error"), "validation failure")
            .value(Alias::new("failure_retry"), "never")
            .value(Alias::new("updated_at"), now - Duration::minutes(1));
    })
    .await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{}/retry", task_id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], ApiErrorCode::TaskRetryNotAllowed.as_str());
}

#[actix_web::test]
async fn test_team_archive_extract_task_creates_team_folder_tree() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;
    let state = web::Data::new(state);
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), state)
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::clone(&state))
            .configure(move |cfg| {
                aster_drive::api::configure_primary(cfg, &db, &Default::default(), &limits)
            }),
    )
    .await;

    register_user!(
        app,
        state.writer_db().clone(),
        mail_sender,
        "extractor",
        "extractor@example.com",
        "password123"
    );
    let token = login_user!(app, "extractor", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "Archive Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/files/new"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "bundle.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let archive_bytes = create_zip_bytes(&[
        ("docs/", None),
        ("docs/note.txt", Some("team extract payload".as_bytes())),
        ("empty/", None),
    ]);
    let req = test::TestRequest::put()
        .uri(&format!(
            "/api/v1/teams/{team_id}/files/{archive_file_id}/content"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/files/{archive_file_id}/extract"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();
    assert_task_steps(
        &body,
        &[
            ("waiting", "active"),
            ("download_source", "pending"),
            ("extract_archive", "pending"),
            ("import_result", "pending"),
        ],
    );

    let stats = aster_drive::services::task::drain(state.get_ref())
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "succeeded");
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "succeeded"),
            ("extract_archive", "succeeded"),
            ("import_result", "succeeded"),
        ],
    );

    let result = read_task_result(&body);
    assert_eq!(result["kind"], "archive_extract");
    let extracted_root_id = result["target_folder_id"].as_i64().unwrap();
    assert_eq!(result["target_folder_name"], "bundle");
    assert_eq!(result["target_path"], "/bundle");

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/teams/{team_id}/folders/{extracted_root_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let folders = body["data"]["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 2);

    let docs_folder = folders
        .iter()
        .find(|folder| folder["name"] == "docs")
        .expect("docs folder should exist");
    let docs_folder_id = docs_folder["id"].as_i64().unwrap();

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/folders/{docs_folder_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let files = body["data"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "note.txt");
    let note_file_id = files[0]["id"].as_i64().unwrap();

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/teams/{team_id}/files/{note_file_id}/download"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = assert_response_status(
        test::call_service(&app, req).await,
        actix_web::http::StatusCode::OK,
    )
    .await;
    let file_bytes = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&file_bytes), "team extract payload");
}

#[actix_web::test]
async fn test_archive_extract_task_publishes_single_storage_change_event() {
    let state = common::setup().await;
    let mut storage_events = state.storage_change_bus.subscribe();
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "bundle.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let archive_bytes = create_zip_bytes(&[
        ("docs/", None),
        ("docs/one.txt", Some("one".as_bytes())),
        ("docs/two.txt", Some("two".as_bytes())),
        ("three.txt", Some("three".as_bytes())),
    ]);
    let archive_size = i64::try_from(archive_bytes.len()).unwrap();
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    drain_storage_change_events(&mut storage_events).await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), storage_events.recv())
        .await
        .expect("archive extract should publish one storage event")
        .expect("storage change channel should stay open");
    assert_eq!(
        event.kind,
        aster_drive::services::events::storage_change::StorageChangeKind::FolderCreated
    );
    assert_eq!(event.file_ids.len(), 3);
    assert_eq!(event.folder_ids.len(), 2);
    assert_eq!(event.storage_delta, Some(11));
    assert!(event.affects_quota);

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), storage_events.recv())
            .await
            .is_err(),
        "archive extract should coalesce per-file storage events"
    );

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/me?fields=quota")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["storage_used"], archive_size + 11);
}

#[actix_web::test]
async fn test_archive_extract_decodes_gb18030_names_by_default() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "legacy-gbk.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let archive_bytes = create_stored_zip_bytes_with_raw_name(
        "aaaaaaaaa.txt",
        b"\xb2\xe2\xca\xd4/\xce\xc4\xbc\xfe.txt",
        b"legacy payload",
    );
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let extracted_root_id = body["data"]["result"]["target_folder_id"].as_i64().unwrap();

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/folders/{extracted_root_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let folders = body["data"]["folders"].as_array().unwrap();
    let decoded_folder = folders
        .iter()
        .find(|folder| folder["name"] == "测试")
        .expect("decoded Chinese folder should exist");
    let decoded_folder_id = decoded_folder["id"].as_i64().unwrap();

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/folders/{decoded_folder_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let files = body["data"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "文件.txt");
}

#[actix_web::test]
async fn test_archive_extract_empty_directories_publish_non_quota_storage_change_event() {
    let state = common::setup().await;
    let mut storage_events = state.storage_change_bus.subscribe();
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "empty-dirs.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let archive_bytes = create_zip_bytes(&[("alpha/", None), ("alpha/beta/", None)]);
    let archive_size = i64::try_from(archive_bytes.len()).unwrap();
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    drain_storage_change_events(&mut storage_events).await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), storage_events.recv())
        .await
        .expect("archive extract should publish one storage event")
        .expect("storage change channel should stay open");
    assert_eq!(
        event.kind,
        aster_drive::services::events::storage_change::StorageChangeKind::FolderCreated
    );
    assert!(event.file_ids.is_empty());
    assert_eq!(event.folder_ids.len(), 3);
    assert_eq!(event.storage_delta, Some(0));
    assert!(!event.affects_quota);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), storage_events.recv())
            .await
            .is_err(),
        "empty directory extract should publish only one storage event"
    );

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/me?fields=quota")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["storage_used"], archive_size);
}

#[actix_web::test]
async fn test_archive_extract_task_keeps_long_conflict_folder_copy_name_within_limit() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let long_folder_name = "a".repeat(255);
    let expected_copy_name = format!("{} (1)", "a".repeat(251));
    let archive_name = format!("{}.zip", "a".repeat(251));
    let expected_display_name = format!("Extract {archive_name}");

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": long_folder_name, "parent_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": archive_name, "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let archive_bytes = create_zip_bytes(&[("payload.txt", Some(b"payload".as_slice()))]);
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "target_folder_id": null,
            "output_folder_name": long_folder_name
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_expanded_task_display_name(&body, &expected_display_name, "archive extract");
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 1);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "succeeded");

    let result = read_task_result(&body);
    assert_eq!(result["target_folder_name"], expected_copy_name);
    assert_eq!(
        result["target_folder_name"].as_str().unwrap().len(),
        255,
        "copy folder name should stay within common filesystem component limits"
    );
}

#[actix_web::test]
async fn test_archive_extract_concurrent_root_name_conflicts_allocate_copy_names() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY_KEY,
        "2",
    ));
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let mut task_ids = Vec::new();
    for index in 0..2 {
        let req = test::TestRequest::post()
            .uri("/api/v1/files/new")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "name": format!("concurrent-extract-{index}.zip"),
                "folder_id": null,
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
        let body: Value = test::read_body_json(resp).await;
        let archive_file_id = body["data"]["id"].as_i64().unwrap();

        let payload = format!("payload {index}");
        let archive_bytes = create_zip_bytes(&[("payload.txt", Some(payload.as_bytes()))]);
        let req = test::TestRequest::put()
            .uri(&format!("/api/v1/files/{archive_file_id}/content"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .insert_header(("Content-Type", "application/octet-stream"))
            .set_payload(archive_bytes)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);

        let req = test::TestRequest::post()
            .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "target_folder_id": null,
                "output_folder_name": "concurrent-root",
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: Value = test::read_body_json(resp).await;
        task_ids.push(body["data"]["id"].as_i64().unwrap());
    }

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.succeeded, 2);
    assert_eq!(stats.failed, 0);

    let mut target_names = Vec::new();
    for task_id in task_ids {
        let req = test::TestRequest::get()
            .uri(&format!("/api/v1/tasks/{task_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(body["data"]["status"], "succeeded");
        let result = read_task_result(&body);
        target_names.push(
            result["target_folder_name"]
                .as_str()
                .expect("extract task result should include target folder name")
                .to_string(),
        );
    }

    target_names.sort();
    assert_eq!(target_names, vec!["concurrent-root", "concurrent-root (1)"]);
}

#[actix_web::test]
async fn test_archive_extract_task_fails_before_staging_when_quota_is_insufficient() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());

    let (token, _) = register_and_login!(app);
    let archive_bytes = create_zip_bytes(&[(
        "payload.txt",
        Some("quota preflight should fail".as_bytes()),
    )]);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "quota-check.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");
    let quota_base = owner.storage_used;
    common::set_test_user_quota(
        state.writer_db(),
        owner.id,
        quota_base
            .checked_add(8)
            .expect("quota adjustment should stay within i64"),
    )
    .await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["can_retry"], true);
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "succeeded"),
            ("extract_archive", "failed"),
            ("import_result", "pending"),
        ],
    );
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("quota"),
        "quota preflight error should be surfaced"
    );

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    assert!(
        !task_temp_dir.exists(),
        "failed extract task should cleanup temp dir"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_fails_when_staging_limit_is_exceeded() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());

    let (token, _) = register_and_login!(app);
    let payload = vec![b'a'; 256];
    let archive_bytes = create_zip_bytes(&[("payload.txt", Some(&payload))]);
    let staging_limit = i64::try_from(archive_bytes.len())
        .expect("archive size should fit in i64")
        .checked_add(32)
        .expect("staging limit should fit in i64");
    aster_drive::services::ops::config::set(
        &state,
        "archive_extract_max_staging_bytes",
        &staging_limit.to_string(),
        1,
    )
    .await
    .expect("archive extract staging limit config should update");

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "staging-check.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "succeeded"),
            ("extract_archive", "failed"),
            ("import_result", "pending"),
        ],
    );
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("staging requires"),
        "staging cap error should be surfaced"
    );

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    assert!(
        !task_temp_dir.exists(),
        "failed extract task should cleanup temp dir"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_entry_size_tampering() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());

    let (token, _) = register_and_login!(app);
    let payload = vec![b'x'; 64];
    let archive_bytes = create_zip_bytes_with_tampered_declared_size("payload.txt", &payload, 4);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "tampered.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "succeeded"),
            ("extract_archive", "failed"),
            ("import_result", "pending"),
        ],
    );
    let last_error = body["data"]["last_error"]
        .as_str()
        .expect("failed task should record last error");
    assert!(
        last_error.contains("declared size") || last_error.contains("invalid archive entry data"),
        "size tampering should be surfaced: {last_error}"
    );
    assert_eq!(body["data"]["attempt_count"], 1);
    assert_eq!(body["data"]["can_retry"], false);

    let task_temp_dir =
        aster_forge_tasks::task_temp_dir(Path::new(&state.config.server.temp_dir), task_id);
    assert!(
        !task_temp_dir.exists(),
        "failed extract task should cleanup temp dir"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_too_many_entries() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("one.txt", Some(b"one".as_slice())),
        ("two.txt", Some(b"two".as_slice())),
    ]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_entries", "1".to_string())],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("entries"),
        "entry limit error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_too_many_files() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("one.txt", Some(b"one".as_slice())),
        ("two.txt", Some(b"two".as_slice())),
    ]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_files", "1".to_string())],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("files"),
        "file limit error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_too_many_directories() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("one/file.txt", Some(b"one".as_slice())),
        ("two/file.txt", Some(b"two".as_slice())),
    ]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_directories", "1".to_string())],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("directories"),
        "directory limit error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_duplicate_paths() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("duplicate.txt", Some(b"first".as_slice())),
        ("./duplicate.txt", Some(b"second".as_slice())),
    ]);
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("duplicate entry path"),
        "duplicate path error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_unicode_normalized_duplicate_paths() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("caf\u{00e9}.txt", Some(b"nfc".as_slice())),
        ("cafe\u{0301}.txt", Some(b"nfd".as_slice())),
    ]);
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("duplicate entry path"),
        "unicode-normalized duplicate path error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_file_directory_conflicts() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("prefix", Some(b"file".as_slice())),
        ("prefix/child/", None),
    ]);
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("inside file entry"),
        "file/directory conflict error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_too_deep_paths() {
    let archive_bytes =
        create_stored_zip_bytes(&[("a/b/c/payload.txt", Some(b"nested".as_slice()))]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_depth", "3".to_string())],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("depth"),
        "path depth error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_too_long_paths() {
    let archive_bytes = create_stored_zip_bytes(&[(
        "long-name/payload.txt",
        Some(b"path length check".as_slice()),
    )]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_path_bytes", "8".to_string())],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("path length"),
        "path length error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_display_only_entry_names() {
    let archive_bytes = create_stored_zip_bytes(&[(
        "folder/name:with-colon.txt",
        Some(b"not importable".as_slice()),
    )]);
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("forbidden character"),
        "extract must still reject archive entries that cannot become AsterDrive names"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_high_total_compression_ratio() {
    let first = vec![b'a'; 4096];
    let second = vec![b'b'; 4096];
    let archive_bytes =
        create_zip_bytes(&[("first.txt", Some(&first)), ("second.txt", Some(&second))]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![
            (
                "archive_extract_max_entry_compression_ratio",
                "1000".to_string(),
            ),
            ("archive_extract_max_compression_ratio", "2".to_string()),
        ],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("total compression ratio"),
        "total compression ratio error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_high_entry_compression_ratio() {
    let payload = vec![b'a'; 4096];
    let archive_bytes = create_zip_bytes(&[("payload.txt", Some(&payload))]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![(
            "archive_extract_max_entry_compression_ratio",
            "2".to_string(),
        )],
    )
    .await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("compression ratio"),
        "compression ratio error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_security_validation_does_not_auto_or_manual_retry() {
    let payload = vec![b'a'; 4096];
    let archive_bytes = create_zip_bytes(&[("payload.txt", Some(&payload))]);
    let body = run_failing_personal_archive_extract_with_options(
        archive_bytes,
        vec![(
            "archive_extract_max_entry_compression_ratio",
            "2".to_string(),
        )],
        true,
    )
    .await;

    assert_eq!(body["data"]["max_attempts"], 3);
    assert_eq!(body["data"]["attempt_count"], 1);
    assert_eq!(body["data"]["can_retry"], false);
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_symlink_entries() {
    let archive_bytes = create_symlink_zip_bytes("link", "../target");
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("symbolic link"),
        "symlink error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_special_file_entries() {
    let archive_bytes = create_special_file_zip_bytes("device");
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("special file"),
        "special file error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_encrypted_entries() {
    let archive_bytes = create_encrypted_flag_zip_bytes("secret.txt", b"secret");
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;

    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("encrypted"),
        "encrypted entry error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_unsupported_compression_method() {
    let archive_bytes = create_unsupported_method_zip_bytes("payload.txt", b"payload");
    let body = run_failing_personal_archive_extract(archive_bytes, Vec::new()).await;
    let last_error = body["data"]["last_error"]
        .as_str()
        .expect("failed task should record last error");

    assert!(
        last_error.contains("unsupported compression method")
            || last_error.contains("unsupported compression"),
        "unsupported compression method error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_rejects_source_archive_larger_than_source_limit_before_download()
{
    let archive_bytes = create_stored_zip_bytes(&[("payload.txt", Some(b"payload".as_slice()))]);
    let body = run_failing_personal_archive_extract(
        archive_bytes,
        vec![("archive_extract_max_source_bytes", "1".to_string())],
    )
    .await;

    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "failed"),
            ("extract_archive", "pending"),
            ("import_result", "pending"),
        ],
    );
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("source archive size"),
        "source archive size error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_fails_when_downloaded_source_exceeds_declared_size() {
    let archive_bytes = create_stored_zip_bytes(&[("payload.txt", Some(b"payload".as_slice()))]);
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "oversized-source.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let source_file =
        aster_drive::db::repository::file_repo::find_by_id(state.writer_db(), archive_file_id)
            .await
            .expect("archive file should be loaded");
    let mut file_active = source_file.into_active_model();
    file_active.size = Set(1);
    file_active
        .update(state.writer_db())
        .await
        .expect("archive file declared size should update");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let stats = aster_drive::services::task::drain(&state)
        .await
        .expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_task_steps(
        &body,
        &[
            ("waiting", "succeeded"),
            ("download_source", "failed"),
            ("extract_archive", "pending"),
            ("import_result", "pending"),
        ],
    );
    assert!(
        body["data"]["last_error"]
            .as_str()
            .expect("failed task should record last error")
            .contains("source archive expands beyond declared size"),
        "downloaded source size error should be surfaced"
    );
}

#[actix_web::test]
async fn test_archive_extract_task_retains_published_root_and_resumes_after_import_failure() {
    let archive_bytes = create_stored_zip_bytes(&[
        ("first.txt", Some(b"first".as_slice())),
        ("second.txt", Some(b"second".as_slice())),
    ]);
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let owner = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "testuser",
    )
    .await
    .expect("owner lookup should succeed")
    .expect("owner should exist");

    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "cleanup-check.zip", "folder_id": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let archive_file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{archive_file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(archive_bytes)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{archive_file_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "output_folder_name": "cleanup-root" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let task_id = body["data"]["id"].as_i64().unwrap();

    let storage_root = std::path::Path::new(&state.config.server.upload_temp_dir)
        .parent()
        .expect("test storage root should have a parent")
        .to_path_buf();
    let writable_subtrees = [
        std::path::Path::new(&state.config.server.temp_dir),
        std::path::Path::new(&state.config.server.upload_temp_dir),
    ];
    set_storage_data_directories_writable(&storage_root, false, &writable_subtrees);
    let stats = aster_drive::services::task::drain(&state).await;
    set_storage_data_directories_writable(&storage_root, true, &writable_subtrees);
    let stats = stats.expect("task drain should succeed");
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/tasks/{task_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");

    let cleanup_root = aster_drive::db::repository::folder_repo::find_by_name_in_parent(
        state.writer_db(),
        owner.id,
        None,
        "cleanup-root",
    )
    .await
    .expect("folder lookup should succeed");
    assert!(
        cleanup_root.is_some(),
        "published extract root is retained as a durable checkpoint"
    );
    let root_id = cleanup_root.unwrap().id;
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{task_id}/retry"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    assert_eq!(
        aster_drive::services::task::drain(&state)
            .await
            .unwrap()
            .succeeded,
        1
    );
    let root = aster_drive::db::repository::folder_repo::find_by_name_in_parent(
        state.writer_db(),
        owner.id,
        None,
        "cleanup-root",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(root.id, root_id, "retry must reuse the published root");
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn test_archive_publication_survives_terminal_failure_without_duplicate_quota_or_files() {
    use aster_drive_model::entities::{file, task_resource_publication};
    use sea_orm::{ConnectionTrait, DbBackend};
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let source_id = upload_test_file_named!(app, token, "checkpoint-source.txt");
    let request=test::TestRequest::post().uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie",common::access_cookie_header(&token))).insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"file_ids":[source_id],"folder_ids":[],"archive_name":"checkpoint-result.zip"})).to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), 200);
    let created: Value = test::read_body_json(response).await;
    let task_id = created["data"]["id"].as_i64().unwrap();
    let db = state.writer_db();
    let sql = match db.get_database_backend() {
        DbBackend::Sqlite => format!(
            "CREATE TRIGGER fail_task_terminal BEFORE UPDATE ON aster_forge_tasks WHEN NEW.id = {task_id} AND NEW.status = 'succeeded' BEGIN SELECT RAISE(ABORT, 'injected terminal failure'); END"
        ),
        DbBackend::Postgres => format!(
            "CREATE FUNCTION fail_task_terminal() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id = {task_id} AND NEW.status = 'succeeded' THEN RAISE EXCEPTION 'injected terminal failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_task_terminal BEFORE UPDATE ON aster_forge_tasks FOR EACH ROW EXECUTE FUNCTION fail_task_terminal();"
        ),
        DbBackend::MySql => format!(
            "CREATE TRIGGER fail_task_terminal BEFORE UPDATE ON aster_forge_tasks FOR EACH ROW BEGIN IF NEW.id = {task_id} AND NEW.status = 'succeeded' THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected terminal failure'; END IF; END"
        ),
        _ => panic!("unsupported test database backend"),
    };
    db.execute_unprepared(&sql).await.unwrap();
    let _ = task::dispatch_due(&state).await;
    assert_eq!(
        task_resource_publication::Entity::find()
            .filter(task_resource_publication::Column::TaskId.eq(task_id))
            .count(db)
            .await
            .unwrap(),
        1
    );
    let published = file::Entity::find()
        .filter(file::Column::Name.eq("checkpoint-result.zip"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let owner = aster_drive::db::repository::user_repo::find_by_id(
        db,
        state.account_store(),
        published.owner_user_id.unwrap(),
    )
    .await
    .unwrap();
    let quota_before = owner.storage_used;
    let files_before = file::Entity::find().count(db).await.unwrap();
    let failed = find_task(&state, task_id).await;
    assert_ne!(
        failed.lifecycle().phase.status(),
        ForgeTaskStatus::Succeeded
    );
    let drop_sql = match db.get_database_backend() {
        DbBackend::Postgres => {
            "DROP TRIGGER fail_task_terminal ON aster_forge_tasks; DROP FUNCTION fail_task_terminal();"
        }
        DbBackend::Sqlite | DbBackend::MySql => "DROP TRIGGER fail_task_terminal",
        _ => panic!("unsupported test database backend"),
    };
    db.execute_unprepared(drop_sql).await.unwrap();
    // Recovery must not reread an input that can disappear after the output committed.
    let mut source = file::Entity::find_by_id(source_id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    source.deleted_at = Set(Some(Utc::now()));
    source.update(db).await.unwrap();
    update_test_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "pending")
            .value(Alias::new("next_run_at"), Utc::now() - Duration::seconds(1))
            .value(
                Alias::new("lease_expires_at"),
                Option::<chrono::DateTime<Utc>>::None,
            )
            .value(Alias::new("updated_at"), Utc::now());
    })
    .await;
    // A browser may have missed the first attempt's event after the output committed.
    let mut events = state.storage_change_bus.subscribe();
    task::dispatch_due(&state).await.unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event.kind,
        aster_drive::services::events::storage_change::StorageChangeKind::FileCreated
    );
    assert_eq!(event.file_ids, vec![published.id]);
    assert!(
        event.affects_quota,
        "recovery must refresh authoritative usage even if the original event was lost"
    );
    assert_eq!(
        event.storage_delta, None,
        "recovery must not replay the committed delta"
    );
    let completed = find_task(&state, task_id).await;
    assert_eq!(
        drive_task_status(completed.lifecycle().phase.status()),
        BackgroundTaskStatus::Succeeded
    );
    let steps = task_steps_json(&completed);
    assert!(
        steps
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step["status"] == "succeeded")
    );
    assert_eq!(file::Entity::find().count(db).await.unwrap(), files_before);
    assert_eq!(
        aster_drive::db::repository::user_repo::find_by_id(db, state.account_store(), owner.id,)
            .await
            .unwrap()
            .storage_used,
        quota_before
    );
    let receipt = task_output::<ArchiveCompressTestKind>(&completed)
        .expect("completed archive task should store its result");
    assert_eq!(receipt["target_file_id"], published.id);
    assert_eq!(
        task_resource_publication::Entity::find()
            .filter(task_resource_publication::Column::TaskId.eq(task_id))
            .count(db)
            .await
            .unwrap(),
        1
    );
}

#[actix_web::test]
async fn test_offline_download_publication_recovery_republishes_file_event_without_quota_delta() {
    use aster_drive::services::events::storage_change::StorageChangeKind;
    use aster_drive_model::entities::{file, task_resource_publication};
    use sha2::{Digest, Sha256};
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "published-download.txt");
    let db = state.writer_db();
    let stored = file::Entity::find_by_id(file_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let user_before = aster_drive::db::repository::user_repo::find_by_id(
        db,
        state.account_store(),
        stored.owner_user_id.unwrap(),
    )
    .await
    .unwrap();
    let files_before = file::Entity::find().count(db).await.unwrap();
    let response = test::call_service(&app, test::TestRequest::post()
        .uri("/api/v1/tasks/offline-download")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"url":"https://example.com/download", "filename":"published-download.txt"}))
        .to_request()).await;
    assert_eq!(response.status(), 200);
    let body: Value = test::read_body_json(response).await;
    let queued_id = body["data"]["id"].as_i64().unwrap();
    // Keep the stored payload decodable (Forge decodes it before the handler runs)
    // but point it at an unreachable source: recovery must neither fetch it nor
    // repeat the file/quota mutation.
    update_test_task(&state, queued_id, |query| {
        query.value(
            Alias::new("payload_json"),
            serde_json::json!({
                "url": "http://127.0.0.1:1/unusable",
                "filename": "published-download.txt"
            })
            .to_string(),
        );
    })
    .await;
    // Seed the durable output from a previous attempt.
    task_resource_publication::ActiveModel {
        task_id: Set(queued_id),
        entry_key: Set(hex::encode(Sha256::digest(b"download"))),
        resource_snapshot: Set(serde_json::json!({
            "version": 1,
            "resource": {"kind": "file", "value": stored},
            "metadata": {"sha256": "persisted-hash", "source_display_url": "https://example.com/download", "engine": "builtin"}
        }).to_string()),
    }.insert(db).await.unwrap();
    let mut events = state.storage_change_bus.subscribe();
    let stats = task::dispatch_due(&state).await.unwrap();
    assert_eq!(stats.succeeded, 1);
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.kind, StorageChangeKind::FileCreated);
    assert_eq!(event.file_ids, vec![file_id]);
    assert_eq!(event.storage_delta, None);
    assert!(event.affects_quota);
    assert!(event.root_affected);
    assert!(events.try_recv().is_err());
    let completed = find_task(&state, queued_id).await;
    assert_eq!(
        drive_task_status(completed.lifecycle().phase.status()),
        BackgroundTaskStatus::Succeeded
    );
    let result = task_output::<OfflineDownloadTestKind>(&completed)
        .expect("completed offline download should store its result");
    assert_eq!(result["file_id"], file_id);
    assert_eq!(result["sha256"], "persisted-hash");
    assert_eq!(file::Entity::find().count(db).await.unwrap(), files_before);
    assert_eq!(
        aster_drive::db::repository::user_repo::find_by_id(
            db,
            state.account_store(),
            stored.owner_user_id.unwrap(),
        )
        .await
        .unwrap()
        .storage_used,
        user_before.storage_used
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_cancel_after_committed_retry_or_failure_respects_the_committed_state() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let source_id = upload_test_file_named!(app, token, "outcome-first.txt");
    for should_retry in [true, false] {
        let create = test::TestRequest::post()
            .uri("/api/v1/batch/archive-compress")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "file_ids": [source_id],
                "folder_ids": [],
                "archive_name": format!("outcome-first-{should_retry}.zip")
            }))
            .to_request();
        let response = test::call_service(&app, create).await;
        assert_eq!(response.status(), 200);
        let body: Value = test::read_body_json(response).await;
        let id = body["data"]["id"].as_i64().unwrap();
        let now = Utc::now();
        update_test_task(&state, id, |query| {
            if should_retry {
                query
                    .value(Alias::new("status"), "retry")
                    .value(Alias::new("attempt_count"), 1_i32)
                    .value(Alias::new("processing_token"), 7_i64)
                    .value(Alias::new("next_run_at"), now + Duration::seconds(30))
                    .value(Alias::new("error_code"), "retry")
                    .value(Alias::new("last_error"), "committed retry")
                    .value(Alias::new("updated_at"), now);
            } else {
                query
                    .value(Alias::new("status"), "failed")
                    .value(Alias::new("attempt_count"), 1_i32)
                    .value(Alias::new("processing_token"), 7_i64)
                    .value(Alias::new("failure_retry"), "never")
                    .value(Alias::new("error_code"), "failed")
                    .value(Alias::new("last_error"), "committed failure")
                    .value(Alias::new("finished_at"), now)
                    .value(Alias::new("updated_at"), now);
            }
        })
        .await;
        let before = find_task(&state, id).await;
        let cancel = test::TestRequest::post()
            .uri(&format!("/api/v1/tasks/{id}/cancel"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        let response = test::call_service(&app, cancel).await;
        assert_eq!(response.status(), if should_retry { 200 } else { 409 });
        if should_retry {
            let body: Value = test::read_body_json(response).await;
            assert_eq!(body["data"]["status"], "canceling");
            let stats = task::dispatch_due(&state).await.unwrap();
            assert_eq!(stats.canceled, 1, "{stats:?}");
            let after = find_task(&state, id).await;
            assert_eq!(
                drive_task_status(after.lifecycle().phase.status()),
                BackgroundTaskStatus::Canceled
            );
            assert_eq!(after.lifecycle().attempts, 1);
            assert_eq!(after.lifecycle().token.get(), 8);
            assert_eq!(task_error(&after), Some("committed retry"));
            assert!(after.lifecycle().phase.lease_expires_at().is_none());
        } else {
            let after = find_task(&state, id).await;
            assert_eq!(
                after, before,
                "cancellation must not overwrite committed failure"
            );
        }
    }
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_task_cancel_is_scoped_idempotent_and_does_not_execute_queued_work() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let source_id = upload_test_file_named!(app, token, "cancel-source.txt");
    let create=test::TestRequest::post().uri("/api/v1/batch/archive-compress")
        .insert_header(("Cookie",common::access_cookie_header(&token))).insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"file_ids":[source_id],"folder_ids":[],"archive_name":"must-not-exist.zip"})).to_request();
    let response = test::call_service(&app, create).await;
    assert_eq!(response.status(), 200);
    let body: Value = test::read_body_json(response).await;
    let id = body["data"]["id"].as_i64().unwrap();
    assert_eq!(body["data"]["can_cancel"], true);
    common::create_test_account_via_api(
        &app,
        state.writer_db(),
        &state.mail_sender,
        "cancel-other",
        "cancel-other@example.com",
        "password123",
    )
    .await;
    let login = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"cancel-other","password":"password123"}))
        .to_request();
    let response = test::call_service(&app, login).await;
    assert_eq!(response.status(), 200);
    let other = common::extract_cookie(&response, "drive-access").unwrap();
    let denied = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{id}/cancel"))
        .insert_header(("Cookie", common::access_cookie_header(&other)))
        .insert_header(common::csrf_header_for(&other))
        .to_request();
    let denied = test::call_service(&app, denied).await;
    assert!(denied.status().is_client_error());
    let pending = find_task(&state, id).await;
    assert_eq!(
        drive_task_status(pending.lifecycle().phase.status()),
        BackgroundTaskStatus::Pending
    );
    assert_eq!(pending.lifecycle().token.get(), 0);
    for _ in 0..2 {
        let cancel = test::TestRequest::post()
            .uri(&format!("/api/v1/tasks/{id}/cancel"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        let result = test::call_service(&app, cancel).await;
        assert_eq!(result.status(), 200);
        let final_body: Value = test::read_body_json(result).await;
        assert_eq!(final_body["data"]["status"], "canceling");
        assert_eq!(final_body["data"]["can_cancel"], false);
    }
    let stats = task::dispatch_due(&state).await.unwrap();
    assert_eq!(stats.canceled, 1, "{stats:?}");
    let canceled = find_task(&state, id).await;
    assert_eq!(
        drive_task_status(canceled.lifecycle().phase.status()),
        BackgroundTaskStatus::Canceled
    );
    assert_eq!(canceled.lifecycle().token.get(), 1);
    assert!(canceled.lifecycle().phase.finished_at().is_some());
    let retry = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{id}/retry"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let retried = test::call_service(&app, retry).await;
    assert_eq!(retried.status(), 400);
    let retried_body: Value = test::read_body_json(retried).await;
    assert_eq!(
        retried_body["code"],
        ApiErrorCode::TaskRetryStatusConflict.as_str(),
        "Forge keeps canceled tasks terminal; manual retry applies to failed tasks"
    );
    let cancel = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{id}/cancel"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let cancel = test::call_service(&app, cancel).await;
    assert_eq!(cancel.status(), 200);
    let cancel_body: Value = test::read_body_json(cancel).await;
    assert_eq!(cancel_body["data"]["status"], "canceled");
    assert_eq!(cancel_body["data"]["can_cancel"], false);
    // Team cancellation is scoped to active membership, independently of task creator.
    let create_team = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"name":"Cancellation team"}))
        .to_request();
    let response = test::call_service(&app, create_team).await;
    assert_eq!(response.status(), 201);
    let team: Value = test::read_body_json(response).await;
    let team_id = team["data"]["id"].as_i64().unwrap();
    let create_task = test::TestRequest::delete()
        .uri(&format!("/api/v1/teams/{team_id}/trash"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let response = test::call_service(&app, create_task).await;
    assert!(response.status().is_success());
    let task: Value = test::read_body_json(response).await;
    let team_task_id = task["data"]["id"].as_i64().unwrap();
    for (path, credential) in [
        (format!("/api/v1/tasks/{team_task_id}/cancel"), &token),
        (
            format!("/api/v1/teams/{team_id}/tasks/{team_task_id}/cancel"),
            &other,
        ),
    ] {
        let request = test::TestRequest::post()
            .uri(&path)
            .insert_header(("Cookie", common::access_cookie_header(credential)))
            .insert_header(common::csrf_header_for(credential))
            .to_request();
        assert_eq!(test::call_service(&app, request).await.status(), 403);
        assert_eq!(
            drive_task_status(
                find_task(&state, team_task_id)
                    .await
                    .lifecycle()
                    .phase
                    .status()
            ),
            BackgroundTaskStatus::Pending
        );
    }
    let member = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "cancel-other",
    )
    .await
    .unwrap()
    .unwrap();
    aster_drive_model::entities::team_member::ActiveModel {
        team_id: Set(team_id),
        user_id: Set(member.id),
        role: Set(aster_drive_model::types::TeamMemberRole::Member),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let cancel = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/tasks/{team_task_id}/cancel"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&other)))
        .insert_header(common::csrf_header_for(&other))
        .to_request();
    let response = test::call_service(&app, cancel).await;
    assert_eq!(response.status(), 200);
    let result: Value = test::read_body_json(response).await;
    assert_eq!(result["data"]["status"], "canceling");
    let stats = task::dispatch_due(&state).await.unwrap();
    assert_eq!(stats.canceled, 1, "{stats:?}");
    let canceled_team_task = find_task(&state, team_task_id).await;
    assert_eq!(
        drive_task_status(canceled_team_task.lifecycle().phase.status()),
        BackgroundTaskStatus::Canceled
    );
    assert_eq!(canceled_team_task.lifecycle().token.get(), 1);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn test_cancel_partial_extract_retains_files_quota_and_resumes_the_same_publications() {
    use aster_drive_model::entities::{file, folder, task_resource_publication};
    use sea_orm::{ConnectionTrait, DbBackend};
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let request = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"name":"partial.zip","folder_id":null}))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), 201);
    let source: Value = test::read_body_json(response).await;
    let source_id = source["data"]["id"].as_i64().unwrap();
    let bytes = create_stored_zip_bytes(&[
        ("root/first.txt", Some(b"first".as_slice())),
        ("root/second.txt", Some(b"second".as_slice())),
    ]);
    let source_size = i64::try_from(bytes.len()).unwrap();
    let request = test::TestRequest::put()
        .uri(&format!("/api/v1/files/{source_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(bytes)
        .to_request();
    assert_eq!(test::call_service(&app, request).await.status(), 200);
    let request = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{source_id}/extract"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({"output_folder_name":"checkpoint-root"}))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), 200);
    let task: Value = test::read_body_json(response).await;
    let id = task["data"]["id"].as_i64().unwrap();
    // Fail the second file import after the first file's publication has committed.
    // Forge keeps a canceled task terminal, so the resume path is exercised through a
    // manual-retryable failure instead.
    let trigger = match state.writer_db().get_database_backend() {
        DbBackend::Sqlite => "CREATE TRIGGER fail_partial_extract BEFORE INSERT ON files WHEN NEW.name='second.txt' BEGIN SELECT RAISE(ABORT, 'injected extract failure'); END".to_string(),
        DbBackend::Postgres => "CREATE FUNCTION fail_partial_extract() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.name='second.txt' THEN RAISE EXCEPTION 'injected extract failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_partial_extract BEFORE INSERT ON files FOR EACH ROW EXECUTE FUNCTION fail_partial_extract();".to_string(),
        DbBackend::MySql => "CREATE TRIGGER fail_partial_extract BEFORE INSERT ON files FOR EACH ROW BEGIN IF NEW.name='second.txt' THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected extract failure'; END IF; END".to_string(),
        _ => panic!("unsupported test backend"),
    };
    state
        .writer_db()
        .execute_unprepared(&trigger)
        .await
        .unwrap();
    let mut events = state.storage_change_bus.subscribe();
    let stats = task::drain(&state).await.unwrap();
    assert_eq!(stats.failed, 1, "{stats:?}");
    assert_eq!(stats.succeeded, 0, "{stats:?}");
    assert_eq!(stats.canceled, 0, "{stats:?}");
    let failed = find_task(&state, id).await;
    assert_eq!(
        drive_task_status(failed.lifecycle().phase.status()),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(failed.lifecycle().attempts, 1);
    assert_eq!(
        failed.failure_retry(),
        Some(aster_forge_tasks::TaskFailureRetry::Manual)
    );
    assert!(failed.error().is_some());
    let first = file::Entity::find()
        .filter(file::Column::Name.eq("first.txt"))
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        file::Entity::find().count(state.writer_db()).await.unwrap(),
        2
    );
    let first_folder = folder::Entity::find_by_id(first.folder_id.unwrap())
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first_folder.name, "root",
        "a child named root must not collide with the output receipt"
    );
    assert!(first_folder.parent_id.is_some());
    let scope_owner = first.owner_user_id.unwrap();
    let owner = aster_drive::db::repository::user_repo::find_by_id(
        state.writer_db(),
        state.account_store(),
        scope_owner,
    )
    .await
    .unwrap();
    assert_eq!(owner.storage_used, source_size + 5);
    let drop_sql = if state.writer_db().get_database_backend() == DbBackend::Postgres {
        "DROP TRIGGER fail_partial_extract ON files; DROP FUNCTION fail_partial_extract();"
    } else {
        "DROP TRIGGER fail_partial_extract"
    };
    state
        .writer_db()
        .execute_unprepared(drop_sql)
        .await
        .unwrap();
    common::set_test_user_quota(state.writer_db(), scope_owner, source_size + 11).await;
    let request = test::TestRequest::post()
        .uri(&format!("/api/v1/tasks/{id}/retry"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    assert_eq!(test::call_service(&app, request).await.status(), 200);
    let stats = task::drain(&state).await.unwrap();
    assert_eq!(stats.succeeded, 1, "{stats:?}");
    let retry_event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        retry_event.kind,
        aster_drive::services::events::storage_change::StorageChangeKind::FolderCreated
    );
    assert!(retry_event.affects_quota);
    assert_eq!(retry_event.storage_delta, None);
    assert_eq!(
        file::Entity::find().count(state.writer_db()).await.unwrap(),
        3
    );
    assert_eq!(
        file::Entity::find_by_id(first.id)
            .one(state.writer_db())
            .await
            .unwrap()
            .unwrap()
            .folder_id,
        first.folder_id
    );
    assert_eq!(
        aster_drive::db::repository::user_repo::find_by_id(
            state.writer_db(),
            state.account_store(),
            scope_owner,
        )
        .await
        .unwrap()
        .storage_used,
        source_size + 11
    );
    assert_eq!(
        task_resource_publication::Entity::find()
            .filter(task_resource_publication::Column::TaskId.eq(id))
            .count(state.writer_db())
            .await
            .unwrap(),
        4
    );
}
/// #787 gap 4: a blob whose reference reconcile fails with a database error is
/// counted in `failed_blobs`; the maintenance pass continues with the next one.
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_blob_maintenance_reconcile_continues_past_a_failing_blob() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy");
    let now = Utc::now();
    let mut blob_ids = Vec::new();
    for hash in ["failing-reconcile-hash", "healthy-reconcile-hash"] {
        let blob = file_blob::ActiveModel {
            hash: Set(hash.to_string()),
            size: Set(1),
            policy_id: Set(policy.id),
            storage_path: Set(Some(format!("admin-maintenance/{hash}.bin"))),
            thumbnail_path: Set(None),
            thumbnail_processor: Set(None),
            thumbnail_version: Set(None),
            ref_count: Set(4),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("drifted blob should insert");
        blob_ids.push(blob.id);
    }
    common::install_failing_trigger(
        state.writer_db(),
        "reject_blob_maintenance_update",
        "UPDATE",
        "file_blobs",
        &format!("OLD.id = {}", blob_ids[0]),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "ref_count_reconcile",
            "blob_ids": blob_ids,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let task_id = test::read_body_json::<Value, _>(resp).await["data"]["id"]
        .as_i64()
        .unwrap();

    let stats = common::drain_task_to_terminal(&state, task_id).await;
    assert_eq!(stats.succeeded, 1, "{stats:?}");
    let task = find_task(&state, task_id).await;
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["failed_blobs"], 1);
    assert_eq!(result["ref_counts_fixed"], 1);
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), blob_ids[1])
            .await
            .unwrap()
            .ref_count,
        0
    );
}

/// #795 review: an orphan whose object deletion fails is counted in
/// `failed_blobs` (not `skipped_blobs`), and its row and claim stay for retry.
#[cfg(unix)]
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_blob_maintenance_orphan_cleanup_counts_storage_delete_failure() {
    use std::os::unix::fs::PermissionsExt;

    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy");
    let driver = state
        .driver_registry
        .get_driver(&policy)
        .expect("driver should resolve");
    let orphan_path = "admin-maintenance-readonly/orphan.txt";
    driver
        .put(orphan_path, b"orphan content")
        .await
        .expect("orphan object should be stored");
    let now = Utc::now();
    let orphan_blob = file_blob::ActiveModel {
        hash: Set("orphan-delete-fails-hash".to_string()),
        size: Set(14),
        policy_id: Set(policy.id),
        storage_path: Set(Some(orphan_path.to_string())),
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
    .expect("orphan blob should insert");
    let object_dir = Path::new(&common::local_policy_base_path(&policy))
        .join(orphan_path)
        .parent()
        .unwrap()
        .to_path_buf();
    let writable = std::fs::metadata(&object_dir).unwrap().permissions();
    std::fs::set_permissions(&object_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/file-blobs/maintenance")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "action": "orphan_cleanup",
            "blob_ids": [orphan_blob.id]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let task_id = test::read_body_json::<Value, _>(resp).await["data"]["id"]
        .as_i64()
        .unwrap();
    common::drain_task_to_terminal(&state, task_id).await;
    std::fs::set_permissions(&object_dir, writable).unwrap();

    let task = find_task(&state, task_id).await;
    let result = task_output::<BlobMaintenanceTestKind>(&task)
        .expect("blob maintenance result should parse");
    assert_eq!(result["failed_blobs"], 1, "{result}");
    assert_eq!(result["skipped_blobs"], 0, "{result}");
    assert_eq!(result["orphan_blobs_deleted"], 0, "{result}");
    assert_eq!(
        file_repo::find_blob_by_id(state.writer_db(), orphan_blob.id)
            .await
            .expect("the blob row stays for a retry")
            .ref_count,
        file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
    );
    assert!(driver.exists(orphan_path).await.unwrap());
}
