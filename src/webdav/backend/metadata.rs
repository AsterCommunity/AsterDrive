//! WebDAV 子模块：`metadata`。

use std::time::SystemTime;

use aster_drive_model::entities::{file, file_revision, folder};
use aster_forge_webdav::ports::backend::{DavEntityTag, DavMetaData};

/// 将 chrono DateTimeUtc 转换为 SystemTime
pub(crate) fn to_system_time(dt: chrono::DateTime<chrono::Utc>) -> SystemTime {
    let secs = dt.timestamp();
    match u64::try_from(secs) {
        Ok(secs) => SystemTime::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs(secs))
            .unwrap_or(SystemTime::UNIX_EPOCH),
        Err(_) => SystemTime::UNIX_EPOCH,
    }
}

/// Version identity of one file representation, bound to a preconditioned write.
///
/// The committing transaction compares the current file against this snapshot, so a write
/// evaluated against one representation never overwrites a replacement that appeared meanwhile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsterDavVersion {
    file_id: i64,
    blob_id: i64,
    size: i64,
    updated_at: chrono::DateTime<chrono::Utc>,
}

impl AsterDavVersion {
    fn from_file(file: &file::Model) -> Self {
        Self {
            file_id: file.id,
            blob_id: file.blob_id,
            size: file.size,
            updated_at: file.updated_at,
        }
    }

    pub(crate) fn matches(&self, file: &file::Model) -> bool {
        self.file_id == file.id
            && self.blob_id == file.blob_id
            && self.size == file.size
            && self.updated_at == file.updated_at
    }
}

/// Metadata of one WebDAV resource, derived from Drive's file or folder model.
#[derive(Debug, Clone)]
pub struct AsterDavMeta {
    is_dir: bool,
    len: u64,
    modified: SystemTime,
    created: SystemTime,
    etag: Option<DavEntityTag>,
    content_type: Option<String>,
    version: Option<AsterDavVersion>,
}

impl AsterDavMeta {
    /// Metadata of the WebDAV mount root.
    pub fn root() -> Self {
        Self {
            is_dir: true,
            len: 0,
            modified: SystemTime::UNIX_EPOCH,
            created: SystemTime::UNIX_EPOCH,
            etag: None,
            content_type: None,
            version: None,
        }
    }

    /// Metadata of a folder collection.
    pub fn from_folder(folder: &folder::Model) -> Self {
        Self {
            is_dir: true,
            len: 0,
            modified: to_system_time(folder.updated_at),
            created: to_system_time(folder.created_at),
            // A collection's timestamp changes at second precision, so the validator stays
            // the same when the representation data changes (RFC 9110 §8.8.3): mark it weak.
            etag: DavEntityTag::weak(format!("dir-{}", folder.updated_at.timestamp())).ok(),
            content_type: None,
            version: None,
        }
    }

    /// Metadata of a file, carrying its revision ETag as the strong validator.
    pub fn from_file(file: &file::Model, revision_etag: String) -> Self {
        Self {
            is_dir: false,
            len: u64::try_from(file.size).unwrap_or_default(),
            modified: to_system_time(file.updated_at),
            created: to_system_time(file.created_at),
            etag: DavEntityTag::new(revision_etag).ok(),
            content_type: Some(file.mime_type.clone()),
            version: Some(AsterDavVersion::from_file(file)),
        }
    }

    pub(crate) fn from_revision(file: &file::Model, revision: &file_revision::Model) -> Self {
        Self {
            is_dir: false,
            len: u64::try_from(revision.logical_size).unwrap_or_default(),
            modified: to_system_time(revision.created_at),
            created: to_system_time(revision.created_at),
            etag: DavEntityTag::new(revision.etag.clone()).ok(),
            content_type: revision
                .mime_type
                .clone()
                .or_else(|| Some(file.mime_type.clone())),
            version: None,
        }
    }

    pub(crate) fn version(&self) -> Option<&AsterDavVersion> {
        self.version.as_ref()
    }
}

impl DavMetaData for AsterDavMeta {
    fn content_length(&self) -> u64 {
        self.len
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(self.modified)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<DavEntityTag> {
        self.etag.clone()
    }

    fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    fn created(&self) -> Option<SystemTime> {
        Some(self.created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_model::types::FolderIconKind;

    fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(seconds, 0).expect("test timestamp")
    }

    fn folder_at(updated_at: chrono::DateTime<chrono::Utc>) -> folder::Model {
        folder::Model {
            id: 1,
            name: "docs".to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new("docs").key(),
            parent_id: None,
            team_id: None,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            policy_id: None,
            icon_kind: FolderIconKind::Default,
            icon_value: None,
            created_at: at(1_700_000_000),
            updated_at,
            deleted_at: None,
        }
    }

    fn file_with_size(size: i64) -> file::Model {
        file::Model {
            id: 7,
            name: "report.txt".to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new("report.txt").key(),
            folder_id: None,
            team_id: None,
            blob_id: 11,
            size,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            compound_extension: None,
            file_category: aster_forge_file_classification::FileCategory::Document,
            created_at: at(1_700_000_000),
            updated_at: at(1_700_000_100),
            deleted_at: None,
        }
    }

    #[test]
    fn collection_etag_is_weak_and_derived_from_its_update_time() {
        let updated = at(1_700_000_123);
        let meta = AsterDavMeta::from_folder(&folder_at(updated));
        let etag = meta.etag().expect("a collection should advertise an ETag");
        assert!(etag.is_weak());
        assert_eq!(etag.quoted(), "W/\"dir-1700000123\"");
        assert!(meta.version().is_none());
    }

    #[test]
    fn file_version_matches_only_the_same_representation() {
        let mut file = file_with_size(100);
        let meta = AsterDavMeta::from_file(&file, "rev-7".to_string());
        assert!(meta.etag().is_some_and(|etag| !etag.is_weak()));
        let version = meta
            .version()
            .expect("file metadata should carry a version");
        assert!(version.matches(&file));
        file.size += 1;
        assert!(!version.matches(&file));
    }
}
