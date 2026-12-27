//! 远端存储集成测试。

use crate::common;

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use actix_web::dev::Service;
use actix_web::http::Method;
use actix_web::{App, HttpServer, test, web};
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::{
    file_repo, follower_enrollment_session_repo, managed_follower_repo, master_binding_repo,
    policy_repo, remote_storage_target_repo, upload_session_part_repo, upload_session_repo,
    user_repo,
};
use aster_drive::services::{
    auth::local, files::file, files::folder, files::upload, remote::master_binding,
    remote::remote_node, remote::storage_target, storage_policy::policy,
};
use aster_drive::storage::remote_protocol::tunnel::server::{
    REMOTE_TUNNEL_BODY_LIMIT, REMOTE_TUNNEL_COMPLETE_PATH, REMOTE_TUNNEL_JSON_LIMIT,
    REMOTE_TUNNEL_POLL_PATH, RemoteTunnelResponse,
};
use aster_drive::storage::remote_protocol::{
    INTERNAL_AUTH_ACCESS_KEY_HEADER, INTERNAL_AUTH_NONCE_HEADER, INTERNAL_AUTH_SIGNATURE_HEADER,
    INTERNAL_AUTH_SKEW_SECS, INTERNAL_AUTH_TIMESTAMP_HEADER, INTERNAL_STORAGE_BASE_PATH,
    INTERNAL_STORAGE_MIN_SUPPORTED_PROTOCOL_VERSION_LABEL, INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL,
    REMOTE_NODE_BINDING_STATE_PATH, RemoteBindingSyncRequest, RemoteStorageCapabilities,
    RemoteStorageClient, RemoteStorageComposeRequest, RemoteUpdateStorageTargetRequest,
    body_sha256_hex, empty_body_sha256, sign_presigned_request,
};

/// 测试辅助：签一个无 body 的内部协议请求（控制面 GET 为主）。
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

use aster_drive_model::entities::{follower_enrollment_session, storage_policy};
use aster_drive_model::types::{
    RemoteDownloadStrategy, RemoteNodeTransportMode, RemoteUploadStrategy, ResolvedRemoteTransport,
};
use bytes::Bytes;
use chrono::{Duration as ChronoDuration, Utc};
use futures::TryStreamExt;
use futures::future::join_all;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

struct TestHttpServer {
    base_url: String,
    handle: actix_web::dev::ServerHandle,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    shutdown_token: Option<CancellationToken>,
}

struct TestReverseTunnelHttpWorker {
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

struct RawHttpResponse {
    status: u16,
    headers: std::collections::HashMap<String, String>,
    body: Vec<u8>,
    trailing: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default)]
struct RemotePolicyTransferOptions {
    remote_download_strategy: Option<RemoteDownloadStrategy>,
    remote_upload_strategy: Option<RemoteUploadStrategy>,
}

fn remote_local_target(
    name: impl Into<String>,
    base_path: impl Into<String>,
) -> aster_drive::storage::remote_protocol::RemoteCreateStorageTargetRequest {
    aster_drive::storage::remote_protocol::RemoteCreateStorageTargetRequest {
        name: name.into(),
        connection: common::local_connection(base_path).storage,
    }
}

fn remote_s3_target(
    name: impl Into<String>,
    endpoint: impl Into<String>,
    bucket: impl Into<String>,
    base_path: impl Into<String>,
) -> aster_drive::storage::remote_protocol::RemoteCreateStorageTargetRequest {
    aster_drive::storage::remote_protocol::RemoteCreateStorageTargetRequest {
        name: name.into(),
        connection: common::s3_connection(endpoint, bucket, base_path, "access", "secret").storage,
    }
}

impl RemotePolicyTransferOptions {
    fn download_strategy(self) -> RemoteDownloadStrategy {
        self.remote_download_strategy
            .unwrap_or(RemoteDownloadStrategy::RelayStream)
    }

    fn upload_strategy(self) -> RemoteUploadStrategy {
        self.remote_upload_strategy
            .unwrap_or(RemoteUploadStrategy::RelayStream)
    }
}

impl TestHttpServer {
    async fn stop(self) {
        if let Some(shutdown_token) = self.shutdown_token {
            shutdown_token.cancel();
        }
        self.handle.stop(true).await;
        let _ = self.task.await;
    }
}

async fn spawn_internal_storage_server(
    state: aster_drive::runtime::FollowerAppState,
) -> TestHttpServer {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("test internal storage listener should bind");
    spawn_internal_storage_server_on_listener(state, listener).await
}

