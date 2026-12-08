//! 分片上传阶段。
//!
//! 这里处理两类“已经进入分片模式”的 session：
//! - 服务端按 offset 写入预分配 staging file，再幂等登记数据库 receipt
//! - 服务端 relay 到 object-storage multipart，并把 ETag 记入 upload_session_parts
//!
//! offset-staging 的提交边界是：先 `sync_data` 内容，再在只包含 SQL 的短 DB 事务中登记
//! receipt/增加 `received_count`。receipt 是唯一 completion index；重试只需校验旧 receipt，
//! 不会再次写文件或重复计数。

use aster_forge_db::transaction;
use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use tokio::io::AsyncWriteExt;

#[cfg(debug_assertions)]
use std::sync::{LazyLock, Mutex as StdMutex};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{upload_session_part_repo, upload_session_repo};
use crate::errors::{
    AsterError, MapAsterErr, Result, chunk_upload_error_with_code, payload_too_large_with_code,
    validation_error_with_code,
};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::upload::cleanup::run_upload_stage_operation;
use crate::services::files::upload::ingest::staging;
use crate::services::files::upload::session::kind::resolve_upload_session_kind;
use crate::services::files::upload::session::responses::ChunkUploadResponse;
use crate::services::files::upload::session::scope::{
    load_upload_session, personal_scope, team_scope,
};
use crate::services::files::upload::session::shared::{
    expected_chunk_size_for_upload, upload_session_chunk_unavailable_error,
};
use crate::services::files::upload::temp_layout;
use aster_drive_model::entities::upload_session;
use aster_drive_model::types::UploadSessionStatus;
use aster_forge_utils::numbers::usize_to_i64;
use aster_forge_utils::paths;

const RELAY_STREAM_PIPE_BUFFER_SIZE: usize = 64 * 1024;

#[cfg(debug_assertions)]
static STAGING_WRITE_TEST_HOOKS: LazyLock<
    StdMutex<
        std::collections::HashMap<String, std::sync::Arc<test_support::StagingWriteTestHookState>>,
    >,
> = LazyLock::new(|| StdMutex::new(std::collections::HashMap::new()));

struct LocalChunkWriteLock {
    file: std::fs::File,
}

fn relay_multipart_fields(session: &upload_session::Model) -> Result<(&str, &str)> {
    let temp_key = session.object_temp_key.as_deref().ok_or_else(|| {
        crate::errors::upload_assembly_error_with_code(
            ApiErrorCode::UploadSessionCorrupted,
            "relay multipart session is missing object_temp_key",
        )
    })?;
    let multipart_id = session.object_multipart_id.as_deref().ok_or_else(|| {
        crate::errors::upload_assembly_error_with_code(
            ApiErrorCode::UploadSessionCorrupted,
            "relay multipart session is missing object_multipart_id",
        )
    })?;
    Ok((temp_key, multipart_id))
}

impl Drop for LocalChunkWriteLock {
    fn drop(&mut self) {
        if let Err(error) = aster_fs::FileExt::unlock(&self.file) {
            tracing::warn!("failed to unlock local chunk write lock: {error}");
        }
    }
}

async fn acquire_local_chunk_write_lock(
    chunk_dir: &str,
    upload_id: &str,
    chunk_number: i32,
) -> Result<LocalChunkWriteLock> {
    let lock_path = paths::join_path(chunk_dir, &format!(".chunk_{chunk_number}.lock"));
    let upload_id = upload_id.to_string();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| {
                chunk_upload_error_with_code(
                    ApiErrorCode::UploadChunkPersistFailed,
                    format!("open chunk write lock for upload {upload_id}: {error}"),
                )
            })?;
        aster_fs::FileExt::lock(&file).map_err(|error| {
            chunk_upload_error_with_code(
                ApiErrorCode::UploadChunkPersistFailed,
                format!("lock chunk write for upload {upload_id}: {error}"),
            )
        })?;
        Ok(LocalChunkWriteLock { file })
    })
    .await
    .map_err(|error| {
        chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkPersistFailed,
            format!("chunk write lock task failed: {error}"),
        )
    })?
}

async fn increment_session_received_count<C: sea_orm::ConnectionTrait>(
    db: &C,
    upload_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    if upload_session_repo::increment_received_count_if_uploading(db, upload_id, now).await? {
        return Ok(());
    }

    // 计数自增失败不代表数据库坏了，更常见的是 session 状态已经不再允许继续上传。
    // 回读最新 session 后返回更准确的业务错误，避免客户端只看到模糊的 DB 失败。
    match upload_session_repo::find_by_id(db, upload_id).await {
        Ok(session) => Err(upload_session_chunk_unavailable_error(&session)),
        Err(error) => Err(error),
    }
}

async fn record_staged_chunk_receipt<C: sea_orm::ConnectionTrait>(
    db: &C,
    upload_id: &str,
    chunk_number: i32,
    expected_size: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let inserted = upload_session_part_repo::insert_part_if_missing(
        db,
        upload_id,
        chunk_number + 1,
        staging::chunk_receipt_etag(),
        expected_size,
        now,
    )
    .await?;

    if inserted {
        increment_session_received_count(db, upload_id, now).await?;
        return Ok(true);
    }

    let receipt =
        upload_session_part_repo::find_by_upload_and_part(db, upload_id, chunk_number + 1)
            .await?
            .ok_or_else(|| {
                chunk_upload_error_with_code(
                    ApiErrorCode::UploadChunkPersistFailed,
                    format!("local chunk receipt disappeared for chunk {chunk_number}"),
                )
            })?;
    if receipt.etag != staging::chunk_receipt_etag() || receipt.size != expected_size {
        return Err(chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkPersistFailed,
            format!("local chunk receipt is corrupted for chunk {chunk_number}"),
        ));
    }
    let session = upload_session_repo::find_by_id(db, upload_id).await?;
    if session.status != UploadSessionStatus::Uploading {
        return Err(upload_session_chunk_unavailable_error(&session));
    }
    Ok(false)
}

