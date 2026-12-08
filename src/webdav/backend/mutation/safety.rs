//! Checks every transfer step makes in its transaction, by the identities its paths resolve to:
//! a destination that is or contains the source (403), an existing destination under
//! `Overwrite: F` (412), and a name the product would not accept.

use aster_drive_model::types::EntityType;
use aster_forge_webdav::{DavOverwrite, FsError};
use sea_orm::ConnectionTrait;

use crate::db::repository::{file_repo, folder_repo};
use crate::services::files::lock::{LockNode, LockRoot, load_chain_on};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::webdav::backend::path_resolver::ResolvedNode;
use crate::webdav::backend::{AsterDavMutationError, map_product_mutation_error};

/// The identity of a resolved node; `None` for the workspace root.
pub(super) fn identity(node: &ResolvedNode) -> Option<LockNode> {
    match node {
        ResolvedNode::File(file) => Some((EntityType::File, file.id)),
        ResolvedNode::Folder(folder) => Some((EntityType::Folder, folder.id)),
        ResolvedNode::Root => None,
    }
}

/// Whether `source` is `destination` or lies below it: replacing the destination would then
/// delete the source (RFC 4918 §9.8.4, §9.9.3).
pub(super) async fn destination_contains_source<C: ConnectionTrait>(
    db: &C,
    source: LockNode,
    destination: LockNode,
) -> Result<bool, AsterDavMutationError> {
    if source == destination {
        return Ok(true);
    }
    if destination.0 != EntityType::Folder {
        return Ok(false);
    }
    let root = match source {
        (EntityType::File, file_id) => LockRoot::File { file_id },
        (EntityType::Folder, folder_id) => LockRoot::Folder { folder_id },
    };
    let chain = load_chain_on(db, root)
        .await
        .map_err(map_product_mutation_error)?;
    Ok(chain.contains(&destination))
}

/// Whether the folder `parent_id` is `source` or lies below it: a MOVE of `source` into it would
/// cut the tree off from the root.
pub(super) async fn parent_inside_source<C: ConnectionTrait>(
    db: &C,
    source_folder_id: i64,
    parent_id: Option<i64>,
) -> Result<bool, AsterDavMutationError> {
    let Some(parent_id) = parent_id else {
        return Ok(false);
    };
    let chain = load_chain_on(
        db,
        LockRoot::Folder {
            folder_id: parent_id,
        },
    )
    .await
    .map_err(map_product_mutation_error)?;
    Ok(chain.contains(&(EntityType::Folder, source_folder_id)))
}

/// 412 when the destination exists and the request may not replace it.
pub(super) fn ensure_overwrite_allowed(
    overwrite: DavOverwrite,
    destination_exists: bool,
) -> Result<(), AsterDavMutationError> {
    match (overwrite, destination_exists) {
        (DavOverwrite::Forbidden, true) => Err(AsterDavMutationError::PreconditionFailed),
        _ => Ok(()),
    }
}

/// The name a client gave the destination, checked with the rules PUT uses. The spelling is kept
/// as sent; only its normalized form is validated.
pub(super) fn ensure_valid_name(name: &str) -> Result<(), AsterDavMutationError> {
    aster_forge_validation::filename::validate_name(name)
        .map_err(|_| AsterDavMutationError::FileSystem(FsError::BadRequest))
}

/// Whether the folder has a member. Only live files and folders count; its dead properties and its
/// locks are not members. The caller holds the namespace row, which every new member takes.
pub(super) async fn has_members<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<bool, AsterDavMutationError> {
    let (folder_scope, file_scope) = match scope {
        WorkspaceStorageScope::Personal { user_id } => (
            folder_repo::FolderScope::Personal { user_id },
            file_repo::FileScope::Personal { user_id },
        ),
        WorkspaceStorageScope::Team { team_id, .. } => (
            folder_repo::FolderScope::Team { team_id },
            file_repo::FileScope::Team { team_id },
        ),
    };
    let folders =
        folder_repo::find_child_ids_in_parents(db, folder_scope, &[folder_id], false, Some(1))
            .await
            .map_err(map_product_mutation_error)?;
    if !folders.is_empty() {
        return Ok(true);
    }
    let files =
        file_repo::find_ids_by_folder_after_id_in_scope(db, file_scope, folder_id, None, false, 1)
            .await
            .map_err(map_product_mutation_error)?;
    Ok(!files.is_empty())
}
