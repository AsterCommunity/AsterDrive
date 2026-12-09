//! The target of one WebDAV request, resolved once.
//!
//! The request handler resolves its target here and passes the result to everything that needs
//! it (capabilities, metadata, lock discovery, the directory listing), so none of them resolves
//! the path again.

use aster_drive_model::types::EntityType;
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavDirectoryEnumerator, DavDirectoryPage,
    DavDirectoryPageRequest, DavMetaData, DavPath, FsError,
};
use sea_orm::ConnectionTrait;

use crate::db::repository::folder_repo;
use crate::runtime::SharedRuntimeState as _;
use crate::services::files::lock::{LockNode, LockRoot, load_chain_on};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::webdav::deltav::{ReservedDeltavPath, classify_reserved_path};

use super::dir_entry::AsterDavDirEntry;
use super::path_resolver::{self, ResolvedNode};
use super::{AsterDavDirectoryCursor, AsterDavFs, AsterDavMeta, deltav_backend_to_fs_error};

/// A request target, resolved once on the writer. [`AsterDavFs::resolve_target`] is the only way
/// to get one.
///
/// Resolving once holds for one request. Anything carried across requests, such as a paging
/// cursor or an id inside a token, is validated again by the request that uses it.
pub(crate) struct ResolvedTarget {
    path: DavPath,
    node: TargetNode,
}

/// What a request target is.
#[expect(
    clippy::large_enum_variant,
    reason = "the size is the resolved row, which only a found target has; one value per request, \
              built once and passed by reference, never copied in a loop"
)]
pub(crate) enum TargetNode {
    /// A version resource below the DeltaV prefix; it has no row of its own.
    Version(String),
    /// Nothing is mapped at the path.
    Missing,
    /// A resource of the workspace.
    Found {
        node: ResolvedNode,
        /// The resource's ancestors from the workspace root, then the resource itself, as lock
        /// decisions compare them.
        chain: Vec<LockNode>,
    },
}

impl ResolvedTarget {
    /// The request path.
    pub(crate) const fn path(&self) -> &DavPath {
        &self.path
    }

    /// What the path resolved to.
    pub(crate) const fn node(&self) -> &TargetNode {
        &self.node
    }

    /// The entity at the path, for its dead properties; `None` for the mount root, a version or
    /// a missing resource.
    pub(crate) fn identity(&self) -> Option<(EntityType, i64)> {
        match &self.node {
            TargetNode::Found {
                node: ResolvedNode::File(file),
                ..
            } => Some((EntityType::File, file.id)),
            TargetNode::Found {
                node: ResolvedNode::Folder(folder),
                ..
            } => Some((EntityType::Folder, folder.id)),
            TargetNode::Found {
                node: ResolvedNode::Root,
                ..
            }
            | TargetNode::Version(_)
            | TargetNode::Missing => None,
        }
    }
}

impl ResolvedTarget {
    /// The listing of the target collection; `Forbidden` for a target that is no collection.
    pub(crate) fn collection(
        &self,
        dav_fs: &AsterDavFs,
    ) -> Result<TargetCollection, DavBackendError> {
        let folder_id = match &self.node {
            TargetNode::Found {
                node: ResolvedNode::Root,
                ..
            } => dav_fs.root_folder_id,
            TargetNode::Found {
                node: ResolvedNode::Folder(folder),
                ..
            } => Some(folder.id),
            TargetNode::Found {
                node: ResolvedNode::File(_),
                ..
            }
            | TargetNode::Version(_) => {
                return Err(DavBackendError::new(DavBackendErrorKind::Forbidden));
            }
            TargetNode::Missing => return Err(DavBackendError::new(DavBackendErrorKind::NotFound)),
        };
        Ok(TargetCollection {
            dav_fs: dav_fs.clone(),
            folder_id,
        })
    }
}

/// The listing of a resolved collection: every page starts from the collection's id, so paging
/// resolves no path. For an account confined to a folder, each page is read in one read snapshot
/// of the writer with the check that the collection is still an active folder inside that folder,
/// so the check holds for the page it guards.
#[derive(Clone)]
pub(crate) struct TargetCollection {
    dav_fs: AsterDavFs,
    folder_id: Option<i64>,
}

impl DavDirectoryEnumerator for TargetCollection {
    type Cursor = AsterDavDirectoryCursor;
    type Entry = AsterDavDirEntry;

