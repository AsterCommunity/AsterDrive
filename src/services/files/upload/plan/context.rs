use chrono::{DateTime, Duration, Utc};
use sea_orm::Set;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::upload_session_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::upload::session::responses::InitUploadResponse;
use crate::services::files::upload::session::shared::{
    UniqueUuidAttempt, abort_created_multipart_upload_after_init_error, with_unique_upload_id,
};
use crate::services::storage_policy::policy::placement::StorageRoutingDecision;
use crate::services::storage_policy::policy::placement::TargetExclusionReason;
use crate::services::workspace::storage::{self, PolicyUploadTransport, WorkspaceStorageScope};
use aster_drive_model::entities::{storage_policy, upload_session};
use aster_drive_model::types::{
    ObjectStorageUploadStrategy, ProviderResumableUploadStrategy, RemoteUploadStrategy,
    UploadSessionKind, UploadSessionStatus, UploadTransport,
};
use aster_drive_storage::{MultipartStorageDriver, MultipartUploadMode, StorageCapacityAssessment};

#[derive(Debug)]
pub(super) struct ResolvedUploadTarget {
    pub(super) folder_id: Option<i64>,
    pub(super) folder: Option<storage::VerifiedFolderPolicyHint>,
    pub(super) filename: String,
    pending_relative_path: Option<storage::ParsedUploadPath>,
}

pub(super) struct InitUploadContext {
    pub(super) scope: WorkspaceStorageScope,
    pub(super) target: ResolvedUploadTarget,
    pub(super) total_size: i64,
    pub(super) mime_type: String,
    pub(super) policy: storage_policy::Model,
    pub(super) routing_decision: StorageRoutingDecision,
    pub(super) frontend_client_id: Option<String>,
    pub(super) created_folder_ids: Vec<i64>,
}

pub(super) struct UploadSessionRecordParams<'a> {
    pub(super) upload_id: &'a str,
    pub(super) scope: WorkspaceStorageScope,
    pub(super) filename: &'a str,
    pub(super) mime_type: &'a str,
    pub(super) total_size: i64,
    pub(super) chunk_size: i64,
    pub(super) total_chunks: i32,
    pub(super) folder_id: Option<i64>,
    pub(super) policy_id: i64,
    pub(super) placement_profile_id: i64,
    pub(super) placement_rule_id: Option<i64>,
    pub(super) placement_revision: i64,
    pub(super) placement_execution_preference: &'a str,
    pub(super) frontend_client_id: Option<&'a str>,
    pub(super) status: UploadSessionStatus,
    pub(super) session_kind: UploadSessionKind,
    pub(super) object_temp_key: Option<&'a str>,
    pub(super) object_multipart_id: Option<&'a str>,
    pub(super) provider_session_ciphertext: Option<&'a str>,
    pub(super) expires_at: DateTime<Utc>,
}

