//! Workspace business facts and attribution. Persistence errors roll back the caller's mutation.
mod batch;
use crate::{
    db::repository::{user_repo, workspace_activity_repo},
    errors::Result,
};
use aster_drive_model::entities::{file, folder, workspace_activity};
use aster_drive_model::types::AuditAction;
pub(crate) use batch::ActivityBatch;
use chrono::Utc;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, sea_query::Expr};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Display identity of an activity actor, snapshotted at mutation time.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ActivityIdentity {
    /// Actor user ID; `None` for anonymous or system-originated facts.
    pub user_id: Option<i64>,
    /// Display name shown to readers; resolved from the snapshot or the public name directory.
    pub name: String,
}

/// One workspace activity fact as returned by list and export views.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct WorkspaceActivity {
    /// Persistent activity record ID, ordered descending in list views.
    pub id: i64,
    /// Unique event ID; one value per activity record.
    pub event_id: String,
    /// Operation ID shared by all records produced by one mutation, such as both sides of a copy.
    pub operation_id: String,
    /// Entity kind the fact is attached to (`file` or `folder`).
    pub entity_type: String,
    /// ID of the file or folder the fact is attached to.
    pub entity_id: i64,
    /// Entity name at mutation time, not kept in sync with later renames.
    pub entity_name: String,
    /// Actor identity snapshot taken when the mutation happened.
    pub actor: ActivityIdentity,
    /// Typed audit action describing what the mutation did.
    pub action: AuditAction,
    /// Channel the mutation came from, such as REST, WebDAV, or a background task.
    pub source: ActivitySource,
    /// Action-specific JSON payload, including location paths for moves and rename details.
    pub details: serde_json::Value,
    /// Record creation time in RFC 3339 format.
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(utoipa::IntoParams, ToSchema)
)]
/// Keyset pagination parameters for activity list views.
pub struct ActivityListQuery {
    /// Return records with ID strictly below this value; `None` starts from the newest record.
    pub before_id: Option<i64>,
    /// Page size in records; defaults to 50 and is clamped to 1..=200.
    pub limit: Option<u64>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
/// One activity page ordered newest first.
pub struct WorkspaceActivityPage {
    /// Activity records in this page, newest first.
    pub items: Vec<WorkspaceActivity>,
    /// Cursor to pass as `before_id` for the next page; `None` when no older records remain.
    pub next_before_id: Option<i64>,
}

pub(crate) async fn list_activities(
    state: &impl crate::runtime::SharedRuntimeState,
    scope: super::scope::WorkspaceStorageScope,
    entity: Option<(&str, i64)>,
    query: &ActivityListQuery,
) -> Result<WorkspaceActivityPage> {
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) || query.before_id.is_some_and(|id| id <= 0) {
        return Err(crate::errors::AsterError::validation_error(
            "invalid activity page",
        ));
    }
    match entity {
        Some(("file", id)) => {
            super::scope::verify_file_access_for_read(state, scope, id).await?;
        }
        Some(("folder", id)) => {
            super::scope::verify_folder_access_for_read(state, scope, id).await?;
        }
        Some(_) => {
            return Err(crate::errors::AsterError::validation_error(
                "invalid activity resource",
            ));
        }
        None => {
            let team_id = scope.team_id().ok_or_else(|| {
                crate::errors::AsterError::auth_forbidden("team scope is required")
            })?;
            let team = super::team::get_team(state, team_id, scope.actor_user_id()).await?;
            if !team.my_role.can_manage_team() {
                return Err(crate::errors::AsterError::auth_forbidden(
                    "team manager is required",
                ));
            }
        }
    }
    list_records(state, scope.team_id(), scope.owner_user_id(), entity, query).await
}

/// The admin transport guard owns global administrator authorization.
pub(crate) async fn list_admin_team(
    state: &impl crate::runtime::SharedRuntimeState,
    team_id: i64,
    query: &ActivityListQuery,
) -> Result<WorkspaceActivityPage> {
    crate::db::repository::team_repo::find_by_id(state.writer_db(), team_id).await?;
    list_records(state, Some(team_id), None, None, query).await
}

