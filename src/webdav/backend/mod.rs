//! AsterDrive storage, database, property, lock, and audit adapters for WebDAV.

mod deltav;
mod dir_entry;
mod download_audit;
pub mod file;
pub mod lock;
mod metadata;
mod mutation;
pub mod path_resolver;

use aster_forge_db::transaction;
use std::{collections::HashMap, pin::Pin};

use sea_orm::ConnectionTrait;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::db::repository::{file_repo, folder_repo, property_repo, team_repo, user_repo};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
    ops::audit::{self, AuditContext},
    workspace::storage::WorkspaceStorageScope,
};
use crate::webdav::backend::dir_entry::AsterDavDirEntry;
use crate::webdav::backend::download_audit::{
    WebdavDownloadAuditIdentity, WebdavDownloadRequestKind, record_download,
};
use crate::webdav::backend::file::{AsterDavWriteHandle, DavWriteOpenContext};
use crate::webdav::backend::path_resolver::ResolvedNode;
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;
use aster_drive_model::entities::{file as file_entity, file_blob};
use aster_drive_model::types::EntityType;
use aster_forge_api::NullablePatch;
use aster_forge_utils::http_range::HttpByteRange;
use aster_forge_utils::numbers::{i64_to_u64, usize_to_u64};
use aster_forge_webdav::plan_atomic_proppatch;
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavConditionalOutcome, DavConditionalResource,
    DavContentStream, DavDirectoryEnumerator, DavDirectoryPage, DavDirectoryPageRequest,
    DavDownloadSource, DavFileSystem, DavLockError, DavMetaData, DavMutationCredentials,
    DavOpenedDownload, DavPath, DavProp, DavWriteError, DavWriteOptions, DavWriteSystem, FsError,
    FsFuture, plan_http_conditionals,
};

/// AsterDrive WebDAV 文件系统，per-account workspace 实例。
#[derive(Clone)]
pub struct AsterDavFs {
    state: PrimaryAppState,
    webdav_account_id: Option<i64>,
    scope: WorkspaceStorageScope,
    access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    /// 限制访问范围：None = 用户全部文件，Some(id) = 只能访问该文件夹及子目录
    root_folder_id: Option<i64>,
    audit_ctx: AuditContext,
    payload_limit: u64,
}

pub(crate) struct AsterDavDownloadFile {
    pub(crate) file: file_entity::Model,
    pub(crate) blob: file_blob::Model,
    pub(crate) meta: AsterDavMeta,
}

pub(crate) use deltav::{AuthorizedDeltavRevision, DeltavCapabilityTarget};
pub(crate) use metadata::AsterDavMeta;

/// What a WebDAV mutation step checks again in its transaction: the request's lock credentials and
/// its HTTP preconditions on the request target.
pub(crate) struct DavMutationConditions<'a> {
    pub(crate) credentials: &'a DavMutationCredentials,
    pub(crate) http_headers: &'a http::HeaderMap,
    pub(crate) http_method: aster_forge_webdav::DavMethod,
    pub(crate) http_target: &'a aster_forge_webdav::DavPath,
}

impl DavMutationConditions<'_> {
    /// The request's credentials as the product's lock checks take them.
    pub(crate) fn lock_credentials(&self) -> crate::services::files::lock::LockMutationCredentials {
        crate::services::files::lock::LockMutationCredentials::WebDav(self.credentials.clone())
    }
}

fn deltav_backend_to_fs_error(error: DavBackendError) -> FsError {
    match error.kind {
        DavBackendErrorKind::NotFound => FsError::NotFound,
        DavBackendErrorKind::Forbidden => FsError::Forbidden,
        DavBackendErrorKind::AlreadyExists => FsError::Exists,
        DavBackendErrorKind::InsufficientStorage => FsError::InsufficientStorage,
        DavBackendErrorKind::PayloadTooLarge => FsError::TooLarge,
        DavBackendErrorKind::InvalidInput => FsError::BadRequest,
        DavBackendErrorKind::Conflict
        | DavBackendErrorKind::Unsupported
        | DavBackendErrorKind::Internal => {
            tracing::warn!(kind = ?error.kind, "DeltaV backend failure crossed the filesystem adapter");
            FsError::GeneralFailure
        }
    }
}

#[derive(Debug)]
pub(crate) enum AsterDavMutationError {
    FileSystem(FsError),
    /// A lock refused the change; the port turns it into the lock root this mount shows.
    Locked(crate::errors::BlockingLockFact),
    Conflict,
    PreconditionFailed,
    Backend,
}

impl std::fmt::Display for AsterDavMutationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FileSystem(error) => write!(formatter, "webdav filesystem error: {error:?}"),
            Self::Locked(fact) => write!(
                formatter,
                "webdav resource locked by lock #{}",
                fact.lock_id
            ),
            Self::Conflict => formatter.write_str("webdav mutation conflict"),
            Self::PreconditionFailed => formatter.write_str("webdav precondition failed"),
            Self::Backend => formatter.write_str("webdav backend error"),
        }
    }
}

/// A failed transaction boundary (begin, commit) surfaces as a backend error,
/// like any other storage failure of a WebDAV mutation.
impl From<aster_forge_db::DbError> for AsterDavMutationError {
    fn from(error: aster_forge_db::DbError) -> Self {
        tracing::warn!(%error, "webdav mutation transaction boundary failed");
        Self::Backend
    }
}

/// A failed PROPPATCH: a product refusal keeps its lock until the response names it.
enum PatchFailure {
    FileSystem(FsError),
    Product(crate::errors::AsterError),
}

impl From<FsError> for PatchFailure {
    fn from(error: FsError) -> Self {
        Self::FileSystem(error)
    }
}

impl From<crate::errors::AsterError> for PatchFailure {
    fn from(error: crate::errors::AsterError) -> Self {
        Self::Product(error)
    }
}

enum DeletedResource {
    File(file_entity::Model),
    Folder(aster_drive_model::entities::folder::Model),
}

/// Continuation position for paged directory listings, which always emit
/// folders before files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AsterDavDirectoryCursor {
    /// Resume with folders strictly after this folder id; file pages are not started yet.
    Folders(i64),
    /// Folders are exhausted; resume with files strictly after this file id.
    Files(i64),
}

pub(crate) struct AsterDavWriteDirectoryEnumerator<'a> {
    dav_fs: &'a AsterDavFs,
}

impl std::fmt::Debug for AsterDavFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsterDavFs")
            .field("scope", &self.scope)
            .field("root_folder_id", &self.root_folder_id)
            .finish()
    }
}

impl AsterDavFs {
    /// Creates a per-account filesystem rooted at the user's personal
    /// workspace, optionally confined to `root_folder_id` and its subtree.
    pub fn new(state: PrimaryAppState, user_id: i64, root_folder_id: Option<i64>) -> Self {
        let payload_limit = state.config.webdav.payload_limit;
        Self::new_with_audit(
            state,
            None,
            WorkspaceStorageScope::Personal { user_id },
            root_folder_id,
            AuditContext {
                user_id,
                ip_address: None,
                user_agent: None,
            },
            payload_limit,
        )
    }

    pub(crate) fn new_with_audit(
        state: PrimaryAppState,
        webdav_account_id: Option<i64>,
        scope: WorkspaceStorageScope,
        root_folder_id: Option<i64>,
        audit_ctx: AuditContext,
        payload_limit: u64,
    ) -> Self {
        Self {
            state,
            webdav_account_id,
            scope,
            access_constraints:
                crate::services::workspace::scope::WorkspaceAccessConstraints::for_root(
                    root_folder_id,
                ),
            root_folder_id,
            audit_ctx,
            payload_limit,
        }
    }

