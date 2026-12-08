//! 存储策略服务子模块：`groups`。

use aster_forge_db::transaction;
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use chrono::Utc;
use sea_orm::Set;

use super::placement::{PlacementMatcher, PlacementPayloadEnvelope};
use crate::api::pagination::AdminPolicyGroupSortBy;
use crate::db::repository::policy_placement_repo;
use crate::db::repository::{policy_group_repo, policy_repo, team_repo, user_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::commit_effects::{CommitEffects, StorageTopologyReload};
use aster_drive_model::entities::{
    storage_policy_group, storage_policy_group_rule, storage_policy_group_rule_target,
};
use aster_forge_api::load_offset_page;
use aster_forge_api::{OffsetPage, SortOrder};

use super::models::{
    CreateStoragePolicyGroupInput, PolicyGroupAssignmentMigrationResult, StoragePolicyGroupInfo,
    UpdateStoragePolicyGroupInput,
};
use super::shared::{
    build_group_info, format_group_assignment_blocker, lock_default_group_assignment,
    replace_placement_rules, serialize_admission, validate_placement_rules,
};

/// Reconciles the system default policy group and its default placement rule.
///
/// Runs at startup and after migration. When any default policy exists, this
/// ensures a default group exists, that it carries at least one placement rule
/// targeting the default policy, that it is the only default group, and that
/// previously unassigned users are moved onto it. All steps run in one
/// transaction after serializing on the default-group assignment lock, so
/// concurrent Primaries cannot create competing default groups.
pub async fn ensure_policy_groups_seeded(
    db: &sea_orm::DatabaseConnection,
    config_store: &aster_forge_config::SystemConfigStore,
) -> Result<()> {
    if policy_repo::find_default(db).await?.is_none() {
        return Ok(());
    }

    let txn = transaction::begin(db).await?;
    let result: Result<()> = async {
        // Serialize the complete default-policy/group reconciliation before
        // reading or creating a group. Multiple Primaries run this same startup
        // path, so locking only after group creation would still allow them to
        // create competing default groups.
        let _topology = lock_default_group_assignment(config_store, &txn).await?;
        let default_policy = policy_repo::find_default(&txn).await?.ok_or_else(|| {
            AsterError::internal_error(
                "default storage policy disappeared while reconciling its policy group",
            )
        })?;
        let default_group = match policy_group_repo::find_default_group(&txn).await? {
            Some(group) => {
                let rules = policy_placement_repo::find_all_rules(&txn).await?;
                if !rules.iter().any(|rule| rule.group_id == group.id) {
                    create_default_placement_rule(
                        &txn,
                        group.id,
                        default_policy.id,
                        // Wall clock: informational stamp; no decision reads it.
                        SystemClock.now(),
                    )
                    .await?;
                }
                group
            }
            None => {
                // Wall clock: informational stamp; no decision reads it.
                let now = SystemClock.now();
                let group = policy_group_repo::create_group(
                    &txn,
                    storage_policy_group::ActiveModel {
                        name: Set("Default Policy Group".to_string()),
                        description: Set(
                            "System default storage policy group created automatically".to_string(),
                        ),
                        is_enabled: Set(true),
                        is_default: Set(false),
                        admission_config: Set(serde_json::to_string(
                            &PlacementPayloadEnvelope::new(
                                super::placement::StorageAdmissionConstraints::default(),
                            ),
                        )
                        .map_err(|error| {
                            AsterError::internal_error(format!(
                                "serialize placement admission: {error}"
                            ))
                        })?),
                        upload_execution_preference: Set("automatic".to_string()),
                        routing_revision: Set(1),
                        created_at: Set(now),
                        updated_at: Set(now),
                        ..Default::default()
                    },
                )
                .await?;
                create_default_placement_rule(&txn, group.id, default_policy.id, now).await?;
                group
            }
        };
        policy_group_repo::set_only_default_group(&txn, default_group.id).await?;

        // Wall clock: informational stamp; no decision reads it.
        user_repo::assign_policy_group_to_unassigned(&txn, default_group.id, SystemClock.now())
            .await
            .map_aster_err(AsterError::database_operation)?;

        Ok(())
    }
    .await;

    result?;
    transaction::commit(txn).await.map_err(Into::into)
}

/// Lists storage policy groups with placement rules and targets attached.
pub async fn list_groups_paginated(
    state: &impl SharedRuntimeState,
    limit: u64,
    offset: u64,
    sort_by: AdminPolicyGroupSortBy,
    sort_order: SortOrder,
) -> Result<OffsetPage<StoragePolicyGroupInfo>> {
    let page = load_offset_page(limit, offset, 100, |limit, offset| async move {
        policy_group_repo::find_groups_paginated(
            state.reader_db(),
            limit,
            offset,
            sort_by,
            sort_order,
        )
        .await
    })
    .await?;
    Ok(OffsetPage {
        items: page
            .items
            .iter()
            .map(|group| build_group_info(state, group))
            .collect(),
        total: page.total,
        limit: page.limit,
        offset: page.offset,
    })
}

/// Loads one storage policy group with its placement rules and targets.
pub async fn get_group(state: &impl SharedRuntimeState, id: i64) -> Result<StoragePolicyGroupInfo> {
    let group = policy_group_repo::find_group_by_id(state.reader_db(), id).await?;
    Ok(build_group_info(state, &group))
}

/// Creates a storage policy group with its placement rules in one transaction.
///
/// Validates rules and admission constraints up front and requires the default
/// group, when requested, to be enabled; the default transfer takes the
/// default-group assignment lock inside the transaction. Commits reload the
/// compiled policy snapshot and publish a storage topology reload before the
/// group info is re-read.
pub async fn create_group(
    state: &impl SharedRuntimeState,
    input: CreateStoragePolicyGroupInput,
) -> Result<StoragePolicyGroupInfo> {
    let CreateStoragePolicyGroupInput {
        name,
        description,
        is_enabled,
        is_default,
        admission,
        execution_preference,
        rules,
    } = input;
    if is_default && !is_enabled {
        return Err(AsterError::validation_error(
            "default storage policy group must be enabled",
        ));
    }

    let rules =
        rules.ok_or_else(|| AsterError::validation_error("placement rules are required"))?;
    validate_placement_rules(state.writer_db(), &rules).await?;
    let admission_config = serialize_admission(admission.unwrap_or_default())?;
    let execution_preference = execution_preference
        .unwrap_or_default()
        .as_str()
        .to_string();

    let group = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let now = state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a storage topology transaction"),
            )?;
            let group = policy_group_repo::create_group(
                txn,
                storage_policy_group::ActiveModel {
                    name: Set(name),
                    description: Set(description.unwrap_or_default()),
                    is_enabled: Set(is_enabled),
                    is_default: Set(false),
                    admission_config: Set(admission_config),
                    upload_execution_preference: Set(execution_preference),
                    routing_revision: Set(1),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await?;
            replace_placement_rules(txn, group.id, &rules).await?;
            if is_default {
                let _topology =
                    lock_default_group_assignment(&state.forge_stores().system_config, txn).await?;
                policy_group_repo::set_only_default_group(txn, group.id).await?;
            }
            effects.reload_storage_topology(
                StorageTopologyReload::notify("create", "storage_policy_group", group.id)
                    .reload_policy_snapshot(),
            );
            Ok::<_, AsterError>(group)
        },
    )
    .await?;
    let group = policy_group_repo::find_group_by_id(state.writer_db(), group.id).await?;
    Ok(build_group_info(state, &group))
}

