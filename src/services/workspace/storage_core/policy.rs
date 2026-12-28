use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, folder_repo, team_repo, user_repo};
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::storage_policy::policy::placement::{
    FolderPlacementOverride, StoragePlacementContext, StorageRoutingDecision,
};
use crate::services::workspace::scope::{WorkspaceStorageScope, verify_folder_access};
use aster_drive_model::entities::folder;
use sea_orm::ConnectionTrait;

pub(crate) async fn load_storage_limits(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
) -> Result<(i64, i64)> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            let user =
                user_repo::find_by_id(state.writer_db(), state.account_store(), user_id).await?;
            Ok((user.storage_used, user.storage_quota))
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            let team = team_repo::find_active_by_id(state.writer_db(), team_id).await?;
            Ok((team.storage_used, team.storage_quota))
        }
    }
}

pub(crate) fn local_content_dedup_enabled(
    registry: &crate::storage::connectors::StorageConnectorRegistry,
    policy: &aster_drive_model::entities::storage_policy::Model,
) -> Result<bool> {
    Ok(
        crate::storage::connectors::resolve_local_filesystem_projection(registry, policy)?
            .is_some_and(|projection| projection.content_dedup),
    )
}

/// Policy hint captured from a folder after the caller has already verified that the folder is
/// accessible within the target workspace scope.
///
/// This is not an access token and does not perform validation by itself. Only construct it from
/// folders returned by `verify_folder_access` or from child folders created/loaded while walking an
/// already verified upload path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VerifiedFolderPolicyHint {
    policy_id: Option<i64>,
}

pub(crate) struct BlobPolicyRequest<'a> {
    pub scope: WorkspaceStorageScope,
    pub folder_id: Option<i64>,
    pub folder_hint: Option<VerifiedFolderPolicyHint>,
    pub filename: &'a str,
    pub file_size: i64,
    pub mime_type: &'a str,
    pub existing_file_id: Option<i64>,
}

pub(crate) struct BlobPolicyResolution {
    pub policy: aster_drive_model::entities::storage_policy::Model,
    pub routing_decision: Option<StorageRoutingDecision>,
}

/// Receive ceiling for a stream whose final size is not yet known. Existing files retain
/// their blob policy; new files retain final-size routing rather than selecting a size-zero policy.
pub(crate) async fn resolve_blob_write_size_limit(
    state: &PrimaryAppState,
    request: BlobPolicyRequest<'_>,
) -> Result<i64> {
    if request.existing_file_id.is_some() {
        let group_limit = ensure_blob_write_admission(state.policy_snapshot(), &request)?;
        let policy = resolve_blob_policy_for_write(state, request).await?.policy;
        let policy_limit = if policy.max_file_size > 0 {
            policy.max_file_size
        } else {
            i64::MAX
        };
        return Ok(group_limit.min(policy_limit));
    }
    let folder = match (request.folder_hint, request.folder_id) {
        (Some(hint), _) => Some(hint),
        (None, Some(id)) => {
            let folder = verify_folder_access(state, request.scope, id).await?;
            Some(
                resolve_verified_folder_policy_hint_on(state.writer_db(), request.scope, folder)
                    .await?,
            )
        }
        (None, None) => None,
    };
    let profile_id = placement_profile_id(state.policy_snapshot(), request.scope)?;
    let profile = state
        .policy_snapshot()
        .get_placement_profile(profile_id)
        .ok_or_else(|| {
            AsterError::storage_policy_not_found(format!("placement profile #{profile_id}"))
        })?;
    let context =
        StoragePlacementContext::from_filename(profile_id, request.filename, 0, request.mime_type);
    let folder_override = folder_placement_override(state, folder)?;
    crate::services::storage_policy::policy::placement::maximum_admitted_file_size(
        &profile,
        &context,
        folder_override.as_ref(),
    )
    .map_err(|rejection| {
        AsterError::validation_error(format!("{}: {profile_id}", rejection.code()))
    })
}