pub(super) struct MultipartSessionInitParams {
    pub(super) mode: UploadTransport,
    pub(super) status: UploadSessionStatus,
    pub(super) session_kind: UploadSessionKind,
    pub(super) chunk_size: i64,
    pub(super) total_chunks: i32,
    pub(super) expires_in: chrono::Duration,
    pub(super) log_label: &'static str,
    pub(super) abort_db_error_context: &'static str,
    pub(super) abort_db_error_message: &'static str,
    pub(super) abort_collision_context: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MultipartUploadPlan {
    pub(super) chunk_size: i64,
    pub(super) total_chunks: i32,
}

/// Plans a client-visible multipart session against the actual target driver.
///
/// The persisted chunk size must satisfy both the provider's part limits and
/// the driver's reader/buffer contract. This is shared by object-storage and
/// Remote relay/presigned uploads so initialization cannot accept a plan that
/// completion will later reject.
pub(super) fn plan_multipart_upload(
    total_size: i64,
    configured_chunk_size: i64,
    multipart: &dyn MultipartStorageDriver,
    context: &'static str,
) -> Result<MultipartUploadPlan> {
    plan_multipart_upload_with_capabilities(
        total_size,
        configured_chunk_size,
        multipart.capabilities(),
        context,
    )
}

fn plan_multipart_upload_with_capabilities(
    total_size: i64,
    configured_chunk_size: i64,
    capabilities: aster_drive_storage::MultipartStorageCapabilities,
    context: &'static str,
) -> Result<MultipartUploadPlan> {
    if total_size < 0 {
        return Err(AsterError::validation_error(format!(
            "{context} total_size cannot be negative: {total_size}"
        )));
    }
    let max_parts = i64::try_from(capabilities.max_parts).map_err(|_| {
        AsterError::validation_error(format!(
            "{context} provider max parts exceeds the supported integer range"
        ))
    })?;
    if max_parts <= 0 {
        return Err(AsterError::validation_error(format!(
            "{context} provider max parts must be positive"
        )));
    }
    let min_part_size = i64::try_from(capabilities.min_part_size).map_err(|_| {
        AsterError::validation_error(format!(
            "{context} provider minimum part size exceeds the supported integer range"
        ))
    })?;
    if min_part_size <= 0 {
        return Err(AsterError::validation_error(format!(
            "{context} provider minimum part size must be positive"
        )));
    }
    let provider_max_part_size = capabilities
        .max_part_size
        .map(|size| {
            i64::try_from(size).map_err(|_| {
                AsterError::validation_error(format!(
                    "{context} provider maximum part size exceeds the supported integer range"
                ))
            })
        })
        .transpose()?;
    if provider_max_part_size.is_some_and(|max| min_part_size > max) {
        return Err(AsterError::validation_error(format!(
            "{context} provider minimum part size {min_part_size} exceeds maximum part size {}",
            provider_max_part_size.unwrap_or_default()
        )));
    }
    let configured_chunk_size = configured_chunk_size
        .max(min_part_size)
        .min(provider_max_part_size.unwrap_or(i64::MAX));
    let count_limited_chunk_size = if total_size == 0 {
        min_part_size
    } else {
        total_size
            .checked_add(max_parts.saturating_sub(1))
            .and_then(|total| total.checked_div(max_parts))
            .ok_or_else(|| {
                AsterError::validation_error(format!(
                    "{context} total_size is too large for provider part planning"
                ))
            })?
    };
    let chunk_size = configured_chunk_size.max(count_limited_chunk_size);
    let total_chunks =
        aster_forge_utils::numbers::calc_total_chunks(total_size, chunk_size, context)?;
    if provider_max_part_size.is_some_and(|max| chunk_size > max) {
        let max = provider_max_part_size.ok_or_else(|| {
            AsterError::internal_error(format!(
                "{context} provider maximum part size disappeared during validation"
            ))
        })?;
        return Err(AsterError::validation_error(format!(
            "{context} requires chunk size {chunk_size}, exceeding provider maximum part size {max}"
        )));
    }
    if i64::from(total_chunks) > max_parts {
        return Err(AsterError::validation_error(format!(
            "{context} requires {total_chunks} parts, exceeding provider maximum {max_parts}"
        )));
    }
    if capabilities
        .max_object_size
        .is_some_and(|max| u64::try_from(total_size).is_ok_and(|size| size > max))
    {
        let max = capabilities.max_object_size.unwrap_or_default();
        return Err(AsterError::validation_error(format!(
            "{context} total size {total_size} exceeds provider maximum object size {max}"
        )));
    }
    if let MultipartUploadMode::Buffered { max_size } = capabilities.upload_mode {
        let max_size = i64::try_from(max_size).map_err(|_| {
            AsterError::validation_error(format!(
                "{context} buffered reader maximum size exceeds the supported integer range"
            ))
        })?;
        if chunk_size > max_size {
            return Err(AsterError::validation_error(format!(
                "{context} requires chunk size {chunk_size}, exceeding buffered reader maximum {max_size}"
            )));
        }
    }
    Ok(MultipartUploadPlan {
        chunk_size,
        total_chunks,
    })
}

/// Resolves the persisted data plane from connector-owned transport semantics.
///
/// This is intentionally expressed in terms of `PolicyUploadTransport`, not a provider enum: a
/// connector may expose the same driver through different upload strategies, and the strategy is
/// what determines the session lifecycle and cleanup contract.
pub(super) fn session_kind_for_transport(
    transport: PolicyUploadTransport,
    mode: UploadTransport,
) -> Result<UploadSessionKind> {
    let kind = match (transport, mode) {
        (PolicyUploadTransport::Local, UploadTransport::Chunked) => {
            UploadSessionKind::OffsetStaging
        }
        (
            PolicyUploadTransport::ProviderResumable(ProviderResumableUploadStrategy::ServerRelay),
            UploadTransport::Chunked,
        ) => UploadSessionKind::ProviderRelayResumable,
        (PolicyUploadTransport::Sftp, UploadTransport::Chunked) => UploadSessionKind::StreamStaging,
        (
            PolicyUploadTransport::ProviderResumable(
                ProviderResumableUploadStrategy::FrontendDirect,
            ),
            UploadTransport::ProviderResumable,
        ) => UploadSessionKind::ProviderDirectResumable,
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::RelayStream),
            UploadTransport::Chunked,
        ) => UploadSessionKind::ProviderRelayMultipart,
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
            UploadTransport::Presigned,
        ) => UploadSessionKind::ProviderPresignedSingle,
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
            UploadTransport::PresignedMultipart,
        ) => UploadSessionKind::ProviderPresignedMultipart,
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
            UploadTransport::Chunked,
        ) => UploadSessionKind::RemoteRelayMultipart,
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
            UploadTransport::Presigned,
        ) => UploadSessionKind::RemotePresignedSingle,
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
            UploadTransport::PresignedMultipart,
        ) => UploadSessionKind::RemotePresignedMultipart,
        _ => {
            return Err(AsterError::validation_error(format!(
                "upload transport {transport:?} cannot initialize mode {mode:?}"
            )));
        }
    };
    Ok(kind)
}

