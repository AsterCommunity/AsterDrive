//! 服务模块：`content::tag`。

use aster_forge_db::transaction;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::db::repository::{file_repo, folder_repo, property_repo, tag_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{SharedRuntimeState, StorageChangeRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    workspace::storage::{
        WorkspaceResourceScope, WorkspaceStorageScope, verify_file_access_for_read,
        verify_folder_access_for_read,
    },
};
use aster_drive_model::entities::tag;
use aster_drive_model::types::{EntityType, TagScopeType};
use aster_forge_api::load_offset_page;
use aster_forge_api::{MAX_PAGE_SIZE, OffsetPage};
use aster_forge_validation::filename::char_count;

/// System property namespace under which tag associations are stored.
pub const TAG_PROPERTY_NAMESPACE: &str = "system.tags";
/// Maximum number of characters allowed in a tag name.
pub const TAG_NAME_MAX_CHARS: usize = 64;
const MAX_TAGS_PER_ENTITY: usize = 64;
const BATCH_ENTITY_VERIFY_CHUNK_SIZE: usize = 500;

/// Lightweight tag projection used in entity listings and share payloads.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct TagSummary {
    /// Tag ID, unique within its scope.
    pub id: i64,
    /// Display name as entered; may contain mixed case.
    pub name: String,
    /// Display color as a hex string, e.g. `#3b82f6`.
    pub color: String,
}

/// Full tag definition including scope ownership and computed usage count.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct TagInfo {
    /// Tag ID, unique across scopes.
    pub id: i64,
    /// Scope the tag belongs to (personal or team).
    pub scope_type: TagScopeType,
    /// Owning user for personal-scope tags; `None` for team-scope tags.
    pub owner_user_id: Option<i64>,
    /// Owning team for team-scope tags; `None` for personal-scope tags.
    pub team_id: Option<i64>,
    /// Display name as entered; may contain mixed case.
    pub name: String,
    /// Lowercased trimmed name used for uniqueness within a scope.
    pub normalized_name: String,
    /// Display color as a hex string, e.g. `#3b82f6`.
    pub color: String,
    /// Manual ordering value; lower sorts earlier.
    pub sort_order: i32,
    /// Number of entities currently carrying this tag.
    pub usage_count: u64,
    /// Creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Last update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub(crate) struct MinimalTagInfo {
    pub id: i64,
    pub name: String,
    pub color: String,
}

/// Tags attached to a single entity (file or folder).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct EntityTags {
    /// All tags on the entity, ordered by tag sort order.
    pub tags: Vec<TagSummary>,
}

#[derive(Debug, Clone, Copy)]
struct TagScope {
    scope_type: TagScopeType,
    owner_user_id: Option<i64>,
    team_id: Option<i64>,
}

impl From<WorkspaceResourceScope> for TagScope {
    fn from(scope: WorkspaceResourceScope) -> Self {
        match scope {
            WorkspaceResourceScope::Personal { user_id } => Self {
                scope_type: TagScopeType::Personal,
                owner_user_id: Some(user_id),
                team_id: None,
            },
            WorkspaceResourceScope::Team { team_id } => Self {
                scope_type: TagScopeType::Team,
                owner_user_id: None,
                team_id: Some(team_id),
            },
        }
    }
}

impl From<tag::Model> for TagSummary {
    fn from(tag: tag::Model) -> Self {
        Self {
            id: tag.id,
            name: tag.name,
            color: tag.color,
        }
    }
}

impl TagInfo {
    fn from_model(tag: tag::Model, usage_count: u64) -> Self {
        Self {
            id: tag.id,
            scope_type: tag.scope_type,
            owner_user_id: tag.owner_user_id,
            team_id: tag.team_id,
            name: tag.name,
            normalized_name: tag.normalized_name,
            color: tag.color,
            sort_order: tag.sort_order,
            usage_count,
            created_at: tag.created_at,
            updated_at: tag.updated_at,
        }
    }
}