async fn spawn_internal_storage_server_on_listener(
    state: aster_drive::runtime::FollowerAppState,
    listener: std::net::TcpListener,
) -> TestHttpServer {
    let addr = listener
        .local_addr()
        .expect("test internal storage listener should expose local addr");
    let state_for_server = state.clone();
    let server = HttpServer::new(move || {
        wrap_test_request_defaults!(App::new(), state_for_server)
            .app_data(web::Data::new(state_for_server.clone()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            )
    })
    .listen(listener)
    .expect("test internal storage server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    TestHttpServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        handle,
        task,
        shutdown_token: None,
    }
}

fn follower_view_with_server_port(
    state: &aster_drive::runtime::PrimaryAppState,
    port: u16,
) -> aster_drive::runtime::FollowerAppState {
    let mut config = (*state.config).clone();
    config.server.port = port;

    aster_drive::runtime::FollowerAppState {
        binding_health: Default::default(),
        db_handles: state.db_handles.clone(),
        clock: state.clock.clone(),
        audit_writer: state.audit_writer.clone(),
        audit_store: state.audit_store.clone(),
        account_store: state.account_store.clone(),
        account_kernel: state.account_kernel.clone(),
        audit_health_checkpoint: state.audit_health_checkpoint.clone(),
        system_config: state.system_config.clone(),
        runtime_lease_store: state.runtime_lease_store.clone(),
        scheduled_task_store: state.scheduled_task_store.clone(),
        driver_registry: state.driver_registry.clone(),
        runtime_config: state.runtime_config.clone(),
        policy_snapshot: state.policy_snapshot.clone(),
        config: Arc::new(config),
        cache: state.cache.clone(),
        config_sync: state.config_sync.clone(),
        metrics: state.metrics.clone(),
    }
}

async fn spawn_reverse_tunnel_primary_server(
    state: aster_drive::runtime::PrimaryAppState,
) -> TestHttpServer {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("test reverse tunnel primary listener should bind");
    let addr = listener
        .local_addr()
        .expect("test reverse tunnel primary listener should expose local addr");
    let state_for_server = state.clone();
    let shutdown_token = CancellationToken::new();
    let shutdown_data = web::Data::new(shutdown_token.clone());
    let server = HttpServer::new(move || {
        wrap_test_request_defaults!(App::new(), state_for_server)
            .app_data(web::PayloadConfig::new(REMOTE_TUNNEL_JSON_LIMIT))
            .app_data(web::JsonConfig::default().limit(REMOTE_TUNNEL_JSON_LIMIT))
            .app_data(web::Data::new(state_for_server.clone()))
            .app_data(shutdown_data.clone())
            .service(
                web::scope("/api/v1")
                    .service(aster_drive::api::routes::remote_node_control::routes())
                    .service(aster_drive::api::routes::remote_tunnel::routes()),
            )
    })
    .listen(listener)
    .expect("test reverse tunnel primary server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    TestHttpServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        handle,
        task,
        shutdown_token: Some(shutdown_token),
    }
}

async fn spawn_reverse_tunnel_poll_only_primary_server(
    state: aster_drive::runtime::PrimaryAppState,
) -> TestHttpServer {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("test reverse tunnel poll-only primary listener should bind");
    let addr = listener
        .local_addr()
        .expect("test reverse tunnel poll-only primary listener should expose local addr");
    let state_for_server = state.clone();
    let server = HttpServer::new(move || {
        wrap_test_request_defaults!(App::new(), state_for_server)
            .app_data(web::PayloadConfig::new(REMOTE_TUNNEL_JSON_LIMIT))
            .app_data(web::JsonConfig::default().limit(REMOTE_TUNNEL_JSON_LIMIT))
            .app_data(web::Data::new(state_for_server.clone()))
            .service(
                web::scope("/api/v1/internal/remote-tunnel")
                    .route(
                        "/poll",
                        web::post().to(aster_drive::api::routes::remote_tunnel::poll_remote_tunnel),
                    )
                    .route(
                        "/complete",
                        web::post()
                            .to(aster_drive::api::routes::remote_tunnel::complete_remote_tunnel),
                    ),
            )
    })
    .listen(listener)
    .expect("test reverse tunnel poll-only primary server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    TestHttpServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        handle,
        task,
        shutdown_token: None,
    }
}

async fn spawn_capabilities_server(capabilities: serde_json::Value) -> TestHttpServer {
    async fn capabilities_handler(
        capabilities: web::Data<serde_json::Value>,
    ) -> actix_web::HttpResponse {
        actix_web::HttpResponse::Ok().json(serde_json::json!({
            "code": "success",
            "msg": "",
            "data": capabilities.get_ref().clone(),
        }))
    }

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("test capabilities listener should bind");
    let addr = listener
        .local_addr()
        .expect("test capabilities listener should expose local addr");
    let capabilities_for_server = capabilities.clone();
    let server = HttpServer::new(move || {
        App::new()
            .app_data(web::Data::new(capabilities_for_server.clone()))
            .route(
                "/api/v1/internal/storage/capabilities",
                web::get().to(capabilities_handler),
            )
    })
    .listen(listener)
    .expect("test capabilities server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    TestHttpServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        handle,
        task,
        shutdown_token: None,
    }
}

async fn spawn_counting_internal_storage_server(
    state: aster_drive::runtime::FollowerAppState,
) -> (TestHttpServer, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("test internal storage listener should bind");
    let addr = listener
        .local_addr()
        .expect("test internal storage listener should expose local addr");
    let state_for_server = state.clone();
    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_for_server = request_count.clone();
    let server = HttpServer::new(move || {
        let request_count = request_count_for_server.clone();
        wrap_test_request_defaults!(App::new(), state_for_server)
            .wrap_fn(move |req, srv| {
                request_count.fetch_add(1, Ordering::Relaxed);
                srv.call(req)
            })
            .app_data(web::Data::new(state_for_server.clone()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            )
    })
    .listen(listener)
    .expect("counting internal storage server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);

    (
        TestHttpServer {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            handle,
            task,
            shutdown_token: None,
        },
        request_count,
    )
}

async fn start_test_reverse_tunnel_worker(
    primary_state: aster_drive::runtime::PrimaryAppState,
    remote_node: aster_drive_model::entities::managed_follower::Model,
    follower_base_url: String,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let handle = tokio::spawn(async move {
        let client = aster_forge_http::HttpClient::builder()
            .build()
            .expect("test HTTP client");
        loop {
            let poll_result = tokio::select! {
                biased;
                _ = worker_shutdown.cancelled() => break,
                result = aster_drive::storage::remote_protocol::tunnel::server::poll(
                    &primary_state,
                    &remote_node,
                ) => result,
            };
            let poll = poll_result.expect("reverse tunnel poll should succeed");
            let Some(request) = poll.request else {
                continue;
            };

            let response =
                execute_test_reverse_tunnel_request(&client, &follower_base_url, request).await;
            aster_drive::storage::remote_protocol::tunnel::server::complete(
                &primary_state,
                &remote_node,
                response,
            )
            .await
            .expect("reverse tunnel completion should succeed");
        }
    });
    (shutdown, handle)
}

async fn execute_test_reverse_tunnel_request(
    client: &aster_forge_http::HttpClient,
    follower_base_url: &str,
    request: aster_drive::storage::remote_protocol::tunnel::server::RemoteTunnelRequest,
) -> RemoteTunnelResponse {
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .expect("reverse tunnel test request method should parse");
    let response = client
        .request(
            method,
            format!("{}{}", follower_base_url, request.path_and_query),
        )
        .headers(reverse_tunnel_test_headers(request.headers))
        .body(request.body)
        .send()
        .await
        .expect("reverse tunnel test local request should succeed");
    aster_drive::storage::remote_protocol::tunnel::server::tunnel_response_from_reqwest(
        request.request_id,
        response,
    )
    .await
    .expect("reverse tunnel test response should convert")
}

fn reverse_tunnel_test_headers(headers: Vec<(String, String)>) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .expect("reverse tunnel test header name should parse");
        let value = reqwest::header::HeaderValue::from_str(&value)
            .expect("reverse tunnel test header value should parse");
        map.append(name, value);
    }
    map
}

async fn stop_test_reverse_tunnel_worker(
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
) {
    shutdown.cancel();
    match tokio::time::timeout(Duration::from_secs(7), handle).await {
        Ok(join_result) => join_result.expect("reverse tunnel test worker task failed"),
        Err(_) => panic!("reverse tunnel test worker did not shut down"),
    }
}

async fn start_production_reverse_tunnel_worker(
    follower_state: aster_drive::runtime::FollowerAppState,
) -> TestReverseTunnelHttpWorker {
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let handle = tokio::spawn(async move {
        aster_drive::storage::remote_protocol::tunnel::client::run_follower_tunnel_worker(
            web::Data::new(follower_state),
            worker_shutdown,
        )
        .await;
    });

    TestReverseTunnelHttpWorker { shutdown, handle }
}

async fn stop_test_reverse_tunnel_http_worker(worker: TestReverseTunnelHttpWorker) {
    stop_test_reverse_tunnel_worker(worker.shutdown, worker.handle).await;
}

async fn reconcile_and_ack_binding_control(state: &aster_drive::runtime::FollowerAppState) {
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    aster_drive::services::remote::binding_control::reconcile_all(state, &client).await;
    aster_drive::services::remote::binding_control::mark_all_applied(state).await;
    aster_drive::services::remote::binding_control::reconcile_all(state, &client).await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn send_signed_tunnel_json_raw(
    client: &aster_forge_http::HttpClient,
    remote_node: &aster_drive_model::entities::managed_follower::Model,
    master_url: &str,
    path: &str,
    value: serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    let body = serde_json::to_vec(&value).expect("tunnel JSON body should encode");
    let url = format!("{master_url}{path}");
    let timestamp = Utc::now().timestamp();
    let nonce = uuid::Uuid::new_v4().to_string();
    let digest = body_sha256_hex(&body);
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &remote_node.secret_key,
        "POST",
        path,
        timestamp,
        &nonce,
        Some(body.len() as u64),
        &digest,
    );
    let mut headers = internal_auth_headers(
        &remote_node.access_key,
        &timestamp.to_string(),
        &nonce,
        &signature,
    );
    headers.insert(
        "x-aster-content-sha256",
        reqwest::header::HeaderValue::from_str(&digest).unwrap(),
    );
    let response = client
        .post(url)
        .headers(headers)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .expect("signed tunnel HTTP request should send");
    let status = response.status();
    let body = response
        .bytes()
        .await
        .expect("signed tunnel HTTP response body should read");
    let value: serde_json::Value =
        serde_json::from_slice(&body).expect("signed tunnel response should be JSON");
    (status, value)
}

async fn send_remote_node_control_get_raw(
    client: &aster_forge_http::HttpClient,
    master_url: &str,
    path_and_query: &str,
    headers: reqwest::header::HeaderMap,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = client
        .get(format!("{master_url}{path_and_query}"))
        .headers(headers)
        .send()
        .await
        .expect("remote node control request should send");
    let status = response.status();
    let body = response
        .bytes()
        .await
        .expect("remote node control response body should read");
    let value = serde_json::from_slice(&body)
        .expect("remote node control response should use the API envelope");
    (status, value)
}

async fn send_signed_binding_state_raw(
    client: &aster_forge_http::HttpClient,
    remote_node: &aster_drive_model::entities::managed_follower::Model,
    master_url: &str,
    applied_revision: i64,
) -> (reqwest::StatusCode, serde_json::Value) {
    let path_and_query =
        format!("{REMOTE_NODE_BINDING_STATE_PATH}?applied_revision={applied_revision}");
    send_remote_node_control_get_raw(
        client,
        master_url,
        &path_and_query,
        signed_tunnel_http_headers(remote_node, "GET", &path_and_query, None),
    )
    .await
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn signed_tunnel_http_headers(
    remote_node: &aster_drive_model::entities::managed_follower::Model,
    method: &str,
    path: &str,
    content_length: Option<u64>,
) -> reqwest::header::HeaderMap {
    let timestamp = Utc::now().timestamp();
    let nonce = uuid::Uuid::new_v4().to_string();
    let signature = sign_internal_request(
        &remote_node.secret_key,
        method,
        path,
        timestamp,
        &nonce,
        content_length,
    );
    let mut headers = internal_auth_headers(
        &remote_node.access_key,
        &timestamp.to_string(),
        &nonce,
        &signature,
    );
    if let Some(content_length) = content_length {
        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            reqwest::header::HeaderValue::from_str(&content_length.to_string())
                .expect("content length header value should parse"),
        );
    }
    headers
}

fn internal_auth_headers(
    access_key: &str,
    timestamp: &str,
    nonce: &str,
    signature: &str,
) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::HeaderName::from_static(INTERNAL_AUTH_ACCESS_KEY_HEADER),
        reqwest::header::HeaderValue::from_str(access_key)
            .expect("access key header value should parse"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static(INTERNAL_AUTH_TIMESTAMP_HEADER),
        reqwest::header::HeaderValue::from_str(timestamp)
            .expect("timestamp header value should parse"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static(INTERNAL_AUTH_NONCE_HEADER),
        reqwest::header::HeaderValue::from_str(nonce).expect("nonce header value should parse"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static(INTERNAL_AUTH_SIGNATURE_HEADER),
        reqwest::header::HeaderValue::from_str(signature)
            .expect("signature header value should parse"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static(
            aster_drive::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER,
        ),
        reqwest::header::HeaderValue::from_str(empty_body_sha256())
            .expect("declared digest header value should parse"),
    );
    headers
}

async fn create_remote_policy(
    state: &aster_drive::runtime::PrimaryAppState,
    remote_node_id: i64,
    name: &str,
    base_path: &str,
) -> storage_policy::Model {
    create_remote_policy_with_options(
        state,
        remote_node_id,
        name,
        base_path,
        RemotePolicyTransferOptions::default(),
        5_242_880,
    )
    .await
}

async fn create_remote_policy_with_options(
    state: &aster_drive::runtime::PrimaryAppState,
    remote_node_id: i64,
    name: &str,
    base_path: &str,
    options: RemotePolicyTransferOptions,
    chunk_size: i64,
) -> storage_policy::Model {
    // Mirror the admin form's dynamic select flow: resolve a concrete target
    // through the remote target API, then persist its key in the new policy.
    let target_key = storage_target::list_remote(state, remote_node_id)
        .await
        .expect("remote storage targets should be listed before policy creation")
        .into_iter()
        .next()
        .expect("remote policy test node should expose a storage target")
        .target_key;
    create_remote_policy_via_service_with_options(
        state,
        remote_node_id,
        name,
        base_path,
        &target_key,
        options,
        chunk_size,
    )
    .await
}

async fn create_remote_policy_via_service_with_options(
    state: &aster_drive::runtime::PrimaryAppState,
    remote_node_id: i64,
    name: &str,
    base_path: &str,
    target_key: &str,
    options: RemotePolicyTransferOptions,
    chunk_size: i64,
) -> storage_policy::Model {
    let created = policy::create(
        state,
        policy::CreateStoragePolicyInput {
            name: name.to_string(),
            connection: common::remote_connection(
                base_path,
                Some(remote_node_id),
                Some(target_key.to_string()),
                options.download_strategy(),
                options.upload_strategy(),
            ),
            max_file_size: 0,
            chunk_size: Some(chunk_size),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect("remote policy should be created through connector service");
    policy_repo::find_by_id(state.writer_db(), created.id)
        .await
        .expect("created remote policy entity should be queryable")
}

/// Inserts a remote policy for protocol tests whose fake transport intentionally
/// does not expose the target-management API. Tests of policy admission must use
/// `create_remote_policy_via_service_with_options` instead.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_remote_policy_fixture_with_options(
    state: &aster_drive::runtime::PrimaryAppState,
    remote_node_id: i64,
    name: &str,
    base_path: &str,
    target_key: &str,
    options: RemotePolicyTransferOptions,
    chunk_size: i64,
) -> storage_policy::Model {
    let connector_config = common::remote_connector_config(
        base_path,
        Some(remote_node_id),
        Some(target_key.to_string()),
        options.download_strategy(),
        options.upload_strategy(),
    );
    let stored_config = aster_drive_storage::encode_storage_policy_config(
        aster_drive_storage::ConnectorConfigEnvelope::new(
            connector_config.connector_id,
            connector_config.schema_version,
            serde_json::to_value(connector_config.values).unwrap(),
        ),
        aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    )
    .unwrap();
    let now = Utc::now();
    let policy = policy_repo::create(
        state.writer_db(),
        storage_policy::ActiveModel {
            name: Set(name.to_string()),
            connector_id: Set("asterdrive.storage.remote".to_string()),
            storage_config: Set(aster_drive_model::types::StoredStoragePolicyConfig(
                stored_config,
            )),
            max_file_size: Set(0),
            chunk_size: Set(chunk_size),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes(
                "[]".to_string(),
            )),
            is_default: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    state
        .driver_registry
        .reload_policy_snapshot(&state.policy_snapshot, state.writer_db())
        .await
        .unwrap();
    policy
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn seed_remote_capabilities(
    state: &aster_drive::runtime::PrimaryAppState,
    remote_node_id: i64,
    capabilities: RemoteStorageCapabilities,
) {
    let mut remote_node: aster_drive_model::entities::managed_follower::ActiveModel =
        managed_follower_repo::find_by_id(state.writer_db(), remote_node_id)
            .await
            .expect("remote node should exist before seeding capabilities")
            .into();
    remote_node.last_capabilities =
        Set(serde_json::to_string(&capabilities).expect("remote capabilities should serialize"));
    remote_node.last_probe_error = Set(String::new());
    remote_node.last_probe_at = Set(Some(Utc::now()));
    remote_node.updated_at = Set(Utc::now());
    remote_node
        .update(state.writer_db())
        .await
        .expect("remote node capabilities should update");
    state
        .driver_registry
        .reload_managed_followers(state.writer_db())
        .await
        .expect("driver registry should reload seeded remote capabilities");
    state.driver_registry.invalidate_all();
}

fn remote_capabilities_without_capacity_endpoint() -> RemoteStorageCapabilities {
    let mut capabilities = RemoteStorageCapabilities::current();
    capabilities.supports_capacity = false;
    capabilities
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn set_policy_max_file_size(
    state: &aster_drive::runtime::PrimaryAppState,
    policy: &storage_policy::Model,
    max_file_size: i64,
) {
    let mut active: storage_policy::ActiveModel = policy.clone().into();
    active.max_file_size = Set(max_file_size);
    active.updated_at = Set(Utc::now());
    active
        .update(state.writer_db())
        .await
        .expect("policy max_file_size should update");
    state
        .driver_registry
        .reload_policy_snapshot(&state.policy_snapshot, state.writer_db())
        .await
        .expect("policy snapshot should reload after updating max_file_size");
    state.driver_registry.invalidate(policy.id);
}

async fn wait_for_remote_probe(
    state: &aster_drive::runtime::PrimaryAppState,
    node_id: i64,
) -> remote_node::RemoteNodeInfo {
    mark_remote_node_enrollment_completed(state, node_id).await;
    for attempt in 0..20 {
        match remote_node::test_connection(state, node_id).await {
            Ok(info) => return info,
            Err(error) if attempt < 19 => {
                tracing::debug!(attempt, node_id, "remote probe not ready yet: {error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("remote probe should eventually succeed: {error}"),
        }
    }

    unreachable!("remote probe retry loop should return or panic")
}

async fn wait_for_tunnel_error_persisted(
    state: &aster_drive::runtime::PrimaryAppState,
    node_id: i64,
    expected: &str,
) {
    for attempt in 0..20 {
        let remote_node = managed_follower_repo::find_by_id(state.writer_db(), node_id)
            .await
            .expect("remote node should be queryable while waiting for tunnel error");
        if remote_node.tunnel_runtime_error.contains(expected) {
            return;
        }
        if attempt < 19 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let remote_node = managed_follower_repo::find_by_id(state.writer_db(), node_id)
        .await
        .expect("remote node should be queryable after waiting for tunnel error");
    panic!(
        "expected persisted tunnel error to contain '{expected}', got '{}'",
        remote_node.tunnel_runtime_error
    );
}

async fn wait_for_stream_lane(
    state: &aster_drive::runtime::PrimaryAppState,
    node: &aster_drive_model::entities::managed_follower::Model,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = state
            .remote_protocol
            .tunnel_registry()
            .wait_for_stream_lane(node);
        if tokio::time::timeout(remaining, wait)
            .await
            .is_ok_and(|result| result.is_ok())
        {
            return;
        }
    }
    panic!(
        "expected reverse tunnel stream lane for remote node #{} to become available",
        node.id
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn mark_remote_node_enrollment_completed(
    state: &aster_drive::runtime::PrimaryAppState,
    node_id: i64,
) {
    if follower_enrollment_session_repo::has_completed_for_managed_follower(
        state.writer_db(),
        node_id,
    )
    .await
    .expect("remote node enrollment completion check should succeed")
    {
        return;
    }

    let now = Utc::now();
    follower_enrollment_session_repo::create(
        state.writer_db(),
        follower_enrollment_session::ActiveModel {
            managed_follower_id: Set(node_id),
            token_hash: Set(format!("test-token-{node_id}-{}", uuid::Uuid::new_v4())),
            ack_token_hash: Set(format!("test-ack-token-{node_id}-{}", uuid::Uuid::new_v4())),
            expires_at: Set(now + ChronoDuration::minutes(30)),
            redeemed_at: Set(Some(now)),
            acked_at: Set(Some(now)),
            invalidated_at: Set(None),
            created_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("remote node enrollment should be marked completed");
}

async fn create_managed_local_ingress_for_binding(
    provider_state: &aster_drive::runtime::PrimaryAppState,
    access_key: &str,
    base_path: &str,
) -> aster_drive::storage::remote_protocol::RemoteStorageTargetInfo {
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), access_key)
        .await
        .expect("provider master binding lookup should succeed")
        .expect("provider master binding should exist");
    storage_target::create(
        &provider_state.follower_view(),
        &binding,
        remote_local_target(format!("Managed {base_path}"), base_path.to_string()),
    )
    .await
    .expect("provider managed remote storage target should be created")
}

async fn setup_reverse_tunnel_ingress_profile_target(
    transport_mode: RemoteNodeTransportMode,
) -> (
    aster_drive::runtime::PrimaryAppState,
    TestHttpServer,
    aster_drive::runtime::PrimaryAppState,
    aster_drive_model::entities::managed_follower::Model,
    String,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: format!("managed-ingress-{transport_mode:?}").to_lowercase(),
            base_url: String::new(),
            transport_mode,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse tunnel ingress target node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse tunnel ingress target node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-managed-ingress".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created for reverse managed ingress");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current().with_remote_storage_target_connector_ids(vec![
            "asterdrive.storage.local".to_string(),
            "asterdrive.storage.s3".to_string(),
        ]),
    )
    .await;

    let (tunnel_shutdown, tunnel_handle) = start_test_reverse_tunnel_worker(
        consumer_state.clone(),
        consumer_node_model.clone(),
        provider_server.base_url.clone(),
    )
    .await;

    let listed = storage_target::list_remote(&consumer_state, consumer_node.id)
        .await
        .expect("reverse tunnel remote storage target list should use tunnel transport");
    assert!(
        listed.is_empty(),
        "fresh reverse tunnel managed ingress target should start without profiles"
    );

    assert_eq!(provider_binding.access_key, consumer_node_model.access_key);

    (
        provider_state,
        provider_server,
        consumer_state,
        consumer_node_model,
        provider_binding.storage_namespace,
        tunnel_shutdown,
        tunnel_handle,
    )
}

/// Verify remote storage targets use reverse tunnel without base url.
#[actix_web::test]
async fn test_remote_storage_targets_use_reverse_tunnel_without_base_url() {
    let (
        provider_state,
        provider_server,
        consumer_state,
        consumer_node_model,
        storage_namespace,
        tunnel_shutdown,
        tunnel_handle,
    ) = setup_reverse_tunnel_ingress_profile_target(RemoteNodeTransportMode::ReverseTunnel).await;

    let created = storage_target::create_remote(
        &consumer_state,
        consumer_node_model.id,
        remote_local_target("Reverse Landing".to_string(), "reverse-landing".to_string()),
    )
    .await
    .expect("reverse tunnel remote storage target create should not require base_url");
    assert_eq!(created.name, "Reverse Landing");

    let listed = storage_target::list_remote(&consumer_state, consumer_node_model.id)
        .await
        .expect("reverse tunnel remote storage target list should not require base_url");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].target_key, created.target_key);

    let updated = storage_target::update_remote(
        &consumer_state,
        consumer_node_model.id,
        &created.target_key,
        RemoteUpdateStorageTargetRequest {
            name: Some("Reverse Landing Updated".to_string()),
            connection: Some(crate::common::local_connection("reverse-landing-updated").storage),
        },
    )
    .await
    .expect("reverse tunnel remote storage target update should not require base_url");
    assert_eq!(updated.name, "Reverse Landing Updated");
    assert_eq!(
        updated.connector_config.values["base_path"],
        "reverse-landing-updated"
    );

    let client = RemoteStorageClient::new(
        &provider_server.base_url,
        &consumer_node_model.access_key,
        &consumer_node_model.secret_key,
    )
    .expect("managed ingress direct client should build for verification")
    .with_policy_context(&created.target_key, 0);
    client
        .put_bytes("reverse-managed-ingress.bin", b"reverse managed ingress")
        .await
        .expect("updated reverse tunnel remote storage target should accept remote writes");
    let stored_path = Path::new(
        &provider_state
            .config
            .server
            .follower
            .remote_storage_target_local_root,
    )
    .join("reverse-landing-updated")
    .join(storage_namespace)
    .join("reverse-managed-ingress.bin");
    assert_eq!(
        tokio::fs::read(&stored_path)
            .await
            .expect("reverse tunnel managed ingress payload should be stored"),
        b"reverse managed ingress"
    );

    storage_target::delete_remote(&consumer_state, consumer_node_model.id, &created.target_key)
        .await
        .expect("reverse tunnel remote storage target delete should not require base_url");
    let listed_after_delete = storage_target::list_remote(&consumer_state, consumer_node_model.id)
        .await
        .expect("reverse tunnel remote storage target list after delete should succeed");
    assert!(listed_after_delete.is_empty());

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

/// Verify remote storage targets auto empty base url uses reverse tunnel.
#[actix_web::test]
async fn test_remote_storage_targets_auto_empty_base_url_uses_reverse_tunnel() {
    let (
        _provider_state,
        provider_server,
        consumer_state,
        consumer_node_model,
        _storage_namespace,
        tunnel_shutdown,
        tunnel_handle,
    ) = setup_reverse_tunnel_ingress_profile_target(RemoteNodeTransportMode::Auto).await;

    let profile = storage_target::create_remote(
        &consumer_state,
        consumer_node_model.id,
        remote_local_target(
            "Auto Tunnel Landing".to_string(),
            "auto-tunnel-landing".to_string(),
        ),
    )
    .await
    .expect("auto remote storage target create should use reverse tunnel when base_url is empty");

    let listed = storage_target::list_remote(&consumer_state, consumer_node_model.id)
        .await
        .expect("auto remote storage target list should use reverse tunnel when base_url is empty");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].target_key, profile.target_key);

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

/// Verify remote storage target create rejects driver missing from capabilities.
#[tokio::test]
async fn test_remote_storage_target_create_rejects_driver_missing_from_capabilities() {
    let consumer_state = common::setup().await;
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "managed-ingress-capability-create-node".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current()
            .with_remote_storage_target_connector_ids(vec!["asterdrive.storage.local".to_string()]),
    )
    .await;

    let error = storage_target::create_remote(
        &consumer_state,
        consumer_node.id,
        remote_s3_target(
            "Unsupported S3".to_string(),
            "https://s3.example.com".to_string(),
            "bucket".to_string(),
            "unsupported-s3".to_string(),
        ),
    )
    .await
    .expect_err("primary should reject S3 when remote capabilities only declare local ingress");

    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetConnectorUnsupported
    );
    assert!(
        error.message().contains("asterdrive.storage.s3"),
        "unexpected error message: {}",
        error.message()
    );
}

/// Verify remote storage target update rejects driver missing from capabilities.
#[tokio::test]
async fn test_remote_storage_target_update_rejects_driver_missing_from_capabilities() {
    let consumer_state = common::setup().await;
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "managed-ingress-capability-update-node".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current()
            .with_remote_storage_target_connector_ids(vec!["asterdrive.storage.local".to_string()]),
    )
    .await;

    let error = storage_target::update_remote(
        &consumer_state,
        consumer_node.id,
        "profile-a",
        RemoteUpdateStorageTargetRequest {
            connection: Some(
                crate::common::s3_connection(
                    "https://s3.example.com",
                    "bucket",
                    "unsupported-s3",
                    "access",
                    "secret",
                )
                .storage,
            ),
            ..Default::default()
        },
    )
    .await
    .expect_err(
        "primary should reject update to S3 when remote capabilities only declare local ingress",
    );

    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetConnectorUnsupported
    );
    assert!(
        error.message().contains("asterdrive.storage.s3"),
        "unexpected error message: {}",
        error.message()
    );
}

/// Verify remote storage target update without driver change keeps remote authoritative.
#[tokio::test]
async fn test_remote_storage_target_update_without_driver_change_keeps_remote_authoritative() {
    let consumer_state = common::setup().await;
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "managed-ingress-capability-no-driver-update-node".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current().with_remote_storage_target_connector_ids(vec![]),
    )
    .await;

    let error = storage_target::update_remote(
        &consumer_state,
        consumer_node.id,
        "profile-a",
        RemoteUpdateStorageTargetRequest {
            connection: None,
            name: Some("Rename Only".to_string()),
        },
    )
    .await
    .expect_err("rename-only update should still be sent to the remote follower");

    assert_ne!(
        error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetConnectorUnsupported
    );
    assert_eq!(
        error.storage_error_kind(),
        Some(aster_drive_storage::StorageErrorKind::Transient),
        "rename-only update should reach the remote transport: {}",
        error.message(),
    );
}

#[actix_web::test]
async fn test_remote_storage_target_connector_descriptors_follow_remote_capabilities() {
    let provider_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let consumer_state = common::setup().await;
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "managed-ingress-driver-descriptor-node".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "descriptor-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current()
            .with_remote_storage_target_connector_ids(vec!["asterdrive.storage.local".to_string()]),
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let (token, _) = register_and_login!(app);
    let path = format!(
        "/api/v1/admin/remote-nodes/{}/storage-target-connectors",
        consumer_node.id
    );
    let req = test::TestRequest::get()
        .uri(&path)
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .to_request();
    let resp = test::call_service(&app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(resp).await;
    let descriptors = body["data"]["descriptors"]
        .as_array()
        .expect("driver descriptors response should contain data array");
    assert_eq!(descriptors.len(), 8);
    let local_descriptor = descriptors
        .iter()
        .find(|descriptor| descriptor["connector_id"] == "asterdrive.storage.local")
        .expect("follower catalog should include the local connector");
    assert!(local_descriptor.get("driver_type").is_none());
    assert_eq!(
        local_descriptor["fields"]
            .as_array()
            .expect("local descriptor fields should be an array")
            .iter()
            .map(|field| field["name"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["base_path", "content_dedup"]
    );

    for (method, path) in [
        (
            Method::GET,
            format!(
                "/api/v1/admin/remote-nodes/{}/ingress-profile-drivers",
                consumer_node.id
            ),
        ),
        (
            Method::GET,
            format!(
                "/api/v1/admin/remote-nodes/{}/ingress-profiles",
                consumer_node.id
            ),
        ),
        (
            Method::POST,
            format!(
                "/api/v1/admin/remote-nodes/{}/ingress-profiles",
                consumer_node.id
            ),
        ),
        (
            Method::PATCH,
            format!(
                "/api/v1/admin/remote-nodes/{}/ingress-profiles/legacy",
                consumer_node.id
            ),
        ),
        (
            Method::DELETE,
            format!(
                "/api/v1/admin/remote-nodes/{}/ingress-profiles/legacy",
                consumer_node.id
            ),
        ),
    ] {
        let req = test::TestRequest::default()
            .method(method)
            .uri(&path)
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::NOT_FOUND);
    }
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_removed_internal_ingress_profile_routes_return_not_found() {
    let provider_state = common::setup().await;
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    for (method, path) in [
        (Method::GET, "/api/v1/internal/storage/ingress-profiles"),
        (Method::POST, "/api/v1/internal/storage/ingress-profiles"),
        (
            Method::PATCH,
            "/api/v1/internal/storage/ingress-profiles/legacy",
        ),
        (
            Method::DELETE,
            "/api/v1/internal/storage/ingress-profiles/legacy",
        ),
    ] {
        let req = test::TestRequest::default()
            .method(method)
            .uri(path)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::NOT_FOUND);
    }
}

async fn write_temp_upload_file(
    state: &aster_drive::runtime::PrimaryAppState,
    name: &str,
    data: &[u8],
) -> PathBuf {
    let path = Path::new(&state.config.server.temp_dir).join(name);
    tokio::fs::create_dir_all(&state.config.server.temp_dir)
        .await
        .expect("test temp dir should exist");
    tokio::fs::write(&path, data)
        .await
        .expect("test temp upload file should be written");
    path
}

fn build_test_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("test png should encode");
    cursor.into_inner()
}

async fn collect_download_body(
    outcome: aster_drive::services::files::file::DownloadOutcome,
) -> Vec<u8> {
    match outcome {
        aster_drive::services::files::file::DownloadOutcome::Stream(streamed) => streamed
            .body
            .try_fold(Vec::new(), |mut acc, chunk| async move {
                acc.extend_from_slice(&chunk);
                Ok(acc)
            })
            .await
            .expect("download stream should succeed"),
        other => panic!("expected streaming remote download, got {other:?}"),
    }
}

async fn put_presigned_bytes(
    request: &aster_drive_storage::PresignedUploadRequest,
    data: Vec<u8>,
) -> reqwest::Response {
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    request
        .headers
        .iter()
        .fold(client.put(&request.url), |builder, (name, value)| {
            builder.header(name.as_str(), value.as_str())
        })
        .body(data)
        .send()
        .await
        .expect("presigned upload request should succeed")
}

async fn send_raw_http_request(base_url: &str, request: &[u8]) -> RawHttpResponse {
    let parsed = reqwest::Url::parse(base_url).expect("base URL should parse");
    let host = parsed.host_str().expect("base URL should contain host");
    let port = parsed
        .port_or_known_default()
        .expect("base URL should contain port");
    let mut stream = TcpStream::connect((host, port))
        .await
        .expect("raw HTTP test stream should connect");
    stream
        .write_all(request)
        .await
        .expect("raw HTTP request should be written");
    stream
        .shutdown()
        .await
        .expect("raw HTTP request stream should shutdown write half");

    let mut raw_response = Vec::new();
    stream
        .read_to_end(&mut raw_response)
        .await
        .expect("raw HTTP response should be readable");
    parse_raw_http_response(&raw_response)
}

fn parse_raw_http_response(raw: &[u8]) -> RawHttpResponse {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("raw HTTP response should contain header terminator");
    let header_text =
        std::str::from_utf8(&raw[..header_end]).expect("raw HTTP response headers should be utf-8");
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .expect("raw HTTP response should contain status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("raw HTTP status line should contain status code")
        .parse::<u16>()
        .expect("raw HTTP status code should parse");

    let mut headers = std::collections::HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let body_start = header_end + 4;
    let body_len = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| raw.len().saturating_sub(body_start));
    let body_end = body_start.saturating_add(body_len).min(raw.len());

    RawHttpResponse {
        status,
        headers,
        body: raw[body_start..body_end].to_vec(),
        trailing: raw[body_end..].to_vec(),
    }
}

fn snapshot_dir_tree(path: &Path) -> std::io::Result<std::collections::BTreeSet<String>> {
    fn walk(
        root: &Path,
        current: &Path,
        entries: &mut std::collections::BTreeSet<String>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                entries.insert(format!("{relative}/"));
                walk(root, &path, entries)?;
            } else {
                entries.insert(relative);
            }
        }
        Ok(())
    }

    let mut entries = std::collections::BTreeSet::new();
    if !path.exists() {
        return Ok(entries);
    }
    walk(path, path, &mut entries)?;
    Ok(entries)
}

fn snapshot_temp_roots(
    roots: &[String],
) -> std::io::Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>> {
    let mut snapshots = std::collections::BTreeMap::new();
    for root in roots {
        snapshots.insert(root.clone(), snapshot_dir_tree(Path::new(root))?);
    }
    Ok(snapshots)
}

fn provider_object_path(
    ingress_base_path: &str,
    storage_namespace: &str,
    remote_base_path: &str,
    storage_path: &str,
) -> PathBuf {
    let mut relative = PathBuf::from(storage_namespace.trim_matches('/'));
    if !remote_base_path.trim_matches('/').is_empty() {
        relative.push(remote_base_path.trim_matches('/'));
    }
    relative.push(storage_path.trim_start_matches('/'));
    Path::new(ingress_base_path).join(relative)
}

fn managed_ingress_object_path(
    provider_state: &aster_drive::runtime::PrimaryAppState,
    profile_base_path: &str,
    storage_namespace: &str,
    remote_base_path: &str,
    storage_path: &str,
) -> PathBuf {
    let ingress_base_path = Path::new(
        &provider_state
            .config
            .server
            .follower
            .remote_storage_target_local_root,
    )
    .join(profile_base_path);
    provider_object_path(
        ingress_base_path
            .to_str()
            .expect("managed ingress base path should be valid utf-8"),
        storage_namespace,
        remote_base_path,
        storage_path,
    )
}

async fn latest_audit_log(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    action: aster_drive_model::types::AuditAction,
) -> aster_drive_model::entities::audit_log::Model {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
    aster_drive_model::entities::audit_log::Entity::find()
        .filter(aster_drive_model::entities::audit_log::Column::Action.eq(action))
        .order_by_desc(aster_drive_model::entities::audit_log::Column::Id)
        .one(state.writer_db())
        .await
        .expect("audit log query should succeed")
        .expect("audit log entry should exist")
}

fn audit_details(entry: &aster_drive_model::entities::audit_log::Model) -> serde_json::Value {
    serde_json::from_str(
        entry
            .details
            .as_deref()
            .expect("audit details should exist"),
    )
    .expect("audit details should parse")
}

async fn remote_driver_for_policy_connection_test_objects(
    provider_state: &aster_drive::runtime::PrimaryAppState,
    profile_base_path: &str,
    storage_namespace: &str,
    remote_base_path: &str,
) -> Vec<String> {
    let base_dir = managed_ingress_object_path(
        provider_state,
        profile_base_path,
        storage_namespace,
        remote_base_path,
        "",
    );
    snapshot_dir_tree(&base_dir)
        .expect("managed ingress test object directory should be readable")
        .into_iter()
        .collect()
}

fn path_and_query_from_url(url: &str) -> String {
    let parsed = reqwest::Url::parse(url).expect("test URL should parse");
    match parsed.query() {
        Some(query) => format!("{}?{query}", parsed.path()),
        None => parsed.path().to_string(),
    }
}

fn rewrite_path_query_param(path_and_query: &str, key: &str, value: Option<&str>) -> String {
    let mut parsed = reqwest::Url::parse(&format!("http://example.invalid{path_and_query}"))
        .expect("test path and query should parse");
    let existing_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .into_owned()
        .filter(|(existing_key, _)| existing_key != key)
        .collect();
    parsed.set_query(None);
    {
        let mut query = parsed.query_pairs_mut();
        for (existing_key, existing_value) in existing_pairs {
            query.append_pair(&existing_key, &existing_value);
        }
        if let Some(value) = value {
            query.append_pair(key, value);
        }
    }
    path_and_query_from_url(parsed.as_str())
}

struct BrowserPresignedCorsFixture {
    provider_state: aster_drive::runtime::PrimaryAppState,
    presigned_path: String,
}

async fn setup_browser_presigned_cors_fixture(
    label: &str,
    master_url: &str,
) -> BrowserPresignedCorsFixture {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: format!("{label}-node"),
            base_url: "http://provider.example.com".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: format!("{label}-binding"),
            master_url: master_url.to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        remote_capabilities_without_capacity_endpoint(),
    )
    .await;

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        &format!("Remote Presigned {label} Policy"),
        &format!("{label}-base"),
        &remote_target.target_key,
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, &format!("{label}-folder"), None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let init = upload::init_upload(
        &consumer_state,
        user.id,
        &format!("{label}.bin"),
        32,
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");

    BrowserPresignedCorsFixture {
        provider_state,
        presigned_path: path_and_query_from_url(
            &init
                .presigned_request
                .expect("presigned mode should return presigned_request")
                .url,
        ),
    }
}

#[tokio::test]
async fn test_remote_storage_target_handles_remote_writes_without_legacy_binding_policy() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let managed_root = PathBuf::from(
        &provider_state
            .config
            .server
            .follower
            .remote_storage_target_local_root,
    );
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "managed-ingress-node".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "managed-ingress-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let profile = storage_target::create_remote(
        &consumer_state,
        consumer_node.id,
        remote_local_target("Managed Local".to_string(), "managed-a".to_string()),
    )
    .await
    .expect("managed remote storage target should be created through primary");
    assert_eq!(profile.applied_revision, profile.desired_revision);

    let client = RemoteStorageClient::new(
        &provider_server.base_url,
        &consumer_node_model.access_key,
        &consumer_node_model.secret_key,
    )
    .expect("managed ingress client should build");
    let missing_target_error = client
        .put_bytes("missing-target.bin", b"must not be written")
        .await
        .expect_err("remote object writes without target_key must be rejected");
    assert_eq!(
        missing_target_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetRequired
    );
    let client = client.with_policy_context(&profile.target_key, 0);
    client
        .put_bytes("managed-ingress.bin", b"managed ingress payload")
        .await
        .expect("managed ingress write should not depend on legacy binding policy fields");

    let stored_path = Path::new(
        &provider_state
            .config
            .server
            .follower
            .remote_storage_target_local_root,
    )
    .join("managed-a")
    .join(provider_binding.storage_namespace)
    .join("managed-ingress.bin");
    let stored = tokio::fs::read(&stored_path)
        .await
        .expect("managed ingress payload should land under managed ingress root");
    assert_eq!(stored, b"managed ingress payload");

    provider_server.stop().await;
    let _ = tokio::fs::remove_dir_all(managed_root.join("managed-a")).await;
    let _ = tokio::fs::remove_dir(&managed_root).await;
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_remote_policy_uses_selected_remote_storage_target_key() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let managed_root = PathBuf::from(
        &provider_state
            .config
            .server
            .follower
            .remote_storage_target_local_root,
    );
    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "selected-target-node".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "selected-target-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let other_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        "other-target",
    )
    .await;
    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let selected_target = storage_target::create_remote(
        &consumer_state,
        consumer_node.id,
        remote_local_target("Selected Target".to_string(), "selected-target".to_string()),
    )
    .await
    .expect("selected remote storage target should be created through primary");

    let legacy_connector_config = common::remote_connector_config(
        "legacy-prefix",
        Some(consumer_node.id),
        None,
        RemoteDownloadStrategy::RelayStream,
        RemoteUploadStrategy::RelayStream,
    );
    let legacy_policy = policy_repo::create(
        consumer_state.writer_db(),
        storage_policy::ActiveModel {
            name: Set("Legacy Unbound Remote Policy".to_string()),
            connector_id: Set("asterdrive.storage.remote".to_string()),
            storage_config: Set(aster_drive_model::types::StoredStoragePolicyConfig(
                aster_drive_storage::encode_storage_policy_config(
                    aster_drive_storage::ConnectorConfigEnvelope::new(
                        legacy_connector_config.connector_id,
                        legacy_connector_config.schema_version,
                        serde_json::to_value(legacy_connector_config.values).unwrap(),
                    ),
                    aster_drive_storage::StoragePolicyBehaviorConfig::default(),
                )
                .unwrap(),
            )),
            max_file_size: Set(0),
            chunk_size: Set(5_242_880),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes(
                "[]".to_string(),
            )),
            is_default: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    policy::update(
        &consumer_state,
        legacy_policy.id,
        policy::UpdateStoragePolicyInput {
            connector_config: Some(common::remote_connector_config(
                "legacy-prefix",
                Some(consumer_node.id),
                Some(selected_target.target_key.clone()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            )),
            ..Default::default()
        },
    )
    .await
    .expect("legacy unbound policy may select one explicit target");

    let missing_target_error = policy::create(
        &consumer_state,
        policy::CreateStoragePolicyInput {
            name: "Missing Target Policy".to_string(),
            connection: common::remote_connection(
                "policy-prefix",
                Some(consumer_node.id),
                Some("rst_missing".to_string()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            ),
            max_file_size: 0,
            chunk_size: Some(5_242_880),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect_err("remote policy must reject a target absent from the selected follower");
    assert_eq!(
        missing_target_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetNotFound
    );

    let other_target_row = remote_storage_target_repo::find_by_binding_and_target_key(
        provider_state.writer_db(),
        provider_binding.id,
        &other_target.target_key,
    )
    .await
    .unwrap()
    .unwrap();
    let mut unavailable_target: aster_drive_model::entities::remote_storage_target::ActiveModel =
        other_target_row.clone().into();
    unavailable_target.last_error = Set("injected target failure".to_string());
    unavailable_target
        .update(provider_state.writer_db())
        .await
        .unwrap();
    let unavailable_error = policy::create(
        &consumer_state,
        policy::CreateStoragePolicyInput {
            name: "Unavailable Target Policy".to_string(),
            connection: common::remote_connection(
                "policy-prefix",
                Some(consumer_node.id),
                Some(other_target.target_key.clone()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            ),
            max_file_size: 0,
            chunk_size: Some(5_242_880),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect_err("remote policy must reject a target with an apply error");
    assert_eq!(
        unavailable_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetUnavailable
    );
    let mut pending_target: aster_drive_model::entities::remote_storage_target::ActiveModel =
        other_target_row.into();
    pending_target.desired_revision = Set(2);
    pending_target.last_error = Set(String::new());
    pending_target
        .update(provider_state.writer_db())
        .await
        .unwrap();
    let pending_error = policy::create(
        &consumer_state,
        policy::CreateStoragePolicyInput {
            name: "Pending Target Policy".to_string(),
            connection: common::remote_connection(
                "policy-prefix",
                Some(consumer_node.id),
                Some(other_target.target_key.clone()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            ),
            max_file_size: 0,
            chunk_size: Some(5_242_880),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect_err("remote policy must reject a target pending apply");
    assert_eq!(
        pending_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetNotApplied
    );

    let remote_policy = create_remote_policy_via_service_with_options(
        &consumer_state,
        consumer_node.id,
        "Selected Target Policy",
        "policy-prefix",
        &selected_target.target_key,
        RemotePolicyTransferOptions::default(),
        5_242_880,
    )
    .await;
    assert_eq!(
        common::remote_policy_config(&remote_policy)
            .remote_storage_target_key
            .as_deref(),
        Some(selected_target.target_key.as_str())
    );
    let other_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "other-selected-target-node".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("second remote node should be created");

    for connector_config in [
        common::remote_connector_config(
            "policy-prefix",
            Some(consumer_node.id),
            Some(other_target.target_key.clone()),
            RemoteDownloadStrategy::RelayStream,
            RemoteUploadStrategy::RelayStream,
        ),
        common::remote_connector_config(
            "moved-prefix",
            Some(consumer_node.id),
            Some(selected_target.target_key.clone()),
            RemoteDownloadStrategy::RelayStream,
            RemoteUploadStrategy::RelayStream,
        ),
        common::remote_connector_config(
            "policy-prefix",
            Some(other_node.id),
            Some(selected_target.target_key.clone()),
            RemoteDownloadStrategy::RelayStream,
            RemoteUploadStrategy::RelayStream,
        ),
    ] {
        let error = policy::update(
            &consumer_state,
            remote_policy.id,
            policy::UpdateStoragePolicyInput {
                connector_config: Some(connector_config),
                ..Default::default()
            },
        )
        .await
        .expect_err("remote policy physical location must be immutable");
        assert_eq!(
            error.api_error_code(),
            ApiErrorCode::PolicyRemoteStorageLocationImmutable
        );
    }

    let updated_policy = policy::update(
        &consumer_state,
        remote_policy.id,
        policy::UpdateStoragePolicyInput {
            connector_config: Some(common::remote_connector_config(
                "policy-prefix",
                Some(consumer_node.id),
                Some(selected_target.target_key.clone()),
                RemoteDownloadStrategy::Presigned,
                RemoteUploadStrategy::RelayStream,
            )),
            ..Default::default()
        },
    )
    .await
    .expect("remote transfer strategy may change without moving the storage location");
    assert_eq!(
        common::remote_policy_config(
            &policy_repo::find_by_id(consumer_state.writer_db(), updated_policy.id)
                .await
                .unwrap()
        )
        .remote_download_strategy,
        RemoteDownloadStrategy::Presigned
    );

    storage_target::update_remote(
        &consumer_state,
        consumer_node.id,
        &selected_target.target_key,
        RemoteUpdateStorageTargetRequest {
            connection: Some(crate::common::local_connection("selected-target").storage),
            ..Default::default()
        },
    )
    .await
    .expect("referenced target may retain the same connector config for credential rotation");

    let target_update_error = storage_target::update_remote(
        &consumer_state,
        consumer_node.id,
        &selected_target.target_key,
        RemoteUpdateStorageTargetRequest {
            connection: Some(crate::common::local_connection("moved-target").storage),
            ..Default::default()
        },
    )
    .await
    .expect_err("referenced target physical configuration must be immutable");
    assert_eq!(
        target_update_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetReferenced
    );
    let renamed_target = storage_target::update_remote(
        &consumer_state,
        consumer_node.id,
        &selected_target.target_key,
        RemoteUpdateStorageTargetRequest {
            name: Some("Selected Target Renamed".to_string()),
            ..Default::default()
        },
    )
    .await
    .expect("referenced target display name may change");
    assert_eq!(renamed_target.name, "Selected Target Renamed");

    let delete_error = storage_target::delete_remote(
        &consumer_state,
        consumer_node.id,
        &selected_target.target_key,
    )
    .await
    .expect_err("referenced remote storage target must not be deleted");
    for key in [
        format!(" {}", selected_target.target_key),
        format!("{} ", selected_target.target_key),
    ] {
        let error = storage_target::delete_remote(&consumer_state, consumer_node.id, &key)
            .await
            .unwrap_err();
        assert!(error.message().contains("canonical"));
    }

    assert_eq!(
        delete_error.api_error_code(),
        ApiErrorCode::RemoteStorageTargetReferenced
    );
    assert!(
        storage_target::list_remote(&consumer_state, consumer_node.id)
            .await
            .unwrap()
            .iter()
            .any(|target| target.target_key == selected_target.target_key)
    );

    let app = create_test_app!(consumer_state.clone());
    let (admin_token, _) = register_and_login!(app);
    let policy_patch = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/policies/{}", remote_policy.id))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "connector_config": common::remote_connector_config(
                "policy-prefix",
                Some(consumer_node.id),
                Some(other_target.target_key.clone()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            )
        }))
        .to_request();
    let policy_patch_response = test::call_service(&app, policy_patch).await;
    assert_eq!(
        policy_patch_response.status(),
        actix_web::http::StatusCode::BAD_REQUEST
    );
    let policy_patch_body: serde_json::Value = test::read_body_json(policy_patch_response).await;
    assert_eq!(
        policy_patch_body["code"],
        ApiErrorCode::PolicyRemoteStorageLocationImmutable.as_str()
    );

    let target_patch = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/remote-nodes/{}/storage-targets/{}",
            consumer_node.id, selected_target.target_key
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(RemoteUpdateStorageTargetRequest {
            name: None,
            connection: Some(crate::common::local_connection("api-moved-target").storage),
        })
        .to_request();
    let target_patch_response = test::call_service(&app, target_patch).await;
    assert_eq!(
        target_patch_response.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED
    );
    let target_patch_body: serde_json::Value = test::read_body_json(target_patch_response).await;
    assert_eq!(
        target_patch_body["code"],
        ApiErrorCode::RemoteStorageTargetReferenced.as_str()
    );

    let target_delete = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/admin/remote-nodes/{}/storage-targets/{}",
            consumer_node.id, selected_target.target_key
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let target_delete_response = test::call_service(&app, target_delete).await;
    assert_eq!(
        target_delete_response.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED
    );
    let target_delete_body: serde_json::Value = test::read_body_json(target_delete_response).await;
    assert_eq!(
        target_delete_body["code"],
        ApiErrorCode::RemoteStorageTargetReferenced.as_str()
    );

    let driver = consumer_state
        .driver_registry()
        .get_driver(&remote_policy)
        .expect("remote policy driver should resolve");
    driver
        .put("selected.bin", b"selected target payload")
        .await
        .expect("remote policy should write through selected target");

    let selected_path = managed_ingress_object_path(
        &provider_state,
        "selected-target",
        &provider_binding.storage_namespace,
        "policy-prefix",
        "selected.bin",
    );
    let other_path = managed_ingress_object_path(
        &provider_state,
        "other-target",
        &provider_binding.storage_namespace,
        "policy-prefix",
        "selected.bin",
    );
    assert_eq!(
        tokio::fs::read(&selected_path)
            .await
            .expect("selected target object should exist"),
        b"selected target payload"
    );
    assert!(
        tokio::fs::metadata(&other_path).await.is_err(),
        "selected policy object must not be written to another target"
    );

    provider_server.stop().await;
    let _ = tokio::fs::remove_dir_all(managed_root.join("selected-target")).await;
    let _ = tokio::fs::remove_dir_all(managed_root.join("other-target")).await;
    let _ = tokio::fs::remove_dir(&managed_root).await;
}

#[tokio::test]
async fn test_follower_internal_storage_records_object_audit_logs() {
    let provider_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let (binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "object-audit-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: "object-audit-ak".to_string(),
            secret_key: "object-audit-sk".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target = create_managed_local_ingress_for_binding(
        &provider_state,
        &binding.access_key,
        "object-audit",
    )
    .await;

    let client = RemoteStorageClient::new(
        &provider_server.base_url,
        &binding.access_key,
        &binding.secret_key,
    )
    .expect("remote storage client should build")
    .with_policy_context(&target.target_key, 0);
    client
        .put_bytes("audit-object.bin", b"audit payload")
        .await
        .expect("object write should succeed");
    let write_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerObjectWrite,
    )
    .await;
    assert_eq!(write_entry.user_id, 0);
    assert_eq!(write_entry.entity_name.as_deref(), Some("audit-object.bin"));
    let write_details = audit_details(&write_entry);
    assert_eq!(write_details["binding_id"], binding.id);
    assert_eq!(write_details["object_key"], "audit-object.bin");
    assert_eq!(write_details["size"], 13);
    assert!(
        write_details["storage_path"]
            .as_str()
            .expect("storage path should be string")
            .ends_with("/audit-object.bin")
    );

    let downloaded = client
        .get_bytes("audit-object.bin")
        .await
        .expect("object read should succeed");
    assert_eq!(downloaded, b"audit payload");
    let read_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerObjectRead,
    )
    .await;
    assert_eq!(read_entry.entity_name.as_deref(), Some("audit-object.bin"));
    let read_details = audit_details(&read_entry);
    assert_eq!(read_details["binding_id"], binding.id);
    assert_eq!(read_details["object_key"], "audit-object.bin");
    assert_eq!(read_details["size"], 13);
    assert_eq!(read_details["partial"], false);

    client
        .delete("audit-object.bin")
        .await
        .expect("object delete should succeed");
    let delete_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerObjectDelete,
    )
    .await;
    assert_eq!(
        delete_entry.entity_name.as_deref(),
        Some("audit-object.bin")
    );
    let delete_details = audit_details(&delete_entry);
    assert_eq!(delete_details["binding_id"], binding.id);
    assert_eq!(delete_details["object_key"], "audit-object.bin");

    client
        .put_bytes("audit-part-a.bin", b"abc")
        .await
        .expect("first compose part write should succeed");
    client
        .put_bytes("audit-part-b.bin", b"def")
        .await
        .expect("second compose part write should succeed");
    let composed = client
        .compose_objects(
            "audit-composed.bin",
            vec![
                "audit-part-a.bin".to_string(),
                "audit-part-b.bin".to_string(),
            ],
            6,
        )
        .await
        .expect("object compose should succeed");
    assert_eq!(composed.bytes_written, 6);
    let compose_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerObjectCompose,
    )
    .await;
    assert_eq!(
        compose_entry.entity_name.as_deref(),
        Some("audit-composed.bin")
    );
    let compose_details = audit_details(&compose_entry);
    assert_eq!(compose_details["binding_id"], binding.id);
    assert_eq!(compose_details["object_key"], "audit-composed.bin");
    assert_eq!(compose_details["size"], 6);
    assert_eq!(compose_details["bytes_written"], 6);
    assert_eq!(
        compose_details["parts"],
        serde_json::json!(["audit-part-a.bin", "audit-part-b.bin"])
    );
    assert!(
        compose_details["storage_path"]
            .as_str()
            .expect("compose storage path should be string")
            .ends_with("/audit-composed.bin")
    );

    provider_server.stop().await;
}

/// Verify follower internal storage records binding and profile audit logs.
#[tokio::test]
async fn test_follower_internal_storage_records_binding_and_profile_audit_logs() {
    let provider_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let (binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "profile-audit-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: "profile-audit-ak".to_string(),
            secret_key: "profile-audit-sk".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");

    let client = RemoteStorageClient::new(
        &provider_server.base_url,
        &binding.access_key,
        &binding.secret_key,
    )
    .expect("remote storage client should build");
    client
        .sync_binding(&RemoteBindingSyncRequest {
            name: "profile-audit-renamed".to_string(),
            is_enabled: false,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 2,
        })
        .await
        .expect("binding sync should succeed");
    let synced_binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &binding.access_key)
            .await
            .expect("synced binding lookup should succeed")
            .expect("synced binding should exist");
    assert_eq!(
        synced_binding.resolved_transport,
        ResolvedRemoteTransport::Direct
    );
    let sync_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerBindingSync,
    )
    .await;
    assert_eq!(sync_entry.entity_id, Some(binding.id));
    assert_eq!(
        sync_entry.entity_name.as_deref(),
        Some("profile-audit-renamed")
    );
    let sync_details = audit_details(&sync_entry);
    assert_eq!(sync_details["binding_id"], binding.id);
    assert_eq!(sync_details["name"], "profile-audit-renamed");
    assert_eq!(sync_details["is_enabled"], false);
    assert!(sync_details.get("access_key").is_none());

    client
        .sync_binding(&RemoteBindingSyncRequest {
            name: "profile-audit-renamed".to_string(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::ReverseTunnel,
            desired_revision: 3,
        })
        .await
        .expect("binding should be re-enabled for profile operations");
    let reenabled_binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &binding.access_key)
            .await
            .expect("re-enabled binding lookup should succeed")
            .expect("re-enabled binding should exist");
    assert_eq!(
        reenabled_binding.resolved_transport,
        ResolvedRemoteTransport::ReverseTunnel
    );

    let profile = client
        .create_storage_target(&remote_local_target(
            "Profile Audit Local".to_string(),
            "profile-audit-a".to_string(),
        ))
        .await
        .expect("remote storage target create should succeed");
    let create_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerStorageTargetCreate,
    )
    .await;
    assert_eq!(
        create_entry.entity_name.as_deref(),
        Some(profile.target_key.as_str())
    );
    let create_details = audit_details(&create_entry);
    assert_eq!(create_details["binding_id"], binding.id);
    assert_eq!(create_details["target_key"], profile.target_key);
    assert_eq!(create_details["driver_type"], "asterdrive.storage.local");
    assert!(create_details.get("is_default").is_none());

    let updated = client
        .update_storage_target(
            &profile.target_key,
            &RemoteUpdateStorageTargetRequest {
                name: Some("Profile Audit Updated".to_string()),
                connection: Some(crate::common::local_connection("profile-audit-b").storage),
            },
        )
        .await
        .expect("remote storage target update should succeed");
    let update_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerStorageTargetUpdate,
    )
    .await;
    assert_eq!(
        update_entry.entity_name.as_deref(),
        Some(updated.target_key.as_str())
    );
    let update_details = audit_details(&update_entry);
    assert_eq!(update_details["binding_id"], binding.id);
    assert_eq!(update_details["target_key"], updated.target_key);
    assert_eq!(update_details["driver_type"], "asterdrive.storage.local");
    assert!(update_details.get("is_default").is_none());

    client
        .delete_storage_target(&profile.target_key)
        .await
        .expect("remote storage target delete should succeed");
    let delete_entry = latest_audit_log(
        &provider_state,
        aster_drive_model::types::AuditAction::FollowerStorageTargetDelete,
    )
    .await;
    assert_eq!(
        delete_entry.entity_name.as_deref(),
        Some(profile.target_key.as_str())
    );
    let delete_details = audit_details(&delete_entry);
    assert_eq!(delete_details["binding_id"], binding.id);
    assert_eq!(delete_details["target_key"], profile.target_key);
    assert_eq!(delete_details["driver_type"], "asterdrive.storage.local");
    assert!(delete_details.get("is_default").is_none());

    provider_server.stop().await;
}

#[tokio::test]
async fn test_remote_storage_target_api_isolates_multiple_primary_bindings() {
    let provider_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let (binding_a, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "primary-a".to_string(),
            master_url: "http://primary-a.example.com".to_string(),
            access_key: "managed-ak-a".to_string(),
            secret_key: "managed-sk-a".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding a should be created");
    let (binding_b, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "primary-b".to_string(),
            master_url: "http://primary-b.example.com".to_string(),
            access_key: "managed-ak-b".to_string(),
            secret_key: "managed-sk-b".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding b should be created");
    assert_ne!(binding_a.storage_namespace, binding_b.storage_namespace);

    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");

    let client_a =
        RemoteStorageClient::new(&provider_server.base_url, "managed-ak-a", "managed-sk-a")
            .expect("remote storage client should build");
    let client_b =
        RemoteStorageClient::new(&provider_server.base_url, "managed-ak-b", "managed-sk-b")
            .expect("remote storage client should build");

    let target_a = client_a
        .create_storage_target(&remote_local_target(
            "Managed A".to_string(),
            "shared-profile".to_string(),
        ))
        .await
        .expect("managed remote storage target should be created for binding a");
    let target_b = client_b
        .create_storage_target(&remote_local_target(
            "Managed B".to_string(),
            "shared-profile".to_string(),
        ))
        .await
        .expect("managed remote storage target should be created for binding b");
    assert_eq!(
        target_a.connector_config.values["base_path"],
        "shared-profile"
    );
    assert_eq!(
        target_b.connector_config.values["base_path"],
        "shared-profile"
    );
    let client_a = client_a.with_policy_context(&target_a.target_key, 0);
    let client_b = client_b.with_policy_context(&target_b.target_key, 0);

    client_a
        .put_bytes("same.bin", b"payload-from-a")
        .await
        .expect("binding a should write object");
    client_b
        .put_bytes("same.bin", b"payload-from-b")
        .await
        .expect("binding b should write object");

    let path_a = managed_ingress_object_path(
        &provider_state,
        "shared-profile",
        &binding_a.storage_namespace,
        "",
        "same.bin",
    );
    let path_b = managed_ingress_object_path(
        &provider_state,
        "shared-profile",
        &binding_b.storage_namespace,
        "",
        "same.bin",
    );
    assert_eq!(
        tokio::fs::read(&path_a)
            .await
            .expect("binding a object should exist"),
        b"payload-from-a"
    );
    assert_eq!(
        tokio::fs::read(&path_b)
            .await
            .expect("binding b object should exist"),
        b"payload-from-b"
    );
    assert_eq!(
        client_a
            .get_bytes("same.bin")
            .await
            .expect("binding a should read its object"),
        b"payload-from-a"
    );
    assert_eq!(
        client_b
            .get_bytes("same.bin")
            .await
            .expect("binding b should read its object"),
        b"payload-from-b"
    );
    assert_eq!(
        client_a
            .list_paths(None)
            .await
            .expect("binding a list should succeed"),
        vec!["same.bin".to_string()]
    );
    assert_eq!(
        client_a
            .list_paths(Some("."))
            .await
            .expect("binding a root prefix list should succeed"),
        vec!["same.bin".to_string()]
    );
    assert_eq!(
        client_b
            .list_paths(None)
            .await
            .expect("binding b list should succeed"),
        vec!["same.bin".to_string()]
    );

    let profile_a = storage_target::create(
        &provider_state.follower_view(),
        &binding_a,
        remote_local_target("Second A".to_string(), "secondary-a".to_string()),
    )
    .await
    .expect("binding a should allow additional scoped profiles");
    let profiles_b = client_b
        .list_storage_targets()
        .await
        .expect("binding b profiles should list");
    assert_eq!(
        profile_a.connector_config.values["base_path"],
        "secondary-a"
    );
    assert_eq!(profiles_b.len(), 1);
    assert_eq!(
        profiles_b[0].connector_config.values["base_path"],
        "shared-profile"
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_disabled_master_binding_rejects_storage_target_writes_but_keeps_sync_and_list() {
    let provider_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let (binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "disabled-write-binding".to_string(),
            master_url: "http://primary.example.com".to_string(),
            access_key: "disabled-write-ak".to_string(),
            secret_key: "disabled-write-sk".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");

    let client = RemoteStorageClient::new(
        &provider_server.base_url,
        &binding.access_key,
        &binding.secret_key,
    )
    .expect("remote storage client should build");
    let target = client
        .create_storage_target(&remote_local_target(
            "Enabled Local".to_string(),
            "disabled-write-profile".to_string(),
        ))
        .await
        .expect("enabled binding should create storage targets");

    // 模拟 master 禁用节点后 binding sync 推送 is_enabled=false
    client
        .sync_binding(&RemoteBindingSyncRequest {
            name: "disabled-write-binding".to_string(),
            is_enabled: false,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 2,
        })
        .await
        .expect("binding sync must stay available while disabled");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload after disable");

    // 写操作必须被拒绝；读列表与 sync 保持放行
    for (action, write) in [
        (
            "create",
            WriteAction::Create(remote_local_target(
                "While Disabled".to_string(),
                "disabled-write-2".to_string(),
            )),
        ),
        (
            "update",
            WriteAction::Update(RemoteUpdateStorageTargetRequest {
                name: Some("Renamed While Disabled".to_string()),
                connection: None,
            }),
        ),
        ("delete", WriteAction::Delete),
    ] {
        let error = match &write {
            WriteAction::Create(input) => client
                .create_storage_target(input)
                .await
                .expect_err("disabled binding must not create storage targets"),
            WriteAction::Update(input) => client
                .update_storage_target(&target.target_key, input)
                .await
                .expect_err("disabled binding must not update storage targets"),
            WriteAction::Delete => client
                .delete_storage_target(&target.target_key)
                .await
                .expect_err("disabled binding must not delete storage targets"),
        };
        assert!(
            error.message().contains("disabled"),
            "{action} while disabled must be rejected, got: {}",
            error.message()
        );
    }

    client
        .list_storage_targets()
        .await
        .expect("list must remain available while disabled");

    // 重新启用（sync 放行）后写操作恢复
    client
        .sync_binding(&RemoteBindingSyncRequest {
            name: "disabled-write-binding".to_string(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 3,
        })
        .await
        .expect("binding sync should re-enable the binding");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload after re-enable");
    client
        .update_storage_target(
            &target.target_key,
            &RemoteUpdateStorageTargetRequest {
                name: Some("Renamed After Re-enable".to_string()),
                connection: None,
            },
        )
        .await
        .expect("re-enabled binding should update storage targets again");

    provider_server.stop().await;
}

enum WriteAction {
    Create(aster_drive::storage::remote_protocol::RemoteCreateStorageTargetRequest),
    Update(RemoteUpdateStorageTargetRequest),
    Delete,
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_presigned_put_rejects_payload_exceeding_ingress_limit() {
    let provider_state = common::setup().await;
    let provider_default_policy = provider_state
        .policy_snapshot
        .system_default_policy()
        .expect("provider default ingress policy should exist");
    set_policy_max_file_size(&provider_state, &provider_default_policy, 8).await;

    let access_key = "limit-access-key";
    let secret_key = "limit-secret-key";
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "limit-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, access_key, access_key).await;

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = "/api/v1/internal/storage/objects/too-large.bin";
    let request_target = format!(
        "{path}?target_key={}&max_file_size=8",
        urlencoding::encode(&target.target_key)
    );
    let expires_at = Utc::now().timestamp() + 300;
    let signature =
        sign_presigned_request(secret_key, "PUT", &request_target, access_key, expires_at);
    let req = test::TestRequest::put()
        .uri(&format!(
            "{request_target}&drive-access_key={access_key}&aster_expires={expires_at}&aster_signature={signature}"
        ))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "16"))
        .set_payload(vec![b'x'; 16])
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "file.too_large");
    assert_eq!(body["msg"], "object size 16 exceeds limit 8");
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_presigned_put_ignores_bytes_beyond_declared_content_length() {
    let provider_state = common::setup().await;

    let access_key = "declared-length-access-key";
    let secret_key = "declared-length-secret-key";
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "declared-length-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, access_key, access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");

    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let parsed_server_url =
        reqwest::Url::parse(&provider_server.base_url).expect("provider base_url should parse");
    let host = parsed_server_url
        .host_str()
        .expect("provider base_url should contain host");
    let port = parsed_server_url
        .port_or_known_default()
        .expect("provider base_url should contain port");
    let object_key = "declared-length-only.bin";
    let path = format!("/api/v1/internal/storage/objects/{object_key}");
    let signed_path = format!(
        "{path}?target_key={}&max_file_size=0",
        urlencoding::encode(&target.target_key)
    );
    let expires_at = Utc::now().timestamp() + 300;
    let signature = sign_presigned_request(secret_key, "PUT", &signed_path, access_key, expires_at);
    let request_target = format!(
        "{signed_path}&drive-access_key={access_key}&aster_expires={expires_at}&aster_signature={signature}"
    );
    let mut request = format!(
        "PUT {request_target} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/octet-stream\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    request.extend_from_slice(b"testignored-trailing-bytes");

    let response = send_raw_http_request(&provider_server.base_url, &request).await;
    let expected_etag = format!("\"{}\"", hex::encode(Sha256::digest(b"test")));
    assert_eq!(response.status, actix_web::http::StatusCode::OK.as_u16());
    assert_eq!(response.headers.get("etag"), Some(&expected_etag));
    let response_body: serde_json::Value = serde_json::from_slice(&response.body)
        .expect("raw HTTP success response body should be valid json");
    assert_eq!(response_body["code"], "success");
    assert!(
        response.trailing.is_empty(),
        "connection-close request should not emit a second HTTP response"
    );

    let storage_path = managed_ingress_object_path(
        &provider_state,
        access_key,
        &binding.storage_namespace,
        "",
        object_key,
    );
    let stored = tokio::fs::read(&storage_path)
        .await
        .expect("provider should store presigned upload object");
    assert_eq!(stored, b"test");
    let metadata = tokio::fs::metadata(&storage_path)
        .await
        .expect("provider object metadata should be readable");
    assert_eq!(metadata.len(), 4);

    provider_server.stop().await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_rejects_tampered_json_body() {
    let provider_state = common::setup().await;
    let (access_key, secret_key) =
        create_internal_hmac_binding(&provider_state, "tampered-json").await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    // 两个请求体等长：content_length 一致，唯一差异是 body 字节本身，
    // 因此拒绝只能来自签名对 body digest 的覆盖。
    let signed_body = serde_json::to_vec(&remote_local_target("honest-target", "./ingress-honest"))
        .expect("create target body should serialize");
    let tampered_body =
        serde_json::to_vec(&remote_local_target("honest-target", "/attacker-pwned-"))
            .expect("tampered target body should serialize");
    assert_eq!(signed_body.len(), tampered_body.len());

    let path = "/api/v1/internal/storage/targets";
    let timestamp = Utc::now().timestamp();
    let nonce = "tampered-json-nonce";
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &secret_key,
        "POST",
        path,
        timestamp,
        nonce,
        Some(u64::try_from(signed_body.len()).expect("signed body length should fit u64")),
        &body_sha256_hex(&signed_body),
    );
    let request = test::TestRequest::post()
        .uri(path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", body_sha256_hex(&signed_body)))
        .insert_header((actix_web::http::header::CONTENT_TYPE, "application/json"))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            tampered_body.len().to_string(),
        ))
        .set_payload(tampered_body)
        .to_request();
    let response = test::call_service(&app, request).await;

    assert_eq!(response.status().as_u16(), 401);
}

/// v7 先承诺：声明 digest 与实际 body 不一致的 PUT 必须被拒，且对象不落盘。
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_rejects_put_object_digest_mismatch() {
    let provider_state = common::setup().await;
    let (access_key, secret_key) =
        create_internal_hmac_binding(&provider_state, "digest-mismatch-put").await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let body = b"trusted body bytes".as_slice();
    let declared = body_sha256_hex(b"attacker bytes of same length?"); // 任意错误声明
    let path = format!(
        "/api/v1/internal/storage/objects/mismatch.bin?target_key={}&max_file_size=1048576",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "digest-mismatch-put-nonce";
    // primary 先承诺 declared（canonical 第 6 行），链路把 body 换成 body：
    // follower 收完 tee 对账必须失败。
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &secret_key,
        "PUT",
        &path,
        timestamp,
        nonce,
        Some(u64::try_from(body.len()).expect("body length should fit u64")),
        &declared,
    );
    let request = test::TestRequest::put()
        .uri(&path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", declared.as_str()))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body)
        .to_request();
    let response = test::call_service(&app, request).await;

    assert_eq!(response.status().as_u16(), 400);
    // 拒绝后对象不得存在：storage path 覆盖检查交给 follower 端 delete 兜底，
    // 这里直接再上传同 key 的诚实内容验证没有脏数据短路。
    let honest_signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &secret_key,
        "PUT",
        &path,
        timestamp,
        "digest-mismatch-put-nonce-2",
        Some(u64::try_from(body.len()).expect("body length should fit u64")),
        &body_sha256_hex(body),
    );
    let honest_request = test::TestRequest::put()
        .uri(&path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", "digest-mismatch-put-nonce-2"))
        .insert_header(("x-aster-signature", honest_signature))
        .insert_header(("x-aster-content-sha256", body_sha256_hex(body).as_str()))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body)
        .to_request();
    let honest_response = test::call_service(&app, honest_request).await;
    assert_eq!(honest_response.status().as_u16(), 200);
    let honest_headers = honest_response.headers();
    let digest_header = honest_headers
        .get("x-aster-object-sha256")
        .and_then(|value| value.to_str().ok())
        .expect("honest upload should echo the signed body digest");
    assert_eq!(digest_header, body_sha256_hex(body));
}

/// v7 占位签（relay 直推）：成功响应必须携带 follower 签名的 body digest，
/// 且签名可用 binding secret 验证——primary 端靠它与本地 tee 对账。
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_placeholder_upload_returns_signed_digest() {
    let provider_state = common::setup().await;
    let (access_key, secret_key) =
        create_internal_hmac_binding(&provider_state, "placeholder-digest").await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let body = b"relayed streaming body".as_slice();
    let path = format!(
        "/api/v1/internal/storage/objects/placeholder.bin?target_key={}&max_file_size=1048576",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "placeholder-digest-nonce";
    // 占位签：canonical 第 6 行为空串，声明头同为空串。
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &secret_key,
        "PUT",
        &path,
        timestamp,
        nonce,
        Some(u64::try_from(body.len()).expect("body length should fit u64")),
        "",
    );
    let request = test::TestRequest::put()
        .uri(&path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", ""))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body)
        .to_request();
    let response = test::call_service(&app, request).await;

    assert_eq!(response.status().as_u16(), 200);
    let headers = response.headers();
    let digest = headers
        .get("x-aster-object-sha256")
        .and_then(|value| value.to_str().ok())
        .expect("placeholder upload should echo the computed body digest");
    let signature_header = headers
        .get("x-aster-response-signature")
        .and_then(|value| value.to_str().ok())
        .expect("placeholder upload should sign the body digest");
    let response_nonce = headers
        .get("x-aster-response-nonce")
        .and_then(|value| value.to_str().ok())
        .expect("placeholder upload should bind the response to the request nonce");
    assert_eq!(response_nonce, nonce);
    assert_eq!(digest, body_sha256_hex(body));
    assert!(
        aster_drive::storage::remote_protocol::verify_internal_response_signature(
            &secret_key,
            response_nonce,
            digest,
            signature_header
        )
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_truncated_put_aborts_attempt_staging() {
    let provider_state = common::setup().await;
    let (access_key, secret_key) =
        create_internal_hmac_binding(&provider_state, "truncated-attempt").await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), &access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let object_key = "truncated-attempt.bin";
    let path = format!(
        "/api/v1/internal/storage/objects/{object_key}?target_key={}&max_file_size=1048576",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "truncated-attempt-nonce";
    let body_sha256 = body_sha256_hex(b"short payload");
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &secret_key,
        "PUT",
        &path,
        timestamp,
        nonce,
        Some(64),
        &body_sha256,
    );
    let request = test::TestRequest::put()
        .uri(&path)
        .set_payload(b"short payload".to_vec())
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", body_sha256.as_str()))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "64"))
        .to_request();
    let response = test::call_service(&app, request).await;

    let status = response.status();
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(status, actix_web::http::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "upload.request_body_incomplete");
    assert_eq!(body["error"]["retryable"], true);
    assert!(
        body["msg"]
            .as_str()
            .unwrap()
            .contains("declared 64 bytes, received 13 bytes")
    );
    // Exercise the browser-facing presigned path with the same truncated body.
    let expires_at = Utc::now().timestamp() + 300;
    let signature = sign_presigned_request(&secret_key, "PUT", &path, &access_key, expires_at);
    let request = test::TestRequest::put()
        .uri(&format!("{path}&drive-access_key={access_key}&aster_expires={expires_at}&aster_signature={signature}"))
        .set_payload(b"short payload".to_vec())
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "64"))
        .to_request();
    let response = test::call_service(&app, request).await;
    let status = response.status();
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(status, actix_web::http::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "upload.request_body_incomplete");
    assert_eq!(body["error"]["retryable"], true);
    assert!(
        body["msg"]
            .as_str()
            .unwrap()
            .contains("declared 64 bytes, received 13 bytes")
    );
    let storage_path = managed_ingress_object_path(
        &provider_state,
        &access_key,
        &binding.storage_namespace,
        "",
        object_key,
    );
    assert!(!tokio::fs::try_exists(&storage_path).await.unwrap());
    let parent = storage_path.parent().unwrap();
    if tokio::fs::try_exists(parent).await.unwrap() {
        let mut entries = tokio::fs::read_dir(parent).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".aster-attempt-")
            );
        }
    }
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_commit_failure_aborts_local_attempt_staging() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("commit-failure-attempt").await;
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), &access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");
    let object_key = "commit-failure-attempt.bin";
    let storage_path = managed_ingress_object_path(
        &provider_state,
        &access_key,
        &binding.storage_namespace,
        "",
        object_key,
    );
    tokio::fs::create_dir_all(&storage_path)
        .await
        .expect("directory at final object path should be created");
    let app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = format!(
        "/api/v1/internal/storage/objects/{object_key}?target_key={}",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "commit-failure-attempt-nonce";
    let signature = sign_internal_request(&secret_key, "PUT", &path, timestamp, nonce, None);
    let request = test::TestRequest::put()
        .uri(&path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", empty_body_sha256()))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "5"))
        .set_payload(b"valid".to_vec())
        .to_request();
    let response = test::call_service(&app, request).await;

    assert!(response.status().is_client_error() || response.status().is_server_error());
    let parent = storage_path.parent().unwrap();
    let mut entries = tokio::fs::read_dir(parent).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        assert!(
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".aster-attempt-")
        );
    }
    tokio::fs::remove_dir_all(&storage_path)
        .await
        .expect("test final directory should be removed");
}

#[actix_web::test]
async fn test_internal_storage_zero_byte_put_commits_empty_object() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("zero-byte-attempt").await;
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), &access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");
    let server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let object_key = "empty-object.bin";
    let client = RemoteStorageClient::new(&server.base_url, &access_key, &secret_key)
        .unwrap()
        .with_policy_context(&target.target_key, 0);

    client
        .put_bytes(object_key, &[])
        .await
        .expect("zero-byte object should commit");

    let storage_path = managed_ingress_object_path(
        &provider_state,
        &access_key,
        &binding.storage_namespace,
        "",
        object_key,
    );
    assert_eq!(
        tokio::fs::read(&storage_path).await.unwrap(),
        Vec::<u8>::new()
    );
    let entries = snapshot_dir_tree(storage_path.parent().unwrap()).unwrap();
    assert!(entries.iter().all(|path| !path.contains(".aster-attempt-")));

    server.stop().await;
}