    pub(crate) fn metrics(&self) -> &aster_drive_metrics::SharedMetricsRecorder {
        &self.state.metrics
    }

    fn app_state(&self) -> PrimaryAppState {
        self.state.clone()
    }

    /// 认证来源随本次协议操作传递到发布事务，不把 credential 限制折成 user_id。
    pub(crate) fn with_access_constraints(
        mut self,
        constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    ) -> Self {
        self.access_constraints = constraints;
        self
    }

    /// Runs the product authorization check for a workspace operation against
    /// this filesystem's access constraints. Lock lifecycle handlers use it to
    /// surface the account-level read-only ceiling as 403 Forbidden instead of
    /// the lock-specific token-mismatch responses.
    /// Whether `left` and `right` name the same resource, decided by identity on the writer, so
    /// that two spellings of one name (case, Unicode form) count as one resource.
    pub(crate) async fn same_resource_for_write(&self, left: &DavPath, right: &DavPath) -> bool {
        match (
            resolve_entity(&self.state, self.scope, left, self.root_folder_id).await,
            resolve_entity(&self.state, self.scope, right, self.root_folder_id).await,
        ) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        }
    }

    /// The WebDAV principal of this filesystem's requests: the authenticated user, whichever of
    /// their WebDAV accounts the request used.
    pub(crate) fn principal(&self) -> aster_forge_webdav::DavPrincipal {
        crate::services::files::lock::webdav_principal(self.scope.actor_user_id())
    }

    pub(crate) async fn authorize_workspace_operation(
        &self,
        operation: crate::services::workspace::scope::WorkspaceOperation,
    ) -> Result<(), crate::errors::AsterError> {
        crate::services::workspace::scope::authorize_workspace_on(
            self.state.writer_db(),
            self.scope,
            operation,
            &self.access_constraints,
            &self.state.forge_stores.clock,
        )
        .await
        .map(|_| ())
    }

    fn scope(&self) -> WorkspaceStorageScope {
        self.scope
    }

    pub(crate) async fn resolve_download_target(
        &self,
        path: &DavPath,
    ) -> Result<Option<AsterDavDownloadFile>, FsError> {
        let node = path_resolver::resolve_path_cached_for_read_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await?;

        let authorized = match node {
            ResolvedNode::Root | ResolvedNode::Folder(_) => {
                return Ok(None);
            }
            ResolvedNode::File(file) => file,
        };

        let (file, blob, revision) =
            file_ops::load_current_download_snapshot(&self.state, authorized.id)
                .await
                .map_err(to_fs_error)?;
        crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
            .map_err(to_fs_error)?;
        if file.folder_id != authorized.folder_id || file.name != authorized.name {
            return Err(FsError::NotFound);
        }
        let meta = AsterDavMeta::from_file(&file, revision.etag);

        Ok(Some(AsterDavDownloadFile { file, blob, meta }))
    }

    pub(crate) async fn metadata_for_write(&self, path: &DavPath) -> Result<AsterDavMeta, FsError> {
        let node = path_resolver::resolve_path_cached_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await?;
        match node {
            ResolvedNode::Root => Ok(AsterDavMeta::root()),
            ResolvedNode::Folder(folder) => Ok(AsterDavMeta::from_folder(&folder)),
            ResolvedNode::File(authorized) => {
                let (file, _, revision) =
                    file_ops::load_current_download_snapshot(&self.state, authorized.id)
                        .await
                        .map_err(to_fs_error)?;
                crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
                    .map_err(to_fs_error)?;
                if file.folder_id != authorized.folder_id || file.name != authorized.name {
                    return Err(FsError::NotFound);
                }
                Ok(AsterDavMeta::from_file(&file, revision.etag))
            }
        }
    }

    pub(crate) async fn open_download_stream_for_file(
        &self,
        file: &file_entity::Model,
        blob: &file_blob::Model,
        offset: Option<u64>,
        length: Option<u64>,
    ) -> Result<Box<dyn AsyncRead + Unpin + Send>, FsError> {
        let stream: Box<dyn AsyncRead + Unpin + Send> = if blob.is_virtual_empty() {
            Box::new(tokio::io::empty())
        } else {
            let storage_path = blob
                .storage_path_for_connector()
                .ok_or(FsError::GeneralFailure)?;
            let policy = self
                .state
                .policy_snapshot
                .get_policy(blob.policy_id)
                .ok_or(FsError::GeneralFailure)?;
            let driver = self
                .state
                .driver_registry
                .get_driver(&policy)
                .map_err(|_| FsError::GeneralFailure)?;

            match offset {
                Some(offset) => driver
                    .get_range(storage_path, offset, length)
                    .await
                    .map_err(|_| FsError::NotFound)?,
                None => driver
                    .get_stream(storage_path)
                    .await
                    .map_err(|_| FsError::NotFound)?,
            }
        };
        record_download(
            &self.state,
            &self.audit_ctx,
            WebdavDownloadAuditIdentity {
                account_id: self.webdav_account_id,
                scope: self.scope,
                root_folder_id: self.root_folder_id,
            },
            file,
            match offset {
                Some(_) => WebdavDownloadRequestKind::Ranged,
                None => WebdavDownloadRequestKind::Full,
            },
        )
        .await;
        Ok(stream)
    }

    pub(crate) fn write_directory_enumerator(&self) -> AsterDavWriteDirectoryEnumerator<'_> {
        AsterDavWriteDirectoryEnumerator { dav_fs: self }
    }

    async fn resolve_directory_id(
        &self,
        path: &DavPath,
        writer_authoritative: bool,
    ) -> Result<Option<i64>, DavBackendError> {
        let resolved = if writer_authoritative {
            path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await
        } else {
            path_resolver::resolve_path_cached_for_read_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await
        }
        .map_err(DavBackendError::from)?;
        match resolved {
            ResolvedNode::Root => Ok(self.root_folder_id),
            ResolvedNode::Folder(folder) => Ok(Some(folder.id)),
            ResolvedNode::File(_) => Err(DavBackendError::new(DavBackendErrorKind::Forbidden)),
        }
    }

    async fn folder_page(
        &self,
        parent_id: Option<i64>,
        after_id: Option<i64>,
        limit: u64,
        writer_authoritative: bool,
    ) -> Result<Vec<aster_drive_model::entities::folder::Model>, DavBackendError> {
        let db = if writer_authoritative {
            self.state.writer_db()
        } else {
            self.state.reader_db()
        };
        match self.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::find_children_after_id(db, user_id, parent_id, after_id, limit).await
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::find_team_children_after_id(db, team_id, parent_id, after_id, limit)
                    .await
            }
        }
        .map_err(|error| {
            tracing::warn!(error = %error, "WebDAV directory folder page query failed");
            DavBackendError::new(DavBackendErrorKind::Internal)
        })
    }

    async fn file_page(
        &self,
        folder_id: Option<i64>,
        after_id: Option<i64>,
        limit: u64,
        writer_authoritative: bool,
    ) -> Result<Vec<file_entity::Model>, DavBackendError> {
        let db = if writer_authoritative {
            self.state.writer_db()
        } else {
            self.state.reader_db()
        };
        match self.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                file_repo::find_by_folder_after_id(db, user_id, folder_id, after_id, limit).await
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                file_repo::find_by_team_folder_after_id(db, team_id, folder_id, after_id, limit)
                    .await
            }
        }
        .map_err(|error| {
            tracing::warn!(error = %error, "WebDAV directory file page query failed");
            DavBackendError::new(DavBackendErrorKind::Internal)
        })
    }

    async fn read_directory_page_with_consistency(
        &self,
        request: DavDirectoryPageRequest<'_, AsterDavDirectoryCursor>,
        writer_authoritative: bool,
    ) -> Result<DavDirectoryPage<AsterDavDirEntry, AsterDavDirectoryCursor>, DavBackendError> {
        let folder_id = self
            .resolve_directory_id(request.path, writer_authoritative)
            .await?;
        let fetch_size = request
            .maximum_entries
            .checked_add(1)
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::InvalidInput))?;
        let fetch_size = usize_to_u64(fetch_size, "WebDAV directory page fetch size")
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::InvalidInput))?;

        let (folder_after, file_after) = match request.cursor {
            None => (None, None),
            Some(AsterDavDirectoryCursor::Folders(id)) => (Some(*id), None),
            Some(AsterDavDirectoryCursor::Files(id)) => {
                let files = self
                    .file_page(folder_id, Some(*id), fetch_size, writer_authoritative)
                    .await?;
                return self
                    .file_only_page(files, request.maximum_entries, writer_authoritative)
                    .await;
            }
        };

        let folders = self
            .folder_page(folder_id, folder_after, fetch_size, writer_authoritative)
            .await?;
        if folders.len() > request.maximum_entries {
            let returned = folders
                .into_iter()
                .take(request.maximum_entries)
                .collect::<Vec<_>>();
            let next_cursor = returned
                .last()
                .map(|folder| AsterDavDirectoryCursor::Folders(folder.id));
            let entries = returned
                .iter()
                .map(AsterDavDirEntry::from_folder)
                .collect::<Vec<_>>();
            return Ok(DavDirectoryPage {
                entries,
                next_cursor,
            });
        }

        let mut entries = folders
            .iter()
            .map(AsterDavDirEntry::from_folder)
            .collect::<Vec<_>>();
        let remaining = request.maximum_entries.saturating_sub(entries.len());
        if remaining == 0 {
            let last_id = folders.last().map(|folder| folder.id);
            let has_more_files = !self
                .file_page(folder_id, None, 1, writer_authoritative)
                .await?
                .is_empty();
            return Ok(DavDirectoryPage {
                entries,
                next_cursor: has_more_files
                    .then(|| AsterDavDirectoryCursor::Folders(last_id.unwrap_or_default())),
            });
        }

        let file_fetch_size = remaining
            .checked_add(1)
            .and_then(|value| usize_to_u64(value, "WebDAV file page fetch size").ok())
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::InvalidInput))?;
        let files = self
            .file_page(folder_id, file_after, file_fetch_size, writer_authoritative)
            .await?;
        let has_more_files = files.len() > remaining;
        let returned_files = files.into_iter().take(remaining).collect::<Vec<_>>();
        let last_file_id = returned_files.last().map(|file| file.id);
        entries.extend(
            self.file_entries(&returned_files, writer_authoritative)
                .await?,
        );
        Ok(DavDirectoryPage {
            entries,
            next_cursor: has_more_files
                .then(|| AsterDavDirectoryCursor::Files(last_file_id.unwrap_or_default())),
        })
    }

    async fn file_entries(
        &self,
        files: &[file_entity::Model],
        writer_authoritative: bool,
    ) -> Result<Vec<AsterDavDirEntry>, DavBackendError> {
        let db = if writer_authoritative {
            self.state.writer_db()
        } else {
            self.state.reader_db()
        };
        let file_ids = files.iter().map(|file| file.id).collect::<Vec<_>>();
        let revisions =
            crate::db::repository::revision_repo::current_revision_snapshots_by_file_ids(
                db, &file_ids,
            )
            .await
            .map_err(|error| {
                tracing::warn!(%error, "WebDAV current revision query failed");
                DavBackendError::new(DavBackendErrorKind::Internal)
            })?;
        files
            .iter()
            .map(|file| {
                let snapshot = revisions.get(&file.id).cloned().ok_or_else(|| {
                    tracing::warn!(
                        file_id = file.id,
                        "WebDAV directory entry has no current revision"
                    );
                    DavBackendError::new(DavBackendErrorKind::Internal)
                })?;
                Ok(AsterDavDirEntry::from_file_record(
                    file,
                    snapshot.revision,
                    snapshot.deltav_controlled,
                ))
            })
            .collect()
    }

    async fn file_only_page(
        &self,
        files: Vec<file_entity::Model>,
        maximum_entries: usize,
        writer_authoritative: bool,
    ) -> Result<DavDirectoryPage<AsterDavDirEntry, AsterDavDirectoryCursor>, DavBackendError> {
        let has_more = files.len() > maximum_entries;
        let returned = files.into_iter().take(maximum_entries).collect::<Vec<_>>();
        let next_cursor = has_more
            .then(|| AsterDavDirectoryCursor::Files(returned.last().map_or(0, |file| file.id)));
        Ok(DavDirectoryPage {
            entries: self.file_entries(&returned, writer_authoritative).await?,
            next_cursor,
        })
    }
}