async fn has_staged_chunk_receipt(
    db: &impl sea_orm::ConnectionTrait,
    upload_id: &str,
    chunk_number: i32,
    expected_size: i64,
) -> Result<bool> {
    let Some(receipt) =
        upload_session_part_repo::find_by_upload_and_part(db, upload_id, chunk_number + 1).await?
    else {
        return Ok(false);
    };
    if receipt.etag != staging::chunk_receipt_etag() || receipt.size != expected_size {
        return Err(chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkPersistFailed,
            format!("local chunk receipt is corrupted for chunk {chunk_number}"),
        ));
    }
    Ok(true)
}

async fn write_chunk_to_staging_file(
    state: &PrimaryAppState,
    session: &upload_session::Model,
    chunk_number: i32,
    data: &[u8],
) -> Result<()> {
    let mut file = staging::open_for_chunk_write(state, session, chunk_number).await?;
    file.write_all(data)
        .await
        .map_aster_err_ctx("write chunk staging range", |message| {
            chunk_upload_error_with_code(ApiErrorCode::UploadChunkPersistFailed, message)
        })?;
    file.sync_data()
        .await
        .map_aster_err_ctx("sync chunk staging range", |message| {
            chunk_upload_error_with_code(ApiErrorCode::UploadChunkPersistFailed, message)
        })?;
    Ok(())
}

async fn commit_staged_chunk_receipt(
    state: &PrimaryAppState,
    upload_id: &str,
    chunk_number: i32,
    expected_size: i64,
) -> Result<()> {
    // 文件同步在事务外完成；SQLite writer lock 只覆盖这组短 SQL。
    let txn = transaction::begin(state.writer_db()).await?;
    record_staged_chunk_receipt(
        &txn,
        upload_id,
        chunk_number,
        expected_size,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?,
    )
    .await?;
    transaction::commit(txn).await?;
    Ok(())
}

fn chunk_body_read_failed() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::UploadRequestBodyReadFailed,
        "failed to read request body",
    )
}

fn chunk_body_size_mismatch(chunk_number: i32, expected_size: i64, actual_size: i64) -> AsterError {
    chunk_upload_error_with_code(
        ApiErrorCode::UploadChunkSizeMismatch,
        format!("chunk {chunk_number} size mismatch: expected {expected_size}, got {actual_size}"),
    )
}

fn chunk_body_too_large(chunk_number: i32, expected_size: i64) -> AsterError {
    payload_too_large_with_code(
        ApiErrorCode::UploadChunkTooLarge,
        format!("chunk {chunk_number} exceeds expected size {expected_size}"),
    )
}

fn chunk_body_size_overflow() -> AsterError {
    payload_too_large_with_code(
        ApiErrorCode::UploadChunkSizeOverflow,
        "chunk body size exceeds supported range",
    )
}

fn add_chunk_body_len(current: i64, chunk_len: usize) -> Result<i64> {
    current
        .checked_add(usize_to_i64(chunk_len, "chunk body part length")?)
        .ok_or_else(chunk_body_size_overflow)
}

fn ensure_chunk_body_not_too_large(
    actual_size: i64,
    expected_size: i64,
    chunk_number: i32,
) -> Result<()> {
    if actual_size > expected_size {
        return Err(chunk_body_too_large(chunk_number, expected_size));
    }
    Ok(())
}

fn ensure_chunk_body_exact_size(
    actual_size: i64,
    expected_size: i64,
    chunk_number: i32,
) -> Result<()> {
    if actual_size != expected_size {
        return Err(chunk_body_size_mismatch(
            chunk_number,
            expected_size,
            actual_size,
        ));
    }
    Ok(())
}

async fn drain_chunk_payload_exact_size(
    payload: &mut actix_web::dev::Payload,
    expected_size: i64,
    chunk_number: i32,
) -> Result<()> {
    let mut size = 0i64;
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_aster_err_with(chunk_body_read_failed)?;
        size = add_chunk_body_len(size, chunk.len())?;
        ensure_chunk_body_not_too_large(size, expected_size, chunk_number)?;
    }
    ensure_chunk_body_exact_size(size, expected_size, chunk_number)
}

async fn write_chunk_payload_to_staging_file(
    state: &PrimaryAppState,
    session: &upload_session::Model,
    chunk_number: i32,
    payload: &mut actix_web::dev::Payload,
    expected_size: i64,
) -> Result<()> {
    use tokio::io::BufWriter;

    let file = staging::open_for_chunk_write(state, session, chunk_number).await?;
    let mut file = BufWriter::new(file);
    let mut size = 0i64;

    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_aster_err_with(chunk_body_read_failed)?;
        size = add_chunk_body_len(size, chunk.len())?;
        ensure_chunk_body_not_too_large(size, expected_size, chunk_number)?;
        file.write_all(&chunk)
            .await
            .map_aster_err_ctx("write chunk staging range", |message| {
                chunk_upload_error_with_code(ApiErrorCode::UploadChunkPersistFailed, message)
            })?;
    }

    ensure_chunk_body_exact_size(size, expected_size, chunk_number)?;
    file.flush()
        .await
        .map_aster_err_ctx("flush chunk staging range", |message| {
            chunk_upload_error_with_code(ApiErrorCode::UploadChunkPersistFailed, message)
        })?;
    file.get_ref()
        .sync_data()
        .await
        .map_aster_err_ctx("sync chunk staging range", |message| {
            chunk_upload_error_with_code(ApiErrorCode::UploadChunkPersistFailed, message)
        })?;
    Ok(())
}

