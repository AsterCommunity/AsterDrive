//! 内部对象存储协议路由：`internal_storage`。

mod upload_body;

use crate::api::api_error_code::ApiErrorCode;
use crate::api::middleware::internal_storage_cors::PresignedInternalStorageCors;
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::FollowerAppState;
use crate::services::{
    ops::audit,
    remote::{master_binding, storage_target},
    workspace::storage::{
        FollowerObjectWriteRequest, FollowerUploadBody, compose_follower_objects,
        write_follower_object,
    },
};
use crate::storage::remote_protocol::{
    INTERNAL_AUTH_NONCE_HEADER, INTERNAL_AUTH_SIGNATURE_HEADER, INTERNAL_RESPONSE_NONCE_HEADER,
    INTERNAL_RESPONSE_OBJECT_SHA256_HEADER, INTERNAL_RESPONSE_SIGNATURE_HEADER,
    PRESIGNED_AUTH_ACCESS_KEY_QUERY, REMOTE_LIST_PAGE_SIZE, RemoteBindingSyncRequest,
    RemoteCreateStorageTargetRequest, RemoteStorageCapabilities, RemoteStorageCapacityResponse,
    RemoteStorageComposeRequest, RemoteStorageComposeResponse, RemoteStorageListResponse,
    RemoteStorageObjectMetadata, RemoteUpdateStorageTargetRequest,
};
use actix_web::http::{StatusCode, header::HeaderMap};
use actix_web::{HttpRequest, HttpResponse, dev::HttpServiceFactory, web};
use aster_drive_storage::StorageErrorKind;
use aster_drive_storage::object_key;
use aster_drive_storage::{BlobMetadata, StorageDriver};
use aster_drive_storage::{StoragePathVisitControl, StoragePathVisitor};
use aster_forge_utils::numbers;
use async_trait::async_trait;
use futures::StreamExt;
use serde::Deserialize;
use tokio_util::io::ReaderStream;

/// Builds the follower-side `/internal/storage` protocol scope consumed by the
/// master node, with presigned-request CORS applied.
pub fn routes() -> impl HttpServiceFactory {
    web::scope("/internal/storage")
        .wrap(PresignedInternalStorageCors)
        .route("/capabilities", web::get().to(get_capabilities))
        .route("/capacity", web::get().to(get_capacity))
        .route("/binding", web::put().to(sync_binding))
        .route(
            "/target-connectors",
            web::get().to(list_storage_target_connectors),
        )
        .route("/targets", web::get().to(list_storage_targets))
        .route("/targets", web::post().to(create_storage_target))
        .route(
            "/targets/{target_key}",
            web::patch().to(update_storage_target),
        )
        .route(
            "/targets/{target_key}",
            web::delete().to(delete_storage_target),
        )
        .route("/compose", web::post().to(compose_objects))
        .route("/objects", web::get().to(list_objects))
        .route(
            "/objects/{tail:.*}/metadata",
            web::get().to(get_object_metadata),
        )
        .route("/objects/{tail:.*}", web::put().to(put_object))
        .route("/objects/{tail:.*}", web::get().to(get_object))
        .route("/objects/{tail:.*}", web::head().to(head_object))
        .route("/objects/{tail:.*}", web::delete().to(delete_object))
}

fn validate_ingress_object_size(size: i64, max_file_size: i64, subject: &str) -> Result<()> {
    if max_file_size > 0 && size > max_file_size {
        return Err(AsterError::file_too_large(format!(
            "{subject} size {} exceeds limit {}",
            size, max_file_size
        )));
    }
    Ok(())
}

fn internal_storage_validation_error(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    validation_error_with_code(api_code, message)
}

/// 反序列化控制面 JSON body，并对其与签名声明 digest 做对账：验签只证明
/// primary 签过声明值，body 字节本身必须与此一致才算完整覆盖。
fn json_request_body<T: serde::de::DeserializeOwned>(req: &HttpRequest, body: &[u8]) -> Result<T> {
    if body.len() > crate::storage::remote_protocol::REMOTE_CONTROL_PLANE_BODY_LIMIT {
        return Err(AsterError::payload_too_large(format!(
            "internal JSON body exceeds {} bytes",
            crate::storage::remote_protocol::REMOTE_CONTROL_PLANE_BODY_LIMIT
        )));
    }
    crate::storage::remote_protocol::verify_buffered_content_sha256(req.headers(), body)?;
    serde_json::from_slice(body).map_err(|error| {
        AsterError::validation_error(format!("invalid JSON request body: {error}"))
    })
}

