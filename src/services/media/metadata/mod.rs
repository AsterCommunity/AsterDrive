//! Blob-level media metadata extraction and cache orchestration.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{media_processing, operations};
use crate::db::repository::{file_repo, media_metadata_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::{blob_media_metadata, file, file_blob};
use aster_drive_model::types::{
    MediaMetadataKind, MediaMetadataPayload, MediaMetadataStatus, MediaProcessorKind,
    StoredMediaMetadataPayload, VideoMediaMetadata,
};
use aster_forge_file_classification::FileCategory;

mod audio;
mod image;
mod source;
#[cfg(test)]
mod tests;
mod video;

use audio::{parse_audio_metadata_from_path, parse_audio_metadata_from_reader};
use image::{parse_image_metadata_from_path, parse_image_metadata_with_reader_factory};
use source::{PreparedMediaMetadataSource, prepare_media_metadata_source};
use video::parse_video_metadata;

pub use video::probe_ffprobe_cli_command;

const PARSER_VERSION: &str = "1";
const IMAGE_PARSER_NAME: &str = "image";
const AUDIO_PARSER_NAME: &str = "lofty";
const VIDEO_PARSER_NAME: &str = "ffprobe";
const VIDEO_UNSUPPORTED_PARSER_NAME: &str = "unsupported";
const CACHE_ERROR_MAX_LEN: usize = 512;

/// API-facing summary of the cached media metadata for one blob.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MediaMetadataInfo {
    /// Blob the metadata was extracted from.
    pub blob_id: i64,
    /// Blob hash at extraction time; a mismatch marks the record stale.
    pub blob_hash: String,
    /// Media category the metadata belongs to.
    pub kind: MediaMetadataKind,
    /// Extraction status of the cached record.
    pub status: MediaMetadataStatus,
    /// Parsed metadata payload; present only for `Ready` records.
    pub metadata: Option<MediaMetadataPayload>,
    /// Failure or unsupported reason; present when the status is not `Ready`.
    pub error: Option<String>,
    /// Name of the parser (or storage-native source) that produced the metadata.
    pub parser: String,
    /// Version tag of the metadata payload schema.
    pub parser_version: String,
    /// Time the cached record was last written.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
}

/// Result of resolving media metadata for a file.
#[expect(
    clippy::large_enum_variant,
    reason = "one-shot service-to-route result; boxing would add a heap allocation without shrinking retained state"
)]
pub enum MediaMetadataLookup {
    /// Metadata is available now, including explicit `Unsupported`/`Failed` summaries.
    Ready(MediaMetadataInfo),
    /// No usable metadata yet; a background extraction task has been ensured.
    Pending,
}

/// Serialized payload of a background media metadata extraction task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MediaMetadataExtractTaskPayload {
    /// Blob to extract metadata from.
    pub blob_id: i64,
    /// Blob hash captured at enqueue time.
    pub blob_hash: String,
    /// Original file name used to select the media processor.
    pub source_file_name: String,
    /// Original MIME type of the source file.
    pub source_mime_type: String,
    /// Media category to extract; also accepted under the legacy `kind` key.
    // TODO(1.0): `kind`, the field's name in task rows written before v0.2.3; remove when stored
    // task payloads and results of that shape are rewritten or no longer kept.
    #[serde(alias = "kind")]
    pub media_kind: MediaMetadataKind,
}

/// Serialized result recorded when a media metadata extraction task finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MediaMetadataExtractTaskResult {
    /// Blob the extraction ran against.
    pub blob_id: i64,
    /// Media category that was extracted; also accepted under the legacy `kind` key.
    // TODO(1.0): `kind`, the field's name in task rows written before v0.2.3; remove when stored
    // task payloads and results of that shape are rewritten or no longer kept.
    #[serde(alias = "kind")]
    pub media_kind: MediaMetadataKind,
    /// Final extraction status.
    pub status: MediaMetadataStatus,
    /// Parser name attributed to the stored record.
    pub parser: String,
}

/// In-memory outcome of a single metadata extraction attempt, before persistence.
#[derive(Debug, Clone)]
pub struct ExtractedMediaMetadata {
    /// Media category that was extracted.
    pub kind: MediaMetadataKind,
    /// Outcome of the attempt: `Ready`, `Failed`, or `Unsupported`.
    pub status: MediaMetadataStatus,
    /// Parsed metadata payload; empty for `Failed` and most `Unsupported` outcomes.
    pub metadata: Option<MediaMetadataPayload>,
    /// Truncated error or unsupported reason stored in the cache record.
    pub error_message: Option<String>,
    /// Parser name attributed to this result.
    pub parser: String,
    /// Version tag of the metadata payload schema.
    pub parser_version: String,
}