async fn pipe_payload_to_writer(
    mut payload: actix_web::dev::Payload,
    mut writer: tokio::io::DuplexStream,
    expected_size: i64,
    chunk_number: i32,
) -> Result<()> {
    let write_result = async {
        let mut size = 0i64;
        while let Some(chunk) = payload.next().await {
            let chunk = chunk.map_aster_err_with(chunk_body_read_failed)?;
            size = add_chunk_body_len(size, chunk.len())?;
            ensure_chunk_body_not_too_large(size, expected_size, chunk_number)?;
            writer
                .write_all(&chunk)
                .await
                .map_aster_err_ctx("stream relay chunk", |message| {
                    chunk_upload_error_with_code(ApiErrorCode::UploadChunkRelayFailed, message)
                })?;
        }
        ensure_chunk_body_exact_size(size, expected_size, chunk_number)?;
        writer
            .shutdown()
            .await
            .map_aster_err_ctx("finish relay chunk stream", |message| {
                chunk_upload_error_with_code(ApiErrorCode::UploadChunkRelayFailed, message)
            })?;
        Ok::<(), AsterError>(())
    }
    .await;

    drop(writer);
    write_result
}

async fn upload_multipart_part_payload(
    multipart: &(dyn aster_drive_storage::MultipartStorageDriver + Send + Sync),
    temp_key: &str,
    multipart_id: &str,
    object_part_number: i32,
    payload: actix_web::dev::Payload,
    expected_size: i64,
    chunk_number: i32,
) -> Result<String> {
    let (reader, writer) = tokio::io::duplex(RELAY_STREAM_PIPE_BUFFER_SIZE);
    let writer_future = pipe_payload_to_writer(payload, writer, expected_size, chunk_number);
    let upload_future = multipart.upload_multipart_part_reader(
        temp_key,
        multipart_id,
        object_part_number,
        Box::new(reader),
        expected_size,
    );
    tokio::pin!(upload_future);
    tokio::pin!(writer_future);

    tokio::select! {
        upload_result = &mut upload_future => {
            let writer_result = writer_future.await;
            prioritize_multipart_part_results(upload_result.map_err(Into::into), writer_result)
        }
        writer_result = &mut writer_future => {
            if let Err(writer_error) = writer_result {
                if is_chunk_payload_error(&writer_error) {
                    // Payload validation/read failures are authoritative. Dropping upload_future
                    // cancels the provider request instead of waiting for it to observe EOF.
                    return Err(writer_error);
                }

                let upload_result = upload_future.await;
                return prioritize_multipart_part_results(
                    upload_result.map_err(Into::into),
                    Err(writer_error),
                );
            }

            let upload_result = upload_future.await;
            prioritize_multipart_part_results(upload_result.map_err(Into::into), Ok(()))
        }
    }
}

fn is_chunk_payload_error(error: &AsterError) -> bool {
    let api_code = error.api_error_code_override();
    matches!(
        api_code,
        Some(
            ApiErrorCode::UploadChunkTooLarge
                | ApiErrorCode::UploadChunkSizeMismatch
                | ApiErrorCode::UploadChunkSizeOverflow
                | ApiErrorCode::UploadRequestBodyReadFailed
        )
    )
}

fn prioritize_multipart_part_results(
    upload_result: Result<String>,
    writer_result: Result<()>,
) -> Result<String> {
    match (upload_result, writer_result) {
        (Ok(etag), Ok(())) => Ok(etag),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(upload_error), Err(writer_error)) => {
            if is_chunk_payload_error(&writer_error) {
                Err(writer_error)
            } else {
                Err(upload_error)
            }
        }
    }
}

