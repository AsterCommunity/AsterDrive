//! WebDAV resource mutation handlers: MKCOL, DELETE, COPY, MOVE.

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse};
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavConditionalOutcome, DavConditionalResource,
    DavCopyMoveMethod, DavDirectoryPageLimits, DavMetaData, DavMethod, DavMutationCommand,
    DavMutationExecutorLimits, DavMutationOperation, DavMutationPlanError, DavMutationPort,
    DavMutationRequest, DavMutationStepError, DavMutationStepKind, DavMutationTargetRole,
    DavNeverCancelled, DavRequestHead, DavResourceKind, DavResponse, DavTraversalLimits,
    DavTreeTransfer, DavTreeTransferOutcome, collection_created_response,
    execute_recursive_mutation, mutation_outcome_response, mutation_plan_error_response,
    plan_copy_move_request, validate_collection_create_target, validate_delete_target,
};

use crate::services::files::folder::FolderTreeTraversalLimits;
use crate::webdav::{
    backend, ensure_system_file_name_allowed, fs_error_response, responses, system_file,
};
use aster_forge_webdav::{
    DavFileSystem, DavLockSystem, DavMutationCredentials, DavTreeDepth, DavWriteError, FsError,
    resolve_mutation_credentials, write_error_response,
};

const MUTATION_DIRECTORY_PAGE_ENTRIES: usize = 256;
const MUTATION_DIRECTORY_MAXIMUM_PAGES: usize = 40;
const MUTATION_DIRECTORY_LIMITS: DavDirectoryPageLimits = DavDirectoryPageLimits {
    maximum_entries: MUTATION_DIRECTORY_PAGE_ENTRIES,
    maximum_pages: MUTATION_DIRECTORY_MAXIMUM_PAGES,
};
const MUTATION_MAXIMUM_VISITED_RESOURCES: usize = 10_000;
const MUTATION_MAXIMUM_QUEUED_WORK_ITEMS: usize = 10_000;
const MUTATION_MAXIMUM_FAILURES: usize = 512;
const MUTATION_MAXIMUM_DEPTH: usize = 128;
pub(crate) const MUTATION_FOLDER_TREE_LIMITS: FolderTreeTraversalLimits =
    FolderTreeTraversalLimits::new(
        MUTATION_MAXIMUM_VISITED_RESOURCES,
        MUTATION_MAXIMUM_QUEUED_WORK_ITEMS,
        MUTATION_MAXIMUM_DEPTH,
    );

struct AsterDavMutationPort<'a> {
    dav_fs: &'a backend::AsterDavFs,
    request_head: &'a DavRequestHead,
    credentials: &'a DavMutationCredentials,
    http_headers: &'a http::HeaderMap,
    /// The folders this MOVE created, by the id of the source folder each stands for. The last
    /// step of a collection names only its source.
    created: std::sync::Mutex<std::collections::HashMap<i64, backend::CreatedCollection>>,
}

impl AsterDavMutationPort<'_> {
    /// The last step of a moved collection: its row replaces the folder this MOVE created for it,
    /// or goes to the trash when that is not possible.
    async fn finish_moved_collection(
        &self,
        source: &aster_forge_webdav::DavPath,
    ) -> Result<backend::KeptRow, backend::AsterDavMutationError> {
        let created = match self.dav_fs.folder_id_for_write(source).await {
            Some(source_id) => self
                .created
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&source_id),
            None => None,
        };
        match created {
            Some(created) => {
                self.dav_fs
                    .keep_moved_row(source, &created, self.conditions())
                    .await
            }
            None => Ok(backend::KeptRow::No),
        }
    }

    fn conditions(&self) -> backend::DavMutationConditions<'_> {
        backend::DavMutationConditions {
            credentials: self.credentials,
            http_headers: self.http_headers,
            http_method: self.request_head.method,
            http_target: &self.request_head.target,
        }
    }
}