fn content_length_header(headers: &HeaderMap) -> Result<i64> {
    let value = headers
        .get(actix_web::http::header::CONTENT_LENGTH)
        .ok_or_else(|| {
            internal_storage_validation_error(
                ApiErrorCode::InternalStorageContentLengthRequired,
                "content-length header is required",
            )
        })?;
    let value = value.to_str().map_err(|_| {
        internal_storage_validation_error(
            ApiErrorCode::InternalStorageContentLengthInvalid,
            "content-length header must be valid ASCII",
        )
    })?;
    value.parse::<i64>().map_err(|_| {
        internal_storage_validation_error(
            ApiErrorCode::InternalStorageContentLengthInvalid,
            "content-length header must be a valid integer",
        )
    })
}

#[derive(Debug, Deserialize, Default)]
struct ObjectQuery {
    offset: Option<u64>,
    length: Option<u64>,
    prefix: Option<String>,
    cursor: Option<String>,
    limit: Option<u64>,
    #[serde(rename = "response-cache-control")]
    response_cache_control: Option<String>,
    #[serde(rename = "response-content-disposition")]
    response_content_disposition: Option<String>,
    #[serde(rename = "response-content-type")]
    response_content_type: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct StorageTargetConnectorCatalogQuery {
    #[serde(default)]
    locale: aster_drive_model::types::LocaleTag,
}

async fn metadata_or_not_found(
    driver: &dyn StorageDriver,
    storage_path: &str,
) -> Result<BlobMetadata> {
    match driver.metadata(storage_path).await {
        Ok(metadata) => Ok(metadata),
        Err(error) => {
            if !driver.exists(storage_path).await.unwrap_or(true) {
                Err(AsterError::record_not_found(format!(
                    "storage object '{storage_path}' not found"
                )))
            } else {
                Err(error.into())
            }
        }
    }
}

#[derive(Debug)]
struct PartialContentRange {
    start: u64,
    end: u64,
    length: u64,
}

fn partial_content_range(
    total_size: u64,
    offset: Option<u64>,
    length: Option<u64>,
) -> Result<Option<PartialContentRange>> {
    if offset.is_none() && length.is_none() {
        return Ok(None);
    }
    if length == Some(0) {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeLengthInvalid,
            "range length must be greater than zero",
        ));
    }
    if total_size == 0 {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeEmptyObject,
            "range cannot be requested for empty object",
        ));
    }

    let start = offset.unwrap_or(0);
    if start >= total_size {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeOffsetOutOfBounds,
            "range offset exceeds object size",
        ));
    }

    let end = match length {
        Some(length) => start
            .saturating_add(length)
            .saturating_sub(1)
            .min(total_size.saturating_sub(1)),
        None => total_size.saturating_sub(1),
    };
    let length = end.saturating_sub(start).saturating_add(1);
    Ok(Some(PartialContentRange { start, end, length }))
}

fn requested_partial_content_range(
    req: &HttpRequest,
    total_size: u64,
    query: &ObjectQuery,
) -> Result<Option<PartialContentRange>> {
    if let Some(range_header) = req.headers().get(actix_web::http::header::RANGE) {
        let (offset, length) = parse_range_header(range_header, total_size)?;
        return partial_content_range(total_size, offset, length);
    }

    partial_content_range(total_size, query.offset, query.length)
}

fn parse_range_header(
    value: &actix_web::http::header::HeaderValue,
    total_size: u64,
) -> Result<(Option<u64>, Option<u64>)> {
    let raw = value
        .to_str()
        .map_err(|_| {
            internal_storage_validation_error(
                ApiErrorCode::InternalStorageRangeHeaderInvalid,
                "range header must be valid ASCII",
            )
        })?
        .trim();
    let range = raw.strip_prefix("bytes=").ok_or_else(|| {
        internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeHeaderInvalid,
            "range header must use bytes unit",
        )
    })?;
    if range.contains(',') {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeMultipleUnsupported,
            "multiple range requests are not supported",
        ));
    }

    let (start_raw, end_raw) = range.split_once('-').ok_or_else(|| {
        internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeHeaderInvalid,
            "range header is malformed",
        )
    })?;
    if start_raw.is_empty() && end_raw.is_empty() {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeHeaderInvalid,
            "range header is malformed",
        ));
    }

    if start_raw.is_empty() {
        let suffix_length = parse_range_bound(end_raw, "range suffix length")?;
        if suffix_length == 0 {
            return Err(internal_storage_validation_error(
                ApiErrorCode::InternalStorageRangeLengthInvalid,
                "range suffix length must be greater than zero",
            ));
        }
        return Ok((
            Some(total_size.saturating_sub(suffix_length)),
            Some(suffix_length),
        ));
    }

    let start = parse_range_bound(start_raw, "range start")?;
    if end_raw.is_empty() {
        return Ok((Some(start), None));
    }

    let end = parse_range_bound(end_raw, "range end")?;
    if end < start {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeBoundsInvalid,
            "range end must be greater than or equal to range start",
        ));
    }
    let length = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| {
            internal_storage_validation_error(
                ApiErrorCode::InternalStorageRangeLengthInvalid,
                "range length exceeds u64 range",
            )
        })?;
    Ok((Some(start), Some(length)))
}

