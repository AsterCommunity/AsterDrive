//! Background task wire types.

use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Raw JSON payload stored in `resource_locks.owner_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sea_orm::DeriveValueType)]
pub struct StoredLockOwnerInfo(pub String);

impl AsRef<str> for StoredLockOwnerInfo {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for StoredLockOwnerInfo {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<StoredLockOwnerInfo> for String {
    fn from(value: StoredLockOwnerInfo) -> Self {
        value.0
    }
}

/// 后台任务类型（wire value，与 Forge 任务队列的 kind 名一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskKind {
    /// Extract an uploaded archive into the file tree.
    ArchiveExtract,
    /// Compress selected files into a new archive.
    ArchiveCompress,
    /// Generate the entry listing preview of an archive file.
    ArchivePreviewGenerate,
    /// Generate image thumbnails.
    ThumbnailGenerate,
    /// Generate larger image previews.
    ImagePreviewGenerate,
    /// Extract image / audio / video metadata for a blob.
    MediaMetadataExtract,
    /// Permanently purge every trashed item.
    TrashPurgeAll,
    /// Apply a deferred folder subtree deletion or restore.
    FolderTreeMutation,
    /// Clean temp files left behind by a storage policy migration.
    StoragePolicyTempCleanup,
    /// Move stored blobs from one policy to another.
    StoragePolicyMigration,
    /// Permanently purges every file history that still references a lost policy.
    StoragePolicyForcedPurge,
    /// Run blob integrity checks, ref-count reconciliation, and orphan cleanup.
    BlobMaintenance,
    /// Fetch a remote URL into the user's drive.
    OfflineDownload,
    /// Retired runtime bookkeeping kind: imported rows are skipped and no handler
    /// runs it; the variant stays as an API filter value until the scheduled-task
    /// status view replaces the history (#822).
    SystemRuntime,
}

impl BackgroundTaskKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 14] = [
        Self::ArchiveExtract,
        Self::ArchiveCompress,
        Self::ArchivePreviewGenerate,
        Self::ThumbnailGenerate,
        Self::ImagePreviewGenerate,
        Self::MediaMetadataExtract,
        Self::TrashPurgeAll,
        Self::FolderTreeMutation,
        Self::StoragePolicyTempCleanup,
        Self::StoragePolicyMigration,
        Self::StoragePolicyForcedPurge,
        Self::BlobMaintenance,
        Self::OfflineDownload,
        Self::SystemRuntime,
    ];

    /// Returns the snake_case wire name, the same value stored in
    /// `aster_forge_tasks.kind`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ArchiveExtract => "archive_extract",
            Self::ArchiveCompress => "archive_compress",
            Self::ArchivePreviewGenerate => "archive_preview_generate",
            Self::ThumbnailGenerate => "thumbnail_generate",
            Self::ImagePreviewGenerate => "image_preview_generate",
            Self::MediaMetadataExtract => "media_metadata_extract",
            Self::TrashPurgeAll => "trash_purge_all",
            Self::FolderTreeMutation => "folder_tree_mutation",
            Self::StoragePolicyTempCleanup => "storage_policy_temp_cleanup",
            Self::StoragePolicyMigration => "storage_policy_migration",
            Self::StoragePolicyForcedPurge => "storage_policy_forced_purge",
            Self::BlobMaintenance => "blob_maintenance",
            Self::OfflineDownload => "offline_download",
            Self::SystemRuntime => "system_runtime",
        }
    }

    /// The kind stored under `wire`, if it is one of Drive's wire names.
    pub fn from_wire(wire: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == wire)
    }
}

impl std::fmt::Display for BackgroundTaskKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 后台任务状态（wire value，与 Forge 任务队列的 status 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    /// Queued and waiting for a worker.
    Pending,
    /// Currently executing on a worker.
    Processing,
    /// Cancellation was requested and is being propagated.
    Canceling,
    /// Execution failed and waits for the next retry attempt.
    Retry,
    /// Finished successfully; no further attempts.
    Succeeded,
    /// Finished with a permanent failure; no further attempts.
    Failed,
    /// Stopped by cancellation before completing.
    Canceled,
}

impl BackgroundTaskStatus {
    /// Every status, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Pending,
        Self::Processing,
        Self::Canceling,
        Self::Retry,
        Self::Succeeded,
        Self::Failed,
        Self::Canceled,
    ];

    /// Returns the snake_case status name persisted in
    /// `aster_forge_tasks.status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Canceling => "canceling",
            Self::Retry => "retry",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// Returns `true` for final states: `succeeded`, `failed`, or `canceled`.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

#[cfg(test)]
mod tests {
    use super::{BackgroundTaskKind, BackgroundTaskStatus, StoredLockOwnerInfo};

    #[test]
    fn stored_lock_owner_info_preserves_raw_json() {
        let owner = StoredLockOwnerInfo::from("{\"user\":\"alice\"}".to_string());
        assert_eq!(owner.as_ref(), "{\"user\":\"alice\"}");
        let raw: String = owner.into();
        assert_eq!(raw, "{\"user\":\"alice\"}");
    }

    #[test]
    fn background_task_status_terminal_states_are_explicit() {
        assert!(!BackgroundTaskStatus::Pending.is_terminal());
        assert!(!BackgroundTaskStatus::Processing.is_terminal());
        assert!(!BackgroundTaskStatus::Retry.is_terminal());
        assert!(BackgroundTaskStatus::Succeeded.is_terminal());
        assert!(BackgroundTaskStatus::Failed.is_terminal());
        assert!(BackgroundTaskStatus::Canceled.is_terminal());
    }

    #[test]
    fn background_task_kind_serializes_to_stable_snake_case_names() {
        for kind in BackgroundTaskKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
            assert_eq!(BackgroundTaskKind::from_wire(kind.as_str()), Some(kind));
        }
    }
}