#[actix_web::test]
async fn test_internal_storage_compose_rejects_empty_parts_and_negative_size() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("compose-input-boundaries").await;
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let client = RemoteStorageClient::new(&server.base_url, &access_key, &secret_key)
        .unwrap()
        .with_policy_context(&target.target_key, 0);

    let empty_parts = client
        .compose_objects("empty-parts.bin", Vec::new(), 0)
        .await
        .expect_err("compose must reject an empty part list");
    assert!(empty_parts.message().contains("requires part_keys"));

    let negative_size = client
        .compose_objects("negative-size.bin", vec!["unused-part.bin".to_string()], -1)
        .await
        .expect_err("compose must reject a negative expected size");
    assert!(negative_size.message().contains("must be non-negative"));

    server.stop().await;
}

struct ComposeAttemptFixture {
    provider_state: aster_drive::runtime::PrimaryAppState,
    access_key: String,
    binding: aster_drive_model::entities::master_binding::Model,
    server: TestHttpServer,
    client: RemoteStorageClient,
}

impl ComposeAttemptFixture {
    fn path(&self, key: &str) -> PathBuf {
        managed_ingress_object_path(
            &self.provider_state,
            &self.access_key,
            &self.binding.storage_namespace,
            "",
            key,
        )
    }

    fn assert_no_attempt_residue(&self, key: &str) {
        let target = self.path(key);
        let entries = snapshot_dir_tree(target.parent().unwrap()).unwrap();
        assert!(entries.iter().all(|path| !path.contains(".aster-attempt-")));
    }
}

