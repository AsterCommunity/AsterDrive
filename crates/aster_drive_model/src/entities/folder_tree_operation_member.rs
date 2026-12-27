//! SeaORM entity for staged folder-tree mutation membership.

use sea_orm::entity::prelude::*;

use crate::types::EntityType;

/// Staged membership of one bounded folder-tree mutation (trash, restore,
/// delete). Rows are written while the task holds its serialization lock and
/// applied in bulk before the task finishes, then cleared with the task.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "folder_tree_operation_members")]
pub struct Model {
    /// Background task this staging batch belongs to; part of the composite
    /// primary key.
    #[sea_orm(primary_key, auto_increment = false)]
    pub task_id: i64,
    /// Entity kind staged for the batch (`file` or `folder`); part of the
    /// composite primary key.
    #[sea_orm(primary_key, auto_increment = false)]
    pub resource_kind: EntityType,
    /// Entity id staged for the batch; unique per `(task_id, resource_kind)`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub resource_id: i64,
}

/// SeaORM relation definitions for this entity: intentionally empty. The FK
/// `task_id` points at Forge's crate-private task entity, so Drive has no
/// relation entry to model.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
