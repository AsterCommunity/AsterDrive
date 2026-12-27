//! WebDAV resource mutation handlers: DELETE, COPY, MOVE.

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse};
use aster_forge_webdav::discovery::capability::DavCapabilitySnapshot;
use aster_forge_webdav::methods::deltav::{
    plan_versioning_method, versioning_precondition_response,
};
use aster_forge_webdav::methods::mutation::{
    DavMutationCommand, DavMutationExecutorLimits, DavMutationOperation, DavMutationPort,
    DavMutationRequest, DavMutationStepError, DavMutationStepKind, DavMutationTargetRole,
    DavTreeTransfer, DavTreeTransferOutcome, execute_recursive_mutation, mutation_outcome_response,
};
use aster_forge_webdav::methods::resource::{
    DavCopyMoveMethod, DavMutationPlanError, enforce_parent_collection,
    mutation_plan_error_response, parent_collection_error_response, plan_copy_move_request,
    resolve_parent, validate_delete_target,
};
use aster_forge_webdav::methods::traversal::{
    DavDirectoryPageLimits, DavNeverCancelled, DavTraversalLimits,
};

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::methods::conditional::{
    DavConditionalOutcome, DavConditionalResource, plan_http_conditionals,
};
use aster_forge_webdav::methods::lock::{
    enforce_parent_unlocked, enforce_unlocked, write_error_response,
};
use aster_forge_webdav::ports::backend::{
    DavFileSystem, DavLockSystem, DavMetaData, DavRequestResource, DavResolve, DavResourceKind,
};
use aster_forge_webdav::ports::credential::{DavPrincipal, resolve_mutation_credentials};
use aster_forge_webdav::wire::headers::{DavOverwrite, DavTreeDepth};
use aster_forge_webdav::wire::multistatus::DavMultiStatusLimits;
use aster_forge_webdav::wire::request::{DavMethod, DavRequestHead};
use aster_forge_webdav::wire::response::{
    DavResponse, backend_error_response, conditional_plan_error_response,
    if_evaluation_error_response,
};

use crate::services::files::folder::FolderTreeTraversalLimits;
use crate::webdav::backend::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, DriveDavTarget, DriveDavTargetState,
    to_backend_error,
};
use crate::webdav::{ensure_system_file_name_allowed, responses, system_file};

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
    dav_fs: &'a AsterDavFs,
    conditions: DavMutationConditions<'a>,
}

impl DavMutationPort for AsterDavMutationPort<'_> {
    async fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
    ) -> Result<DavTreeTransferOutcome, DavMutationStepError> {
        self.dav_fs
            .transfer_tree_with_locks(transfer, self.conditions)
            .await
            .map_err(|error| mutation_step_error(DavMutationTargetRole::Destination, error))
    }

    async fn execute(&self, command: DavMutationCommand) -> Result<(), DavMutationStepError> {
        let role = command.role;
        let result = match command.step {
            DavMutationStepKind::CopyFile => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(role));
                };
                self.dav_fs
                    .copy_file_with_locks(&command.source, destination, self.conditions)
                    .await
            }
            DavMutationStepKind::MoveFile => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(role));
                };
                self.dav_fs
                    .move_with_locks(&command.source, destination, self.conditions)
                    .await
            }
            DavMutationStepKind::PrepareCollection => {
                let Some(destination) = command.destination.as_ref() else {
                    return Err(DavMutationStepError::backend(role));
                };
                self.dav_fs
                    .prepare_collection_with_locks(
                        &command.source,
                        destination,
                        command.operation,
                        self.conditions,
                    )
                    .await
            }
            DavMutationStepKind::DeleteFile => {
                self.dav_fs
                    .delete_with_locks(
                        &command.source,
                        false,
                        command.operation,
                        role,
                        self.conditions,
                    )
                    .await
            }
            DavMutationStepKind::DeleteCollection => {
                self.dav_fs
                    .delete_with_locks(
                        &command.source,
                        true,
                        command.operation,
                        role,
                        self.conditions,
                    )
                    .await
            }
        };
        result.map_err(|error| mutation_step_error(role, error))
    }
}