fn parse_range_bound(value: &str, name: &str) -> Result<u64> {
    value.parse::<u64>().map_err(|_| {
        internal_storage_validation_error(
            ApiErrorCode::InternalStorageRangeBoundsInvalid,
            format!("{name} must be a non-negative integer"),
        )
    })
}

fn follower_audit_context(req: &HttpRequest) -> audit::AuditContext {
    audit::AuditRequestInfo::from_request(req).to_context(0)
}

fn object_audit_details<'a>(
    binding_id: i64,
    object_key: &'a str,
    storage_path: &'a str,
    size: Option<i64>,
    bytes_written: Option<u64>,
    partial: Option<bool>,
    parts: Option<&'a [String]>,
) -> Option<serde_json::Value> {
    audit::details(audit::FollowerObjectAuditDetails {
        binding_id,
        object_key,
        storage_path,
        size,
        bytes_written,
        partial,
        parts,
    })
}

async fn get_capabilities(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let binding = master_binding::authorize_internal_binding_request(state.get_ref(), &req).await?;
    tracing::debug!(
        binding_id = binding.id,
        "follower internal storage capabilities requested"
    );
    let target_connectors = state
        .driver_registry()
        .connectors()
        .remote_target_connectors();
    let connector_ids = target_connectors
        .iter()
        .map(|connector| connector.descriptor().connector_id.to_string())
        .collect();
    let mut capabilities = RemoteStorageCapabilities::current()
        .with_remote_storage_target_connector_ids(connector_ids);
    capabilities.target_runtime_capabilities =
        storage_target::runtime_capabilities(state.get_ref(), &binding).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(capabilities)))
}

async fn get_capacity(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_request(state.get_ref(), &req).await?;
    let capacity = ctx.ingress_driver.capacity_info().await?;
    tracing::debug!(
        binding_id = ctx.binding.id,
        "follower internal storage capacity requested"
    );
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        RemoteStorageCapacityResponse { capacity },
    )))
}

async fn sync_binding(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    body: web::Bytes,
) -> Result<HttpResponse> {
    // binding sync 的 body 是有界 JSON，整体入签后再反序列化。
    let binding = master_binding::authorize_binding_sync_request(state.get_ref(), &req).await?;
    let body: RemoteBindingSyncRequest = json_request_body(&req, &body)?;
    let synced = master_binding::sync_from_primary(
        state.get_ref(),
        &binding.access_key,
        master_binding::SyncMasterBindingInput {
            name: body.name.clone(),
            is_enabled: body.is_enabled,
            resolved_transport: body.resolved_transport,
            desired_revision: body.desired_revision,
        },
    )
    .await?;
    tracing::info!(
        binding_id = synced.id,
        is_enabled = synced.is_enabled,
        resolved_transport = synced.resolved_transport.as_str(),
        desired_revision = synced.desired_revision,
        "follower binding synchronized"
    );
    audit::log_with_details(
        state.get_ref(),
        &follower_audit_context(&req),
        audit::AuditAction::FollowerBindingSync,
        audit::AuditEntityType::RemoteNode,
        Some(binding.id),
        Some(&body.name),
        || {
            audit::details(audit::FollowerBindingAuditDetails {
                binding_id: binding.id,
                name: &body.name,
                is_enabled: body.is_enabled,
            })
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

async fn list_objects(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    query: web::Query<ObjectQuery>,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_request(state.get_ref(), &req).await?;
    let list_driver = ctx.ingress_driver.extensions().list.ok_or_else(|| {
        crate::errors::storage_driver_error(
            StorageErrorKind::Unsupported,
            "ingress target does not support list",
        )
    })?;

    let prefix = query
        .prefix
        .as_deref()
        .map(|value| master_binding::provider_storage_prefix(&ctx.binding, value))
        .transpose()?;
    let (limit, after) = if let Some(limit) = query.limit {
        if limit == 0 {
            return Err(AsterError::validation_error(
                "remote storage list limit must be positive",
            ));
        }
        let limit = numbers::u64_to_usize(limit, "remote storage list limit")
            .map_err(|_| AsterError::validation_error("remote storage list limit is too large"))?;
        (limit.min(REMOTE_LIST_PAGE_SIZE), query.cursor.clone())
    } else {
        // Keep the legacy unpaged response for older clients. New clients always send `limit`.
        (usize::MAX, None)
    };
    let mut visitor = ObjectPageVisitor {
        namespace: &ctx.binding.storage_namespace,
        after,
        limit,
        items: Vec::new(),
        has_more: false,
    };
    list_driver
        .scan_paths(prefix.as_deref(), &mut visitor)
        .await?;
    let next_cursor = if query.limit.is_some() && visitor.has_more {
        visitor.items.last().cloned()
    } else {
        None
    };
    let items = visitor.items;
    tracing::debug!(
        binding_id = ctx.binding.id,
        prefix = ?query.prefix,
        item_count = items.len(),
        "follower objects listed"
    );

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(RemoteStorageListResponse {
            items,
            next_cursor,
        })),
    )
}

struct ObjectPageVisitor<'a> {
    namespace: &'a str,
    after: Option<String>,
    limit: usize,
    items: Vec<String>,
    has_more: bool,
}

