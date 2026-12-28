//! The live file and folder name scopes shared by the upgrade preflight and the name-key
//! migration: one name rule on every database, with the user's spelling kept in `name` and
//! matched through the 16-byte `name_key`.

use aster_forge_db_migration::{NameKeyColumns, NameKeyTable};
use sea_orm_migration::prelude::{Alias, Expr, ExprTrait as _};

/// The migration that adds and fills `name_key` on `files` and `folders`.
pub(crate) const ADD_NAME_KEYS_MIGRATION: &str = "m20261228_000003_add_name_keys";

/// The tables whose names become unique by key in one call, with the exact scope of the
/// `idx_files_unique_live_name` and `idx_folders_unique_live_name` indexes.
pub(crate) fn live_name_key_columns() -> NameKeyColumns {
    let space_kind = Expr::case(Expr::col(Alias::new("team_id")).is_null(), 0).finally(1);
    let space = Expr::case(
        Expr::col(Alias::new("team_id")).is_null(),
        Expr::col(Alias::new("owner_user_id")),
    )
    .finally(Expr::col(Alias::new("team_id")));
    let live = Expr::case(Expr::col(Alias::new("deleted_at")).is_null(), 1).finally(Expr::null());
    NameKeyColumns::new()
        .table(
            NameKeyTable::new("files", "id", "name", "name_key")
                .scope(space_kind.clone())
                .scope(space.clone())
                .scope(Expr::col(Alias::new("folder_id")).if_null(0))
                .scope(live.clone()),
        )
        .table(
            NameKeyTable::new("folders", "id", "name", "name_key")
                .scope(space_kind)
                .scope(space)
                .scope(Expr::col(Alias::new("parent_id")).if_null(0))
                .scope(live),
        )
}