impl DavMutationPort for AsterDavMutationPort<'_> {
    async fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
    ) -> Result<DavTreeTransferOutcome, DavMutationStepError> {
        let affected_path = transfer.destination.clone();
        match self.dav_fs.transfer_tree(transfer, self.conditions()).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(mutation_step_error(self.dav_fs, affected_path, error).await),
        }
    }

    async fn execute(&self, command: DavMutationCommand) -> Result<(), DavMutationStepError> {
        aster_forge_db::pause_point!("webdav_mutation.before_step");
        let affected_path = command.affected_path().clone();
        let conditions = self.conditions();
        let result = match command.step {
            DavMutationStepKind::CopyFile => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(affected_path));
                };
                self.dav_fs
                    .copy_file_with_locks(
                        &command.source,
                        destination,
                        command.overwrite,
                        conditions,
                    )
                    .await
            }
            DavMutationStepKind::MoveFile => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(affected_path));
                };
                self.dav_fs
                    .move_with_locks(&command.source, destination, command.overwrite, conditions)
                    .await
            }
            DavMutationStepKind::PrepareCollection => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(affected_path));
                };
                self.dav_fs
                    .prepare_collection_with_locks(
                        &command.source,
                        destination,
                        command.operation,
                        command.overwrite,
                        conditions,
                    )
                    .await
                    .map(|created| {
                        if let Some(created) = created {
                            self.created
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .insert(created.source_id, created);
                        }
                    })
            }
            DavMutationStepKind::DeleteFile => {
                self.dav_fs
                    .delete_with_locks(
                        &command.source,
                        backend::DeleteTarget::File,
                        command.operation,
                        command.role,
                        conditions,
                    )
                    .await
            }
            DavMutationStepKind::DeleteCollection => {
                let kept = match (command.operation, command.role) {
                    (DavMutationOperation::Move, DavMutationTargetRole::Source) => {
                        self.finish_moved_collection(&command.source).await
                    }
                    _ => Ok(backend::KeptRow::No),
                };
                match kept {
                    Ok(backend::KeptRow::Yes) => Ok(()),
                    Ok(backend::KeptRow::No) => {
                        self.dav_fs
                            .delete_with_locks(
                                &command.source,
                                backend::DeleteTarget::EmptyCollection,
                                command.operation,
                                command.role,
                                conditions,
                            )
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(mutation_step_error(self.dav_fs, affected_path, error).await),
        }
    }
}

/// The step failure for `error`, or the lock that refused, which needs a lookup to name.
fn step_failure(
    affected_path: aster_forge_webdav::DavPath,
    error: backend::AsterDavMutationError,
) -> Result<DavMutationStepError, crate::errors::BlockingLockFact> {
    Ok(match error {
        backend::AsterDavMutationError::FileSystem(error) => {
            let backend_error = error.into();
            DavMutationStepError::from_backend(affected_path, &backend_error)
        }
        backend::AsterDavMutationError::Locked(fact) => return Err(fact),
        backend::AsterDavMutationError::Conflict => DavMutationStepError::from_backend(
            affected_path,
            &DavBackendError::new(DavBackendErrorKind::Conflict),
        ),
        backend::AsterDavMutationError::PreconditionFailed => {
            DavMutationStepError::status(affected_path, StatusCode::PRECONDITION_FAILED.as_u16())
        }
        backend::AsterDavMutationError::Backend => DavMutationStepError::backend(affected_path),
    })
}

async fn mutation_step_error(
    dav_fs: &backend::AsterDavFs,
    affected_path: aster_forge_webdav::DavPath,
    error: backend::AsterDavMutationError,
) -> DavMutationStepError {
    match step_failure(affected_path.clone(), error) {
        Ok(failure) => failure,
        Err(fact) => match dav_fs.locked_write_error(fact).await {
            DavWriteError::Locked(refusal) => DavMutationStepError::locked(affected_path, refusal),
            DavWriteError::PreconditionFailed => DavMutationStepError::status(
                affected_path,
                StatusCode::PRECONDITION_FAILED.as_u16(),
            ),
            DavWriteError::Backend(error) => {
                DavMutationStepError::from_backend(affected_path, &error)
            }
        },
    }
}