async fn setup_compose_attempt_fixture(label: &str) -> ComposeAttemptFixture {
    let (provider_state, access_key, secret_key) = setup_internal_hmac_binding_state(label).await;
    let target =
        create_managed_local_ingress_for_binding(&provider_state, &access_key, &access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), &access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");
    let server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let client = RemoteStorageClient::new(&server.base_url, &access_key, &secret_key)
        .unwrap()
        .with_policy_context(&target.target_key, 0);
    ComposeAttemptFixture {
        provider_state,
        access_key,
        binding,
        server,
        client,
    }
}

#[actix_web::test]
async fn test_internal_storage_compose_commits_exact_size_and_removes_parts() {
    let fixture = setup_compose_attempt_fixture("compose-attempt-success").await;
    let part_a = "compose/success-a.part";
    let part_b = "compose/success-b.part";
    let target = "compose/success.bin";
    let part_a_path = fixture.path(part_a);
    let part_b_path = fixture.path(part_b);
    tokio::fs::create_dir_all(part_a_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&part_a_path, b"abc").await.unwrap();
    tokio::fs::write(&part_b_path, b"def").await.unwrap();

    let outcome = fixture
        .client
        .compose_objects(target, vec![part_a.to_string(), part_b.to_string()], 6)
        .await
        .expect("exact-size compose should commit");

    assert_eq!(outcome.bytes_written, 6);
    assert_eq!(
        tokio::fs::read(fixture.path(target)).await.unwrap(),
        b"abcdef"
    );
    assert!(!tokio::fs::try_exists(&part_a_path).await.unwrap());
    assert!(!tokio::fs::try_exists(&part_b_path).await.unwrap());
    fixture.assert_no_attempt_residue(target);
    fixture.server.stop().await;
}

#[actix_web::test]
async fn test_internal_storage_compose_size_mismatch_preserves_target_and_part() {
    let fixture = setup_compose_attempt_fixture("compose-attempt-mismatch").await;
    let part = "compose/mismatch.part";
    let target = "compose/mismatch.bin";
    let part_path = fixture.path(part);
    let target_path = fixture.path(target);
    tokio::fs::create_dir_all(part_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&part_path, b"short").await.unwrap();
    tokio::fs::write(&target_path, b"previous").await.unwrap();

    fixture
        .client
        .compose_objects(target, vec![part.to_string()], 6)
        .await
        .expect_err("truncated compose source must fail");

    assert_eq!(tokio::fs::read(&target_path).await.unwrap(), b"previous");
    assert_eq!(tokio::fs::read(&part_path).await.unwrap(), b"short");
    fixture.assert_no_attempt_residue(target);
    fixture.server.stop().await;
}

#[actix_web::test]
async fn test_internal_storage_compose_commit_failure_preserves_target_and_part() {
    let fixture = setup_compose_attempt_fixture("compose-attempt-commit-failure").await;
    let part = "compose/commit-failure.part";
    let target = "compose/commit-failure.bin";
    let part_path = fixture.path(part);
    let target_path = fixture.path(target);
    tokio::fs::create_dir_all(part_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&part_path, b"valid").await.unwrap();
    tokio::fs::create_dir_all(&target_path).await.unwrap();

    fixture
        .client
        .compose_objects(target, vec![part.to_string()], 5)
        .await
        .expect_err("compose commit over a directory must fail");

    assert!(tokio::fs::metadata(&target_path).await.unwrap().is_dir());
    assert_eq!(tokio::fs::read(&part_path).await.unwrap(), b"valid");
    fixture.assert_no_attempt_residue(target);
    fixture.server.stop().await;
}

#[actix_web::test]
async fn test_internal_storage_compose_commits_zero_byte_object() {
    let fixture = setup_compose_attempt_fixture("compose-attempt-empty").await;
    let part = "compose/empty.part";
    let target = "compose/empty.bin";
    let part_path = fixture.path(part);
    tokio::fs::create_dir_all(part_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&part_path, []).await.unwrap();

    let outcome = fixture
        .client
        .compose_objects(target, vec![part.to_string()], 0)
        .await
        .expect("zero-byte compose should commit");

    assert_eq!(outcome.bytes_written, 0);
    assert_eq!(
        tokio::fs::read(fixture.path(target)).await.unwrap(),
        Vec::<u8>::new()
    );
    assert!(!tokio::fs::try_exists(&part_path).await.unwrap());
    fixture.assert_no_attempt_residue(target);
    fixture.server.stop().await;
}

#[actix_web::test]
async fn test_internal_storage_compose_missing_part_preserves_target() {
    let fixture = setup_compose_attempt_fixture("compose-attempt-missing-part").await;
    let part = "compose/missing.part";
    let target = "compose/missing-source.bin";
    let target_path = fixture.path(target);
    tokio::fs::create_dir_all(target_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&target_path, b"previous").await.unwrap();

    fixture
        .client
        .compose_objects(target, vec![part.to_string()], 0)
        .await
        .expect_err("missing compose source should fail after the empty stage finishes");

    assert_eq!(tokio::fs::read(&target_path).await.unwrap(), b"previous");
    fixture.assert_no_attempt_residue(target);
    fixture.server.stop().await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_compose_rejects_expected_size_exceeding_ingress_limit() {
    let provider_state = common::setup().await;
    let provider_default_policy = provider_state
        .policy_snapshot
        .system_default_policy()
        .expect("provider default ingress policy should exist");
    set_policy_max_file_size(&provider_state, &provider_default_policy, 8).await;

    let access_key = "compose-limit-access-key";
    let secret_key = "compose-limit-secret-key";
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "compose-limit-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, access_key, access_key).await;

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let body = serde_json::to_vec(&RemoteStorageComposeRequest {
        target_key: "assembled.bin".to_string(),
        part_keys: vec!["part-1".to_string(), "part-2".to_string()],
        expected_size: 16,
    })
    .expect("compose request body should serialize");
    let path = format!(
        "/api/v1/internal/storage/compose?target_key={}&max_file_size=8",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "compose-limit-test";
    // compose 的 body 整体入签，覆盖真实 digest。
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        secret_key,
        "POST",
        &path,
        timestamp,
        nonce,
        Some(u64::try_from(body.len()).expect("compose body length should fit u64")),
        &body_sha256_hex(&body),
    );
    let req = test::TestRequest::post()
        .uri(&path)
        .insert_header((actix_web::http::header::CONTENT_TYPE, "application/json"))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .insert_header(("x-aster-access-key", access_key))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", body_sha256_hex(&body)))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "file.too_large");
    assert_eq!(body["msg"], "composed object size 16 exceeds limit 8");
}

#[actix_web::test]
async fn test_remote_node_connection_failure_returns_error_and_persists_last_probe_error() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "broken-remote".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("broken remote node should be created");
    mark_remote_node_enrollment_completed(&state, node.id).await;

    let error = remote_node::test_connection(&state, node.id)
        .await
        .expect_err("connection test should surface probe failures");
    assert_eq!(error.code(), "E031");

    let stored = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("remote node should still exist after failed probe");
    assert!(!stored.last_probe_error.is_empty());
}

#[actix_web::test]
async fn test_remote_node_failed_probe_preserves_cached_capabilities() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "capability-cache-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "capability-cache-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;
    let cached_capabilities =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("remote node should remain queryable after successful probe")
            .last_capabilities;
    assert_ne!(cached_capabilities, "{}");

    provider_server.stop().await;

    let error = remote_node::test_connection(&consumer_state, consumer_node.id)
        .await
        .expect_err("stopped provider should make probe fail");
    assert_eq!(error.code(), "E031");

    let stored = managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
        .await
        .expect("remote node should remain queryable after failed probe");
    assert!(!stored.last_probe_error.is_empty());
    assert_eq!(stored.last_capabilities, cached_capabilities);
}

#[actix_web::test]
async fn test_remote_node_probe_rejects_incompatible_protocol_version() {
    let state = common::setup().await;
    let capabilities_server = spawn_capabilities_server(serde_json::json!({
        "protocol_version": "v1",
        "min_supported_protocol_version": "v1",
        "supports_list": true,
        "supports_range_read": true,
        "supports_stream_upload": true,
    }))
    .await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "old-protocol-target".to_string(),
            base_url: capabilities_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("remote node should be created");
    mark_remote_node_enrollment_completed(&state, node.id).await;

    let error = remote_node::test_connection(&state, node.id)
        .await
        .expect_err("incompatible remote protocol should fail probe");
    assert_eq!(error.code(), "E031");
    assert_eq!(
        error.storage_error_kind(),
        Some(aster_drive_storage::StorageErrorKind::Misconfigured)
    );
    assert!(error.message().contains("protocol incompatible"));
    let expected_protocol_range = format!(
        "local supports {INTERNAL_STORAGE_MIN_SUPPORTED_PROTOCOL_VERSION_LABEL}-{INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL}"
    );
    assert!(error.message().contains(&expected_protocol_range));

    let stored = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("remote node should remain queryable");
    assert!(stored.last_probe_error.contains("protocol incompatible"));
    assert_eq!(stored.last_capabilities, "{}");

    capabilities_server.stop().await;
}

#[actix_web::test]
async fn test_remote_node_probe_rejects_presigned_download_when_range_cors_missing() {
    let state = common::setup().await;
    let mut capabilities = RemoteStorageCapabilities::current();
    capabilities.browser_cors.allowed_headers = vec!["content-type".to_string()];
    capabilities.browser_cors.exposed_headers =
        vec!["Accept-Ranges".to_string(), "Content-Length".to_string()];
    let capabilities_server = spawn_capabilities_server(
        serde_json::to_value(&capabilities).expect("capabilities should serialize"),
    )
    .await;

    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "missing-range-cors-target".to_string(),
            base_url: capabilities_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("remote node should be created");
    mark_remote_node_enrollment_completed(&state, node.id).await;
    insert_remote_policy_fixture_with_options(
        &state,
        node.id,
        "Remote Presigned Download Needs Range CORS",
        "base",
        "capability-probe-target",
        RemotePolicyTransferOptions {
            remote_download_strategy: Some(RemoteDownloadStrategy::Presigned),
            ..Default::default()
        },
        5_242_880,
    )
    .await;

    let error = remote_node::test_connection(&state, node.id)
        .await
        .expect_err("missing Range/CORS contract should fail probe for presigned download policy");
    assert_eq!(error.code(), "E031");
    assert_eq!(
        error.storage_error_kind(),
        Some(aster_drive_storage::StorageErrorKind::Misconfigured)
    );
    assert!(
        error
            .message()
            .contains("browser CORS contract is incomplete")
    );
    assert!(error.message().contains("allowed_headers missing range"));
    assert!(
        error
            .message()
            .contains("exposed_headers missing Content-Range")
    );

    let stored = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("remote node should remain queryable");
    assert!(
        stored
            .last_probe_error
            .contains("browser CORS contract is incomplete")
    );
    let expected_protocol_marker =
        format!("\"protocol_version\":\"{INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL}\"");
    assert!(stored.last_capabilities.contains(&expected_protocol_marker));

    capabilities_server.stop().await;
}

async fn create_internal_hmac_binding(
    provider_state: &aster_drive::runtime::PrimaryAppState,
    label: &str,
) -> (String, String) {
    let access_key = format!("{label}-access-key");
    let secret_key = format!("{label}-secret-key");
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: format!("{label}-binding"),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    (access_key, secret_key)
}

