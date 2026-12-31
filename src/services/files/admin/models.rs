//! Service-owned admin file and blob models returned by the admin observability endpoints.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};

use crate::pagination::{AdminFileBlobSortBy, AdminFileSortBy};
use aster_forge_api::SortOrder;

// ── Admin Files / File Blobs ───────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
/// Query parameters for the admin file list.
pub struct AdminFileListQuery {
    /// Case-insensitive partial match against file name.
    pub name: Option<String>,
    /// Restrict to files backed by this blob.
    pub blob_id: Option<i64>,
    /// Restrict to files whose blob is stored under this policy.
    pub policy_id: Option<i64>,
    /// Restrict to files owned by this user.
    pub owner_user_id: Option<i64>,
    /// Restrict to files in this team.
    pub team_id: Option<i64>,
    /// Filter by trash state (`true` = in trash, `false` = active, the
    /// default when omitted).
    pub deleted: Option<bool>,
    /// Sort key; defaults to `created_at` when omitted.
    pub sort_by: Option<AdminFileSortBy>,
    /// Sort direction; defaults to descending when omitted.
    pub sort_order: Option<SortOrder>,
}

impl AdminFileListQuery {
    /// Effective sort key, falling back to `created_at`.
    pub fn sort_by(&self) -> AdminFileSortBy {
        self.sort_by.unwrap_or(AdminFileSortBy::CreatedAt)
    }

    /// Effective sort direction, falling back to descending.
    pub fn sort_order(&self) -> SortOrder {
        self.sort_order.unwrap_or(SortOrder::Desc)
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
/// Query parameters for the admin file blob list.
pub struct AdminFileBlobListQuery {
    /// Restrict to blobs referenced by files created by this user.
    pub uploader_user_id: Option<i64>,
    /// Restrict to blobs in one health state.
    pub health: Option<AdminFileBlobHealth>,
    /// Restrict to blobs with this hash classification.
    pub hash_kind: Option<AdminFileBlobHashKind>,
    /// Case-insensitive partial match against the blob hash.
    pub hash: Option<String>,
    /// Restrict to blobs stored under this policy.
    pub policy_id: Option<i64>,
    /// Case-insensitive partial match against the storage path.
    pub storage_path: Option<String>,
    /// Inclusive lower bound on the recorded reference count.
    pub ref_count_min: Option<i32>,
    /// Inclusive upper bound on the recorded reference count.
    pub ref_count_max: Option<i32>,
    /// Inclusive lower bound on blob size in bytes.
    pub size_min: Option<i64>,
    /// Inclusive upper bound on blob size in bytes.
    pub size_max: Option<i64>,
    /// Sort key; defaults to `created_at` when omitted.
    pub sort_by: Option<AdminFileBlobSortBy>,
    /// Sort direction; defaults to descending when omitted.
    pub sort_order: Option<SortOrder>,
}

impl AdminFileBlobListQuery {
    /// Effective sort key, falling back to `created_at`.
    pub fn sort_by(&self) -> AdminFileBlobSortBy {
        self.sort_by.unwrap_or(AdminFileBlobSortBy::CreatedAt)
    }

    /// Effective sort direction, falling back to descending.
    pub fn sort_order(&self) -> SortOrder {
        self.sort_order.unwrap_or(SortOrder::Desc)
    }
}

/// Compact blob snapshot embedded in admin file and version responses.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileBlobSummary {
    /// Blob row ID.
    pub id: i64,
    /// Content hash; SHA-256 hex for content-addressed blobs, otherwise an
    /// opaque identifier.
    pub hash: String,
    /// Stored byte count of the blob content.
    pub size: i64,
    /// Storage policy the blob is stored under.
    pub policy_id: i64,
    /// Backend-relative storage path; virtual empty blobs have none.
    pub storage_path: Option<String>,
}

/// Admin view of a file joined with its current blob and lock state.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileInfo {
    /// File row ID.
    pub id: i64,
    /// File name including its extension.
    pub name: String,
    /// Parent folder ID; `None` for team root-level files.
    pub folder_id: Option<i64>,
    /// Owning team ID; `None` for personal files.
    pub team_id: Option<i64>,
    /// Blob ID of the current content revision.
    pub blob_id: i64,
    /// Logical file size in bytes.
    pub size: i64,
    /// Current owner's user ID.
    pub owner_user_id: Option<i64>,
    /// Creator's user ID.
    pub created_by_user_id: Option<i64>,
    /// Creator username snapshot taken when the file row was written.
    pub created_by_username: String,
    /// Creator summary resolved live from the current user table.
    pub created_by: Option<crate::services::user::account::UserSummary>,
    /// MIME type recorded at upload time.
    pub mime_type: String,
    /// Lowercase simple extension without the leading dot.
    pub extension: String,
    /// Compound extension (e.g. `tar.gz`) without the leading dot.
    pub compound_extension: Option<String>,
    /// Content category derived from the file type.
    pub file_category: aster_forge_file_classification::FileCategory,
    /// Creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// Last metadata update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
    /// Trash timestamp; `None` while the file is active.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub deleted_at: Option<DateTime<Utc>>,
    /// Locks currently held on this file.
    pub lock_state: crate::services::files::lock::ResourceLockState,
    /// Snapshot of the blob backing the current content.
    pub blob: AdminFileBlobSummary,
}

