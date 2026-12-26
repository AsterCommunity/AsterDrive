//! SeaORM 实体定义：`background_task_owners`。
//!
//! Drive table holding the ownership columns whose legacy home, `background_tasks`,
//! was retired when Forge took over the queue (`aster_forge_tasks`). The task row
//! itself lives in Forge's table; this row is keyed by its id and cascades with it.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

/// Product ownership metadata of one Forge queue task.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "background_task_owners")]
pub struct Model {
    /// The Forge task id (`aster_forge_tasks.id`); primary key and cascade key.
    #[sea_orm(primary_key, auto_increment = false)]
    pub task_id: i64,
    /// Account that requested the task; `None` for system-initiated work.
    pub creator_user_id: Option<i64>,
    /// Team workspace the task operates on; `None` for personal or non-workspace scopes.
    pub team_id: Option<i64>,
    /// Share the task operates on; `None` when the task is not share-related.
    pub share_id: Option<i64>,
}

/// SeaORM relation definitions for this entity: intentionally empty, the row is
/// keyed by the Forge-owned task id and has no entity relation to it.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