async fn setup_internal_hmac_binding_state(
    label: &str,
) -> (aster_drive::runtime::PrimaryAppState, String, String) {
    let mut provider_state = common::setup().await;
    provider_state.cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "memory".to_string(),
            endpoint: Default::default(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("memory cache should build");
    let (access_key, secret_key) = create_internal_hmac_binding(&provider_state, label).await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    (provider_state, access_key, secret_key)
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_capabilities_probe_does_not_require_ingress_profile() {
    let provider_state = common::setup().await;
    let access_key = "capabilities-no-ingress-access-key";
    let secret_key = "capabilities-no-ingress-secret-key";

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "capabilities-no-ingress-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = "/api/v1/internal/storage/capabilities";
    let timestamp = Utc::now().timestamp();
    let nonce = "capabilities-no-ingress-test";
    let signature = sign_internal_request(secret_key, "GET", path, timestamp, nonce, None);
    let req = test::TestRequest::get()
        .uri(path)
        .insert_header(("x-aster-access-key", access_key))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", empty_body_sha256()))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "success");
    assert_eq!(
        body["data"]["protocol_version"],
        INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL
    );
    assert_eq!(
        body["data"]["min_supported_protocol_version"],
        INTERNAL_STORAGE_MIN_SUPPORTED_PROTOCOL_VERSION_LABEL
    );
    assert_eq!(body["data"]["features"]["object_get"], true);
    assert_eq!(body["data"]["features"]["object_head"], true);
    assert_eq!(body["data"]["features"]["browser_presigned_cors"], true);
    assert_eq!(body["data"]["supports_range_read"], true);
    assert_eq!(body["data"]["remote_storage_target"]["enabled"], true);
    assert_eq!(
        body["data"]["remote_storage_target"]["connector_ids"],
        serde_json::json!([
            "asterdrive.storage.local",
            "asterdrive.storage.s3",
            "asterdrive.storage.alibaba_oss",
            "asterdrive.storage.sftp",
            "asterdrive.storage.azure_blob",
            "asterdrive.storage.huawei_obs",
            "asterdrive.storage.tencent_cos",
            "asterdrive.storage.qiniu"
        ])
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_rejects_replayed_hmac_nonce() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("capabilities-replay").await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = "/api/v1/internal/storage/capabilities";
    let timestamp = Utc::now().timestamp();
    let nonce = "capabilities-replay-test";
    let signature = sign_internal_request(&secret_key, "GET", path, timestamp, nonce, None);
    let signed_request = || {
        test::TestRequest::get()
            .uri(path)
            .insert_header(("x-aster-access-key", access_key.as_str()))
            .insert_header(("x-aster-timestamp", timestamp.to_string()))
            .insert_header(("x-aster-nonce", nonce))
            .insert_header(("x-aster-signature", signature.as_str()))
            .insert_header(("x-aster-content-sha256", empty_body_sha256()))
            .to_request()
    };

    let first = test::call_service(&follower_app, signed_request()).await;
    assert_eq!(first.status(), actix_web::http::StatusCode::OK);
    assert_eq!(
        aster_drive_model::entities::remote_request_nonce::Entity::find()
            .count(provider_state.writer_db())
            .await
            .unwrap(),
        1,
        "the signed request reserves its nonce in dedicated storage"
    );
    assert_eq!(
        aster_drive_model::entities::auth_once_state::Entity::find()
            .count(provider_state.writer_db())
            .await
            .unwrap(),
        0,
        "remote requests must not write passkey ceremony state"
    );

    let replay = test::call_service(&follower_app, signed_request()).await;
    assert_eq!(replay.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = test::read_body_json(replay).await;
    assert_eq!(body["code"], "auth.token_invalid");
    assert_eq!(body["msg"], "internal auth nonce has already been used");
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_invalid_signature_does_not_consume_hmac_nonce() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("capabilities-bad-signature").await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = "/api/v1/internal/storage/capabilities";
    let timestamp = Utc::now().timestamp();
    let nonce = "capabilities-bad-signature-test";
    let bad_req = test::TestRequest::get()
        .uri(path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", "00"))
        .to_request();
    let bad_resp = test::call_service(&follower_app, bad_req).await;

    assert_eq!(bad_resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = test::read_body_json(bad_resp).await;
    assert_eq!(body["code"], "auth.credentials_failed");
    assert_eq!(body["msg"], "internal auth signature mismatch");

    let signature = sign_internal_request(&secret_key, "GET", path, timestamp, nonce, None);
    let valid_req = test::TestRequest::get()
        .uri(path)
        .insert_header(("x-aster-access-key", access_key.as_str()))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", empty_body_sha256()))
        .to_request();
    let valid_resp = test::call_service(&follower_app, valid_req).await;

    assert_eq!(valid_resp.status(), actix_web::http::StatusCode::OK);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_hmac_nonce_is_scoped_by_access_key() {
    let (provider_state, access_key_a, secret_key_a) =
        setup_internal_hmac_binding_state("capabilities-nonce-scope-a").await;
    let (access_key_b, secret_key_b) =
        create_internal_hmac_binding(&provider_state, "capabilities-nonce-scope-b").await;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = "/api/v1/internal/storage/capabilities";
    let timestamp = Utc::now().timestamp();
    let nonce = "capabilities-shared-nonce-test";
    let signature_a = sign_internal_request(&secret_key_a, "GET", path, timestamp, nonce, None);
    let signature_b = sign_internal_request(&secret_key_b, "GET", path, timestamp, nonce, None);
    let request = |access_key: &str, signature: &str| {
        test::TestRequest::get()
            .uri(path)
            .insert_header(("x-aster-access-key", access_key))
            .insert_header(("x-aster-timestamp", timestamp.to_string()))
            .insert_header(("x-aster-nonce", nonce))
            .insert_header(("x-aster-signature", signature))
            .insert_header(("x-aster-content-sha256", empty_body_sha256()))
            .insert_header(("x-aster-content-sha256", empty_body_sha256()))
            .to_request()
    };

    let first_a = test::call_service(&follower_app, request(&access_key_a, &signature_a)).await;
    assert_eq!(first_a.status(), actix_web::http::StatusCode::OK);

    let first_b = test::call_service(&follower_app, request(&access_key_b, &signature_b)).await;
    assert_eq!(first_b.status(), actix_web::http::StatusCode::OK);

    let replay_a = test::call_service(&follower_app, request(&access_key_a, &signature_a)).await;
    assert_eq!(replay_a.status(), actix_web::http::StatusCode::UNAUTHORIZED);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_rejects_concurrent_replayed_hmac_nonce() {
    let (provider_state, access_key, secret_key) =
        setup_internal_hmac_binding_state("capabilities-concurrent-replay").await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let path = "/api/v1/internal/storage/capabilities";
    let url = Arc::new(format!("{}{}", provider_server.base_url, path));
    let timestamp = Utc::now().timestamp();
    let timestamp_header = Arc::new(timestamp.to_string());
    let nonce = Arc::new("capabilities-concurrent-replay-test".to_string());
    let signature = Arc::new(sign_internal_request(
        &secret_key,
        "GET",
        path,
        timestamp,
        nonce.as_str(),
        None,
    ));
    let access_key = Arc::new(access_key);
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");

    let responses = join_all((0..8).map(|_| {
        let client = client.clone();
        let url = url.clone();
        let access_key = access_key.clone();
        let timestamp_header = timestamp_header.clone();
        let nonce = nonce.clone();
        let signature = signature.clone();
        async move {
            client
                .get(url.as_str())
                .header("x-aster-access-key", access_key.as_str())
                .header("x-aster-timestamp", timestamp_header.as_str())
                .header("x-aster-nonce", nonce.as_str())
                .header("x-aster-signature", signature.as_str())
                .header(
                    "x-aster-content-sha256",
                    aster_drive::storage::remote_protocol::empty_body_sha256(),
                )
                .send()
                .await
        }
    }))
    .await;
    provider_server.stop().await;

    let statuses: Vec<_> = responses
        .into_iter()
        .map(|result| {
            result
                .expect("concurrent internal request should complete")
                .status()
        })
        .collect();
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::UNAUTHORIZED)
            .count(),
        7
    );
}

#[actix_web::test]
async fn test_remote_storage_end_to_end_via_internal_api() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;

    let probed = wait_for_remote_probe(&consumer_state, consumer_node.id).await;
    assert_eq!(
        probed.capabilities.protocol_version,
        INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL
    );
    assert_eq!(
        probed.capabilities.min_supported_protocol_version,
        INTERNAL_STORAGE_MIN_SUPPORTED_PROTOCOL_VERSION_LABEL
    );
    assert!(probed.capabilities.features.object_get);
    assert!(probed.capabilities.features.object_head);
    assert!(probed.capabilities.features.range_get);
    assert!(probed.capabilities.features.accept_ranges_header);
    assert!(probed.capabilities.features.browser_presigned_cors);
    assert!(probed.capabilities.supports_list);
    assert!(probed.capabilities.supports_range_read);
    assert!(probed.capabilities.supports_stream_upload);

    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Remote Test Policy",
        "consumer-base",
    )
    .await;

    let user = common::create_test_account(
        &consumer_state,
        "remoteuser",
        "remoteuser@example.com",
        "pass1234",
    )
    .await
    .expect("consumer test user should be created");

    let folder = folder::create(&consumer_state, user.id, "remote-folder", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let upload_bytes = b"hello remote storage over internal api";
    let upload_path = write_temp_upload_file(
        &consumer_state,
        &format!("remote-upload-{}.txt", uuid::Uuid::new_v4()),
        upload_bytes,
    )
    .await;
    let upload_path_string = upload_path.to_string_lossy().into_owned();

    let created = file::store_from_temp(
        &consumer_state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(folder.id),
            "remote.txt",
            &upload_path_string,
            i64::try_from(upload_bytes.len()).expect("upload size should fit i64"),
        ),
    )
    .await
    .expect("remote file upload should succeed");
    aster_forge_utils::fs::cleanup_temp_file(&upload_path_string).await;

    let created_file = file_repo::find_by_id(consumer_state.writer_db(), created.id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");

    assert!(created_blob.hash.starts_with("remote-"));
    assert!(
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path")
            .starts_with("files/")
    );

    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("remote policy driver should resolve");
    assert!(
        remote_driver
            .exists(
                created_blob
                    .storage_path_for_connector()
                    .expect("stored blob path")
            )
            .await
            .expect("remote HEAD should succeed")
    );

    let listed_paths = remote_driver
        .extensions()
        .list
        .expect("remote driver should support list")
        .list_paths(None)
        .await
        .expect("remote list should succeed");
    assert!(
        listed_paths.iter().any(|path| {
            path == created_blob
                .storage_path_for_connector()
                .expect("stored blob path")
        }),
        "remote list should include uploaded blob path"
    );

    let provider_uploaded_path = managed_ingress_object_path(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path"),
    );
    let provider_uploaded_bytes = tokio::fs::read(&provider_uploaded_path)
        .await
        .expect("provider-side object should exist on local ingress storage");
    assert_eq!(provider_uploaded_bytes, upload_bytes);

    let downloaded_bytes = collect_download_body(
        file::download(&consumer_state, created_file.id, user.id, None)
            .await
            .expect("remote file download should succeed"),
    )
    .await;
    assert_eq!(downloaded_bytes, upload_bytes);

    // Administrator initialization must retain the remote streaming chain and exact revision.
    let admin_app = create_test_app!(consumer_state.clone());
    let (admin_token, _) = login_user!(admin_app, "remoteuser", "pass1234");
    let (claims, _) = local::authenticate_access_token(&consumer_state, &admin_token)
        .await
        .unwrap();
    for revision_id in [
        None,
        Some(
            aster_drive::db::repository::revision_repo::find_current_by_file_id(
                consumer_state.writer_db(),
                created_file.id,
            )
            .await
            .unwrap()
            .id,
        ),
    ] {
        let info = common::admin_download_init(
            &consumer_state,
            &admin_token,
            user.id,
            created_file.id,
            revision_id,
        )
        .await;
        let grant_id = info.resource.request.url.split('/').rev().nth(1).unwrap();
        let full = aster_drive::services::ops::content_access::download(
            &consumer_state,
            &claims,
            grant_id,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(collect_download_body(full).await, upload_bytes);
        let range = actix_web::http::header::HeaderValue::from_static("bytes=0-4");
        let partial = aster_drive::services::ops::content_access::download(
            &consumer_state,
            &claims,
            grant_id,
            None,
            Some(&range),
        )
        .await
        .unwrap();
        assert_eq!(collect_download_body(partial).await, b"hello");
    }

    file::delete(&consumer_state, created_file.id, user.id)
        .await
        .expect("remote file soft delete should succeed");
    file::purge(&consumer_state, created_file.id, user.id)
        .await
        .expect("remote file purge should succeed");

    assert!(
        !remote_driver
            .exists(
                created_blob
                    .storage_path_for_connector()
                    .expect("stored blob path")
            )
            .await
            .expect("remote HEAD after purge should succeed")
    );
    assert!(
        tokio::fs::metadata(&provider_uploaded_path).await.is_err(),
        "provider-side object should be deleted after purge"
    );

    let app = create_test_app!(consumer_state.clone());
    let (token, _) = login_user!(app, "remoteuser", "pass1234");
    let req = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "name": "empty-remote.txt",
            "folder_id": folder.id,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = test::read_body_json(resp).await;
    let empty_file_id = body["data"]["id"]
        .as_i64()
        .expect("empty file response should contain an id");
    let empty_file = file_repo::find_by_id(consumer_state.writer_db(), empty_file_id)
        .await
        .expect("empty remote file should exist");
    let empty_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), empty_file.blob_id)
        .await
        .expect("empty remote blob should exist");

    assert!(empty_blob.is_virtual_empty());
    assert_eq!(empty_blob.storage_path, None);
    assert_eq!(empty_blob.size, 0);

    file::purge(&consumer_state, empty_file.id, user.id)
        .await
        .expect("empty remote file purge should succeed");
    assert!(
        remote_driver
            .extensions()
            .list
            .expect("remote driver should support list")
            .list_paths(None)
            .await
            .expect("remote list after empty-file purge should succeed")
            .is_empty(),
        "metadata-only empty create and purge must not leave a connector object"
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_storage_end_to_end_via_reverse_tunnel() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-provider-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created for reverse node");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;

    let (tunnel_shutdown, tunnel_handle) = start_test_reverse_tunnel_worker(
        consumer_state.clone(),
        consumer_node_model.clone(),
        provider_server.base_url.clone(),
    )
    .await;

    let probed = remote_node::test_connection(&consumer_state, consumer_node.id)
        .await
        .expect("reverse tunnel remote node should probe through tunnel");
    assert_eq!(
        probed.transport_mode,
        RemoteNodeTransportMode::ReverseTunnel
    );
    assert_eq!(
        probed.tunnel.status,
        aster_drive::storage::remote_protocol::tunnel::server::RemoteTunnelOnlineStatus::Online
    );
    assert_eq!(
        probed.capabilities.protocol_version,
        INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL
    );

    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Reverse Tunnel Remote Policy",
        "reverse-base",
    )
    .await;
    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("reverse remote policy driver should resolve");

    remote_driver
        .put("files/reverse.txt", b"reverse tunnel payload")
        .await
        .expect("reverse remote PUT should succeed");
    assert!(
        remote_driver
            .exists("files/reverse.txt")
            .await
            .expect("reverse remote HEAD should succeed")
    );
    let downloaded = remote_driver
        .get("files/reverse.txt")
        .await
        .expect("reverse remote GET should succeed");
    assert_eq!(downloaded, b"reverse tunnel payload");

    let mut stream = remote_driver
        .get_range("files/reverse.txt", 8, Some(6))
        .await
        .expect("reverse remote range GET should succeed");
    let mut range = Vec::new();
    stream
        .read_to_end(&mut range)
        .await
        .expect("reverse remote range body should read");
    assert_eq!(range, b"tunnel");

    let streamed_payload = b"reverse tunnel buffered stream upload".to_vec();
    let stream_driver = remote_driver
        .extensions()
        .stream_upload
        .expect("reverse remote driver should expose bounded stream upload");
    stream_driver
        .put_reader(
            "files/streamed.txt",
            Box::new(std::io::Cursor::new(streamed_payload.clone())),
            i64::try_from(streamed_payload.len()).expect("test payload length should fit i64"),
        )
        .await
        .expect("reverse buffered stream upload should succeed");
    assert_eq!(
        remote_driver
            .get("files/streamed.txt")
            .await
            .expect("reverse streamed upload should be readable"),
        streamed_payload
    );

    let listed_paths = remote_driver
        .extensions()
        .list
        .expect("reverse remote driver should support list")
        .list_paths(Some("files"))
        .await
        .expect("reverse remote list should succeed");
    assert!(listed_paths.contains(&"files/reverse.txt".to_string()));
    assert!(listed_paths.contains(&"files/streamed.txt".to_string()));

    remote_driver
        .delete("files/reverse.txt")
        .await
        .expect("reverse remote DELETE should succeed");
    assert!(
        !remote_driver
            .exists("files/reverse.txt")
            .await
            .expect("reverse remote HEAD after delete should succeed")
    );

    let provider_streamed_path = managed_ingress_object_path(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        "files/streamed.txt",
    );
    assert_eq!(
        tokio::fs::read(&provider_streamed_path)
            .await
            .expect("provider should receive reverse streamed object"),
        b"reverse tunnel buffered stream upload"
    );

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_handles_concurrent_requests_across_polls() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-concurrent-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-concurrent-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created for reverse node");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;

    let (tunnel_shutdown, tunnel_handle) = start_test_reverse_tunnel_worker(
        consumer_state.clone(),
        consumer_node_model,
        provider_server.base_url.clone(),
    )
    .await;

    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Reverse Concurrent Remote Policy",
        "reverse-concurrent-base",
    )
    .await;
    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("reverse remote policy driver should resolve");

    let writes = (0..8)
        .map(|index| {
            let driver = remote_driver.clone();
            tokio::spawn(async move {
                let path = format!("files/concurrent-{index}.txt");
                let payload = format!("reverse concurrent payload {index}");
                driver
                    .put(&path, payload.as_bytes())
                    .await
                    .expect("concurrent reverse tunnel PUT should succeed");
                let stored = driver
                    .get(&path)
                    .await
                    .expect("concurrent reverse tunnel GET should succeed");
                assert_eq!(stored, payload.as_bytes());
            })
        })
        .collect::<Vec<_>>();
    for result in join_all(writes).await {
        result.expect("concurrent reverse tunnel task should join");
    }

    let listed_paths = remote_driver
        .extensions()
        .list
        .expect("reverse remote driver should support list")
        .list_paths(Some("files"))
        .await
        .expect("reverse remote list should succeed after concurrent writes");
    for index in 0..8 {
        assert!(listed_paths.contains(&format!("files/concurrent-{index}.txt")));
    }

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_e2e_over_http_with_follower_worker() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("provider listener should bind for production tunnel worker test");
    let provider_port = provider_listener
        .local_addr()
        .expect("provider listener should expose local addr")
        .port();
    let provider_server = spawn_internal_storage_server_on_listener(
        follower_view_with_server_port(&provider_state, provider_port),
        provider_listener,
    )
    .await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-http-provider-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse HTTP remote node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse HTTP remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-http-consumer-access".to_string(),
            master_url: primary_server.base_url.clone(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created for HTTP reverse node");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;

    let tunnel_worker = start_production_reverse_tunnel_worker(follower_view_with_server_port(
        &provider_state,
        provider_port,
    ))
    .await;
    wait_for_stream_lane(&consumer_state, &consumer_node_model).await;

    let probed = remote_node::test_connection(&consumer_state, consumer_node.id)
        .await
        .expect("HTTP reverse tunnel remote node should probe through production worker");
    assert_eq!(
        probed.tunnel.status,
        aster_drive::storage::remote_protocol::tunnel::server::RemoteTunnelOnlineStatus::Online
    );
    assert_eq!(
        probed.capabilities.protocol_version,
        INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL
    );

    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Reverse HTTP Tunnel Remote Policy",
        "reverse-http-base",
    )
    .await;
    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("HTTP reverse remote policy driver should resolve");

    let payload = vec![b'x'; 1024 * 1024 + 64 * 1024];
    remote_driver
        .put("files/http-large.bin", &payload)
        .await
        .expect("HTTP reverse tunnel PUT above global JSON limit should succeed");
    assert_eq!(
        remote_driver
            .get("files/http-large.bin")
            .await
            .expect("HTTP reverse tunnel GET above global JSON limit should succeed"),
        payload
    );

    let provider_object = managed_ingress_object_path(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        "files/http-large.bin",
    );
    assert_eq!(
        tokio::fs::metadata(&provider_object)
            .await
            .expect("provider should receive HTTP tunnel object")
            .len(),
        1024 * 1024 + 64 * 1024
    );

    stop_test_reverse_tunnel_http_worker(tunnel_worker).await;
    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_production_worker_falls_back_to_poll_when_stream_unavailable() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("provider listener should bind for poll fallback test");
    let provider_port = provider_listener
        .local_addr()
        .expect("provider listener should expose local addr")
        .port();
    let provider_server = spawn_internal_storage_server_on_listener(
        follower_view_with_server_port(&provider_state, provider_port),
        provider_listener,
    )
    .await;
    let primary_server =
        spawn_reverse_tunnel_poll_only_primary_server(consumer_state.clone()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-poll-fallback-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse poll fallback node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse poll fallback node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-poll-fallback-access".to_string(),
            master_url: primary_server.base_url.clone(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created for poll fallback reverse node");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload for poll fallback test");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;

    let tunnel_worker = start_production_reverse_tunnel_worker(follower_view_with_server_port(
        &provider_state,
        provider_port,
    ))
    .await;

    let probed = remote_node::test_connection(&consumer_state, consumer_node.id)
        .await
        .expect("poll fallback should probe through production worker");
    assert_eq!(
        probed.tunnel.status,
        aster_drive::storage::remote_protocol::tunnel::server::RemoteTunnelOnlineStatus::Online
    );
    assert_eq!(
        probed.capabilities.protocol_version,
        INTERNAL_STORAGE_PROTOCOL_VERSION_LABEL
    );
    assert!(
        !consumer_state
            .remote_protocol
            .tunnel_registry()
            .has_stream_lane(&consumer_node_model),
        "poll-only primary server must not register stream lanes"
    );

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        "Reverse Poll Fallback Remote Policy",
        "reverse-poll-fallback-base",
        &remote_target.target_key,
        RemotePolicyTransferOptions::default(),
        5_242_880,
    )
    .await;
    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("poll fallback remote policy driver should resolve");

    remote_driver
        .put("files/fallback.txt", b"poll fallback payload")
        .await
        .expect("poll fallback reverse tunnel PUT should succeed");
    assert_eq!(
        remote_driver
            .get("files/fallback.txt")
            .await
            .expect("poll fallback reverse tunnel GET should succeed"),
        b"poll fallback payload"
    );

    let provider_object = managed_ingress_object_path(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        "files/fallback.txt",
    );
    assert_eq!(
        tokio::fs::read(&provider_object)
            .await
            .expect("provider should receive poll fallback object"),
        b"poll fallback payload"
    );

    stop_test_reverse_tunnel_http_worker(tunnel_worker).await;
    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_follower_worker_rejects_non_storage_paths() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("provider listener should bind for tunnel path guard test");
    let provider_port = provider_listener
        .local_addr()
        .expect("provider listener should expose local addr")
        .port();
    let provider_server = spawn_internal_storage_server_on_listener(
        follower_view_with_server_port(&provider_state, provider_port),
        provider_listener,
    )
    .await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-path-guard-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse node should be created for path guard test");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse node should be queryable for path guard test");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-path-guard-access".to_string(),
            master_url: primary_server.base_url.clone(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created for path guard test");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload for path guard test");
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;

    let tunnel_worker = start_production_reverse_tunnel_worker(follower_view_with_server_port(
        &provider_state,
        provider_port,
    ))
    .await;

    let response = consumer_state
        .remote_protocol
        .tunnel_registry()
        .send(
            &consumer_node_model,
            http::Method::GET,
            "/api/v1/admin/users".to_string(),
            None,
            Vec::new(),
            Bytes::new(),
        )
        .await
        .expect("forbidden tunnel target should return a tunnel response");
    assert_eq!(response.status, http::StatusCode::FORBIDDEN);
    assert_eq!(
        response.body.as_ref(),
        b"reverse tunnel can only proxy internal storage paths"
    );
    // `tunnel.runtime_error` is transient runtime telemetry. The production follower can complete
    // the next successful poll before this test reads the node, which intentionally clears it.
    // The offline-error lifecycle test below covers immediate visibility and persistence.

    stop_test_reverse_tunnel_http_worker(tunnel_worker).await;
    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_policy_connection_test_uses_tunnel_registry() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-policy-test-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created without base_url");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("reverse remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-policy-test-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created for reverse node");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, consumer_node.id).await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;

    let (tunnel_shutdown, tunnel_handle) = start_test_reverse_tunnel_worker(
        consumer_state.clone(),
        consumer_node_model,
        provider_server.base_url.clone(),
    )
    .await;

    policy::test_connection_params(
        &consumer_state,
        policy::TestDraftStorageConnectorConnectionInput {
            policy_id: None,
            connection: common::remote_connection(
                "reverse-policy-test",
                Some(consumer_node.id),
                Some(remote_target.target_key),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            ),
        },
    )
    .await
    .expect("reverse tunnel policy connection test should use tunnel transport");

    let test_objects = remote_driver_for_policy_connection_test_objects(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.storage_namespace,
        "reverse-policy-test",
    )
    .await;
    assert!(
        test_objects.is_empty(),
        "connection test should clean up tunneled test object, found {test_objects:?}"
    );

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_http_rejects_access_key_mismatch() {
    let state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(state.clone()).await;
    let node_a = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-http-auth-a".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node a should be created");
    let node_b = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-http-auth-b".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node b should be created");
    let node_a_model = managed_follower_repo::find_by_id(state.writer_db(), node_a.id)
        .await
        .expect("node a should be queryable");
    let node_b_model = managed_follower_repo::find_by_id(state.writer_db(), node_b.id)
        .await
        .expect("node b should be queryable");

    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let (status, body) = send_signed_tunnel_json_raw(
        &client,
        &node_a_model,
        &primary_server.base_url,
        REMOTE_TUNNEL_POLL_PATH,
        serde_json::json!({ "access_key": node_b_model.access_key }),
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        body["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("does not match signed credentials"),
        "unexpected mismatch response: {body}"
    );

    primary_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_completion_from_wrong_node_does_not_consume_pending_request() {
    let state = common::setup().await;
    let node_a = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-wrong-complete-a".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node a should be created");
    let node_b = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-wrong-complete-b".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node b should be created");
    let node_a_model = managed_follower_repo::find_by_id(state.writer_db(), node_a.id)
        .await
        .expect("node a should be queryable");
    let node_b_model = managed_follower_repo::find_by_id(state.writer_db(), node_b.id)
        .await
        .expect("node b should be queryable");

    let poll_state = state.clone();
    let poll_node = node_a_model.clone();
    let poll_handle = tokio::spawn(async move {
        aster_drive::storage::remote_protocol::tunnel::server::poll(&poll_state, &poll_node)
            .await
            .expect("node a poll should succeed")
    });
    tokio::task::yield_now().await;

    let send_handle = {
        let registry = state.remote_protocol.tunnel_registry().clone();
        let node = node_a_model.clone();
        tokio::spawn(async move {
            registry
                .send(
                    &node,
                    http::Method::GET,
                    format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities"),
                    None,
                    Vec::new(),
                    Bytes::new(),
                )
                .await
        })
    };
    let poll = poll_handle.await.expect("poll task should join");
    let request = poll
        .request
        .expect("node a poll should receive dispatched request");

    let wrong_error = aster_drive::storage::remote_protocol::tunnel::server::complete(
        &state,
        &node_b_model,
        RemoteTunnelResponse {
            request_id: request.request_id.clone(),
            status: 200,
            headers: Vec::new(),
            body: b"wrong node".to_vec(),
        },
    )
    .await
    .expect_err("wrong node must not complete another node's pending request");
    assert!(
        wrong_error
            .message()
            .contains("does not belong to this remote node"),
        "unexpected wrong-node error: {wrong_error}"
    );

    aster_drive::storage::remote_protocol::tunnel::server::complete(
        &state,
        &node_a_model,
        RemoteTunnelResponse {
            request_id: request.request_id,
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&serde_json::json!({
            "code": "success",
            "msg": "",
            "data": RemoteStorageCapabilities::current(),
            }))
            .expect("capabilities response should serialize"),
        },
    )
    .await
    .expect("owner node should still be able to complete pending request");
    let response = send_handle
        .await
        .expect("reverse tunnel send task should join")
        .expect("reverse tunnel send should complete after owner response");
    assert_eq!(response.status.as_u16(), 200);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_reverse_tunnel_records_offline_error_and_clears_on_poll() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-offline-error".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse node should be created");
    managed_follower_repo::touch_probe_result(
        state.writer_db(),
        node.id,
        "{}".to_string(),
        "capability probe failed".to_string(),
        Some(chrono::Utc::now()),
    )
    .await
    .expect("probe result should be persisted before tunnel lifecycle test");
    let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("remote node should be queryable after probe result");

    let error = state
        .remote_protocol
        .tunnel_registry()
        .send(
            &node_model,
            http::Method::GET,
            format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities"),
            None,
            Vec::new(),
            Bytes::new(),
        )
        .await
        .expect_err("offline reverse tunnel send should fail");
    assert!(error.message().contains("reverse tunnel is offline"));

    let info = remote_node::get(&state, node.id)
        .await
        .expect("remote node info should load");
    assert!(
        info.tunnel
            .runtime_error
            .contains("reverse tunnel is offline"),
        "runtime tunnel error should be visible immediately, got '{}'",
        info.tunnel.runtime_error
    );
    assert_eq!(
        info.last_probe_error, "capability probe failed",
        "tunnel runtime errors must not overwrite probe errors"
    );
    wait_for_tunnel_error_persisted(&state, node.id, "reverse tunnel is offline").await;

    let poll_state = state.clone();
    let poll_node = node_model.clone();
    let poll_handle = tokio::spawn(async move {
        aster_drive::storage::remote_protocol::tunnel::server::poll(&poll_state, &poll_node)
            .await
            .expect("reverse tunnel poll should clear stale error")
    });
    tokio::task::yield_now().await;
    let send_handle = {
        let registry = state.remote_protocol.tunnel_registry().clone();
        let node = node_model.clone();
        tokio::spawn(async move {
            registry
                .send(
                    &node,
                    http::Method::GET,
                    format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities"),
                    None,
                    Vec::new(),
                    Bytes::new(),
                )
                .await
        })
    };
    let polled = poll_handle.await.expect("poll task should join");
    let request = polled
        .request
        .expect("poll should receive the stale-error clearing request");
    aster_drive::storage::remote_protocol::tunnel::server::complete(
        &state,
        &node_model,
        RemoteTunnelResponse {
            request_id: request.request_id,
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&serde_json::json!({
            "code": "success",
            "msg": "",
            "data": RemoteStorageCapabilities::current(),
            }))
            .expect("capabilities response should serialize"),
        },
    )
    .await
    .expect("successful tunnel completion should clear stale error");
    send_handle
        .await
        .expect("send task should join")
        .expect("send should complete after success response");
    let cleared = remote_node::get(&state, node.id)
        .await
        .expect("remote node info should load after poll");
    assert_eq!(cleared.tunnel.runtime_error, "");
    assert_eq!(
        cleared.last_probe_error, "capability probe failed",
        "clearing tunnel runtime state must not clear probe state"
    );
}