impl DavDirectoryEnumerator for AsterDavFs {
    type Cursor = AsterDavDirectoryCursor;
    type Entry = AsterDavDirEntry;

    async fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Cursor>,
    ) -> Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError> {
        self.read_directory_page_with_consistency(request, false)
            .await
    }
}

impl DavDirectoryEnumerator for AsterDavWriteDirectoryEnumerator<'_> {
    type Cursor = AsterDavDirectoryCursor;
    type Entry = AsterDavDirEntry;

    async fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Cursor>,
    ) -> Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError> {
        self.dav_fs
            .read_directory_page_with_consistency(request, true)
            .await
    }
}

impl DavDownloadSource for AsterDavFs {
    type Metadata = AsterDavMeta;

    async fn metadata<'a>(&'a self, path: &'a DavPath) -> Result<Self::Metadata, DavBackendError> {
        self.resolve_download_target(path)
            .await
            .map_err(DavBackendError::from)?
            .map(|target| target.meta)
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::Unsupported))
    }

    async fn open_full<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        crate::webdav::observation::add_backend_open();
        self.open_download(path, None).await
    }

    async fn open_range<'a>(
        &'a self,
        path: &'a DavPath,
        range: HttpByteRange,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        crate::webdav::observation::add_backend_open();
        self.open_download(path, Some(range)).await
    }
}

impl AsterDavFs {
    async fn open_download(
        &self,
        path: &DavPath,
        range: Option<HttpByteRange>,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        let target = self
            .resolve_download_target(path)
            .await
            .map_err(DavBackendError::from)?
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::Unsupported))?;
        let expected_length = range.map_or_else(|| target.meta.len(), |range| range.length());
        let (offset, length) = range.map_or((None, None), |range| {
            (Some(range.start()), Some(range.length()))
        });
        let reader = self
            .open_download_stream_for_file(&target.file, &target.blob, offset, length)
            .await
            .map_err(DavBackendError::from)?;
        let stream = exact_length_stream(reader, expected_length);
        Ok(DavOpenedDownload::new(stream, expected_length))
    }
}

pub(crate) fn exact_length_stream(
    mut reader: Box<dyn AsyncRead + Unpin + Send>,
    expected_length: u64,
) -> DavContentStream {
    Box::pin(async_stream::stream! {
        let mut remaining = expected_length;
        let mut buffer = vec![0_u8; crate::storage::io_limits::DOWNLOAD_READER_BUFFER_BYTES];
        while remaining != 0 {
            let maximum = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            match reader.read(&mut buffer[..maximum]).await {
                Ok(0) => {
                    tracing::warn!(expected_length, remaining, "WebDAV download stream ended early");
                    yield Err(DavBackendError::new(DavBackendErrorKind::Internal));
                    return;
                }
                Ok(read) => {
                    let Ok(read_u64) = usize_to_u64(read, "WebDAV download chunk length") else {
                        yield Err(DavBackendError::new(DavBackendErrorKind::Internal));
                        return;
                    };
                    remaining -= read_u64;
                    yield Ok(bytes::Bytes::copy_from_slice(&buffer[..read]));
                }
                Err(error) => {
                    tracing::warn!(error = %error, expected_length, remaining, "WebDAV download stream failed");
                    yield Err(DavBackendError::new(DavBackendErrorKind::Internal));
                    return;
                }
            }
        }
    })
}