/// The response to a lock check that refused, before or in the writing transaction.
fn write_error(prefix: &str, error: &DavWriteError) -> HttpResponse {
    aster_forge_webdav::actix::into_response(write_error_response(prefix, error))
}

const fn mutation_executor_limits() -> DavMutationExecutorLimits {
    DavMutationExecutorLimits::new(
        DavTraversalLimits::new(
            MUTATION_MAXIMUM_VISITED_RESOURCES,
            MUTATION_MAXIMUM_QUEUED_WORK_ITEMS,
            MUTATION_MAXIMUM_FAILURES,
            Some(MUTATION_MAXIMUM_DEPTH),
        ),
        MUTATION_DIRECTORY_LIMITS,
        MUTATION_DIRECTORY_PAGE_ENTRIES,
        MUTATION_MAXIMUM_VISITED_RESOURCES,
    )
}

fn enforce_http_conditionals(
    headers: &actix_web::http::header::HeaderMap,
    method: DavMethod,
    metadata: &dyn DavMetaData,
) -> Result<Option<DavResponse>, aster_forge_webdav::DavConditionalPlanError> {
    let last_modified = metadata.modified().ok();
    let etag = metadata.etag();
    let headers = aster_forge_webdav::actix::convert_header_map(headers)?;
    let plan = aster_forge_webdav::plan_http_conditionals(
        method,
        &headers,
        DavConditionalResource {
            exists: true,
            etag: etag.as_deref(),
            last_modified,
        },
    )?;
    let status = match plan.outcome {
        DavConditionalOutcome::Proceed => return Ok(None),
        DavConditionalOutcome::NotModified => http::StatusCode::NOT_MODIFIED,
        DavConditionalOutcome::PreconditionFailed => http::StatusCode::PRECONDITION_FAILED,
    };
    let mut response = DavResponse::empty(status);
    response.headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    plan.apply_response_headers(status, &mut response.headers);
    Ok(Some(response))
}

pub(crate) async fn handle_mkcol(
    request_head: &DavRequestHead,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    system_file_policy: &system_file::SystemFileBlockPolicy,
) -> HttpResponse {
    let path = request_head.target.clone();
    let relative = path.as_str().to_owned();
    if let Err(error) = validate_collection_create_target(&relative) {
        return aster_forge_webdav::actix::into_response(mutation_plan_error_response(error));
    }
    if let Err(error) = ensure_system_file_name_allowed(system_file_policy, &relative) {
        return error.into_response();
    }

    if let Err(response) = aster_forge_webdav::enforce_parent_collection(dav_fs, &path).await {
        return aster_forge_webdav::actix::parent_collection_error_response(response);
    }
    let credentials = match resolve_mutation_credentials(
        request_head,
        dav_fs.principal(),
        dav_fs,
        lock_system,
        prefix,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return crate::webdav::if_evaluation_error_response(error),
    };
    // MKCOL creates its target, so only the parent's locks apply.
    if let Err(error) =
        aster_forge_webdav::enforce_parent_unlocked(lock_system, &path, &credentials).await
    {
        return write_error(prefix, &error);
    }

    match dav_fs.create_dir(&path, credentials).await {
        Ok(()) => match collection_created_response(prefix, &path) {
            Ok(response) => aster_forge_webdav::actix::into_response(response),
            Err(_) => responses::empty(StatusCode::INTERNAL_SERVER_ERROR),
        },
        // RFC 4918 §9.3.1: an existing resource is 405, a missing parent 409.
        Err(DavWriteError::Backend(DavBackendError {
            kind: DavBackendErrorKind::AlreadyExists,
        })) => aster_forge_webdav::actix::into_response(mutation_plan_error_response(
            DavMutationPlanError::MethodNotAllowed,
        )),
        Err(DavWriteError::Backend(DavBackendError {
            kind: DavBackendErrorKind::NotFound,
        })) => aster_forge_webdav::actix::into_response(mutation_plan_error_response(
            DavMutationPlanError::Conflict,
        )),
        Err(error) => write_error(prefix, &error),
    }
}