pub(crate) async fn get_for_file_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<MediaMetadataLookup> {
    let f = crate::services::workspace::storage::verify_file_access_for_read(state, scope, file_id)
        .await?;
    get_for_file(state, &f).await
}

/// Resolves cached metadata for a file, or ensures a background extraction task.
///
/// Verifies read access, resolves the media kind and processor, then serves the
/// cached record when it matches the current blob hash and kind; otherwise
/// schedules extraction and returns [`MediaMetadataLookup::Pending`].
pub async fn get_for_file(state: &PrimaryAppState, f: &file::Model) -> Result<MediaMetadataLookup> {
    if !operations::media_metadata_enabled(state.runtime_config()) {
        return Ok(MediaMetadataLookup::Ready(disabled_metadata_info(
            f,
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
        )));
    }

    let Some(kind) = metadata_kind_for_file(f) else {
        let blob = file_repo::find_blob_by_id(state.reader_db(), f.blob_id).await?;
        return Ok(MediaMetadataLookup::Ready(unsupported_file_metadata_info(
            &blob,
            f,
            "file type is not supported for media metadata",
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
        )));
    };

    let blob = file_repo::find_blob_by_id(state.reader_db(), f.blob_id).await?;
    if media_metadata_processor_for_file_name(state.runtime_config(), kind, &f.name).is_none()
        && !storage_native_media_metadata_matches_file(state, &blob, &f.name, kind)?
    {
        return Ok(MediaMetadataLookup::Ready(unsupported_kind_metadata_info(
            &blob,
            kind,
            format!(
                "no enabled {} media metadata processor matched '{}'",
                kind.as_str(),
                f.name
            ),
            state
                .forge_stores
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
        )));
    }

    if let Some(cached) = media_metadata_repo::find_by_blob_id(state.reader_db(), blob.id).await?
        && cached.blob_hash == blob.hash
        && cached.kind == kind
        && should_use_cached_metadata(state, f, &cached)
    {
        return Ok(MediaMetadataLookup::Ready(info_from_record(&cached)?));
    }

    crate::services::task::media_metadata::ensure_media_metadata_task(state, &blob, f, kind)
        .await?;
    Ok(MediaMetadataLookup::Pending)
}

fn should_use_cached_metadata(
    state: &PrimaryAppState,
    f: &file::Model,
    record: &blob_media_metadata::Model,
) -> bool {
    if record.status == MediaMetadataStatus::Unsupported
        && let Some(processor) =
            media_metadata_processor_for_file_name(state.runtime_config(), record.kind, &f.name)
    {
        let command = processor
            .config
            .command
            .as_deref()
            .or(match processor.kind {
                MediaProcessorKind::FfprobeCli => Some(media_processing::DEFAULT_FFPROBE_COMMAND),
                MediaProcessorKind::Images
                | MediaProcessorKind::Lofty
                | MediaProcessorKind::VipsCli
                | MediaProcessorKind::FfmpegCli
                | MediaProcessorKind::StorageNative => None,
            });
        let command_available = command.is_none_or(media_processing::command_is_available);
        if command_available {
            return false;
        }
    }
    true
}

/// Extracts metadata for a blob without consulting or writing the cache.
///
/// Prefers the storage driver's native metadata when available, then falls back
/// to the configured image/audio/video parser. Returns an `Unsupported` result
/// (not an error) when no processor matches the file name.
pub async fn extract_for_blob(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
    kind: MediaMetadataKind,
) -> Result<ExtractedMediaMetadata> {
    if media_metadata_processor_for_file_name(state.runtime_config(), kind, source_file_name)
        .is_none()
        && !storage_native_media_metadata_matches_file(state, blob, source_file_name, kind)?
    {
        return Ok(unsupported_extract_result(
            kind,
            format!(
                "no enabled {} media metadata processor matched '{}'",
                kind.as_str(),
                source_file_name
            ),
        ));
    }

    match try_extract_storage_native_metadata(state, blob, source_file_name, source_mime_type, kind)
        .await
    {
        Ok(Some(extracted)) => return Ok(extracted),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                blob_id = blob.id,
                ?kind,
                "storage-native media metadata extraction failed; falling back to configured processor: {error}"
            );
        }
    }

    match kind {
        MediaMetadataKind::Image => {
            extract_image_metadata(state, blob, source_file_name, source_mime_type).await
        }
        MediaMetadataKind::Audio => {
            extract_audio_metadata(state, blob, source_file_name, source_mime_type).await
        }
        MediaMetadataKind::Video => {
            extract_video_metadata(state, blob, source_file_name, source_mime_type).await
        }
    }
}