/// Applies a partial update to a storage policy group.
///
/// Enforces the default-group invariants: the default group cannot be
/// disabled or unset while it is the only default group, and disabling a group
/// fails while users or teams are still assigned. Replaced rules are
/// revalidated, and every mutation bumps `routing_revision` so compiled
/// placement snapshot entries refresh after the commit.
pub async fn update_group(
    state: &impl SharedRuntimeState,
    id: i64,
    input: UpdateStoragePolicyGroupInput,
) -> Result<StoragePolicyGroupInfo> {
    let UpdateStoragePolicyGroupInput {
        name,
        description,
        is_enabled,
        is_default,
        admission,
        execution_preference,
        rules,
    } = input;
    let group = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let existing = policy_group_repo::find_group_by_id(txn, id).await?;
            let next_is_enabled = is_enabled.unwrap_or(existing.is_enabled);
            let next_is_default = is_default.unwrap_or(existing.is_default);

            if let Some(false) = is_enabled {
                if next_is_default {
                    return Err(AsterError::validation_error(
                        "cannot disable the default storage policy group; \
                         set another group as default first",
                    ));
                }

                if existing.is_enabled {
                    let user_assignment_count =
                        policy_group_repo::count_user_group_assignments(txn, id).await?;
                    let team_assignment_count = team_repo::count_by_policy_group(txn, id).await?;
                    if let Some(message) = format_group_assignment_blocker(
                        "disable",
                        user_assignment_count,
                        team_assignment_count,
                    ) {
                        return Err(AsterError::validation_error(message));
                    }
                }
            }

            if let Some(true) = is_default
                && !next_is_enabled
            {
                return Err(AsterError::validation_error(
                    "default storage policy group must be enabled",
                ));
            }

            if let Some(false) = is_default
                && existing.is_default
            {
                let all = policy_group_repo::find_all_groups(txn).await?;
                let default_count = all.iter().filter(|group| group.is_default).count();
                if default_count <= 1 {
                    return Err(AsterError::validation_error(
                        "cannot unset the only default storage policy group",
                    ));
                }
            }

            if let Some(ref updated_rules) = rules {
                validate_placement_rules(txn, updated_rules).await?;
            }

            let mut active: storage_policy_group::ActiveModel = existing.into();
            if let Some(value) = name {
                active.name = Set(value);
            }
            if let Some(value) = description {
                active.description = Set(value);
            }
            if let Some(value) = is_enabled {
                active.is_enabled = Set(value);
            }
            if let Some(value) = is_default {
                active.is_default = Set(value);
            }
            if let Some(value) = admission {
                active.admission_config = Set(serialize_admission(value)?);
            }
            if let Some(value) = execution_preference {
                active.upload_execution_preference = Set(value.as_str().to_string());
            }
            active.updated_at = Set(state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a storage topology transaction"),
            )?);
            // Every profile mutation invalidates compiled placement snapshot entries.
            active.routing_revision = Set(active
                .routing_revision
                .take()
                .unwrap_or(1)
                .saturating_add(1));
            let group = policy_group_repo::update_group(txn, active).await?;

            if let Some(updated_rules) = rules {
                replace_placement_rules(txn, group.id, &updated_rules).await?;
            }

            if is_default == Some(true) {
                let _topology =
                    lock_default_group_assignment(&state.forge_stores().system_config, txn).await?;
                policy_group_repo::set_only_default_group(txn, group.id).await?;
            }
            effects.reload_storage_topology(
                StorageTopologyReload::notify("update", "storage_policy_group", group.id)
                    .reload_policy_snapshot(),
            );
            Ok::<_, AsterError>(group)
        },
    )
    .await?;
    let group = policy_group_repo::find_group_by_id(state.writer_db(), group.id).await?;
    Ok(build_group_info(state, &group))
}