#[actix_web::test]
async fn test_reverse_tunnel_polls_do_not_touch_updated_at() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-poll-updated-at".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse node should be created");
    let before = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("reverse node should be queryable before poll");
    tokio::time::sleep(Duration::from_millis(2)).await;

    let poll_state = state.clone();
    let poll_node = before.clone();
    let poll_handle = tokio::spawn(async move {
        aster_drive::storage::remote_protocol::tunnel::server::poll(&poll_state, &poll_node)
            .await
            .expect("reverse tunnel poll should succeed")
    });
    tokio::task::yield_now().await;
    let send_handle = {
        let registry = state.remote_protocol.tunnel_registry().clone();
        let node = before.clone();
        tokio::spawn(async move {
            registry
                .send(
                    &node,
                    http::Method::GET,
                    format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities"),
                    None,
                    Vec::new(),
                    Bytes::new(),
                )
                .await
        })
    };
    let polled = poll_handle.await.expect("poll task should join");
    let request = polled
        .request
        .expect("poll should receive the updated_at test request");
    aster_drive::storage::remote_protocol::tunnel::server::complete(
        &state,
        &before,
        RemoteTunnelResponse {
            request_id: request.request_id,
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&serde_json::json!({
                "code": "success",
                "msg": "",
                "data": RemoteStorageCapabilities::current(),
            }))
            .expect("capabilities response should serialize"),
        },
    )
    .await
    .expect("tunnel completion should finish updated_at test request");
    send_handle
        .await
        .expect("send task should join")
        .expect("send should complete after updated_at test response");

    let after = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let current = managed_follower_repo::find_by_id(state.writer_db(), node.id)
                .await
                .expect("reverse node should be queryable after poll");
            if current.tunnel_last_handshake_at.is_some() {
                break current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reverse tunnel handshake should be persisted");
    assert_eq!(
        after.updated_at, before.updated_at,
        "tunnel heartbeat should not change configuration updated_at"
    );
    assert!(after.tunnel_last_handshake_at.is_some());
}

#[actix_web::test]
async fn test_effective_direct_nodes_reject_tunnel_http_endpoints_without_touching_last_seen() {
    for (name, transport_mode) in [
        ("direct-tunnel-rejected", RemoteNodeTransportMode::Direct),
        ("auto-direct-tunnel-rejected", RemoteNodeTransportMode::Auto),
    ] {
        let state = common::setup().await;
        let primary_server = spawn_reverse_tunnel_primary_server(state.clone()).await;
        let node = remote_node::create(
            &state,
            remote_node::CreateRemoteNodeInput {
                name: name.to_string(),
                base_url: "http://follower.example.com".to_string(),
                transport_mode,
                is_enabled: true,
            },
        )
        .await
        .expect("effective direct node should be created");
        let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("effective direct node should be queryable");

        let client = aster_forge_http::HttpClient::builder()
            .build()
            .expect("test HTTP client");
        let (status, response) = send_signed_tunnel_json_raw(
            &client,
            &node_model,
            &primary_server.base_url,
            REMOTE_TUNNEL_POLL_PATH,
            serde_json::json!({ "access_key": node_model.access_key }),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
        assert!(
            response["msg"]
                .as_str()
                .unwrap_or_default()
                .contains("does not resolve to reverse tunnel")
        );
        let (status, response) = send_signed_tunnel_json_raw(
            &client,
            &node_model,
            &primary_server.base_url,
            REMOTE_TUNNEL_COMPLETE_PATH,
            serde_json::json!({
                "request_id": "not-pending",
                "status": 200,
                "headers": [],
                "body": [],
            }),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
        assert!(
            response["msg"]
                .as_str()
                .unwrap_or_default()
                .contains("does not resolve to reverse tunnel")
        );
        assert!(
            !response["msg"]
                .as_str()
                .unwrap_or_default()
                .contains("no longer pending"),
            "transport gate should reject completion before pending-request lookup: {response}"
        );

        let after = managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("effective direct node should remain queryable");
        assert_eq!(after.tunnel_last_handshake_at, None);

        primary_server.stop().await;
    }
}

#[actix_web::test]
async fn test_reverse_tunnel_completion_rejects_body_above_cap() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-too-large-complete".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node should be created");
    let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("node should be queryable");

    let error = aster_drive::storage::remote_protocol::tunnel::server::complete(
        &state,
        &node_model,
        RemoteTunnelResponse {
            request_id: "too-large".to_string(),
            status: 200,
            headers: Vec::new(),
            body: vec![0; REMOTE_TUNNEL_BODY_LIMIT + 1],
        },
    )
    .await
    .expect_err("oversized tunnel response must be rejected before pending lookup");
    assert!(
        error
            .message()
            .contains("reverse tunnel response body exceeds"),
        "unexpected oversized response error: {error}"
    );
}

#[actix_web::test]
async fn test_reverse_tunnel_route_accepts_payload_above_global_json_limit() {
    const {
        assert!(REMOTE_TUNNEL_JSON_LIMIT > 1024 * 1024);
    }

    let state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(state.clone()).await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-json-limit".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("node should be created");
    let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("node should be queryable");

    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let (status, response) = send_signed_tunnel_json_raw(
        &client,
        &node_model,
        &primary_server.base_url,
        REMOTE_TUNNEL_COMPLETE_PATH,
        serde_json::json!({
            "request_id": "not-pending",
            "status": 200,
            "headers": [],
            "body": vec![b'a'; 1024 * 1024 + 1],
        }),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert!(
        response["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("no longer pending"),
        "large complete should reach handler instead of JSON limit: {response}"
    );

    primary_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_remote_policy_rejects_presigned_strategies() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-presigned-rejected".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created");

    let make_input = |options: RemotePolicyTransferOptions| policy::CreateStoragePolicyInput {
        name: "Reverse Presigned Rejected".to_string(),
        connection: common::remote_connection(
            "reverse-presigned",
            Some(node.id),
            Some("reverse-presigned-target".to_string()),
            options.download_strategy(),
            options.upload_strategy(),
        ),
        max_file_size: 0,
        chunk_size: Some(5_242_880),
        is_default: false,
        allowed_types: None,
    };

    let upload_error = policy::create(
        &state,
        make_input(RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        }),
    )
    .await
    .expect_err("reverse tunnel should reject presigned remote upload policies");
    assert_eq!(
        upload_error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
    );
    assert!(
        upload_error
            .message()
            .contains("reverse tunnel remote nodes do not support presigned")
    );

    let download_error = policy::create(
        &state,
        make_input(RemotePolicyTransferOptions {
            remote_download_strategy: Some(RemoteDownloadStrategy::Presigned),
            ..Default::default()
        }),
    )
    .await
    .expect_err("reverse tunnel should reject presigned remote download policies");
    assert_eq!(
        download_error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
    );
    assert!(
        download_error
            .message()
            .contains("reverse tunnel remote nodes do not support presigned")
    );
}

#[actix_web::test]
async fn test_auto_empty_url_remote_policy_rejects_presigned_strategies() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "auto-empty-presigned-rejected".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::Auto,
            is_enabled: true,
        },
    )
    .await
    .expect("auto remote node should be created without base_url");

    let error = policy::create(
        &state,
        policy::CreateStoragePolicyInput {
            name: "Auto Empty Presigned Rejected".to_string(),
            connection: common::remote_connection(
                "auto-empty-presigned",
                Some(node.id),
                Some("auto-empty-target".to_string()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::Presigned,
            ),
            max_file_size: 0,
            chunk_size: Some(5_242_880),
            is_default: false,
            allowed_types: None,
        },
    )
    .await
    .expect_err(
        "auto node without base_url resolves to reverse tunnel and should reject presigned",
    );
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
    );
    assert!(
        error
            .message()
            .contains("reverse tunnel remote nodes do not support presigned")
    );
}

#[actix_web::test]
async fn test_reverse_tunnel_remote_policy_update_rejects_presigned_strategies() {
    let state = common::setup().await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-presigned-update-rejected".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created");
    seed_remote_capabilities(&state, node.id, RemoteStorageCapabilities::current()).await;
    let policy = insert_remote_policy_fixture_with_options(
        &state,
        node.id,
        "Reverse Presigned Update Rejected",
        "reverse-presigned-update",
        "reverse-update-target",
        RemotePolicyTransferOptions::default(),
        5_242_880,
    )
    .await;
    let existing_config = common::remote_policy_config(&policy);

    let upload_error = policy::update(
        &state,
        policy.id,
        policy::UpdateStoragePolicyInput {
            connector_config: Some(common::remote_connector_config(
                existing_config.base_path.clone(),
                existing_config.remote_node_id,
                existing_config.remote_storage_target_key.clone(),
                existing_config.remote_download_strategy,
                RemoteUploadStrategy::Presigned,
            )),
            ..Default::default()
        },
    )
    .await
    .expect_err("reverse tunnel should reject presigned upload policy updates");
    assert_eq!(
        upload_error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
    );
    assert!(
        upload_error
            .message()
            .contains("reverse tunnel remote nodes do not support presigned")
    );

    let download_error = policy::update(
        &state,
        policy.id,
        policy::UpdateStoragePolicyInput {
            connector_config: Some(common::remote_connector_config(
                existing_config.base_path,
                existing_config.remote_node_id,
                existing_config.remote_storage_target_key,
                RemoteDownloadStrategy::Presigned,
                existing_config.remote_upload_strategy,
            )),
            ..Default::default()
        },
    )
    .await
    .expect_err("reverse tunnel should reject presigned download policy updates");
    assert_eq!(
        download_error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
    );
    assert!(
        download_error
            .message()
            .contains("reverse tunnel remote nodes do not support presigned")
    );
}

#[actix_web::test]
async fn test_remote_node_update_rejects_reverse_tunnel_when_referenced_policy_uses_presigned() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "direct-presigned-update-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("direct remote node should be created");
    seed_remote_capabilities(
        &consumer_state,
        node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;
    let _policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        node.id,
        "Direct Presigned Before Reverse Switch",
        "direct-presigned-before-switch",
        "direct-presigned-target",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        5_242_880,
    )
    .await;

    let error = remote_node::update(
        &consumer_state,
        node.id,
        remote_node::UpdateRemoteNodeInput {
            base_url: Some(String::new()),
            transport_mode: Some(RemoteNodeTransportMode::ReverseTunnel),
            ..Default::default()
        },
    )
    .await
    .expect_err("node with presigned policies must not switch to reverse tunnel");
    assert!(
        error.message().contains("uses presigned"),
        "unexpected reverse switch error: {error}"
    );

    let still_direct = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("remote node should still exist");
    assert_eq!(still_direct.transport_mode, RemoteNodeTransportMode::Direct);
    assert_eq!(still_direct.base_url, provider_server.base_url);

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_binding_control_primary_state_overrides_higher_local_revision_while_disabled() {
    let follower_database_state = common::setup().await;
    let primary_state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(primary_state.clone()).await;

    let node = remote_node::create(
        &primary_state,
        remote_node::CreateRemoteNodeInput {
            name: "authoritative-disabled-node".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: false,
        },
    )
    .await
    .expect("disabled direct node should be created");
    let node_model = managed_follower_repo::find_by_id(primary_state.writer_db(), node.id)
        .await
        .expect("primary node should be queryable");
    let (binding, _) = master_binding::upsert_from_enrollment(
        follower_database_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "stale-local-name".to_string(),
            master_url: primary_server.base_url.clone(),
            access_key: node_model.access_key.clone(),
            secret_key: node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("follower binding should be created");
    master_binding::sync_from_primary(
        &follower_database_state.follower_view(),
        &binding.access_key,
        master_binding::SyncMasterBindingInput {
            name: "stale-local-name".to_string(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::ReverseTunnel,
            desired_revision: 9,
        },
    )
    .await
    .expect("higher stale local revision should be seeded");

    let follower_state = follower_database_state.follower_view();
    reconcile_and_ack_binding_control(&follower_state).await;
    let reconciled = master_binding_repo::find_by_access_key(
        follower_database_state.writer_db(),
        &binding.access_key,
    )
    .await
    .expect("reconciled binding lookup should succeed")
    .expect("reconciled binding should exist");
    assert_eq!(reconciled.name, "authoritative-disabled-node");
    assert!(!reconciled.is_enabled);
    assert_eq!(
        reconciled.resolved_transport,
        ResolvedRemoteTransport::Direct
    );
    assert_eq!(reconciled.desired_revision, node_model.binding_revision);
    assert_eq!(reconciled.applied_revision, node_model.binding_revision);

    let acknowledged = managed_follower_repo::find_by_id(primary_state.writer_db(), node.id)
        .await
        .expect("acknowledged primary node should be queryable");
    assert_eq!(
        acknowledged.binding_applied_revision,
        acknowledged.binding_revision
    );

    primary_server.stop().await;
}

#[actix_web::test]
async fn test_binding_control_reconciliation_reports_per_binding_pull_failure() {
    let state = common::setup().await;
    master_binding::upsert_from_enrollment(
        state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "unreachable-primary".to_string(),
            master_url: "http://127.0.0.1:9".to_string(),
            access_key: "unreachable-primary-access".to_string(),
            secret_key: "unreachable-primary-secret".to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("unreachable primary binding should be created");
    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .expect("binding control test client should build");

    assert!(
        !aster_drive::services::remote::binding_control::reconcile_all(
            &state.follower_view(),
            &client,
        )
        .await,
        "a per-binding pull failure must prevent the reconciliation cycle from being acknowledged"
    );
}

#[actix_web::test]
async fn test_binding_state_endpoint_applies_revision_ack_boundaries() {
    let state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(state.clone()).await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "binding-ack-boundaries".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: false,
        },
    )
    .await
    .expect("binding ack boundary node should be created");
    let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("binding ack boundary node should be queryable");
    assert_eq!(node_model.binding_applied_revision, 0);
    let revision = node_model.binding_revision;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");

    let (status, response) =
        send_signed_binding_state_raw(&client, &node_model, &primary_server.base_url, -1).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(response["code"], ApiErrorCode::BadRequest.as_str());
    assert_eq!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("node should remain queryable after negative ack")
            .binding_applied_revision,
        0
    );

    let (status, response) =
        send_signed_binding_state_raw(&client, &node_model, &primary_server.base_url, 0).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(response["data"]["desired_revision"], revision);
    assert_eq!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("node should remain queryable after zero ack")
            .binding_applied_revision,
        0
    );

    let (status, _) =
        send_signed_binding_state_raw(&client, &node_model, &primary_server.base_url, revision + 1)
            .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("node should remain queryable after future ack")
            .binding_applied_revision,
        0
    );

    let (status, _) =
        send_signed_binding_state_raw(&client, &node_model, &primary_server.base_url, revision)
            .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("node should remain queryable after current ack")
            .binding_applied_revision,
        revision
    );

    let (status, _) =
        send_signed_binding_state_raw(&client, &node_model, &primary_server.base_url, revision)
            .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .expect("node should remain queryable after repeated ack")
            .binding_applied_revision,
        revision
    );

    primary_server.stop().await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_binding_state_endpoint_rejects_primary_auth_failures() {
    let state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(state.clone()).await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "binding-auth-failures".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: false,
        },
    )
    .await
    .expect("binding auth node should be created");
    let node_model = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .expect("binding auth node should be queryable");
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let path_and_query = format!("{REMOTE_NODE_BINDING_STATE_PATH}?applied_revision=0");

    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        reqwest::header::HeaderMap::new(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::TokenInvalid.as_str());

    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        internal_auth_headers(
            &node_model.access_key,
            "not-a-timestamp",
            "invalid-ts",
            "00",
        ),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::TokenInvalid.as_str());

    let stale_timestamp = Utc::now().timestamp() - INTERNAL_AUTH_SKEW_SECS - 1;
    let stale_nonce = "stale-binding-auth";
    let stale_signature = sign_internal_request(
        &node_model.secret_key,
        "GET",
        &path_and_query,
        stale_timestamp,
        stale_nonce,
        None,
    );
    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        internal_auth_headers(
            &node_model.access_key,
            &stale_timestamp.to_string(),
            stale_nonce,
            &stale_signature,
        ),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::TokenInvalid.as_str());

    let unknown_timestamp = Utc::now().timestamp();
    let unknown_nonce = "unknown-binding-auth";
    let unknown_signature = sign_internal_request(
        "unknown-secret",
        "GET",
        &path_and_query,
        unknown_timestamp,
        unknown_nonce,
        None,
    );
    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        internal_auth_headers(
            "unknown-access-key",
            &unknown_timestamp.to_string(),
            unknown_nonce,
            &unknown_signature,
        ),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::CredentialsFailed.as_str());

    let mismatch_timestamp = Utc::now().timestamp();
    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        internal_auth_headers(
            &node_model.access_key,
            &mismatch_timestamp.to_string(),
            "mismatched-binding-auth",
            "00",
        ),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::CredentialsFailed.as_str());

    let replay_timestamp = Utc::now().timestamp();
    let replay_nonce = "replayed-binding-auth";
    let replay_signature = sign_internal_request(
        &node_model.secret_key,
        "GET",
        &path_and_query,
        replay_timestamp,
        replay_nonce,
        None,
    );
    let replay_headers = internal_auth_headers(
        &node_model.access_key,
        &replay_timestamp.to_string(),
        replay_nonce,
        &replay_signature,
    );
    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        replay_headers.clone(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(response["code"], ApiErrorCode::Success.as_str());
    let (status, response) = send_remote_node_control_get_raw(
        &client,
        &primary_server.base_url,
        &path_and_query,
        replay_headers,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(response["code"], ApiErrorCode::TokenInvalid.as_str());

    primary_server.stop().await;
}

#[actix_web::test]
async fn test_direct_and_auto_to_reverse_converges_over_binding_control_plane() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "direct-to-reverse".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("direct remote node should be created");
    let node_model = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("direct remote node should be queryable");
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: node_model.name.clone(),
            master_url: primary_server.base_url.clone(),
            access_key: node_model.access_key.clone(),
            secret_key: node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    master_binding::sync_from_primary(
        &provider_state.follower_view(),
        &node_model.access_key,
        master_binding::SyncMasterBindingInput {
            name: node_model.name.clone(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 2,
        },
    )
    .await
    .expect("direct binding state should be seeded");
    seed_remote_capabilities(
        &consumer_state,
        node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;
    let follower_state = provider_state.follower_view();
    reconcile_and_ack_binding_control(&follower_state).await;

    remote_node::update(
        &consumer_state,
        node.id,
        remote_node::UpdateRemoteNodeInput {
            transport_mode: Some(RemoteNodeTransportMode::Auto),
            ..Default::default()
        },
    )
    .await
    .expect("auto with a base URL should resolve to direct transport");
    reconcile_and_ack_binding_control(&follower_state).await;
    let auto_primary = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("auto primary node should be queryable");
    assert_eq!(
        auto_primary.binding_revision, node_model.binding_revision,
        "changing configured mode without changing resolved transport must not create a binding revision"
    );
    let auto_binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &node_model.access_key)
            .await
            .expect("provider binding lookup should succeed")
            .expect("provider binding should exist");
    assert_eq!(
        auto_binding.resolved_transport,
        ResolvedRemoteTransport::Direct
    );

    remote_node::update(
        &consumer_state,
        node.id,
        remote_node::UpdateRemoteNodeInput {
            transport_mode: Some(RemoteNodeTransportMode::ReverseTunnel),
            ..Default::default()
        },
    )
    .await
    .expect("direct to reverse transition should update primary desired state");
    reconcile_and_ack_binding_control(&follower_state).await;

    let binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &node_model.access_key)
            .await
            .expect("provider binding lookup should succeed")
            .expect("provider binding should exist");
    assert_eq!(
        binding.resolved_transport,
        ResolvedRemoteTransport::ReverseTunnel
    );

    let primary_node = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("primary node should remain queryable");
    assert_eq!(
        primary_node.binding_applied_revision,
        primary_node.binding_revision
    );
    assert_eq!(
        primary_node.binding_revision,
        node_model.binding_revision + 1
    );

    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_node_reverse_to_direct_converges_over_binding_control_plane() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-to-direct".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created");
    let node_model = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("reverse remote node should be queryable");
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: node_model.name.clone(),
            master_url: primary_server.base_url.clone(),
            access_key: node_model.access_key.clone(),
            secret_key: node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    seed_remote_capabilities(
        &consumer_state,
        node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;
    let follower_state = provider_state.follower_view();
    reconcile_and_ack_binding_control(&follower_state).await;

    remote_node::update(
        &consumer_state,
        node.id,
        remote_node::UpdateRemoteNodeInput {
            base_url: Some(provider_server.base_url.clone()),
            transport_mode: Some(RemoteNodeTransportMode::Direct),
            ..Default::default()
        },
    )
    .await
    .expect("reverse to direct transition should update primary desired state");
    reconcile_and_ack_binding_control(&follower_state).await;

    let binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &node_model.access_key)
            .await
            .expect("provider binding lookup should succeed")
            .expect("provider binding should exist");
    assert_eq!(binding.resolved_transport, ResolvedRemoteTransport::Direct);

    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_direct_without_base_url_to_reverse_converges_without_data_path() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "direct-without-base-url".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("direct remote node without a base URL should be created");
    let node_model = managed_follower_repo::find_by_id(consumer_state.writer_db(), node.id)
        .await
        .expect("direct remote node should be queryable");
    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: node_model.name.clone(),
            master_url: primary_server.base_url.clone(),
            access_key: node_model.access_key.clone(),
            secret_key: node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    master_binding::sync_from_primary(
        &provider_state.follower_view(),
        &node_model.access_key,
        master_binding::SyncMasterBindingInput {
            name: node_model.name.clone(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 2,
        },
    )
    .await
    .expect("direct binding state should be seeded");
    seed_remote_capabilities(
        &consumer_state,
        node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;
    let follower_state = provider_state.follower_view();
    reconcile_and_ack_binding_control(&follower_state).await;

    remote_node::update(
        &consumer_state,
        node.id,
        remote_node::UpdateRemoteNodeInput {
            transport_mode: Some(RemoteNodeTransportMode::ReverseTunnel),
            ..Default::default()
        },
    )
    .await
    .expect("direct node without a base URL should update primary desired state");
    reconcile_and_ack_binding_control(&follower_state).await;

    let binding =
        master_binding_repo::find_by_access_key(provider_state.writer_db(), &node_model.access_key)
            .await
            .expect("provider binding lookup should succeed")
            .expect("provider binding should exist");
    assert_eq!(
        binding.resolved_transport,
        ResolvedRemoteTransport::ReverseTunnel
    );

    primary_server.stop().await;
}

#[actix_web::test]
async fn test_remote_presigned_download_redirects_to_follower() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Download Policy",
        "presigned-download-base",
        RemotePolicyTransferOptions {
            remote_download_strategy: Some(RemoteDownloadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let (token, _) = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "remote-presigned-download", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"hello remote presigned download".to_vec();
    let upload_path = write_temp_upload_file(
        &consumer_state,
        &format!("remote-presigned-download-{}.txt", uuid::Uuid::new_v4()),
        &body,
    )
    .await;
    let upload_path_string = upload_path.to_string_lossy().into_owned();
    let created = file::store_from_temp(
        &consumer_state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(folder.id),
            "presigned-download.txt",
            &upload_path_string,
            i64::try_from(body.len()).expect("body length should fit i64"),
        ),
    )
    .await
    .expect("remote file upload should succeed");
    aster_forge_utils::fs::cleanup_temp_file(&upload_path_string).await;

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{}/download", created.id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FOUND);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let location = resp
        .headers()
        .get(actix_web::http::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("download redirect should contain Location")
        .to_string();
    assert!(
        location.starts_with(&provider_server.base_url),
        "remote download should redirect to the follower"
    );
    assert!(
        location.contains("response-content-disposition="),
        "presigned URL should preserve attachment filename"
    );
    assert!(
        location.contains("response-cache-control="),
        "presigned URL should preserve cache-control"
    );

    let response = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client")
        .get(&location)
        .header(reqwest::header::ORIGIN, "http://master.example.com")
        .send()
        .await
        .expect("presigned remote download request should succeed");
    assert!(response.status().is_success());
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://master.example.com")
    );
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    assert!(
        response
            .headers()
            .get(reqwest::header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|value| value.to_str().ok())
            .expect("presigned remote download should expose response headers")
            .contains("Content-Disposition")
    );
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename*=UTF-8''presigned%2Ddownload.txt")
    );
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("private, max-age=0, must-revalidate")
    );
    assert_eq!(
        response
            .bytes()
            .await
            .expect("presigned remote download body should be readable")
            .as_ref(),
        body
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_disabling_remote_node_converges_follower_binding_and_blocks_remote_use() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;
    let primary_server = spawn_reverse_tunnel_primary_server(consumer_state.clone()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: primary_server.base_url.clone(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;
    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Existing Remote Policy",
        "disabled-base",
    )
    .await;

    remote_node::update(
        &consumer_state,
        consumer_node.id,
        remote_node::UpdateRemoteNodeInput {
            is_enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .expect("disabling remote node should succeed");

    reconcile_and_ack_binding_control(&provider_state.follower_view()).await;

    let provider_binding = master_binding_repo::find_by_access_key(
        provider_state.writer_db(),
        &consumer_node_model.access_key,
    )
    .await
    .expect("provider binding lookup should succeed")
    .expect("provider binding should still exist");
    assert!(!provider_binding.is_enabled);

    let forbidden_client = RemoteStorageClient::new(
        &provider_server.base_url,
        &consumer_node_model.access_key,
        &consumer_node_model.secret_key,
    )
    .expect("manual remote client should initialize");
    let probe_error = forbidden_client
        .probe_capabilities()
        .await
        .expect_err("disabled binding should reject signed internal requests");
    assert_eq!(probe_error.code(), "E060");
    assert!(probe_error.message().contains("master binding is disabled"));

    let create_error = policy::create(
        &consumer_state,
        policy::CreateStoragePolicyInput {
            name: "Disabled Remote Policy".to_string(),
            connection: common::remote_connection(
                String::new(),
                Some(consumer_node.id),
                Some("disabled-target".to_string()),
                RemoteDownloadStrategy::RelayStream,
                RemoteUploadStrategy::RelayStream,
            ),
            max_file_size: 0,
            chunk_size: None,
            is_default: false,
            allowed_types: Some(Vec::new()),
        },
    )
    .await
    .expect_err("disabled remote nodes should not be bindable to remote policies");
    assert_eq!(create_error.code(), "E005");
    assert_eq!(
        create_error.api_error_code(),
        ApiErrorCode::PolicyRemoteNodeDisabled
    );
    assert!(create_error.message().contains("is disabled"));

    let driver_error = match consumer_state.driver_registry.get_driver(&remote_policy) {
        Ok(_) => panic!("disabled remote nodes should not resolve into remote drivers"),
        Err(error) => error,
    };
    assert_eq!(driver_error.code(), "E060");
    assert!(driver_error.message().contains("is disabled"));

    primary_server.stop().await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_saved_remote_node_connection_endpoint_returns_precondition_failed_for_disabled_binding()
 {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    master_binding::sync_from_primary(
        &provider_state.follower_view(),
        &consumer_node_model.access_key,
        master_binding::SyncMasterBindingInput {
            name: "consumer-access".to_string(),
            is_enabled: false,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: 2,
        },
    )
    .await
    .expect("provider binding should disable cleanly");

    let app = create_test_app!(consumer_state.clone());
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/remote-nodes/{}/test",
            consumer_node.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 412);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .unwrap()
            .contains("master binding is disabled")
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_disabled_remote_nodes_skip_network_during_health_checks() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (provider_server, request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let remote_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "disabled-health-check-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: false,
        },
    )
    .await
    .expect("disabled remote node should be created");

    let stats = remote_node::run_health_tests(&consumer_state)
        .await
        .expect("health checks should finish");

    assert_eq!(stats.checked, 0);
    assert_eq!(stats.healthy, 0);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.skipped, 1);
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        0,
        "disabled remote nodes should not send health-check traffic",
    );

    let remote_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), remote_node.id)
            .await
            .expect("disabled remote node should remain queryable");
    assert_eq!(remote_node_model.last_probe_at, None);

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_pending_remote_nodes_skip_network_during_health_checks() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (provider_server, request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let remote_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "pending-health-check-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("pending remote node should be created");

    let stats = remote_node::run_health_tests(&consumer_state)
        .await
        .expect("health checks should finish");

    assert_eq!(stats.checked, 0);
    assert_eq!(stats.healthy, 0);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.skipped, 1);
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        0,
        "pending remote nodes should not send health-check traffic",
    );

    let remote_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), remote_node.id)
            .await
            .expect("pending remote node should remain queryable");
    assert_eq!(remote_node_model.last_probe_at, None);
    assert_eq!(
        remote_node_model.last_probe_error, "",
        "pending remote nodes should not record probe failures",
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_pending_remote_node_connection_test_requires_completed_enrollment_before_network() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (provider_server, request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let remote_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "pending-connection-test-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("pending remote node should be created");

    let error = remote_node::test_connection(&consumer_state, remote_node.id)
        .await
        .expect_err("pending remote node should reject connection tests");

    assert_eq!(
        error.message(),
        remote_node::REMOTE_NODE_ENROLLMENT_REQUIRED_MESSAGE,
    );
    assert_eq!(
        error.http_status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
    );
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        0,
        "pending remote node connection tests should not send network traffic",
    );

    let remote_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), remote_node.id)
            .await
            .expect("pending remote node should remain queryable");
    assert_eq!(remote_node_model.last_probe_at, None);
    assert_eq!(remote_node_model.last_probe_error, "");

    provider_server.stop().await;
}

