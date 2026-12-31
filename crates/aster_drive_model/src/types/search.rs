//! Content search projection types shared by repositories, services, and API schemas.

use aster_forge_file_classification::FileCategory;
use sea_orm::entity::prelude::*;
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Search result file item (includes blob size from JOIN)
#[derive(Debug, Serialize, sea_orm::FromQueryResult)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileSearchItem {
    /// File id.
    pub id: i64,
    /// File name including its extension.
    pub name: String,
    /// Id of the containing folder; `None` when the file is at the root.
    pub folder_id: Option<i64>,
    /// Id of the blob backing the file content.
    pub blob_id: i64,
    /// Owning user for personal files; `None` for team-owned files.
    pub owner_user_id: Option<i64>,
    /// Id of the user that created the file, if known.
    pub created_by_user_id: Option<i64>,
    /// Display name of the user that created the file.
    pub created_by_username: String,
    /// Id of the user that last modified the file, if tracked.
    pub modified_by_user_id: Option<i64>,
    /// Display name of the user that last modified the file.
    pub modified_by_username: Option<String>,
    /// Time of the last modification, if tracked.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub modified_at: Option<DateTimeUtc>,
    /// MIME type of the file content.
    pub mime_type: String,
    /// Simple extension of the file.
    pub extension: String,
    /// Compound extension such as `tar.gz`, when present.
    pub compound_extension: Option<String>,
    /// Classification category of the file.
    pub file_category: FileCategory,
    /// Blob size in bytes, projected from the joined blob row.
    pub size: i64,
    /// Creation time of the file.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTimeUtc,
    /// Time of the last update to the file.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTimeUtc,
}