async fn upload_chunk_impl(
    state: &PrimaryAppState,
    session: upload_session::Model,
    chunk_number: i32,
    data: Bytes,
) -> Result<ChunkUploadResponse> {
    let db = state.writer_db();
    let upload_id = session.id.as_str();
    tracing::debug!(
        upload_id,
        chunk_number,
        chunk_size = data.len(),
        status = ?session.status,
        total_chunks = session.total_chunks,
        "handling upload chunk"
    );
    if session.status != UploadSessionStatus::Uploading {
        return Err(upload_session_chunk_unavailable_error(&session));
    }
    if session.expires_at
        < state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?
    {
        return Err(AsterError::upload_session_expired("session expired"));
    }
    if chunk_number < 0 || chunk_number >= session.total_chunks {
        return Err(validation_error_with_code(
            ApiErrorCode::UploadChunkNumberOutOfRange,
            format!(
                "chunk_number {} out of range [0, {})",
                chunk_number, session.total_chunks
            ),
        ));
    }

    let expected_size = expected_chunk_size_for_upload(&session, chunk_number)?;
    let session_kind = resolve_upload_session_kind(&session)?;
    if matches!(
        session_kind,
        aster_drive_model::types::UploadSessionKind::ProviderPresignedSingle
            | aster_drive_model::types::UploadSessionKind::ProviderPresignedMultipart
            | aster_drive_model::types::UploadSessionKind::RemotePresignedSingle
            | aster_drive_model::types::UploadSessionKind::RemotePresignedMultipart
    ) {
        return Err(crate::errors::upload_assembly_error_with_code(
            ApiErrorCode::UploadSessionCorrupted,
            "presigned upload sessions do not accept server chunk PUT",
        ));
    }
    let data_len = usize_to_i64(data.len(), "chunk data length")?;
    if data_len != expected_size {
        return Err(chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkSizeMismatch,
            format!("chunk {chunk_number} size mismatch: expected {expected_size}, got {data_len}"),
        ));
    }

    if session_kind == aster_drive_model::types::UploadSessionKind::ProviderRelayResumable {
        return crate::services::files::upload::ingest::provider_relay::upload_bytes(
            state,
            session,
            chunk_number,
            data,
        )
        .await;
    }

    if matches!(
        session_kind,
        aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart
            | aster_drive_model::types::UploadSessionKind::RemoteRelayMultipart
    ) {
        let (temp_key, multipart_id) = relay_multipart_fields(&session)?;
        let object_part_number = chunk_number + 1;

        // relay multipart 下，先 claim part 再上传到对象存储。
        // 否则并发重试会把同一个 part 号重复上传，最后谁的 ETag 留库就会变得不确定。
        if !upload_session_part_repo::try_claim_part(
            db,
            upload_id,
            object_part_number,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "an upload session transaction",
                ))?,
        )
        .await?
        {
            let updated = upload_session_repo::find_by_id(db, upload_id).await?;
            tracing::debug!(
                upload_id,
                chunk_number,
                part_number = object_part_number,
                received_count = updated.received_count,
                total_chunks = updated.total_chunks,
                "skipping already claimed relay multipart part"
            );
            return Ok(ChunkUploadResponse {
                received_count: updated.received_count,
                total_chunks: updated.total_chunks,
            });
        }

        let policy = state
            .policy_snapshot()
            .get_policy_or_err(session.policy_id)?;
        let multipart = state.driver_registry().get_multipart_driver(&policy)?;
        let etag = match multipart
            .upload_multipart_part_bytes(temp_key, multipart_id, object_part_number, data)
            .await
        {
            Ok(etag) => etag,
            Err(err) => {
                if let Err(cleanup_err) = upload_session_part_repo::delete_by_upload_and_part(
                    db,
                    upload_id,
                    object_part_number,
                )
                .await
                {
                    tracing::warn!(
                        upload_id,
                        part_number = object_part_number,
                        "failed to release relay multipart part claim after upload error: {cleanup_err}"
                    );
                }
                return Err(err.into());
            }
        };

        let txn = transaction::begin(db).await?;
        let finalize_result = async {
            // 对象存储 part 上传成功以后，必须把 part 元数据和 received_count 放在同一事务里提交；
            // 否则 complete 阶段会看到“不完整的 part 清单”。
            upload_session_part_repo::upsert_part(
                &txn,
                upload_id,
                object_part_number,
                &etag,
                data_len,
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"),
                )?,
            )
            .await?;
            increment_session_received_count(
                &txn,
                upload_id,
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"),
                )?,
            )
            .await?;
            transaction::commit(txn).await?;
            Ok::<(), AsterError>(())
        }
        .await;

        if let Err(err) = finalize_result {
            if let Err(cleanup_err) = upload_session_part_repo::delete_by_upload_and_part(
                db,
                upload_id,
                object_part_number,
            )
            .await
            {
                tracing::warn!(
                    upload_id,
                    part_number = object_part_number,
                    "failed to release relay multipart part claim after DB finalize error: {cleanup_err}"
                );
            }
            return Err(err);
        }

        let updated = upload_session_repo::find_by_id(db, upload_id).await?;
        tracing::debug!(
            upload_id,
            chunk_number,
            part_number = object_part_number,
            received_count = updated.received_count,
            total_chunks = updated.total_chunks,
            "stored relay multipart chunk"
        );
        return Ok(ChunkUploadResponse {
            received_count: updated.received_count,
            total_chunks: updated.total_chunks,
        });
    }

    let chunk_dir = temp_layout::session_dir(&state.config().server.upload_temp_dir, upload_id);

    if matches!(
        session_kind,
        aster_drive_model::types::UploadSessionKind::OffsetStaging
            | aster_drive_model::types::UploadSessionKind::StreamStaging
    ) {
        staging::ensure_reservations_recovered(state).await?;
        #[cfg(debug_assertions)]
        test_support::rendezvous_before_staging_write_lock(upload_id).await;
        let _chunk_write_lock =
            acquire_local_chunk_write_lock(&chunk_dir, upload_id, chunk_number).await?;
        #[cfg(debug_assertions)]
        let _staging_write_test_guard =
            test_support::enter_staging_write_critical_section(upload_id).await;
        if has_staged_chunk_receipt(db, upload_id, chunk_number, expected_size).await? {
            let updated = upload_session_repo::find_by_id(db, upload_id).await?;
            if updated.status != UploadSessionStatus::Uploading {
                return Err(upload_session_chunk_unavailable_error(&updated));
            }
            tracing::debug!(
                upload_id,
                chunk_number,
                received_count = updated.received_count,
                total_chunks = updated.total_chunks,
                "skipping already uploaded staged chunk"
            );
            return Ok(ChunkUploadResponse {
                received_count: updated.received_count,
                total_chunks: updated.total_chunks,
            });
        }

        write_chunk_to_staging_file(state, &session, chunk_number, data.as_ref()).await?;
        commit_staged_chunk_receipt(state, upload_id, chunk_number, expected_size).await?;

        let updated = upload_session_repo::find_by_id(db, upload_id).await?;
        tracing::debug!(
            upload_id,
            chunk_number,
            received_count = updated.received_count,
            total_chunks = updated.total_chunks,
            "stored upload chunk in staging file"
        );
        return Ok(ChunkUploadResponse {
            received_count: updated.received_count,
            total_chunks: updated.total_chunks,
        });
    }

    Err(crate::errors::upload_assembly_error_with_code(
        ApiErrorCode::UploadSessionCorrupted,
        format!(
            "session kind {} does not accept server chunk PUT",
            session_kind.as_str()
        ),
    ))
}

