//! Drive's side table for task ownership: who asked for a queued task and under
//! which workspace or share it runs. Forge owns the queue row itself; the two
//! are written in the same product transaction and deleted together by the
//! foreign key's cascade.

use std::collections::HashMap;

use aster_drive_model::entities::background_task_owner;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set,
    sea_query::OnConflict,
};

use crate::errors::{AsterError, Result};
use crate::services::workspace::storage::WorkspaceStorageScope;

/// Ownership columns of one task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TaskOwner {
    /// Account that requested the task.
    pub(crate) creator_user_id: Option<i64>,
    /// Team workspace the task operates on.
    pub(crate) team_id: Option<i64>,
    /// Share the task operates on.
    pub(crate) share_id: Option<i64>,
}

impl TaskOwner {
    /// The owner a workspace-scoped request records.
    pub(crate) fn from_scope(scope: WorkspaceStorageScope) -> Self {
        Self {
            creator_user_id: Some(scope.actor_user_id()),
            team_id: scope.team_id(),
            share_id: None,
        }
    }

    /// The Forge `subject` for this owner: `team:<id>` wins over `user:<id>`.
    pub(crate) fn subject(self) -> Option<String> {
        if let Some(team_id) = self.team_id {
            return Some(format!("team:{team_id}"));
        }
        self.creator_user_id.map(|user_id| format!("user:{user_id}"))
    }
}

/// Writes the owner row of a newly queued task in the caller's transaction.
pub(crate) async fn insert_on(
    db: &impl ConnectionTrait,
    task_id: i64,
    owner: TaskOwner,
) -> Result<()> {
    background_task_owner::ActiveModel {
        task_id: Set(task_id),
        creator_user_id: Set(owner.creator_user_id),
        team_id: Set(owner.team_id),
        share_id: Set(owner.share_id),
    }
    .insert(db)
    .await?;
    Ok(())
}

/// Writes the owner row of `task_id` unless one already exists; used after
/// Forge's `TaskQueue::ensure`, which commits its own transaction.
pub(crate) async fn ensure_on(
    db: &impl ConnectionTrait,
    task_id: i64,
    owner: TaskOwner,
) -> Result<()> {
    background_task_owner::Entity::insert(background_task_owner::ActiveModel {
        task_id: Set(task_id),
        creator_user_id: Set(owner.creator_user_id),
        team_id: Set(owner.team_id),
        share_id: Set(owner.share_id),
    })
    .on_conflict(
        OnConflict::column(background_task_owner::Column::TaskId)
            .do_nothing()
            .to_owned(),
    )
    .exec(db)
    .await?;
    Ok(())
}

/// The owner row of `task_id`, when one exists.
pub(crate) async fn find(
    db: &impl ConnectionTrait,
    task_id: i64,
) -> Result<Option<TaskOwner>> {
    Ok(
        background_task_owner::Entity::find_by_id(task_id)
            .one(db)
            .await?
            .map(|model| TaskOwner {
                creator_user_id: model.creator_user_id,
                team_id: model.team_id,
                share_id: model.share_id,
            }),
    )
}

/// The owner rows of `task_ids`, keyed by task id.
pub(crate) async fn find_many(
    db: &impl ConnectionTrait,
    task_ids: &[i64],
) -> Result<HashMap<i64, TaskOwner>> {
    if task_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut owners = HashMap::with_capacity(task_ids.len());
    for chunk in task_ids.chunks(400) {
        let rows = background_task_owner::Entity::find()
            .filter(background_task_owner::Column::TaskId.is_in(chunk.iter().copied()))
            .all(db)
            .await?;
        for model in rows {
            owners.insert(
                model.task_id,
                TaskOwner {
                    creator_user_id: model.creator_user_id,
                    team_id: model.team_id,
                    share_id: model.share_id,
                },
            );
        }
    }
    Ok(owners)
}

/// The workspace scope a task runs in: team tasks keep their team, personal
/// tasks their creator.
pub(crate) fn scope_of(task_id: i64, owner: Option<TaskOwner>) -> Result<WorkspaceStorageScope> {
    let owner = owner.ok_or_else(|| {
        AsterError::internal_error(format!("task #{task_id} is missing its owner row"))
    })?;
    let actor_user_id = owner.creator_user_id.ok_or_else(|| {
        AsterError::internal_error(format!("task #{task_id} is missing creator_user_id"))
    })?;
    Ok(match owner.team_id {
        Some(team_id) => WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        },
        None => WorkspaceStorageScope::Personal {
            user_id: actor_user_id,
        },
    })
}
