//! 文件夹服务子模块：`models`。

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use serde::Serialize;
use std::collections::HashSet;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::services::content::tag::TagSummary;
use crate::services::files::lock::LockStateMap;
use crate::services::files::lock::ResourceLockState;
use aster_drive_model::entities::{file, folder};
use aster_drive_model::types::EntityType;
use aster_forge_api::StringIdCursor;

use super::FolderIcon;

/// Single hop of a folder's ancestor chain, ordered from the root down.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FolderAncestorItem {
    /// Folder id.
    pub id: i64,
    /// Folder name.
    pub name: String,
    /// Folder icon resolved from the persisted icon pair.
    pub icon: FolderIcon,
}

/// File entry shown in a folder listing.
#[derive(Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileListItem {
    /// File id.
    pub id: i64,
    /// File name including its extension.
    pub name: String,
    /// Logical size in bytes.
    pub size: i64,
    /// Declared MIME type of the current blob.
    pub mime_type: String,
    /// Lowercase final extension without a leading dot. Empty when the file name has no extension.
    pub extension: String,
    /// Lowercase multi-part extension without a leading dot, such as `tar.gz`.
    /// Populated only when the file name ends with a supported compound extension.
    pub compound_extension: Option<String>,
    /// Category derived from the extension first, then MIME type as fallback.
    pub file_category: aster_forge_file_classification::FileCategory,
    /// Last update timestamp of the file record.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// Snapshot identity of the creator, when known.
    pub created_by: Option<crate::services::workspace::activity::ActivityIdentity>,
    /// Snapshot identity of the last modifier, when known.
    pub modified_by: Option<crate::services::workspace::activity::ActivityIdentity>,
    /// Timestamp of the last user-driven content or metadata change.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub modified_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Active lock state for this file in the requested scope.
    pub lock_state: ResourceLockState,
    /// True when the file is reachable through at least one share link.
    pub is_shared: bool,
    /// Tags attached to the file.
    pub tags: Vec<TagSummary>,
}

/// Folder entry shown in a folder listing.
#[derive(Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FolderListItem {
    /// Folder id.
    pub id: i64,
    /// Folder name.
    pub name: String,
    /// Folder icon resolved from the persisted icon pair.
    pub icon: FolderIcon,
    /// Last update timestamp of the folder record.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// Snapshot identity of the creator, when known.
    pub created_by: Option<crate::services::workspace::activity::ActivityIdentity>,
    /// Snapshot identity of the last modifier, when known.
    pub modified_by: Option<crate::services::workspace::activity::ActivityIdentity>,
    /// Timestamp of the last user-driven change.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub modified_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Active lock state for this folder in the requested scope.
    pub lock_state: ResourceLockState,
    /// True when the folder is reachable through at least one share link.
    pub is_shared: bool,
    /// Tags attached to the folder.
    pub tags: Vec<TagSummary>,
}

/// Page of a folder listing, with separate folder and file sections.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FolderContents {
    /// Subfolder entries of the requested page.
    pub folders: Vec<FolderListItem>,
    /// File entries of the requested page.
    pub files: Vec<FileListItem>,
    /// Total number of subfolders under the parent.
    pub folders_total: u64,
    /// Total number of files under the parent.
    pub files_total: u64,
    /// 下一页文件夹 cursor，None 表示已到最后一页
    pub next_folder_cursor: Option<StringIdCursor>,
    /// 下一页文件 cursor，None 表示已到最后一页
    pub next_file_cursor: Option<StringIdCursor>,
}

/// Maps file entities to listing items without tags or lock states.
pub fn build_file_list_items(
    files: Vec<file::Model>,
    shared_file_ids: &HashSet<i64>,
) -> Vec<FileListItem> {
    build_file_list_items_with_tags(files, shared_file_ids, &std::collections::HashMap::new())
}

/// Maps file entities to listing items with tags, leaving lock states unset.
pub fn build_file_list_items_with_tags(
    files: Vec<file::Model>,
    shared_file_ids: &HashSet<i64>,
    tags_by_entity: &std::collections::HashMap<(EntityType, i64), Vec<TagSummary>>,
) -> Vec<FileListItem> {
    build_file_list_items_with_tags_and_lock_states(
        files,
        shared_file_ids,
        tags_by_entity,
        &std::collections::HashMap::new(),
    )
}