async fn upload_chunk_payload_impl(
    state: &PrimaryAppState,
    session: upload_session::Model,
    chunk_number: i32,
    payload: actix_web::dev::Payload,
) -> Result<ChunkUploadResponse> {
    tracing::debug!(
        upload_id = %session.id,
        chunk_number,
        status = ?session.status,
        total_chunks = session.total_chunks,
        "handling upload chunk stream"
    );
    if session.status != UploadSessionStatus::Uploading {
        return Err(upload_session_chunk_unavailable_error(&session));
    }
    if session.expires_at
        < state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?
    {
        return Err(AsterError::upload_session_expired("session expired"));
    }
    if chunk_number < 0 || chunk_number >= session.total_chunks {
        return Err(validation_error_with_code(
            ApiErrorCode::UploadChunkNumberOutOfRange,
            format!(
                "chunk_number {} out of range [0, {})",
                chunk_number, session.total_chunks
            ),
        ));
    }

    let expected_size = expected_chunk_size_for_upload(&session, chunk_number)?;
    let session_kind = resolve_upload_session_kind(&session)?;
    if matches!(
        session_kind,
        aster_drive_model::types::UploadSessionKind::ProviderPresignedSingle
            | aster_drive_model::types::UploadSessionKind::ProviderPresignedMultipart
            | aster_drive_model::types::UploadSessionKind::RemotePresignedSingle
            | aster_drive_model::types::UploadSessionKind::RemotePresignedMultipart
    ) {
        return Err(crate::errors::upload_assembly_error_with_code(
            ApiErrorCode::UploadSessionCorrupted,
            "presigned upload sessions do not accept server chunk PUT",
        ));
    }

    let db = state.writer_db();
    let upload_id = session.id.clone();
    let (mut payload, transfer_completion) = crate::storage::transfer_metrics::payload_deferred(
        payload,
        state.metrics().clone(),
        aster_drive_metrics::TransferLabels {
            direction: aster_drive_metrics::TransferDirection::Ingress,
            source: aster_drive_metrics::TransferSource::File,
            mode: match session_kind {
                aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart
                | aster_drive_model::types::UploadSessionKind::RemoteRelayMultipart => {
                    aster_drive_metrics::TransferMode::Multipart
                }
                aster_drive_model::types::UploadSessionKind::ProviderRelayResumable => {
                    aster_drive_metrics::TransferMode::Resumable
                }
                _ => aster_drive_metrics::TransferMode::Chunked,
            },
        },
    );
    let result = async {
        if session_kind == aster_drive_model::types::UploadSessionKind::ProviderRelayResumable {
            return crate::services::files::upload::ingest::provider_relay::upload_payload(
                state,
                session,
                chunk_number,
                payload,
            )
            .await;
        }

        if matches!(
            session_kind,
            aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart
                | aster_drive_model::types::UploadSessionKind::RemoteRelayMultipart
        ) {
            let (temp_key, multipart_id) = relay_multipart_fields(&session)?;
            let object_part_number = chunk_number + 1;

            if !upload_session_part_repo::try_claim_part(db, &upload_id, object_part_number, state.forge_stores.clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"))?).await? {
                drain_chunk_payload_exact_size(&mut payload, expected_size, chunk_number).await?;
                let updated = upload_session_repo::find_by_id(db, &upload_id).await?;
                tracing::debug!(
                    upload_id,
                    chunk_number,
                    part_number = object_part_number,
                    received_count = updated.received_count,
                    total_chunks = updated.total_chunks,
                    "skipping already claimed relay multipart part"
                );
                return Ok(ChunkUploadResponse {
                    received_count: updated.received_count,
                    total_chunks: updated.total_chunks,
                });
            }

            let policy = state
                .policy_snapshot()
                .get_policy_or_err(session.policy_id)?;
            let multipart = state.driver_registry().get_multipart_driver(&policy)?;
            let etag = match upload_multipart_part_payload(
                multipart.as_ref(),
                temp_key,
                multipart_id,
                object_part_number,
                payload,
                expected_size,
                chunk_number,
            )
            .await
            {
                Ok(etag) => etag,
                Err(err) => {
                    if let Err(cleanup_err) = upload_session_part_repo::delete_by_upload_and_part(
                        db,
                        &upload_id,
                        object_part_number,
                    )
                    .await
                    {
                        tracing::warn!(
                            upload_id,
                            part_number = object_part_number,
                            "failed to release relay multipart part claim after upload error: {cleanup_err}"
                        );
                    }
                    return Err(err);
                }
            };

            let txn = transaction::begin(db).await?;
            let finalize_result = async {
                upload_session_part_repo::upsert_part(
                    &txn,
                    &upload_id,
                    object_part_number,
                    &etag,
                    expected_size, state.forge_stores.clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"))?,
                )
                .await?;
                increment_session_received_count(&txn, &upload_id, state.forge_stores.clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"))?).await?;
                transaction::commit(txn).await?;
                Ok::<(), AsterError>(())
            }
            .await;

            if let Err(err) = finalize_result {
                if let Err(cleanup_err) = upload_session_part_repo::delete_by_upload_and_part(
                    db,
                    &upload_id,
                    object_part_number,
                )
                .await
                {
                    tracing::warn!(
                        upload_id,
                        part_number = object_part_number,
                        "failed to release relay multipart part claim after DB finalize error: {cleanup_err}"
                    );
                }
                return Err(err);
            }

            let updated = upload_session_repo::find_by_id(db, &upload_id).await?;
            tracing::debug!(
                upload_id,
                chunk_number,
                part_number = object_part_number,
                received_count = updated.received_count,
                total_chunks = updated.total_chunks,
                "stored relay multipart chunk"
            );
            return Ok(ChunkUploadResponse {
                received_count: updated.received_count,
                total_chunks: updated.total_chunks,
            });
        }

        let chunk_dir = temp_layout::session_dir(&state.config().server.upload_temp_dir, &upload_id);

        if matches!(
            session_kind,
            aster_drive_model::types::UploadSessionKind::OffsetStaging
                | aster_drive_model::types::UploadSessionKind::StreamStaging
        ) {
            staging::ensure_reservations_recovered(state).await?;
            #[cfg(debug_assertions)]
            test_support::rendezvous_before_staging_write_lock(&upload_id).await;
            let _chunk_write_lock =
                acquire_local_chunk_write_lock(&chunk_dir, &upload_id, chunk_number).await?;
            #[cfg(debug_assertions)]
            let _staging_write_test_guard =
                test_support::enter_staging_write_critical_section(&upload_id).await;
            if has_staged_chunk_receipt(db, &upload_id, chunk_number, expected_size).await? {
                drain_chunk_payload_exact_size(&mut payload, expected_size, chunk_number).await?;
                let updated = upload_session_repo::find_by_id(db, &upload_id).await?;
                if updated.status != UploadSessionStatus::Uploading {
                    return Err(upload_session_chunk_unavailable_error(&updated));
                }
                tracing::debug!(
                    upload_id,
                    chunk_number,
                    received_count = updated.received_count,
                    total_chunks = updated.total_chunks,
                    "skipping already uploaded staged chunk"
                );
                return Ok(ChunkUploadResponse {
                    received_count: updated.received_count,
                    total_chunks: updated.total_chunks,
                });
            }

            write_chunk_payload_to_staging_file(
                state,
                &session,
                chunk_number,
                &mut payload,
                expected_size,
            )
            .await?;
            commit_staged_chunk_receipt(state, &upload_id, chunk_number, expected_size).await?;

            let updated = upload_session_repo::find_by_id(db, &upload_id).await?;
            tracing::debug!(
                upload_id,
                chunk_number,
                received_count = updated.received_count,
                total_chunks = updated.total_chunks,
                "stored upload chunk stream in staging file"
            );
            return Ok(ChunkUploadResponse {
                received_count: updated.received_count,
                total_chunks: updated.total_chunks,
            });
        }

        Err(crate::errors::upload_assembly_error_with_code(
            ApiErrorCode::UploadSessionCorrupted,
            format!(
                "session kind {} does not accept server chunk PUT",
                session_kind.as_str()
            ),
        ))
    }.await;
    transfer_completion.finish(if result.is_ok() {
        aster_drive_metrics::TransferOutcome::Success
    } else {
        aster_drive_metrics::TransferOutcome::Failure
    });
    result
}

/// 上传单个分片
pub async fn upload_chunk(
    state: &PrimaryAppState,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    data: &[u8],
) -> Result<ChunkUploadResponse> {
    let session =
        load_upload_session(state, state.writer_db(), personal_scope(user_id), upload_id).await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_impl(
            state,
            session.clone(),
            chunk_number,
            Bytes::copy_from_slice(data),
        ),
    )
    .await
}

