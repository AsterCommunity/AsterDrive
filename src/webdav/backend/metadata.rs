//! WebDAV 子模块：`metadata`。

use std::time::SystemTime;

use aster_drive_model::entities::{file, file_revision, folder};
use aster_forge_webdav::ports::backend::{DavEntityTag, DavMetaData};

/// 将 chrono DateTimeUtc 转换为 SystemTime
pub(crate) fn to_system_time(dt: chrono::DateTime<chrono::Utc>) -> SystemTime {
    let secs = dt.timestamp();
    match u64::try_from(secs) {
        Ok(secs) => SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs),
        Err(_) => SystemTime::UNIX_EPOCH,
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
    file: Option<file::Model>,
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
            file: None,
        }
    }

    /// Metadata of a folder collection.
    pub fn from_folder(folder: &folder::Model) -> Self {
        Self {
            is_dir: true,
            len: 0,
            modified: to_system_time(folder.updated_at),
            created: to_system_time(folder.created_at),
            // A collection's timestamp changes at second precision and cannot be a strong
            // validator (RFC 9110 §8.8.3). Forge's DavEntityTag models strong tags only, so a
            // collection advertises no ETag instead of a strong tag that may collide.
            etag: None,
            content_type: None,
            file: None,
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
            file: Some(file.clone()),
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
            file: Some(file.clone()),
        }
    }

    pub(crate) fn file_model(&self) -> Option<&file::Model> {
        self.file.as_ref()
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