impl AsterDavFs {
    pub(crate) async fn open_write_with_precondition(
        &self,
        path: &DavPath,
        options: DavWriteOptions,
        file_precondition: Option<crate::services::workspace::storage::FileWritePrecondition>,
    ) -> Result<AsterDavWriteHandle, DavWriteError> {
        // Reject read-only WebDAV accounts before any temp file is staged or
        // request body is consumed. The authoritative recheck still runs
        // inside the store transaction at finish time; this precheck only
        // spares the client the upload.
        crate::services::workspace::scope::authorize_workspace_on(
            self.state.writer_db(),
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::UpdateContent,
            &self.access_constraints,
            &self.state.forge_stores.clock,
        )
        .await
        .map_err(to_fs_error)
        .map_err(DavBackendError::from)?;
        let (parent_id, filename) = path_resolver::resolve_parent_cached_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await
        .map_err(|error| match error {
            FsError::NotFound => DavBackendError::new(DavBackendErrorKind::Conflict),
            error => DavBackendError::from(error),
        })?;
        let existing_file =
            find_file_by_name_in_scope(&self.state, self.scope, parent_id, &filename)
                .await
                .map_err(DavBackendError::from)?;
        let existing_file_id = existing_file.map(|file| file.id);
        if options.create_new && existing_file_id.is_some() {
            return Err(DavBackendError::new(DavBackendErrorKind::AlreadyExists));
        }
        if !options.create && !options.create_new && existing_file_id.is_none() {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        }
        AsterDavWriteHandle::for_write_with_audit(
            self.app_state(),
            DavWriteOpenContext {
                scope: self.scope,
                access_constraints: self.access_constraints.clone(),
                folder_id: parent_id,
                filename,
                existing_file_id,
                declared_size: options.expected_length,
                payload_limit: self.payload_limit,
                root_folder_id: self.root_folder_id,
                lock_credentials: crate::services::files::lock::LockMutationCredentials::WebDav(
                    options.credentials,
                ),
                audit_ctx: self.audit_ctx.clone(),
                file_precondition,
            },
        )
        .await
        .map_err(|error| DavBackendError::from(error).into())
    }
}

impl DavWriteSystem for AsterDavFs {
    type Handle = AsterDavWriteHandle;

    async fn open_write<'a>(
        &'a self,
        path: &'a DavPath,
        options: DavWriteOptions,
    ) -> Result<Self::Handle, DavWriteError> {
        self.open_write_with_precondition(path, options, None).await
    }
}

impl DavFileSystem for AsterDavFs {
    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            if matches!(
                crate::webdav::deltav::classify_reserved_path(path),
                crate::webdav::deltav::ReservedDeltavPath::Version(_)
            ) {
                return self
                    .deltav_metadata(path)
                    .await
                    .map(|metadata| Box::new(metadata) as Box<dyn DavMetaData>)
                    .map_err(deltav_backend_to_fs_error);
            }
            let node = path_resolver::resolve_path_cached_for_read_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await?;

            let meta: Box<dyn DavMetaData> = match node {
                ResolvedNode::Root => Box::new(AsterDavMeta::root()),
                ResolvedNode::Folder(f) => Box::new(AsterDavMeta::from_folder(&f)),
                ResolvedNode::File(authorized) => {
                    let (file, _, revision) =
                        file_ops::load_current_download_snapshot(&self.state, authorized.id)
                            .await
                            .map_err(to_fs_error)?;
                    crate::services::workspace::storage::ensure_active_file_scope(
                        &file, self.scope,
                    )
                    .map_err(to_fs_error)?;
                    if file.folder_id != authorized.folder_id || file.name != authorized.name {
                        return Err(FsError::NotFound);
                    }
                    Box::new(AsterDavMeta::from_file(&file, revision.etag))
                }
            };

