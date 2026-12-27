//! Rendering stored Forge task views as Drive's task API entries.

use std::collections::HashMap;

use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_tasks::{TaskEntry as ForgeTaskEntry, TaskFailureRetry, TaskSetAside, TaskView};
use aster_forge_utils::numbers::i64_to_i32;

use super::kinds::{self, DecodedTask};
use super::owner::{self, TaskOwner};
use super::presentation;
use super::types::{TaskEntry, TaskInfo, status_from_forge};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::user::{account, profile::AvatarAudience};

/// Converts one Forge list page's entries into Drive's task entries, decoding
/// each task's kind and joining its owner and creator summary.
pub(crate) async fn hydrate_page(
    state: &impl SharedRuntimeState,
    entries: Vec<ForgeTaskEntry>,
) -> Result<Vec<TaskEntry>> {
    #[expect(
        clippy::large_enum_variant,
        reason = "one page keeps each parsed task view and its decoded kind together until hydration; boxing would add an allocation per task row"
    )]
    enum Prepared {
        Task {
            view: TaskView,
            decoded: DecodedTask,
        },
        Undecodable(i64),
    }

    let mut prepared = Vec::with_capacity(entries.len());
    let mut task_ids = Vec::new();
    for entry in entries {
        match entry {
            ForgeTaskEntry::Task(view) => match kinds::decode(&view) {
                Some(decoded) => {
                    task_ids.push(view.id());
                    prepared.push(Prepared::Task { view, decoded });
                }
                None => prepared.push(Prepared::Undecodable(view.id())),
            },
            ForgeTaskEntry::Undecodable(id) => prepared.push(Prepared::Undecodable(id)),
        }
    }
    let owners = owner::find_many(state.writer_db(), &task_ids).await?;
    let creator_ids = owners
        .values()
        .filter_map(|owner| owner.creator_user_id)
        .collect::<Vec<_>>();
    let creators = if creator_ids.is_empty() {
        HashMap::new()
    } else {
        account::user_summaries_by_ids(state, &creator_ids, AvatarAudience::AdminUser).await?
    };
    prepared
        .into_iter()
        .map(|entry| match entry {
            Prepared::Task { view, decoded } => {
                let owner = owners.get(&view.id()).copied().unwrap_or_default();
                let creator = owner
                    .creator_user_id
                    .and_then(|user_id| creators.get(&user_id).cloned());
                Ok(TaskEntry::Task(build_info(view, decoded, owner, creator)?))
            }
            Prepared::Undecodable(id) => Ok(TaskEntry::Undecodable { id }),
        })
        .collect()
}

/// Converts one stored task into its API entry, joining its owner and creator.
pub(super) async fn one_entry(
    state: &impl SharedRuntimeState,
    view: &TaskView,
) -> Result<TaskEntry> {
    let Some(decoded) = kinds::decode(view) else {
        return Ok(TaskEntry::Undecodable { id: view.id() });
    };
    let owner = match owner::find(state.writer_db(), view.id()).await? {
        Some(owner) => owner,
        None => super::enqueue::owner_from_subject(view.subject()).unwrap_or_default(),
    };
    let creator = match owner.creator_user_id {
        Some(user_id) => {
            account::user_summary_by_id(state, user_id, AvatarAudience::AdminUser).await?
        }
        None => None,
    };
    Ok(TaskEntry::Task(build_info(
        view.clone(),
        decoded,
        owner,
        creator,
    )?))
}

fn build_info(
    view: TaskView,
    decoded: DecodedTask,
    owner: TaskOwner,
    creator: Option<account::UserSummary>,
) -> Result<TaskInfo> {
    let lifecycle = view.lifecycle();
    let status = status_from_forge(lifecycle.phase.status());
    let (progress_current, progress_total) = view.progress();
    let steps = view.steps()?;
    Ok(TaskInfo {
        id: view.id(),
        kind: decoded.kind,
        status,
        display_name: view.display_name().to_owned(),
        creator,
        team_id: owner.team_id,
        share_id: owner.share_id,
        progress_current,
        progress_total,
        progress_percent: progress_percent(status, progress_current, progress_total)?,
        status_text: view.status_text().map(str::to_owned),
        presentation: presentation::build_task_presentation(
            &decoded.payload,
            decoded.result.as_ref(),
            status,
            decoded.presentation_context,
        ),
        attempt_count: i32::try_from(lifecycle.attempts).unwrap_or(i32::MAX),
        max_attempts: decoded.max_attempts,
        last_error: view.error().map(|(_, message)| message.to_owned()),
        payload: decoded.payload,
        result: decoded.result,
        steps,
        can_retry: view.failure_retry() == Some(TaskFailureRetry::Manual)
            || lifecycle.set_aside == TaskSetAside::ForFinish,
        can_cancel: matches!(
            status,
            BackgroundTaskStatus::Pending
                | BackgroundTaskStatus::Retry
                | BackgroundTaskStatus::Processing
        ) && decoded.kind != BackgroundTaskKind::SystemRuntime,
        lease_expires_at: lifecycle.phase.lease_expires_at(),
        started_at: view.started_at(),
        finished_at: lifecycle.phase.finished_at(),
        created_at: view.created_at(),
        updated_at: view.updated_at(),
    })
}

fn progress_percent(status: BackgroundTaskStatus, current: i64, total: i64) -> Result<i32> {
    if total <= 0 {
        return Ok(if status == BackgroundTaskStatus::Succeeded {
            100
        } else {
            0
        });
    }
    let percent = current.saturating_mul(100).checked_div(total).unwrap_or(0);
    Ok(i64_to_i32(percent.clamp(0, 100), "task progress percent")?)
}
