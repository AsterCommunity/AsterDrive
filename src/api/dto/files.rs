//! File-related DTOs: mutations, upload, access, and versioning.

use aster_forge_api::NullablePatch;
use serde::Deserialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};
use validator::Validate;

// ── Mutations ────────────────────────────────────────────────────────────────

/// Create an empty file.
#[derive(Deserialize, Validate)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CreateEmptyRequest {
    /// File name; validated for characters and length.
    #[validate(custom(function = "crate::api::dto::validation::validate_name"))]
    pub name: String,
    /// Parent folder ID; `None` = root directory.
    pub folder_id: Option<i64>,
    /// Relative path used by clients that create folders in one pass.
    pub relative_path: Option<String>,
}

/// Extract an archive file.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ExtractArchiveRequest {
    /// Folder to extract into; `None` = the archive's parent folder.
    pub target_folder_id: Option<i64>,
    /// Name of the folder that receives the extracted entries; `None` uses
    /// the archive's file name.
    pub output_folder_name: Option<String>,
    /// Decoding strategy for archive entry filenames; defaults to auto
    /// detection.
    #[serde(default)]
    pub filename_encoding: aster_drive_model::types::ArchiveFilenameEncoding,
}

/// Query parameters for archive preview.
#[derive(Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct ArchivePreviewQuery {
    /// Decoding strategy for archive entry filenames; defaults to auto
    /// detection.
    #[serde(default)]
    pub filename_encoding: aster_drive_model::types::ArchiveFilenameEncoding,
}

/// Query parameters for file content downloads.
#[derive(Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct DownloadQuery {
    /// Overrides the `Content-Disposition` type (`inline` or `attachment`);
    /// defaults to `attachment`.
    pub disposition: Option<String>,
}

/// Patch (partial update) a file.
#[derive(Deserialize, Validate)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PatchFileReq {
    /// New file name; `None` leaves the current name unchanged.
    #[validate(custom(function = "crate::api::dto::validation::validate_name"))]
    pub name: Option<String>,
    /// Move target: absent keeps the current folder, `null` moves the file
    /// to the root directory, a value moves it into that folder.
    #[serde(default)]
    #[cfg_attr(
        all(debug_assertions, feature = "openapi"),
        schema(value_type = Option<i64>)
    )]
    pub folder_id: NullablePatch<i64>,
}

/// Lock or unlock a file.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct SetLockReq {
    /// `true` locks the file against metadata changes, `false` unlocks it.
    pub locked: bool,
}

/// Copy a file to a target folder.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CopyFileReq {
    /// Target folder ID (`None` = root directory).
    pub folder_id: Option<i64>,
}

// ── Upload ──────────────────────────────────────────────────────────────────

/// Query parameters for file upload.
#[derive(Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct FileQuery {
    /// Folder to upload into; `None` = root directory.
    pub folder_id: Option<i64>,
    /// Relative path used by clients that upload folders in one pass.
    pub relative_path: Option<String>,
    /// Client-declared total upload size in bytes, used for validation.
    pub declared_size: Option<i64>,
}

/// Initialize a chunked upload session.
#[derive(Deserialize, Validate)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct InitUploadReq {
    /// Name of the file being uploaded.
    #[validate(custom(function = "crate::api::dto::validation::validate_name"))]
    pub filename: String,
    /// Total file size in bytes; must not be negative.
    #[validate(range(min = 0, message = "total_size cannot be negative"))]
    pub total_size: i64,
    /// Client-provided MIME type; the server falls back to filename-based
    /// detection when omitted.
    #[validate(custom(function = "crate::api::dto::validation::validate_upload_mime_type"))]
    pub mime_type: Option<String>,
    /// Folder to upload into; `None` = root directory.
    pub folder_id: Option<i64>,
    /// Relative path used by clients that upload folders in one pass.
    pub relative_path: Option<String>,
    /// Client-generated UUID identifying this browser session, used to list
    /// recoverable upload sessions.
    #[validate(custom(function = "crate::api::dto::validation::validate_uuid"))]
    pub frontend_client_id: Option<String>,
}

/// Query parameters for recoverable upload sessions.
#[derive(Deserialize, Validate)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct UploadSessionsQuery {
    /// Restrict results to sessions started with this client UUID.
    #[validate(custom(function = "crate::api::dto::validation::validate_uuid"))]
    pub frontend_client_id: Option<String>,
}

/// Path parameters for chunk upload.
#[derive(Deserialize)]
pub struct ChunkPath {
    /// Upload session ID.
    pub upload_id: String,
    /// Zero-based index of the chunk within the session.
    pub chunk_number: i32,
}

/// Path parameters for upload session operations (progress / complete / cancel).
#[derive(Deserialize)]
pub struct UploadIdPath {
    /// Upload session ID.
    pub upload_id: String,
}

/// Complete a chunked upload session.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CompleteUploadReq {
    /// Completed multipart parts with their ETags; required for presigned
    /// multipart sessions, omitted for sessions the server tracked itself.
    pub parts: Option<Vec<CompletedPartReq>>,
}

/// A single completed part for multipart completion.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CompletedPartReq {
    /// Part number the part was uploaded under.
    pub part_number: i32,
    /// ETag the storage provider returned for the uploaded part.
    pub etag: String,
}

/// Request browser descriptors for signed or provider-native numbered parts.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PresignPartsReq {
    /// Part numbers to issue presigned upload URLs for.
    pub part_numbers: Vec<i32>,
}

// ── Access ──────────────────────────────────────────────────────────────────

/// WOPI open file request.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct OpenWopiRequest {
    /// Key identifying the WOPI client app to launch.
    pub app_key: String,
}

// ── Versions ───────────────────────────────────────────────────────────────

/// Path parameters for file version operations.
#[derive(Deserialize)]
pub struct VersionPath {
    /// File ID.
    pub id: i64,
    /// File version ID.
    pub version_id: i64,
}