impl MinimalTagInfo {
    fn from_model(tag: tag::Model) -> Self {
        Self {
            id: tag.id,
            name: tag.name,
            color: tag.color,
        }
    }
}

fn normalize_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn clean_name(name: &str) -> String {
    name.trim().to_string()
}

fn clean_color(color: &str) -> String {
    color.trim().to_lowercase()
}

fn validate_tag_name(name: &str) -> Result<String> {
    let name = clean_name(name);
    if name.is_empty() {
        return Err(AsterError::validation_error("tag name cannot be empty"));
    }
    if char_count(&name) > TAG_NAME_MAX_CHARS {
        return Err(AsterError::validation_error(format!(
            "tag name too long (max {TAG_NAME_MAX_CHARS})"
        )));
    }
    Ok(name)
}

fn validate_tag_color(color: &str) -> Result<String> {
    let color = clean_color(color);
    let valid = color.len() == 7
        && color.starts_with('#')
        && color[1..].bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(AsterError::validation_error(
            "tag color must be a hex color like #3b82f6",
        ));
    }
    Ok(color)
}

fn tag_matches_scope(tag: &tag::Model, scope: TagScope) -> bool {
    tag.scope_type == scope.scope_type
        && tag.owner_user_id == scope.owner_user_id
        && tag.team_id == scope.team_id
}

async fn ensure_unique_name(
    state: &impl SharedRuntimeState,
    scope: TagScope,
    normalized_name: &str,
    exclude_tag_id: Option<i64>,
) -> Result<()> {
    let existing = match scope.scope_type {
        TagScopeType::Personal => {
            tag_repo::find_personal_by_normalized_name(
                state.reader_db(),
                scope
                    .owner_user_id
                    .ok_or_else(|| AsterError::internal_error("missing personal tag owner"))?,
                normalized_name,
            )
            .await?
        }
        TagScopeType::Team => {
            tag_repo::find_team_by_normalized_name(
                state.reader_db(),
                scope
                    .team_id
                    .ok_or_else(|| AsterError::internal_error("missing team tag scope"))?,
                normalized_name,
            )
            .await?
        }
    };

    if let Some(existing) = existing
        && Some(existing.id) != exclude_tag_id
    {
        return Err(AsterError::validation_error("tag name already exists"));
    }
    Ok(())
}

async fn require_write_access(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
) -> Result<()> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ManageWorkspace,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await
    .map(|_| ())
}

async fn verify_entity_read(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<()> {
    match entity_type {
        EntityType::File => {
            verify_file_access_for_read(state, scope, entity_id).await?;
        }
        EntityType::Folder => {
            verify_folder_access_for_read(state, scope, entity_id).await?;
        }
    }
    Ok(())
}

async fn verify_entity_write(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<()> {
    require_write_access(state, scope).await?;
    verify_entity_read(state, scope, entity_type, entity_id).await
}

async fn load_tag_for_write_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
) -> Result<tag::Model> {
    require_write_access(state, scope).await?;
    let tag = tag_repo::find_by_id(state.reader_db(), tag_id).await?;
    let expected_scope: TagScope = WorkspaceResourceScope::from(scope).into();
    if !tag_matches_scope(&tag, expected_scope) {
        return Err(AsterError::record_not_found("tag not found"));
    }
    Ok(tag)
}

pub(crate) async fn list_page_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    limit: u64,
    offset: u64,
    search: Option<&str>,
) -> Result<OffsetPage<TagInfo>> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let workspace_scope = WorkspaceResourceScope::from(scope);

    load_offset_page(limit, offset, MAX_PAGE_SIZE, |limit, offset| async move {
        let (tags, total) = match workspace_scope {
            WorkspaceResourceScope::Personal { user_id } => {
                tag_repo::list_personal_page(state.reader_db(), user_id, limit, offset, search)
                    .await?
            }
            WorkspaceResourceScope::Team { team_id } => {
                tag_repo::list_team_page(state.reader_db(), team_id, limit, offset, search).await?
            }
        };
        let tag_ids = tags.iter().map(|tag| tag.id).collect::<Vec<_>>();
        let counts = property_repo::count_entities_by_tag_ids(
            state.reader_db(),
            TAG_PROPERTY_NAMESPACE,
            &tag_ids,
        )
        .await?;
        Ok((
            tags.into_iter()
                .map(|tag| {
                    let count = counts.get(&tag.id).copied().unwrap_or_default();
                    TagInfo::from_model(tag, count)
                })
                .collect(),
            total,
        ))
    })
    .await
}