            Ok(meta)
        })
    }

    fn create_dir<'a>(
        &'a self,
        path: &'a DavPath,
        credentials: DavMutationCredentials,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), DavWriteError>> + Send + 'a>> {
        Box::pin(async move {
            let fs_error = |error: FsError| DavWriteError::from(DavBackendError::from(error));
            // MKCOL reaches the folder service directly, whose own authorization
            // carries no WebDAV constraints; the account-level read-only ceiling
            // must be enforced here with this filesystem's credential binding.
            if let Err(error) = crate::services::workspace::scope::authorize_workspace_on(
                self.state.writer_db(),
                self.scope,
                crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
                &self.access_constraints,
                &self.state.forge_stores.clock,
            )
            .await
            {
                return Err(self.write_error(error).await);
            }

            match path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await
            {
                Ok(_) => return Err(fs_error(FsError::Exists)),
                Err(FsError::NotFound) => {}
                Err(err) => return Err(fs_error(err)),
            }

            let (parent_id, name) = path_resolver::resolve_parent_cached_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await
            .map_err(fs_error)?;

            let state = self.app_state();
            // The folder service checks the parent's locks again in its transaction; a lock
            // that appeared since the request's check answers like that check would have.
            if let Err(error) = folder::create_in_scope(
                &state,
                self.scope(),
                &name,
                parent_id,
                crate::services::files::lock::LockMutationCredentials::WebDav(credentials),
                crate::services::workspace::activity::ActivitySource::Webdav,
                &self.access_constraints,
            )
            .await
            {
                return Err(self.write_error(error).await);
            }

            Ok(())
        })
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            // Same rationale as create_dir: the folder service mutates without
            // WebDAV credential constraints, so the account ceiling is checked
            // here before any resolution or deletion.
            crate::services::workspace::scope::authorize_workspace_on(
                self.state.writer_db(),
                self.scope,
                crate::services::workspace::scope::WorkspaceOperation::Delete,
                &self.access_constraints,
                &self.state.forge_stores.clock,
            )
            .await
            .map_err(to_fs_error)?;
            let node = path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await?;
            let folder = match node {
                ResolvedNode::Folder(f) => f,
                _ => return Err(FsError::Forbidden),
            };

            let state = self.app_state();
            let details = if audit::should_record(&state, audit::AuditAction::FolderDelete) {
                folder::audit_location_details_for_model(&state, self.scope, &folder).await
            } else {
                None
            };
            folder::delete_in_scope(
                &state,
                self.scope,
                folder.id,
                Some(MUTATION_FOLDER_TREE_LIMITS),
                crate::services::workspace::activity::ActivitySource::Webdav,
                &self.access_constraints,
            )
            .await
            .map_err(to_fs_error)?;
            audit::log_with_details(
                &state,
                &self.audit_ctx,
                audit::AuditAction::FolderDelete,
                crate::services::ops::audit::AuditEntityType::Folder,
                Some(folder.id),
                Some(&folder.name),
                || details,
            )
            .await;

            Ok(())
        })
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let node = path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                path,
                self.root_folder_id,
            )
            .await?;
            let file = match node {
                ResolvedNode::File(f) => f,
                _ => return Err(FsError::Forbidden),
            };

            let state = self.app_state();
            file_ops::delete_in_scope(
                &state,
                self.scope(),
                file.id,
                crate::services::workspace::activity::ActivitySource::Webdav,
            )
            .await
            .map_err(to_fs_error)?;

            Ok(())
        })
    }

    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let node = path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                from,
                self.root_folder_id,
            )
            .await?;

            let (dest_parent_id, dest_name) = path_resolver::resolve_parent_cached_in_scope(
                &self.state,
                self.scope,
                to,
                self.root_folder_id,
            )
            .await?;

            let state = self.app_state();
            delete_existing_destination_for_overwrite(
                &state,
                self.scope(),
                dest_parent_id,
                &dest_name,
                &self.audit_ctx,
                Some(MUTATION_FOLDER_TREE_LIMITS),
                &self.access_constraints,
            )
            .await?;

            match node {
                ResolvedNode::File(f) => {
                    file_ops::update_in_scope(
                        &state,
                        self.scope(),
                        self.access_constraints.clone(),
                        f.id,
                        Some(dest_name),
                        dest_parent_id.into(),
                        crate::services::workspace::activity::ActivitySource::Webdav,
                    )
                    .await
                    .map_err(to_fs_error)?;
                }
                ResolvedNode::Folder(f) => {
                    folder::update_in_scope(
                        &state,
                        self.scope(),
                        f.id,
                        Some(dest_name),
                        dest_parent_id.into(),
                        NullablePatch::Absent,
                        crate::services::workspace::activity::ActivitySource::Webdav,
                    )
                    .await
                    .map_err(to_fs_error)?;
                }
                ResolvedNode::Root => return Err(FsError::Forbidden),
            }

            Ok(())
        })
    }

    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let node = path_resolver::resolve_path_cached_in_scope(
                &self.state,
                self.scope,
                from,
                self.root_folder_id,
            )
            .await?;
            let (dest_parent_id, dest_name) = path_resolver::resolve_parent_cached_in_scope(
                &self.state,
                self.scope,
                to,
                self.root_folder_id,
            )
            .await?;

            let state = self.app_state();
            delete_existing_destination_for_overwrite(
                &state,
                self.scope(),
                dest_parent_id,
                &dest_name,
                &self.audit_ctx,
                Some(MUTATION_FOLDER_TREE_LIMITS),
                &self.access_constraints,
            )
            .await?;

            match node {
                ResolvedNode::File(f) => {
                    let copied = file_ops::duplicate_file_record_in_scope(
                        &state,
                        self.scope(),
                        &f,
                        dest_parent_id,
                        &dest_name,
                        crate::services::workspace::activity::ActivitySource::Webdav,
                    )
                    .await
                    .map_err(to_fs_error)?;
                    copy_visible_entity_properties(
                        &state,
                        EntityType::File,
                        f.id,
                        EntityType::File,
                        copied.id,
                    )
                    .await?;
                    storage_change::publish(
                        &state,
                        storage_change::StorageChangeEvent::new(
                            storage_change::StorageChangeKind::FileCreated,
                            self.scope(),
                            vec![copied.id],
                            vec![],
                            vec![copied.folder_id],
                        )
                        .with_storage_delta(copied.size),
                    );
                    if audit::should_record(&state, audit::AuditAction::FileCopy) {
                        let details = file_ops::audit_transfer_details_for_models(
                            &state,
                            self.scope(),
                            &f,
                            &copied,
                        )
                        .await;
                        audit::log_with_details(
                            &state,
                            &self.audit_ctx,
                            audit::AuditAction::FileCopy,
                            crate::services::ops::audit::AuditEntityType::File,
                            Some(copied.id),
                            Some(&copied.name),
                            || details,
                        )
                        .await;
                    }
                }
                ResolvedNode::Folder(f) => {
                    let (copied, storage_delta) =
                        folder::copy_folder_tree_in_scope_with_user_properties(
                            &state,
                            self.scope,
                            f.id,
                            dest_parent_id,
                            &dest_name,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                        )
                        .await
                        .map_err(to_fs_error)?;
                    storage_change::publish(
                        &state,
                        storage_change::StorageChangeEvent::new(
                            storage_change::StorageChangeKind::FolderCreated,
                            self.scope(),
                            vec![],
                            vec![copied.id],
                            vec![copied.parent_id],
                        )
                        .with_storage_delta(storage_delta),
                    );
                    copy_visible_folder_properties_for_copied_tree(
                        &state,
                        self.scope(),
                        f.id,
                        copied.id,
                    )
                    .await?;
                    if audit::should_record(&state, audit::AuditAction::FolderCopy) {
                        let details = folder::audit_transfer_details_for_models(
                            &state,
                            self.scope(),
                            &f,
                            &copied,
                        )
                        .await;
                        audit::log_with_details(
                            &state,
                            &self.audit_ctx,
                            audit::AuditAction::FolderCopy,
                            crate::services::ops::audit::AuditEntityType::Folder,
                            Some(copied.id),
                            Some(&copied.name),
                            || details,
                        )
                        .await;
                    }
                }
                ResolvedNode::Root => return Err(FsError::Forbidden),
            }

            Ok(())
        })
    }

    fn get_quota(&self) -> FsFuture<'_, (u64, Option<u64>)> {
        Box::pin(async move {
            let (storage_used, storage_quota) = match self.scope {
                WorkspaceStorageScope::Personal { user_id } => {
                    let user = user_repo::find_by_id(self.state.reader_db(), user_id)
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                    (user.storage_used, user.storage_quota)
                }
                WorkspaceStorageScope::Team { team_id, .. } => {
                    let team = team_repo::find_by_id(self.state.reader_db(), team_id)
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                    (team.storage_used, team.storage_quota)
                }
            };

            let used = i64_to_u64(storage_used, "webdav storage_used")
                .map_err(|_| FsError::GeneralFailure)?;
            let total = if storage_quota > 0 {
                Some(
                    i64_to_u64(storage_quota, "webdav storage_quota")
                        .map_err(|_| FsError::GeneralFailure)?,
                )
            } else {
                None // 无限
            };

            Ok((used, total))
        })
    }

    fn have_props<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            if matches!(
                crate::webdav::deltav::classify_reserved_path(path),
                crate::webdav::deltav::ReservedDeltavPath::Version(_)
            ) {
                return match self.deltav_dead_properties(path).await {
                    Ok(properties) => !properties.is_empty(),
                    Err(error) => {
                        tracing::warn!(kind = ?error.kind, "DeltaV dead-property existence lookup failed");
                        false
                    }
                };
            }
            let (entity_type, entity_id) =
                match resolve_entity_for_read(&self.state, self.scope, path, self.root_folder_id)
                    .await
                {
                    Some(v) => v,
                    None => return false,
                };
            property_repo::find_by_entity(self.state.reader_db(), entity_type, entity_id)
                .await
                .map(|props| {
                    props
                        .iter()
                        .any(|prop| !property_repo::is_protected_namespace(&prop.namespace))
                })
                .unwrap_or(false)
        })
    }

    fn get_props<'a>(&'a self, path: &'a DavPath, do_content: bool) -> FsFuture<'a, Vec<DavProp>> {
        Box::pin(async move {
            if matches!(
                crate::webdav::deltav::classify_reserved_path(path),
                crate::webdav::deltav::ReservedDeltavPath::Version(_)
            ) {
                return self
                    .deltav_dead_properties(path)
                    .await
                    .map_err(deltav_backend_to_fs_error);
            }
            let (entity_type, entity_id) =
                resolve_entity_for_read(&self.state, self.scope, path, self.root_folder_id)
                    .await
                    .ok_or(FsError::NotFound)?;

            let props =
                property_repo::find_by_entity(self.state.reader_db(), entity_type, entity_id)
                    .await
                    .map_err(|_| FsError::GeneralFailure)?;

            Ok(entity_props_to_dav_props(props, do_content))
        })
    }

    fn get_props_many<'a>(
        &'a self,
        paths: &'a [DavPath],
        do_content: bool,
    ) -> FsFuture<'a, HashMap<DavPath, Vec<DavProp>>> {
        Box::pin(async move {
            let mut target_paths: HashMap<(EntityType, i64), Vec<DavPath>> = HashMap::new();
            let mut targets = Vec::new();
            let mut result = HashMap::with_capacity(paths.len());
            for path in paths {
                if matches!(
                    crate::webdav::deltav::classify_reserved_path(path),
                    crate::webdav::deltav::ReservedDeltavPath::Version(_)
                ) {
                    result.insert(
                        path.clone(),
                        self.deltav_dead_properties(path)
                            .await
                            .map_err(deltav_backend_to_fs_error)?,
                    );
                    continue;
                }
                let Some(target) =
                    resolve_entity_for_read(&self.state, self.scope, path, self.root_folder_id)
                        .await
                else {
                    continue;
                };
                target_paths.entry(target).or_default().push(path.clone());
                targets.push(target);
            }

            let props = property_repo::find_by_entities(self.state.reader_db(), &targets)
                .await
                .map_err(|_| FsError::GeneralFailure)?;
            let mut props_by_target: HashMap<(EntityType, i64), Vec<DavProp>> = HashMap::new();
            for prop in props {
                if property_repo::is_protected_namespace(&prop.namespace) {
                    continue;
                }
                props_by_target
                    .entry((prop.entity_type, prop.entity_id))
                    .or_default()
                    .push(entity_prop_to_dav_prop(prop, do_content));
            }

            for (target, paths) in target_paths {
                let props = props_by_target.remove(&target).unwrap_or_default();
                for path in paths {
                    result.insert(path, props.clone());
                }
            }
            Ok(result)
        })
    }
}

