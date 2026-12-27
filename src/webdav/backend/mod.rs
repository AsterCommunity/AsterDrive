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
use chrono::Utc;
use std::collections::HashMap;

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
use aster_drive_model::entities::{file as file_entity, file_blob};
use aster_drive_model::types::EntityType;
use aster_forge_utils::http_range::HttpByteRange;
use aster_forge_utils::numbers::{i64_to_u64, usize_to_u64};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavContentStream, DavDirectoryEnumerator,
    DavDirectoryPage, DavDirectoryPageRequest, DavFileSystem, DavLockError, DavLockRefusal,
    DavMetaData, DavOpenedDownload, DavRepresentation, DavResolve, DavResolveError, DavTarget,
    DavWriteError, DavWriteMode, DavWriteOptions, DavWriteSystem,
};
use aster_forge_webdav::ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId};
use aster_forge_webdav::wire::headers::IfHeader;

pub(crate) use deltav::AuthorizedDeltavRevision;
pub use metadata::AsterDavMeta;

/// The resolved state of one WebDAV request target.
#[derive(Debug, Clone)]
pub(crate) enum DriveDavTargetState {
    Root,
    Folder(aster_drive_model::entities::folder::Model),
    File {
        file: file_entity::Model,
        versioning: aster_forge_webdav::discovery::capability::DavVersioningState,
    },
    DeltavRevision(AuthorizedDeltavRevision),
    Unmapped,
}

/// A path resolved once for one request, by the product's resolver.
#[derive(Debug, Clone)]
pub struct DriveDavTarget {
    path: DavPath,
    state: DriveDavTargetState,
    reserved: bool,
}

impl DriveDavTarget {
    pub(crate) fn state(&self) -> &DriveDavTargetState {
        &self.state
    }

    pub(crate) fn is_collection(&self) -> bool {
        matches!(
            self.state,
            DriveDavTargetState::Root | DriveDavTargetState::Folder(_)
        )
    }

    pub(crate) fn reserved(&self) -> bool {
        self.reserved
    }

    pub(crate) fn file_model(&self) -> Option<&file_entity::Model> {
        match &self.state {
            DriveDavTargetState::File { file, .. } => Some(file),
            DriveDavTargetState::DeltavRevision(revision) => Some(&revision.file),
            _ => None,
        }
    }
}

impl DavTarget for DriveDavTarget {
    fn path(&self) -> &DavPath {
        &self.path
    }
}

pub(crate) struct AsterDavDownloadFile {
    pub(crate) file: file_entity::Model,
    pub(crate) blob: file_blob::Model,
    pub(crate) meta: AsterDavMeta,
}

/// One selected representation: its metadata and its bytes belong to the same version.
pub struct AsterDavRepresentation {
    filesystem: AsterDavFs,
    file: file_entity::Model,
    blob: file_blob::Model,
    meta: AsterDavMeta,
}

impl std::fmt::Debug for AsterDavRepresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsterDavRepresentation")
            .field("file_id", &self.file.id)
            .field("blob_id", &self.blob.id)
            .finish()
    }
}

impl DavMetaData for AsterDavRepresentation {
    fn content_length(&self) -> u64 {
        self.meta.content_length()
    }

    fn modified(&self) -> Option<std::time::SystemTime> {
        self.meta.modified()
    }

    fn is_dir(&self) -> bool {
        self.meta.is_dir()
    }

    fn etag(&self) -> Option<aster_forge_webdav::ports::backend::DavEntityTag> {
        self.meta.etag()
    }

    fn content_type(&self) -> Option<&str> {
        self.meta.content_type()
    }

    fn content_language(&self) -> Option<&str> {
        self.meta.content_language()
    }

    fn created(&self) -> Option<std::time::SystemTime> {
        self.meta.created()
    }
}

impl DavRepresentation for AsterDavRepresentation {
    async fn open(
        &self,
        range: Option<HttpByteRange>,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        self.filesystem
            .open_representation(&self.file, &self.blob, &self.meta, range)
            .await
    }
}

/// The request credentials and lock tokens a WebDAV mutation re-checks in its transaction.
#[derive(Clone, Copy)]
pub struct DavMutationConditions<'a> {
    pub(crate) submitted_tokens: &'a [String],
    pub(crate) credentials: &'a DavMutationCredentials,
}

impl<'a> DavMutationConditions<'a> {
    /// Builds the conditions of a mutation with the lock tokens it submitted and its credentials.
    #[must_use]
    pub const fn new(
        submitted_tokens: &'a [String],
        credentials: &'a DavMutationCredentials,
    ) -> Self {
        Self {
            submitted_tokens,
            credentials,
        }
    }
}

/// Why a WebDAV mutation step a product port runs was refused or failed.
#[derive(Debug)]
pub enum AsterDavMutationError {
    FileSystem(DavBackendError),
    Locked(DavLockRefusal),
    Conflict,
    PreconditionFailed,
    Backend,
}

impl std::fmt::Display for AsterDavMutationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FileSystem(error) => write!(formatter, "webdav filesystem error: {error:?}"),
            Self::Locked(refusal) => write!(formatter, "webdav resource locked: {refusal}"),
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