/// Verify remote storage targets require completed enrollment before network.
#[actix_web::test]
async fn test_remote_storage_targets_require_completed_enrollment_before_network() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (provider_server, request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let remote_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "pending-ingress-profile-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("pending remote node should be created");

    let error = storage_target::list_remote(&consumer_state, remote_node.id)
        .await
        .expect_err("pending remote node should reject remote remote storage target reads");

    assert_eq!(
        error.message(),
        remote_node::REMOTE_NODE_ENROLLMENT_REQUIRED_MESSAGE,
    );
    assert_eq!(
        error.http_status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
    );
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        0,
        "pending remote remote storage target reads should not send network traffic",
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_health_checks_only_touch_enabled_remote_nodes_in_mixed_sets() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (enabled_server, enabled_request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;
    let (disabled_server, disabled_request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let enabled_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "enabled-health-check-target".to_string(),
            base_url: enabled_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("enabled remote node should be created");
    let enabled_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), enabled_node.id)
            .await
            .expect("enabled remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "enabled-health-check-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: enabled_node_model.access_key.clone(),
            secret_key: enabled_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding for enabled node should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &enabled_node_model.access_key,
        &enabled_node_model.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, enabled_node.id).await;

    let disabled_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "disabled-health-check-target".to_string(),
            base_url: disabled_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: false,
        },
    )
    .await
    .expect("disabled remote node should be created");

    let stats = remote_node::run_health_tests(&consumer_state)
        .await
        .expect("mixed health checks should finish");

    assert_eq!(stats.checked, 1);
    assert_eq!(stats.healthy, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.skipped, 1);
    assert_eq!(
        enabled_request_count.load(Ordering::Relaxed),
        2,
        "enabled remote node should sync binding and probe capabilities",
    );
    assert_eq!(
        disabled_request_count.load(Ordering::Relaxed),
        0,
        "disabled remote node should not send any health-check traffic",
    );

    let enabled_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), enabled_node.id)
            .await
            .expect("enabled remote node should remain queryable");
    let disabled_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), disabled_node.id)
            .await
            .expect("disabled remote node should remain queryable");
    assert!(enabled_node_model.last_probe_at.is_some());
    assert_eq!(disabled_node_model.last_probe_at, None);

    enabled_server.stop().await;
    disabled_server.stop().await;
}

#[actix_web::test]
async fn test_reverse_tunnel_remote_nodes_are_checked_by_health_tests_without_base_url() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let (provider_server, request_count) =
        spawn_counting_internal_storage_server(provider_state.follower_view()).await;

    let remote_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "reverse-health-check-target".to_string(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .expect("reverse remote node should be created");
    let remote_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), remote_node.id)
            .await
            .expect("reverse remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "reverse-health-check-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: remote_node_model.access_key.clone(),
            secret_key: remote_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding for reverse health check should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &provider_binding.access_key,
        &provider_binding.access_key,
    )
    .await;
    mark_remote_node_enrollment_completed(&consumer_state, remote_node.id).await;

    let (tunnel_shutdown, tunnel_handle) = start_test_reverse_tunnel_worker(
        consumer_state.clone(),
        remote_node_model,
        provider_server.base_url.clone(),
    )
    .await;

    let stats = remote_node::run_health_tests(&consumer_state)
        .await
        .expect("reverse health checks should finish through tunnel");

    assert_eq!(stats.checked, 1);
    assert_eq!(stats.healthy, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.skipped, 0);
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        2,
        "reverse tunnel health check should sync binding and probe capabilities",
    );

    let checked_node =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), remote_node.id)
            .await
            .expect("reverse remote node should remain queryable");
    assert!(checked_node.last_probe_at.is_some());
    assert_eq!(checked_node.last_probe_error, "");

    stop_test_reverse_tunnel_worker(tunnel_shutdown, tunnel_handle).await;
    provider_server.stop().await;
}

#[actix_web::test]
async fn test_thumbnail_endpoint_returns_precondition_failed_when_remote_node_disabled() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy(
        &consumer_state,
        consumer_node.id,
        "Remote Thumb Policy",
        "thumb-base",
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let (token, _) = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");

    let folder = folder::create(&consumer_state, user.id, "remote-thumbs", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let png_bytes = build_test_png();
    let upload_path = write_temp_upload_file(
        &consumer_state,
        &format!("remote-thumb-{}.png", uuid::Uuid::new_v4()),
        &png_bytes,
    )
    .await;
    let upload_path_string = upload_path.to_string_lossy().into_owned();
    let created = file::store_from_temp(
        &consumer_state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(folder.id),
            "thumb-source.png",
            &upload_path_string,
            i64::try_from(png_bytes.len()).expect("png size should fit i64"),
        ),
    )
    .await
    .expect("remote thumbnail source upload should succeed");
    aster_forge_utils::fs::cleanup_temp_file(&upload_path_string).await;

    let created_file = file_repo::find_by_id(consumer_state.writer_db(), created.id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");
    aster_drive::services::media::processing::generate_and_store_thumbnail(
        &consumer_state,
        &created_blob,
        &created_file.name,
        &created_file.mime_type,
    )
    .await
    .expect("thumbnail should generate while remote node is enabled");

    remote_node::update(
        &consumer_state,
        consumer_node.id,
        remote_node::UpdateRemoteNodeInput {
            is_enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .expect("disabling remote node should succeed");

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{}/thumbnail", created.id))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 412);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert!(body["msg"].as_str().unwrap().contains("remote node #"));
    assert!(body["msg"].as_str().unwrap().contains("is disabled"));

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_presigned_upload_writes_directly_to_provider() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Policy",
        "presigned-base",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "remote-presigned", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"presigned-remote-upload".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "presigned.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");
    assert_eq!(
        init.mode,
        aster_drive_model::types::UploadTransport::Presigned
    );

    let upload_id = init
        .upload_id
        .expect("presigned mode should return upload id");
    let presigned_request = init
        .presigned_request
        .clone()
        .expect("presigned mode should return presigned_request");
    let response = put_presigned_bytes(&presigned_request, body.clone()).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(
        response.headers().get(reqwest::header::ETAG).is_some(),
        "remote presigned upload should return ETag header"
    );
    let session = upload_session_repo::find_by_id(consumer_state.writer_db(), &upload_id)
        .await
        .expect("upload session should exist");
    let temp_key = session
        .object_temp_key
        .clone()
        .expect("remote presigned temp key should exist");
    let uploaded_temp_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        "",
        &format!(
            "{}/{}",
            common::remote_policy_config(&remote_policy)
                .base_path
                .trim_matches('/'),
            temp_key
        ),
    );
    let uploaded_temp = tokio::fs::read(&uploaded_temp_path)
        .await
        .expect("provider temp object should exist after presigned PUT");
    assert_eq!(uploaded_temp, body);
    let remote_driver = consumer_state
        .driver_registry
        .get_driver(&remote_policy)
        .expect("remote driver should be available");
    let remote_metadata = remote_driver
        .metadata(&temp_key)
        .await
        .expect("remote metadata should see uploaded temp object");
    assert_eq!(
        remote_metadata.size,
        u64::try_from(body.len()).expect("body length should fit u64")
    );

    let temp_dir = aster_drive::services::files::upload::temp_layout::session_dir(
        &consumer_state.config.server.upload_temp_dir,
        &upload_id,
    );
    assert!(
        !tokio::fs::try_exists(&temp_dir)
            .await
            .expect("temp dir existence should be readable"),
        "single-file remote presigned upload should not create local chunk temp dir"
    );

    let created = upload::complete_upload(&consumer_state, &upload_id, user.id, None)
        .await
        .expect("remote presigned upload should complete");
    let created_file = file_repo::find_by_id(consumer_state.writer_db(), created.id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");
    assert_ne!(
        created_blob.storage_path.as_deref(),
        Some(temp_key.as_str()),
        "completed remote presigned uploads must be copied away from the still-valid PUT key"
    );
    assert!(
        created_blob.hash.starts_with("remote-"),
        "remote presigned uploads should keep remote opaque blob identity"
    );
    assert!(
        !remote_driver
            .exists(&temp_key)
            .await
            .expect("remote temp key existence should be queryable"),
        "remote presigned temp key should be removed after final copy"
    );

    let stored_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path"),
    );
    let stored = tokio::fs::read(&stored_path)
        .await
        .expect("provider should receive direct presigned upload");
    assert_eq!(stored, body);

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_force_delete_policy_cleans_late_remote_presigned_put_e2e() {
    use crate::common::task_support;
    use aster_drive::services::task;
    use aster_drive_model::types::BackgroundTaskStatus;

    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "late-presigned-provider".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "late-presigned-consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;
    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Late Remote Presigned Cleanup",
        "late-presigned-base",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "late-remote-presigned", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"late remote presigned write after force delete".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "late-remote.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");
    assert_eq!(
        init.mode,
        aster_drive_model::types::UploadTransport::Presigned
    );
    let upload_id = init
        .upload_id
        .expect("presigned mode should return upload id");
    let presigned_request = init
        .presigned_request
        .clone()
        .expect("presigned mode should return presigned_request");
    let session = upload_session_repo::find_by_id(consumer_state.writer_db(), &upload_id)
        .await
        .expect("upload session should exist");
    let temp_key = session
        .object_temp_key
        .clone()
        .expect("remote presigned temp key should exist");
    let provider_temp_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        "",
        &format!(
            "{}/{}",
            common::remote_policy_config(&remote_policy)
                .base_path
                .trim_matches('/'),
            temp_key
        ),
    );
    assert!(
        !tokio::fs::try_exists(&provider_temp_path)
            .await
            .expect("provider temp path existence should be readable"),
        "temp object should not exist before the late PUT"
    );

    policy::delete(&consumer_state, remote_policy.id, true)
        .await
        .expect("force deleting remote policy with pending presigned session should succeed");
    assert!(
        policy_repo::find_by_id(consumer_state.writer_db(), remote_policy.id)
            .await
            .is_err(),
        "remote policy should be deleted"
    );
    assert!(
        upload_session_repo::find_by_id(consumer_state.writer_db(), &upload_id)
            .await
            .is_err(),
        "force delete should remove the remote upload session before the old URL expires"
    );

    let response = put_presigned_bytes(&presigned_request, body.clone()).await;
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "old remote presigned URL should still accept PUT until it expires"
    );
    let uploaded = tokio::fs::read(&provider_temp_path)
        .await
        .expect("late PUT should create an orphan provider temp object");
    assert_eq!(uploaded, body);

    let cleanup_task = task_support::list_kind(
        &consumer_state,
        aster_drive_model::types::BackgroundTaskKind::StoragePolicyTempCleanup,
        8,
    )
    .await
    .into_iter()
    .next()
    .expect("force delete should schedule delayed cleanup");
    assert_eq!(
        task_support::drive_status(&cleanup_task),
        BackgroundTaskStatus::Pending
    );
    // The cleanup handler waits its presigned-URL grace from `created_at`; backdate the row
    // so the cleanup runs immediately in the dispatch below.
    task_support::backdate_created_at(&consumer_state, cleanup_task.id(), ChronoDuration::hours(2))
        .await;

    let stats = task::dispatch_due(&consumer_state)
        .await
        .expect("cleanup task dispatch should succeed");
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.succeeded, 1);
    assert!(
        !tokio::fs::try_exists(&provider_temp_path)
            .await
            .expect("provider temp path existence should be readable after cleanup"),
        "delayed cleanup should delete the late remote temp object"
    );
    let stored_task = task_support::find(&consumer_state, cleanup_task.id())
        .await
        .expect("task should exist");
    assert_eq!(
        task_support::drive_status(&stored_task),
        BackgroundTaskStatus::Succeeded
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_relay_stream_upload_e2e() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Relay Direct Policy",
        "relay-direct-base",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::RelayStream),
            ..Default::default()
        },
        1024,
    )
    .await;

    let user = common::create_test_account(
        &consumer_state,
        "remrelaydir",
        "remote-relay-direct@example.com",
        "pass1234",
    )
    .await
    .expect("consumer test user should be created");
    let folder = folder::create(&consumer_state, user.id, "remote-relay-direct", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let login = local::login(&consumer_state, "remrelaydir", "pass1234", None, None)
        .await
        .expect("consumer login should succeed");
    let login = common::expect_authenticated_login(login);
    common::seed_csrf_token(&login.access_token);

    let body = b"remote relay stream direct".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "relay-direct.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote relay direct upload should initialize");
    assert_eq!(init.mode, aster_drive_model::types::UploadTransport::Stream);

    let temp_roots = vec![
        consumer_state.config.server.temp_dir.clone(),
        consumer_state.config.server.upload_temp_dir.clone(),
    ];
    let temp_snapshot_before = snapshot_temp_roots(&temp_roots).unwrap();
    let app = create_test_app!(consumer_state.clone());

    let upload_id = init.upload_id.expect("stream upload id");
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/upload/{upload_id}/body"))
        .insert_header(("Cookie", common::access_cookie_header(&login.access_token)))
        .insert_header(common::csrf_header_for(&login.access_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(body.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let response_body: serde_json::Value = test::read_body_json(resp).await;
    let file_id = response_body["data"]["id"]
        .as_i64()
        .expect("upload response should contain file id");

    let temp_snapshot_after = snapshot_temp_roots(&temp_roots).unwrap();
    assert_eq!(
        temp_snapshot_after, temp_snapshot_before,
        "remote relay stream upload should not create local temp files or upload temp dirs"
    );

    let created_file = file_repo::find_by_id(consumer_state.writer_db(), file_id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");
    assert!(created_blob.hash.starts_with("remote-"));
    assert!(
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path")
            .starts_with("files/")
    );

    let provider_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path"),
    );
    let stored = tokio::fs::read(&provider_path)
        .await
        .expect("provider should receive direct relay upload");
    assert_eq!(stored, body);
    let provider_entries = std::fs::read_dir(
        provider_path
            .parent()
            .expect("remote provider object should have a parent"),
    )
    .unwrap()
    .filter_map(|entry| entry.ok())
    .filter_map(|entry| entry.file_name().into_string().ok())
    .collect::<Vec<_>>();
    assert!(
        provider_entries
            .iter()
            .all(|name| !name.starts_with(".aster-attempt-")),
        "nested remote atomic PUT must consume any follower-local staging file"
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_follows_bound_master_origin() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: "http://provider.example.com".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://localhost:3000".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        remote_capabilities_without_capacity_endpoint(),
    )
    .await;

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Browser CORS Policy",
        "browser-cors-base",
        &remote_target.target_key,
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "remote-browser-cors", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"presigned-browser-cors".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "presigned-browser.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");
    let presigned_request = init
        .presigned_request
        .expect("presigned mode should return presigned_request");
    let presigned_path = path_and_query_from_url(&presigned_request.url);

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok()),
        Some("GET, PUT, OPTIONS")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("content-type, range")
    );
    let vary = resp
        .headers()
        .get(actix_web::http::header::VARY)
        .and_then(|value| value.to_str().ok())
        .expect("preflight response should include Vary");
    assert!(vary.contains("Origin"));
    assert!(vary.contains("Access-Control-Request-Method"));
    assert!(vary.contains("Access-Control-Request-Headers"));

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://evil.example.com"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FORBIDDEN);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "DELETE"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FORBIDDEN);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type, x-extra"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FORBIDDEN);

    let req = test::TestRequest::put()
        .uri(&presigned_path)
        .insert_header(("Origin", "http://evil.example.com"))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body.clone())
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FORBIDDEN);

    let req = test::TestRequest::put()
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("ETag")
    );
    let vary = resp
        .headers()
        .get(actix_web::http::header::VARY)
        .and_then(|value| value.to_str().ok())
        .expect("actual PUT response should include Vary");
    assert!(vary.contains("Origin"));
    assert!(
        resp.headers().contains_key(actix_web::http::header::ETAG),
        "browser PUT should expose ETag header"
    );
}

