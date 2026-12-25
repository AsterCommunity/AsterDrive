//! 仓储模块：`external_auth_provider_repo`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::db::repository::cursor::{after_value, decode_cursor_value, encode_cursor_value};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::external_auth_provider::{self, Entity as ExternalAuthProvider};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_external_auth::provider::ExternalAuthProviderKind;

/// A page of providers, ordered by `(display_name, id)`.
pub type ProviderPage = CursorPage<external_auth_provider::Model, StringIdCursor>;

/// Lists every external auth provider, ordered by display name then id.
pub async fn find_all(db: &DatabaseConnection) -> Result<Vec<external_auth_provider::Model>> {
    ExternalAuthProvider::find()
        .order_by_asc(external_auth_provider::Column::DisplayName)
        .order_by_asc(external_auth_provider::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Paginates providers restricted to the given kinds, ordered by display name then id
/// ascending.
///
/// `limit` is the handler's page size (its endpoint's maximum already applied); `after` is the
/// `(display_name, id)` cursor of the last item of the previous page. The page carries the
/// filtered total and a next cursor, which is absent on the last page.
pub async fn find_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    supported_kinds: impl IntoIterator<Item = ExternalAuthProviderKind>,
) -> Result<ProviderPage> {
    let base = ExternalAuthProvider::find()
        .filter(external_auth_provider::Column::ProviderKind.is_in(supported_kinds));
    let total = base.clone().count(db).await.map_err(AsterError::from)?;

    let mut query = base;
    if let Some((value, id)) = after {
        let display_name = decode_cursor_value::<String>(&value, "external auth provider")?;
        query = query.filter(after_value(
            external_auth_provider::Column::DisplayName,
            external_auth_provider::Column::Id,
            display_name,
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
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |provider| StringIdCursor {
            value: encode_cursor_value(&provider.display_name),
            id: provider.id,
        },
    ))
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
pub async fn lock_by_id<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<external_auth_provider::Model> {
    use aster_forge_db::lock::LockingSelect;
    ExternalAuthProvider::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("external auth provider #{id}")))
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
pub async fn create(
    db: &DatabaseConnection,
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

/// Overwrites only the provider's `updated_at`. Returns `false` when the id
/// does not exist.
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