/// Admin view of a single file content revision.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileVersionSummary {
    /// Revision row ID.
    pub id: i64,
    /// Owning file row ID.
    pub file_id: i64,
    /// Blob ID backing this revision.
    pub blob_id: i64,
    /// Monotonically increasing revision sequence number.
    pub version: i64,
    /// Logical revision size in bytes.
    pub size: i64,
    /// Revision creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// Snapshot of the blob backing this revision.
    pub blob: AdminFileBlobSummary,
}

/// Admin view of one file with its full revision history.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileDetail {
    /// Flattened core file fields shared with the list endpoint.
    #[serde(flatten)]
    pub file: AdminFileInfo,
    /// All content revisions of the file, newest first.
    pub versions: Vec<AdminFileVersionSummary>,
}

/// Classifies how a blob's stored hash should be interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AdminFileBlobHashKind {
    /// 64-character hexadecimal SHA-256 content digest.
    ContentSha256,
    /// Any other connector-defined identifier that is not a SHA-256 digest.
    Opaque,
}

/// Consistency verdict derived by comparing the recorded reference count with
/// the live file and non-current version reference counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AdminFileBlobHealth {
    /// Recorded reference count matches the live reference count and is nonzero.
    Healthy,
    /// The blob has no live references.
    Orphan,
    /// Recorded reference count differs from the live reference count.
    RefCountMismatch,
    /// The blob is claimed by a pending cleanup run (recorded ref count sentinel).
    CleanupClaimed,
}

/// Admin view of a blob enriched with live reference counts and health.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileBlobInfo {
    /// Blob row ID.
    pub id: i64,
    /// Content hash; SHA-256 hex for content-addressed blobs, otherwise an
    /// opaque identifier.
    pub hash: String,
    /// Stored byte count of the blob content.
    pub size: i64,
    /// Storage policy the blob is stored under.
    pub policy_id: i64,
    /// Backend-relative storage path; virtual empty blobs have none.
    pub storage_path: Option<String>,
    /// Backend-relative path of the generated thumbnail.
    pub thumbnail_path: Option<String>,
    /// Processor that produced the thumbnail.
    pub thumbnail_processor: Option<String>,
    /// Processor version used to produce the thumbnail.
    pub thumbnail_version: Option<String>,
    /// Reference count recorded on the blob row; the cleanup sentinel value
    /// marks blobs claimed for deletion.
    pub ref_count: i32,
    /// Blob creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// Blob last update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
    /// How the stored hash should be interpreted.
    pub hash_kind: AdminFileBlobHashKind,
    /// Number of live file rows referencing this blob.
    pub file_ref_count: i64,
    /// Number of non-current revisions referencing this blob.
    pub version_ref_count: i64,
    /// `file_ref_count + version_ref_count`, used to verify `ref_count`.
    pub actual_ref_count: i64,
    /// Consistency verdict computed from `ref_count` vs `actual_ref_count`.
    pub health: AdminFileBlobHealth,
    /// Distinct users who created files referencing this blob.
    pub uploader_count: i64,
    /// Summaries of those users.
    pub uploaders: Vec<crate::services::user::account::UserSummary>,
}

/// File row currently referencing a blob, shown in the blob detail view.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileBlobReferenceFile {
    /// Referencing file row ID.
    pub id: i64,
    /// Referencing file name.
    pub name: String,
    /// Parent folder of the referencing file.
    pub folder_id: Option<i64>,
    /// Owning team of the referencing file.
    pub team_id: Option<i64>,
    /// Current owner's user ID.
    pub owner_user_id: Option<i64>,
    /// Creator's user ID.
    pub created_by_user_id: Option<i64>,
    /// Creator username snapshot taken when the file row was written.
    pub created_by_username: String,
    /// Creator summary resolved live from the current user table.
    pub created_by: Option<crate::services::user::account::UserSummary>,
    /// Logical file size in bytes.
    pub size: i64,
    /// MIME type recorded at upload time.
    pub mime_type: String,
    /// File creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// File last update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
    /// Trash timestamp; `None` while the file is active.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Revision referencing a blob, shown in the blob detail view.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileBlobReferenceVersion {
    /// Referencing revision row ID.
    pub id: i64,
    /// Owning file row ID of the revision.
    pub file_id: i64,
    /// Monotonically increasing revision sequence number.
    pub version: i64,
    /// Logical revision size in bytes.
    pub size: i64,
    /// Revision creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// Name of the owning file, if the file row still exists.
    pub file_name: Option<String>,
    /// Owner of the referencing file, if the file row still exists.
    pub owner_user_id: Option<i64>,
    /// Team of the referencing file, if the file row still exists.
    pub team_id: Option<i64>,
    /// Trash timestamp of the referencing file; `None` while it is active.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub deleted_at: Option<DateTime<Utc>>,
    /// Whether this revision is the file's current content.
    pub is_current: bool,
}

/// Admin view of one blob with every file and revision referencing it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminFileBlobDetail {
    /// Flattened blob fields shared with the list endpoint.
    #[serde(flatten)]
    pub blob: AdminFileBlobInfo,
    /// File rows currently referencing this blob.
    pub files: Vec<AdminFileBlobReferenceFile>,
    /// Revisions referencing this blob.
    pub file_versions: Vec<AdminFileBlobReferenceVersion>,
}
