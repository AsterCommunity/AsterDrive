//! 存储策略服务聚合入口。

mod groups;
mod models;
pub mod placement;
mod policies;
mod promotion;
mod shared;

use crate::errors::Result;
use crate::runtime::{RemoteProtocolRuntimeState, SharedRuntimeState, TaskRuntimeState};
use crate::services::ops::audit::{self, AuditContext};

pub use crate::storage::{
    ExecuteDraftStorageConnectorActionInput, ExecuteSavedStorageConnectorActionInput,
    StoragePolicyConnectionInput, TestDraftStorageConnectorConnectionInput,
};
pub use aster_drive_storage::{
    StorageConnectorActionDescriptor, StorageConnectorActionEndpoint, StorageConnectorActionId,
    StorageConnectorActionKind, StorageConnectorCapabilities, StorageConnectorCredentialMode,
    StorageConnectorFieldDescriptor, StorageConnectorFieldKind, StorageConnectorFieldScope,
    StorageConnectorObjectNamingMode, StorageConnectorUploadWorkflows,
};
pub use groups::{
    create_group, delete_group, ensure_policy_groups_seeded, get_group, list_groups_paginated,
    migrate_group_assignments, update_group,
};
pub use models::{
    CreateStoragePolicyGroupInput, CreateStoragePolicyInput, PolicyGroupAssignmentMigrationResult,
    PromoteStoragePolicyConnectorInput, StoragePlacementRuleInput, StoragePlacementTargetInput,
    StoragePolicy, StoragePolicyActionResult, StoragePolicyCapacityInfo, StoragePolicyDiagnostic,
    StoragePolicyGroupInfo, StoragePolicySummaryInfo, UpdateStoragePolicyGroupInput,
    UpdateStoragePolicyInput,
};
pub use placement::{
    PlacementRuleEvaluation, StoragePlacementClassification, StoragePlacementSimulationInput,
    StoragePlacementSimulationResult, StorageRoutingDecision,
};
pub(crate) use policies::capacity_info_or_status;
pub use policies::{
    capacity_info, create, delete, execute_draft_action, execute_saved_action, get, list_paginated,
    test_connection, test_connection_params, test_default_connection, update,
};

fn policy_audit_details(policy: &StoragePolicy) -> Option<serde_json::Value> {
    audit::details(audit::StoragePolicyAuditDetails {
        connector_id: policy.connector_id.as_str(),
        max_file_size: policy.max_file_size,
        chunk_size: policy.chunk_size,
        is_default: policy.is_default,
    })
}

fn policy_action_audit_details(
    action_id: &StorageConnectorActionId,
    connector_id: &str,
    used_draft_values: bool,
    mutates_remote_state: bool,
    diagnostic: Option<&StoragePolicyDiagnostic>,
) -> Option<serde_json::Value> {
    audit::details(audit::StoragePolicyActionAuditDetails {
        action: action_id.as_str(),
        connector_id,
        used_draft_values,
        mutates_remote_state,
        diagnostic_kind: diagnostic.map(|diagnostic| diagnostic.kind.as_str()),
        diagnostic_api_code: diagnostic.map(|diagnostic| diagnostic.api_code.as_str()),
        diagnostic_retryable: diagnostic.map(|diagnostic| diagnostic.retryable),
    })
}

fn connector_action_mutates_remote_state(
    state: &impl crate::runtime::StorageConnectorRuntimeState,
    connector_id: &aster_drive_storage::ConnectorId,
    action_id: &StorageConnectorActionId,
) -> bool {
    match state
        .driver_registry()
        .connectors()
        .action_descriptor(connector_id, action_id)
    {
        Ok(Some(descriptor)) => descriptor.mutates_remote_state,
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(
                connector_id = connector_id.as_str(),
                action = action_id.as_str(),
                %error,
                "failed to resolve storage connector action metadata for audit"
            );
            false
        }
    }
}