impl AsterDavFs {
    pub(crate) async fn patch_properties(
        &self,
        path: &DavPath,
        patches: Vec<(bool, DavProp)>,
        conditions: DavMutationConditions<'_>,
    ) -> Result<Vec<(http::StatusCode, DavProp)>, DavWriteError> {
        match self.patch_properties_inner(path, patches, conditions).await {
            Ok(results) => Ok(results),
            Err(PatchFailure::FileSystem(error)) => Err(DavBackendError::from(error).into()),
            Err(PatchFailure::Product(error)) => Err(self.write_error(error).await),
        }
    }

    async fn patch_properties_inner(
        &self,
        path: &DavPath,
        patches: Vec<(bool, DavProp)>,
        conditions: DavMutationConditions<'_>,
    ) -> Result<Vec<(http::StatusCode, DavProp)>, PatchFailure> {
        {
            let (entity_type, entity_id) =
                resolve_entity(&self.state, self.scope, path, self.root_folder_id)
                    .await
                    .ok_or(FsError::NotFound)?;

            let protocol_plan = plan_atomic_proppatch(patches.iter().map(|(_, prop)| {
                property_repo::is_protected_namespace(prop.namespace.as_deref().unwrap_or(""))
            }));
            if !protocol_plan.apply {
                return Ok(patches
                    .into_iter()
                    .zip(protocol_plan.statuses)
                    .map(|((_, prop), status)| (status, prop))
                    .collect());
            }

            let txn = transaction::begin(self.state.writer_db())
                .await
                .map_err(|_| FsError::GeneralFailure)?;

            let access = crate::services::workspace::scope::authorize_workspace_on(
                &txn,
                self.scope,
                crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
                &self.access_constraints,
                &self.state.forge_stores.clock,
            )
            .await?;
            let credentials = conditions.lock_credentials();
            match entity_type {
                EntityType::File => {
                    let file = file_repo::find_by_id(&txn, entity_id).await?;
                    access.file(&file).await?;
                    let _file = crate::services::files::lock::enforce_file_mutation_on(
                        &txn,
                        &file,
                        &credentials,
                        access.clock(),
                    )
                    .await?;
                }
                EntityType::Folder => {
                    let folder = folder_repo::find_by_id(&txn, entity_id).await?;
                    access.folder(&folder).await?;
                    let _folder = crate::services::files::lock::enforce_folder_mutation_on(
                        &txn,
                        &folder,
                        aster_drive_model::types::LockDepth::Resource,
                        &credentials,
                        access.clock(),
                    )
                    .await?;
                }
            }

            let before_activity =
                crate::services::workspace::activity::ResourceSnapshot::lock_authorized(
                    &txn,
                    self.scope,
                    entity_type,
                    entity_id,
                )
                .await?;
            let mut applied = Vec::with_capacity(patches.len());

            for (set, prop) in &patches {
                let ns = prop.namespace.as_deref().unwrap_or("");
                let current =
                    property_repo::find_by_key(&txn, entity_type, entity_id, ns, &prop.name)
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                if *set {
                    let value = prop.xml.as_ref().map(|x| String::from_utf8_lossy(x));
                    if current
                        .as_ref()
                        .is_some_and(|current| current.value.as_deref() == value.as_deref())
                    {
                        applied.push(false);
                        continue;
                    }
                    property_repo::upsert(
                        &txn,
                        entity_type,
                        entity_id,
                        ns,
                        &prop.name,
                        value.as_deref(),
                    )
                    .await
                    .map_err(|_| FsError::GeneralFailure)?;
                    applied.push(true);
                } else {
                    if current.is_none() {
                        applied.push(false);
                        continue;
                    }
                    property_repo::delete_prop(&txn, entity_type, entity_id, ns, &prop.name)
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                    applied.push(true);
                }
            }

            let changed = applied.iter().any(|applied| *applied);
            let mut controlled_revision_file_id = None;
            if changed && matches!(entity_type, EntityType::File) {
                let file = file_repo::find_by_id(&txn, entity_id)
                    .await
                    .map_err(|_| FsError::GeneralFailure)?;
                let history =
                    crate::db::repository::revision_repo::find_history_by_file_id(&txn, file.id)
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                if history.deltav_controlled_at.is_some() {
                    let _usage =
                        crate::services::workspace::storage::lock_storage_usage(&txn, self.scope)
                            .await?;
                    if file.size > 0 {
                        crate::services::workspace::storage::check_quota(
                            &txn, self.scope, file.size,
                        )
                        .await?;
                    }
                    let actor_username =
                        crate::services::workspace::storage::load_scope_actor_username(
                            &txn, self.scope,
                        )
                        .await
                        .map_err(|_| FsError::GeneralFailure)?;
                    file_repo::increment_blob_ref_count(&txn, file.blob_id, access.now()).await?;
                    crate::db::repository::revision_repo::append(
                        &txn,
                        file.id,
                        None,
                        crate::db::repository::revision_repo::NewRevision {
                            blob_id: file.blob_id,
                            logical_size: file.size,
                            mime_type: &file.mime_type,
                            content_sha256: None,
                            creator_user_id: Some(self.scope.actor_user_id()),
                            creator_display_name: &actor_username,
                            comment: None,
                            reason:
                                crate::db::repository::revision_repo::RevisionReason::PropertyChange,
                            created_at: access.now(),
                            etag: None,
                        },
                    )
                    .await
                    .map_err(|_| FsError::GeneralFailure)?;
                    if file.size != 0 {
                        crate::services::workspace::storage::update_storage_used(
                            &txn, self.scope, file.size,
                        )
                        .await?;
                    }
                    controlled_revision_file_id = Some(file.id);
                }
            }

            if changed {
                let ctx = crate::services::workspace::activity::ActivityContext::actor(
                    &txn,
                    self.scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Webdav,
                    access.now(),
                )
                .await?;
                for ((set, prop), applied) in patches.iter().zip(&applied) {
                    if !applied {
                        continue;
                    }
                    before_activity.record(&txn,&ctx,crate::services::workspace::activity::ActivityChange::with_details(
                        if *set { audit::AuditAction::PropertySet } else { audit::AuditAction::PropertyDelete },
                        serde_json::json!({"namespace":prop.namespace.as_deref().unwrap_or(""),"property_name":prop.name})
                    )).await?;
                }
            }

            transaction::commit(txn)
                .await
                .map_err(|_| FsError::GeneralFailure)?;

            if let Some(file_id) = controlled_revision_file_id {
                crate::services::content::version::cleanup_excess(&self.state, file_id).await?;
            }

            for ((set, prop), applied) in patches.iter().zip(applied.iter()) {
                if !*applied {
                    continue;
                }
                let ns = prop.namespace.as_deref().unwrap_or("");
                let entity_type_label = entity_type.as_str();
                audit::log_with_details(
                    &self.state,
                    &self.audit_ctx,
                    if *set {
                        audit::AuditAction::PropertySet
                    } else {
                        audit::AuditAction::PropertyDelete
                    },
                    audit::AuditEntityType::from_entity_type(entity_type),
                    Some(entity_id),
                    None,
                    || {
                        audit::details(audit::PropertyAuditDetails {
                            entity_type: entity_type_label,
                            namespace: ns,
                            name: &prop.name,
                        })
                    },
                )
                .await;
            }

            Ok(patches
                .into_iter()
                .zip(protocol_plan.statuses)
                .map(|((_, prop), status)| (status, prop))
                .collect())
        }
    }
}