impl std::fmt::Debug for AsterDavFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsterDavFs")
            .field("scope", &self.scope)
            .field("root_folder_id", &self.root_folder_id)
            .finish()
    }
}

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
    writer_authoritative: bool,
    submitted_lock_tokens: Vec<String>,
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
            writer_authoritative: false,
            submitted_lock_tokens: Vec::new(),
        }
    }

    pub(crate) fn with_writer_authoritative(mut self, authoritative: bool) -> Self {
        self.writer_authoritative = authoritative;
        self
    }

    pub(crate) fn with_submitted_lock_tokens(mut self, tokens: Vec<String>) -> Self {
        self.submitted_lock_tokens = tokens;
        self
    }

    pub(crate) fn submitted_lock_tokens(&self) -> &[String] {
        &self.submitted_lock_tokens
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

    pub(crate) fn access_constraints(
        &self,
    ) -> &crate::services::workspace::scope::WorkspaceAccessConstraints {
        &self.access_constraints
    }

    /// Runs the product authorization check for a workspace operation against
    /// this filesystem's access constraints.
    pub(crate) async fn authorize_workspace_operation(
        &self,
        operation: crate::services::workspace::scope::WorkspaceOperation,
    ) -> Result<(), crate::errors::AsterError> {
        match operation.mutates() {
            true => {
                crate::services::workspace::scope::authorize_workspace_mutation(
                    self.state.writer_db(),
                    self.scope,
                    operation,
                    &self.access_constraints,
                )
                .await
            }
            false => crate::services::workspace::scope::authorize_workspace_on(
                self.state.writer_db(),
                self.scope,
                operation,
                &self.access_constraints,
            )
            .await
            .map(|_| ()),
        }
    }

    pub(crate) fn scope(&self) -> WorkspaceStorageScope {
        self.scope
    }

    pub(crate) fn root_folder_id(&self) -> Option<i64> {
        self.root_folder_id
    }

    pub(crate) fn audit_context(&self) -> &AuditContext {
        &self.audit_ctx
    }

    pub(crate) fn writer_authoritative(&self) -> bool {
        self.writer_authoritative
    }

    async fn resolve_ordinary_node(&self, path: &DavPath) -> Result<ResolvedNode, DavBackendError> {
        if self.writer_authoritative {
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
    }

    pub(crate) async fn resolve_download_target(
        &self,
        path: &DavPath,
    ) -> Result<Option<AsterDavDownloadFile>, DavBackendError> {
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
                .map_err(to_backend_error)?;
        crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
            .map_err(to_backend_error)?;
        if file.folder_id != authorized.folder_id || file.name != authorized.name {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        }
        let meta = AsterDavMeta::from_file(&file, revision.etag);

        Ok(Some(AsterDavDownloadFile { file, blob, meta }))
    }

    pub(crate) async fn open_download_stream_for_file(
        &self,
        file: &file_entity::Model,
        blob: &file_blob::Model,
        offset: Option<u64>,
        length: Option<u64>,
    ) -> Result<Box<dyn AsyncRead + Unpin + Send>, DavBackendError> {
        let stream: Box<dyn AsyncRead + Unpin + Send> = if blob.is_virtual_empty() {
            Box::new(tokio::io::empty())
        } else {
            let storage_path = blob
                .storage_path_for_connector()
                .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::Internal))?;
            let policy = self
                .state
                .policy_snapshot
                .get_policy(blob.policy_id)
                .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::Internal))?;
            let driver = self
                .state
                .driver_registry
                .get_driver(&policy)
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;

            match offset {
                Some(offset) => driver
                    .get_range(storage_path, offset, length)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::NotFound))?,
                None => driver
                    .get_stream(storage_path)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::NotFound))?,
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

    async fn open_representation(
        &self,
        file: &file_entity::Model,
        blob: &file_blob::Model,
        meta: &AsterDavMeta,
        range: Option<HttpByteRange>,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        crate::webdav::observation::add_backend_open();
        let expected_length = range.map_or_else(|| meta.content_length(), |range| range.length());
        let (offset, length) = range.map_or((None, None), |range| {
            (Some(range.start()), Some(range.length()))
        });
        let reader = self
            .open_download_stream_for_file(file, blob, offset, length)
            .await?;
        let stream = exact_length_stream(reader, expected_length);
        Ok(DavOpenedDownload::new(stream, expected_length))
    }

    /// Builds the representation for GET/HEAD from a resolved target.
    pub async fn representation_for_target(
        &self,
        target: &DriveDavTarget,
    ) -> Result<AsterDavRepresentation, DavBackendError> {
        match &target.state {
            DriveDavTargetState::File {
                file: authorized, ..
            } => {
                let (file, blob, revision) =
                    file_ops::load_current_download_snapshot(&self.state, authorized.id)
                        .await
                        .map_err(to_backend_error)?;
                crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
                    .map_err(to_backend_error)?;
                if file.folder_id != authorized.folder_id || file.name != authorized.name {
                    return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
                }
                let meta = AsterDavMeta::from_file(&file, revision.etag);
                Ok(AsterDavRepresentation {
                    filesystem: self.clone(),
                    file,
                    blob,
                    meta,
                })
            }
            DriveDavTargetState::DeltavRevision(revision) => {
                let meta = AsterDavMeta::from_revision(&revision.file, &revision.revision);
                Ok(AsterDavRepresentation {
                    filesystem: self.clone(),
                    file: revision.file.clone(),
                    blob: revision.blob.clone(),
                    meta,
                })
            }
            DriveDavTargetState::Root
            | DriveDavTargetState::Folder(_)
            | DriveDavTargetState::Unmapped => {
                Err(DavBackendError::new(DavBackendErrorKind::Unsupported))
            }
        }
    }

    async fn resolve_directory_id(
        &self,
        target: &DriveDavTarget,
    ) -> Result<Option<i64>, DavBackendError> {
        match &target.state {
            DriveDavTargetState::Root => Ok(self.root_folder_id),
            DriveDavTargetState::Folder(folder) => Ok(Some(folder.id)),
            DriveDavTargetState::File { .. } | DriveDavTargetState::DeltavRevision(_) => {
                Err(DavBackendError::new(DavBackendErrorKind::Forbidden))
            }
            DriveDavTargetState::Unmapped => {
                Err(DavBackendError::new(DavBackendErrorKind::NotFound))
            }
        }
    }

    async fn folder_page(
        &self,
        parent_id: Option<i64>,
        after_id: Option<i64>,
        limit: u64,
    ) -> Result<Vec<aster_drive_model::entities::folder::Model>, DavBackendError> {
        let db = if self.writer_authoritative {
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
    ) -> Result<Vec<file_entity::Model>, DavBackendError> {
        let db = if self.writer_authoritative {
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

    async fn file_entries(
        &self,
        files: &[file_entity::Model],
    ) -> Result<Vec<AsterDavDirEntry>, DavBackendError> {
        let db = if self.writer_authoritative {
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
    ) -> Result<DavDirectoryPage<AsterDavDirEntry, AsterDavDirectoryCursor>, DavBackendError> {
        let has_more = files.len() > maximum_entries;
        let returned = files.into_iter().take(maximum_entries).collect::<Vec<_>>();
        let next_cursor = has_more
            .then(|| AsterDavDirectoryCursor::Files(returned.last().map_or(0, |file| file.id)));
        Ok(DavDirectoryPage {
            entries: self.file_entries(&returned).await?,
            next_cursor,
        })
    }

    /// Reads the storage used and quota of the workspace this filesystem is scoped to.
    pub async fn get_quota(&self) -> Result<(u64, Option<u64>), DavBackendError> {
        let (storage_used, storage_quota) = match self.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                let profile =
                    crate::db::repository::account_profile_repo::find_by_id(
                        self.state.reader_db(),
                        user_id,
                    )
                    .await
                    .map_err(to_backend_error)?
                    .ok_or_else(|| {
                        to_backend_error(crate::errors::AsterError::record_not_found(format!(
                            "profile for user #{user_id}"
                        )))
                    })?;
                (profile.storage_used, profile.storage_quota)
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                let team = team_repo::find_by_id(self.state.reader_db(), team_id)
                    .await
                    .map_err(to_backend_error)?;
                (team.storage_used, team.storage_quota)
            }
        };

        let used = i64_to_u64(storage_used, "webdav storage_used")
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
        let total = if storage_quota > 0 {
            Some(
                i64_to_u64(storage_quota, "webdav storage_quota")
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?,
            )
        } else {
            None // 无限
        };

        Ok((used, total))
    }

    /// Reads dead properties for each path, in one query per entity; a missing path has none.
    pub async fn get_props_many(
        &self,
        paths: &[DavPath],
        do_content: bool,
    ) -> Result<HashMap<DavPath, Vec<aster_forge_webdav::ports::backend::DavProp>>, DavBackendError>
    {
        let mut target_paths: HashMap<(EntityType, i64), Vec<DavPath>> = HashMap::new();
        let mut targets = Vec::new();
        let mut result = HashMap::with_capacity(paths.len());
        for path in paths {
            if matches!(
                crate::webdav::deltav::classify_reserved_path(path),
                crate::webdav::deltav::ReservedDeltavPath::Version(_)
            ) {
                result.insert(path.clone(), self.deltav_dead_properties(path).await?);
                continue;
            }
            let Some(target) =
                resolve_entity_for_read(&self.state, self.scope, path, self.root_folder_id).await
            else {
                continue;
            };
            target_paths.entry(target).or_default().push(path.clone());
            targets.push(target);
        }

        let props = property_repo::find_by_entities(self.state.reader_db(), &targets)
            .await
            .map_err(to_backend_error)?;
        let mut props_by_target: HashMap<
            (EntityType, i64),
            Vec<aster_forge_webdav::ports::backend::DavProp>,
        > = HashMap::new();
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
    }

    /// Applies PROPPATCH-style dead-property patches to one path in a writer transaction.
    pub async fn patch_properties<'a>(
        &'a self,
        path: &'a DavPath,
        patches: Vec<(bool, aster_forge_webdav::ports::backend::DavProp)>,
        conditions: Option<DavMutationConditions<'a>>,
    ) -> Result<
        Vec<(
            http::StatusCode,
            aster_forge_webdav::ports::backend::DavProp,
        )>,
        DavBackendError,
    > {
        let (entity_type, entity_id) =
            resolve_entity(&self.state, self.scope, path, self.root_folder_id)
                .await
                .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::NotFound))?;

        let txn = transaction::begin_write(self.state.writer_db())
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;

        let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
            &txn,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
            &self.access_constraints,
        )
        .await
        .map_err(to_backend_error)?;
        let credentials = match &conditions {
            Some(conditions) => {
                crate::services::files::lock::LockMutationCredentials::SubmittedTokens(
                    conditions.submitted_tokens.to_vec(),
                )
            }
            None => crate::services::files::lock::LockMutationCredentials::None,
        };
        match entity_type {
            EntityType::File => {
                let file = file_repo::find_by_id(&txn, entity_id)
                    .await
                    .map_err(to_backend_error)?;
                access.file(&file).await.map_err(to_backend_error)?;
                crate::services::files::lock::enforce_file_mutation_on(
                    &txn,
                    &file,
                    &credentials.submitted(),
                )
                .await
                .map_err(to_backend_error)?;
            }
            EntityType::Folder => {
                let folder = folder_repo::find_by_id(&txn, entity_id)
                    .await
                    .map_err(to_backend_error)?;
                access.folder(&folder).await.map_err(to_backend_error)?;
                crate::services::files::lock::enforce_folder_mutation_on(
                    &txn,
                    &folder,
                    aster_drive_model::types::LockDepth::Resource,
                    &credentials.submitted(),
                )
                .await
                .map_err(to_backend_error)?;
            }
        }

        let before_activity =
            crate::services::workspace::activity::ResourceSnapshot::lock_authorized(
                &txn,
                self.scope,
                entity_type,
                entity_id,
            )
            .await
            .map_err(to_backend_error)?;
        let mut applied = Vec::with_capacity(patches.len());

        for (set, prop) in &patches {
            let ns = prop.namespace.as_deref().unwrap_or("");
            let current = property_repo::find_by_key(&txn, entity_type, entity_id, ns, &prop.name)
                .await
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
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
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                applied.push(true);
            } else {
                if current.is_none() {
                    applied.push(false);
                    continue;
                }
                property_repo::delete_prop(&txn, entity_type, entity_id, ns, &prop.name)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                applied.push(true);
            }
        }

        let changed = applied.iter().any(|applied| *applied);
        let mut controlled_revision_file_id = None;
        if changed && matches!(entity_type, EntityType::File) {
            let file = file_repo::find_by_id(&txn, entity_id)
                .await
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
            let history =
                crate::db::repository::revision_repo::find_history_by_file_id(&txn, file.id)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
            if history.deltav_controlled_at.is_some() {
                crate::services::workspace::storage::lock_storage_usage(&txn, self.scope)
                    .await
                    .map_err(to_backend_error)?;
                if file.size > 0 {
                    crate::services::workspace::storage::check_quota(&txn, self.scope, file.size)
                        .await
                        .map_err(to_backend_error)?;
                }
                let actor_username =
                    crate::services::workspace::storage::load_scope_actor_username(
                        &txn,
                        self.state.account_store(),
                        self.scope,
                    )
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                file_repo::increment_blob_ref_count(&txn, file.blob_id)
                    .await
                    .map_err(to_backend_error)?;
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
                        created_at: Utc::now(),
                        etag: None,
                    },
                )
                .await
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                if file.size != 0 {
                    crate::services::workspace::storage::update_storage_used(
                        &txn, self.scope, file.size,
                    )
                    .await
                    .map_err(to_backend_error)?;
                }
                controlled_revision_file_id = Some(file.id);
            }
        }

        if changed {
            let ctx = crate::services::workspace::activity::ActivityContext::actor(
                &txn,
                self.state.account_store(),
                self.scope.actor_user_id(),
                crate::services::workspace::activity::ActivitySource::Webdav,
            )
            .await
            .map_err(to_backend_error)?;
            for ((set, prop), applied) in patches.iter().zip(&applied) {
                if !applied {
                    continue;
                }
                before_activity
                    .record(
                        &txn,
                        &ctx,
                        crate::services::workspace::activity::ActivityChange::with_details(
                            if *set {
                                audit::AuditAction::PropertySet
                            } else {
                                audit::AuditAction::PropertyDelete
                            },
                            serde_json::json!({"namespace":prop.namespace.as_deref().unwrap_or(""),"property_name":prop.name}),
                        ),
                    )
                    .await
                    .map_err(to_backend_error)?;
            }
        }

        transaction::commit(txn)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;

        if let Some(file_id) = controlled_revision_file_id {
            crate::services::content::version::cleanup_excess(&self.state, file_id)
                .await
                .map_err(to_backend_error)?;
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
                crate::services::ops::audit::AuditEntityType::from_entity_type(entity_type),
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
            .map(|(_, prop)| (http::StatusCode::OK, prop))
            .collect())
    }
}