pub(super) async fn resolve_init_upload_context(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    params: super::InitUploadParams<'_>,
) -> Result<InitUploadContext> {
    let super::InitUploadParams {
        filename,
        total_size,
        folder_id,
        relative_path,
        mime_type: declared_mime_type,
        frontend_client_id,
    } = params;
    if total_size < 0 {
        return Err(AsterError::validation_error(
            "total_size cannot be negative",
        ));
    }
    let target = resolve_upload_target(state, scope, filename, folder_id, relative_path).await?;
    let mime_type = resolve_upload_mime_type(&target.filename, declared_mime_type)?;

    tracing::debug!(
        scope = ?scope,
        folder_id = target.folder_id,
        filename = %target.filename,
        "resolved upload session target"
    );

    let resolution = storage::resolve_blob_policy_for_write_with_exclusions(
        state,
        storage::BlobPolicyRequest {
            scope,
            folder_id: target.folder_id,
            folder_hint: target.folder,
            filename: &target.filename,
            file_size: total_size,
            mime_type: &mime_type,
            existing_file_id: None,
        },
        &[],
    )
    .await?;
    let policy = resolution.policy;
    let routing_decision = resolution.routing_decision.ok_or_else(|| {
        AsterError::storage_policy_not_found("new blob placement decision is missing")
    })?;
    validate_policy_upload_size(&policy, total_size)?;
    storage::check_quota(state.writer_db(), scope, total_size).await?;
    tracing::debug!(
        scope = ?scope,
        policy_id = policy.id,
        connector_id = %policy.connector_id,
        chunk_size = policy.chunk_size,
        total_size,
        mime_type,
        "resolved upload storage policy"
    );

    Ok(InitUploadContext {
        scope,
        target,
        total_size,
        mime_type,
        policy,
        routing_decision,
        frontend_client_id: frontend_client_id.map(str::to_string),
        created_folder_ids: Vec::new(),
    })
}

fn resolve_upload_mime_type(filename: &str, declared: Option<&str>) -> Result<String> {
    if let Some(value) = declared {
        return super::mime::normalize_upload_mime_type(value);
    }
    Ok(mime_guess::from_path(filename)
        .first_or_octet_stream()
        .essence_str()
        .to_string())
}

pub(super) async fn admit_upload_capacity(
    state: &PrimaryAppState,
    ctx: &mut InitUploadContext,
) -> Result<()> {
    let mut dynamic_exclusions = Vec::new();
    let mut insufficient_error = None;
    let mut unavailable_error = None;

    loop {
        let policy_id = ctx.policy.id;
        let assessment = state
            .driver_registry()
            .assess_capacity(&ctx.policy, ctx.total_size)
            .await;
        let exclusion = match assessment {
            Ok(StorageCapacityAssessment::Sufficient { available_bytes }) => {
                state
                    .metrics()
                    .record_upload_capacity_admission("sufficient");
                tracing::debug!(
                    policy_id,
                    required_bytes = ctx.total_size,
                    available_bytes,
                    "upload target capacity admission succeeded"
                );
                storage::record_storage_routing_decision(state, &ctx.routing_decision);
                return Ok(());
            }
            Ok(StorageCapacityAssessment::Unsupported) => {
                state
                    .metrics()
                    .record_upload_capacity_admission("unsupported");
                tracing::debug!(
                    policy_id,
                    connector_id = %ctx.policy.connector_id,
                    "upload target does not expose capacity observation; relying on data-plane result"
                );
                storage::record_storage_routing_decision(state, &ctx.routing_decision);
                return Ok(());
            }
            Ok(StorageCapacityAssessment::Insufficient {
                required_bytes,
                available_bytes,
            }) => {
                state
                    .metrics()
                    .record_upload_capacity_admission("insufficient");
                insufficient_error.get_or_insert_with(|| {
                    AsterError::upload_target_capacity_insufficient(format!(
                        "storage policy #{policy_id} has {available_bytes} bytes available but upload requires {required_bytes} bytes"
                    ))
                });
                TargetExclusionReason::CapacityInsufficient
            }
            Ok(StorageCapacityAssessment::Unavailable) => {
                state
                    .metrics()
                    .record_upload_capacity_admission("unavailable");
                unavailable_error.get_or_insert_with(|| {
                    AsterError::from(aster_drive_storage::storage_driver_error(
                        aster_drive_storage::StorageErrorKind::Transient,
                        "capacity probe returned no usable available byte count",
                    ))
                    .with_api_error_code(ApiErrorCode::UploadCapacityUnavailable)
                });
                TargetExclusionReason::CapacityUnavailable
            }
            Err(error) => {
                state
                    .metrics()
                    .record_upload_capacity_admission("unavailable");
                unavailable_error
                    .get_or_insert_with(|| capacity_unavailable_error(policy_id, error));
                TargetExclusionReason::CapacityUnavailable
            }
        };

        dynamic_exclusions.push((policy_id, exclusion));
        tracing::warn!(
            policy_id,
            exclusion = exclusion.code(),
            excluded_target_count = dynamic_exclusions.len(),
            "upload target excluded by capacity admission"
        );

        let resolution = storage::resolve_blob_policy_for_write_with_exclusions(
            state,
            storage::BlobPolicyRequest {
                scope: ctx.scope,
                folder_id: ctx.target.folder_id,
                folder_hint: ctx.target.folder,
                filename: &ctx.target.filename,
                file_size: ctx.total_size,
                mime_type: &ctx.mime_type,
                existing_file_id: None,
            },
            &dynamic_exclusions,
        )
        .await;
        let Ok(resolution) = resolution else {
            state
                .metrics()
                .record_storage_routing("none", exclusion.code());
            return Err(unavailable_error.or(insufficient_error).unwrap_or_else(|| {
                AsterError::internal_error("capacity admission ended without a terminal error")
            }));
        };
        let routing_decision = resolution.routing_decision.ok_or_else(|| {
            AsterError::storage_policy_not_found("new blob placement decision is missing")
        })?;
        ctx.policy = resolution.policy;
        ctx.routing_decision = routing_decision;
        validate_policy_upload_size(&ctx.policy, ctx.total_size)?;
    }
}