pub(crate) async fn handle_delete(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    http_headers: &http::HeaderMap,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
) -> HttpResponse {
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let path = request_head.target.clone();

    let meta = match dav_fs.metadata_for_write(&path).await {
        Ok(meta) => meta,
        Err(err) => return fs_error_response(err),
    };
    let resource_kind = if meta.is_dir() {
        DavResourceKind::Collection
    } else {
        DavResourceKind::File
    };
    if let Err(error) = validate_delete_target(resource_kind, depth) {
        return aster_forge_webdav::actix::into_response(mutation_plan_error_response(error));
    }
    match enforce_http_conditionals(req.headers(), DavMethod::Delete, &meta) {
        Ok(None) => {}
        Ok(Some(response)) => return aster_forge_webdav::actix::into_response(response),
        Err(error) => {
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::conditional_plan_error_response(&error),
            );
        }
    }
    let credentials = match resolve_mutation_credentials(
        request_head,
        dav_fs.principal(),
        dav_fs,
        lock_system,
        prefix,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return crate::webdav::if_evaluation_error_response(error),
    };
    // The resource with everything below it, and its parent, are two targets.
    let lock_depth = match resource_kind {
        DavResourceKind::Collection => DavTreeDepth::Infinity,
        DavResourceKind::File => DavTreeDepth::Zero,
    };
    let checked =
        match aster_forge_webdav::enforce_unlocked(lock_system, &path, lock_depth, &credentials)
            .await
        {
            Ok(()) => {
                aster_forge_webdav::enforce_parent_unlocked(lock_system, &path, &credentials).await
            }
            Err(error) => Err(error),
        };
    if let Err(error) = checked {
        return write_error(prefix, &error);
    }

    let conditions = backend::DavMutationConditions {
        credentials: &credentials,
        http_headers,
        http_method: request_head.method,
        http_target: &request_head.target,
    };
    aster_forge_db::pause_point!("webdav_delete.before_transaction");
    match dav_fs
        .delete_with_locks(
            &path,
            if meta.is_dir() {
                backend::DeleteTarget::CollectionTree
            } else {
                backend::DeleteTarget::File
            },
            DavMutationOperation::Delete,
            DavMutationTargetRole::Source,
            conditions,
        )
        .await
    {
        Ok(()) => responses::empty(StatusCode::NO_CONTENT),
        Err(error) => delete_mutation_error_response(dav_fs, prefix, error).await,
    }
}

