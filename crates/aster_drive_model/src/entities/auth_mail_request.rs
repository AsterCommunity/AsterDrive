//! SeaORM entity: `auth_mail_requests`, the deferred account-mail requests.

use sea_orm::entity::prelude::*;

use crate::types::AuthMailRequestKind;

/// One recorded request to mail an account (password reset, activation resend, email change).
///
/// The public request path writes exactly this row for every input that passes validation and
/// answers; the mail worker later resolves the account, decides eligibility and the cooldown on
/// the locked account row, issues the link and queues the mail, and deletes the row in the same
/// transaction.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "auth_mail_requests")]
pub struct Model {
    /// Primary key; the worker processes rows in id order.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// What is requested.
    pub kind: AuthMailRequestKind,
    /// The requesting account, for an email change; `None` for anonymous requests.
    pub user_id: Option<i64>,
    /// The normalized address (password reset, email change target) or the submitted
    /// identifier (activation resend).
    pub address: String,
    /// The client address the request came from, for the audit entry the worker writes.
    pub ip_address: Option<String>,
    /// The client user agent, for the audit entry the worker writes.
    pub user_agent: Option<String>,
    /// When the request was recorded.
    pub created_at: DateTimeUtc,
}

/// SeaORM relation definitions for this entity.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// The account an email change belongs to (FK `user_id`, deleted with the account).
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::UserId",
        to = "super::user::Column::Id"
    )]
    User,
}

impl Related<super::user::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
