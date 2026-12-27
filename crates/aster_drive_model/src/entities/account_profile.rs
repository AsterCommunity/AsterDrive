//! SeaORM 实体定义：`account_profile`（产品自有账户资料表 `account_profiles`）。
//!
//! 账号身份字段（用户名、邮箱、密码 hash、状态、邮箱验证状态、待验证邮箱、会话代）由
//! AsterForge 的账号表拥有，经 `aster_forge_auth::accounts::AccountStore` 读取；本表只保存
//! Drive 自己的产品字段，并以 `id` 引用 `aster_forge_auth_accounts.id`（`ON DELETE RESTRICT`）。

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::types::{AvatarSource, StoredUserConfig, UserRole};

/// Per-account product profile row: role, quota accounting, policy group
/// routing, preferences, display profile and avatar state.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), schema(as = AccountProfileModel))]
#[sea_orm(table_name = "account_profiles")]
pub struct Model {
    /// Account id; primary key and key to `aster_forge_auth_accounts.id`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i64,
    /// Instance-wide permission level.
    pub role: UserRole,
    /// Total storage bytes currently attributed to the account; kept consistent
    /// with upload/finalization and quota checks.
    pub storage_used: i64,
    /// Personal storage quota in bytes; `0` = unlimited.
    pub storage_quota: i64,
    /// Storage policy profile routing this account's uploads; `None` falls back
    /// to the system default profile.
    pub policy_group_id: Option<i64>,
    /// Row creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTimeUtc,
    /// Row last-update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTimeUtc,
    /// Versioned preference blob (JSON); `None` before first write.
    /// Never serialized to API responses.
    #[serde(skip_serializing)]
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub config: Option<StoredUserConfig>,
    /// Name shown instead of the login name; `None` means "use username".
    pub display_name: Option<String>,
    /// Extra identity fields WOPI client apps request for this account
    /// (connector-supplied, app-specific JSON); `None` when not configured.
    pub wopi_user_info: Option<String>,
    /// Which avatar representation is active.
    pub avatar_source: AvatarSource,
    /// Storage key of the uploaded avatar object; `None` unless
    /// `avatar_source` is upload (or the upload was cleared).
    pub avatar_key: Option<String>,
    /// Monotonic avatar revision starting at 1 and incremented on every
    /// avatar change; doubles as the compare-and-swap guard for concurrent
    /// uploads and busts cached avatar URLs.
    pub avatar_version: i32,
}

/// SeaORM relation definitions for this entity.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// Storage policy profile routing this account (FK `policy_group_id`).
    #[sea_orm(
        belongs_to = "super::storage_policy_group::Entity",
        from = "Column::PolicyGroupId",
        to = "super::storage_policy_group::Column::Id"
    )]
    StoragePolicyGroup,
}

impl Related<super::storage_policy_group::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::StoragePolicyGroup.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
