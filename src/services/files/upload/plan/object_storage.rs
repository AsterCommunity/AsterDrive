use chrono::{Duration, Utc};

use crate::constants::HOUR_SECS;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::files::upload::session::responses::InitUploadResponse;
use crate::services::files::upload::session::shared::{
    UniqueUuidAttempt, delete_upload_session_record_after_init_error, with_unique_upload_id,
};
use crate::services::workspace::storage::{
    PolicyUploadTransport, resolve_policy_upload_transport_for_execution,
};
use aster_drive_model::types::{ObjectStorageUploadStrategy, UploadSessionStatus, UploadTransport};

use super::context::{
    InitUploadContext, MultipartSessionInitParams, UploadSessionRecordParams,
    init_multipart_session_with_retry, plan_multipart_upload, session_kind_for_transport,
    try_persist_upload_session,
};

pub(super) async fn init_object_storage_upload(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
) -> Result<Option<InitUploadResponse>> {
    let transport = resolve_policy_upload_transport_for_execution(
        state.driver_registry().connectors(),
        &ctx.policy,
        ctx.routing_decision.execution_preference,
    )?;
    let PolicyUploadTransport::ObjectStorage(strategy) = transport else {
        return Ok(None);
    };
    match strategy {
        ObjectStorageUploadStrategy::Presigned => {
            init_presigned_object_storage_upload(state, ctx, transport)
                .await
                .map(Some)
        }
        ObjectStorageUploadStrategy::RelayStream => {
            init_relay_stream_object_storage_upload(state, ctx, transport)
                .await
                .map(Some)
        }
    }
}

async fn init_presigned_object_storage_upload(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
    transport: PolicyUploadTransport,
) -> Result<InitUploadResponse> {
    let driver = state.driver_registry().get_driver(&ctx.policy)?;
    let chunk_size = transport.effective_chunk_size(&ctx.policy);

    // 小文件 presigned：客户端直接 PUT 到最终 temp object，不经过服务端 relay，
    // 也不需要 chunk bookkeeping。
    if transport.resolve_init_mode_with_single_put_limit(
        &ctx.policy,
        ctx.total_size,
        driver.max_single_put_size(),
    ) == UploadTransport::Presigned
    {
        return init_presigned_object_storage_single_upload(state, ctx, driver.as_ref()).await;
    }

    // 大文件 presigned multipart：服务端仍然不接管数据流，但必须保留 session，
    // 用来记录 multipart upload_id、分片总数以及后续 complete 阶段的收口点。
    let multipart = state.driver_registry().get_multipart_driver(&ctx.policy)?;
    let multipart_plan = plan_multipart_upload(
        ctx.total_size,
        chunk_size,
        multipart.as_ref(),
        "presigned multipart upload",
    )?;

    init_multipart_session_with_retry(
        state,
        ctx,
        multipart.as_ref(),
        MultipartSessionInitParams {
            mode: UploadTransport::PresignedMultipart,
            status: UploadSessionStatus::Presigned,
            session_kind: session_kind_for_transport(transport, UploadTransport::PresignedMultipart)?,
            chunk_size: multipart_plan.chunk_size,
            total_chunks: multipart_plan.total_chunks,
            expires_in: Duration::hours(24),
            log_label: "presigned multipart",
            abort_db_error_context: "upload session DB initialization error",
            abort_db_error_message:
                "failed to abort multipart upload after DB initialization error",
            abort_collision_context: "upload session id collision",
        },
    )
    .await
}