impl DavResolve for AsterDavFs {
    type Target = DriveDavTarget;

    async fn resolve(&self, path: &DavPath) -> Result<DriveDavTarget, DavResolveError> {
        use crate::webdav::deltav::{ReservedDeltavPath, classify_reserved_path};
        let (reserved, reserved_kind) = match classify_reserved_path(path) {
            ReservedDeltavPath::Ordinary => (false, None),
            ReservedDeltavPath::Reserved => (true, None),
            ReservedDeltavPath::Version(public_id) => (false, Some(public_id)),
        };
        if reserved {
            return Ok(DriveDavTarget {
                path: path.clone(),
                state: DriveDavTargetState::Unmapped,
                reserved: true,
            });
        }
        if let Some(public_id) = reserved_kind {
            return match self.load_deltav_revision(&public_id).await {
                Ok(revision) => Ok(DriveDavTarget {
                    path: path.clone(),
                    state: DriveDavTargetState::DeltavRevision(revision),
                    reserved: false,
                }),
                Err(error) if error.kind == DavBackendErrorKind::NotFound => Ok(DriveDavTarget {
                    path: path.clone(),
                    state: DriveDavTargetState::Unmapped,
                    reserved: false,
                }),
                Err(error) => Err(map_resolve_error(&error)),
            };
        }
        match self.resolve_ordinary_node(path).await {
            Ok(ResolvedNode::Root) => Ok(DriveDavTarget {
                path: path.clone(),
                state: DriveDavTargetState::Root,
                reserved: false,
            }),
            Ok(ResolvedNode::Folder(folder)) => Ok(DriveDavTarget {
                path: path.clone(),
                state: DriveDavTargetState::Folder(folder),
                reserved: false,
            }),
            Ok(ResolvedNode::File(file)) => {
                let versioning = match crate::db::repository::revision_repo::find_history_by_file_id(
                    self.state.writer_db(),
                    file.id,
                )
                .await
                {
                    Ok(history) if history.deltav_controlled_at.is_some() => {
                        aster_forge_webdav::discovery::capability::DavVersioningState::CheckedIn
                    }
                    _ => aster_forge_webdav::discovery::capability::DavVersioningState::Versionable,
                };
                Ok(DriveDavTarget {
                    path: path.clone(),
                    state: DriveDavTargetState::File { file, versioning },
                    reserved: false,
                })
            }
            Err(error) if error.kind == DavBackendErrorKind::NotFound => Ok(DriveDavTarget {
                path: path.clone(),
                state: DriveDavTargetState::Unmapped,
                reserved: false,
            }),
            Err(error) => Err(map_resolve_error(&error)),
        }
    }
}