async fn list_records(
    state: &impl crate::runtime::SharedRuntimeState,
    team_id: Option<i64>,
    owner_user_id: Option<i64>,
    entity: Option<(&str, i64)>,
    query: &ActivityListQuery,
) -> Result<WorkspaceActivityPage> {
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) || query.before_id.is_some_and(|id| id <= 0) {
        return Err(crate::errors::AsterError::validation_error(
            "invalid activity page",
        ));
    }
    let mut models = workspace_activity_repo::list(
        state.writer_db(),
        workspace_activity_repo::ActivityQuery {
            team_id,
            owner_user_id,
            entity,
            before_id: query.before_id,
            at_most_id: None,
            limit: limit + 1,
        },
    )
    .await?;
    let limit = usize::try_from(limit)
        .map_err(|_| crate::errors::AsterError::validation_error("invalid activity limit"))?;
    let has_more = models.len() > limit;
    models.truncate(limit);
    let next_before_id = if has_more {
        models.last().map(|m| m.id)
    } else {
        None
    };
    Ok(WorkspaceActivityPage {
        items: models
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>>>()?,
        next_before_id,
    })
}

impl TryFrom<workspace_activity::Model> for WorkspaceActivity {
    type Error = crate::errors::AsterError;

    fn try_from(m: workspace_activity::Model) -> Result<Self> {
        let action = AuditAction::from_str_name(&m.action).ok_or_else(|| {
            crate::errors::AsterError::internal_error("unsupported workspace activity action")
        })?;
        Ok(Self {
            id: m.id,
            event_id: m.event_id,
            operation_id: m.operation_id,
            entity_type: m.entity_type,
            entity_id: m.entity_id,
            entity_name: m.entity_name,
            actor: ActivityIdentity {
                user_id: m.actor_user_id,
                name: m.actor_name,
            },
            action,
            source: ActivitySource::parse(&m.source)?,
            details: serde_json::from_str(&m.details).map_err(|_| {
                crate::errors::AsterError::internal_error("invalid workspace activity details")
            })?,
            created_at: m.created_at.to_rfc3339(),
        })
    }
}

/// Attribution carried through one mutation so all of its activity records share actor and operation.
#[derive(Clone, Debug)]
pub struct ActivityContext {
    /// Actor user ID; `None` for service-created facts without an authenticated user.
    pub actor_user_id: Option<i64>,
    /// Actor display name snapshotted into every record of this operation.
    pub actor_name: String,
    /// Channel the mutation came from.
    pub source: ActivitySource,
    /// UUID shared by all records of this mutation; copied entities therefore correlate both sides.
    pub operation_id: String,
    /// Decision time of the changes this context records, read from the state clock: their
    /// records and `modified_at` stamps use it, and retention later compares against it.
    pub now: chrono::DateTime<Utc>,
}

#[derive(Serialize)]
pub(crate) struct FileChangeDetails<'a> {
    pub previous_name: &'a str,
    pub next_name: &'a str,
    pub source_folder_id: Option<i64>,
    pub target_folder_id: Option<i64>,
    pub previous_size: i64,
    pub size: i64,
    pub previous_mime_type: &'a str,
    pub mime_type: &'a str,
}

#[derive(Serialize)]
pub(crate) struct FolderChangeDetails<'a> {
    pub previous_name: &'a str,
    pub next_name: &'a str,
    pub source_parent_id: Option<i64>,
    pub target_parent_id: Option<i64>,
    pub previous_kind: &'a aster_drive_model::types::FolderIconKind,
    pub kind: &'a aster_drive_model::types::FolderIconKind,
    pub previous_key: Option<&'a str>,
    pub key: Option<&'a str>,
}

/// The attribution of an operation whose decision time is read later, under its locks.
///
/// An operation that locks several resources one after another dates each resource's changes
/// with its own [`Self::at`]; their records still share the actor and `operation_id`.
pub(crate) struct ActivityActor {
    user_id: i64,
    name: String,
    source: ActivitySource,
    operation_id: String,
}