pub(crate) async fn get_basic_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
) -> Result<MinimalTagInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let tag = tag_repo::find_by_id(state.reader_db(), tag_id).await?;
    let expected_scope: TagScope = WorkspaceResourceScope::from(scope).into();
    if !tag_matches_scope(&tag, expected_scope) {
        return Err(AsterError::record_not_found("tag not found"));
    }
    Ok(MinimalTagInfo::from_model(tag))
}

pub(crate) async fn create_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    name: &str,
    color: &str,
) -> Result<TagInfo> {
    require_write_access(state, scope).await?;
    let tag_scope: TagScope = WorkspaceResourceScope::from(scope).into();
    let name = validate_tag_name(name)?;
    let color = validate_tag_color(color)?;
    let normalized_name = normalize_name(&name);
    ensure_unique_name(state, tag_scope, &normalized_name, None).await?;

    let tag = tag_repo::create(
        state.writer_db(),
        tag_scope.scope_type,
        tag_scope.owner_user_id,
        tag_scope.team_id,
        &name,
        &normalized_name,
        &color,
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await?;
    storage_change::publish(
        state,
        storage_change::StorageChangeEvent::new(
            storage_change::StorageChangeKind::TagCreated,
            scope,
            vec![],
            vec![],
            vec![],
        ),
    );
    Ok(TagInfo::from_model(tag, 0))
}

pub(crate) async fn update_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
    name: Option<&str>,
    color: Option<&str>,
) -> Result<TagInfo> {
    let tag = load_tag_for_write_scope(state, scope, tag_id).await?;
    let tag_scope: TagScope = WorkspaceResourceScope::from(scope).into();
    let new_name = name.map(validate_tag_name).transpose()?;
    let new_color = color.map(validate_tag_color).transpose()?;
    let normalized_name = new_name.as_deref().map(normalize_name);

    if let Some(normalized_name) = normalized_name.as_deref()
        && normalized_name != tag.normalized_name
    {
        ensure_unique_name(state, tag_scope, normalized_name, Some(tag.id)).await?;
    }

    let updated = tag_repo::update(
        state.writer_db(),
        tag,
        new_name.as_deref(),
        normalized_name.as_deref(),
        new_color.as_deref(),
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await?;
    let counts = property_repo::count_entities_by_tag_ids(
        state.reader_db(),
        TAG_PROPERTY_NAMESPACE,
        &[tag_id],
    )
    .await?;
    let info = TagInfo::from_model(updated, counts.get(&tag_id).copied().unwrap_or_default());
    publish_tag_bound_entities_change(
        state,
        scope,
        storage_change::StorageChangeKind::TagUpdated,
        tag_id,
    )
    .await?;
    Ok(info)
}

pub(crate) async fn delete_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
) -> Result<()> {
    load_tag_for_write_scope(state, scope, tag_id).await?;
    let (file_ids, folder_ids) = entity_ids_bound_to_tag(state, tag_id).await?;
    let affected_parent_ids =
        affected_parent_ids_for_entities(state, scope, &file_ids, &folder_ids).await?;
    transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            property_repo::delete_by_namespace_and_name(
                txn,
                TAG_PROPERTY_NAMESPACE,
                &tag_id.to_string(),
            )
            .await?;
            tag_repo::delete(txn, tag_id).await?;
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                storage_change::StorageChangeKind::TagDeleted,
                scope,
                file_ids,
                folder_ids,
                affected_parent_ids,
            ));
            Ok::<_, AsterError>(())
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn list_entity_tags_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<EntityTags> {
    verify_entity_read(state, scope, entity_type, entity_id).await?;
    let file_ids;
    let folder_ids;
    let (file_ids_ref, folder_ids_ref) = match entity_type {
        EntityType::File => {
            file_ids = vec![entity_id];
            folder_ids = Vec::new();
            (file_ids.as_slice(), folder_ids.as_slice())
        }
        EntityType::Folder => {
            file_ids = Vec::new();
            folder_ids = vec![entity_id];
            (file_ids.as_slice(), folder_ids.as_slice())
        }
    };
    let map = load_entity_tag_map(
        state,
        WorkspaceResourceScope::from(scope),
        file_ids_ref,
        folder_ids_ref,
    )
    .await?;
    Ok(EntityTags {
        tags: map
            .get(&(entity_type, entity_id))
            .cloned()
            .unwrap_or_default(),
    })
}