fn capacity_unavailable_error(policy_id: i64, error: AsterError) -> AsterError {
    tracing::warn!(
        policy_id,
        error_kind = error
            .storage_error_kind()
            .map(aster_drive_storage::StorageErrorKind::as_str)
            .unwrap_or("unknown"),
        "upload target capacity observation is unavailable"
    );
    if matches!(
        error.storage_error_kind(),
        Some(
            aster_drive_storage::StorageErrorKind::Transient
                | aster_drive_storage::StorageErrorKind::RateLimited
        )
    ) {
        return error.with_api_error_code(ApiErrorCode::UploadCapacityUnavailable);
    }
    if matches!(&error, AsterError::InternalError(_)) {
        return AsterError::from(aster_drive_storage::storage_driver_error(
            aster_drive_storage::StorageErrorKind::Transient,
            format!("capacity probe coordination failed: {}", error.message()),
        ))
        .with_api_error_code(ApiErrorCode::UploadCapacityUnavailable);
    }
    error
}

async fn resolve_upload_target(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    filename: &str,
    folder_id: Option<i64>,
    relative_path: Option<&str>,
) -> Result<ResolvedUploadTarget> {
    match relative_path {
        Some(path) => {
            let parsed = storage::parse_relative_upload_path(state, scope, folder_id, path).await?;
            let resolved_parent =
                storage::resolve_existing_upload_parent(state, scope, &parsed).await?;
            Ok(ResolvedUploadTarget {
                folder_id: resolved_parent.folder_id,
                folder: resolved_parent.folder,
                filename: parsed.filename.clone(),
                pending_relative_path: Some(parsed),
            })
        }
        None => {
            let filename = aster_forge_validation::filename::normalize_validate_name(filename)?;
            let folder = match folder_id {
                Some(folder_id) => {
                    let folder = storage::verify_folder_access(state, scope, folder_id).await?;
                    Some(storage::resolve_verified_folder_policy_hint(state, scope, folder).await?)
                }
                None => None,
            };
            Ok(ResolvedUploadTarget {
                folder_id,
                folder,
                filename,
                pending_relative_path: None,
            })
        }
    }
}

pub(super) async fn materialize_upload_target(
    state: &PrimaryAppState,
    ctx: &mut InitUploadContext,
) -> Result<()> {
    let Some(parsed) = ctx.target.pending_relative_path.take() else {
        return Ok(());
    };
    let actor_username = if parsed.parent_segments.is_empty() {
        None
    } else {
        Some(storage::load_scope_actor_username_cached(state, ctx.scope).await?)
    };
    let txn = aster_forge_db::transaction::begin_write(state.writer_db()).await?;
    let (resolved, created) = storage::ensure_upload_parent_path_with_created(
        state,
        &txn,
        ctx.scope,
        &parsed,
        actor_username.as_deref(),
    )
    .await?;
    aster_forge_db::transaction::commit(txn).await?;
    ctx.target.folder_id = resolved.folder_id;
    ctx.target.folder = resolved.folder;
    ctx.created_folder_ids = created;
    Ok(())
}