#[async_trait]
impl StoragePathVisitor for ObjectPageVisitor<'_> {
    async fn visit_path(
        &mut self,
        path: String,
    ) -> aster_drive_storage::Result<StoragePathVisitControl> {
        let Some(path) = object_key::strip_key_prefix(self.namespace, &path) else {
            return Ok(StoragePathVisitControl::Continue);
        };
        if self.after.as_deref().is_some_and(|after| path <= after) {
            return Ok(StoragePathVisitControl::Continue);
        }
        if self.items.len() < self.limit {
            self.items.push(path.to_string());
        } else {
            self.has_more = true;
            return Ok(StoragePathVisitControl::Stop);
        }
        Ok(StoragePathVisitControl::Continue)
    }
}

async fn put_object(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
    payload: web::Payload,
) -> Result<HttpResponse> {
    let content_length = content_length_header(req.headers())?;
    if content_length < 0 {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageContentLengthInvalid,
            "content-length must be non-negative",
        ));
    }
    let signed = req.headers().contains_key(INTERNAL_AUTH_SIGNATURE_HEADER);
    let ctx = if signed {
        master_binding::authorize_internal_write_request(state.get_ref(), &req).await?
    } else {
        master_binding::authorize_presigned_put_request(state.get_ref(), &req).await?
    };
    let object_key = path.into_inner();
    let storage_path = master_binding::provider_storage_path(&ctx.binding, &object_key)?;
    validate_ingress_object_size(content_length, ctx.ingress_max_file_size, "object")?;
    // v7 声明头：非空 = primary 先承诺的 body digest（收完对账）；空 = relay
    // 直推的占位签（内容完整性由响应签名对账补齐）。
    let declared_sha256 = if signed {
        req.headers()
            .get(crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    } else {
        String::new()
    };
    tracing::debug!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        content_length,
        "follower object write accepted"
    );

    let payload: FollowerUploadBody = {
        let payload = crate::storage::transfer_metrics::payload(
            payload.into_inner(),
            state.metrics.clone(),
            aster_drive_metrics::TransferLabels {
                direction: aster_drive_metrics::TransferDirection::Ingress,
                source: aster_drive_metrics::TransferSource::Remote,
                mode: if signed {
                    aster_drive_metrics::TransferMode::Stream
                } else {
                    aster_drive_metrics::TransferMode::Presigned
                },
            },
        );
        upload_body::diagnosed_upload_body(
            payload,
            upload_body::UploadBodyContext {
                object_key: object_key.clone(),
                binding_id: ctx.binding.id,
                content_length,
                auth_path: if signed { "signed" } else { "presigned" },
                source_ip: audit::AuditRequestInfo::from_request(&req).ip_address,
            },
        )
    };
    let etag = write_follower_object(
        ctx.ingress_driver,
        state.metrics.as_ref(),
        FollowerObjectWriteRequest {
            binding_id: ctx.binding.id,
            object_key: &object_key,
            storage_path: &storage_path,
            content_length,
            temp_root: Some(&state.config().server.temp_dir),
            expected_sha256: signed
                .then_some(declared_sha256.as_str())
                .filter(|value| !value.is_empty()),
        },
        payload,
    )
    .await?;
    // relay hasher 算出的内容 digest（etag 即 sha256 hex）。
    let computed_sha256 = etag.trim_matches('"').to_owned();
    tracing::info!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        content_length,
        "follower object written"
    );
    if audit::should_record(state.get_ref(), audit::AuditAction::FollowerObjectWrite) {
        audit::log_with_details(
            state.get_ref(),
            &follower_audit_context(&req),
            audit::AuditAction::FollowerObjectWrite,
            audit::AuditEntityType::File,
            None,
            Some(&object_key),
            || {
                object_audit_details(
                    ctx.binding.id,
                    &object_key,
                    &storage_path,
                    Some(content_length),
                    None,
                    None,
                    None,
                )
            },
        )
        .await;
    }
    let nonce = if signed {
        req.headers()
            .get(INTERNAL_AUTH_NONCE_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    } else {
        String::new()
    };
    let signature = if signed {
        crate::storage::remote_protocol::sign_internal_response_signature(
            &ctx.binding.secret_key,
            &nonce,
            &computed_sha256,
        )
    } else {
        String::new()
    };
    let mut builder = HttpResponse::Ok();
    builder.insert_header((actix_web::http::header::ETAG, etag));
    if signed {
        builder.insert_header((INTERNAL_RESPONSE_OBJECT_SHA256_HEADER, computed_sha256));
        builder.insert_header((INTERNAL_RESPONSE_SIGNATURE_HEADER, signature));
        builder.insert_header((INTERNAL_RESPONSE_NONCE_HEADER, nonce));
    }
    Ok(builder.json(crate::api::response::empty_success()))
}

