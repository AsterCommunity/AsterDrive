//! 仓储模块：`external_auth_provider_repo`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::external_auth_provider::{self, Entity as ExternalAuthProvider};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::lock::{Locked, LockingSelect, Shared};
use aster_forge_db::sort::after_value;
use aster_forge_db::transaction::InTransaction;
use aster_forge_external_auth::provider::ExternalAuthProviderKind;

/// Lists every external auth provider, ordered by display name then id.
pub async fn find_all(db: &DatabaseConnection) -> Result<Vec<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of providers restricted to the given kinds, ordered
/// by display name then id, together with the total matching count.
pub async fn find_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    supported_kinds: impl IntoIterator<Item = ExternalAuthProviderKind>,
) -> Result<CursorPage<external_auth_provider::Model, StringIdCursor>> {
    let base = ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::ProviderKind.is_in(supported_kinds));
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((name, id)) = after {
        let name: String = cursor::decode_cursor_value(&name, "external auth provider")?;
        query = query.filter(after_value(
            external_auth_provider::Column::DisplayName,
            external_auth_provider::Column::Id,
            name,
            id,
            SortOrder::Asc,
        ));
    }
    let items = query
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        StringIdCursor {
            value: cursor::encode_cursor_value(&last.display_name),
            id: last.id,
        }
    }))
}

/// Lists all providers of one kind (enabled or not), ordered by display name
/// then id.
pub async fn find_all_by_kind(
    db: &DatabaseConnection,
    kind: ExternalAuthProviderKind,
) -> Result<Vec<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::ProviderKind.eq(kind))
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists every enabled provider across all kinds, ordered by display name then id.
pub async fn find_enabled<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::Enabled.eq(true))
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the enabled providers of one kind, ordered by display name then id.
pub async fn find_enabled_by_kind(
    db: &DatabaseConnection,
    kind: ExternalAuthProviderKind,
) -> Result<Vec<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::Enabled.eq(true))
        .filter(external_auth_provider::Column::ProviderKind.eq(kind))
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a provider by id, returning `record_not_found` when absent.
pub async fn find_by_id<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<external_auth_provider::Model> {
    ExternalAuthProvider::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("external auth provider #{id}")))
}

/// Hold current provider settings through an identity-association transaction. Admin edits and
/// deletion update the same row, so policy approval and the new sign-in method commit in order.
pub async fn lock_by_id<C: InTransaction>(
    db: &C,
    id: i64,
) -> Result<external_auth_provider::Model> {
    ExternalAuthProvider::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::record_not_found(format!("external auth provider #{id}")))
}

/// Locks a provider row shared (`FOR SHARE`) inside the sign-in transaction and returns it, for
/// [`ExternalHooks::lock_provider_in`](aster_forge_auth::external::sign_in::ExternalHooks).
/// Shared locks let concurrent sign-ins proceed together while a provider edit waits for them.
pub async fn lock_shared_by_id<C: InTransaction>(
    db: &C,
    id: i64,
) -> Result<Option<external_auth_provider::Model>> {
    Ok(ExternalAuthProvider::find_by_id(id)
        .one_for_share(db)
        .await
        .map_err(AsterError::from)?
        .map(Shared::into_row))
}

/// Finds a provider by its unique (kind, key) identity. Returns `None` when no
/// provider matches the pair.
pub async fn find_by_kind_key(
    db: &DatabaseConnection,
    kind: ExternalAuthProviderKind,
    key: &str,
) -> Result<Option<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::ProviderKind.eq(kind))
        .filter(external_auth_provider::Column::Key.eq(key))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Inserts a new provider from the given active model.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: external_auth_provider::ActiveModel,
) -> Result<external_auth_provider::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given provider model's changed fields.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: external_auth_provider::ActiveModel,
) -> Result<external_auth_provider::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Deletes a provider by id, returning `record_not_found` when it does not exist.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = ExternalAuthProvider::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!(
            "external auth provider #{id}"
        )));
    }
    Ok(())
}

/// Deletes a provider row inside the caller's transaction, answering whether a row was deleted
/// (the external sign-in's `delete_provider_row_in` hook).
pub async fn delete_in_txn<C: InTransaction>(db: &C, id: i64) -> Result<bool> {
    let result = ExternalAuthProvider::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// Overwrites only the provider's `updated_at`. Returns `false` when the id
/// does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_updated_at(
    db: &DatabaseConnection,
    id: i64,
    updated_at: chrono::DateTime<Utc>,
) -> Result<bool> {
    let result = ExternalAuthProvider::update_many()
        .col_expr(
            external_auth_provider::Column::UpdatedAt,
            Expr::value(updated_at),
        )
        .filter(external_auth_provider::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}
