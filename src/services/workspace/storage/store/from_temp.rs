use super::*;

#[path = "contract.rs"]
mod contract;
#[path = "persist.rs"]
mod persist;
#[path = "prepare.rs"]
mod prepare;
#[path = "write_record.rs"]
mod write_record;

#[derive(Clone)]
pub(super) struct DedupTarget {
    pub file_hash: String,
    pub storage_path: String,
}

#[derive(Clone)]
pub(super) enum TempBlobPlan {
    Dedup(DedupTarget),
    Preuploaded(PreparedNonDedupBlobUpload),
}

pub(crate) async fn store_from_temp_internal(
    state: &PrimaryAppState,
    params: StoreFromTempParams<'_>,
    hints: StoreFromTempHints<'_>,
    new_file_mode: NewFileMode,
    emit_storage_event: bool,
) -> Result<file::Model> {
    hints.operation_context.checkpoint()?;
    let access = crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        params.scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &params.access_constraints,
        state.forge_stores.clock.as_ref(),
    )
    .await?;
    if let Some(publication) = &hints.task_publication
        && let Some(file) = publication.find_file(state.writer_db()).await?
    {
        access.file(&file).await?;
        if emit_storage_event {
            storage_change::publish(
                state,
                storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileCreated,
                    params.scope,
                    vec![file.id],
                    vec![],
                    vec![file.folder_id],
                )
                .with_quota_refresh(),
            );
        }
        return Ok(file);
    }
    let prepared = prepare::prepare_store_from_temp(state, params, hints).await?;
    let scope = prepared.scope;
    let existing_file_id = prepared.existing_file_id;
    let storage_delta = prepared.storage_delta;
    let operation_context = prepared.operation_context.clone();
    let overwritten = existing_file_id.is_some();
    operation_context.checkpoint()?;
    let (result, created) = persist::persist_temp_store(state, prepared, new_file_mode).await?;

    if emit_storage_event && created {
        let event_kind = if overwritten {
            storage_change::StorageChangeKind::FileUpdated
        } else {
            storage_change::StorageChangeKind::FileCreated
        };
        storage_change::publish(
            state,
            storage_change::StorageChangeEvent::new(
                event_kind,
                scope,
                vec![result.id],
                vec![],
                vec![result.folder_id],
            )
            .with_storage_delta(storage_delta),
        );
    }

    if let Some(existing_id) = existing_file_id.filter(|_| created) {
        crate::services::content::version::cleanup_excess(state, existing_id).await?;
    }

    tracing::debug!(
        scope = ?scope,
        file_id = result.id,
        blob_id = result.blob_id,
        folder_id = result.folder_id,
        overwritten,
        size = result.size,
        "stored file from temp"
    );

    Ok(result)
}

pub(super) async fn revalidate_overwrite_target<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    scope: WorkspaceStorageScope,
    old_file: &file::Model,
    lock_credentials: &crate::services::files::lock::LockMutationCredentials,
    file_precondition: Option<&super::FileWritePrecondition>,
    clock: &dyn aster_forge_utils::time::Clock,
) -> Result<file::Model> {
    let credentials = lock_credentials.submitted();
    let current_file =
        crate::services::files::lock::enforce_file_mutation_on(txn, old_file, &credentials, clock)
            .await?;
    crate::services::workspace::storage::ensure_active_file_scope(&current_file, scope)?;

    let expected_changed = match file_precondition {
        Some(super::FileWritePrecondition::Existing(expected)) => {
            current_file.id != expected.id
                || current_file.blob_id != expected.blob_id
                || current_file.size != expected.size
                || current_file.updated_at != expected.updated_at
        }
        Some(super::FileWritePrecondition::Missing) => true,
        None => false,
    };
    if expected_changed
        || current_file.blob_id != old_file.blob_id
        || current_file.size != old_file.size
        || current_file.updated_at != old_file.updated_at
    {
        return Err(precondition_failed_with_code(
            ApiErrorCode::FileModifiedDuringWrite,
            "file changed while upload body was being received",
        ));
    }

    Ok(current_file)
}