/// Snapshot-only admission; no per-file SQL or target selection is needed.
pub(crate) fn ensure_blob_write_admission(
    snapshot: &crate::storage::PolicySnapshot,
    request: &BlobPolicyRequest<'_>,
) -> Result<i64> {
    let profile_id = placement_profile_id(snapshot, request.scope)?;
    let profile = snapshot.get_placement_profile(profile_id).ok_or_else(|| {
        AsterError::storage_policy_not_found(format!("placement profile #{profile_id}"))
    })?;
    let context = StoragePlacementContext::from_filename(
        profile_id,
        request.filename,
        request.file_size,
        request.mime_type,
    );
    crate::services::storage_policy::policy::placement::admit_upload(&profile, &context)
        .map_err(|rejection| match rejection {
            crate::services::storage_policy::policy::placement::PlacementRejection::AdmissionFileTooLarge => {
                AsterError::file_too_large(format!("file size {} exceeds profile limit {}", request.file_size, profile.admission.max_file_size))
            }
            crate::services::storage_policy::policy::placement::PlacementRejection::ProfileDisabled | crate::services::storage_policy::policy::placement::PlacementRejection::AdmissionExtensionDenied | crate::services::storage_policy::policy::placement::PlacementRejection::AdmissionCategoryDenied | crate::services::storage_policy::policy::placement::PlacementRejection::AdmissionExtensionlessDenied | crate::services::storage_policy::policy::placement::PlacementRejection::NoMatchingRule | crate::services::storage_policy::policy::placement::PlacementRejection::NoEligibleTarget | crate::services::storage_policy::policy::placement::PlacementRejection::FolderPolicyUnavailable | crate::services::storage_policy::policy::placement::PlacementRejection::FolderPolicyFileTooLarge => AsterError::validation_error(format!("{}: {profile_id}", rejection.code())),
        })?;
    Ok(match profile.admission.max_file_size {
        1.. => profile.admission.max_file_size,
        _ => i64::MAX,
    })
}

/// Resolve a write policy from the existing blob or the current routing snapshot.
pub(crate) async fn resolve_blob_policy_for_write(
    state: &PrimaryAppState,
    request: BlobPolicyRequest<'_>,
) -> Result<BlobPolicyResolution> {
    resolve_blob_policy_for_write_internal(state, request, &[], true).await
}

/// Resolve placement with dynamic target exclusions without emitting a premature routing observation.
pub(crate) async fn resolve_blob_policy_for_write_with_exclusions(
    state: &PrimaryAppState,
    request: BlobPolicyRequest<'_>,
    dynamic_exclusions: &[(
        i64,
        crate::services::storage_policy::policy::placement::TargetExclusionReason,
    )],
) -> Result<BlobPolicyResolution> {
    resolve_blob_policy_for_write_internal(state, request, dynamic_exclusions, false).await
}

/// Resolve authorized write placement while preserving existing-blob policy identity.
async fn resolve_blob_policy_for_write_internal(
    state: &PrimaryAppState,
    request: BlobPolicyRequest<'_>,
    dynamic_exclusions: &[(
        i64,
        crate::services::storage_policy::policy::placement::TargetExclusionReason,
    )],
    record_routing: bool,
) -> Result<BlobPolicyResolution> {
    if let Some(existing_file_id) = request.existing_file_id {
        ensure_blob_write_admission(state.policy_snapshot(), &request)?;
        let file = crate::services::workspace::scope::verify_file_access(
            state,
            request.scope,
            existing_file_id,
        )
        .await?;
        let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id).await?;
        let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
        return Ok(BlobPolicyResolution {
            policy,
            routing_decision: None,
        });
    }

    let folder_hint = match (request.folder_hint, request.folder_id) {
        (Some(hint), _) => Some(hint),
        (None, Some(folder_id)) => {
            let folder = verify_folder_access(state, request.scope, folder_id).await?;
            Some(resolve_verified_folder_policy_hint(state, request.scope, folder).await?)
        }
        (None, None) => None,
    };
    let (policy, routing_decision) = resolve_new_blob_policy_from_snapshot(
        state,
        &request,
        folder_hint,
        dynamic_exclusions,
        record_routing,
    )?;
    Ok(BlobPolicyResolution {
        policy,
        routing_decision: Some(routing_decision),
    })
}