#[derive(Clone)]
enum TagMutation {
    Attach(i64),
    Detach(i64),
    Replace(Vec<i64>),
}

async fn mutate_tags_on<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    ctx: &crate::services::workspace::activity::ActivityContext,
    kind: EntityType,
    id: i64,
    mutation: &TagMutation,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    enum Target {
        File(aster_drive_model::entities::file::Model),
        Folder(aster_drive_model::entities::folder::Model),
    }

    let target = match kind {
        EntityType::File => {
            let f = file_repo::lock_by_id(db, id).await?;
            crate::services::workspace::storage::ensure_active_file_scope(&f, scope)?;
            let _current = crate::services::files::lock::enforce_file_mutation_on(
                db,
                &f,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
                clock,
            )
            .await?;
            Target::File(f.into_row())
        }
        EntityType::Folder => {
            let f = folder_repo::lock_by_id(db, id).await?;
            crate::services::workspace::storage::ensure_active_folder_scope(&f, scope)?;
            let _current = crate::services::files::lock::enforce_folder_mutation_on(
                db,
                &f,
                aster_drive_model::types::LockDepth::Resource,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
                clock,
            )
            .await?;
            Target::Folder(f.into_row())
        }
    };
    let before = property_repo::find_by_entity(db, kind, id)
        .await?
        .into_iter()
        .filter(|p| p.namespace == TAG_PROPERTY_NAMESPACE)
        .filter_map(|p| p.name.parse::<i64>().ok())
        .collect::<std::collections::BTreeSet<_>>();
    let mut after = before.clone();
    match mutation {
        TagMutation::Attach(tag) => {
            after.insert(*tag);
        }
        TagMutation::Detach(tag) => {
            after.remove(tag);
        }
        TagMutation::Replace(tags) => after = tags.iter().copied().collect(),
    }
    if before == after {
        return Ok(());
    }
    if after.len() > MAX_TAGS_PER_ENTITY {
        return Err(AsterError::validation_error("too many tags on resource"));
    }
    property_repo::delete_namespace_for_entity(db, kind, id, TAG_PROPERTY_NAMESPACE).await?;
    for tag in &after {
        property_repo::upsert(db, kind, id, TAG_PROPERTY_NAMESPACE, &tag.to_string(), None).await?;
    }
    let action = if after.is_subset(&before) {
        aster_drive_model::types::AuditAction::TagDetach
    } else {
        aster_drive_model::types::AuditAction::TagAttach
    };
    let change = crate::services::workspace::activity::ActivityChange::with_details(
        action,
        serde_json::json!({"previous_tag_ids":before,"tag_ids":after}),
    );
    match target {
        Target::File(before) => {
            let mut after = before.clone();
            crate::services::workspace::activity::file_changed(
                db, ctx, &before, &mut after, change,
            )
            .await?;
        }
        Target::Folder(before) => {
            let mut after = before.clone();
            crate::services::workspace::activity::folder_changed(
                db, ctx, &before, &mut after, change,
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn attach_to_entity_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<EntityTags> {
    load_tag_for_write_scope(state, scope, tag_id).await?;
    verify_entity_write(state, scope, entity_type, entity_id).await?;
    transaction::with_transaction(state.writer_db(), async |txn| {
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            txn,
            scope.actor_user_id(),
            crate::services::workspace::activity::ActivitySource::Rest,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
            )?,
        )
        .await?;
        mutate_tags_on(
            txn,
            scope,
            &ctx,
            entity_type,
            entity_id,
            &TagMutation::Attach(tag_id),
            &state.forge_stores().clock,
        )
        .await
    })
    .await?;
    let tags = list_entity_tags_in_scope(state, scope, entity_type, entity_id).await?;
    publish_entity_tag_assignment_change(state, scope, entity_type, entity_id).await?;
    Ok(tags)
}

pub(crate) async fn detach_from_entity_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<EntityTags> {
    load_tag_for_write_scope(state, scope, tag_id).await?;
    verify_entity_write(state, scope, entity_type, entity_id).await?;
    transaction::with_transaction(state.writer_db(), async |txn| {
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            txn,
            scope.actor_user_id(),
            crate::services::workspace::activity::ActivitySource::Rest,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
            )?,
        )
        .await?;
        mutate_tags_on(
            txn,
            scope,
            &ctx,
            entity_type,
            entity_id,
            &TagMutation::Detach(tag_id),
            &state.forge_stores().clock,
        )
        .await
    })
    .await?;
    let tags = list_entity_tags_in_scope(state, scope, entity_type, entity_id).await?;
    publish_entity_tag_assignment_change(state, scope, entity_type, entity_id).await?;
    Ok(tags)
}

