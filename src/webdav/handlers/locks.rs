//! WebDAV LOCK / UNLOCK handlers.
//!
//! Both evaluate the request's `If` header once and pass the resulting credentials to Forge, which
//! decides who may create, refresh or remove a lock.

use std::time::Duration;

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse};
use aster_forge_webdav::{
    DavLockAcquireRequest, DavLockError, DavLockPlan, DavLockPlanError, DavLockPreflightError,
    DavLockSystem, DavPath, DavRequestHead, DavResponse, DavWriteError, DavXmlError, FsError,
    lock_acquire_conflict_response, lock_acquire_success_response, lock_forbidden_response,
    lock_limit_response, lock_refresh_success_response, lock_xml_error_response, plan_lock_request,
    refresh_lock, refresh_token_mismatch_response, resolve_mutation_credentials, unlock,
    unlock_success_response, unlock_token_mismatch_response, write_error_response,
};

use crate::webdav::{backend, responses};

const MAX_LOCK_DURATION_SECS: u64 = 604_800;

/// Lock lifecycle changes are refused up front at this filesystem's authorization ceiling, so a
/// denial answers 403 (RFC 4918 §8.1: authorization errors first) instead of a token mismatch.
async fn authorize_lock_management(dav_fs: &backend::AsterDavFs) -> Option<HttpResponse> {
    match dav_fs
        .authorize_workspace_operation(
            crate::services::workspace::scope::WorkspaceOperation::ManageLock,
        )
        .await
    {
        Ok(()) => None,
        Err(crate::errors::AsterError::AuthForbidden(_)) => Some(
            aster_forge_webdav::actix::into_response(lock_forbidden_response()),
        ),
        Err(error) => {
            tracing::warn!(error = %error, "WebDAV lock authorization failed");
            Some(responses::empty(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

/// The response to a lock failure that is the same for LOCK and UNLOCK.
fn lock_error_response(prefix: &str, path: &DavPath, error: DavLockError) -> HttpResponse {
    let response = match error {
        DavLockError::Conflict(lock) => {
            return into_xml_response(lock_acquire_conflict_response(prefix, &lock.path));
        }
        DavLockError::ParentLocked {
            lock_root,
            token_submitted,
        } => write_error_response(
            prefix,
            &DavWriteError::Locked {
                lock_root,
                token_submitted,
            },
        ),
        DavLockError::Forbidden => lock_forbidden_response(),
        DavLockError::LimitExceeded => lock_limit_response(),
        DavLockError::ParentMissing => DavResponse::empty(StatusCode::CONFLICT),
        DavLockError::NotFound => DavResponse::empty(StatusCode::NOT_FOUND),
        DavLockError::TokenMismatch | DavLockError::Backend => {
            tracing::warn!(path = %path.as_str(), "WebDAV lock request failed in the backend");
            DavResponse::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    };
    aster_forge_webdav::actix::into_response(response)
}

pub(crate) async fn handle_lock(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    body: &[u8],
) -> HttpResponse {
    let path = request_head.target.clone();
    let headers = match aster_forge_webdav::actix::converted_headers(req.headers()) {
        Ok(headers) => headers,
        Err(error) => return aster_forge_webdav::actix::protocol_error_response(error),
    };
    let principal = dav_fs.principal();
    let plan = match plan_lock_request(
        &headers,
        body,
        request_head,
        &principal,
        Duration::from_secs(MAX_LOCK_DURATION_SECS),
    ) {
        Ok(plan) => plan,
        Err(DavLockPlanError::AnonymousPrincipal) => {
            return aster_forge_webdav::actix::into_response(lock_forbidden_response());
        }
        Err(DavLockPlanError::Protocol(error)) => {
            return aster_forge_webdav::actix::protocol_error_response(error);
        }
        Err(DavLockPlanError::Xml(error)) => {
            return into_xml_response(lock_xml_error_response(error));
        }
    };
    if let Some(response) = authorize_lock_management(dav_fs).await {
        return response;
    }
    // Both forms of LOCK evaluate `If`: a false header is 412 (RFC 4918 §10.4.3).
    let credentials =
        match resolve_mutation_credentials(request_head, principal, dav_fs, lock_system, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return crate::webdav::if_evaluation_error_response(error),
        };

    match plan {
        DavLockPlan::Refresh { token, timeout } => {
            match refresh_lock(lock_system, &path, &token, Some(timeout), &credentials).await {
                Ok(lock) => into_xml_response(lock_refresh_success_response(&lock, prefix)),
                Err(DavLockError::TokenMismatch) => {
                    into_xml_response(refresh_token_mismatch_response())
                }
                Err(error) => lock_error_response(prefix, &path, error),
            }
        }
        DavLockPlan::Acquire {
            owner,
            timeout,
            shared,
            deep,
        } => {
            if let Err(error) = lock_system.prepare_lock(&path).await {
                return match error {
                    DavLockPreflightError::LimitExceeded => {
                        aster_forge_webdav::actix::into_response(lock_limit_response())
                    }
                    DavLockPreflightError::GeneralFailure => {
                        responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
                    }
                };
            }
            // A lock on an unmapped URL creates a resource, which changes the parent only.
            match dav_fs.metadata_for_write(&path).await {
                Ok(_) => {}
                Err(FsError::NotFound) => {
                    if let Err(error) = aster_forge_webdav::enforce_parent_unlocked(
                        lock_system,
                        &path,
                        &credentials,
                    )
                    .await
                    {
                        return aster_forge_webdav::actix::into_response(write_error_response(
                            prefix, &error,
                        ));
                    }
                }
                Err(error) => {
                    return aster_forge_webdav::actix::into_response(
                        aster_forge_webdav::backend_error_response(&error.into()),
                    );
                }
            }
            let request = match DavLockAcquireRequest::new(
                &path,
                owner.as_ref(),
                Some(timeout),
                shared,
                deep,
                credentials,
            ) {
                Ok(request) => request,
                Err(error) => return lock_error_response(prefix, &path, error),
            };
            match lock_system.lock(request).await {
                Ok(result) => into_xml_response(lock_acquire_success_response(
                    &result.lock,
                    prefix,
                    result.resource_existed,
                )),
                Err(error) => lock_error_response(prefix, &path, error),
            }
        }
    }
}

pub(crate) async fn handle_unlock(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
) -> HttpResponse {
    if let Some(response) = authorize_lock_management(dav_fs).await {
        return response;
    }
    let path = request_head.target.clone();
    let headers = match aster_forge_webdav::actix::converted_headers(req.headers()) {
        Ok(headers) => headers,
        Err(error) => return aster_forge_webdav::actix::protocol_error_response(error),
    };
    let token = match aster_forge_webdav::parse_lock_token_header(&headers) {
        Ok(token) => token,
        Err(error) => return aster_forge_webdav::actix::protocol_error_response(error),
    };
    // UNLOCK evaluates `If` like every method that changes a lock.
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

    match unlock(lock_system, &path, &token, &credentials).await {
        Ok(()) => aster_forge_webdav::actix::into_response(unlock_success_response()),
        Err(DavLockError::TokenMismatch) => into_xml_response(unlock_token_mismatch_response()),
        Err(error) => lock_error_response(prefix, &path, error),
    }
}

fn into_xml_response(response: Result<DavResponse, DavXmlError>) -> HttpResponse {
    match response {
        Ok(response) => aster_forge_webdav::actix::into_response(response),
        Err(_) => responses::empty(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