fn map_resolve_error(error: &DavBackendError) -> DavResolveError {
    match error.kind {
        DavBackendErrorKind::Forbidden => DavResolveError::Forbidden,
        DavBackendErrorKind::InvalidInput => DavResolveError::InvalidInput,
        _ => DavResolveError::Internal,
    }
}

impl DavFileSystem for AsterDavFs {
    type Metadata = AsterDavMeta;

    async fn metadata(&self, target: &DriveDavTarget) -> Result<AsterDavMeta, DavBackendError> {
        match &target.state {
            DriveDavTargetState::Root => Ok(AsterDavMeta::root()),
            DriveDavTargetState::Folder(folder) => Ok(AsterDavMeta::from_folder(folder)),
            DriveDavTargetState::File {
                file: authorized, ..
            } => {
                let (file, _, revision) =
                    file_ops::load_current_download_snapshot(&self.state, authorized.id)
                        .await
                        .map_err(to_backend_error)?;
                crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
                    .map_err(to_backend_error)?;
                if file.folder_id != authorized.folder_id || file.name != authorized.name {
                    return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
                }
                Ok(AsterDavMeta::from_file(&file, revision.etag))
            }
            DriveDavTargetState::DeltavRevision(revision) => Ok(AsterDavMeta::from_revision(
                &revision.file,
                &revision.revision,
            )),
            DriveDavTargetState::Unmapped => {
                Err(DavBackendError::new(DavBackendErrorKind::NotFound))
            }
        }
    }