fn storage_native_media_metadata_matches_file(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    kind: MediaMetadataKind,
) -> Result<bool> {
    if kind == MediaMetadataKind::Image {
        return Ok(false);
    }

    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let behavior = crate::storage::connectors::resolve_policy_behavior(
        state.driver_registry().connectors(),
        &policy,
    )?;
    if !behavior.storage_native_media_metadata_matches_file_name(source_file_name) {
        return Ok(false);
    }

    Ok(state
        .driver_registry
        .get_driver(&policy)?
        .extensions()
        .native_media_metadata
        .is_some())
}

async fn try_extract_storage_native_metadata(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
    kind: MediaMetadataKind,
) -> Result<Option<ExtractedMediaMetadata>> {
    if blob.is_virtual_empty() {
        return Ok(None);
    }
    if kind == MediaMetadataKind::Image {
        return Ok(None);
    }

    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let behavior = crate::storage::connectors::resolve_policy_behavior(
        state.driver_registry().connectors(),
        &policy,
    )?;
    if !behavior.storage_native_media_metadata_matches_file_name(source_file_name) {
        return Ok(None);
    }

    let driver = state.driver_registry().get_driver(&policy)?;
    let Some(native) = driver.extensions().native_media_metadata else {
        tracing::warn!(
            policy_id = policy.id,
            blob_id = blob.id,
            "storage driver native media metadata capability disappeared after match check"
        );
        return Ok(None);
    };
    let Some(result) = native
        .get_native_media_metadata(&aster_drive_storage::NativeMediaMetadataRequest {
            storage_path: blob
                .storage_path_for_connector()
                .ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "stored blob #{} is missing storage_path",
                        blob.id
                    ))
                })?
                .to_string(),
            source_file_name: source_file_name.to_string(),
            source_mime_type: source_mime_type.to_string(),
            kind,
        })
        .await?
    else {
        return Ok(None);
    };

    Ok(Some(ExtractedMediaMetadata {
        kind: result.kind,
        status: MediaMetadataStatus::Ready,
        metadata: Some(result.metadata),
        error_message: None,
        parser: result.parser,
        parser_version: result.parser_version,
    }))
}

/// Serializes and upserts an extraction result as the blob's cached metadata record.
pub async fn persist_extracted(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    extracted: ExtractedMediaMetadata,
) -> Result<blob_media_metadata::Model> {
    let metadata_json = match extracted.metadata.as_ref() {
        Some(metadata) => Some(
            serde_json::to_string(metadata)
                .map(StoredMediaMetadataPayload)
                .map_aster_err_ctx(
                    "serialize media metadata payload",
                    AsterError::internal_error,
                )?,
        ),
        None => None,
    };

    media_metadata_repo::upsert_record(
        state.writer_db(),
        media_metadata_repo::MediaMetadataRecordInput {
            blob_id: blob.id,
            blob_hash: &blob.hash,
            kind: extracted.kind,
            status: extracted.status,
            metadata_json: metadata_json.as_ref(),
            error_message: extracted.error_message.as_deref(),
            parser: &extracted.parser,
            parser_version: &extracted.parser_version,
            now: state.forge_stores.clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a blob transaction"),
            )?,
        },
    )
    .await
}

/// Maps a file to its media metadata kind from the classified category,
/// falling back to the `image/`/`audio/`/`video/` MIME type prefix.
///
/// Returns `None` for files that carry no media metadata.
pub fn metadata_kind_for_file(f: &file::Model) -> Option<MediaMetadataKind> {
    match f.file_category {
        FileCategory::Image => Some(MediaMetadataKind::Image),
        FileCategory::Audio => Some(MediaMetadataKind::Audio),
        FileCategory::Video => Some(MediaMetadataKind::Video),
        _ => match f.mime_type.split_once('/') {
            Some(("image", _)) => Some(MediaMetadataKind::Image),
            Some(("audio", _)) => Some(MediaMetadataKind::Audio),
            Some(("video", _)) => Some(MediaMetadataKind::Video),
            _ => None,
        },
    }
}