pub(super) async fn cleanup_created_folders(state: &PrimaryAppState, ctx: &InitUploadContext) {
    for folder_id in ctx.created_folder_ids.iter().rev().copied() {
        let txn = match aster_forge_db::transaction::begin_write(state.writer_db()).await {
            Ok(txn) => txn,
            Err(error) => {
                tracing::warn!(
                    folder_id,
                    "failed to begin upload directory compensation: {error}"
                );
                continue;
            }
        };
        let empty = match ctx.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                crate::db::repository::folder_repo::lock_by_id(&txn, folder_id)
                    .await
                    .is_ok()
                    && storage::find_children(&txn, user_id, Some(folder_id))
                        .await
                        .map(|items| items.is_empty())
                        .unwrap_or(false)
                    && storage::find_by_folder(&txn, user_id, Some(folder_id))
                        .await
                        .map(|items| items.is_empty())
                        .unwrap_or(false)
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                crate::db::repository::folder_repo::lock_by_id(&txn, folder_id)
                    .await
                    .is_ok()
                    && storage::find_team_children(&txn, team_id, Some(folder_id))
                        .await
                        .map(|items| items.is_empty())
                        .unwrap_or(false)
                    && storage::find_by_team_folder(&txn, team_id, Some(folder_id))
                        .await
                        .map(|items| items.is_empty())
                        .unwrap_or(false)
            }
        };
        let active_session = upload_session_repo::exists_by_folder_id(&txn, folder_id)
            .await
            .unwrap_or(true);
        if empty
            && !active_session
            && let Err(error) = crate::db::repository::folder_repo::delete(&txn, folder_id).await
        {
            tracing::warn!(
                folder_id,
                "failed to compensate empty upload directory: {error}"
            );
        }
        if let Err(error) = aster_forge_db::transaction::commit(txn).await {
            tracing::warn!(
                folder_id,
                "failed to commit upload directory compensation: {error}"
            );
        }
    }
}

fn validate_policy_upload_size(policy: &storage_policy::Model, total_size: i64) -> Result<()> {
    if policy.max_file_size > 0 && total_size > policy.max_file_size {
        return Err(AsterError::file_too_large(format!(
            "file size {} exceeds limit {}",
            total_size, policy.max_file_size
        )));
    }
    Ok(())
}

pub(super) async fn try_persist_upload_session(
    db: &sea_orm::DatabaseConnection,
    params: UploadSessionRecordParams<'_>,
) -> Result<bool> {
    let txn = aster_forge_db::transaction::begin_write(db).await?;
    // Authorize inside the writer transaction before locking the folder row: the mutating grant
    // takes the workspace namespace and the user/team row first, in the same order as a folder
    // move, so the insert's foreign-key check on the user/team row can never deadlock against a
    // concurrent move holding the folder row (#862).
    crate::services::workspace::scope::authorize_workspace_mutation_on(
        &txn,
        params.scope,
        crate::services::workspace::scope::WorkspaceOperation::CreateFile,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    // Directory compensation acquires this same folder-row lock before checking for active
    // sessions and deleting an empty folder. Keeping the lock and session insert in one
    // transaction makes the race deterministic: either the session is visible to compensation,
    // or the folder was deleted first and this insert fails instead of creating a dangling ref.
    if let Some(folder_id) = params.folder_id {
        let _ = crate::db::repository::folder_repo::lock_by_id(&txn, folder_id).await?;
    }
    aster_forge_db::pause_point!("upload_session.create.after_folder_lock");
    let session = upload_session_active_model(params);
    let inserted = upload_session_repo::try_create(&txn, session).await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(inserted)
}

/// Create a unique multipart session and undo provider allocations after persistence failures.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(super) async fn init_multipart_session_with_retry(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
    multipart: &dyn MultipartStorageDriver,
    params: MultipartSessionInitParams,
) -> Result<InitUploadResponse> {
    let MultipartSessionInitParams {
        mode,
        status,
        session_kind,
        chunk_size,
        total_chunks,
        expires_in,
        log_label,
        abort_db_error_context,
        abort_db_error_message,
        abort_collision_context,
    } = params;

    with_unique_upload_id(|upload_id| async {
        let temp_key = aster_drive_storage::object_path::upload_path(&upload_id)?;
        let multipart_id = multipart.create_multipart_upload(&temp_key).await?;
        let inserted_result = try_persist_upload_session(
            state.writer_db(),
            UploadSessionRecordParams {
                upload_id: &upload_id,
                scope: ctx.scope,
                filename: &ctx.target.filename,
                mime_type: &ctx.mime_type,
                total_size: ctx.total_size,
                chunk_size,
                total_chunks,
                folder_id: ctx.target.folder_id,
                policy_id: ctx.policy.id,
                placement_profile_id: ctx.routing_decision.profile_id,
                placement_rule_id: ctx.routing_decision.rule_id,
                placement_revision: ctx.routing_decision.revision,
                placement_execution_preference: ctx.routing_decision.execution_preference.as_str(),
                frontend_client_id: ctx.frontend_client_id.as_deref(),
                status,
                session_kind,
                object_temp_key: Some(&temp_key),
                object_multipart_id: Some(&multipart_id),
                provider_session_ciphertext: None,
                expires_at: Utc::now()
                    .checked_add_signed(expires_in)
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            },
        )
        .await;

        let inserted = match inserted_result {
            Ok(inserted) => inserted,
            Err(error) => {
                let abort_result = abort_created_multipart_upload_after_init_error(
                    multipart,
                    &temp_key,
                    &multipart_id,
                    &upload_id,
                    abort_db_error_context,
                )
                .await;
                if let Err(abort_error) = abort_result {
                    return Err(AsterError::storage_driver_error(format!(
                        "{abort_db_error_message}; init error={error}, abort error={abort_error}"
                    )));
                }
                return Err(error);
            }
        };

        if !inserted {
            abort_created_multipart_upload_after_init_error(
                multipart,
                &temp_key,
                &multipart_id,
                &upload_id,
                abort_collision_context,
            )
            .await?;
            return Ok(UniqueUuidAttempt::Collision);
        }

        tracing::debug!(
            scope = ?ctx.scope,
            upload_id = %upload_id,
            policy_id = ctx.policy.id,
            mode = ?mode,
            chunk_size,
            total_chunks,
            folder_id = ctx.target.folder_id,
            log_label = %log_label,
            "initialized upload session"
        );

        Ok(UniqueUuidAttempt::Accepted(chunked_upload_response(
            mode,
            upload_id,
            chunk_size,
            total_chunks,
            session_kind,
        )))
    })
    .await
}