/// 上传单个分片，接收 HTTP body 已持有的 `Bytes`，避免 relay multipart 再复制一份大块数据。
pub async fn upload_chunk_bytes(
    state: &PrimaryAppState,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    data: Bytes,
) -> Result<ChunkUploadResponse> {
    let session =
        load_upload_session(state, state.writer_db(), personal_scope(user_id), upload_id).await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_impl(state, session.clone(), chunk_number, data),
    )
    .await
}

/// 上传单个分片，从 HTTP body 的 `Payload` 流式读取，避免在内存中整块缓冲后再复制。
pub async fn upload_chunk_payload(
    state: &PrimaryAppState,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    payload: actix_web::web::Payload,
) -> Result<ChunkUploadResponse> {
    let session =
        load_upload_session(state, state.writer_db(), personal_scope(user_id), upload_id).await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_payload_impl(state, session.clone(), chunk_number, payload.into_inner()),
    )
    .await
}

/// 团队空间上传单个分片，加载走团队 scope，其余语义与 [`upload_chunk`] 一致。
pub async fn upload_chunk_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    data: &[u8],
) -> Result<ChunkUploadResponse> {
    let session = load_upload_session(
        state,
        state.writer_db(),
        team_scope(team_id, user_id),
        upload_id,
    )
    .await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_impl(
            state,
            session.clone(),
            chunk_number,
            Bytes::copy_from_slice(data),
        ),
    )
    .await
}

/// 团队空间上传单个分片，接收 HTTP body 已持有的 `Bytes`，其余语义与 [`upload_chunk_bytes`] 一致。
pub async fn upload_chunk_bytes_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    data: Bytes,
) -> Result<ChunkUploadResponse> {
    let session = load_upload_session(
        state,
        state.writer_db(),
        team_scope(team_id, user_id),
        upload_id,
    )
    .await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_impl(state, session.clone(), chunk_number, data),
    )
    .await
}

/// 团队空间上传单个分片，从 `Payload` 流式读取 body，其余语义与 [`upload_chunk_payload`] 一致。
pub async fn upload_chunk_payload_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    upload_id: &str,
    chunk_number: i32,
    user_id: i64,
    payload: actix_web::web::Payload,
) -> Result<ChunkUploadResponse> {
    let session = load_upload_session(
        state,
        state.writer_db(),
        team_scope(team_id, user_id),
        upload_id,
    )
    .await?;
    run_upload_stage_operation(
        state,
        &session,
        upload_chunk_payload_impl(state, session.clone(), chunk_number, payload.into_inner()),
    )
    .await
}

#[cfg(debug_assertions)]
pub mod test_support {
    //! Debug-only synchronization hooks for upload integration tests.
    //!
    //! Integration tests compile this crate as a dependency, so `cfg(test)` is not visible here.
    //! Release builds omit the hooks entirely.

    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use tokio::sync::Barrier;

    use super::STAGING_WRITE_TEST_HOOKS;

    pub(super) struct StagingWriteTestHookState {
        mode: StagingWriteTestHookMode,
    }

    enum StagingWriteTestHookMode {
        Rendezvous(Arc<Barrier>),
        ObserveExclusive(Arc<ExclusiveObservation>),
    }

    struct ExclusiveObservation {
        entry_barrier: Barrier,
        entry_count: AtomicUsize,
        active: AtomicUsize,
        overlap_observed: AtomicBool,
    }

    /// RAII handle returned when a hook is installed; dropping it deregisters the hook
    /// for the upload id, unless a newer hook was installed in the meantime.
    pub struct StagingWriteTestHook {
        upload_id: String,
        state: Arc<StagingWriteTestHookState>,
    }