fn entity_props_to_dav_props(
    props: Vec<aster_drive_model::entities::entity_property::Model>,
    do_content: bool,
) -> Vec<DavProp> {
    props
        .into_iter()
        .filter(|p| !property_repo::is_protected_namespace(&p.namespace))
        .map(|p| entity_prop_to_dav_prop(p, do_content))
        .collect()
}

fn entity_prop_to_dav_prop(
    prop: aster_drive_model::entities::entity_property::Model,
    do_content: bool,
) -> DavProp {
    DavProp {
        name: prop.name,
        prefix: None,
        namespace: if prop.namespace.is_empty() {
            None
        } else {
            Some(prop.namespace)
        },
        xml: if do_content {
            prop.value.map(|value| value.into_bytes())
        } else {
            None
        },
    }
}

/// 从 DavPath 解析出 (entity_type, entity_id)
async fn resolve_entity(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    path: &DavPath,
    root_folder_id: Option<i64>,
) -> Option<(EntityType, i64)> {
    match path_resolver::resolve_path_cached_in_scope(state, scope, path, root_folder_id).await {
        Ok(ResolvedNode::File(f)) => Some((EntityType::File, f.id)),
        Ok(ResolvedNode::Folder(f)) => Some((EntityType::Folder, f.id)),
        _ => None,
    }
}

async fn resolve_entity_for_read(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    path: &DavPath,
    root_folder_id: Option<i64>,
) -> Option<(EntityType, i64)> {
    match path_resolver::resolve_path_cached_for_read_in_scope(state, scope, path, root_folder_id)
        .await
    {
        Ok(ResolvedNode::File(f)) => Some((EntityType::File, f.id)),
        Ok(ResolvedNode::Folder(f)) => Some((EntityType::Folder, f.id)),
        _ => None,
    }
}

async fn copy_visible_entity_properties(
    state: &PrimaryAppState,
    src_entity_type: EntityType,
    src_entity_id: i64,
    dest_entity_type: EntityType,
    dest_entity_id: i64,
) -> Result<(), FsError> {
    copy_visible_entity_properties_on(
        state.writer_db(),
        src_entity_type,
        src_entity_id,
        dest_entity_type,
        dest_entity_id,
    )
    .await
}

async fn copy_visible_entity_properties_on<C: ConnectionTrait>(
    db: &C,
    src_entity_type: EntityType,
    src_entity_id: i64,
    dest_entity_type: EntityType,
    dest_entity_id: i64,
) -> Result<(), FsError> {
    let props = property_repo::find_by_entity(db, src_entity_type, src_entity_id)
        .await
        .map_err(|_| FsError::GeneralFailure)?;

    for prop in props {
        if property_repo::is_protected_namespace(&prop.namespace) {
            continue;
        }
        property_repo::upsert(
            db,
            dest_entity_type,
            dest_entity_id,
            &prop.namespace,
            &prop.name,
            prop.value.as_deref(),
        )
        .await
        .map_err(|_| FsError::GeneralFailure)?;
    }

    Ok(())
}

async fn load_child_folders_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_ids: &[i64],
) -> Result<Vec<aster_drive_model::entities::folder::Model>, FsError> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_children_in_parents(state.writer_db(), user_id, parent_ids).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_team_children_in_parents(state.writer_db(), team_id, parent_ids).await
        }
    }
    .map_err(|_| FsError::GeneralFailure)
}

async fn copy_visible_folder_properties_for_copied_tree(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    src_root_id: i64,
    dest_root_id: i64,
) -> Result<(), FsError> {
    let mut frontier = vec![(src_root_id, dest_root_id)];

    while !frontier.is_empty() {
        for (src_folder_id, dest_folder_id) in &frontier {
            copy_visible_entity_properties(
                state,
                EntityType::Folder,
                *src_folder_id,
                EntityType::Folder,
                *dest_folder_id,
            )
            .await?;
        }

        let src_folder_ids: Vec<i64> = frontier.iter().map(|(src, _)| *src).collect();
        let dest_folder_ids: Vec<i64> = frontier.iter().map(|(_, dest)| *dest).collect();
        let dest_parent_by_src: HashMap<i64, i64> = frontier.iter().copied().collect();

        let (src_children, dest_children) = tokio::try_join!(
            load_child_folders_in_scope(state, scope, &src_folder_ids),
            load_child_folders_in_scope(state, scope, &dest_folder_ids),
        )?;

        let dest_child_by_parent_and_name: HashMap<(i64, String), i64> = dest_children
            .into_iter()
            .filter_map(|folder| {
                folder
                    .parent_id
                    .map(|parent_id| ((parent_id, folder.name), folder.id))
            })
            .collect();

        let mut next_frontier = Vec::with_capacity(src_children.len());
        for src_child in src_children {
            let Some(src_parent_id) = src_child.parent_id else {
                return Err(FsError::GeneralFailure);
            };
            let Some(dest_parent_id) = dest_parent_by_src.get(&src_parent_id).copied() else {
                return Err(FsError::GeneralFailure);
            };
            let Some(dest_child_id) = dest_child_by_parent_and_name
                .get(&(dest_parent_id, src_child.name.clone()))
                .copied()
            else {
                return Err(FsError::GeneralFailure);
            };
            next_frontier.push((src_child.id, dest_child_id));
        }

        frontier = next_frontier;
    }

    Ok(())
}

async fn find_file_by_name_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    name: &str,
) -> Result<Option<aster_drive_model::entities::file::Model>, FsError> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            file_repo::find_by_name_in_folder(state.writer_db(), user_id, folder_id, name).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, folder_id, name)
                .await
        }
    }
    .map_err(|_| FsError::GeneralFailure)
}

async fn find_folder_by_name_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<aster_drive_model::entities::folder::Model>, FsError> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_by_name_in_parent(state.writer_db(), user_id, parent_id, name).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, parent_id, name)
                .await
        }
    }
    .map_err(|_| FsError::GeneralFailure)
}

