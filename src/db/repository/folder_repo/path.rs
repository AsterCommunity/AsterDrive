//! `folder_repo` 仓储子模块：`path`。

use sea_orm::{
    Condition, ConnectionTrait, DbBackend, EntityTrait, ExprTrait, FromQueryResult, Statement,
    entity::prelude::DeriveIden,
    sea_query::{Asterisk, CommonTableExpression, Expr, Order, Query, UnionType, WithClause},
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::folder::{self, Entity as Folder};
use aster_forge_utils::numbers::usize_to_i64;

use super::query::{find_by_id, find_by_name_in_parent};

#[derive(Debug, Clone, FromQueryResult)]
struct ResolvedPathFolderRow {
    segment_index: i64,
    id: i64,
    name: String,
    parent_id: Option<i64>,
    team_id: Option<i64>,
    owner_user_id: Option<i64>,
    created_by_user_id: Option<i64>,
    created_by_username: String,
    modified_by_user_id: Option<i64>,
    modified_by_username: Option<String>,
    modified_at: Option<chrono::DateTime<chrono::Utc>>,
    policy_id: Option<i64>,
    icon_kind: aster_drive_model::types::FolderIconKind,
    icon_value: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<ResolvedPathFolderRow> for folder::Model {
    fn from(row: ResolvedPathFolderRow) -> Self {
        let _ = row.segment_index;
        Self {
            id: row.id,
            name: row.name,
            parent_id: row.parent_id,
            team_id: row.team_id,
            owner_user_id: row.owner_user_id,
            created_by_user_id: row.created_by_user_id,
            created_by_username: row.created_by_username,
            modified_by_user_id: row.modified_by_user_id,
            modified_by_username: row.modified_by_username,
            modified_at: row.modified_at,
            policy_id: row.policy_id,
            icon_kind: row.icon_kind,
            icon_value: row.icon_value,
            created_at: row.created_at,
            updated_at: row.updated_at,
            deleted_at: row.deleted_at,
        }
    }
}

#[derive(Debug, Clone, FromQueryResult)]
struct AncestorFolderRow {
    depth: i64,
    id: i64,
    name: String,
    parent_id: Option<i64>,
    team_id: Option<i64>,
    owner_user_id: Option<i64>,
    created_by_user_id: Option<i64>,
    created_by_username: String,
    modified_by_user_id: Option<i64>,
    modified_by_username: Option<String>,
    modified_at: Option<chrono::DateTime<chrono::Utc>>,
    policy_id: Option<i64>,
    icon_kind: aster_drive_model::types::FolderIconKind,
    icon_value: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<AncestorFolderRow> for folder::Model {
    fn from(row: AncestorFolderRow) -> Self {
        let _ = row.depth;
        Self {
            id: row.id,
            name: row.name,
            parent_id: row.parent_id,
            team_id: row.team_id,
            owner_user_id: row.owner_user_id,
            created_by_user_id: row.created_by_user_id,
            created_by_username: row.created_by_username,
            modified_by_user_id: row.modified_by_user_id,
            modified_by_username: row.modified_by_username,
            modified_at: row.modified_at,
            policy_id: row.policy_id,
            icon_kind: row.icon_kind,
            icon_value: row.icon_value,
            created_at: row.created_at,
            updated_at: row.updated_at,
            deleted_at: row.deleted_at,
        }
    }
}

#[derive(DeriveIden)]
enum RequestedSegments {
    Table,
    Column1,
    Column2,
}

#[derive(DeriveIden)]
enum RequestedValues {
    Table,
}

#[derive(DeriveIden)]
enum FolderChain {
    Table,
    SegmentIndex,
    Id,
    Name,
    ParentId,
    TeamId,
    OwnerUserId,
    CreatedByUserId,
    CreatedByUsername,
    ModifiedByUserId,
    ModifiedByUsername,
    ModifiedAt,
    PolicyId,
    IconKind,
    IconValue,
    CreatedAt,
    UpdatedAt,
    DeletedAt,
}

#[derive(Clone, Copy)]
enum AncestorScope {
    Owner { user_id: i64 },
    Team { team_id: i64 },
}

fn build_find_ancestors_statement(
    backend: DbBackend,
    scope: AncestorScope,
    folder_id: i64,
) -> Statement {
    let maximum_depth = aster_drive_model::types::folder::MAX_FOLDER_DEPTH;
    // Query-local recursion leaves pooled MySQL connections unchanged. The SQL
    // cutoff also includes one sentinel row for detecting unsupported hierarchies.
    let recursion_hint = match backend {
        DbBackend::MySql => format!(
            "/*+ SET_VAR(cte_max_recursion_depth = {}) */",
            maximum_depth + 1
        ),
        _ => String::new(),
    };
    let root_depth_expr = match backend {
        DbBackend::Postgres => "CAST(0 AS BIGINT)",
        DbBackend::MySql => "CAST(0 AS SIGNED)",
        _ => "CAST(0 AS INTEGER)",
    };
    let (sql, values) = match (backend, scope) {
        (DbBackend::Postgres, AncestorScope::Owner { user_id }) => (
            format!(
                "WITH RECURSIVE folder_ancestors ( \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             ) AS ( \
                 SELECT \
                     {root_depth_expr} AS depth, \
                     f.id, \
                     f.name, \
                     f.parent_id, \
                     f.team_id, \
                     f.owner_user_id, \
                     f.created_by_user_id, \
                     f.created_by_username, f.modified_by_user_id, f.modified_by_username, f.modified_at, \
                     f.policy_id, \
                     f.icon_kind, \
                     f.icon_value, \
                     f.created_at, \
                     f.updated_at, \
                     f.deleted_at \
                 FROM folders f \
                 WHERE f.id = $1 \
                   AND f.owner_user_id = $2 \
                 UNION ALL \
                 SELECT \
                     fa.depth + 1, \
                     parent.id, \
                     parent.name, \
                     parent.parent_id, \
                     parent.team_id, \
                     parent.owner_user_id, \
                     parent.created_by_user_id, \
                     parent.created_by_username, parent.modified_by_user_id, parent.modified_by_username, parent.modified_at, \
                     parent.policy_id, \
                     parent.icon_kind, \
                     parent.icon_value, \
                     parent.created_at, \
                     parent.updated_at, \
                     parent.deleted_at \
                 FROM folders parent \
                 JOIN folder_ancestors fa ON fa.parent_id = parent.id \
                 WHERE parent.owner_user_id = $2 \
                   AND fa.depth < {maximum_depth} \
             ) \
             SELECT {recursion_hint} \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             FROM folder_ancestors \
             ORDER BY depth DESC"
            ),
            vec![folder_id.into(), user_id.into()],
        ),
        (DbBackend::Postgres, AncestorScope::Team { team_id }) => (
            format!(
                "WITH RECURSIVE folder_ancestors ( \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             ) AS ( \
                 SELECT \
                     {root_depth_expr} AS depth, \
                     f.id, \
                     f.name, \
                     f.parent_id, \
                     f.team_id, \
                     f.owner_user_id, \
                     f.created_by_user_id, \
                     f.created_by_username, f.modified_by_user_id, f.modified_by_username, f.modified_at, \
                     f.policy_id, \
                     f.icon_kind, \
                     f.icon_value, \
                     f.created_at, \
                     f.updated_at, \
                     f.deleted_at \
                 FROM folders f \
                 WHERE f.id = $1 \
                   AND f.team_id = $2 \
                 UNION ALL \
                 SELECT \
                     fa.depth + 1, \
                     parent.id, \
                     parent.name, \
                     parent.parent_id, \
                     parent.team_id, \
                     parent.owner_user_id, \
                     parent.created_by_user_id, \
                     parent.created_by_username, parent.modified_by_user_id, parent.modified_by_username, parent.modified_at, \
                     parent.policy_id, \
                     parent.icon_kind, \
                     parent.icon_value, \
                     parent.created_at, \
                     parent.updated_at, \
                     parent.deleted_at \
                 FROM folders parent \
                 JOIN folder_ancestors fa ON fa.parent_id = parent.id \
                 WHERE parent.team_id = $2 \
                   AND fa.depth < {maximum_depth} \
             ) \
             SELECT {recursion_hint} \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             FROM folder_ancestors \
             ORDER BY depth DESC"
            ),
            vec![folder_id.into(), team_id.into()],
        ),
        (_, AncestorScope::Owner { user_id }) => (
            format!(
                "WITH RECURSIVE folder_ancestors ( \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             ) AS ( \
                 SELECT \
                     {root_depth_expr} AS depth, \
                     f.id, \
                     f.name, \
                     f.parent_id, \
                     f.team_id, \
                     f.owner_user_id, \
                     f.created_by_user_id, \
                     f.created_by_username, f.modified_by_user_id, f.modified_by_username, f.modified_at, \
                     f.policy_id, \
                     f.icon_kind, \
                     f.icon_value, \
                     f.created_at, \
                     f.updated_at, \
                     f.deleted_at \
                 FROM folders f \
                 WHERE f.id = ? \
                   AND f.owner_user_id = ? \
                 UNION ALL \
                 SELECT \
                     fa.depth + 1, \
                     parent.id, \
                     parent.name, \
                     parent.parent_id, \
                     parent.team_id, \
                     parent.owner_user_id, \
                     parent.created_by_user_id, \
                     parent.created_by_username, parent.modified_by_user_id, parent.modified_by_username, parent.modified_at, \
                     parent.policy_id, \
                     parent.icon_kind, \
                     parent.icon_value, \
                     parent.created_at, \
                     parent.updated_at, \
                     parent.deleted_at \
                 FROM folders parent \
                 JOIN folder_ancestors fa ON fa.parent_id = parent.id \
                 WHERE parent.owner_user_id = ? \
                   AND fa.depth < {maximum_depth} \
             ) \
             SELECT {recursion_hint} \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             FROM folder_ancestors \
             ORDER BY depth DESC"
            ),
            vec![folder_id.into(), user_id.into(), user_id.into()],
        ),
        (_, AncestorScope::Team { team_id }) => (
            format!(
                "WITH RECURSIVE folder_ancestors ( \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             ) AS ( \
                 SELECT \
                     {root_depth_expr} AS depth, \
                     f.id, \
                     f.name, \
                     f.parent_id, \
                     f.team_id, \
                     f.owner_user_id, \
                     f.created_by_user_id, \
                     f.created_by_username, f.modified_by_user_id, f.modified_by_username, f.modified_at, \
                     f.policy_id, \
                     f.icon_kind, \
                     f.icon_value, \
                     f.created_at, \
                     f.updated_at, \
                     f.deleted_at \
                 FROM folders f \
                 WHERE f.id = ? \
                   AND f.team_id = ? \
                 UNION ALL \
                 SELECT \
                     fa.depth + 1, \
                     parent.id, \
                     parent.name, \
                     parent.parent_id, \
                     parent.team_id, \
                     parent.owner_user_id, \
                     parent.created_by_user_id, \
                     parent.created_by_username, parent.modified_by_user_id, parent.modified_by_username, parent.modified_at, \
                     parent.policy_id, \
                     parent.icon_kind, \
                     parent.icon_value, \
                     parent.created_at, \
                     parent.updated_at, \
                     parent.deleted_at \
                 FROM folders parent \
                 JOIN folder_ancestors fa ON fa.parent_id = parent.id \
                 WHERE parent.team_id = ? \
                   AND fa.depth < {maximum_depth} \
             ) \
             SELECT {recursion_hint} \
                 depth, id, name, parent_id, team_id, owner_user_id, created_by_user_id, created_by_username, modified_by_user_id, modified_by_username, modified_at, policy_id, icon_kind, icon_value, created_at, updated_at, deleted_at \
             FROM folder_ancestors \
             ORDER BY depth DESC"
            ),
            vec![folder_id.into(), team_id.into(), team_id.into()],
        ),
    };

    Statement::from_sql_and_values(backend, sql, values)
}

async fn find_ancestor_models_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: AncestorScope,
    folder_id: i64,
) -> Result<Vec<folder::Model>> {
    let rows = AncestorFolderRow::find_by_statement(build_find_ancestors_statement(
        db.get_database_backend(),
        scope,
        folder_id,
    ))
    .all(db)
    .await
    .map_err(AsterError::from)?;

    // The CTE bounds database work even for inconsistent topology; validate
    // the projection before presenting a partial or cyclic breadcrumb chain.
    let mut seen = std::collections::HashSet::new();
    if rows.iter().any(|row| {
        row.depth >= aster_drive_model::types::folder::MAX_FOLDER_DEPTH as i64
            || !seen.insert(row.id)
    }) {
        return Err(AsterError::validation_error(
            "folder ancestry exceeds depth budget or contains a cycle",
        ));
    }
    if rows.first().is_some_and(|row| row.parent_id.is_some())
        || rows
            .windows(2)
            .any(|pair| pair[1].parent_id != Some(pair[0].id))
    {
        return Err(AsterError::validation_error(
            "folder ancestry is incomplete",
        ));
    }
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Return the height in folder levels, including the root, without materializing its contents.
/// The caller serializes workspace mutations while checking and publishing a new parent.
pub(crate) async fn find_subtree_height<C: ConnectionTrait>(
    db: &C,
    scope: super::common::FolderScope,
    root_id: i64,
    include_deleted: bool,
) -> Result<usize> {
    #[derive(FromQueryResult)]
    struct Height {
        maximum_depth: Option<i64>,
    }

    let backend = db.get_database_backend();
    let maximum_depth = aster_drive_model::types::folder::MAX_FOLDER_DEPTH;
    let (scope_column, scope_id) = match scope {
        super::common::FolderScope::Personal { user_id } => ("owner_user_id", user_id),
        super::common::FolderScope::Team { team_id } => ("team_id", team_id),
    };
    let (root_placeholder, scope_placeholder, recursive_scope_placeholder, depth_type) =
        match backend {
            DbBackend::Postgres => ("$1", "$2", "$2", "BIGINT"),
            DbBackend::MySql => ("?", "?", "?", "SIGNED"),
            _ => ("?", "?", "?", "INTEGER"),
        };
    let active_root = if include_deleted {
        ""
    } else {
        "AND f.deleted_at IS NULL"
    };
    let active_child = if include_deleted {
        ""
    } else {
        "AND child.deleted_at IS NULL"
    };
    let hint = match backend {
        DbBackend::MySql => format!(
            "/*+ SET_VAR(cte_max_recursion_depth = {}) */",
            maximum_depth + 1
        ),
        _ => String::new(),
    };
    let sql = format!(
        "WITH RECURSIVE subtree (id, depth) AS ( \
             SELECT f.id, CAST(0 AS {depth_type}) FROM folders f \
             WHERE f.id = {root_placeholder} AND f.{scope_column} = {scope_placeholder} {active_root} \
             UNION ALL \
             SELECT child.id, subtree.depth + 1 FROM folders child \
             JOIN subtree ON child.parent_id = subtree.id \
             WHERE child.{scope_column} = {recursive_scope_placeholder} \
               {active_child} AND subtree.depth < {maximum_depth} \
         ) SELECT {hint} CAST(MAX(depth) AS {depth_type}) AS maximum_depth FROM subtree"
    );
    let mut values = vec![root_id.into(), scope_id.into()];
    if backend != DbBackend::Postgres {
        values.push(scope_id.into());
    }
    let row = Height::find_by_statement(Statement::from_sql_and_values(backend, sql, values))
        .one(db)
        .await
        .map_err(AsterError::from)?;
    let depth = row
        .and_then(|row| row.maximum_depth)
        .ok_or_else(|| AsterError::folder_not_found("folder subtree root is unavailable"))?;
    let depth = usize::try_from(depth)
        .map_err(|_| AsterError::validation_error("invalid folder subtree depth"))?;
    if depth >= maximum_depth {
        return Err(AsterError::validation_error(
            "folder hierarchy exceeds the 4096-level limit or contains a cycle",
        ));
    }
    Ok(depth + 1)
}

/// The live folder `root_id` and every live folder below it, the root first, in one query.
/// The caller serializes workspace mutations, so the tree does not change under the result.
pub(crate) async fn find_subtree_ids<C: ConnectionTrait>(
    db: &C,
    scope: super::common::FolderScope,
    root_id: i64,
) -> Result<Vec<i64>> {
    #[derive(FromQueryResult)]
    struct Member {
        id: i64,
    }

    let backend = db.get_database_backend();
    let maximum_depth = aster_drive_model::types::folder::MAX_FOLDER_DEPTH;
    let (scope_column, scope_id) = match scope {
        super::common::FolderScope::Personal { user_id } => ("owner_user_id", user_id),
        super::common::FolderScope::Team { team_id } => ("team_id", team_id),
    };
    let (root_placeholder, scope_placeholder, depth_type) = match backend {
        DbBackend::Postgres => ("$1", "$2", "BIGINT"),
        DbBackend::MySql => ("?", "?", "SIGNED"),
        _ => ("?", "?", "INTEGER"),
    };
    let hint = match backend {
        DbBackend::MySql => format!(
            "/*+ SET_VAR(cte_max_recursion_depth = {}) */",
            maximum_depth + 1
        ),
        _ => String::new(),
    };
    let sql = format!(
        "WITH RECURSIVE subtree (id, depth) AS ( \
             SELECT f.id, CAST(0 AS {depth_type}) FROM folders f \
             WHERE f.id = {root_placeholder} AND f.{scope_column} = {scope_placeholder} \
               AND f.deleted_at IS NULL \
             UNION ALL \
             SELECT child.id, subtree.depth + 1 FROM folders child \
             JOIN subtree ON child.parent_id = subtree.id \
             WHERE child.{scope_column} = {scope_placeholder} \
               AND child.deleted_at IS NULL AND subtree.depth < {maximum_depth} \
         ) SELECT {hint} id FROM subtree ORDER BY depth, id"
    );
    let mut values = vec![root_id.into(), scope_id.into()];
    if backend != DbBackend::Postgres {
        values.push(scope_id.into());
    }
    let members = Member::find_by_statement(Statement::from_sql_and_values(backend, sql, values))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if members.is_empty() {
        return Err(AsterError::folder_not_found(format!("folder #{root_id}")));
    }
    Ok(members.into_iter().map(|member| member.id).collect())
}

fn requested_segments_subquery(segments: &[String]) -> Result<sea_orm::sea_query::SelectStatement> {
    Ok(Query::select()
        .column(Asterisk)
        .from_values(
            segments
                .iter()
                .enumerate()
                .map(|(idx, segment)| {
                    Ok((
                        usize_to_i64(idx.saturating_add(1), "requested path segment index")?,
                        segment.clone(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?,
            RequestedValues::Table,
        )
        .to_owned())
}

fn build_resolve_path_chain_query(
    user_id: i64,
    root_parent_id: Option<i64>,
    segments: &[String],
) -> Result<sea_orm::sea_query::WithQuery> {
    let base_requested = requested_segments_subquery(segments)?;
    let recursive_requested = requested_segments_subquery(segments)?;

    let mut base_select = Query::select();
    base_select
        .column((RequestedSegments::Table, RequestedSegments::Column1))
        .column((folder::Entity, folder::Column::Id))
        .column((folder::Entity, folder::Column::Name))
        .column((folder::Entity, folder::Column::ParentId))
        .column((folder::Entity, folder::Column::TeamId))
        .column((folder::Entity, folder::Column::OwnerUserId))
        .column((folder::Entity, folder::Column::CreatedByUserId))
        .column((folder::Entity, folder::Column::CreatedByUsername))
        .column((folder::Entity, folder::Column::ModifiedByUserId))
        .column((folder::Entity, folder::Column::ModifiedByUsername))
        .column((folder::Entity, folder::Column::ModifiedAt))
        .column((folder::Entity, folder::Column::PolicyId))
        .column((folder::Entity, folder::Column::IconKind))
        .column((folder::Entity, folder::Column::IconValue))
        .column((folder::Entity, folder::Column::CreatedAt))
        .column((folder::Entity, folder::Column::UpdatedAt))
        .column((folder::Entity, folder::Column::DeletedAt))
        .from(folder::Entity)
        .join_subquery(
            sea_orm::JoinType::InnerJoin,
            base_requested,
            RequestedSegments::Table,
            Condition::all()
                .add(Expr::col((RequestedSegments::Table, RequestedSegments::Column1)).eq(1))
                .add(
                    Expr::col((folder::Entity, folder::Column::Name))
                        .equals((RequestedSegments::Table, RequestedSegments::Column2)),
                ),
        )
        .and_where(Expr::col((folder::Entity, folder::Column::OwnerUserId)).eq(user_id))
        .and_where(Expr::col((folder::Entity, folder::Column::TeamId)).is_null())
        .and_where(Expr::col((folder::Entity, folder::Column::DeletedAt)).is_null());

    base_select = match root_parent_id {
        Some(root_parent_id) => base_select
            .and_where(Expr::col((folder::Entity, folder::Column::ParentId)).eq(root_parent_id))
            .to_owned(),
        None => base_select
            .and_where(Expr::col((folder::Entity, folder::Column::ParentId)).is_null())
            .to_owned(),
    };

    let recursive_select = Query::select()
        .column((RequestedSegments::Table, RequestedSegments::Column1))
        .column((folder::Entity, folder::Column::Id))
        .column((folder::Entity, folder::Column::Name))
        .column((folder::Entity, folder::Column::ParentId))
        .column((folder::Entity, folder::Column::TeamId))
        .column((folder::Entity, folder::Column::OwnerUserId))
        .column((folder::Entity, folder::Column::CreatedByUserId))
        .column((folder::Entity, folder::Column::CreatedByUsername))
        .column((folder::Entity, folder::Column::ModifiedByUserId))
        .column((folder::Entity, folder::Column::ModifiedByUsername))
        .column((folder::Entity, folder::Column::ModifiedAt))
        .column((folder::Entity, folder::Column::PolicyId))
        .column((folder::Entity, folder::Column::IconKind))
        .column((folder::Entity, folder::Column::IconValue))
        .column((folder::Entity, folder::Column::CreatedAt))
        .column((folder::Entity, folder::Column::UpdatedAt))
        .column((folder::Entity, folder::Column::DeletedAt))
        .from(folder::Entity)
        .join(
            sea_orm::JoinType::InnerJoin,
            FolderChain::Table,
            Expr::col((folder::Entity, folder::Column::ParentId))
                .equals((FolderChain::Table, FolderChain::Id)),
        )
        .join_subquery(
            sea_orm::JoinType::InnerJoin,
            recursive_requested,
            RequestedSegments::Table,
            Condition::all()
                .add(
                    Expr::col((RequestedSegments::Table, RequestedSegments::Column1))
                        .eq(Expr::col((FolderChain::Table, FolderChain::SegmentIndex)).add(1)),
                )
                .add(
                    Expr::col((folder::Entity, folder::Column::Name))
                        .equals((RequestedSegments::Table, RequestedSegments::Column2)),
                ),
        )
        .and_where(Expr::col((folder::Entity, folder::Column::OwnerUserId)).eq(user_id))
        .and_where(Expr::col((folder::Entity, folder::Column::TeamId)).is_null())
        .and_where(Expr::col((folder::Entity, folder::Column::DeletedAt)).is_null())
        .to_owned();

    let folder_chain_cte = CommonTableExpression::new()
        .table_name(FolderChain::Table)
        .columns([
            FolderChain::SegmentIndex,
            FolderChain::Id,
            FolderChain::Name,
            FolderChain::ParentId,
            FolderChain::TeamId,
            FolderChain::OwnerUserId,
            FolderChain::CreatedByUserId,
            FolderChain::CreatedByUsername,
            FolderChain::ModifiedByUserId,
            FolderChain::ModifiedByUsername,
            FolderChain::ModifiedAt,
            FolderChain::PolicyId,
            FolderChain::IconKind,
            FolderChain::IconValue,
            FolderChain::CreatedAt,
            FolderChain::UpdatedAt,
            FolderChain::DeletedAt,
        ])
        .query(
            base_select
                .union(UnionType::All, recursive_select)
                .to_owned(),
        )
        .to_owned();

    let final_select = Query::select()
        .column((FolderChain::Table, FolderChain::SegmentIndex))
        .column((FolderChain::Table, FolderChain::Id))
        .column((FolderChain::Table, FolderChain::Name))
        .column((FolderChain::Table, FolderChain::ParentId))
        .column((FolderChain::Table, FolderChain::TeamId))
        .column((FolderChain::Table, FolderChain::OwnerUserId))
        .column((FolderChain::Table, FolderChain::CreatedByUserId))
        .column((FolderChain::Table, FolderChain::CreatedByUsername))
        .column((FolderChain::Table, FolderChain::ModifiedByUserId))
        .column((FolderChain::Table, FolderChain::ModifiedByUsername))
        .column((FolderChain::Table, FolderChain::ModifiedAt))
        .column((FolderChain::Table, FolderChain::PolicyId))
        .column((FolderChain::Table, FolderChain::IconKind))
        .column((FolderChain::Table, FolderChain::IconValue))
        .column((FolderChain::Table, FolderChain::CreatedAt))
        .column((FolderChain::Table, FolderChain::UpdatedAt))
        .column((FolderChain::Table, FolderChain::DeletedAt))
        .from(FolderChain::Table)
        .order_by((FolderChain::Table, FolderChain::SegmentIndex), Order::Asc)
        .to_owned();

    let with_clause = WithClause::new()
        .recursive(true)
        .cte(folder_chain_cte)
        .to_owned();

    Ok(with_clause.query(final_select))
}

async fn resolve_path_chain_iteratively<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    root_parent_id: Option<i64>,
    segments: &[String],
) -> Result<Vec<folder::Model>> {
    let mut resolved = Vec::with_capacity(segments.len());
    let mut current_parent = root_parent_id;

    for segment in segments {
        let Some(folder) = find_by_name_in_parent(db, user_id, current_parent, segment).await?
        else {
            break;
        };
        current_parent = Some(folder.id);
        resolved.push(folder);
    }

    Ok(resolved)
}

/// 批量解析路径前缀中的文件夹链，避免逐段 round-trip。
///
/// `resolve_path_chain` only resolves personal user-space folders.
/// `build_resolve_path_chain_query` applies `TeamId IS NULL`, so team-root
/// paths will not match here. Callers resolving team folders must use a
/// different team-aware code path instead of this helper.
///
/// 返回已成功匹配的文件夹链；如果中途断开，只返回前缀中已匹配的部分。
pub async fn resolve_path_chain<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    root_parent_id: Option<i64>,
    segments: &[String],
) -> Result<Vec<folder::Model>> {
    if segments.is_empty() {
        return Ok(vec![]);
    }

    if matches!(db.get_database_backend(), sea_orm::DbBackend::MySql) {
        // SeaQuery builds this walk with a recursive CTE over an inline VALUES list.
        // PostgreSQL / SQLite accept that shape, but MySQL does not reliably support it.
        // WebDAV only needs path resolution here, so fall back to indexed per-segment lookups.
        return resolve_path_chain_iteratively(db, user_id, root_parent_id, segments).await;
    }

    // The recursive walk keeps hitting idx_folders_owner_deleted_parent_name instead of issuing
    // one query per path segment.
    let rows = Folder::find()
        .from_raw_sql(
            db.get_database_backend()
                .build(&build_resolve_path_chain_query(
                    user_id,
                    root_parent_id,
                    segments,
                )?),
        )
        .into_model::<ResolvedPathFolderRow>()
        .all(db)
        .await
        .map_err(AsterError::from)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

pub(crate) async fn find_ancestor_models<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: i64,
) -> Result<Vec<folder::Model>> {
    find_ancestor_models_in_scope(db, AncestorScope::Owner { user_id }, folder_id).await
}

pub(crate) async fn find_team_ancestor_models<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: i64,
) -> Result<Vec<folder::Model>> {
    find_ancestor_models_in_scope(db, AncestorScope::Team { team_id }, folder_id).await
}

/// 查找文件夹的祖先链（从根下第一层到当前文件夹），校验归属与未删除
pub async fn find_ancestors<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: i64,
) -> Result<Vec<(i64, String)>> {
    let folder = find_by_id(db, folder_id).await?;
    crate::ownership::verify_optional_owner(folder.owner_user_id, user_id, "folder")?;
    if folder.deleted_at.is_some() {
        return Err(AsterError::file_not_found(format!(
            "folder #{folder_id} is in trash"
        )));
    }

    let ancestors = find_ancestor_models(db, user_id, folder_id).await?;
    if ancestors
        .iter()
        .any(|ancestor| ancestor.deleted_at.is_some())
    {
        return Err(AsterError::folder_not_found("folder ancestor is in trash"));
    }
    Ok(ancestors
        .into_iter()
        .map(|folder| (folder.id, folder.name))
        .collect())
}