impl VerifiedFolderPolicyHint {
    pub(crate) fn policy_id(&self) -> Option<i64> {
        self.policy_id
    }

    pub(crate) fn merge_child(self, child: &folder::Model) -> Self {
        Self {
            policy_id: child.policy_id.or(self.policy_id),
        }
    }
}

impl From<&folder::Model> for VerifiedFolderPolicyHint {
    fn from(folder: &folder::Model) -> Self {
        Self {
            policy_id: folder.policy_id,
        }
    }
}

impl From<folder::Model> for VerifiedFolderPolicyHint {
    fn from(folder: folder::Model) -> Self {
        Self {
            policy_id: folder.policy_id,
        }
    }
}

/// Resolve a new blob placement entirely from the in-memory policy snapshot.
///
/// Database access remains at the surrounding upload boundary for permissions,
/// quota and session persistence. Profile/rule/target matching itself is kept
/// off the upload hot path database lookup.
fn resolve_new_blob_policy_from_snapshot(
    state: &impl SharedRuntimeState,
    request: &BlobPolicyRequest<'_>,
    folder: Option<VerifiedFolderPolicyHint>,
    dynamic_exclusions: &[(
        i64,
        crate::services::storage_policy::policy::placement::TargetExclusionReason,
    )],
    record_routing: bool,
) -> Result<(
    aster_drive_model::entities::storage_policy::Model,
    StorageRoutingDecision,
)> {
    let profile_id = placement_profile_id(state.policy_snapshot(), request.scope)?;
    let context = StoragePlacementContext::from_filename(
        profile_id,
        request.filename,
        request.file_size,
        request.mime_type,
    );
    let folder_override = folder_placement_override(state, folder)?;
    if let Some(folder) = folder_override.as_ref()
        && folder.policy_max_file_size > 0
        && request.file_size > folder.policy_max_file_size
    {
        return Err(AsterError::file_too_large(format!(
            "file size {} exceeds limit {}",
            request.file_size, folder.policy_max_file_size
        )));
    }
    let decision = match state.policy_snapshot().resolve_placement_with_exclusions(
        profile_id,
        &context,
        folder_override.as_ref(),
        dynamic_exclusions,
    ) {
        Ok(decision) => decision,
        Err(error) => {
            if record_routing {
                state.metrics().record_storage_routing("none", error.code());
                state.metrics().record_storage_routing_detail(
                    &profile_id.to_string(),
                    "none",
                    "none",
                    "none",
                    error.code(),
                );
            }
            return Err(error);
        }
    };
    if record_routing {
        record_storage_routing_decision(state, &decision);
    }
    let policy = state
        .policy_snapshot()
        .get_policy_or_err(decision.policy_id)?;
    Ok((policy, decision))
}

/// Read a user/team assignment solely from the routing snapshot and fail explicitly when missing.
fn placement_profile_id(
    snapshot: &crate::storage::PolicySnapshot,
    scope: WorkspaceStorageScope,
) -> Result<i64> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            snapshot.require_user_policy_group_id(user_id)
        }
        WorkspaceStorageScope::Team { team_id, .. } => snapshot
            .resolve_team_policy_group_id(team_id)
            .ok_or_else(|| {
                AsterError::storage_policy_not_found(format!(
                    "no storage placement profile in snapshot for team #{team_id}"
                ))
            }),
    }
}