    async fn create_dir(
        &self,
        target: &DriveDavTarget,
        _credentials: DavMutationCredentials,
    ) -> Result<(), DavWriteError> {
        // MKCOL reaches the folder service directly; enforce the account-level
        // read-only ceiling with this filesystem's credential binding.
        crate::services::workspace::scope::authorize_workspace_mutation(
            self.state.writer_db(),
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
            &self.access_constraints,
        )
        .await
        .map_err(|error| DavWriteError::Backend(to_backend_error(error)))?;

        let path = target.path();
        let (parent_id, name) = path_resolver::resolve_parent_cached_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await
        .map_err(|error| {
            if error.kind == DavBackendErrorKind::NotFound {
                DavWriteError::Backend(DavBackendError::new(DavBackendErrorKind::Conflict))
            } else {
                DavWriteError::Backend(error)
            }
        })?;

        let state = self.app_state();
        folder::create_in_scope(
            &state,
            self.scope(),
            &name,
            parent_id,
            crate::services::files::lock::LockMutationCredentials::SubmittedTokens(
                self.submitted_lock_tokens.clone(),
            ),
            crate::services::workspace::activity::ActivitySource::Webdav,
            &self.access_constraints,
        )
        .await
        .map(|_| ())
        .map_err(|error| map_create_dir_error(error, path))
    }
}