async fn delete_existing_destination_for_overwrite(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
    audit_ctx: &AuditContext,
    traversal_limits: Option<folder::FolderTreeTraversalLimits>,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
) -> Result<(), FsError> {
    if let Some(existing) = find_file_by_name_in_scope(state, scope, parent_id, name).await? {
        let details = if audit::should_record(state, audit::AuditAction::FileDelete) {
            file_ops::audit_location_details_for_model(state, scope, &existing).await
        } else {
            None
        };
        aster_forge_db::transaction::with_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                file_ops::delete_in_scope_on(
                    txn,
                    scope,
                    existing.id,
                    &crate::services::files::lock::LockMutationCredentials::None,
                    crate::services::workspace::activity::ActivitySource::Webdav,
                    &state.forge_stores.clock,
                )
                .await?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileTrashed,
                    scope,
                    vec![existing.id],
                    vec![],
                    vec![existing.folder_id],
                ));
                Ok::<_, crate::errors::AsterError>(())
            },
        )
        .await
        .map_err(to_fs_error)?;
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FileDelete,
            crate::services::ops::audit::AuditEntityType::File,
            Some(existing.id),
            Some(&existing.name),
            || details,
        )
        .await;
    }

    if let Some(existing) = find_folder_by_name_in_scope(state, scope, parent_id, name).await? {
        let details = if audit::should_record(state, audit::AuditAction::FolderDelete) {
            folder::audit_location_details_for_model(state, scope, &existing).await
        } else {
            None
        };
        folder::delete_in_scope(
            state,
            scope,
            existing.id,
            traversal_limits,
            crate::services::workspace::activity::ActivitySource::Webdav,
            access_constraints,
        )
        .await
        .map_err(to_fs_error)?;
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FolderDelete,
            crate::services::ops::audit::AuditEntityType::Folder,
            Some(existing.id),
            Some(&existing.name),
            || details,
        )
        .await;
    }

    Ok(())
}

/// AsterError → FsError 映射
fn map_product_mutation_error(error: crate::errors::AsterError) -> AsterDavMutationError {
    if error.api_error_code() == crate::api::api_error_code::ApiErrorCode::TrashPurgeInProgress {
        AsterDavMutationError::Conflict
    } else {
        match (error.blocking_lock(), &error) {
            (Some(fact), _) => AsterDavMutationError::Locked(fact),
            // A lock check that found the tree changed under it, not a lock that refused.
            (None, crate::errors::AsterError::ResourceLocked(_)) => AsterDavMutationError::Conflict,
            (None, _) => AsterDavMutationError::FileSystem(to_fs_error(error)),
        }
    }
}

fn to_fs_error(err: crate::errors::AsterError) -> FsError {
    match &err {
        _ if err.api_error_code()
            == crate::api::api_error_code::ApiErrorCode::TrashPurgeInProgress =>
        {
            FsError::Forbidden
        }
        crate::errors::AsterError::FileNotFound(_)
        | crate::errors::AsterError::FolderNotFound(_)
        | crate::errors::AsterError::RecordNotFound(_) => FsError::NotFound,

        crate::errors::AsterError::AuthForbidden(_) => FsError::Forbidden,

        crate::errors::AsterError::StorageQuotaExceeded(_)
        | crate::errors::AsterError::OperationResourceLimitExceeded(_) => {
            FsError::InsufficientStorage
        }

        crate::errors::AsterError::FileTooLarge(_) => FsError::TooLarge,

        _ if file_repo::is_any_duplicate_name_error(&err)
            || folder_repo::is_any_duplicate_name_error(&err) =>
        {
            FsError::Exists
        }

        _ => FsError::GeneralFailure,
    }
}

/// Checks the request's HTTP preconditions again in a mutation step's transaction, when the
/// step changes the request target itself.
async fn revalidate_http_conditions<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    path: &DavPath,
    conditions: &DavMutationConditions<'_>,
) -> Result<(), AsterDavMutationError> {
    if path != conditions.http_target {
        return Ok(());
    }

    let node = path_resolver::resolve_path_in_scope(db, scope, path, root_folder_id)
        .await
        .map_err(AsterDavMutationError::FileSystem)?;
    let (etag, last_modified) = match node {
        ResolvedNode::Root => (None, None),
        ResolvedNode::Folder(folder) => (
            Some(format!("dir-{}", folder.updated_at.timestamp())),
            Some(metadata::to_system_time(folder.updated_at)),
        ),
        ResolvedNode::File(file) => (
            Some(
                crate::db::repository::revision_repo::current_etag(db, file.id)
                    .await
                    .map_err(|_| AsterDavMutationError::Backend)?,
            ),
            Some(metadata::to_system_time(file.updated_at)),
        ),
    };
    let plan = plan_http_conditionals(
        conditions.http_method,
        conditions.http_headers,
        DavConditionalResource {
            exists: true,
            etag: etag.as_deref(),
            last_modified,
        },
    )
    .map_err(|_| AsterDavMutationError::Backend)?;
    if plan.outcome == DavConditionalOutcome::Proceed {
        Ok(())
    } else {
        Err(AsterDavMutationError::PreconditionFailed)
    }
}

impl AsterDavFs {
    /// The response form of a change the product refused: the lock that refused it, as this
    /// mount shows it, or the backend failure.
    pub(crate) async fn write_error(&self, error: crate::errors::AsterError) -> DavWriteError {
        match error.blocking_lock() {
            Some(fact) => self.locked_write_error(fact).await,
            None => DavBackendError::from(to_fs_error(error)).into(),
        }
    }

    /// [`DavWriteError::Locked`] for the lock `fact` names.
    pub(crate) async fn locked_write_error(
        &self,
        fact: crate::errors::BlockingLockFact,
    ) -> DavWriteError {
        DavWriteError::Locked {
            lock_root: lock::response_lock_root(
                self.state.writer_db(),
                self.scope,
                self.root_folder_id,
                fact.lock_id,
            )
            .await,
            token_submitted: fact.token_submitted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_db::DatabaseConfig;

    async fn test_db() -> sea_orm::DatabaseConnection {
        crate::db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("WebDAV backend test database should connect")
        .writer()
        .clone()
    }

    async fn revalidate_root_with_if_match(
        value: &'static str,
    ) -> Result<(), AsterDavMutationError> {
        let db = test_db().await;
        let path = DavPath::new("/").unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::IF_MATCH,
            http::HeaderValue::from_static(value),
        );
        let credentials = DavMutationCredentials::without_tokens(
            crate::services::files::lock::webdav_principal(1),
        );
        let conditions = DavMutationConditions {
            credentials: &credentials,
            http_headers: &headers,
            http_method: aster_forge_webdav::DavMethod::Delete,
            http_target: &path,
        };

        let txn = aster_forge_db::transaction::begin(&db).await.unwrap();
        let result = revalidate_http_conditions(
            &txn,
            WorkspaceStorageScope::Personal { user_id: 1 },
            None,
            &path,
            &conditions,
        )
        .await;
        aster_forge_db::transaction::rollback(txn).await.unwrap();
        result
    }

    #[tokio::test]
    async fn atomic_target_revalidation_rejects_mismatching_condition_on_root() {
        assert!(matches!(
            revalidate_root_with_if_match("\"missing-root-etag\"").await,
            Err(AsterDavMutationError::PreconditionFailed)
        ));
    }

    #[tokio::test]
    async fn atomic_target_revalidation_accepts_if_match_star_on_root() {
        revalidate_root_with_if_match("*")
            .await
            .expect("If-Match star should match the existing WebDAV root");
    }
}