fn folder_placement_override(
    state: &impl SharedRuntimeState,
    folder: Option<VerifiedFolderPolicyHint>,
) -> Result<Option<FolderPlacementOverride>> {
    folder
        .and_then(|hint| hint.policy_id())
        .map(|policy_id| -> Result<FolderPlacementOverride> {
            let policy = state.policy_snapshot().get_policy_or_err(policy_id)?;
            Ok(FolderPlacementOverride {
                policy_id,
                policy_max_file_size: policy.max_file_size,
                is_available: state
                    .policy_snapshot()
                    .is_policy_available_for_outbound(&policy),
            })
        })
        .transpose()
}

pub(crate) fn record_storage_routing_decision(
    state: &impl SharedRuntimeState,
    decision: &StorageRoutingDecision,
) {
    let outcome = if decision.folder_override {
        "folder_override"
    } else if decision.excluded_targets.is_empty() {
        "selected"
    } else {
        "target_fallback"
    };
    state
        .metrics()
        .record_storage_routing(decision.selection_mode.as_str(), outcome);
    let rule_id = decision
        .rule_id
        .map_or_else(|| "none".to_string(), |id| id.to_string());
    state.metrics().record_storage_routing_detail(
        &decision.profile_id.to_string(),
        &rule_id,
        &decision.policy_id.to_string(),
        decision.selection_mode.as_str(),
        outcome,
    );
    tracing::debug!(
        placement_profile_id = decision.profile_id,
        placement_revision = decision.revision,
        placement_rule_id = decision.rule_id,
        policy_id = decision.policy_id,
        selection_mode = decision.selection_mode.as_str(),
        folder_override = decision.folder_override,
        excluded_target_count = decision.excluded_targets.len(),
        "storage placement decision selected"
    );
}

pub(crate) async fn resolve_verified_folder_policy_hint(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder: folder::Model,
) -> Result<VerifiedFolderPolicyHint> {
    resolve_verified_folder_policy_hint_on(state.reader_db(), scope, folder).await
}

pub(crate) async fn resolve_verified_folder_policy_hint_on<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder: folder::Model,
) -> Result<VerifiedFolderPolicyHint> {
    Ok(VerifiedFolderPolicyHint {
        policy_id: resolve_effective_folder_policy_id_on(db, scope, folder).await?,
    })
}

pub(crate) fn ensure_policy_available_for_folder_binding(
    state: &impl SharedRuntimeState,
    policy: &aster_drive_model::entities::storage_policy::Model,
) -> Result<()> {
    if state
        .policy_snapshot()
        .is_policy_available_for_outbound(policy)
    {
        return Ok(());
    }

    let reason = state
        .policy_snapshot()
        .describe_policy_outbound_availability(policy)
        .unwrap_or_else(|| "policy is disabled or unavailable".to_string());
    Err(validation_error_with_code(
        ApiErrorCode::BadRequest,
        format!("storage policy #{} is not available: {reason}", policy.id),
    ))
}

async fn resolve_effective_folder_policy_id_on<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder: folder::Model,
) -> Result<Option<i64>> {
    let folder_id = folder.id;
    let ancestors = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_ancestor_models(db, user_id, folder_id).await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_team_ancestor_models(db, team_id, folder_id).await?
        }
    };

    let mut expected_child_id = Some(folder_id);
    let mut expected_parent_id = folder.parent_id;
    let mut closest_policy_id = folder.policy_id;

    for ancestor in ancestors.iter().rev().skip(1) {
        if expected_parent_id != Some(ancestor.id) {
            return Err(AsterError::validation_error(
                "folder hierarchy is incomplete",
            ));
        }
        if expected_child_id == Some(ancestor.id) {
            return Err(AsterError::validation_error(
                "folder hierarchy contains a cycle",
            ));
        }
        closest_policy_id = closest_policy_id.or(ancestor.policy_id);
        expected_child_id = Some(ancestor.id);
        expected_parent_id = ancestor.parent_id;
    }

    if expected_parent_id.is_some() {
        return Err(AsterError::validation_error(
            "folder hierarchy is incomplete",
        ));
    }

    Ok(closest_policy_id)
}