fn map_create_dir_error(error: crate::errors::AsterError, path: &DavPath) -> DavWriteError {
    if file_repo::is_any_duplicate_name_error(&error)
        || folder_repo::is_any_duplicate_name_error(&error)
    {
        return DavWriteError::Backend(DavBackendError::new(DavBackendErrorKind::AlreadyExists));
    }
    match &error {
        // The product's lock check refused after Forge's own revalidation passed; name the
        // resource itself rather than the mount root (RFC 4918 §16).
        crate::errors::AsterError::ResourceLocked(_) => {
            DavWriteError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root: path.clone(),
                checked: path.clone(),
            })
        }
        _ => DavWriteError::Backend(to_backend_error(error)),
    }
}

impl DavDirectoryEnumerator for AsterDavFs {
    type Cursor = AsterDavDirectoryCursor;
    type Entry = AsterDavDirEntry;

    async fn read_directory_page(
        &self,
        request: DavDirectoryPageRequest<'_, Self::Target, Self::Cursor>,
    ) -> Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError> {
        let folder_id = self.resolve_directory_id(request.collection).await?;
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
                let files = self.file_page(folder_id, Some(*id), fetch_size).await?;
                return self.file_only_page(files, request.maximum_entries).await;
            }
        };

        let folders = self
            .folder_page(folder_id, folder_after, fetch_size)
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
            let has_more_files = !self.file_page(folder_id, None, 1).await?.is_empty();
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
            .file_page(folder_id, file_after, file_fetch_size)
            .await?;
        let has_more_files = files.len() > remaining;
        let returned_files = files.into_iter().take(remaining).collect::<Vec<_>>();
        let last_file_id = returned_files.last().map(|file| file.id);
        entries.extend(self.file_entries(&returned_files).await?);
        Ok(DavDirectoryPage {
            entries,
            next_cursor: has_more_files
                .then(|| AsterDavDirectoryCursor::Files(last_file_id.unwrap_or_default())),
        })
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
    pub(crate) async fn open_write_for_mode(
        &self,
        target: &DriveDavTarget,
        mode: DavWriteMode<'_, AsterDavMeta>,
        options: DavWriteOptions,
    ) -> Result<AsterDavWriteHandle, DavWriteError> {
        // Reject read-only WebDAV accounts before any temp file is staged or
        // request body is consumed. The authoritative recheck still runs
        // inside the store transaction at finish time; this precheck only
        // spares the client the upload.
        crate::services::workspace::scope::authorize_workspace_mutation(
            self.state.writer_db(),
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::UpdateContent,
            &self.access_constraints,
        )
        .await
        .map_err(|error| DavWriteError::Backend(to_backend_error(error)))?;
        let path = target.path();
        let (parent_id, filename) = path_resolver::resolve_parent_cached_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await
        .map_err(|error| {
            if error.kind == DavBackendErrorKind::NotFound {
                DavWriteError::Backend(DavBackendError::new(DavBackendErrorKind::Conflict))
            } else {
                DavWriteError::Backend(error)
            }
        })?;
        let existing_file =
            find_file_by_name_in_scope(&self.state, self.scope, parent_id, &filename)
                .await
                .map_err(DavWriteError::Backend)?;
        let expected = match mode {
            // No precondition: the store resolves the live file under this name inside its
            // committing transaction, so a file that appeared or vanished during the upload is
            // replaced or created as if the PUT had started then.
            DavWriteMode::CreateOrReplace => (
                true,
                false,
                Some(crate::services::workspace::storage::FileWritePrecondition::ReplaceOrCreate),
                None,
            ),
            DavWriteMode::CreateOnly => {
                if existing_file.is_some() {
                    return Err(DavWriteError::PreconditionFailed);
                }
                (
                    true,
                    true,
                    Some(crate::services::workspace::storage::FileWritePrecondition::Missing),
                    None,
                )
            }
            DavWriteMode::ReplaceOnly => {
                let Some(existing) = existing_file.as_ref() else {
                    return Err(DavWriteError::PreconditionFailed);
                };
                (false, false, None, Some(existing.id))
            }
            DavWriteMode::ReplaceUnchanged(evaluated) => {
                let Some(metadata_file) = evaluated.file_model() else {
                    return Err(DavWriteError::PreconditionFailed);
                };
                let Some(existing) = existing_file.as_ref() else {
                    return Err(DavWriteError::PreconditionFailed);
                };
                if existing.id != metadata_file.id
                    || existing.blob_id != metadata_file.blob_id
                    || existing.size != metadata_file.size
                    || existing.updated_at != metadata_file.updated_at
                {
                    return Err(DavWriteError::PreconditionFailed);
                }
                (
                    false,
                    false,
                    Some(
                        crate::services::workspace::storage::FileWritePrecondition::existing(
                            metadata_file,
                        ),
                    ),
                    Some(existing.id),
                )
            }
        };
        let (create, create_new, file_precondition, existing_file_id) = expected;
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
                submitted_lock_tokens: self.submitted_lock_tokens.clone(),
                audit_ctx: self.audit_ctx.clone(),
                file_precondition,
                create,
                create_new,
            },
        )
        .await
        .map_err(|error| DavWriteError::Backend(error))
    }
}