/// Allocate a presigned single-object upload and persist the frozen placement binding.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn init_presigned_object_storage_single_upload(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
    driver: &dyn aster_drive_storage::StorageDriver,
) -> Result<InitUploadResponse> {
    with_unique_upload_id(|upload_id| async {
        let temp_key = aster_drive_storage::object_path::upload_path(&upload_id)?;
        let inserted = try_persist_upload_session(
            state.writer_db(),
            UploadSessionRecordParams {
                upload_id: &upload_id,
                scope: ctx.scope,
                filename: &ctx.target.filename,
                mime_type: &ctx.mime_type,
                total_size: ctx.total_size,
                chunk_size: 0,
                total_chunks: 0,
                folder_id: ctx.target.folder_id,
                policy_id: ctx.policy.id,
                placement_profile_id: ctx.routing_decision.profile_id,
                placement_rule_id: ctx.routing_decision.rule_id,
                placement_revision: ctx.routing_decision.revision,
                placement_execution_preference: ctx.routing_decision.execution_preference.as_str(),
                frontend_client_id: ctx.frontend_client_id.as_deref(),
                status: UploadSessionStatus::Presigned,
                session_kind: session_kind_for_transport(
                    PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
                    UploadTransport::Presigned,
                )?,
                object_temp_key: Some(&temp_key),
                object_multipart_id: None,
                provider_session_ciphertext: None,
                expires_at: Utc::now()
                    .checked_add_signed(Duration::hours(1))
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            },
        )
        .await?;
        if !inserted {
            return Ok(UniqueUuidAttempt::Collision);
        }

        let (presigned_request, presigned_require_etag) =
            match presigned_put_request(driver, &temp_key).await {
                Ok(request) => request,
                Err(error) => {
                    delete_upload_session_record_after_init_error(
                        state.writer_db(),
                        &upload_id,
                        "presigned URL initialization error",
                    )
                    .await;
                    return Err(error);
                }
            };

        tracing::debug!(
            scope = ?ctx.scope,
            upload_id = %upload_id,
            policy_id = ctx.policy.id,
            mode = ?UploadTransport::Presigned,
            folder_id = ctx.target.folder_id,
            "initialized presigned upload session"
        );

        Ok(UniqueUuidAttempt::Accepted(InitUploadResponse {
            mode: UploadTransport::Presigned,
            upload_id: Some(upload_id),
            chunk_size: None,
            total_chunks: None,
            presigned_request: Some(presigned_request),
            presigned_require_etag: Some(presigned_require_etag),
            provider_resumable: None,
            upload_scheduling: None,
        }))
    })
    .await
}

async fn init_relay_stream_object_storage_upload(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
    transport: PolicyUploadTransport,
) -> Result<InitUploadResponse> {
    let driver = state.driver_registry().get_driver(&ctx.policy)?;
    let chunk_size = transport.effective_chunk_size(&ctx.policy);

    // relay_stream + 小文件：直接走普通上传接口，让服务端把字节流转发到驱动。
    if transport.resolve_init_mode_with_single_put_limit(
        &ctx.policy,
        ctx.total_size,
        driver.max_single_put_size(),
    ) == UploadTransport::Stream
    {
        tracing::debug!(
            scope = ?ctx.scope,
            policy_id = ctx.policy.id,
            mode = ?UploadTransport::Stream,
            folder_id = ctx.target.folder_id,
            "selected direct relay upload mode"
        );
        return super::context::init_stream_session(state, ctx).await;
    }

    // relay_stream + 大文件：客户端仍然分片传给服务端，服务端再逐片上传到对象存储 multipart。
    let multipart = state.driver_registry().get_multipart_driver(&ctx.policy)?;
    let multipart_plan = plan_multipart_upload(
        ctx.total_size,
        chunk_size,
        multipart.as_ref(),
        "relay multipart upload",
    )?;

    init_multipart_session_with_retry(
        state,
        ctx,
        multipart.as_ref(),
        MultipartSessionInitParams {
            mode: UploadTransport::Chunked,
            status: UploadSessionStatus::Uploading,
            session_kind: session_kind_for_transport(transport, UploadTransport::Chunked)?,
            chunk_size: multipart_plan.chunk_size,
            total_chunks: multipart_plan.total_chunks,
            expires_in: Duration::hours(24),
            log_label: "relay multipart",
            abort_db_error_context: "upload session DB initialization error",
            abort_db_error_message:
                "failed to abort multipart upload after DB initialization error",
            abort_collision_context: "upload session id collision",
        },
    )
    .await
}

async fn presigned_put_request(
    driver: &dyn aster_drive_storage::StorageDriver,
    temp_key: &str,
) -> Result<(aster_drive_storage::PresignedUploadRequest, bool)> {
    let presigned_driver = driver
        .extensions()
        .presigned_upload
        .ok_or_else(|| AsterError::storage_driver_error("presigned PUT not supported by driver"))?;
    let request = presigned_driver
        .presigned_put_request(temp_key, std::time::Duration::from_secs(HOUR_SECS))
        .await?
        .ok_or_else(|| AsterError::storage_driver_error("presigned PUT not supported by driver"))?;
    Ok((
        request,
        presigned_driver.presigned_single_put_requires_etag(),
    ))
}