    async fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Cursor>,
    ) -> Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError> {
        let confined = match (self.dav_fs.root_folder_id, self.folder_id) {
            (Some(mount), Some(folder_id)) if mount != folder_id => Some((mount, folder_id)),
            // The workspace, or the mount folder itself, is always inside the mount.
            _ => None,
        };
        let Some((mount, folder_id)) = confined else {
            return self
                .dav_fs
                .read_directory_page_in(self.dav_fs.state.reader_db(), self.folder_id, request)
                .await;
        };
        // The mount check decides what the account may see, so it reads the writer, as every
        // authorization does: the reader may lag. The page is read in the same snapshot. On SQLite
        // the snapshot holds the single writer connection for one page; nothing in it uses
        // another connection.
        aster_forge_db::transaction::with_read_snapshot::<_, _, _, ConfinedPageError>(
            self.dav_fs.state.writer_db(),
            async |txn| {
                self.ensure_inside_mount(txn, mount, folder_id).await?;
                Ok(self
                    .dav_fs
                    .read_directory_page_in(txn, self.folder_id, request)
                    .await?)
            },
        )
        .await
        .map_err(|error| match error {
            ConfinedPageError::Page(error) => error,
            ConfinedPageError::Snapshot(error) => {
                tracing::warn!(%error, "WebDAV listing could not take a read snapshot");
                DavBackendError::new(DavBackendErrorKind::Internal)
            }
        })
    }
}

impl TargetCollection {
    /// `NotFound` once `folder_id` left the `mount` folder or a folder above it is in the trash.
    async fn ensure_inside_mount<C: ConnectionTrait>(
        &self,
        db: &C,
        mount: i64,
        folder_id: i64,
    ) -> Result<(), DavBackendError> {
        let ancestors = match self.dav_fs.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::find_ancestor_models(db, user_id, folder_id).await
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::find_team_ancestor_models(db, team_id, folder_id).await
            }
        }
        .map_err(|error| {
            tracing::warn!(%error, "WebDAV listing could not load the collection's ancestors");
            DavBackendError::new(DavBackendErrorKind::Internal)
        })?;
        let inside = ancestors.iter().any(|folder| folder.id == mount);
        if !inside || ancestors.iter().any(|folder| folder.deleted_at.is_some()) {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        }
        Ok(())
    }
}

/// A failed page of a confined listing: the page's own failure, or the read snapshot around it.
enum ConfinedPageError {
    Page(DavBackendError),
    Snapshot(aster_forge_db::DbError),
}

impl From<DavBackendError> for ConfinedPageError {
    fn from(error: DavBackendError) -> Self {
        Self::Page(error)
    }
}

impl From<aster_forge_db::DbError> for ConfinedPageError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Snapshot(error)
    }
}

impl std::fmt::Display for ConfinedPageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Page(error) => std::fmt::Display::fmt(error, formatter),
            Self::Snapshot(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl AsterDavFs {
    /// Resolves the request target: one walk of the path, plus the mount root's ancestors when
    /// the account is confined to a folder.
    pub(crate) async fn resolve_target(&self, path: &DavPath) -> Result<ResolvedTarget, FsError> {
        if let ReservedDeltavPath::Version(public_id) = classify_reserved_path(path) {
            return Ok(ResolvedTarget {
                path: path.clone(),
                node: TargetNode::Version(public_id),
            });
        }
        let db = self.state.writer_db();
        let resolved = match path_resolver::resolve_path_with_folders_in_scope(
            db,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(FsError::NotFound) => {
                return Ok(ResolvedTarget {
                    path: path.clone(),
                    node: TargetNode::Missing,
                });
            }
            Err(error) => return Err(error),
        };
        let mut chain = match self.root_folder_id {
            Some(folder_id) => load_chain_on(db, LockRoot::Folder { folder_id })
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "failed to load the WebDAV mount root's ancestors");
                    FsError::GeneralFailure
                })?,
            None => Vec::new(),
        };
        chain.extend(
            resolved
                .folders
                .iter()
                .map(|folder| (EntityType::Folder, folder.id)),
        );
        if let ResolvedNode::File(file) = &resolved.node {
            chain.push((EntityType::File, file.id));
        }
        Ok(ResolvedTarget {
            path: path.clone(),
            node: TargetNode::Found {
                node: resolved.node,
                chain,
            },
        })
    }
}

impl AsterDavFs {
    /// The metadata of a request target that the request already resolved.
    pub(crate) async fn metadata_of(
        &self,
        target: &ResolvedTarget,
    ) -> Result<Box<dyn DavMetaData>, FsError> {
        match target.node() {
            TargetNode::Version(_) => self
                .deltav_metadata(target.path())
                .await
                .map(|metadata| Box::new(metadata) as Box<dyn DavMetaData>)
                .map_err(deltav_backend_to_fs_error),
            TargetNode::Missing => Err(FsError::NotFound),
            TargetNode::Found { node, .. } => self.metadata_of_node(node).await,
        }
    }

    pub(super) async fn metadata_of_node(
        &self,
        node: &ResolvedNode,
    ) -> Result<Box<dyn DavMetaData>, FsError> {
        Ok(match node {
            ResolvedNode::Root => Box::new(AsterDavMeta::root()),
            ResolvedNode::Folder(folder) => Box::new(AsterDavMeta::from_folder(folder)),
            ResolvedNode::File(authorized) => {
                Box::new(self.current_download_file(authorized).await?.meta)
            }
        })
    }
}