impl DavWriteSystem for AsterDavFs {
    type Handle = AsterDavWriteHandle;
    type RangeHandle = aster_forge_webdav::ports::backend::DavNoRangeWrite;

    async fn open_write(
        &self,
        target: &DriveDavTarget,
        mode: DavWriteMode<'_, Self::Metadata>,
        options: DavWriteOptions,
    ) -> Result<Self::Handle, DavWriteError> {
        self.open_write_for_mode(target, mode, options).await
    }
}

fn entity_prop_to_dav_prop(
    prop: aster_drive_model::entities::entity_property::Model,
    do_content: bool,
) -> aster_forge_webdav::ports::backend::DavProp {
    aster_forge_webdav::ports::backend::DavProp {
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

async fn copy_visible_entity_properties_on<C: ConnectionTrait>(
    db: &C,
    src_entity_type: EntityType,
    src_entity_id: i64,
    dest_entity_type: EntityType,
    dest_entity_id: i64,
) -> Result<(), DavBackendError> {
    let props = property_repo::find_by_entity(db, src_entity_type, src_entity_id)
        .await
        .map_err(to_backend_error)?;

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
        .map_err(to_backend_error)?;
    }

    Ok(())
}

async fn find_file_by_name_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    name: &str,
) -> Result<Option<file_entity::Model>, DavBackendError> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            file_repo::find_by_name_in_folder(state.writer_db(), user_id, folder_id, name).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, folder_id, name)
                .await
        }
    }
    .map_err(to_backend_error)
}

async fn find_folder_by_name_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<aster_drive_model::entities::folder::Model>, DavBackendError> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_by_name_in_parent(state.writer_db(), user_id, parent_id, name).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, parent_id, name)
                .await
        }
    }
    .map_err(to_backend_error)
}

async fn delete_existing_destination_for_overwrite(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
    audit_ctx: &AuditContext,
    traversal_limits: Option<folder::FolderTreeTraversalLimits>,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
) -> Result<(), DavBackendError> {
    if let Some(existing) = find_file_by_name_in_scope(state, scope, parent_id, name).await? {
        let details = if audit::should_record(state, audit::AuditAction::FileDelete) {
            file_ops::audit_location_details_for_model(state, scope, &existing).await
        } else {
            None
        };
        aster_forge_db::transaction::with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                file_ops::delete_in_scope_on(
                    txn,
                    state.account_store(),
                    scope,
                    existing.id,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                    crate::services::workspace::activity::ActivitySource::Webdav,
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
        .map_err(to_backend_error)?;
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
        .map_err(to_backend_error)?;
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

/// AsterError → WebDAV backend error 分类映射。
pub(crate) fn to_backend_error(error: crate::errors::AsterError) -> DavBackendError {
    let kind = match &error {
        _ if error.api_error_code()
            == crate::api::api_error_code::ApiErrorCode::TrashPurgeInProgress =>
        {
            DavBackendErrorKind::Forbidden
        }
        crate::errors::AsterError::FileNotFound(_)
        | crate::errors::AsterError::FolderNotFound(_)
        | crate::errors::AsterError::RecordNotFound(_) => DavBackendErrorKind::NotFound,
        crate::errors::AsterError::AuthForbidden(_) => DavBackendErrorKind::Forbidden,
        crate::errors::AsterError::StorageQuotaExceeded(_) => DavBackendErrorKind::QuotaExceeded,
        crate::errors::AsterError::OperationResourceLimitExceeded(_) => {
            DavBackendErrorKind::StorageLimit
        }
        crate::errors::AsterError::FileTooLarge(_) => DavBackendErrorKind::PayloadTooLarge,
        crate::errors::AsterError::ValidationError(_) => DavBackendErrorKind::InvalidInput,
        crate::errors::AsterError::ResourceLocked(_) => DavBackendErrorKind::Forbidden,
        crate::errors::AsterError::Conflict(_) => DavBackendErrorKind::Conflict,
        _ if file_repo::is_any_duplicate_name_error(&error)
            || folder_repo::is_any_duplicate_name_error(&error) =>
        {
            DavBackendErrorKind::AlreadyExists
        }
        _ => DavBackendErrorKind::Internal,
    };
    DavBackendError::new(kind)
}

pub(crate) fn map_product_mutation_error(
    error: crate::errors::AsterError,
) -> AsterDavMutationError {
    if error.api_error_code() == crate::api::api_error_code::ApiErrorCode::TrashPurgeInProgress {
        AsterDavMutationError::Conflict
    } else {
        match error {
            // The product layer refused a lock after Forge's own revalidation passed. Without a
            // known target path, answer a body-less 423 rather than naming the mount root as the
            // locked resource; `map_product_mutation_error_at` names the real path where known.
            crate::errors::AsterError::ResourceLocked(_) => {
                AsterDavMutationError::Locked(DavLockRefusal::NotUsable {
                    lock_root: DavPath::root(),
                    checked: DavPath::root(),
                })
            }
            crate::errors::AsterError::PreconditionFailed(_) => {
                AsterDavMutationError::PreconditionFailed
            }
            error => AsterDavMutationError::FileSystem(to_backend_error(error)),
        }
    }
}

/// Maps a product-layer mutation error that was checked against `path`, so a lock refusal names
/// that resource as the lock root instead of the mount root (RFC 4918 §16).
pub(crate) fn map_product_mutation_error_at(
    error: crate::errors::AsterError,
    path: &DavPath,
) -> AsterDavMutationError {
    match error {
        crate::errors::AsterError::ResourceLocked(_) => {
            AsterDavMutationError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root: path.clone(),
                checked: path.clone(),
            })
        }
        error => map_product_mutation_error(error),
    }
}

struct AtomicTargetRevalidation<'a> {
    path: &'a DavPath,
    check_locks: bool,
    deep: bool,
}