pub(crate) async fn replace_entity_tags_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    entity_id: i64,
    tag_ids: &[i64],
) -> Result<EntityTags> {
    verify_entity_write(state, scope, entity_type, entity_id).await?;
    let unique_tag_ids = unique_ids(tag_ids)?;
    ensure_tags_belong_to_scope(state, scope, &unique_tag_ids).await?;
    transaction::with_transaction(state.writer_db(), async |txn| {
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            txn,
            scope.actor_user_id(),
            crate::services::workspace::activity::ActivitySource::Rest,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
            )?,
        )
        .await?;
        mutate_tags_on(
            txn,
            scope,
            &ctx,
            entity_type,
            entity_id,
            &TagMutation::Replace(unique_tag_ids.clone()),
            &state.forge_stores().clock,
        )
        .await
    })
    .await?;
    let tags = list_entity_tags_in_scope(state, scope, entity_type, entity_id).await?;
    publish_entity_tag_assignment_change(state, scope, entity_type, entity_id).await?;
    Ok(tags)
}

pub(crate) async fn batch_attach_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<()> {
    load_tag_for_write_scope(state, scope, tag_id).await?;
    let mut file_ids = unique_entity_ids(file_ids);
    file_ids.sort_unstable();
    let mut folder_ids = unique_entity_ids(folder_ids);
    folder_ids.sort_unstable();
    verify_entities_for_batch_write(state, scope, &file_ids, &folder_ids).await?;
    transaction::with_transaction(state.writer_db(), async |txn| {
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            txn,
            scope.actor_user_id(),
            crate::services::workspace::activity::ActivitySource::Rest,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
            )?,
        )
        .await?;
        for id in &file_ids {
            mutate_tags_on(
                txn,
                scope,
                &ctx,
                EntityType::File,
                *id,
                &TagMutation::Attach(tag_id),
                &state.forge_stores().clock,
            )
            .await?;
        }
        for id in &folder_ids {
            mutate_tags_on(
                txn,
                scope,
                &ctx,
                EntityType::Folder,
                *id,
                &TagMutation::Attach(tag_id),
                &state.forge_stores().clock,
            )
            .await?;
        }
        Ok::<_, AsterError>(())
    })
    .await?;
    publish_tag_assignment_change(state, scope, &file_ids, &folder_ids).await
}