async fn compose_objects(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    body: web::Bytes,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_write_request(state.get_ref(), &req).await?;
    let body: RemoteStorageComposeRequest = json_request_body(&req, &body)?;
    if body.part_keys.is_empty() {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageComposePartsRequired,
            "compose request requires part_keys",
        ));
    }
    if body.expected_size < 0 {
        return Err(internal_storage_validation_error(
            ApiErrorCode::InternalStorageComposeExpectedSizeInvalid,
            "compose expected_size must be non-negative",
        ));
    }
    validate_ingress_object_size(
        body.expected_size,
        ctx.ingress_max_file_size,
        "composed object",
    )?;

    let driver = ctx.ingress_driver.clone();
    let target_key = body.target_key.clone();
    let target_storage_path = master_binding::provider_storage_path(&ctx.binding, &target_key)?;
    tracing::debug!(
        binding_id = ctx.binding.id,
        target_key = %target_key,
        part_count = body.part_keys.len(),
        expected_size = body.expected_size,
        "follower object compose accepted"
    );
    let part_storage_paths: Vec<String> = body
        .part_keys
        .iter()
        .map(|key| master_binding::provider_storage_path(&ctx.binding, key))
        .collect::<Result<_>>()?;
    let expected_size = body.expected_size;
    let bytes_written = compose_follower_objects(
        driver,
        state.metrics.as_ref(),
        ctx.binding.id,
        &target_key,
        &target_storage_path,
        part_storage_paths,
        expected_size,
        Some(&state.config().server.temp_dir),
    )
    .await?;
    tracing::info!(
        binding_id = ctx.binding.id,
        target_key = %target_key,
        bytes_written,
        "follower object composed"
    );

    if audit::should_record(state.get_ref(), audit::AuditAction::FollowerObjectCompose) {
        audit::log_with_details(
            state.get_ref(),
            &follower_audit_context(&req),
            audit::AuditAction::FollowerObjectCompose,
            audit::AuditEntityType::File,
            None,
            Some(&target_key),
            || {
                object_audit_details(
                    ctx.binding.id,
                    &target_key,
                    &target_storage_path,
                    Some(body.expected_size),
                    Some(bytes_written),
                    None,
                    Some(&body.part_keys),
                )
            },
        )
        .await;
    }

    Ok(HttpResponse::Ok().json(crate::api::response::success(
        RemoteStorageComposeResponse { bytes_written },
    )))
}