/// Maps file entities to listing items with tags and per-file lock states.
///
/// Entities missing from the tag or lock maps get empty tags and
/// [`ResourceLockState::Unlocked`].
pub fn build_file_list_items_with_tags_and_lock_states(
    files: Vec<file::Model>,
    shared_file_ids: &HashSet<i64>,
    tags_by_entity: &std::collections::HashMap<(EntityType, i64), Vec<TagSummary>>,
    lock_states: &LockStateMap,
) -> Vec<FileListItem> {
    files
        .into_iter()
        .map(|file| FileListItem {
            id: file.id,
            name: file.name,
            size: file.size,
            mime_type: file.mime_type,
            extension: file.extension,
            compound_extension: file.compound_extension,
            file_category: file.file_category,
            updated_at: file.updated_at,
            created_by: crate::services::workspace::activity::snapshot_identity(
                file.created_by_user_id,
                Some(&file.created_by_username),
            ),
            modified_by: crate::services::workspace::activity::snapshot_identity(
                file.modified_by_user_id,
                file.modified_by_username.as_deref(),
            ),
            modified_at: file.modified_at,
            lock_state: lock_states
                .get(&(EntityType::File, file.id))
                .cloned()
                .unwrap_or(ResourceLockState::Unlocked),
            is_shared: shared_file_ids.contains(&file.id),
            tags: tags_by_entity
                .get(&(EntityType::File, file.id))
                .cloned()
                .unwrap_or_default(),
        })
        .collect()
}

/// Maps folder entities to listing items without tags or lock states.
pub fn build_folder_list_items(
    folders: Vec<folder::Model>,
    shared_folder_ids: &HashSet<i64>,
) -> Vec<FolderListItem> {
    build_folder_list_items_with_tags(
        folders,
        shared_folder_ids,
        &std::collections::HashMap::new(),
    )
}

/// Maps folder entities to listing items with tags, leaving lock states unset.
pub fn build_folder_list_items_with_tags(
    folders: Vec<folder::Model>,
    shared_folder_ids: &HashSet<i64>,
    tags_by_entity: &std::collections::HashMap<(EntityType, i64), Vec<TagSummary>>,
) -> Vec<FolderListItem> {
    build_folder_list_items_with_tags_and_lock_states(
        folders,
        shared_folder_ids,
        tags_by_entity,
        &std::collections::HashMap::new(),
    )
}