/// Creates a storage policy and records the admin create audit entry.
pub async fn create_with_audit(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    input: CreateStoragePolicyInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicy> {
    let policy = create(state, input).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminCreatePolicy,
        crate::services::ops::audit::AuditEntityType::StoragePolicy,
        Some(policy.id),
        Some(&policy.name),
        || policy_audit_details(&policy),
    )
    .await;
    Ok(policy)
}

/// Updates a storage policy and records the admin update audit entry.
pub async fn update_with_audit(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    id: i64,
    input: UpdateStoragePolicyInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicy> {
    let policy = update(state, id, input).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminUpdatePolicy,
        crate::services::ops::audit::AuditEntityType::StoragePolicy,
        Some(policy.id),
        Some(&policy.name),
        || policy_audit_details(&policy),
    )
    .await;
    Ok(policy)
}

/// Promotes a policy onto a different connector via a declared promotion and
/// records the promotion audit trail inside the promotion execution.
pub async fn promote_connector_with_audit(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    id: i64,
    input: PromoteStoragePolicyConnectorInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicy> {
    promotion::execute_connector_promotion(state, id, input, audit_ctx).await
}

/// Deletes a storage policy and records the admin delete audit entry.
pub async fn delete_with_audit(
    state: &(impl TaskRuntimeState + Sync),
    id: i64,
    force: bool,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let policy = get(state, id).await?;
    delete(state, id, force).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminDeletePolicy,
        crate::services::ops::audit::AuditEntityType::StoragePolicy,
        Some(policy.id),
        Some(&policy.name),
        || policy_audit_details(&policy),
    )
    .await;
    Ok(())
}

/// Runs a connector action against a saved policy and records the action audit
/// entry. The original error is still returned to the caller, but its
/// sanitized diagnostic feeds the audit details.
pub async fn execute_saved_action_with_audit(
    state: &(impl SharedRuntimeState + Sync),
    id: i64,
    input: ExecuteSavedStorageConnectorActionInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicyActionResult> {
    let policy = get(state, id).await?;
    let action_id = input.action_id.clone();
    let connector_id =
        aster_drive_storage::ConnectorId::parse(&policy.connector_id).map_err(|error| {
            crate::errors::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Misconfigured,
                format!(
                    "storage policy {} has invalid connector id '{}': {error}",
                    policy.id, policy.connector_id
                ),
            )
        })?;
    let mutates_remote_state =
        connector_action_mutates_remote_state(state, &connector_id, &action_id);
    let result = execute_saved_action(state, id, input).await;
    let error_diagnostic;
    let diagnostic = match &result {
        Ok(result) => result.diagnostic.as_ref(),
        Err(error) => {
            error_diagnostic = StoragePolicyDiagnostic::from_error(error);
            error_diagnostic.as_ref()
        }
    };
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminTriggerStorageAction,
        crate::services::ops::audit::AuditEntityType::StoragePolicy,
        Some(policy.id),
        Some(&policy.name),
        || {
            policy_action_audit_details(
                &action_id,
                &policy.connector_id,
                false,
                mutates_remote_state,
                diagnostic,
            )
        },
    )
    .await;
    result
}

/// Runs a connector action with draft connection values and records the action
/// audit entry. The original error is still returned to the caller, but its
/// sanitized diagnostic feeds the audit details.
pub async fn execute_draft_action_with_audit(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    input: ExecuteDraftStorageConnectorActionInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicyActionResult> {
    let action_id = input.action_id.clone();
    let connector_id = input
        .connection
        .storage
        .connector_config
        .connector_id
        .clone();
    let mutates_remote_state =
        connector_action_mutates_remote_state(state, &connector_id, &action_id);
    let result = execute_draft_action(state, input).await;
    let error_diagnostic;
    let diagnostic = match &result {
        Ok(result) => result.diagnostic.as_ref(),
        Err(error) => {
            error_diagnostic = StoragePolicyDiagnostic::from_error(error);
            error_diagnostic.as_ref()
        }
    };
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminTriggerStorageAction,
        crate::services::ops::audit::AuditEntityType::StoragePolicy,
        None,
        None,
        || {
            policy_action_audit_details(
                &action_id,
                connector_id.as_str(),
                true,
                mutates_remote_state,
                diagnostic,
            )
        },
    )
    .await;
    result
}