async fn get_object(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<ObjectQuery>,
) -> Result<HttpResponse> {
    let ctx = if req.headers().contains_key(INTERNAL_AUTH_SIGNATURE_HEADER) {
        master_binding::authorize_internal_request(state.get_ref(), &req).await?
    } else if req
        .query_string()
        .split('&')
        .filter(|segment| !segment.is_empty())
        .any(|segment| segment.split('=').next() == Some(PRESIGNED_AUTH_ACCESS_KEY_QUERY))
    {
        master_binding::authorize_presigned_get_request(state.get_ref(), &req).await?
    } else {
        master_binding::authorize_internal_request(state.get_ref(), &req).await?
    };
    let object_key = path.into_inner();
    let storage_path = master_binding::provider_storage_path(&ctx.binding, &object_key)?;
    let metadata = metadata_or_not_found(ctx.ingress_driver.as_ref(), &storage_path).await?;
    let partial_range = requested_partial_content_range(&req, metadata.size, &query)?;
    let stream = match partial_range.as_ref() {
        Some(range) => {
            ctx.ingress_driver
                .get_range(&storage_path, range.start, Some(range.length))
                .await?
        }
        None => ctx.ingress_driver.get_stream(&storage_path).await?,
    };
    let body = ReaderStream::with_capacity(
        stream,
        crate::storage::io_limits::DOWNLOAD_READER_BUFFER_BYTES,
    );
    let body = crate::storage::transfer_metrics::stream(
        body,
        state.metrics.clone(),
        aster_drive_metrics::TransferLabels {
            direction: aster_drive_metrics::TransferDirection::Egress,
            source: aster_drive_metrics::TransferSource::Remote,
            mode: if partial_range.is_some() {
                aster_drive_metrics::TransferMode::Range
            } else if req.headers().contains_key(INTERNAL_AUTH_SIGNATURE_HEADER) {
                aster_drive_metrics::TransferMode::Stream
            } else {
                aster_drive_metrics::TransferMode::Presigned
            },
        },
        Some(
            partial_range
                .as_ref()
                .map_or(metadata.size, |range| range.length),
        ),
    );

    let mut response = if partial_range.is_some() {
        HttpResponse::build(StatusCode::PARTIAL_CONTENT)
    } else {
        HttpResponse::Ok()
    };
    response.insert_header((
        actix_web::http::header::CONTENT_TYPE,
        query
            .response_content_type
            .clone()
            .or(metadata.content_type)
            .unwrap_or_else(|| "application/octet-stream".to_string()),
    ));
    response.insert_header((
        actix_web::http::header::CONTENT_LENGTH,
        partial_range
            .as_ref()
            .map(|range| range.length)
            .unwrap_or(metadata.size)
            .to_string(),
    ));
    response.insert_header((actix_web::http::header::ACCEPT_RANGES, "bytes"));
    if let Some(range) = partial_range.as_ref() {
        response.insert_header((
            actix_web::http::header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", range.start, range.end, metadata.size),
        ));
    }
    response.insert_header((actix_web::http::header::CONTENT_ENCODING, "identity"));
    if let Some(content_disposition) = query.response_content_disposition.as_deref() {
        response.insert_header((
            actix_web::http::header::CONTENT_DISPOSITION,
            content_disposition,
        ));
    }
    if let Some(cache_control) = query.response_cache_control.as_deref() {
        response.insert_header((actix_web::http::header::CACHE_CONTROL, cache_control));
    }
    tracing::debug!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        size = metadata.size,
        partial = partial_range.is_some(),
        "follower object read prepared"
    );
    if audit::should_record(state.get_ref(), audit::AuditAction::FollowerObjectRead) {
        audit::log_with_details(
            state.get_ref(),
            &follower_audit_context(&req),
            audit::AuditAction::FollowerObjectRead,
            audit::AuditEntityType::File,
            None,
            Some(&object_key),
            || {
                object_audit_details(
                    ctx.binding.id,
                    &object_key,
                    &storage_path,
                    i64::try_from(metadata.size).ok(),
                    None,
                    Some(partial_range.is_some()),
                    None,
                )
            },
        )
        .await;
    }
    Ok(response.streaming(body))
}

async fn head_object(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_request(state.get_ref(), &req).await?;
    let object_key = path.into_inner();
    let storage_path = master_binding::provider_storage_path(&ctx.binding, &object_key)?;
    let metadata = metadata_or_not_found(ctx.ingress_driver.as_ref(), &storage_path).await?;
    tracing::debug!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        size = metadata.size,
        "follower object head requested"
    );

    let mut response = HttpResponse::Ok();
    response.no_chunking(metadata.size);
    if let Some(content_type) = metadata.content_type {
        response.insert_header((actix_web::http::header::CONTENT_TYPE, content_type));
    }
    response.insert_header((actix_web::http::header::ACCEPT_RANGES, "bytes"));
    Ok(response.finish())
}

async fn get_object_metadata(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_request(state.get_ref(), &req).await?;
    let object_key = path.into_inner();
    let storage_path = master_binding::provider_storage_path(&ctx.binding, &object_key)?;
    let metadata = metadata_or_not_found(ctx.ingress_driver.as_ref(), &storage_path).await?;
    tracing::debug!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        size = metadata.size,
        "follower object metadata requested"
    );

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(RemoteStorageObjectMetadata {
            size: metadata.size,
            content_type: metadata.content_type,
        })),
    )
}

