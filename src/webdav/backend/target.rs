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

use crate::services::files::lock::{LockNode, LockRoot, load_chain_on};
use crate::webdav::deltav::{ReservedDeltavPath, classify_reserved_path};

use super::dir_entry::AsterDavDirEntry;
use super::path_resolver::{self, ResolvedNode};
use super::{
    AsterDavDirectoryCursor, AsterDavFs, AsterDavMeta, deltav_backend_to_fs_error, file_ops,
    to_fs_error,
};

/// A request target, resolved once on the writer. [`AsterDavFs::resolve_target`] is the only way
/// to get one.
pub(crate) struct ResolvedTarget {
    path: DavPath,
    node: TargetNode,
}

/// What a request target is.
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
/// resolves no path.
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
        self.dav_fs
            .read_directory_page_in(self.folder_id, request, false)
            .await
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
                let (file, _, revision) =
                    file_ops::load_current_download_snapshot(&self.state, authorized.id)
                        .await
                        .map_err(to_fs_error)?;
                crate::services::workspace::storage::ensure_active_file_scope(&file, self.scope)
                    .map_err(to_fs_error)?;
                if file.folder_id != authorized.folder_id || file.name != authorized.name {
                    return Err(FsError::NotFound);
                }
                Box::new(AsterDavMeta::from_file(&file, revision.etag))
            }
        })
    }
}