pub(super) async fn reserve_provider_upload_session(
    db: &sea_orm::DatabaseConnection,
    expected_policy: &storage_policy::Model,
    params: UploadSessionRecordParams<'_>,
) -> Result<bool> {
    let txn = aster_forge_db::transaction::begin_write(db).await?;
    // Same order as try_persist_upload_session (#862): authorize before the policy and folder
    // rows, so the user/team row precedes every target row in the insert's foreign-key path.
    crate::services::workspace::scope::authorize_workspace_mutation_on(
        &txn,
        params.scope,
        crate::services::workspace::scope::WorkspaceOperation::CreateFile,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let current = crate::db::repository::policy_repo::lock_by_id(&txn, expected_policy.id).await?;
    if current.storage_config != expected_policy.storage_config
        || current.connector_id != expected_policy.connector_id
    {
        return Err(AsterError::conflict(
            "storage policy changed before provider upload reservation; retry",
        ));
    }
    if let Some(folder_id) = params.folder_id {
        crate::db::repository::folder_repo::lock_by_id(&txn, folder_id).await?;
    }
    aster_forge_db::pause_point!("upload_session.create.after_folder_lock");
    let inserted =
        upload_session_repo::try_create(&txn, upload_session_active_model(params)).await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(inserted)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn upload_session_active_model(
    params: UploadSessionRecordParams<'_>,
) -> upload_session::ActiveModel {
    let UploadSessionRecordParams {
        upload_id,
        scope,
        filename,
        mime_type,
        total_size,
        chunk_size,
        total_chunks,
        folder_id,
        policy_id,
        placement_profile_id,
        placement_rule_id,
        placement_revision,
        placement_execution_preference,
        frontend_client_id,
        status,
        session_kind,
        object_temp_key,
        object_multipart_id,
        provider_session_ciphertext,
        expires_at,
    } = params;
    let now = Utc::now();

    upload_session::ActiveModel {
        id: Set(upload_id.to_string()),
        user_id: Set(scope.actor_user_id()),
        team_id: Set(scope.team_id()),
        frontend_client_id: Set(frontend_client_id.map(str::to_string)),
        filename: Set(filename.to_string()),
        mime_type: Set(mime_type.to_string()),
        total_size: Set(total_size),
        chunk_size: Set(chunk_size),
        total_chunks: Set(total_chunks),
        received_count: Set(0),
        folder_id: Set(folder_id),
        policy_id: Set(policy_id),
        placement_profile_id: Set(placement_profile_id),
        placement_rule_id: Set(placement_rule_id),
        placement_revision: Set(placement_revision),
        placement_execution_preference: Set(placement_execution_preference.to_string()),
        status: Set(status),
        session_kind: Set(session_kind),
        object_temp_key: Set(object_temp_key.map(str::to_string)),
        object_multipart_id: Set(object_multipart_id.map(str::to_string)),
        provider_session_ciphertext: Set(provider_session_ciphertext.map(str::to_string)),
        file_id: Set(None),
        created_at: Set(now),
        expires_at: Set(expires_at),
        updated_at: Set(now),
    }
}

/// Persist a stream session with required placement bindings before returning its upload instruction.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(super) async fn init_stream_session(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
) -> Result<InitUploadResponse> {
    with_unique_upload_id(|upload_id| async move {
        let inserted = try_persist_upload_session(
            state.writer_db(),
            UploadSessionRecordParams {
                upload_id: &upload_id,
                scope: ctx.scope,
                filename: &ctx.target.filename,
                mime_type: &ctx.mime_type,
                total_size: ctx.total_size,
                chunk_size: 0,
                total_chunks: 0,
                folder_id: ctx.target.folder_id,
                policy_id: ctx.policy.id,
                placement_profile_id: ctx.routing_decision.profile_id,
                placement_rule_id: ctx.routing_decision.rule_id,
                placement_revision: ctx.routing_decision.revision,
                placement_execution_preference: ctx.routing_decision.execution_preference.as_str(),
                frontend_client_id: ctx.frontend_client_id.as_deref(),
                status: UploadSessionStatus::Uploading,
                session_kind: UploadSessionKind::Stream,
                object_temp_key: None,
                object_multipart_id: None,
                provider_session_ciphertext: None,
                expires_at: Utc::now()
                    .checked_add_signed(Duration::hours(24))
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            },
        )
        .await?;
        if !inserted {
            return Ok(UniqueUuidAttempt::Collision);
        }
        Ok(UniqueUuidAttempt::Accepted(InitUploadResponse {
            mode: UploadTransport::Stream,
            upload_id: Some(upload_id),
            chunk_size: None,
            total_chunks: None,
            presigned_request: None,
            presigned_require_etag: None,
            provider_resumable: None,
            upload_scheduling: None,
        }))
    })
    .await
}

pub(super) fn chunked_upload_response(
    mode: UploadTransport,
    upload_id: String,
    chunk_size: i64,
    total_chunks: i32,
    session_kind: UploadSessionKind,
) -> InitUploadResponse {
    InitUploadResponse {
        mode,
        upload_id: Some(upload_id),
        chunk_size: Some(chunk_size),
        total_chunks: Some(total_chunks),
        presigned_request: None,
        presigned_require_etag: None,
        provider_resumable: None,
        upload_scheduling: crate::services::files::upload::session::kind::scheduling_for_kind(
            session_kind,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        capacity_unavailable_error, plan_multipart_upload_with_capabilities,
        session_kind_for_transport,
    };
    use crate::api::api_error_code::ApiErrorCode;
    use crate::errors::AsterError;
    use crate::services::workspace::storage::PolicyUploadTransport;
    use aster_drive_model::types::{
        ObjectStorageUploadStrategy, ProviderResumableUploadStrategy, RemoteUploadStrategy,
        UploadSessionKind, UploadTransport,
    };
    use aster_drive_storage::{MultipartStorageCapabilities, MultipartUploadMode};

    #[test]
    fn capacity_error_normalization_only_marks_transient_probe_failures_retryable() {
        for error in [
            AsterError::internal_error("probe completed without publishing an observation"),
            AsterError::from(aster_drive_storage::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Transient,
                "provider timeout",
            )),
            AsterError::from(aster_drive_storage::storage_driver_error(
                aster_drive_storage::StorageErrorKind::RateLimited,
                "provider throttled",
            )),
        ] {
            let normalized = capacity_unavailable_error(7, error);
            assert_eq!(
                normalized.api_error_code(),
                ApiErrorCode::UploadCapacityUnavailable
            );
            assert_eq!(
                normalized.http_status(),
                actix_web::http::StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(normalized.api_error_info().retryable);
            assert!(matches!(
                normalized.storage_error_kind(),
                Some(
                    aster_drive_storage::StorageErrorKind::Transient
                        | aster_drive_storage::StorageErrorKind::RateLimited
                )
            ));
        }

        for (error, expected_code, expected_status) in [
            (
                AsterError::validation_error("negative required bytes"),
                ApiErrorCode::BadRequest,
                actix_web::http::StatusCode::BAD_REQUEST,
            ),
            (
                AsterError::precondition_failed("remote node is disabled"),
                ApiErrorCode::PreconditionFailed,
                actix_web::http::StatusCode::PRECONDITION_FAILED,
            ),
            (
                AsterError::from(aster_drive_storage::storage_driver_error(
                    aster_drive_storage::StorageErrorKind::Misconfigured,
                    "invalid probe policy",
                )),
                ApiErrorCode::StorageMisconfigured,
                actix_web::http::StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let preserved = capacity_unavailable_error(7, error);
            assert_eq!(preserved.api_error_code(), expected_code);
            assert_eq!(preserved.http_status(), expected_status);
            assert!(!preserved.api_error_info().retryable);
        }
    }

    fn capabilities(
        min_part_size: u64,
        max_part_size: Option<u64>,
        max_parts: u64,
        upload_mode: MultipartUploadMode,
    ) -> MultipartStorageCapabilities {
        MultipartStorageCapabilities {
            min_part_size,
            max_part_size,
            max_parts,
            max_object_size: None,
            upload_mode,
        }
    }

    #[test]
    fn multipart_upload_plan_raises_chunk_to_provider_minimum() {
        let plan = plan_multipart_upload_with_capabilities(
            2 * 1024 * 1024,
            1,
            capabilities(
                5 * 1024 * 1024,
                None,
                10_000,
                MultipartUploadMode::NativeStreaming,
            ),
            "test multipart",
        )
        .expect("plan should succeed");
        assert_eq!(plan.chunk_size, 5 * 1024 * 1024);
        assert_eq!(plan.total_chunks, 1);
    }

    #[test]
    fn multipart_upload_plan_rejects_provider_part_and_count_limits() {
        let error = plan_multipart_upload_with_capabilities(
            21,
            5,
            capabilities(1, Some(10), 2, MultipartUploadMode::NativeStreaming),
            "test multipart",
        )
        .expect_err("part size should exceed provider maximum");
        assert!(error.to_string().contains("maximum part size"));

        let error = plan_multipart_upload_with_capabilities(
            10,
            1,
            capabilities(1, Some(10), 0, MultipartUploadMode::NativeStreaming),
            "test multipart",
        )
        .expect_err("zero max parts should be rejected");
        assert!(error.to_string().contains("max parts"));
    }

    #[test]
    fn multipart_upload_plan_rejects_buffered_reader_overflow_and_accepts_final_short_part() {
        let plan = plan_multipart_upload_with_capabilities(
            6,
            5,
            capabilities(
                1,
                Some(5),
                10,
                MultipartUploadMode::Buffered { max_size: 5 },
            ),
            "test multipart",
        )
        .expect("final part may be shorter than minimum");
        assert_eq!(plan.total_chunks, 2);

        let error = plan_multipart_upload_with_capabilities(
            11,
            6,
            capabilities(
                1,
                Some(20),
                10,
                MultipartUploadMode::Buffered { max_size: 5 },
            ),
            "test multipart",
        )
        .expect_err("buffered fallback should reject oversized chunks");
        assert!(error.to_string().contains("buffered reader maximum"));
    }

    #[test]
    fn multipart_upload_plan_rejects_provider_object_size_limit() {
        let error = plan_multipart_upload_with_capabilities(
            101,
            10,
            MultipartStorageCapabilities {
                min_part_size: 1,
                max_part_size: Some(100),
                max_parts: 10,
                max_object_size: Some(100),
                upload_mode: MultipartUploadMode::NativeStreaming,
            },
            "test multipart",
        )
        .expect_err("object size should exceed provider maximum");
        assert!(error.to_string().contains("maximum object size"));
    }

    #[test]
    fn session_kind_mapping_covers_each_connector_transport() {
        let cases = [
            (
                PolicyUploadTransport::Local,
                UploadTransport::Chunked,
                UploadSessionKind::OffsetStaging,
            ),
            (
                PolicyUploadTransport::ProviderResumable(
                    ProviderResumableUploadStrategy::ServerRelay,
                ),
                UploadTransport::Chunked,
                UploadSessionKind::ProviderRelayResumable,
            ),
            (
                PolicyUploadTransport::ProviderResumable(
                    ProviderResumableUploadStrategy::FrontendDirect,
                ),
                UploadTransport::ProviderResumable,
                UploadSessionKind::ProviderDirectResumable,
            ),
            (
                PolicyUploadTransport::Sftp,
                UploadTransport::Chunked,
                UploadSessionKind::StreamStaging,
            ),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::RelayStream),
                UploadTransport::Chunked,
                UploadSessionKind::ProviderRelayMultipart,
            ),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
                UploadTransport::Presigned,
                UploadSessionKind::ProviderPresignedSingle,
            ),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
                UploadTransport::PresignedMultipart,
                UploadSessionKind::ProviderPresignedMultipart,
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
                UploadTransport::Chunked,
                UploadSessionKind::RemoteRelayMultipart,
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
                UploadTransport::Presigned,
                UploadSessionKind::RemotePresignedSingle,
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
                UploadTransport::PresignedMultipart,
                UploadSessionKind::RemotePresignedMultipart,
            ),
        ];

        for (transport, mode, expected) in cases {
            assert_eq!(
                session_kind_for_transport(transport, mode).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn session_kind_mapping_rejects_impossible_mode_combinations() {
        let invalid = [
            (PolicyUploadTransport::Local, UploadTransport::Stream),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
                UploadTransport::Chunked,
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
                UploadTransport::Presigned,
            ),
            (
                PolicyUploadTransport::ProviderResumable(
                    ProviderResumableUploadStrategy::FrontendDirect,
                ),
                UploadTransport::Chunked,
            ),
        ];
        for (transport, mode) in invalid {
            assert!(session_kind_for_transport(transport, mode).is_err());
        }
    }
}