fn mutation_step_error(
    role: DavMutationTargetRole,
    error: AsterDavMutationError,
) -> DavMutationStepError {
    match error {
        AsterDavMutationError::FileSystem(error) => {
            DavMutationStepError::from_backend(role, &error)
        }
        AsterDavMutationError::Locked(refusal) => DavMutationStepError::Locked(refusal),
        AsterDavMutationError::Conflict => {
            DavMutationStepError::status(role, StatusCode::CONFLICT.as_u16())
        }
        AsterDavMutationError::PreconditionFailed => {
            DavMutationStepError::status(role, StatusCode::PRECONDITION_FAILED.as_u16())
        }
        AsterDavMutationError::Backend => DavMutationStepError::backend(role),
    }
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

fn forge_response(response: DavResponse) -> HttpResponse {
    aster_forge_webdav::transport::actix::into_response(response)
}

fn versioning_precondition_failure(
    capability_snapshot: &DavCapabilitySnapshot,
    method: DavMethod,
) -> Option<HttpResponse> {
    let error = plan_versioning_method(capability_snapshot, method).err()?;
    match versioning_precondition_response(capability_snapshot, error) {
        Ok(response) => Some(forge_response(response)),
        Err(error) => {
            tracing::warn!(error = ?error, "failed to compose WebDAV versioning precondition response");
            Some(responses::empty(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

fn conditional_response(
    plan: &aster_forge_webdav::methods::conditional::DavConditionalPlan,
    method: &DavMethod,
) -> Option<HttpResponse> {
    let status = match plan.outcome {
        DavConditionalOutcome::Proceed => return None,
        DavConditionalOutcome::NotModified
            if matches!(method, DavMethod::Get | DavMethod::Head) =>
        {
            http::StatusCode::NOT_MODIFIED
        }
        DavConditionalOutcome::NotModified | DavConditionalOutcome::PreconditionFailed => {
            http::StatusCode::PRECONDITION_FAILED
        }
    };
    let mut response = DavResponse::empty(status);
    response.headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    plan.apply_response_headers(status, &mut response.headers);
    Some(forge_response(response))
}

#[expect(
    clippy::result_large_err,
    reason = "the error is the prebuilt WebDAV protocol response returned as-is; boxing it would allocate on a path that answers the request immediately"
)]
fn resolve_http_headers(req: &HttpRequest) -> Result<http::HeaderMap, HttpResponse> {
    aster_forge_webdav::transport::actix::convert_header_map(req.headers())
        .map_err(|error| aster_forge_webdav::transport::actix::protocol_error_response(&error))
}

fn resource_kind(meta: &impl DavMetaData) -> DavResourceKind {
    if meta.is_dir() {
        DavResourceKind::Collection
    } else {
        DavResourceKind::File
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "delete binds the request, resource, filesystem, lock system, prefix, capability snapshot, principal and response state"
)]
pub(crate) async fn handle_delete<L: DavLockSystem<Target = DriveDavTarget>>(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    capability_snapshot: &DavCapabilitySnapshot,
    principal: DavPrincipal,
) -> HttpResponse {
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let path = request_head.target().clone();
    let headers = match resolve_http_headers(req) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    if let Err(error) = dav_fs
        .authorize_workspace_operation(
            crate::services::workspace::scope::WorkspaceOperation::Delete,
        )
        .await
    {
        return forge_response(backend_error_response(&to_backend_error(error)));
    }
    let meta = match dav_fs.metadata(resource.target()).await {
        Ok(meta) => meta,
        Err(error) => return forge_response(backend_error_response(&error)),
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let kind = resource_kind(&meta);
    if let Err(error) = validate_delete_target(kind, depth) {
        return forge_response(mutation_plan_error_response(error));
    }
    if let Some(response) = versioning_precondition_failure(capability_snapshot, DavMethod::Delete)
    {
        return response;
    }
    let credentials = match resolve_mutation_credentials(
        principal,
        dav_fs,
        lock_system,
        resource,
        prefix,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return forge_response(if_evaluation_error_response(&error)),
    };
    let conditional = match plan_http_conditionals(
        DavMethod::Delete,
        &headers,
        DavConditionalResource {
            existence: Existence::Exists,
            etag: meta.etag().as_ref(),
            last_modified: meta.modified(),
        },
    ) {
        Ok(plan) => plan,
        Err(error) => return forge_response(conditional_plan_error_response(&error)),
    };
    if let Some(response) = conditional_response(&conditional, &DavMethod::Delete) {
        return response;
    }
    let check_depth = if kind == DavResourceKind::Collection {
        DavTreeDepth::Infinity
    } else {
        DavTreeDepth::Zero
    };
    if let Err(error) =
        enforce_unlocked(lock_system, resource.target(), check_depth, &credentials).await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    let parent = match resolve_parent(dav_fs, resource.target()).await {
        Ok(parent) => parent,
        Err(error) => return forge_response(backend_error_response(&error.into())),
    };
    if let Err(error) = enforce_parent_unlocked(lock_system, &parent, &credentials).await {
        return forge_response(write_error_response(prefix, &error));
    }
    if let Err(error) = dav_fs.ensure_trash_purge_allows_mutation().await {
        return forge_response(backend_error_response(&error));
    }
    let submitted_tokens = dav_fs.submitted_lock_tokens();
    let port = AsterDavMutationPort {
        dav_fs,
        conditions: DavMutationConditions {
            submitted_tokens,
            credentials: &credentials,
        },
    };
    let request = DavMutationRequest {
        operation: DavMutationOperation::Delete,
        source: path,
        source_kind: kind,
        destination: None,
        destination_kind: None,
        destination_before: Existence::Exists,
        overwrite: DavOverwrite::Allowed,
        depth: check_depth,
    };
    let outcome = execute_recursive_mutation(
        request,
        dav_fs,
        &port,
        &DavNeverCancelled,
        mutation_executor_limits(),
    )
    .await;
    record_mutation_observations(&outcome);
    match mutation_outcome_response(prefix, &outcome, DavMultiStatusLimits::default()) {
        Ok(response) => forge_response(response),
        Err(error) => {
            tracing::warn!(error = %error, "failed to compose WebDAV DELETE response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "copy and move bind the request, resource, filesystem, lock system, prefix, system-file policy, capability snapshot and principal"
)]
pub(crate) async fn handle_copy_move<L: DavLockSystem<Target = DriveDavTarget>>(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    system_file_policy: &system_file::SystemFileBlockPolicy,
    capability_snapshot: &DavCapabilitySnapshot,
    principal: DavPrincipal,
) -> HttpResponse {
    let is_move = request_head.method == DavMethod::Move;
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let source = request_head.target().clone();
    let source_relative = source.as_str().to_owned();
    let Some(destination_header) = request_head.destination.as_ref() else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let destination_relative = destination_header.relative.clone();
    let destination = destination_header.path.clone();
    if let Err(error) = ensure_system_file_name_allowed(system_file_policy, &destination_relative) {
        return error.into_response();
    }
    let headers = match resolve_http_headers(req) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    if let Err(error) = dav_fs
        .authorize_workspace_operation(if is_move {
            crate::services::workspace::scope::WorkspaceOperation::Move
        } else {
            crate::services::workspace::scope::WorkspaceOperation::Copy
        })
        .await
    {
        return forge_response(backend_error_response(&to_backend_error(error)));
    }
    let source_meta = match dav_fs.metadata(resource.target()).await {
        Ok(meta) => meta,
        Err(error) => return forge_response(backend_error_response(&error)),
    };
    if let Some(response) =
        versioning_precondition_failure(capability_snapshot, request_head.method)
    {
        return response;
    }
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let credentials = match resolve_mutation_credentials(
        principal,
        dav_fs,
        lock_system,
        resource,
        prefix,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return forge_response(if_evaluation_error_response(&error)),
    };
    let conditional = match plan_http_conditionals(
        request_head.method,
        &headers,
        DavConditionalResource {
            existence: Existence::Exists,
            etag: source_meta.etag().as_ref(),
            last_modified: source_meta.modified(),
        },
    ) {
        Ok(plan) => plan,
        Err(error) => return forge_response(conditional_plan_error_response(&error)),
    };
    if let Some(response) = conditional_response(&conditional, &request_head.method) {
        return response;
    }
    let destination_target = match dav_fs.resolve(&destination).await {
        Ok(target) => target,
        Err(error) => {
            return forge_response(backend_error_response(&error.into()));
        }
    };
    let same_entity = match (resource.target().state(), destination_target.state()) {
        (
            DriveDavTargetState::File {
                file: source_file, ..
            },
            DriveDavTargetState::File {
                file: destination_file,
                ..
            },
        ) => source_file.id == destination_file.id,
        (
            DriveDavTargetState::Folder(source_folder),
            DriveDavTargetState::Folder(destination_folder),
        ) => source_folder.id == destination_folder.id,
        _ => false,
    };
    let (destination_kind, destination_before) = match destination_target.state() {
        DriveDavTargetState::Root => {
            return forge_response(mutation_plan_error_response(
                DavMutationPlanError::Forbidden,
            ));
        }
        DriveDavTargetState::Folder(_) => (Some(DavResourceKind::Collection), Existence::Exists),
        DriveDavTargetState::File { .. } => (Some(DavResourceKind::File), Existence::Exists),
        DriveDavTargetState::DeltavRevision(_) => (Some(DavResourceKind::File), Existence::Exists),
        DriveDavTargetState::Unmapped => (None, Existence::Missing),
    };
    // A MOVE whose destination resolves to the source itself under another spelling
    // (case or Unicode form) is an in-place rename: the destination counts as unmapped, so
    // `Overwrite: F` is accepted and the response is 201 (RFC 4918 §9.9.4, §10.6).
    let (destination_kind, destination_before) = if is_move && same_entity {
        (None, Existence::Missing)
    } else {
        (destination_kind, destination_before)
    };
    let source_kind = resource_kind(&source_meta);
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
        request_head.overwrite,
    ) {
        Ok(plan) => plan,
        Err(error) => return forge_response(mutation_plan_error_response(error)),
    };
    let source_parent = match resolve_parent(dav_fs, resource.target()).await {
        Ok(parent) => parent,
        Err(error) => return forge_response(backend_error_response(&error.into())),
    };
    let destination_parent = match resolve_parent(dav_fs, &destination_target).await {
        Ok(parent) => parent,
        Err(error) => return forge_response(backend_error_response(&error.into())),
    };
    if let Err(error) = enforce_parent_collection(dav_fs, &destination_parent).await {
        return forge_response(parent_collection_error_response(&error));
    }
    if is_move
        && let Err(error) = enforce_unlocked(
            lock_system,
            resource.target(),
            DavTreeDepth::Zero,
            &credentials,
        )
        .await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    if is_move
        && let Err(error) = enforce_parent_unlocked(lock_system, &source_parent, &credentials).await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    if destination_before == Existence::Exists
        && let Err(error) = enforce_unlocked(
            lock_system,
            &destination_target,
            DavTreeDepth::Zero,
            &credentials,
        )
        .await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    if let Err(error) =
        enforce_parent_unlocked(lock_system, &destination_parent, &credentials).await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    let operation = if is_move {
        DavMutationOperation::Move
    } else {
        DavMutationOperation::Copy
    };
    let submitted_tokens = dav_fs.submitted_lock_tokens();
    let port = AsterDavMutationPort {
        dav_fs,
        conditions: DavMutationConditions {
            submitted_tokens,
            credentials: &credentials,
        },
    };
    let request = DavMutationRequest {
        operation,
        source,
        source_kind,
        destination: Some(destination),
        destination_kind,
        destination_before,
        overwrite: request_head.overwrite,
        depth: plan.depth,
    };
    let outcome = execute_recursive_mutation(
        request,
        dav_fs,
        &port,
        &DavNeverCancelled,
        mutation_executor_limits(),
    )
    .await;
    record_mutation_observations(&outcome);
    match mutation_outcome_response(prefix, &outcome, DavMultiStatusLimits::default()) {
        Ok(response) => forge_response(response),
        Err(error) => {
            tracing::warn!(error = %error, "failed to compose WebDAV COPY/MOVE response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn record_mutation_observations(
    outcome: &aster_forge_webdav::methods::mutation::DavMutationOutcome,
) {
    crate::webdav::observation::add_resources(outcome.progress.visited_resources);
    crate::webdav::observation::add_backend_calls(outcome.progress.completed_mutations);
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};

    #[test]
    fn recursive_mutation_errors_map_to_protocol_statuses() {
        let role = DavMutationTargetRole::Destination;
        let cases = [
            (
                AsterDavMutationError::FileSystem(DavBackendError::new(
                    DavBackendErrorKind::NotFound,
                )),
                DavMutationStepError::status(role, StatusCode::NOT_FOUND.as_u16()),
            ),
            (
                AsterDavMutationError::FileSystem(DavBackendError::new(
                    DavBackendErrorKind::Forbidden,
                )),
                DavMutationStepError::status(role, StatusCode::FORBIDDEN.as_u16()),
            ),
            (
                AsterDavMutationError::Conflict,
                DavMutationStepError::status(role, StatusCode::CONFLICT.as_u16()),
            ),
            (
                AsterDavMutationError::PreconditionFailed,
                DavMutationStepError::status(role, StatusCode::PRECONDITION_FAILED.as_u16()),
            ),
            (
                AsterDavMutationError::Backend,
                DavMutationStepError::status(role, StatusCode::INTERNAL_SERVER_ERROR.as_u16()),
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(mutation_step_error(role, error), expected);
        }
    }
}