impl ActivityActor {
    /// Loads the authenticated actor's current username and starts one operation.
    pub(crate) async fn load<C: ConnectionTrait>(
        db: &C,
        user_id: i64,
        source: ActivitySource,
    ) -> Result<Self> {
        let user = user_repo::find_by_id(db, user_id).await?;
        Ok(Self {
            user_id,
            name: user.username,
            source,
            operation_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// The UUID every record of this operation shares.
    pub(crate) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// The context of the changes decided at `now`.
    pub(crate) fn at(&self, now: chrono::DateTime<Utc>) -> ActivityContext {
        ActivityContext {
            actor_user_id: Some(self.user_id),
            actor_name: self.name.clone(),
            source: self.source,
            operation_id: self.operation_id.clone(),
            now,
        }
    }
}

impl ActivityContext {
    /// Builds the context for an authenticated actor, loading the current username from the database.
    pub async fn actor<C: ConnectionTrait>(
        db: &C,
        user_id: i64,
        source: ActivitySource,
        now: chrono::DateTime<Utc>,
    ) -> Result<Self> {
        Ok(ActivityActor::load(db, user_id, source).await?.at(now))
    }

    /// Builds the context from the denormalized creator snapshot stored on the created row.
    pub fn creator(user_id: Option<i64>, name: &str, now: chrono::DateTime<Utc>) -> Self {
        Self {
            actor_user_id: user_id,
            actor_name: name.to_owned(),
            source: ActivitySource::Service,
            operation_id: uuid::Uuid::new_v4().to_string(),
            now,
        }
    }
}

/// Builds an identity from a row's denormalized actor columns; `None` when both are absent.
pub fn snapshot_identity(user_id: Option<i64>, name: Option<&str>) -> Option<ActivityIdentity> {
    let name = name.filter(|name| !name.trim().is_empty());
    (user_id.is_some() || name.is_some()).then(|| ActivityIdentity {
        user_id,
        name: name.unwrap_or_default().to_owned(),
    })
}

/// Resolve only public display names in a bounded batch, without leaking user administration data.
pub async fn display_names(
    state: &impl crate::runtime::SharedRuntimeState,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    user_repo::find_public_display_names(state.reader_db(), ids).await
}

/// Replaces a snapshot name with the current public display name, dropping identities left blank.
pub fn resolve_identity(
    identity: &mut Option<ActivityIdentity>,
    names: &std::collections::HashMap<i64, String>,
) {
    if let Some(identity) = identity
        && let Some(name) = identity.user_id.and_then(|id| names.get(&id))
    {
        identity.name = name.clone();
    }
    if identity
        .as_ref()
        .is_some_and(|identity| identity.name.trim().is_empty())
    {
        *identity = None;
    }
}

enum ActivityResource<'a> {
    File(&'a file::Model),
    Folder(&'a folder::Model),
}

fn activity_model(
    ctx: &ActivityContext,
    resource: ActivityResource<'_>,
    action: AuditAction,
    details: serde_json::Value,
) -> workspace_activity::ActiveModel {
    let (team_id, owner_user_id, kind, id, name) = match resource {
        ActivityResource::File(file) => (
            file.team_id,
            file.owner_user_id,
            "file",
            file.id,
            &file.name,
        ),
        ActivityResource::Folder(folder) => (
            folder.team_id,
            folder.owner_user_id,
            "folder",
            folder.id,
            &folder.name,
        ),
    };
    workspace_activity::ActiveModel {
        event_id: Set(uuid::Uuid::new_v4().to_string()),
        operation_id: Set(ctx.operation_id.clone()),
        team_id: Set(team_id),
        owner_user_id: Set(owner_user_id),
        entity_type: Set(kind.to_owned()),
        entity_id: Set(id),
        entity_name: Set(name.to_owned()),
        actor_user_id: Set(ctx.actor_user_id),
        actor_name: Set(ctx.actor_name.clone()),
        action: Set(action.as_str().to_owned()),
        source: Set(ctx.source.as_str().to_owned()),
        details: Set(details.to_string()),
        created_at: Set(ctx.now),
        ..Default::default()
    }
}

pub(crate) async fn file_created<C: ConnectionTrait>(
    db: &C,
    f: &file::Model,
    action: AuditAction,
    source: ActivitySource,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let mut ctx = ActivityContext::creator(f.created_by_user_id, &f.created_by_username, now);
    ctx.source = source;
    workspace_activity_repo::append(
        db,
        activity_model(
            &ctx,
            ActivityResource::File(f),
            action,
            serde_json::json!({"folder_id":f.folder_id}),
        ),
    )
    .await
}

pub(crate) async fn folder_created<C: ConnectionTrait>(
    db: &C,
    f: &folder::Model,
    source: ActivitySource,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let mut ctx = ActivityContext::creator(f.created_by_user_id, &f.created_by_username, now);
    ctx.source = source;
    workspace_activity_repo::append(
        db,
        activity_model(
            &ctx,
            ActivityResource::Folder(f),
            AuditAction::FolderCreate,
            serde_json::json!({"parent_id":f.parent_id}),
        ),
    )
    .await
}

pub(crate) async fn file_changed<C: ConnectionTrait>(
    db: &C,
    ctx: &ActivityContext,
    before: &file::Model,
    after: &mut file::Model,
    change: impl Into<ActivityChange>,
) -> Result<()> {
    let mut change = change.into();
    if before.name != after.name || before.folder_id != after.folder_id {
        change.details = merge_details(
            change.details,
            location_changes(
                db,
                before.folder_id,
                &before.name,
                after.folder_id,
                &after.name,
            )
            .await?,
        );
    }
    let now = ctx.now;
    file::Entity::update_many()
        .col_expr(
            file::Column::ModifiedByUserId,
            Expr::value(ctx.actor_user_id),
        )
        .col_expr(
            file::Column::ModifiedByUsername,
            Expr::value(Some(ctx.actor_name.clone())),
        )
        .col_expr(file::Column::ModifiedAt, Expr::value(Some(now)))
        .filter(file::Column::Id.eq(after.id))
        .exec(db)
        .await?;
    after.modified_by_user_id = ctx.actor_user_id;
    after.modified_by_username = Some(ctx.actor_name.clone());
    after.modified_at = Some(now);
    workspace_activity_repo::append(
        db,
        activity_model(
            ctx,
            ActivityResource::File(after),
            change.action,
            merge_details(
                serde_json::to_value(FileChangeDetails {
                    previous_name: &before.name,
                    next_name: &after.name,
                    source_folder_id: before.folder_id,
                    target_folder_id: after.folder_id,
                    previous_size: before.size,
                    size: after.size,
                    previous_mime_type: &before.mime_type,
                    mime_type: &after.mime_type,
                })
                .map_err(|_| {
                    crate::errors::AsterError::internal_error(
                        "failed to serialize file activity details",
                    )
                })?,
                change.details,
            ),
        ),
    )
    .await
}

pub(crate) async fn folder_changed<C: ConnectionTrait>(
    db: &C,
    ctx: &ActivityContext,
    before: &folder::Model,
    after: &mut folder::Model,
    change: impl Into<ActivityChange>,
) -> Result<()> {
    let mut change = change.into();
    if before.name != after.name || before.parent_id != after.parent_id {
        change.details = merge_details(
            change.details,
            location_changes(
                db,
                before.parent_id,
                &before.name,
                after.parent_id,
                &after.name,
            )
            .await?,
        );
    }
    let now = ctx.now;
    folder::Entity::update_many()
        .col_expr(
            folder::Column::ModifiedByUserId,
            Expr::value(ctx.actor_user_id),
        )
        .col_expr(
            folder::Column::ModifiedByUsername,
            Expr::value(Some(ctx.actor_name.clone())),
        )
        .col_expr(folder::Column::ModifiedAt, Expr::value(Some(now)))
        .filter(folder::Column::Id.eq(after.id))
        .exec(db)
        .await?;
    after.modified_by_user_id = ctx.actor_user_id;
    after.modified_by_username = Some(ctx.actor_name.clone());
    after.modified_at = Some(now);
    workspace_activity_repo::append(
        db,
        activity_model(
            ctx,
            ActivityResource::Folder(after),
            change.action,
            merge_details(
                serde_json::to_value(FolderChangeDetails {
                    previous_name: &before.name,
                    next_name: &after.name,
                    source_parent_id: before.parent_id,
                    target_parent_id: after.parent_id,
                    previous_kind: &before.icon_kind,
                    kind: &after.icon_kind,
                    previous_key: before.icon_value.as_deref(),
                    key: after.icon_value.as_deref(),
                })
                .map_err(|_| {
                    crate::errors::AsterError::internal_error(
                        "failed to serialize folder activity details",
                    )
                })?,
                change.details,
            ),
        ),
    )
    .await
}

/// Create a directory and its activity on the same caller-owned transaction.
pub(crate) async fn create_folder<C: ConnectionTrait>(
    db: &C,
    model: folder::ActiveModel,
    source: ActivitySource,
    now: chrono::DateTime<Utc>,
) -> Result<folder::Model> {
    let folder = crate::db::repository::folder_repo::create(db, model).await?;
    folder_created(db, &folder, source, now).await?;
    Ok(folder)
}

/// Typed action with action-specific details, shared by all mutation entry points.
pub struct ActivityChange {
    action: AuditAction,
    details: serde_json::Value,
}

impl From<AuditAction> for ActivityChange {
    fn from(action: AuditAction) -> Self {
        Self {
            action,
            details: serde_json::json!({}),
        }
    }
}

impl ActivityChange {
    /// Builds the change from a typed action plus action-specific JSON details merged into the record.
    pub fn with_details(action: AuditAction, details: serde_json::Value) -> Self {
        Self { action, details }
    }
}

fn merge_details(mut base: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
    if let (Some(base), serde_json::Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

/// Retention is separate from optional audit settings; zero retains all activity by default.
pub async fn cleanup_expired(state: &impl crate::runtime::SharedRuntimeState) -> Result<u64> {
    let days = state
        .runtime_config()
        .get_i64("workspace_activity_retention_days")
        .unwrap_or(0);
    if days <= 0 {
        return Ok(0);
    }
    let Some(duration) = chrono::Duration::try_days(days) else {
        return Err(crate::errors::AsterError::validation_error(
            "activity retention days out of range",
        ));
    };
    let cutoff = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
            "a workspace mutation transaction",
        ))?
        .checked_sub_signed(duration)
        .ok_or_else(|| {
            crate::errors::AsterError::validation_error("activity retention cutoff out of range")
        })?;
    workspace_activity_repo::delete_before(state.writer_db(), cutoff).await
}

/// Channel through which a mutation reached the workspace.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    /// Ordinary authenticated REST API call.
    #[default]
    Rest,
    /// WebDAV protocol request.
    Webdav,
    /// WOPI protocol request.
    Wopi,
    /// Background task execution.
    Task,
    /// Internal service path without a protocol caller.
    Service,
}

impl ActivitySource {
    /// Stable wire name persisted in the `source` column and matched by parsing.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rest => "rest",
            Self::Webdav => "webdav",
            Self::Wopi => "wopi",
            Self::Task => "task",
            Self::Service => "service",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "rest" => Ok(Self::Rest),
            "webdav" => Ok(Self::Webdav),
            "wopi" => Ok(Self::Wopi),
            "task" => Ok(Self::Task),
            "service" => Ok(Self::Service),
            _ => Err(crate::errors::AsterError::internal_error(
                "invalid activity source",
            )),
        }
    }
}

/// Locked pre-mutation resource for metadata adapters that mutate a separate table.
pub(crate) enum ResourceSnapshot {
    File(file::Model),
    Folder(folder::Model),
}

impl ResourceSnapshot {
    /// The snapshot keeps the resource row's lock witness: the mutation time is read with it.
    pub(crate) async fn lock<'t, C: aster_forge_db::transaction::InTransaction>(
        db: &'t C,
        scope: super::scope::WorkspaceStorageScope,
        kind: aster_drive_model::types::EntityType,
        id: i64,
        clock: &aster_forge_db::clock::Clock,
    ) -> Result<aster_forge_db::lock::Locked<'t, Self>> {
        use crate::services::files::lock::{self, SubmittedLockCredentials};
        match kind {
            aster_drive_model::types::EntityType::File => {
                let file = crate::db::repository::file_repo::lock_by_id(db, id).await?;
                super::scope::ensure_active_file_scope(&file, scope)?;
                let _current = lock::enforce_file_mutation_on(
                    db,
                    &file,
                    &SubmittedLockCredentials::none(),
                    clock,
                )
                .await?;
                Ok(file.map(Self::File))
            }
            aster_drive_model::types::EntityType::Folder => {
                let folder = crate::db::repository::folder_repo::lock_by_id(db, id).await?;
                super::scope::ensure_active_folder_scope(&folder, scope)?;
                let _current = lock::enforce_folder_mutation_on(
                    db,
                    &folder,
                    aster_drive_model::types::LockDepth::Resource,
                    &SubmittedLockCredentials::none(),
                    clock,
                )
                .await?;
                Ok(folder.map(Self::Folder))
            }
        }
    }

    /// Protocol adapters already validate their submitted lock credentials.
    pub(crate) async fn lock_authorized<C: aster_forge_db::transaction::InTransaction>(
        db: &C,
        scope: super::scope::WorkspaceStorageScope,
        kind: aster_drive_model::types::EntityType,
        id: i64,
    ) -> Result<aster_forge_db::lock::Locked<'_, Self>> {
        match kind {
            aster_drive_model::types::EntityType::File => {
                let file = crate::db::repository::file_repo::lock_by_id(db, id).await?;
                super::scope::ensure_active_file_scope(&file, scope)?;
                Ok(file.map(Self::File))
            }
            aster_drive_model::types::EntityType::Folder => {
                let folder = crate::db::repository::folder_repo::lock_by_id(db, id).await?;
                super::scope::ensure_active_folder_scope(&folder, scope)?;
                Ok(folder.map(Self::Folder))
            }
        }
    }

    pub(crate) async fn record<C: ConnectionTrait>(
        &self,
        db: &C,
        ctx: &ActivityContext,
        change: ActivityChange,
    ) -> Result<()> {
        match self {
            Self::File(before) => file_changed(db, ctx, before, &mut before.clone(), change).await,
            Self::Folder(before) => {
                folder_changed(db, ctx, before, &mut before.clone(), change).await
            }
        }
    }
}