    impl StagingWriteTestHook {
        /// Whether any two staging writes overlapped in the observed critical section.
        /// Always `false` in rendezvous mode.
        pub fn overlap_observed(&self) -> bool {
            match &self.state.mode {
                StagingWriteTestHookMode::Rendezvous(_) => false,
                StagingWriteTestHookMode::ObserveExclusive(observation) => {
                    observation.overlap_observed.load(Ordering::SeqCst)
                }
            }
        }

        /// Number of times the staging write path reached the pre-lock rendezvous point.
        /// Always `0` in rendezvous mode.
        pub fn entry_count(&self) -> usize {
            match &self.state.mode {
                StagingWriteTestHookMode::Rendezvous(_) => 0,
                StagingWriteTestHookMode::ObserveExclusive(observation) => {
                    observation.entry_count.load(Ordering::SeqCst)
                }
            }
        }
    }

    impl Drop for StagingWriteTestHook {
        fn drop(&mut self) {
            let mut hooks = STAGING_WRITE_TEST_HOOKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if hooks
                .get(&self.upload_id)
                .is_some_and(|registered| Arc::ptr_eq(registered, &self.state))
            {
                hooks.remove(&self.upload_id);
            }
        }
    }

    /// Block `participants` concurrent chunk writes at the hook point until all arrive,
    /// forcing interleaved writes to distinct chunks of the same upload.
    pub fn install_distinct_chunk_rendezvous(
        upload_id: &str,
        participants: usize,
    ) -> StagingWriteTestHook {
        install_hook(
            upload_id,
            StagingWriteTestHookMode::Rendezvous(Arc::new(Barrier::new(participants))),
        )
    }

    /// Record whether two writers ever enter the staging-write critical section for the
    /// same chunk at once; expected to stay exclusive while the write lock is held.
    pub fn install_same_chunk_exclusion_observer(upload_id: &str) -> StagingWriteTestHook {
        install_hook(
            upload_id,
            StagingWriteTestHookMode::ObserveExclusive(Arc::new(ExclusiveObservation {
                entry_barrier: Barrier::new(2),
                entry_count: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                overlap_observed: AtomicBool::new(false),
            })),
        )
    }

    fn install_hook(upload_id: &str, mode: StagingWriteTestHookMode) -> StagingWriteTestHook {
        let state = Arc::new(StagingWriteTestHookState { mode });
        STAGING_WRITE_TEST_HOOKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(upload_id.to_string(), Arc::clone(&state));
        StagingWriteTestHook {
            upload_id: upload_id.to_string(),
            state,
        }
    }

    pub(super) struct StagingWriteTestGuard {
        exclusive: Option<Arc<ExclusiveObservation>>,
    }

