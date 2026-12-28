//! Tag storage-change publication helpers.

use super::*;

pub(super) async fn publish_tag_bound_entities_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    kind: storage_change::StorageChangeKind,
    tag_id: i64,
) -> Result<()> {
    let (file_ids, folder_ids) = entity_ids_bound_to_tag(state, tag_id).await?;
    publish_tag_entity_change(state, scope, kind, file_ids, folder_ids).await
}

pub(super) async fn publish_entity_tag_assignment_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<()> {
    let (file_ids, folder_ids) = match entity_type {
        EntityType::File => (vec![entity_id], Vec::new()),
        EntityType::Folder => (Vec::new(), vec![entity_id]),
    };
    publish_tag_assignment_change(state, scope, &file_ids, &folder_ids).await
}

pub(super) async fn publish_tag_assignment_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<()> {
    publish_tag_entity_change(
        state,
        scope,
        storage_change::StorageChangeKind::TagAssignmentChanged,
        file_ids.to_vec(),
        folder_ids.to_vec(),
    )
    .await
}

pub(super) async fn publish_tag_entity_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    kind: storage_change::StorageChangeKind,
    file_ids: Vec<i64>,
    folder_ids: Vec<i64>,
) -> Result<()> {
    let affected_parent_ids =
        affected_parent_ids_for_entities(state, scope, &file_ids, &folder_ids).await?;
    storage_change::publish(
        state,
        storage_change::StorageChangeEvent::new(
            kind,
            scope,
            file_ids,
            folder_ids,
            affected_parent_ids,
        ),
    );
    Ok(())
}