async fn revalidate_atomic_target<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    namespace_id: i64,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    target: AtomicTargetRevalidation<'_>,
    conditions: &DavMutationConditions<'_>,
) -> Result<(), AsterDavMutationError> {
    if target.check_locks {
        match lock::revalidate_mutation_locks(
            db,
            namespace_id,
            scope,
            root_folder_id,
            target.path,
            target.deep,
            conditions.credentials,
        )
        .await
        {
            Ok(()) => {}
            Err(lock::MutationLockFailure::Locked(refusal)) => {
                return Err(AsterDavMutationError::Locked(refusal));
            }
            Err(lock::MutationLockFailure::Backend) => {
                return Err(AsterDavMutationError::Backend);
            }
        }
    }
    Ok(())
}

fn map_atomic_lock_error(error: DavLockError) -> AsterDavMutationError {
    match error {
        DavLockError::Conflict { lock_root } => {
            AsterDavMutationError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root,
                checked: DavPath::root(),
            })
        }
        DavLockError::Forbidden => AsterDavMutationError::Locked(DavLockRefusal::NotUsable {
            lock_root: DavPath::root(),
            checked: DavPath::root(),
        }),
        _ => AsterDavMutationError::Backend,
    }
}

fn map_ancestor_lock_error(error: lock::LockMutationAncestorError) -> AsterDavMutationError {
    match error {
        lock::LockMutationAncestorError::Conflict => AsterDavMutationError::Conflict,
        lock::LockMutationAncestorError::Backend => AsterDavMutationError::Backend,
    }
}

pub(crate) fn dav_principal(scope: WorkspaceStorageScope) -> DavPrincipal {
    match DavPrincipalId::new(scope.actor_user_id().to_string()) {
        Some(id) => DavPrincipal::Authenticated(id),
        None => DavPrincipal::Anonymous,
    }
}

pub(crate) fn submitted_lock_tokens(if_header: Option<&IfHeader>) -> Vec<String> {
    let mut tokens = if_header
        .map(|header| {
            header
                .groups
                .iter()
                .flat_map(|group| &group.lists)
                .flat_map(|list| &list.conditions)
                .filter_map(|condition| match condition {
                    aster_forge_webdav::wire::headers::IfStateCondition::Token {
                        value, ..
                    } => Some(value.clone()),
                    aster_forge_webdav::wire::headers::IfStateCondition::Etag { .. } => None,
                })
                .filter(|token| {
                    !token
                        .get(..4)
                        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("DAV:"))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    tokens.sort();
    tokens.dedup();
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DatabaseConfig;

    async fn test_db() -> sea_orm::DatabaseConnection {
        crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("WebDAV backend test database should connect")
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
        let _ = headers;
        let conditions = DavMutationConditions {
            submitted_tokens: &[],
            credentials: &DavMutationCredentials::without_tokens(DavPrincipal::Anonymous),
        };
        let txn = aster_forge_db::transaction::begin_write(&db)
            .await
            .expect("test transaction should begin");
        let result = revalidate_atomic_target(
            &txn,
            0,
            WorkspaceStorageScope::Personal { user_id: 1 },
            None,
            AtomicTargetRevalidation {
                path: &path,
                check_locks: false,
                deep: false,
            },
            &conditions,
        )
        .await;
        aster_forge_db::transaction::rollback(txn)
            .await
            .expect("test transaction should roll back");
        result
    }

    #[tokio::test]
    async fn atomic_target_revalidation_without_locks_accepts_any_target() {
        revalidate_root_with_if_match("*")
            .await
            .expect("lock revalidation is a no-op without check_locks");
    }
}