async fn location_changes<C: ConnectionTrait>(
    db: &C,
    source_parent: Option<i64>,
    source_name: &str,
    target_parent: Option<i64>,
    target_name: &str,
) -> Result<serde_json::Value> {
    let ids = [source_parent, target_parent]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let paths = crate::services::files::folder::build_folder_paths(db, &ids).await?;
    location_details(
        &paths,
        source_parent,
        source_name,
        target_parent,
        target_name,
    )
}

fn location_details(
    paths: &std::collections::HashMap<i64, String>,
    source_parent: Option<i64>,
    source_name: &str,
    target_parent: Option<i64>,
    target_name: &str,
) -> Result<serde_json::Value> {
    let path = |parent: Option<i64>, name: &str| -> Result<String> {
        let parent = match parent {
            Some(id) => paths
                .get(&id)
                .ok_or_else(|| {
                    crate::errors::AsterError::internal_error("missing activity parent path")
                })?
                .as_str(),
            None => "/",
        };
        Ok(format!("{}/{name}", parent.trim_end_matches('/')))
    };
    Ok(
        serde_json::json!({"source_path":path(source_parent,source_name)?,"target_path":path(target_parent,target_name)?}),
    )
}

/// Copy facts share one operation ID; cross-workspace readers see only their side.
pub(crate) async fn file_copied<C: ConnectionTrait>(
    db: &C,
    ctx: &ActivityContext,
    source: &file::Model,
    target: &file::Model,
) -> Result<()> {
    let mut records = Vec::with_capacity(2);
    file_copy_records(&mut records, ctx, source, target);
    workspace_activity_repo::append_many(db, records).await
}