#[actix_web::test]
async fn test_remote_presigned_download_browser_cors_allows_get() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://localhost:3000".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        RemoteStorageCapabilities::current(),
    )
    .await;

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Browser Download CORS Policy",
        "browser-download-cors-base",
        &remote_target.target_key,
        RemotePolicyTransferOptions {
            remote_download_strategy: Some(RemoteDownloadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(
        &consumer_state,
        user.id,
        "remote-browser-download-cors",
        None,
    )
    .await
    .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"presigned-download-browser-cors".to_vec();
    let upload_path = write_temp_upload_file(
        &consumer_state,
        &format!(
            "remote-presigned-browser-download-cors-{}.txt",
            uuid::Uuid::new_v4()
        ),
        &body,
    )
    .await;
    let upload_path_string = upload_path.to_string_lossy().into_owned();
    let created = file::store_from_temp(
        &consumer_state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(folder.id),
            "presigned-browser-download.txt",
            &upload_path_string,
            i64::try_from(body.len()).expect("body length should fit i64"),
        ),
    )
    .await
    .expect("remote file upload should succeed");
    aster_forge_utils::fs::cleanup_temp_file(&upload_path_string).await;

    let download_result = file::download(&consumer_state, created.id, user.id, None)
        .await
        .expect("remote presigned download should resolve");
    let presigned_path = match download_result {
        file::DownloadOutcome::DirectRedirect { url, .. } => path_and_query_from_url(&url),
        other => panic!("expected remote presigned download, got {other:?}"),
    };

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "GET"))
        .insert_header(("Access-Control-Request-Headers", "range"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok()),
        Some("GET, PUT, OPTIONS")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("content-type, range")
    );

    let req = test::TestRequest::get()
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    let exposed_headers = resp
        .headers()
        .get(actix_web::http::header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .and_then(|value| value.to_str().ok())
        .expect("actual GET response should expose download headers");
    assert!(exposed_headers.contains("Content-Disposition"));
    assert!(exposed_headers.contains("Content-Length"));
    assert!(exposed_headers.contains("Content-Range"));
    assert!(exposed_headers.contains("Content-Type"));
    assert!(exposed_headers.contains("Accept-Ranges"));
    let vary = resp
        .headers()
        .get(actix_web::http::header::VARY)
        .and_then(|value| value.to_str().ok())
        .expect("actual GET response should include Vary");
    assert!(vary.contains("Origin"));
    let downloaded = test::read_body(resp).await;
    assert_eq!(downloaded.as_ref(), body);

    provider_server.stop().await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_internal_storage_get_honors_range_header() {
    let provider_state = common::setup().await;
    let access_key = "range-header-access-key";
    let secret_key = "range-header-secret-key";
    let object_key = "range-header.bin";
    let body = b"0123456789abcdef";

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "range-header-binding".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let target =
        create_managed_local_ingress_for_binding(&provider_state, access_key, access_key).await;
    let binding = master_binding_repo::find_by_access_key(provider_state.writer_db(), access_key)
        .await
        .expect("provider binding lookup should succeed")
        .expect("provider binding should exist");
    let storage_path = managed_ingress_object_path(
        &provider_state,
        access_key,
        &binding.storage_namespace,
        "",
        object_key,
    );
    tokio::fs::create_dir_all(
        storage_path
            .parent()
            .expect("provider object path should have parent"),
    )
    .await
    .expect("provider object parent should be created");
    tokio::fs::write(&storage_path, body)
        .await
        .expect("provider object should be written");

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let path = format!(
        "/api/v1/internal/storage/objects/{object_key}?target_key={}",
        urlencoding::encode(&target.target_key)
    );
    let timestamp = Utc::now().timestamp();
    let nonce = "range-header-test";
    let signature = sign_internal_request(secret_key, "GET", &path, timestamp, nonce, None);
    let req = test::TestRequest::get()
        .uri(&path)
        .insert_header((actix_web::http::header::RANGE, "bytes=4-8"))
        .insert_header(("x-aster-access-key", access_key))
        .insert_header(("x-aster-timestamp", timestamp.to_string()))
        .insert_header(("x-aster-nonce", nonce))
        .insert_header(("x-aster-signature", signature))
        .insert_header(("x-aster-content-sha256", empty_body_sha256()))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 4-8/16")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("5")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    let downloaded = test::read_body(resp).await;
    assert_eq!(downloaded.as_ref(), b"45678");
}

#[actix_web::test]
async fn test_remote_relay_stream_chunked_upload_e2e() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Relay Chunked Policy",
        "relay-chunked-base",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::RelayStream),
            ..Default::default()
        },
        4,
    )
    .await;

    let user = common::create_test_account(
        &consumer_state,
        "remrelaych",
        "remote-relay-chunked@example.com",
        "pass1234",
    )
    .await
    .expect("consumer test user should be created");
    let login = local::login(&consumer_state, "remrelaych", "pass1234", None, None)
        .await
        .expect("consumer test user should log in");
    let login = common::expect_authenticated_login(login);
    common::seed_csrf_token(&login.access_token);
    let folder = folder::create(&consumer_state, user.id, "remote-relay-chunked", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"remote-relay-chunked-upload".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "relay-chunked.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote relay chunked upload should initialize");
    assert_eq!(
        init.mode,
        aster_drive_model::types::UploadTransport::Chunked
    );
    assert_eq!(init.chunk_size, Some(4));

    let app = create_test_app!(consumer_state.clone());
    let upload_id = init
        .upload_id
        .clone()
        .expect("chunked mode should return upload id");
    let session = upload_session_repo::find_by_id(consumer_state.writer_db(), &upload_id)
        .await
        .expect("upload session should exist");
    let remote_multipart_id = session
        .object_multipart_id
        .clone()
        .expect("remote relay multipart upload id should be stored");
    let chunk_size = usize::try_from(
        init.chunk_size
            .expect("chunked mode should return chunk size"),
    )
    .expect("chunk size should fit usize");
    let total_chunks = usize::try_from(
        init.total_chunks
            .expect("chunked mode should return total_chunks"),
    )
    .expect("total chunks should fit usize");

    let temp_dir = aster_drive::services::files::upload::temp_layout::session_dir(
        &consumer_state.config.server.upload_temp_dir,
        &upload_id,
    );
    let assembled_path = aster_drive::services::files::upload::temp_layout::assembled_path(
        &consumer_state.config.server.upload_temp_dir,
        &upload_id,
    );
    assert!(
        !tokio::fs::try_exists(&temp_dir)
            .await
            .expect("temp dir existence should be readable"),
        "remote relay multipart should not create local upload temp dir"
    );
    assert!(
        upload_session_part_repo::list_by_upload(consumer_state.writer_db(), &upload_id)
            .await
            .expect("multipart parts should be queryable")
            .is_empty()
    );

    let oversized_init = upload::init_upload(
        &consumer_state,
        user.id,
        "relay-chunked-oversized.bin",
        5,
        Some(folder.id),
        None,
    )
    .await
    .expect("remote relay oversized upload should initialize");
    let oversized_upload_id = oversized_init
        .upload_id
        .expect("chunked mode should return upload id");
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/upload/{oversized_upload_id}/0"))
        .insert_header(("Cookie", common::access_cookie_header(&login.access_token)))
        .insert_header(common::csrf_header_for(&login.access_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(b"12345".to_vec())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PAYLOAD_TOO_LARGE
    );
    let error_body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(error_body["code"], "upload.chunk_too_large");
    assert_eq!(error_body["error"]["retryable"], false);
    assert!(error_body["error"].get("internal_code").is_none());
    assert!(error_body["error"].get("subcode").is_none());
    assert!(
        upload_session_part_repo::list_by_upload(consumer_state.writer_db(), &oversized_upload_id)
            .await
            .expect("multipart parts should be queryable")
            .is_empty(),
        "oversized remote relay chunk must release the claimed part row"
    );
    let lookup_error =
        upload_session_repo::find_by_id(consumer_state.writer_db(), &oversized_upload_id)
            .await
            .expect_err("oversized remote relay chunk must remove its upload session");
    assert!(
        matches!(
            lookup_error,
            aster_drive::errors::AsterError::UploadSessionNotFound(_)
        ),
        "oversized remote relay chunk returned the wrong lookup error: {lookup_error:?}"
    );
    assert!(
        upload::list_recoverable_sessions(&consumer_state, user.id, None)
            .await
            .expect("recoverable remote relay sessions should be queryable")
            .iter()
            .all(|session| session.upload_id != oversized_upload_id),
        "oversized remote relay chunk must not remain recoverable"
    );

    let first_chunk_end = std::cmp::min(chunk_size, body.len());
    let first_chunk = body[..first_chunk_end].to_vec();
    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/upload/{upload_id}/0"))
        .insert_header(("Cookie", common::access_cookie_header(&login.access_token)))
        .insert_header(common::csrf_header_for(&login.access_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(first_chunk.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let first: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(first["data"]["received_count"], 1);

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/files/upload/{upload_id}/0"))
        .insert_header(("Cookie", common::access_cookie_header(&login.access_token)))
        .insert_header(common::csrf_header_for(&login.access_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload(first_chunk.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let duplicate: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(duplicate["data"]["received_count"], 1);

    let progress = upload::get_progress(&consumer_state, &upload_id, user.id)
        .await
        .expect("remote relay upload progress should be queryable");
    assert_eq!(progress.chunks_on_disk, vec![0]);

    let parts = upload_session_part_repo::list_by_upload(consumer_state.writer_db(), &upload_id)
        .await
        .expect("remote relay multipart parts should be queryable");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].part_number, 1);
    assert_eq!(parts[0].size, i64::try_from(first_chunk.len()).unwrap());

    for chunk_number in 1..total_chunks {
        let start = chunk_number * chunk_size;
        let end = std::cmp::min(start + chunk_size, body.len());
        let req = test::TestRequest::put()
            .uri(&format!(
                "/api/v1/files/upload/{upload_id}/{}",
                i32::try_from(chunk_number).expect("chunk number should fit i32")
            ))
            .insert_header(("Cookie", common::access_cookie_header(&login.access_token)))
            .insert_header(common::csrf_header_for(&login.access_token))
            .insert_header(("Content-Type", "application/octet-stream"))
            .set_payload(body[start..end].to_vec())
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    let progress = upload::get_progress(&consumer_state, &upload_id, user.id)
        .await
        .expect("completed remote relay upload progress should be queryable");
    assert_eq!(
        progress.chunks_on_disk,
        (0..i32::try_from(total_chunks).expect("chunk count should fit i32")).collect::<Vec<_>>()
    );

    let created = upload::complete_upload(&consumer_state, &upload_id, user.id, None)
        .await
        .expect("remote relay multipart upload should complete");
    let created_file = file_repo::find_by_id(consumer_state.writer_db(), created.id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");
    assert_eq!(
        created_blob.storage_path,
        Some(format!("files/{upload_id}"))
    );

    let stored_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path"),
    );
    let stored = tokio::fs::read(&stored_path)
        .await
        .expect("provider should receive remote relay multipart upload");
    assert_eq!(stored, body);

    assert!(
        !tokio::fs::try_exists(&temp_dir)
            .await
            .expect("temp dir existence should be readable"),
        "remote relay multipart should never create local chunk temp dir"
    );
    assert!(
        !tokio::fs::try_exists(&assembled_path)
            .await
            .expect("assembled path existence should be readable"),
        "remote relay multipart should never create local assembled temp file"
    );

    let first_part_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        &format!("uploads/{remote_multipart_id}/parts/1"),
    );
    assert!(
        !tokio::fs::try_exists(&first_part_path)
            .await
            .expect("part path existence should be readable"),
        "remote relay multipart compose should cleanup follower temp parts"
    );

    provider_server.stop().await;
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_accepts_master_url_with_path_and_port() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: "http://provider.example.com".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://localhost:3000/admin/settings/site".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        remote_capabilities_without_capacity_endpoint(),
    )
    .await;

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Browser Origin Path Policy",
        "browser-origin-path-base",
        &remote_target.target_key,
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "remote-browser-origin-path", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "presigned-origin-path.bin",
        32,
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");
    let presigned_path = path_and_query_from_url(
        &init
            .presigned_request
            .expect("presigned mode should return presigned_request")
            .url,
    );

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_rejects_disabled_binding() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: "http://provider.example.com".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let binding = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://localhost:3000".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created")
    .0;
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    let remote_target = create_managed_local_ingress_for_binding(
        &provider_state,
        &binding.access_key,
        &binding.access_key,
    )
    .await;
    seed_remote_capabilities(
        &consumer_state,
        consumer_node.id,
        remote_capabilities_without_capacity_endpoint(),
    )
    .await;

    let remote_policy = insert_remote_policy_fixture_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Disabled Binding Policy",
        "browser-disabled-binding-base",
        &remote_target.target_key,
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        1024,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(
        &consumer_state,
        user.id,
        "remote-browser-disabled-binding",
        None,
    )
    .await
    .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "presigned-disabled-binding.bin",
        32,
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned upload should initialize");
    let presigned_path = path_and_query_from_url(
        &init
            .presigned_request
            .expect("presigned mode should return presigned_request")
            .url,
    );

    let follower_state = provider_state.follower_view();
    master_binding::sync_from_primary(
        &follower_state,
        &binding.access_key,
        master_binding::SyncMasterBindingInput {
            name: binding.name.clone(),
            is_enabled: false,
            resolved_transport: ResolvedRemoteTransport::Direct,
            desired_revision: binding.desired_revision + 1,
        },
    )
    .await
    .expect("binding should be disabled");

    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), provider_state)
            .app_data(web::Data::new(provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_passthrough_without_origin_header() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-no-origin-space",
        "http://localhost:3000",
    )
    .await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let body = b"presigned-no-origin".to_vec();
    let req = test::TestRequest::put()
        .uri(&fixture.presigned_path)
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((
            actix_web::http::header::CONTENT_LENGTH,
            body.len().to_string(),
        ))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    assert!(
        !resp
            .headers()
            .contains_key(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "requests without Origin should bypass browser CORS decoration"
    );
    assert!(
        !resp
            .headers()
            .contains_key(actix_web::http::header::ACCESS_CONTROL_EXPOSE_HEADERS),
        "non-browser requests should not receive expose-headers decoration"
    );
    assert!(
        resp.headers().contains_key(actix_web::http::header::ETAG),
        "plain presigned PUT should still return ETag"
    );
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_missing_access_key_passthroughs_to_auth_error() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-missing-access-key-space",
        "http://localhost:3000",
    )
    .await;
    let presigned_path =
        rewrite_path_query_param(&fixture.presigned_path, "drive-access_key", None);
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::put()
        .uri(&presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "4"))
        .set_payload(b"test".as_slice())
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    assert!(
        !resp
            .headers()
            .contains_key(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "middleware should leave missing access_key requests to auth layer"
    );
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.token_invalid");
    assert_eq!(body["msg"], "missing query parameter 'drive-access_key'");
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_invalid_origin_header_returns_bad_request() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-invalid-origin-space",
        "http://localhost:3000",
    )
    .await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&fixture.presigned_path)
        .insert_header(("Origin", "http://localhost:3000/admin"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let err = test::try_call_service(&follower_app, req)
        .await
        .expect_err("invalid Origin header should be rejected before routing");
    let resp = err.error_response();

    assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    assert!(
        !resp
            .headers()
            .contains_key(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "invalid Origin should fail before emitting CORS allow headers"
    );
    let body = actix_web::body::to_bytes(resp.into_body())
        .await
        .expect("bad request body should be readable");
    let body: serde_json::Value =
        serde_json::from_slice(&body).expect("bad request body should be valid json");
    assert_eq!(body["code"], "validation.request_origin_invalid");
    assert_eq!(
        body["msg"],
        "CORS origin must not include a path: 'http://localhost:3000/admin'"
    );
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_invalid_preflight_header_name_returns_bad_request()
 {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-invalid-header-name-space",
        "http://localhost:3000",
    )
    .await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&fixture.presigned_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type, @bad"))
        .to_request();
    let err = test::try_call_service(&follower_app, req)
        .await
        .expect_err("invalid preflight header name should be rejected");
    let resp = err.error_response();

    assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    let body = actix_web::body::to_bytes(resp.into_body())
        .await
        .expect("bad request body should be readable");
    let body: serde_json::Value =
        serde_json::from_slice(&body).expect("bad request body should be valid json");
    assert_eq!(body["code"], "validation.request_header_value_invalid");
    assert_eq!(body["msg"], "invalid Access-Control-Request-Headers");
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_keeps_headers_on_expired_signature() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-expired-signature-space",
        "http://localhost:3000",
    )
    .await;
    let expired_path =
        rewrite_path_query_param(&fixture.presigned_path, "aster_expires", Some("1"));
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::put()
        .uri(&expired_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "4"))
        .set_payload(b"test".as_slice())
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("ETag")
    );
    let vary = resp
        .headers()
        .get(actix_web::http::header::VARY)
        .and_then(|value| value.to_str().ok())
        .expect("expired presigned response should include Vary");
    assert!(vary.contains("Origin"));
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.token_invalid");
    assert_eq!(body["msg"], "remote presigned URL has expired");
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_keeps_headers_on_signature_mismatch() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-signature-mismatch-space",
        "http://localhost:3000",
    )
    .await;
    let bad_signature_path =
        rewrite_path_query_param(&fixture.presigned_path, "aster_signature", Some("deadbeef"));
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::put()
        .uri(&bad_signature_path)
        .insert_header(("Origin", "http://localhost:3000"))
        .insert_header((
            actix_web::http::header::CONTENT_TYPE,
            "application/octet-stream",
        ))
        .insert_header((actix_web::http::header::CONTENT_LENGTH, "4"))
        .set_payload(b"test".as_slice())
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:3000")
    );
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("ETag")
    );
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.credentials_failed");
    assert_eq!(body["msg"], "remote presigned signature mismatch");
}

#[actix_web::test]
async fn test_remote_presigned_upload_browser_cors_accepts_master_url_with_default_https_port() {
    let fixture = setup_browser_presigned_cors_fixture(
        "provider-browser-default-port-space",
        " HTTPS://LOCALHOST:443/admin/settings/site ",
    )
    .await;
    let follower_app = test::init_service(
        wrap_test_request_defaults!(App::new(), fixture.provider_state)
            .app_data(web::Data::new(fixture.provider_state.follower_view()))
            .service(
                web::scope("/api/v1").service(aster_drive::api::routes::internal_storage::routes()),
            ),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri(&fixture.presigned_path)
        .insert_header(("Origin", "https://localhost"))
        .insert_header(("Access-Control-Request-Method", "PUT"))
        .insert_header(("Access-Control-Request-Headers", "content-type"))
        .to_request();
    let resp = test::call_service(&follower_app, req).await;

    assert_eq!(resp.status(), actix_web::http::StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers()
            .get(actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("https://localhost")
    );
}

#[actix_web::test]
async fn test_remote_presigned_multipart_upload_composes_on_provider_without_assembled_temp() {
    let provider_state = common::setup().await;
    let consumer_state = common::setup().await;
    let provider_server = spawn_internal_storage_server(provider_state.follower_view()).await;

    let consumer_node = remote_node::create(
        &consumer_state,
        remote_node::CreateRemoteNodeInput {
            name: "provider-target".to_string(),
            base_url: provider_server.base_url.clone(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        },
    )
    .await
    .expect("consumer remote node should be created");
    let consumer_node_model =
        managed_follower_repo::find_by_id(consumer_state.writer_db(), consumer_node.id)
            .await
            .expect("consumer remote node should be queryable");

    let (provider_binding, _) = master_binding::upsert_from_enrollment(
        provider_state.writer_db(),
        master_binding::UpsertMasterBindingInput {
            name: "consumer-access".to_string(),
            master_url: "http://master.example.com".to_string(),
            access_key: consumer_node_model.access_key.clone(),
            secret_key: consumer_node_model.secret_key.clone(),
            is_enabled: true,
        },
    )
    .await
    .expect("provider master binding should be created");
    provider_state
        .driver_registry
        .reload_master_bindings(provider_state.writer_db())
        .await
        .expect("provider binding registry should reload");
    create_managed_local_ingress_for_binding(
        &provider_state,
        &consumer_node_model.access_key,
        &consumer_node_model.access_key,
    )
    .await;

    wait_for_remote_probe(&consumer_state, consumer_node.id).await;

    let remote_policy = create_remote_policy_with_options(
        &consumer_state,
        consumer_node.id,
        "Remote Presigned Multipart Policy",
        "presigned-multipart-base",
        RemotePolicyTransferOptions {
            remote_upload_strategy: Some(RemoteUploadStrategy::Presigned),
            ..Default::default()
        },
        4,
    )
    .await;

    let app = create_test_app!(consumer_state.clone());
    let _ = register_and_login!(app);
    let user = user_repo::find_by_username(consumer_state.writer_db(), consumer_state.account_store(), "testuser")
        .await
        .expect("test user lookup should succeed")
        .expect("test user should exist");
    let folder = folder::create(&consumer_state, user.id, "remote-presigned-multipart", None)
        .await
        .expect("remote folder should be created");
    common::bind_policy_to_folder(&consumer_state, folder.id, remote_policy.id).await;

    let body = b"multipart-remote-upload".to_vec();
    let init = upload::init_upload(
        &consumer_state,
        user.id,
        "multipart.bin",
        i64::try_from(body.len()).expect("body length should fit i64"),
        Some(folder.id),
        None,
    )
    .await
    .expect("remote presigned multipart upload should initialize");
    assert_eq!(
        init.mode,
        aster_drive_model::types::UploadTransport::PresignedMultipart
    );

    let upload_id = init
        .upload_id
        .clone()
        .expect("presigned multipart mode should return upload id");
    let session = upload_session_repo::find_by_id(consumer_state.writer_db(), &upload_id)
        .await
        .expect("upload session should exist");
    let remote_multipart_id = session
        .object_multipart_id
        .clone()
        .expect("remote multipart upload id should be stored");
    let chunk_size = usize::try_from(
        init.chunk_size
            .expect("presigned multipart mode should return chunk size"),
    )
    .expect("chunk size should fit usize");
    let total_chunks = usize::try_from(
        init.total_chunks
            .expect("presigned multipart mode should return total_chunks"),
    )
    .expect("total_chunks should fit usize");

    let requested_parts =
        (1..=i32::try_from(total_chunks).expect("chunk count should fit i32")).collect::<Vec<_>>();
    let urls = upload::presign_parts(&consumer_state, &upload_id, user.id, requested_parts)
        .await
        .expect("presign multipart part URLs should succeed");

    let mut completed_parts = Vec::with_capacity(total_chunks);
    for part_number in 1..=total_chunks {
        let start = (part_number - 1) * chunk_size;
        let end = std::cmp::min(start + chunk_size, body.len());
        let part_body = body[start..end].to_vec();
        let url = urls
            .get(&i32::try_from(part_number).expect("part number should fit i32"))
            .expect("part URL should exist");
        assert!(
            url.authorization.is_none(),
            "remote fixture uses signed URLs"
        );
        let request = aster_drive_storage::PresignedUploadRequest::from_header_pairs(
            url.url.clone(),
            url.headers.clone(),
        );
        let response = put_presigned_bytes(&request, part_body).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .expect("multipart part upload should return ETag")
            .trim_matches('"')
            .to_string();
        completed_parts.push((
            i32::try_from(part_number).expect("part number should fit i32"),
            etag,
        ));
    }

    let progress = upload::get_progress(&consumer_state, &upload_id, user.id)
        .await
        .expect("multipart upload progress should be queryable");
    assert_eq!(
        progress.chunks_on_disk,
        (1..=i32::try_from(total_chunks).expect("chunk count should fit i32")).collect::<Vec<_>>()
    );

    let temp_dir = aster_drive::services::files::upload::temp_layout::session_dir(
        &consumer_state.config.server.upload_temp_dir,
        &upload_id,
    );
    let assembled_path = aster_drive::services::files::upload::temp_layout::assembled_path(
        &consumer_state.config.server.upload_temp_dir,
        &upload_id,
    );
    assert!(
        !tokio::fs::try_exists(&temp_dir)
            .await
            .expect("temp dir existence should be readable"),
        "remote presigned multipart upload should not create local chunk temp dir"
    );
    assert!(
        !tokio::fs::try_exists(&assembled_path)
            .await
            .expect("assembled path existence should be readable"),
        "remote presigned multipart upload should not create local assembled temp file"
    );

    let created =
        upload::complete_upload(&consumer_state, &upload_id, user.id, Some(completed_parts))
            .await
            .expect("remote presigned multipart upload should complete");
    let created_file = file_repo::find_by_id(consumer_state.writer_db(), created.id)
        .await
        .expect("uploaded file should be queryable");
    let created_blob = file_repo::find_blob_by_id(consumer_state.writer_db(), created_file.blob_id)
        .await
        .expect("uploaded blob should be queryable");
    assert!(
        created_blob.hash.starts_with("remote-"),
        "remote presigned multipart uploads should keep remote opaque blob identity"
    );

    let stored_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        created_blob
            .storage_path_for_connector()
            .expect("stored blob path"),
    );
    let stored = tokio::fs::read(&stored_path)
        .await
        .expect("provider should receive composed multipart upload");
    assert_eq!(stored, body);

    let first_part_path = managed_ingress_object_path(
        &provider_state,
        &consumer_node_model.access_key,
        &provider_binding.storage_namespace,
        &common::remote_policy_config(&remote_policy).base_path,
        &format!("uploads/{remote_multipart_id}/parts/1"),
    );
    assert!(
        !tokio::fs::try_exists(&first_part_path)
            .await
            .expect("part path existence should be readable"),
        "remote multipart compose should cleanup follower temp parts"
    );

    provider_server.stop().await;
}

/// Administrator target CRUD records the canonical action/entity names and connector snapshots.
#[actix_web::test]
async fn admin_remote_target_routes_record_create_update_delete_audit_snapshots() {
    let (_provider_state, provider_server, consumer_state, node, _namespace, shutdown, worker) =
        setup_reverse_tunnel_ingress_profile_target(RemoteNodeTransportMode::ReverseTunnel).await;
    let app = create_test_app!(consumer_state.clone());
    let (token, _) = register_and_login!(app);
    let root = format!("/api/v1/admin/remote-nodes/{}/storage-targets", node.id);
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&root)
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(remote_local_target("Audited target", "audit-route-target"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 201);
    let body: serde_json::Value = test::read_body_json(response).await;
    let target_key = body["data"]["target_key"].as_str().unwrap().to_string();
    let uri = format!("{root}/{target_key}");
    let response = test::call_service(
        &app,
        test::TestRequest::patch()
            .uri(&uri)
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(RemoteUpdateStorageTargetRequest {
                name: Some("Renamed audited target".into()),
                connection: None,
            })
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let response = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&uri)
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    aster_drive::services::ops::audit::flush(&consumer_state)
        .await
        .unwrap();
    for action in [
        aster_drive_model::types::AuditAction::AdminCreateRemoteStorageTarget,
        aster_drive_model::types::AuditAction::AdminUpdateRemoteStorageTarget,
        aster_drive_model::types::AuditAction::AdminDeleteRemoteStorageTarget,
    ] {
        use aster_drive_model::entities::audit_log;
        let rows = audit_log::Entity::find()
            .filter(audit_log::Column::Action.eq(action))
            .all(consumer_state.writer_db())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let entry = &rows[0];
        assert_eq!(entry.entity_type, "remote_storage_target");
        assert_eq!(entry.entity_id, Some(node.id));
        assert_eq!(entry.entity_name.as_deref(), Some(target_key.as_str()));
        let details = audit_details(entry);
        assert_eq!(details["target_key"], target_key);
        if action != aster_drive_model::types::AuditAction::AdminDeleteRemoteStorageTarget {
            assert_eq!(details["driver_type"], "asterdrive.storage.local");
        }
    }
    stop_test_reverse_tunnel_worker(shutdown, worker).await;
    provider_server.stop().await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_reverse_tunnel_completion_rejects_tampering_before_dispatch() {
    let state = common::setup().await;
    let server = spawn_reverse_tunnel_primary_server(state.clone()).await;
    let node = remote_node::create(
        &state,
        remote_node::CreateRemoteNodeInput {
            name: "tamper-completion".into(),
            base_url: String::new(),
            transport_mode: RemoteNodeTransportMode::ReverseTunnel,
            is_enabled: true,
        },
    )
    .await
    .unwrap();
    let node = managed_follower_repo::find_by_id(state.writer_db(), node.id)
        .await
        .unwrap();
    let honest = serde_json::to_vec(
        &serde_json::json!({"request_id":"not-pending","status":200,"headers":[],"body":[65]}),
    )
    .unwrap();
    let tampered = serde_json::to_vec(
        &serde_json::json!({"request_id":"not-pending","status":200,"headers":[],"body":[66]}),
    )
    .unwrap();
    assert_eq!(honest.len(), tampered.len());
    let timestamp = Utc::now().timestamp();
    let nonce = uuid::Uuid::new_v4().to_string();
    let digest = body_sha256_hex(&honest);
    let signature = aster_drive::storage::remote_protocol::sign_internal_request(
        &node.secret_key,
        "POST",
        REMOTE_TUNNEL_COMPLETE_PATH,
        timestamp,
        &nonce,
        Some(honest.len() as u64),
        &digest,
    );
    let mut headers =
        internal_auth_headers(&node.access_key, &timestamp.to_string(), &nonce, &signature);
    headers.insert(
        "x-aster-content-sha256",
        reqwest::header::HeaderValue::from_str(&digest).unwrap(),
    );
    let response = aster_forge_http::HttpClient::builder()
        .build()
        .unwrap()
        .post(format!(
            "{}{}",
            server.base_url, REMOTE_TUNNEL_COMPLETE_PATH
        ))
        .headers(headers)
        .header("content-type", "application/json")
        .body(tampered)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(body["msg"].as_str().unwrap().contains("signed digest"));
    assert!(
        managed_follower_repo::find_by_id(state.writer_db(), node.id)
            .await
            .unwrap()
            .tunnel_last_handshake_at
            .is_none()
    );
    server.stop().await;
}
