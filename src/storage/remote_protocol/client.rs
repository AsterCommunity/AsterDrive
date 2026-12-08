use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;
use percent_encoding::{AsciiSet, CONTROLS, percent_encode};
use reqwest::Method;
use tokio::io::AsyncRead;

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::Result;
use aster_drive_model::types::LocaleTag;
use aster_drive_storage::StorageCapacityInfo;
use aster_drive_storage::StorageErrorKind;
use aster_drive_storage::traits::driver::{BlobMetadata, DirectDownloadOptions};
use aster_drive_storage::{StoragePathVisitControl, StoragePathVisitor};
use async_trait::async_trait;

use super::errors::remote_api_error_kind;
use super::models::{
    ApiEnvelope, RemoteBindingSyncRequest, RemoteCreateStorageTargetRequest,
    RemoteStorageCapabilities, RemoteStorageCapacityResponse, RemoteStorageComposeRequest,
    RemoteStorageComposeResponse, RemoteStorageListResponse, RemoteStorageObjectMetadata,
    RemoteStorageTargetConnectorCatalog, RemoteStorageTargetInfo, RemoteUpdateStorageTargetRequest,
};
use super::transport::{
    DirectHttpTransport, RemoteRequestBody, RemoteTransport, RemoteTransportRequest,
    RemoteTransportResponse, ReverseTunnelTransport, build_remote_status_error, ensure_success,
    ensure_success_response, ensure_success_with_body_limit, ensure_success_without_body,
    response_stream,
};
use super::tunnel::server::RemoteTunnelBroker;
use super::{
    INTERNAL_STORAGE_BASE_PATH, PRESIGNED_RESPONSE_CACHE_CONTROL_QUERY,
    PRESIGNED_RESPONSE_CONTENT_DISPOSITION_QUERY, PRESIGNED_RESPONSE_CONTENT_TYPE_QUERY,
    REMOTE_CONTROL_PLANE_BODY_LIMIT, REMOTE_LIST_PAGE_BODY_LIMIT,
    REMOTE_POLICY_MAX_FILE_SIZE_QUERY, REMOTE_STORAGE_TARGET_KEY_QUERY,
};

const STORAGE_KEY_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'?')
    .add(b'[')
    .add(b']')
    .add(b'{')
    .add(b'}');
const STORAGE_TARGET_KEY_ENCODE_SET: &AsciiSet = &STORAGE_KEY_ENCODE_SET.add(b'/');
const REMOTE_LIST_PAGE_SIZE_QUERY_VALUE: &str = "1000";

/// 远端节点内部存储协议客户端。底层传输（直连 HTTP 或反向隧道）由构造入口
/// 决定；全部请求自动签名与计量，对象面请求需经 [`Self::with_policy_context`]
/// 绑定策略归属的 target key。
#[derive(Clone)]
pub struct RemoteStorageClient {
    transport: Arc<dyn RemoteTransport>,
    storage_target_key: Option<String>,
    policy_max_file_size: i64,
    metrics: aster_drive_metrics::SharedMetricsRecorder,
    transport_kind: aster_drive_metrics::RemoteTransport,
}

impl RemoteStorageClient {
    /// 创建直连 HTTP 传输客户端：`base_url` 为远端节点地址，`access_key` /
    /// `secret_key` 为远端节点签发的内部凭据。
    pub fn new(
        base_url: &str,
        access_key: &str,
        secret_key: &str,
        clock: aster_forge_db::clock::Clock,
    ) -> Result<Self> {
        Ok(Self {
            transport: Arc::new(DirectHttpTransport::new(
                base_url, access_key, secret_key, clock,
            )?),
            storage_target_key: None,
            policy_max_file_size: 0,
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            transport_kind: aster_drive_metrics::RemoteTransport::Direct,
        })
    }

    pub(crate) fn new_reverse_tunnel(
        remote_node: &aster_drive_model::entities::managed_follower::Model,
        broker: std::sync::Arc<dyn RemoteTunnelBroker>,
    ) -> Result<Self> {
        Ok(Self {
            transport: Arc::new(ReverseTunnelTransport::new(remote_node, broker)),
            storage_target_key: None,
            policy_max_file_size: 0,
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            transport_kind: aster_drive_metrics::RemoteTransport::Reverse,
        })
    }

