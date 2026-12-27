//! SeaORM 实体定义：`auth_session_extras`（Forge 会话表的产品附加信息）。
//!
//! Forge 的 `Sessions` 拥有 `aster_forge_auth_sessions` 的每一行；Drive 在
//! `auth_session_extras` 里以会话的 `sid` 保存只属于产品展示的设备信息
//! （客户端地址、User-Agent、最近活动时间）。`session_id` 外键指向会话表，
//! `ON DELETE CASCADE`，Forge 的清理删除会话行时附加信息随之删除。

use sea_orm::entity::prelude::*;

/// Per-session product extras keyed by the Forge session id.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "auth_session_extras")]
pub struct Model {
    /// The session id (`sid`) of the Forge session row.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub session_id: String,
    /// Client `User-Agent` observed on the session; `None` when unknown.
    pub user_agent: Option<String>,
    /// Client IP observed on the session; `None` when unknown.
    pub ip_address: Option<String>,
    /// UTC instant of the session's latest authenticated activity.
    pub last_seen_at: DateTimeUtc,
}

/// No database-level relations are declared for this entity: the reference is
/// to Forge's owned session table, which product entities do not map.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