pub(crate) async fn batch_detach_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    tag_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<()> {
    load_tag_for_write_scope(state, scope, tag_id).await?;
    let mut file_ids = unique_entity_ids(file_ids);
    file_ids.sort_unstable();
    let mut folder_ids = unique_entity_ids(folder_ids);
    folder_ids.sort_unstable();
    verify_entities_for_batch_write(state, scope, &file_ids, &folder_ids).await?;
    transaction::with_transaction(state.writer_db(), async |txn| {
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            txn,
            scope.actor_user_id(),
            crate::services::workspace::activity::ActivitySource::Rest,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
            )?,
        )
        .await?;
        for id in &file_ids {
            mutate_tags_on(
                txn,
                scope,
                &ctx,
                EntityType::File,
                *id,
                &TagMutation::Detach(tag_id),
                &state.forge_stores().clock,
            )
            .await?;
        }
        for id in &folder_ids {
            mutate_tags_on(
                txn,
                scope,
                &ctx,
                EntityType::Folder,
                *id,
                &TagMutation::Detach(tag_id),
                &state.forge_stores().clock,
            )
            .await?;
        }
        Ok::<_, AsterError>(())
    })
    .await?;
    publish_tag_assignment_change(state, scope, &file_ids, &folder_ids).await
}

fn unique_ids(ids: &[i64]) -> Result<Vec<i64>> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    for id in ids {
        if *id <= 0 {
            return Err(AsterError::validation_error(
                "tag_ids must contain positive ids",
            ));
        }
        if seen.insert(*id) {
            unique.push(*id);
        }
    }
    if unique.len() > MAX_TAGS_PER_ENTITY {
        return Err(AsterError::validation_error(
            "tag_ids cannot contain more than 64 items",
        ));
    }
    Ok(unique)
}

fn unique_entity_ids(ids: &[i64]) -> Vec<i64> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

async fn ensure_tags_belong_to_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    tag_ids: &[i64],
) -> Result<()> {
    if tag_ids.is_empty() {
        return Ok(());
    }
    let tags = tag_repo::find_by_ids(state.reader_db(), tag_ids).await?;
    if tags.len() != tag_ids.len() {
        return Err(AsterError::record_not_found("tag not found"));
    }
    let expected_scope: TagScope = WorkspaceResourceScope::from(scope).into();
    if tags
        .iter()
        .any(|tag| !tag_matches_scope(tag, expected_scope))
    {
        return Err(AsterError::record_not_found("tag not found"));
    }
    Ok(())
}

pub(crate) async fn ensure_tags_readable_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    tag_ids: &[i64],
) -> Result<()> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    ensure_tags_belong_to_scope(state, scope, tag_ids).await
}

async fn verify_files_for_batch_write(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
) -> Result<()> {
    if file_ids.is_empty() {
        return Ok(());
    }

    for chunk in file_ids.chunks(BATCH_ENTITY_VERIFY_CHUNK_SIZE) {
        let files = match scope {
            WorkspaceStorageScope::Personal { user_id } => {
                file_repo::find_by_ids_in_personal_scope(state.reader_db(), user_id, chunk).await?
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                file_repo::find_by_ids_in_team_scope(state.reader_db(), team_id, chunk).await?
            }
        };
        if files.len() != chunk.len() || files.iter().any(|file| file.deleted_at.is_some()) {
            return Err(AsterError::file_not_found("file not found"));
        }
    }

    Ok(())
}