    pub(crate) fn with_metrics(
        mut self,
        metrics: aster_drive_metrics::SharedMetricsRecorder,
    ) -> Self {
        self.metrics = metrics;
        self
    }

    /// 派生绑定到存储 target 的对象面客户端：后续对象请求自动携带
    /// `target_key` 与策略侧 `max_file_size`（字节，负值按 0 处理）。控制面
    /// 调用应继续使用未绑定 target 的基础客户端。
    pub fn with_policy_context(&self, target_key: &str, max_file_size: i64) -> Self {
        Self {
            transport: self.transport.clone(),
            metrics: self.metrics.clone(),
            transport_kind: self.transport_kind,
            // The base client is used for control-plane calls. Object-plane
            // requests must carry this explicit policy-owned target key.
            storage_target_key: Some(target_key.trim().to_string()),
            policy_max_file_size: max_file_size.max(0),
        }
    }

    /// 拉取远端节点内部存储协议能力快照，并校验其声明的协议版本区间与本地
    /// 兼容（不重叠即报协议错误）。
    pub async fn probe_capabilities(&self) -> Result<RemoteStorageCapabilities> {
        let path = format!("{INTERNAL_STORAGE_BASE_PATH}/capabilities");
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "probe remote storage capabilities",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<RemoteStorageCapabilities> = serde_json::from_slice(&body)
            .map_err(|e| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage capabilities response: {e}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!("remote storage capabilities failed: {}", envelope.message()),
            ));
        }
        let capabilities = envelope.into_data().ok_or_else(|| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                "remote storage capabilities response missing data",
            )
        })?;
        capabilities.validate_protocol("remote storage capabilities probe")?;
        Ok(capabilities)
    }

    /// 整段上传对象，签名覆盖完整 body digest，follower 收完即完成对账。
    pub async fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()> {
        let mut path = self.object_path(key);
        self.append_policy_max_file_size(&mut path);
        let response = self
            .send_signed(
                Method::PUT,
                path,
                None,
                RemoteRequestBody::Bytes(Bytes::copy_from_slice(data)),
                true,
            )
            .await?;
        ensure_success_without_body(response, "put remote storage object").await
    }

    /// 流式上传对象。`content_sha256`：发送方已知 digest 时传入（先承诺签名，
    /// follower 收完对账）；`None` 时签占位，返回 follower 签名回传的 body
    /// digest（`Some`），由调用方与本地 tee digest 比对闭环内容完整性。
    pub async fn put_reader(
        &self,
        key: &str,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
        size: u64,
        content_sha256: Option<&str>,
    ) -> Result<Option<String>> {
        let mut path = self.object_path(key);
        self.append_policy_max_file_size(&mut path);
        let response = self
            .send_signed(
                Method::PUT,
                path,
                None,
                RemoteRequestBody::Reader {
                    reader,
                    size,
                    body_sha256: content_sha256.map(str::to_owned),
                },
                true,
            )
            .await?;
        let object_body_sha256 = response.object_body_sha256.clone();
        ensure_success_without_body(response, "stream put remote storage object").await?;
        Ok(object_body_sha256)
    }

    /// 读取完整对象内容到内存。
    pub async fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        let path = self.object_path(key);
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        ensure_success(response, "get remote storage object").await
    }

    /// 流式读取对象；`offset`/`length`（字节）为可选区间读参数，远端不支持
    /// 时由其按能力协商拒绝。
    pub async fn get_stream(
        &self,
        key: &str,
        offset: Option<u64>,
        length: Option<u64>,
    ) -> Result<Box<dyn AsyncRead + Unpin + Send>> {
        let mut path = self.object_path(key);
        let mut query = Vec::new();
        if let Some(offset) = offset {
            query.push(("offset", offset.to_string()));
        }
        if let Some(length) = length {
            query.push(("length", length.to_string()));
        }
        append_query_pairs(&mut path, query);

        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let response = ensure_success_response(response, "stream remote storage object").await?;
        Ok(response_stream(response))
    }

    /// 删除对象；key 不存在时的行为由远端底层 connector 的 delete 语义决定。
    pub async fn delete(&self, key: &str) -> Result<()> {
        let path = self.object_path(key);
        let response = self
            .send_signed(Method::DELETE, path, None, RemoteRequestBody::Empty, false)
            .await?;
        ensure_success_without_body(response, "delete remote storage object").await
    }

    /// HEAD 探测对象是否存在：`200` 返回 `true`，`404` 返回 `false`，其余
    /// 状态按传输错误处理。
    pub async fn exists(&self, key: &str) -> Result<bool> {
        let path = self.object_path(key);
        let response = self
            .send_signed(Method::HEAD, path, None, RemoteRequestBody::Empty, false)
            .await?;
        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => {
                let error =
                    build_remote_status_error(response, "head remote storage object", true).await;
                Err(error)
            }
        }
    }

    /// 读取对象元数据（大小与 content type）。
    pub async fn metadata(&self, key: &str) -> Result<BlobMetadata> {
        let path = self.object_metadata_path(key);
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "get remote storage metadata",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<RemoteStorageObjectMetadata> = serde_json::from_slice(&body)
            .map_err(|e| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage metadata response: {e}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!("remote storage metadata failed: {}", envelope.message()),
            ));
        }
        let metadata = envelope.into_data().ok_or_else(|| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                "remote storage metadata response missing data",
            )
        })?;
        Ok(BlobMetadata {
            size: metadata.size,
            content_type: metadata.content_type,
        })
    }

    /// 枚举 `prefix`（可选）下全部对象 key，内部自动翻页聚合为完整列表。
    pub async fn list_paths(&self, prefix: Option<&str>) -> Result<Vec<String>> {
        let mut items = Vec::new();
        let mut visitor = VecVisitor(&mut items);
        self.scan_paths(prefix, &mut visitor).await?;
        Ok(items)
    }

    /// 按游标分页扫描对象 key 并逐个交给 `visitor`；visitor 返回
    /// [`StoragePathVisitControl::Stop`] 时提前结束。游标不前进视为远端
    /// 配置错误。
    pub async fn scan_paths(
        &self,
        prefix: Option<&str>,
        visitor: &mut dyn StoragePathVisitor,
    ) -> Result<()> {
        let prefix = prefix.filter(|value| !value.is_empty());
        let mut cursor: Option<String> = None;

        loop {
            let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/objects");
            self.append_storage_target_key(&mut path);
            let cursor_text = cursor.clone();
            let mut query = vec![("limit", REMOTE_LIST_PAGE_SIZE_QUERY_VALUE)];
            if let Some(prefix) = prefix {
                query.push(("prefix", prefix));
            }
            if let Some(cursor) = cursor_text.as_deref() {
                query.push(("cursor", cursor));
            }
            append_query_pairs(&mut path, query);

            let response = self
                .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
                .await?;
            let body = ensure_success_with_body_limit(
                response,
                "list remote storage objects page",
                REMOTE_LIST_PAGE_BODY_LIMIT,
            )
            .await?;
            let envelope: ApiEnvelope<RemoteStorageListResponse> = serde_json::from_slice(&body)
                .map_err(|e| {
                    crate::errors::storage_driver_error(
                        StorageErrorKind::Misconfigured,
                        format!("decode remote storage list response: {e}"),
                    )
                })?;
            if *envelope.code() != ApiErrorCode::Success {
                return Err(crate::errors::storage_driver_error(
                    remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                    format!("remote storage list failed: {}", envelope.message()),
                ));
            }

            let page = envelope.into_data().unwrap_or_default();
            for item in page.items {
                if matches!(
                    visitor
                        .visit_path(item)
                        .await
                        .map_err(crate::errors::AsterError::from)?,
                    StoragePathVisitControl::Stop
                ) {
                    return Ok(());
                }
            }
            let Some(next_cursor) = page.next_cursor else {
                break;
            };
            if cursor
                .as_deref()
                .is_some_and(|current| next_cursor.as_str() <= current)
            {
                return Err(crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    "remote storage list cursor did not advance",
                ));
            }
            cursor = Some(next_cursor);
        }

        Ok(())
    }

    /// 查询远端存储容量信息（总量/可用/已用，字节）。
    pub async fn capacity_info(&self) -> Result<StorageCapacityInfo> {
        let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/capacity");
        self.append_storage_target_key(&mut path);
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "get remote storage capacity",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<RemoteStorageCapacityResponse> = serde_json::from_slice(&body)
            .map_err(|e| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage capacity response: {e}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!("remote storage capacity failed: {}", envelope.message()),
            ));
        }
        envelope
            .into_data()
            .map(|data| data.capacity)
            .ok_or_else(|| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    "remote storage capacity response missing data",
                )
            })
    }

    /// 向远端推送 binding 期望状态（启用状态、传输模式与期望 revision）。
    pub async fn sync_binding(&self, binding: &RemoteBindingSyncRequest) -> Result<()> {
        let path = format!("{INTERNAL_STORAGE_BASE_PATH}/binding");
        let body = serde_json::to_vec(binding).map_err(|e| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Unknown,
                format!("encode remote binding sync request: {e}"),
            )
        })?;
        let response = self
            .send_signed(
                Method::PUT,
                path,
                Some("application/json"),
                RemoteRequestBody::Bytes(Bytes::from(body)),
                false,
            )
            .await?;
        ensure_success_without_body(response, "sync remote binding state").await
    }

    /// 列出远端节点已配置的存储 target。
    pub async fn list_storage_targets(&self) -> Result<Vec<RemoteStorageTargetInfo>> {
        let path = format!("{INTERNAL_STORAGE_BASE_PATH}/targets");
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "list remote storage targets",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<Vec<RemoteStorageTargetInfo>> = serde_json::from_slice(&body)
            .map_err(|e| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage target list response: {e}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!("remote storage target list failed: {}", envelope.message()),
            ));
        }
        envelope.into_data().ok_or_else(|| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                "list remote storage targets response missing data",
            )
        })
    }

    /// 拉取远端节点支持的 connector 目录及其本地化描述，`locale` 指定语言。
    pub async fn list_storage_target_connector_catalog(
        &self,
        locale: &LocaleTag,
    ) -> Result<RemoteStorageTargetConnectorCatalog> {
        let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/target-connectors");
        append_query_pairs(&mut path, [("locale", locale.as_str())]);
        let response = self
            .send_signed(Method::GET, path, None, RemoteRequestBody::Empty, false)
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "list remote storage target connector catalog",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<RemoteStorageTargetConnectorCatalog> =
            serde_json::from_slice(&body).map_err(|error| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage target connector catalog: {error}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!(
                    "remote storage target connector catalog failed: {}",
                    envelope.message()
                ),
            ));
        }
        envelope.into_data().ok_or_else(|| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                "remote storage target connector catalog response missing data",
            )
        })
    }

    /// 在远端节点创建存储 target，返回远端视角的 target 信息。
    pub async fn create_storage_target(
        &self,
        target: &RemoteCreateStorageTargetRequest,
    ) -> Result<RemoteStorageTargetInfo> {
        let path = format!("{INTERNAL_STORAGE_BASE_PATH}/targets");
        let body = serde_json::to_vec(target).map_err(|e| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Unknown,
                format!("encode remote storage target create request: {e}"),
            )
        })?;
        let response = self
            .send_signed(
                Method::POST,
                path,
                Some("application/json"),
                RemoteRequestBody::Bytes(Bytes::from(body)),
                false,
            )
            .await?;
        parse_storage_target_response(response, "create remote storage target").await
    }

    /// 更新远端节点上的存储 target（`target_key` 定位），返回更新后的 target 信息。
    pub async fn update_storage_target(
        &self,
        target_key: &str,
        target: &RemoteUpdateStorageTargetRequest,
    ) -> Result<RemoteStorageTargetInfo> {
        let path = self.storage_target_path(target_key);
        let body = serde_json::to_vec(target).map_err(|e| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Unknown,
                format!("encode remote storage target update request: {e}"),
            )
        })?;
        let response = self
            .send_signed(
                Method::PATCH,
                path,
                Some("application/json"),
                RemoteRequestBody::Bytes(Bytes::from(body)),
                false,
            )
            .await?;
        parse_storage_target_response(response, "update remote storage target").await
    }

    /// 删除远端节点上的存储 target。
    pub async fn delete_storage_target(&self, target_key: &str) -> Result<()> {
        let path = self.storage_target_path(target_key);
        let response = self
            .send_signed(Method::DELETE, path, None, RemoteRequestBody::Empty, false)
            .await?;
        ensure_success_without_body(response, "delete remote storage target").await
    }

    /// 生成浏览器直传对象的 presigned PUT URL，`expires` 为有效时长。反向
    /// 隧道传输不支持 presigned URL，返回 `Unsupported`。
    pub fn presigned_put_url(&self, key: &str, expires: Duration) -> Result<String> {
        let mut path = self.object_path(key);
        self.append_policy_max_file_size(&mut path);
        self.transport.presigned_url(Method::PUT, &path, expires)
    }

    /// 生成浏览器直读对象的 presigned GET URL；`options` 中的响应覆盖项
    /// 转成 query 参数随 URL 下发。
    pub fn presigned_url(
        &self,
        key: &str,
        expires: Duration,
        options: DirectDownloadOptions,
    ) -> Result<String> {
        let mut path = self.object_path(key);
        let mut query = Vec::new();
        if let Some(cache_control) = options.response_cache_control {
            query.push((PRESIGNED_RESPONSE_CACHE_CONTROL_QUERY, cache_control));
        }
        if let Some(content_disposition) = options.response_content_disposition {
            query.push((
                PRESIGNED_RESPONSE_CONTENT_DISPOSITION_QUERY,
                content_disposition,
            ));
        }
        if let Some(content_type) = options.response_content_type {
            query.push((PRESIGNED_RESPONSE_CONTENT_TYPE_QUERY, content_type));
        }
        append_query_pairs(&mut path, query);
        self.transport.presigned_url(Method::GET, &path, expires)
    }

    /// 服务端合并多个分片对象为一个对象；`expected_size` 为调用方声明的
    /// 合并后总字节数（参与远端 ingress 上限校验），返回实际写入字节数。
    pub async fn compose_objects(
        &self,
        target_key: &str,
        part_keys: Vec<String>,
        expected_size: i64,
    ) -> Result<RemoteStorageComposeResponse> {
        let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/compose");
        self.append_storage_target_key(&mut path);
        self.append_policy_max_file_size(&mut path);
        let body = serde_json::to_vec(&RemoteStorageComposeRequest {
            target_key: target_key.to_string(),
            part_keys,
            expected_size,
        })
        .map_err(|e| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Unknown,
                format!("encode remote compose request: {e}"),
            )
        })?;
        let response = self
            .send_signed(
                Method::POST,
                path,
                Some("application/json"),
                RemoteRequestBody::Bytes(Bytes::from(body)),
                false,
            )
            .await?;
        let body = ensure_success_with_body_limit(
            response,
            "compose remote storage objects",
            REMOTE_CONTROL_PLANE_BODY_LIMIT,
        )
        .await?;
        let envelope: ApiEnvelope<RemoteStorageComposeResponse> = serde_json::from_slice(&body)
            .map_err(|e| {
                crate::errors::storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("decode remote storage compose response: {e}"),
                )
            })?;
        if *envelope.code() != ApiErrorCode::Success {
            return Err(crate::errors::storage_driver_error(
                remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
                format!("remote storage compose failed: {}", envelope.message()),
            ));
        }
        envelope.into_data().ok_or_else(|| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                "remote storage compose response missing data",
            )
        })
    }

    async fn send_signed(
        &self,
        method: Method,
        path_and_query: String,
        content_type: Option<&'static str>,
        body: RemoteRequestBody,
        expect_response_body_sha256: bool,
    ) -> Result<RemoteTransportResponse> {
        use aster_drive_metrics::{RemoteReason, RemoteRequestGuard, TransferOutcome};
        let operation = super::observation::operation(method.as_str(), &path_and_query);
        let mut guard =
            RemoteRequestGuard::new(self.metrics.clone(), self.transport_kind, operation);
        let result = self
            .transport
            .send(RemoteTransportRequest {
                method,
                path_and_query,
                content_type,
                body,
                expect_response_body_sha256,
            })
            .await;
        let (outcome, reason) = match &result {
            Ok(response) if response.status().is_success() => {
                (TransferOutcome::Success, RemoteReason::Ok)
            }
            Ok(response)
                if response.status() == http::StatusCode::GATEWAY_TIMEOUT
                    || response.status() == http::StatusCode::REQUEST_TIMEOUT =>
            {
                (TransferOutcome::Failure, RemoteReason::Timeout)
            }
            Ok(_) => (TransferOutcome::Failure, RemoteReason::Rejected),
            Err(error) => (TransferOutcome::Failure, error.reason),
        };
        guard.finish(outcome, reason);
        result.map_err(|error| error.error)
    }

    fn object_path(&self, key: &str) -> String {
        let key = key.trim_start_matches('/');
        let encoded_key = percent_encode(key.as_bytes(), STORAGE_KEY_ENCODE_SET).to_string();
        let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/objects/{encoded_key}");
        self.append_storage_target_key(&mut path);
        path
    }

    fn object_metadata_path(&self, key: &str) -> String {
        let key = key.trim_start_matches('/');
        let encoded_key = percent_encode(key.as_bytes(), STORAGE_KEY_ENCODE_SET).to_string();
        let mut path = format!("{INTERNAL_STORAGE_BASE_PATH}/objects/{encoded_key}/metadata");
        self.append_storage_target_key(&mut path);
        path
    }

    pub(super) fn storage_target_path(&self, target_key: &str) -> String {
        let encoded_key =
            percent_encode(target_key.trim().as_bytes(), STORAGE_TARGET_KEY_ENCODE_SET).to_string();
        format!("{INTERNAL_STORAGE_BASE_PATH}/targets/{encoded_key}")
    }

    fn append_storage_target_key(&self, path: &mut String) {
        if let Some(target_key) = &self.storage_target_key {
            append_query_pairs(
                path,
                [(REMOTE_STORAGE_TARGET_KEY_QUERY, target_key.clone())],
            );
        }
    }

    fn append_policy_max_file_size(&self, path: &mut String) {
        append_query_pairs(
            path,
            [(
                REMOTE_POLICY_MAX_FILE_SIZE_QUERY,
                self.policy_max_file_size.to_string(),
            )],
        );
    }
}