fn media_metadata_use_for_kind(kind: MediaMetadataKind) -> media_processing::MediaProcessingUse {
    match kind {
        MediaMetadataKind::Image => media_processing::MediaProcessingUse::MetadataImage,
        MediaMetadataKind::Audio => media_processing::MediaProcessingUse::MetadataAudio,
        MediaMetadataKind::Video => media_processing::MediaProcessingUse::MetadataVideo,
    }
}

fn media_metadata_processor_for_file_name(
    runtime_config: &crate::config::RuntimeConfig,
    kind: MediaMetadataKind,
    file_name: &str,
) -> Option<media_processing::MediaProcessingProcessorConfig> {
    let registry = media_processing::media_processing_registry(runtime_config);
    media_processing::processor_candidates_for_use(
        &registry,
        media_metadata_use_for_kind(kind),
        file_name,
    )
    .into_iter()
    .next()
    .map(|candidate| candidate.processor)
}

fn info_from_record(record: &blob_media_metadata::Model) -> Result<MediaMetadataInfo> {
    Ok(MediaMetadataInfo {
        blob_id: record.blob_id,
        blob_hash: record.blob_hash.clone(),
        kind: record.kind,
        status: record.status,
        metadata: match record.metadata_json.as_ref() {
            Some(raw) => {
                Some(serde_json::from_str(raw.as_ref()).map_aster_err_ctx(
                    "parse media metadata payload",
                    AsterError::internal_error,
                )?)
            }
            None => None,
        },
        error: record.error_message.clone(),
        parser: record.parser.clone(),
        parser_version: record.parser_version.clone(),
        updated_at: record.updated_at,
    })
}