    impl Drop for StagingWriteTestGuard {
        fn drop(&mut self) {
            if let Some(observation) = &self.exclusive {
                observation.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    pub(super) async fn enter_staging_write_critical_section(
        upload_id: &str,
    ) -> StagingWriteTestGuard {
        let hook = STAGING_WRITE_TEST_HOOKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(upload_id)
            .cloned();
        let Some(hook) = hook else {
            return StagingWriteTestGuard { exclusive: None };
        };

        match &hook.mode {
            StagingWriteTestHookMode::Rendezvous(barrier) => {
                barrier.wait().await;
                StagingWriteTestGuard { exclusive: None }
            }
            StagingWriteTestHookMode::ObserveExclusive(observation) => {
                let previous = observation.active.fetch_add(1, Ordering::SeqCst);
                if previous > 0 {
                    observation.overlap_observed.store(true, Ordering::SeqCst);
                }
                StagingWriteTestGuard {
                    exclusive: Some(Arc::clone(observation)),
                }
            }
        }
    }

    pub(super) async fn rendezvous_before_staging_write_lock(upload_id: &str) {
        let hook = STAGING_WRITE_TEST_HOOKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(upload_id)
            .cloned();
        let Some(hook) = hook else {
            return;
        };
        let StagingWriteTestHookMode::ObserveExclusive(observation) = &hook.mode else {
            return;
        };
        observation.entry_count.fetch_add(1, Ordering::SeqCst);
        observation.entry_barrier.wait().await;
    }

    /// Re-export the preallocated offset staging file path for a session temp dir,
    /// so integration tests can read or truncate the file directly.
    pub fn offset_staging_file_path(upload_temp_dir: &str, upload_id: &str) -> String {
        crate::services::files::upload::ingest::staging::file_path_in_upload_temp_dir(
            upload_temp_dir,
            upload_id,
        )
    }

    /// Marker ETag stamped on every offset-staging chunk receipt, letting tests assert
    /// or fabricate receipt rows without duplicating the constant.
    pub fn offset_staging_receipt_etag() -> &'static str {
        crate::services::files::upload::ingest::staging::chunk_receipt_etag()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::FromRequest;
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use std::time::Duration;

    /// Build an upload-session fixture with required placement bindings and the state under test.
    fn relay_session(
        object_temp_key: Option<&str>,
        object_multipart_id: Option<&str>,
    ) -> upload_session::Model {
        let now = SystemClock.now();
        upload_session::Model {
            id: "chunk-test".to_string(),
            user_id: 1,
            team_id: None,
            frontend_client_id: None,
            filename: "chunk-test.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            total_size: 10,
            chunk_size: 5,
            total_chunks: 2,
            received_count: 0,
            folder_id: None,
            policy_id: 1,
            placement_profile_id: 1,
            placement_rule_id: None,
            placement_revision: 1,
            placement_execution_preference: "automatic".to_string(),
            status: UploadSessionStatus::Uploading,
            session_kind: aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart,
            object_temp_key: object_temp_key.map(str::to_string),
            object_multipart_id: object_multipart_id.map(str::to_string),
            provider_session_ciphertext: None,
            file_id: None,
            created_at: now,
            expires_at: now + chrono::Duration::hours(1),
            updated_at: now,
        }
    }

    #[test]
    fn relay_multipart_fields_requires_both_object_identifiers() {
        assert_eq!(
            relay_multipart_fields(&relay_session(Some("files/temp"), Some("multipart"))).unwrap(),
            ("files/temp", "multipart")
        );
        assert!(relay_multipart_fields(&relay_session(None, Some("multipart"))).is_err());
        assert!(relay_multipart_fields(&relay_session(Some("files/temp"), None)).is_err());
    }

    struct PendingMultipart;

    #[async_trait::async_trait]
    impl aster_drive_storage::MultipartStorageDriver for PendingMultipart {
        async fn create_multipart_upload(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<String> {
            panic!("not used")
        }

        async fn presigned_upload_part_request(
            &self,
            _path: &str,
            _upload_id: &str,
            _part_number: i32,
            _expires: Duration,
        ) -> aster_drive_storage::Result<aster_drive_storage::PresignedUploadRequest> {
            panic!("not used")
        }

        async fn complete_multipart_upload(
            &self,
            _path: &str,
            _upload_id: &str,
            _parts: Vec<(i32, String)>,
        ) -> aster_drive_storage::Result<()> {
            panic!("not used")
        }

        async fn upload_multipart_part(
            &self,
            _path: &str,
            _upload_id: &str,
            _part_number: i32,
            _data: &[u8],
        ) -> aster_drive_storage::Result<String> {
            panic!("not used")
        }

        async fn upload_multipart_part_reader(
            &self,
            _path: &str,
            _upload_id: &str,
            _part_number: i32,
            _reader: Box<dyn tokio::io::AsyncRead + Unpin + Send + Sync>,
            _size: i64,
        ) -> aster_drive_storage::Result<String> {
            futures::future::pending().await
        }

        async fn abort_multipart_upload(
            &self,
            _path: &str,
            _upload_id: &str,
        ) -> aster_drive_storage::Result<()> {
            panic!("not used")
        }

        async fn list_uploaded_part_details(
            &self,
            _path: &str,
            _upload_id: &str,
        ) -> aster_drive_storage::Result<Vec<aster_drive_storage::traits::UploadedMultipartPart>>
        {
            panic!("not used")
        }
    }

    async fn payload_from_bytes(data: &'static [u8]) -> actix_web::web::Payload {
        let (req, mut dev_payload) = actix_web::test::TestRequest::default()
            .set_payload(bytes::Bytes::from_static(data))
            .to_http_parts();
        actix_web::web::Payload::from_request(&req, &mut dev_payload)
            .await
            .expect("test payload should extract")
    }

    #[tokio::test]
    async fn multipart_payload_error_returns_without_waiting_for_upload_future() {
        let multipart = PendingMultipart;
        let payload = payload_from_bytes(b"too-large").await;

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            upload_multipart_part_payload(
                &multipart,
                "tmp",
                "multipart-id",
                1,
                payload.into_inner(),
                4,
                0,
            ),
        )
        .await
        .expect("payload validation error should not wait for the upload future");

        let err = result.expect_err("oversized payload should fail");
        assert_eq!(
            err.api_error_code_override(),
            Some(ApiErrorCode::UploadChunkTooLarge)
        );
    }

    #[test]
    fn multipart_result_priority_prefers_payload_validation_errors() {
        let upload_error = validation_error_with_code(
            ApiErrorCode::UploadStatusConflict,
            "provider upload failed",
        );
        let writer_error = chunk_body_size_mismatch(0, 4, 3);

        let err = prioritize_multipart_part_results(Err(upload_error), Err(writer_error))
            .expect_err("combined errors should fail");

        assert_eq!(
            err.api_error_code_override(),
            Some(ApiErrorCode::UploadChunkSizeMismatch)
        );
    }

    #[test]
    fn multipart_result_priority_prefers_upload_error_for_relay_failures() {
        let upload_error = validation_error_with_code(
            ApiErrorCode::UploadStatusConflict,
            "provider upload failed",
        );
        let writer_error = chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkRelayFailed,
            "duplex relay failed",
        );

        let err = prioritize_multipart_part_results(Err(upload_error), Err(writer_error))
            .expect_err("combined errors should fail");

        assert_eq!(
            err.api_error_code_override(),
            Some(ApiErrorCode::UploadStatusConflict)
        );
    }

    #[tokio::test]
    async fn rejected_chunk_payloads_do_not_start_or_cancel_data_plane_transfers() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Default)]
        struct Capture(AtomicUsize);

        impl aster_drive_metrics::MetricsRecorder for Capture {
            fn enabled(&self) -> bool {
                true
            }

            fn transfer_active(&self, _: aster_drive_metrics::TransferLabels, _: i64) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }

            fn transfer_finished(
                &self,
                _: aster_drive_metrics::TransferLabels,
                _: aster_drive_metrics::TransferOutcome,
                _: f64,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let mut state = crate::runtime::tasks::test_support::setup_primary_state()
            .await
            .get_ref()
            .clone();
        let capture = Arc::new(Capture::default());
        state.metrics = capture.clone();
        for case in 0..5 {
            let mut session = relay_session(Some("temp"), Some("multipart"));
            let chunk = match case {
                0 => {
                    session.status = UploadSessionStatus::Assembling;
                    0
                }
                1 => {
                    session.expires_at = SystemClock.now() - chrono::Duration::seconds(1);
                    0
                }
                2 => -1,
                3 => session.total_chunks,
                _ => {
                    session.session_kind =
                        aster_drive_model::types::UploadSessionKind::ProviderPresignedMultipart;
                    0
                }
            };
            let payload = payload_from_bytes(b"12345").await;
            assert!(
                upload_chunk_payload_impl(&state, session, chunk, payload.into_inner())
                    .await
                    .is_err()
            );
        }
        assert_eq!(capture.0.load(Ordering::SeqCst), 0);
    }
}
