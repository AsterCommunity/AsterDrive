//! Email addresses claimed by accounts; one row per address across `email` and `pending_email`.
use sea_orm::entity::prelude::*;

use crate::types::user::UserEmailClaimKind;

/// An email address reserved by one account, as its email or as its pending email change.
///
/// The unique `email` index is what keeps two accounts from claiming the same address across
/// both columns: every write of `users.email` or `users.pending_email` claims its address here in
/// the same transaction. Rows follow their account (`ON DELETE CASCADE`).
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "user_email_claims")]
pub struct Model {
    /// Surrogate primary key.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Account holding the claim; at most one claim per account and kind.
    pub user_id: i64,
    /// Claimed, normalized address; unique across all accounts and kinds.
    pub email: String,
    /// Which account column the address is reserved for.
    pub kind: UserEmailClaimKind,
}

/// SeaORM relation definitions for this entity.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// The account holding the claim (FK `user_id`).
    #[sea_orm(
        belongs_to = "super::account_profile::Entity",
        from = "Column::UserId",
        to = "super::account_profile::Column::Id"
    )]
    User,
}

impl Related<super::account_profile::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