/// Deletes a storage policy group after verifying no assignments remain.
///
/// Takes the default-group assignment lock and refuses deletion while users
/// or teams are still assigned to the group. Reloads the compiled policy
/// snapshot and publishes a storage topology reload after the commit.
pub async fn delete_group(state: &impl SharedRuntimeState, id: i64) -> Result<()> {
    let group = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let _topology =
                lock_default_group_assignment(&state.forge_stores().system_config, txn).await?;
            let group = policy_group_repo::find_group_by_id(txn, id).await?;
            tracing::debug!(
                policy_group_id = id,
                policy_group_name = %group.name,
                is_default = group.is_default,
                "deleting storage policy group"
            );

            let user_assignment_count =
                policy_group_repo::count_user_group_assignments(txn, id).await?;
            let team_assignment_count = team_repo::count_by_policy_group(txn, id).await?;
            if let Some(message) = format_group_assignment_blocker(
                "delete",
                user_assignment_count,
                team_assignment_count,
            ) {
                return Err(AsterError::validation_error(message));
            }

            policy_group_repo::delete_group(txn, id).await?;
            effects.reload_storage_topology(
                StorageTopologyReload::notify("delete", "storage_policy_group", id)
                    .reload_policy_snapshot(),
            );
            Ok::<_, AsterError>(group)
        },
    )
    .await?;
    tracing::info!(
        policy_group_id = id,
        policy_group_name = %group.name,
        "deleted storage policy group"
    );
    Ok(())
}