struct VecVisitor<'a>(&'a mut Vec<String>);

#[async_trait]
impl StoragePathVisitor for VecVisitor<'_> {
    async fn visit_path(
        &mut self,
        path: String,
    ) -> aster_drive_storage::Result<StoragePathVisitControl> {
        self.0.push(path);
        Ok(StoragePathVisitControl::Continue)
    }
}

async fn parse_storage_target_response(
    response: RemoteTransportResponse,
    context: &str,
) -> Result<RemoteStorageTargetInfo> {
    let body =
        ensure_success_with_body_limit(response, context, REMOTE_CONTROL_PLANE_BODY_LIMIT).await?;
    let envelope: ApiEnvelope<RemoteStorageTargetInfo> =
        serde_json::from_slice(&body).map_err(|e| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                format!("decode remote storage target response: {e}"),
            )
        })?;
    if *envelope.code() != ApiErrorCode::Success {
        return Err(crate::errors::storage_driver_error(
            remote_api_error_kind(*envelope.code()).unwrap_or(StorageErrorKind::Unknown),
            format!("{context} failed: {}", envelope.message()),
        ));
    }
    envelope.into_data().ok_or_else(|| {
        crate::errors::storage_driver_error(
            StorageErrorKind::Misconfigured,
            format!("{context} response missing data"),
        )
    })
}

fn append_query_pairs<T, I>(path_and_query: &mut String, pairs: I)
where
    I: IntoIterator<Item = (&'static str, T)>,
    T: AsRef<str>,
{
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    let mut has_values = false;
    for (key, value) in pairs {
        serializer.append_pair(key, value.as_ref());
        has_values = true;
    }
    if !has_values {
        return;
    }
    let query = serializer.finish();
    if path_and_query.contains('?') {
        path_and_query.push('&');
    } else {
        path_and_query.push('?');
    }
    path_and_query.push_str(&query);
}
