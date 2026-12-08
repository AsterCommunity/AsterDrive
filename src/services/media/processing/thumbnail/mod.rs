mod cache;
mod cli;
mod errors;
mod preview;
mod probe;
mod render;
mod storage_native;

use crate::db::repository::file_repo;
use crate::errors::Result;
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use aster_drive_model::entities::file_blob;
use aster_drive_model::types::MediaProcessorKind;
use bytes::Bytes;

use super::resolve::{
    build_persisted_thumbnail_context, build_thumbnail_context,
    build_thumbnail_context_with_processor,
};
use super::shared::{StoredThumbnail, ThumbnailContext, ThumbnailData};

pub use cache::delete_thumbnail;
pub(crate) use cache::delete_thumbnail_with_driver;
pub(crate) use preview::generate_and_store_image_preview_with_processor;
pub use preview::{generate_and_store_image_preview, load_image_preview_if_exists};
pub use probe::probe_ffmpeg_cli_command;

/// Loads the cached thumbnail for a blob if it exists.
///
/// Tries the persisted thumbnail metadata first, then the path computed from
/// the resolved processor; returns `None` on cache miss.
pub async fn load_thumbnail_if_exists(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    file_name: &str,
    source_mime_type: &str,
) -> Result<Option<ThumbnailData>> {
    if let Some(persisted_ctx) =
        build_persisted_thumbnail_context(state, blob, file_name, source_mime_type)?
        && let Some(data) =
            cache::load_thumbnail_if_exists_with_context(state, blob, &persisted_ctx).await?
    {
        return Ok(Some(data));
    }

    let ctx = build_thumbnail_context(state, blob, file_name, source_mime_type)?;
    cache::load_thumbnail_if_exists_with_context(state, blob, &ctx).await
}

/// Returns the cached thumbnail, rendering and caching it synchronously on miss.
///
/// Storage failures while persisting the rendered bytes are logged and do not
/// fail the request.
pub async fn get_or_generate_thumbnail(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    file_name: &str,
    source_mime_type: &str,
) -> Result<ThumbnailData> {
    let ctx = build_thumbnail_context(state, blob, file_name, source_mime_type)?;
    if let Some(data) = cache::load_thumbnail_if_exists_with_context(state, blob, &ctx).await? {
        return Ok(data);
    }

    let thumbnail_processor = ctx.processor.thumbnail_processor().to_string();
    let thumbnail_version = ctx.processor.thumbnail_version(state.runtime_config());
    let thumbnail_path = ctx.processor.cache_path(&blob.hash, state.runtime_config());
    let webp_bytes = render::render_thumbnail_bytes(
        state,
        blob,
        file_name,
        source_mime_type,
        &ctx.driver,
        &ctx.processor,
    )
    .await?;

    if let Err(error) = ctx.driver.put(&thumbnail_path, &webp_bytes).await {
        tracing::warn!("failed to store thumbnail {thumbnail_path}: {error}");
    } else if let Err(error) = file_repo::set_thumbnail_metadata(
        state.writer_db(),
        blob.id,
        &thumbnail_path,
        &thumbnail_processor,
        &thumbnail_version,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await
    {
        tracing::warn!(
            blob_id = blob.id,
            path = thumbnail_path,
            "failed to persist thumbnail metadata after synchronous generation: {error}"
        );
    }

    Ok(ThumbnailData {
        data: Bytes::from(webp_bytes),
        thumbnail_processor,
        thumbnail_version,
    })
}

/// Renders the thumbnail on cache miss, stores it, and persists the metadata.
///
/// Reuses an existing cache entry when present; the returned
/// [`StoredThumbnail`] reports whether rendering was skipped.
pub async fn generate_and_store_thumbnail(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    file_name: &str,
    source_mime_type: &str,
) -> Result<StoredThumbnail> {
    let ctx = build_thumbnail_context(state, blob, file_name, source_mime_type)?;
    generate_and_store_with_context(state, blob, file_name, source_mime_type, &ctx).await
}

pub(crate) async fn generate_and_store_thumbnail_with_processor(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
    processor_kind: MediaProcessorKind,
) -> Result<StoredThumbnail> {
    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let ctx =
        build_thumbnail_context_with_processor(state, &policy, source_file_name, processor_kind)?;
    generate_and_store_with_context(state, blob, source_file_name, source_mime_type, &ctx).await
}

async fn generate_and_store_with_context(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
    ctx: &ThumbnailContext,
) -> Result<StoredThumbnail> {
    if let Some(existing) = cache::load_thumbnail_if_exists_with_context(state, blob, ctx).await? {
        tracing::debug!(
            blob_id = blob.id,
            processor = ctx.processor.kind().as_str(),
            thumbnail_version = existing.thumbnail_version,
            "reusing existing thumbnail without rendering"
        );
        return Ok(StoredThumbnail {
            thumbnail_path: ctx.processor.cache_path(&blob.hash, state.runtime_config()),
            thumbnail_processor: existing.thumbnail_processor,
            thumbnail_version: existing.thumbnail_version,
            reused_existing_thumbnail: true,
        });
    }

    let thumbnail_processor = ctx.processor.thumbnail_processor().to_string();
    let thumbnail_version = ctx.processor.thumbnail_version(state.runtime_config());
    let thumbnail_path = ctx.processor.cache_path(&blob.hash, state.runtime_config());
    tracing::debug!(
        blob_id = blob.id,
        processor = ctx.processor.kind().as_str(),
        thumbnail_path,
        thumbnail_processor,
        thumbnail_version,
        "rendering thumbnail because cache miss"
    );
    let webp_bytes = render::render_thumbnail_bytes(
        state,
        blob,
        source_file_name,
        source_mime_type,
        &ctx.driver,
        &ctx.processor,
    )
    .await?;
    let stored_path = ctx.driver.put(&thumbnail_path, &webp_bytes).await?;
    file_repo::set_thumbnail_metadata(
        state.writer_db(),
        blob.id,
        &stored_path,
        &thumbnail_processor,
        &thumbnail_version,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a blob transaction",
            ))?,
    )
    .await?;

    tracing::debug!(
        blob_id = blob.id,
        processor = ctx.processor.kind().as_str(),
        stored_path,
        thumbnail_processor,
        thumbnail_version,
        bytes = webp_bytes.len(),
        "thumbnail rendered and stored"
    );

    Ok(StoredThumbnail {
        thumbnail_path: stored_path,
        thumbnail_processor,
        thumbnail_version,
        reused_existing_thumbnail: false,
    })
}