fn disabled_metadata_info(
    f: &file::Model,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> MediaMetadataInfo {
    MediaMetadataInfo {
        blob_id: f.blob_id,
        blob_hash: String::new(),
        kind: metadata_kind_for_file(f).unwrap_or(MediaMetadataKind::Image),
        status: MediaMetadataStatus::Unsupported,
        metadata: None,
        error: Some("media metadata extraction is disabled".to_string()),
        parser: "disabled".to_string(),
        parser_version: PARSER_VERSION.to_string(),
        // Display only: this placeholder info is never persisted.
        updated_at,
    }
}

fn unsupported_kind_metadata_info(
    blob: &file_blob::Model,
    kind: MediaMetadataKind,
    message: impl Into<String>,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> MediaMetadataInfo {
    MediaMetadataInfo {
        blob_id: blob.id,
        blob_hash: blob.hash.clone(),
        kind,
        status: MediaMetadataStatus::Unsupported,
        metadata: None,
        error: Some(message.into()),
        parser: VIDEO_UNSUPPORTED_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
        // Display only: this placeholder info is never persisted.
        updated_at,
    }
}

fn unsupported_file_metadata_info(
    blob: &file_blob::Model,
    f: &file::Model,
    message: &str,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> MediaMetadataInfo {
    MediaMetadataInfo {
        blob_id: blob.id,
        blob_hash: blob.hash.clone(),
        kind: metadata_kind_for_file(f).unwrap_or(MediaMetadataKind::Image),
        status: MediaMetadataStatus::Unsupported,
        metadata: None,
        error: Some(message.to_string()),
        parser: VIDEO_UNSUPPORTED_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
        // Display only: this placeholder info is never persisted.
        updated_at,
    }
}

fn unsupported_extract_result(
    kind: MediaMetadataKind,
    message: impl Into<String>,
) -> ExtractedMediaMetadata {
    ExtractedMediaMetadata {
        kind,
        status: MediaMetadataStatus::Unsupported,
        metadata: None,
        error_message: Some(message.into()),
        parser: VIDEO_UNSUPPORTED_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
    }
}

fn unsupported_video_result() -> ExtractedMediaMetadata {
    ExtractedMediaMetadata {
        kind: MediaMetadataKind::Video,
        status: MediaMetadataStatus::Unsupported,
        metadata: Some(MediaMetadataPayload::Video(VideoMediaMetadata::default())),
        error_message: Some(
            "video metadata extraction is not available without a video probe".to_string(),
        ),
        parser: VIDEO_UNSUPPORTED_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
    }
}

async fn extract_video_metadata(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
) -> Result<ExtractedMediaMetadata> {
    ensure_media_metadata_source_size_supported(state, blob)?;
    let Some(processor) = media_metadata_processor_for_file_name(
        state.runtime_config(),
        MediaMetadataKind::Video,
        source_file_name,
    ) else {
        return Ok(unsupported_video_result());
    };
    let command = processor
        .config
        .command
        .as_deref()
        .unwrap_or(media_processing::DEFAULT_FFPROBE_COMMAND)
        .to_string();
    if !media_processing::command_is_available(&command) {
        return Ok(unsupported_video_result());
    }

    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let driver = state.driver_registry().get_driver(&policy)?;
    let input = crate::services::media::processing::ffmpeg_input::FfmpegInput::prepare(
        driver,
        blob,
        source_file_name,
        source_mime_type,
        &state.config().server.temp_dir,
    )
    .await?;
    let video_metadata = tokio::task::spawn_blocking(move || parse_video_metadata(&command, input))
        .await
        .map_aster_err_ctx("video metadata task panicked", AsterError::internal_error)??;

    Ok(ExtractedMediaMetadata {
        kind: MediaMetadataKind::Video,
        status: MediaMetadataStatus::Ready,
        metadata: Some(MediaMetadataPayload::Video(video_metadata)),
        error_message: None,
        parser: VIDEO_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
    })
}

async fn extract_image_metadata(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
) -> Result<ExtractedMediaMetadata> {
    ensure_media_metadata_source_size_supported(state, blob)?;
    let source =
        prepare_media_metadata_source(state, blob, source_file_name, source_mime_type, true)
            .await?;
    let image_metadata = tokio::task::spawn_blocking(move || match source {
        PreparedMediaMetadataSource::Local(path) => parse_image_metadata_from_path(&path),
        PreparedMediaMetadataSource::Temp(guard) => parse_image_metadata_from_path(guard.path()),
        PreparedMediaMetadataSource::Range(range_source) => {
            parse_image_metadata_with_reader_factory("storage range", || Ok(range_source.reader()))
        }
    })
    .await
    .map_aster_err_ctx("image metadata task panicked", AsterError::internal_error)??;

    Ok(ExtractedMediaMetadata {
        kind: MediaMetadataKind::Image,
        status: MediaMetadataStatus::Ready,
        metadata: Some(MediaMetadataPayload::Image(image_metadata)),
        error_message: None,
        parser: IMAGE_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
    })
}

async fn extract_audio_metadata(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
) -> Result<ExtractedMediaMetadata> {
    ensure_media_metadata_source_size_supported(state, blob)?;
    let source =
        prepare_media_metadata_source(state, blob, source_file_name, source_mime_type, true)
            .await?;
    let audio_metadata = tokio::task::spawn_blocking(move || match source {
        PreparedMediaMetadataSource::Local(path) => parse_audio_metadata_from_path(&path),
        PreparedMediaMetadataSource::Temp(guard) => parse_audio_metadata_from_path(guard.path()),
        PreparedMediaMetadataSource::Range(range_source) => {
            let file_type = range_source.file_type();
            parse_audio_metadata_from_reader(range_source.reader(), file_type)
        }
    })
    .await
    .map_aster_err_ctx("audio metadata task panicked", AsterError::internal_error)??;

    Ok(ExtractedMediaMetadata {
        kind: MediaMetadataKind::Audio,
        status: MediaMetadataStatus::Ready,
        metadata: Some(MediaMetadataPayload::Audio(audio_metadata)),
        error_message: None,
        parser: AUDIO_PARSER_NAME.to_string(),
        parser_version: PARSER_VERSION.to_string(),
    })
}

fn ensure_media_metadata_source_size_supported(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
) -> Result<()> {
    let max_source_bytes = operations::media_metadata_max_source_bytes(state.runtime_config());
    if blob.size > max_source_bytes {
        return Err(AsterError::validation_error(format!(
            "media metadata source exceeds {} MiB limit",
            max_source_bytes / 1024 / 1024
        )));
    }
    Ok(())
}

/// Human-readable task step text for a metadata extraction status.
pub fn result_status_text(status: MediaMetadataStatus) -> &'static str {
    match status {
        MediaMetadataStatus::Ready => "Media metadata ready",
        MediaMetadataStatus::Failed => "Media metadata failed",
        MediaMetadataStatus::Unsupported => "Media metadata unsupported",
    }
}

/// Stable display name used to deduplicate media metadata extraction tasks per blob and kind.
pub fn task_display_name(blob_id: i64, kind: MediaMetadataKind) -> String {
    format!("Extract {} metadata for blob #{blob_id}", kind.as_str())
}

/// Truncates an extraction error to the cacheable length so it fits the metadata record.
pub fn cache_error_message(error: &AsterError) -> String {
    aster_forge_validation::filename::truncate_utf8_to_max_bytes(
        error.message(),
        CACHE_ERROR_MAX_LEN,
    )
}