/// Creates a policy group and records the admin create audit entry.
pub async fn create_group_with_audit(
    state: &impl SharedRuntimeState,
    input: CreateStoragePolicyGroupInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicyGroupInfo> {
    let group = create_group(state, input).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminCreatePolicyGroup,
        crate::services::ops::audit::AuditEntityType::PolicyGroup,
        Some(group.id),
        Some(&group.name),
        || {
            audit::details(audit::PolicyGroupAuditDetails {
                is_default: group.is_default,
                is_enabled: group.is_enabled,
                rule_count: group.rules.len(),
                target_count: group.rules.iter().map(|rule| rule.targets.len()).sum(),
                routing_revision: group.routing_revision,
            })
        },
    )
    .await;
    Ok(group)
}

/// Updates a policy group and records the admin update audit entry.
pub async fn update_group_with_audit(
    state: &impl SharedRuntimeState,
    id: i64,
    input: UpdateStoragePolicyGroupInput,
    audit_ctx: &AuditContext,
) -> Result<StoragePolicyGroupInfo> {
    let group = update_group(state, id, input).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminUpdatePolicyGroup,
        crate::services::ops::audit::AuditEntityType::PolicyGroup,
        Some(group.id),
        Some(&group.name),
        || {
            audit::details(audit::PolicyGroupAuditDetails {
                is_default: group.is_default,
                is_enabled: group.is_enabled,
                rule_count: group.rules.len(),
                target_count: group.rules.iter().map(|rule| rule.targets.len()).sum(),
                routing_revision: group.routing_revision,
            })
        },
    )
    .await;
    Ok(group)
}

/// Deletes a policy group and records the admin delete audit entry.
pub async fn delete_group_with_audit(
    state: &impl SharedRuntimeState,
    id: i64,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let group = get_group(state, id).await?;
    delete_group(state, id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminDeletePolicyGroup,
        crate::services::ops::audit::AuditEntityType::PolicyGroup,
        Some(group.id),
        Some(&group.name),
        || {
            audit::details(audit::PolicyGroupAuditDetails {
                is_default: group.is_default,
                is_enabled: group.is_enabled,
                rule_count: group.rules.len(),
                target_count: group.rules.iter().map(|rule| rule.targets.len()).sum(),
                routing_revision: group.routing_revision,
            })
        },
    )
    .await;
    Ok(())
}

/// Migrates policy group assignments and records the admin migration audit
/// entry with both source and target group details.
pub async fn migrate_group_assignments_with_audit(
    state: &impl SharedRuntimeState,
    source_group_id: i64,
    target_group_id: i64,
    audit_ctx: &AuditContext,
) -> Result<PolicyGroupAssignmentMigrationResult> {
    let source_group = get_group(state, source_group_id).await?;
    let target_group = get_group(state, target_group_id).await?;
    let result = migrate_group_assignments(state, source_group_id, target_group_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminMigratePolicyGroupUsers,
        crate::services::ops::audit::AuditEntityType::PolicyGroup,
        Some(source_group.id),
        Some(&source_group.name),
        || {
            audit::details(audit::PolicyGroupMigrationDetails {
                source_group_id: source_group.id,
                source_group_name: &source_group.name,
                target_group_id: target_group.id,
                target_group_name: &target_group.name,
                affected_users: result.affected_users,
                affected_teams: result.affected_teams,
                migrated_assignments: result.migrated_assignments,
            })
        },
    )
    .await;
    Ok(result)
}