/// Moves user and team assignments from one policy group to another.
///
/// The target must be enabled and own at least one placement rule; the source
/// must differ from the target. Returns the moved assignment counts without
/// reloading the policy snapshot when nothing was assigned.
pub async fn migrate_group_assignments(
    state: &impl SharedRuntimeState,
    source_group_id: i64,
    target_group_id: i64,
) -> Result<PolicyGroupAssignmentMigrationResult> {
    if source_group_id == target_group_id {
        return Err(AsterError::validation_error(
            "source and target storage policy groups must be different",
        ));
    }

    policy_group_repo::find_group_by_id(state.writer_db(), source_group_id).await?;
    let target_group =
        policy_group_repo::find_group_by_id(state.writer_db(), target_group_id).await?;
    if !target_group.is_enabled {
        return Err(AsterError::validation_error(
            "cannot migrate assignments to a disabled storage policy group",
        ));
    }
    if !policy_placement_repo::find_all_rules(state.writer_db())
        .await?
        .iter()
        .any(|rule| rule.group_id == target_group_id)
    {
        return Err(AsterError::validation_error(
            "cannot migrate assignments to a storage policy group without policies",
        ));
    }

    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a storage topology transaction",
            ))?;
    let (affected_users, affected_teams) = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let affected_users = user_repo::migrate_policy_group_assignments(
                txn,
                source_group_id,
                target_group_id,
                now,
            )
            .await
            .map_aster_err(AsterError::database_operation)?;
            let affected_teams = team_repo::migrate_policy_group_assignments(
                txn,
                source_group_id,
                target_group_id,
                now,
            )
            .await
            .map_aster_err(AsterError::database_operation)?;
            if affected_users > 0 || affected_teams > 0 {
                effects.reload_storage_topology(
                    StorageTopologyReload::notify(
                        "migrate_assignments",
                        "storage_policy_group",
                        source_group_id,
                    )
                    .reload_policy_snapshot(),
                );
            }
            Ok::<_, AsterError>((affected_users, affected_teams))
        },
    )
    .await?;
    let migrated_assignments = affected_users.checked_add(affected_teams).ok_or_else(|| {
        AsterError::internal_error("policy group migration assignment count overflow")
    })?;
    if migrated_assignments == 0 {
        return Ok(PolicyGroupAssignmentMigrationResult {
            source_group_id,
            target_group_id,
            affected_users: 0,
            affected_teams: 0,
            migrated_assignments: 0,
        });
    }
    Ok(PolicyGroupAssignmentMigrationResult {
        source_group_id,
        target_group_id,
        affected_users,
        affected_teams,
        migrated_assignments,
    })
}

/// Creates the catch-all first-available placement rule targeting the default policy.
async fn create_default_placement_rule<C: sea_orm::ConnectionTrait>(
    db: &C,
    group_id: i64,
    policy_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let rule = policy_placement_repo::create_rule(
        db,
        storage_policy_group_rule::ActiveModel {
            group_id: Set(group_id),
            name: Set("Default placement rule".to_string()),
            description: Set("Automatic default target".to_string()),
            priority: Set(1),
            is_enabled: Set(true),
            matcher: Set(serde_json::to_string(&PlacementPayloadEnvelope::new(
                PlacementMatcher::default(),
            ))
            .map_err(|error| {
                AsterError::internal_error(format!("serialize placement matcher: {error}"))
            })?),
            selection_mode: Set("first_available".to_string()),
            unavailable_behavior: Set("reject".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await?;
    policy_placement_repo::create_target(
        db,
        storage_policy_group_rule_target::ActiveModel {
            rule_id: Set(rule.id),
            policy_id: Set(policy_id),
            weight: Set(100),
            accepting_new_writes: Set(true),
            stable_order: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}