fn file_copy_records(
    records: &mut Vec<workspace_activity::ActiveModel>,
    ctx: &ActivityContext,
    source: &file::Model,
    target: &file::Model,
) {
    let same = source.team_id == target.team_id && source.owner_user_id == target.owner_user_id;
    let details = if same {
        serde_json::json!({"source_file_id":source.id,"source_name":source.name,"source_folder_id":source.folder_id,"target_folder_id":target.folder_id})
    } else {
        records.push(activity_model(
            ctx,
            ActivityResource::File(source),
            AuditAction::FileCopy,
            serde_json::json!({"direction":"outgoing","destination_workspace":"external"}),
        ));
        serde_json::json!({"direction":"incoming","source_workspace":"external","target_folder_id":target.folder_id})
    };
    records.push(activity_model(
        ctx,
        ActivityResource::File(target),
        AuditAction::FileCopy,
        details,
    ));
}

pub(crate) async fn folder_copied<C: ConnectionTrait>(
    db: &C,
    ctx: &ActivityContext,
    source: &folder::Model,
    target: &folder::Model,
) -> Result<()> {
    let mut records = Vec::with_capacity(2);
    folder_copy_records(&mut records, ctx, source, target);
    workspace_activity_repo::append_many(db, records).await
}

fn folder_copy_records(
    records: &mut Vec<workspace_activity::ActiveModel>,
    ctx: &ActivityContext,
    source: &folder::Model,
    target: &folder::Model,
) {
    let same = source.team_id == target.team_id && source.owner_user_id == target.owner_user_id;
    let details = if same {
        serde_json::json!({"source_folder_id":source.id,"source_name":source.name,"source_parent_id":source.parent_id,"target_parent_id":target.parent_id})
    } else {
        records.push(activity_model(
            ctx,
            ActivityResource::Folder(source),
            AuditAction::FolderCopy,
            serde_json::json!({"direction":"outgoing","destination_workspace":"external"}),
        ));
        serde_json::json!({"direction":"incoming","source_workspace":"external","target_parent_id":target.parent_id})
    };
    records.push(activity_model(
        ctx,
        ActivityResource::Folder(target),
        AuditAction::FolderCopy,
        details,
    ));
}