/// Maps folder entities to listing items with tags and per-folder lock
/// states, resolving each folder icon from its persisted icon pair.
///
/// Entities missing from the tag or lock maps get empty tags and
/// [`ResourceLockState::Unlocked`].
pub fn build_folder_list_items_with_tags_and_lock_states(
    folders: Vec<folder::Model>,
    shared_folder_ids: &HashSet<i64>,
    tags_by_entity: &std::collections::HashMap<(EntityType, i64), Vec<TagSummary>>,
    lock_states: &LockStateMap,
) -> Vec<FolderListItem> {
    folders
        .into_iter()
        .map(|folder| {
            let icon = FolderIcon::from_model(&folder);
            FolderListItem {
                id: folder.id,
                name: folder.name,
                icon,
                updated_at: folder.updated_at,
                created_by: crate::services::workspace::activity::snapshot_identity(
                    folder.created_by_user_id,
                    Some(&folder.created_by_username),
                ),
                modified_by: crate::services::workspace::activity::snapshot_identity(
                    folder.modified_by_user_id,
                    folder.modified_by_username.as_deref(),
                ),
                modified_at: folder.modified_at,
                lock_state: lock_states
                    .get(&(EntityType::Folder, folder.id))
                    .cloned()
                    .unwrap_or(ResourceLockState::Unlocked),
                is_shared: shared_folder_ids.contains(&folder.id),
                tags: tags_by_entity
                    .get(&(EntityType::Folder, folder.id))
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn mock_file(
        id: i64,
        name: &str,
        extension: &str,
        compound_extension: Option<&str>,
        file_category: aster_forge_file_classification::FileCategory,
    ) -> file::Model {
        file::Model {
            id,
            name: name.to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new(name).key(),
            folder_id: None,
            team_id: None,
            blob_id: 1,
            size: 100,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            mime_type: "text/plain".to_string(),
            extension: extension.to_string(),
            compound_extension: compound_extension.map(ToOwned::to_owned),
            file_category,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            deleted_at: None,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn mock_folder(id: i64, name: &str) -> folder::Model {
        folder::Model {
            id,
            name: name.to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new(name).key(),
            parent_id: None,
            team_id: None,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            policy_id: None,
            icon_kind: aster_drive_model::types::FolderIconKind::Default,
            icon_value: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn build_file_list_items_maps_correctly() {
        let files = vec![
            mock_file(
                1,
                "a.txt",
                "txt",
                None,
                aster_forge_file_classification::FileCategory::Document,
            ),
            mock_file(
                2,
                "backup.tar.gz",
                "gz",
                Some("tar.gz"),
                aster_forge_file_classification::FileCategory::Archive,
            ),
            mock_file(
                3,
                "README",
                "",
                None,
                aster_forge_file_classification::FileCategory::Other,
            ),
        ];
        let shared: HashSet<i64> = [1].into_iter().collect();
        let items = build_file_list_items(files, &shared);

        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, 1);
        assert_eq!(items[0].name, "a.txt");
        assert_eq!(items[0].extension, "txt");
        assert_eq!(items[0].compound_extension, None);
        assert_eq!(
            items[0].file_category,
            aster_forge_file_classification::FileCategory::Document
        );
        assert!(items[0].is_shared);
        assert_eq!(items[0].lock_state, ResourceLockState::Unlocked);
        assert_eq!(items[1].id, 2);
        assert_eq!(items[1].extension, "gz");
        assert_eq!(items[1].compound_extension.as_deref(), Some("tar.gz"));
        assert_eq!(
            items[1].file_category,
            aster_forge_file_classification::FileCategory::Archive
        );
        assert!(!items[1].is_shared);
        assert_eq!(items[1].lock_state, ResourceLockState::Unlocked);
        assert_eq!(items[2].extension, "");
        assert_eq!(items[2].compound_extension, None);
        assert_eq!(
            items[2].file_category,
            aster_forge_file_classification::FileCategory::Other
        );
    }

    #[test]
    fn build_file_list_items_empty() {
        let items: Vec<FileListItem> = build_file_list_items(vec![], &HashSet::new());
        assert!(items.is_empty());
    }

    #[test]
    fn build_file_list_items_with_tags_maps_hits_and_preserves_shared_state() {
        let files = vec![
            mock_file(
                1,
                "a.txt",
                "txt",
                None,
                aster_forge_file_classification::FileCategory::Document,
            ),
            mock_file(
                2,
                "b.txt",
                "txt",
                None,
                aster_forge_file_classification::FileCategory::Document,
            ),
        ];
        let shared: HashSet<i64> = [1].into_iter().collect();
        let tag = TagSummary {
            id: 10,
            name: "Work".to_string(),
            color: "#2563eb".to_string(),
        };
        let mut tags_by_entity = HashMap::new();
        tags_by_entity.insert((EntityType::File, 1), vec![tag.clone()]);
        tags_by_entity.insert(
            (EntityType::Folder, 1),
            vec![TagSummary {
                id: 11,
                name: "Folder only".to_string(),
                color: "#059669".to_string(),
            }],
        );

        let items = build_file_list_items_with_tags(files, &shared, &tags_by_entity);

        assert!(items[0].is_shared);
        assert_eq!(items[0].tags.len(), 1);
        assert_eq!(items[0].tags[0].id, tag.id);
        assert!(!items[1].is_shared);
        assert!(items[1].tags.is_empty());
    }

    #[test]
    fn build_folder_list_items_maps_correctly() {
        let folders = vec![mock_folder(1, "docs"), mock_folder(2, "pics")];
        let shared: HashSet<i64> = [2].into_iter().collect();
        let items = build_folder_list_items(folders, &shared);

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 1);
        assert!(!items[0].is_shared);
        assert_eq!(items[1].id, 2);
        assert!(items[1].is_shared);
        assert_eq!(items[1].lock_state, ResourceLockState::Unlocked);
    }

    #[test]
    fn build_folder_list_items_with_tags_maps_hits_and_isolates_entity_type() {
        let folders = vec![mock_folder(1, "docs"), mock_folder(2, "pics")];
        let shared: HashSet<i64> = [2].into_iter().collect();
        let tag = TagSummary {
            id: 20,
            name: "Important".to_string(),
            color: "#dc2626".to_string(),
        };
        let mut tags_by_entity = HashMap::new();
        tags_by_entity.insert((EntityType::Folder, 1), vec![tag.clone()]);
        tags_by_entity.insert(
            (EntityType::File, 2),
            vec![TagSummary {
                id: 21,
                name: "File only".to_string(),
                color: "#7c3aed".to_string(),
            }],
        );

        let items = build_folder_list_items_with_tags(folders, &shared, &tags_by_entity);

        assert!(!items[0].is_shared);
        assert_eq!(items[0].tags.len(), 1);
        assert_eq!(items[0].tags[0].id, tag.id);
        assert!(items[1].is_shared);
        assert!(items[1].tags.is_empty());
    }
}