/// The DELETE response for `error`, or the lock that refused, which needs a lookup to name.
fn delete_failure_response(
    error: backend::AsterDavMutationError,
) -> Result<HttpResponse, crate::errors::BlockingLockFact> {
    Ok(match error {
        backend::AsterDavMutationError::FileSystem(error) => fs_error_response(error),
        backend::AsterDavMutationError::Locked(fact) => return Err(fact),
        backend::AsterDavMutationError::Conflict => responses::empty(StatusCode::CONFLICT),
        backend::AsterDavMutationError::PreconditionFailed => responses::precondition_failed(),
        backend::AsterDavMutationError::Backend => {
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    })
}

async fn delete_mutation_error_response(
    dav_fs: &backend::AsterDavFs,
    prefix: &str,
    error: backend::AsterDavMutationError,
) -> HttpResponse {
    match delete_failure_response(error) {
        Ok(response) => response,
        Err(fact) => write_error(prefix, &dav_fs.locked_write_error(fact).await),
    }
}

pub(crate) async fn handle_copy_move(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    http_headers: &http::HeaderMap,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    system_file_policy: &system_file::SystemFileBlockPolicy,
) -> HttpResponse {
    let is_move = request_head.method == DavMethod::Move;
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let source = request_head.target.clone();
    let source_relative = source.as_str().to_owned();

    let Some(destination) = request_head.destination.as_ref() else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let destination_relative = destination.relative.clone();
    let destination = destination.path.clone();
    if let Err(error) = ensure_system_file_name_allowed(system_file_policy, &destination_relative) {
        return error.into_response();
    }
    if let Err(response) = aster_forge_webdav::enforce_parent_collection(dav_fs, &destination).await
    {
        return aster_forge_webdav::actix::parent_collection_error_response(response);
    }

    let source_meta: Box<dyn DavMetaData> = if matches!(
        crate::webdav::deltav::classify_reserved_path(&source),
        crate::webdav::deltav::ReservedDeltavPath::Version(_)
    ) {
        match DavFileSystem::metadata(dav_fs, &source).await {
            Ok(meta) => meta,
            Err(err) => return fs_error_response(err),
        }
    } else {
        match dav_fs.metadata_for_write(&source).await {
            Ok(meta) => Box::new(meta),
            Err(err) => return fs_error_response(err),
        }
    };
    match enforce_http_conditionals(req.headers(), request_head.method, source_meta.as_ref()) {
        Ok(None) => {}
        Ok(Some(response)) => return aster_forge_webdav::actix::into_response(response),
        Err(error) => {
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::conditional_plan_error_response(&error),
            );
        }
    }
    let credentials = match resolve_mutation_credentials(
        request_head,
        dav_fs.principal(),
        dav_fs,
        lock_system,
        prefix,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return crate::webdav::if_evaluation_error_response(error),
    };
    let source_kind = if source_meta.is_dir() {
        DavResourceKind::Collection
    } else {
        DavResourceKind::File
    };
    if is_move {
        // A MOVE changes its source and the source's parent. Locks on members are not checked
        // here: the transfer reports them for each member, in a 207 that names it, and moves the
        // rest (RFC 4918 §9.9.2).
        let checked = match aster_forge_webdav::enforce_unlocked(
            lock_system,
            &source,
            DavTreeDepth::Zero,
            &credentials,
        )
        .await
        {
            Ok(()) => {
                aster_forge_webdav::enforce_parent_unlocked(lock_system, &source, &credentials)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = checked {
            return write_error(prefix, &error);
        }
    }

    let destination_meta = match dav_fs.metadata_for_write(&destination).await {
        Ok(meta) => Some(meta),
        Err(FsError::NotFound) => None,
        Err(err) => return fs_error_response(err),
    };
    // A MOVE onto the source under another spelling is a rename in place: the destination counts
    // as unmapped (AsterDrive#856). The backend confirms it by identity in its transaction.
    let renames_in_place = is_move
        && destination_meta.is_some()
        && dav_fs.same_resource_for_write(&source, &destination).await;
    let destination_meta = destination_meta.filter(|_| !renames_in_place);
    // Forge's planner tells a destination that contains the source from the path text alone, and
    // answers 412 for `Overwrite: F` before the step's identity check can refuse it. Another
    // spelling of the source's folder gets that 403 here, as the text does.
    if destination_meta.is_some() {
        match dav_fs
            .destination_contains_source_for_write(&source, &destination)
            .await
        {
            Ok(false) => {}
            Ok(true) => return fs_error_response(FsError::Forbidden),
            Err(error) => return fs_error_response(error),
        }
    }
    let destination_exists = destination_meta.is_some();
    let overwrite = request_head.overwrite;
    let destination_kind = destination_meta.as_ref().map(|meta| {
        if meta.is_dir() {
            DavResourceKind::Collection
        } else {
            DavResourceKind::File
        }
    });
    let method = if is_move {
        DavCopyMoveMethod::Move
    } else {
        DavCopyMoveMethod::Copy
    };
    let plan = match plan_copy_move_request(
        method,
        depth,
        source_kind,
        destination_kind,
        &source_relative,
        &destination_relative,
        overwrite,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            return aster_forge_webdav::actix::into_response(mutation_plan_error_response(error));
        }
    };
    // An existing destination and its parent are two more targets. Its members are the transfer's
    // to check, like those of the source (§9.8.3).
    let checked = match destination_kind {
        Some(_) => {
            aster_forge_webdav::enforce_unlocked(
                lock_system,
                &destination,
                DavTreeDepth::Zero,
                &credentials,
            )
            .await
        }
        None => Ok(()),
    };
    let checked = match checked {
        Ok(()) => {
            aster_forge_webdav::enforce_parent_unlocked(lock_system, &destination, &credentials)
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = checked {
        return write_error(prefix, &error);
    }

    let operation = if is_move {
        DavMutationOperation::Move
    } else {
        DavMutationOperation::Copy
    };
    let port = AsterDavMutationPort {
        dav_fs,
        request_head,
        credentials: &credentials,
        http_headers,
        created: Default::default(),
    };
    let enumerator = dav_fs.write_directory_enumerator();
    let outcome = execute_recursive_mutation(
        DavMutationRequest {
            operation,
            source,
            source_kind,
            destination: Some(destination),
            destination_kind,
            destination_existed: destination_exists,
            overwrite,
            depth: plan.depth,
        },
        &enumerator,
        &port,
        &DavNeverCancelled,
        mutation_executor_limits(),
    )
    .await;
    record_mutation_observations(&outcome);
    match mutation_outcome_response(prefix, &outcome, Default::default()) {
        Ok(response) => aster_forge_webdav::actix::into_response(response),
        Err(error) => {
            tracing::warn!(error = %error, "failed to compose WebDAV COPY/MOVE response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn record_mutation_observations(outcome: &aster_forge_webdav::DavMutationOutcome) {
    crate::webdav::observation::add_resources(outcome.progress.visited_resources);
    crate::webdav::observation::add_backend_calls(outcome.progress.completed_mutations);
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_webdav::DavPath;

    #[test]
    fn recursive_mutation_errors_map_to_protocol_statuses() {
        let affected_path = DavPath::new("/affected").unwrap();
        let fact = crate::errors::BlockingLockFact {
            lock_id: 7,
            refusal: crate::errors::LockRefusalKind::NotUsable,
        };
        assert_eq!(
            step_failure(
                affected_path.clone(),
                backend::AsterDavMutationError::Locked(fact)
            ),
            Err(fact)
        );
        let cases = [
            (
                backend::AsterDavMutationError::FileSystem(FsError::NotFound),
                DavMutationStepError::status(affected_path.clone(), StatusCode::NOT_FOUND.as_u16()),
            ),
            (
                backend::AsterDavMutationError::FileSystem(FsError::Forbidden),
                DavMutationStepError::status(affected_path.clone(), StatusCode::FORBIDDEN.as_u16()),
            ),
            (
                backend::AsterDavMutationError::Conflict,
                DavMutationStepError::status(affected_path.clone(), StatusCode::CONFLICT.as_u16()),
            ),
            (
                backend::AsterDavMutationError::PreconditionFailed,
                DavMutationStepError::status(
                    affected_path.clone(),
                    StatusCode::PRECONDITION_FAILED.as_u16(),
                ),
            ),
            (
                backend::AsterDavMutationError::Backend,
                DavMutationStepError::status(
                    affected_path.clone(),
                    StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                ),
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(step_failure(affected_path.clone(), error), Ok(expected));
        }
    }

    #[test]
    fn delete_mutation_errors_map_to_protocol_statuses() {
        let fact = crate::errors::BlockingLockFact {
            lock_id: 7,
            refusal: crate::errors::LockRefusalKind::TokenNotSubmitted,
        };
        assert!(matches!(
            delete_failure_response(backend::AsterDavMutationError::Locked(fact)),
            Err(found) if found == fact
        ));
        let cases = [
            (
                backend::AsterDavMutationError::FileSystem(FsError::NotFound),
                StatusCode::NOT_FOUND,
            ),
            (
                backend::AsterDavMutationError::FileSystem(FsError::Forbidden),
                StatusCode::FORBIDDEN,
            ),
            (
                backend::AsterDavMutationError::Conflict,
                StatusCode::CONFLICT,
            ),
            (
                backend::AsterDavMutationError::PreconditionFailed,
                StatusCode::PRECONDITION_FAILED,
            ),
            (
                backend::AsterDavMutationError::Backend,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(delete_failure_response(error).unwrap().status(), expected);
        }
    }
}