async fn delete_object(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let ctx = master_binding::authorize_internal_request(state.get_ref(), &req).await?;
    let object_key = path.into_inner();
    let storage_path = master_binding::provider_storage_path(&ctx.binding, &object_key)?;
    ctx.ingress_driver.delete(&storage_path).await?;
    tracing::info!(
        binding_id = ctx.binding.id,
        object_key = %object_key,
        "follower object deleted"
    );
    if audit::should_record(state.get_ref(), audit::AuditAction::FollowerObjectDelete) {
        audit::log_with_details(
            state.get_ref(),
            &follower_audit_context(&req),
            audit::AuditAction::FollowerObjectDelete,
            audit::AuditEntityType::File,
            None,
            Some(&object_key),
            || {
                object_audit_details(
                    ctx.binding.id,
                    &object_key,
                    &storage_path,
                    None,
                    None,
                    None,
                    None,
                )
            },
        )
        .await;
    }
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

async fn list_storage_targets(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let binding = master_binding::authorize_binding_sync_request(state.get_ref(), &req).await?;
    let targets = storage_target::list(state.get_ref(), &binding).await?;
    tracing::debug!(
        binding_id = binding.id,
        target_count = targets.len(),
        "follower remote storage targets listed"
    );
    Ok(HttpResponse::Ok().json(crate::api::response::success(targets)))
}

async fn list_storage_target_connectors(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    query: web::Query<StorageTargetConnectorCatalogQuery>,
) -> Result<HttpResponse> {
    let binding = master_binding::authorize_binding_sync_request(state.get_ref(), &req).await?;
    let catalog = storage_target::remote_storage_target_connector_catalog(
        state.driver_registry().connectors(),
        &query.locale,
    )?;
    tracing::debug!(
        binding_id = binding.id,
        connector_count = catalog.descriptors.len(),
        locale = query.locale.as_str(),
        "follower remote storage target connector catalog listed"
    );
    Ok(HttpResponse::Ok().json(crate::api::response::success(catalog)))
}

/// Create a target for the authenticated primary binding and record the follower audit event.
async fn create_storage_target(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    body: web::Bytes,
) -> Result<HttpResponse> {
    // 写操作要求 binding 处于启用态：节点被 master 禁用后，持旧凭据的
    // 一方不得继续修改本节点存储配置；binding sync 端点保持放行以便
    // 重新启用时能同步 is_enabled=true。body 是有界 JSON，整体入签。
    let binding = master_binding::authorize_internal_binding_request(state.get_ref(), &req).await?;
    let body: RemoteCreateStorageTargetRequest = json_request_body(&req, &body)?;
    let target = storage_target::create(state.get_ref(), &binding, body).await?;
    tracing::info!(
        binding_id = binding.id,
        target_key = %target.target_key,
        connector_id = %target.connector_id,
        "follower remote storage target created"
    );
    audit::log_with_details(
        state.get_ref(),
        &follower_audit_context(&req),
        audit::AuditAction::FollowerStorageTargetCreate,
        audit::AuditEntityType::RemoteStorageTarget,
        None,
        Some(&target.target_key),
        || {
            audit::details(audit::FollowerStorageTargetAuditDetails {
                binding_id: binding.id,
                target_key: &target.target_key,
                driver_type: &target.connector_id,
            })
        },
    )
    .await;
    Ok(HttpResponse::Created().json(crate::api::response::success(target)))
}

/// Update the binding-owned target and audit the connector state returned by the follower.
async fn update_storage_target(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Bytes,
) -> Result<HttpResponse> {
    // 与 create_storage_target 相同：写操作要求 binding 启用；body 整体入签。
    let binding = master_binding::authorize_internal_binding_request(state.get_ref(), &req).await?;
    let target_key = path.into_inner();
    let body: RemoteUpdateStorageTargetRequest = json_request_body(&req, &body)?;
    let target = storage_target::update(state.get_ref(), &binding, &target_key, body).await?;
    tracing::info!(
        binding_id = binding.id,
        target_key = %target.target_key,
        connector_id = %target.connector_id,
        "follower remote storage target updated"
    );
    audit::log_with_details(
        state.get_ref(),
        &follower_audit_context(&req),
        audit::AuditAction::FollowerStorageTargetUpdate,
        audit::AuditEntityType::RemoteStorageTarget,
        None,
        Some(&target.target_key),
        || {
            audit::details(audit::FollowerStorageTargetAuditDetails {
                binding_id: binding.id,
                target_key: &target.target_key,
                driver_type: &target.connector_id,
            })
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(target)))
}

/// Delete the binding-owned target and preserve its identity in the follower audit event.
async fn delete_storage_target(
    state: web::Data<FollowerAppState>,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    // 与 create_storage_target 相同：写操作要求 binding 启用。
    let binding = master_binding::authorize_internal_binding_request(state.get_ref(), &req).await?;
    let target_key = path.into_inner();
    let deleted_target = storage_target::delete(state.get_ref(), &binding, &target_key).await?;
    tracing::info!(
        binding_id = binding.id,
        target_key = %target_key,
        "follower remote storage target deleted"
    );
    audit::log_with_details(
        state.get_ref(),
        &follower_audit_context(&req),
        audit::AuditAction::FollowerStorageTargetDelete,
        audit::AuditEntityType::RemoteStorageTarget,
        None,
        Some(&target_key),
        || {
            audit::details(audit::FollowerStorageTargetAuditDetails {
                binding_id: binding.id,
                target_key: &deleted_target.target_key,
                driver_type: &deleted_target.connector_id,
            })
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header::{CONTENT_LENGTH, HeaderMap, HeaderValue};

    #[test]
    fn partial_content_range_rejects_invalid_shape_with_stable_codes() {
        let zero_length = partial_content_range(10, Some(0), Some(0))
            .expect_err("zero length ranges should fail");
        assert_eq!(
            zero_length.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeLengthInvalid)
        );

        let empty_object = partial_content_range(0, Some(0), Some(1))
            .expect_err("empty object ranges should fail");
        assert_eq!(
            empty_object.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeEmptyObject)
        );

        let out_of_bounds = partial_content_range(10, Some(10), Some(1))
            .expect_err("range offset past object size should fail");
        assert_eq!(
            out_of_bounds.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeOffsetOutOfBounds)
        );
    }

    #[test]
    fn parse_range_header_rejects_invalid_shape_with_stable_codes() {
        let header = actix_web::http::header::HeaderValue::from_static("items=0-1");
        let invalid_unit =
            parse_range_header(&header, 10).expect_err("unsupported range unit should fail");
        assert_eq!(
            invalid_unit.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeHeaderInvalid)
        );

        let header = actix_web::http::header::HeaderValue::from_static("bytes=0-1,3-4");
        let multiple = parse_range_header(&header, 10).expect_err("multiple ranges should fail");
        assert_eq!(
            multiple.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeMultipleUnsupported)
        );

        let header = actix_web::http::header::HeaderValue::from_static("bytes=5-4");
        let invalid_bounds =
            parse_range_header(&header, 10).expect_err("inverted range should fail");
        assert_eq!(
            invalid_bounds.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageRangeBoundsInvalid)
        );
    }

    #[test]
    fn content_length_header_distinguishes_missing_and_invalid_values() {
        let missing = content_length_header(&HeaderMap::new())
            .expect_err("missing content-length should fail");
        assert_eq!(
            missing.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageContentLengthRequired)
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_bytes(b"\xff").expect("non-ASCII header bytes should construct"),
        );
        let non_ascii =
            content_length_header(&headers).expect_err("non-ASCII content-length should fail");
        assert_eq!(
            non_ascii.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageContentLengthInvalid)
        );

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("not-a-number"));
        let non_integer =
            content_length_header(&headers).expect_err("non-integer content-length should fail");
        assert_eq!(
            non_integer.api_error_code_override(),
            Some(ApiErrorCode::InternalStorageContentLengthInvalid)
        );

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("42"));
        assert_eq!(
            content_length_header(&headers).expect("valid content-length should parse"),
            42
        );
    }

    #[test]
    fn json_request_body_requires_a_non_empty_matching_digest() {
        let body = br#"{}"#;
        let digest = crate::storage::remote_protocol::body_sha256_hex(body);
        let request = actix_web::test::TestRequest::post()
            .insert_header((
                crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER,
                digest.as_str(),
            ))
            .to_http_request();
        assert!(json_request_body::<serde_json::Value>(&request, body).is_ok());

        let empty_request = actix_web::test::TestRequest::post()
            .insert_header((
                crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER,
                "",
            ))
            .to_http_request();
        assert!(json_request_body::<serde_json::Value>(&empty_request, body).is_err());

        let wrong_request = actix_web::test::TestRequest::post()
            .insert_header((
                crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER,
                "00",
            ))
            .to_http_request();
        assert!(json_request_body::<serde_json::Value>(&wrong_request, body).is_err());

        let oversized =
            vec![b' '; crate::storage::remote_protocol::REMOTE_CONTROL_PLANE_BODY_LIMIT + 1];
        assert!(json_request_body::<serde_json::Value>(&request, &oversized).is_err());
    }

    #[actix_web::test]
    async fn object_page_visitor_keeps_cursor_page_bounded() {
        let mut visitor = ObjectPageVisitor {
            namespace: "ns",
            after: Some("one".to_string()),
            limit: 2,
            items: Vec::new(),
            has_more: false,
        };
        visitor
            .visit_path("other/ignored".to_string())
            .await
            .unwrap();
        visitor.visit_path("ns/one".to_string()).await.unwrap();
        visitor.visit_path("ns/two".to_string()).await.unwrap();
        visitor.visit_path("ns/three".to_string()).await.unwrap();
        visitor.visit_path("ns/zoo".to_string()).await.unwrap();

        assert_eq!(visitor.items, vec!["two", "three"]);
        assert!(visitor.has_more);
    }
}