async fn verify_folders_for_batch_write(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_ids: &[i64],
) -> Result<()> {
    if folder_ids.is_empty() {
        return Ok(());
    }

    for chunk in folder_ids.chunks(BATCH_ENTITY_VERIFY_CHUNK_SIZE) {
        let folders = match scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::find_by_ids_in_personal_scope(state.reader_db(), user_id, chunk)
                    .await?
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::find_by_ids_in_team_scope(state.reader_db(), team_id, chunk).await?
            }
        };
        if folders.len() != chunk.len() || folders.iter().any(|folder| folder.deleted_at.is_some())
        {
            return Err(AsterError::record_not_found("folder not found"));
        }
    }

    Ok(())
}

async fn verify_entities_for_batch_write(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<()> {
    require_write_access(state, scope).await?;
    verify_files_for_batch_write(state, scope, file_ids).await?;
    verify_folders_for_batch_write(state, scope, folder_ids).await?;
    Ok(())
}

async fn entity_ids_bound_to_tag(
    state: &impl SharedRuntimeState,
    tag_id: i64,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let file_ids = property_repo::find_entity_ids_by_tag_ids(
        state.reader_db(),
        TAG_PROPERTY_NAMESPACE,
        EntityType::File,
        &[tag_id],
    )
    .await?;
    let folder_ids = property_repo::find_entity_ids_by_tag_ids(
        state.reader_db(),
        TAG_PROPERTY_NAMESPACE,
        EntityType::Folder,
        &[tag_id],
    )
    .await?;
    Ok((unique_entity_ids(&file_ids), unique_entity_ids(&folder_ids)))
}

async fn affected_parent_ids_for_entities(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<Vec<Option<i64>>> {
    // This resolves parent folders through DB lookups for event targeting. Keep tag
    // mutation batches bounded; the shared helper chunks large inputs defensively.
    storage_change::affected_parent_ids_for_entities(state, scope, file_ids, folder_ids).await
}

async fn publish_tag_bound_entities_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    kind: storage_change::StorageChangeKind,
    tag_id: i64,
) -> Result<()> {
    let (file_ids, folder_ids) = entity_ids_bound_to_tag(state, tag_id).await?;
    publish_tag_entity_change(state, scope, kind, file_ids, folder_ids).await
}

async fn publish_entity_tag_assignment_change(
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

async fn publish_tag_assignment_change(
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

async fn publish_tag_entity_change(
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

pub(crate) async fn load_entity_tag_map(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<HashMap<(EntityType, i64), Vec<TagSummary>>> {
    let bindings = property_repo::find_tag_bindings_for_entities(
        state.reader_db(),
        TAG_PROPERTY_NAMESPACE,
        file_ids,
        folder_ids,
    )
    .await?;
    if bindings.is_empty() {
        return Ok(HashMap::new());
    }

    let mut tag_ids = bindings
        .iter()
        .filter_map(|binding| binding.tag_id.parse::<i64>().ok())
        .collect::<Vec<_>>();
    tag_ids.sort_unstable();
    tag_ids.dedup();

    let expected_scope: TagScope = scope.into();
    let tags = tag_repo::find_by_ids(state.reader_db(), &tag_ids).await?;
    let tags_by_id = tags
        .into_iter()
        .filter(|tag| tag_matches_scope(tag, expected_scope))
        .map(|tag| (tag.id, TagSummary::from(tag)))
        .collect::<HashMap<_, _>>();

    let mut map: HashMap<(EntityType, i64), Vec<TagSummary>> = HashMap::new();
    for binding in bindings {
        let Ok(tag_id) = binding.tag_id.parse::<i64>() else {
            continue;
        };
        if let Some(tag) = tags_by_id.get(&tag_id) {
            map.entry((binding.entity_type, binding.entity_id))
                .or_default()
                .push(tag.clone());
        }
    }
    for tags in map.values_mut() {
        tags.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    }
    Ok(map)
}
