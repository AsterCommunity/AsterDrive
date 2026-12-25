//! WebDAV GET/HEAD/PUT transfer handlers.

use std::cell::RefCell;
use std::rc::Rc;

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse, web};
use futures::StreamExt;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavDownloadOpenError, DavIfResourceState,
    DavIfStateResolver, DavLockSystem, DavRepresentation, DavRequestResource, DavResolve,
    DavResolveError, DavTarget,
};
use aster_forge_webdav::wire::headers::{DavIfEvaluationError, enforce_if_header};
use aster_forge_webdav::wire::request::DavRequestHead;
use aster_forge_webdav::discovery::capability::DavCapabilitySnapshot;
use aster_forge_webdav::ports::credential::DavPrincipal;
use aster_forge_webdav::wire::response::{
    DavDownloadMethod, DavMultiRangeLimits, DavMultiRangePolicy, DavRangeLimitBehavior,
    DavResponseBody, if_evaluation_error_response, plan_download_response_with_multi_range,
};

use crate::webdav::backend::{AsterDavFs, AsterDavRepresentation, DriveDavTarget};
use crate::webdav::responses;

const MULTI_RANGE_MAXIMUM_HEADER_BYTES: usize = 8 * 1024;
const MULTI_RANGE_MAXIMUM_RAW_RANGES: usize = 16;
const MULTI_RANGE_MAXIMUM_SEGMENTS: usize = 8;
const MULTI_RANGE_MAXIMUM_AGGREGATE_BYTES: u64 = 64 * 1024 * 1024;
const MULTI_RANGE_MAXIMUM_BACKEND_OPENS: usize = 8;
const MULTI_RANGE_COALESCE_GAP_BYTES: u64 = 80;
pub(crate) const MULTI_RANGE_POLICY: DavMultiRangePolicy = DavMultiRangePolicy::new(
    DavMultiRangeLimits::new(
        MULTI_RANGE_MAXIMUM_HEADER_BYTES,
        MULTI_RANGE_MAXIMUM_RAW_RANGES,
        MULTI_RANGE_MAXIMUM_SEGMENTS,
        MULTI_RANGE_MAXIMUM_AGGREGATE_BYTES,
        MULTI_RANGE_MAXIMUM_BACKEND_OPENS,
    ),
    MULTI_RANGE_COALESCE_GAP_BYTES,
    DavRangeLimitBehavior::IgnoreRange,
);

/// WebDAV transports untrusted file bytes on the application origin. Browsers can navigate a
/// successful GET outside an image/Office viewer, so enforce the file product's active-document
/// policy on the actual representation response, including HEAD, Range and 304. Bytes, MIME,
/// validators and dispositions stay intact for WebDAV clients. This does not sandbox configured
/// embed/WOPI applications: their host pages and protocol JSON use separate response paths.
pub(crate) fn apply_browser_content_isolation(
    response: &mut aster_forge_webdav::wire::response::DavResponse,
    content_type: &str,
) {
    response.headers.insert(
        http::header::X_CONTENT_TYPE_OPTIONS,
        http::HeaderValue::from_static("nosniff"),
    );
    if crate::services::files::file::requires_inline_sandbox(content_type) {
        response.headers.insert(
            http::header::CONTENT_SECURITY_POLICY,
            http::HeaderValue::from_static(crate::services::files::file::inline_sandbox_csp()),
        );
    }
}

/// Evaluates a WebDAV `If` header against the representation GET/HEAD already selected, so the
/// entity tag and the bytes of the response come from one lookup (RFC 4918 §10.4.3, RFC 9110
/// §8.8.1).
pub(crate) struct RepresentationIfResolver<'a, L> {
    filesystem: &'a AsterDavFs,
    lock_system: &'a L,
    representation: &'a AsterDavRepresentation,
    target_path: &'a DavPath,
}

impl<'a, L> RepresentationIfResolver<'a, L> {
    pub(crate) const fn new(
        filesystem: &'a AsterDavFs,
        lock_system: &'a L,
        representation: &'a AsterDavRepresentation,
        target_path: &'a DavPath,
    ) -> Self {
        Self {
            filesystem,
            lock_system,
            representation,
            target_path,
        }
    }
}

impl<L> DavResolve for RepresentationIfResolver<'_, L> {
    type Target = DriveDavTarget;

    async fn resolve(&self, path: &DavPath) -> Result<DriveDavTarget, DavResolveError> {
        self.filesystem.resolve(path).await
    }
}

impl<L: DavLockSystem<Target = DriveDavTarget>> DavIfStateResolver for RepresentationIfResolver<'_, L> {
    async fn resolve_if_state(
        &self,
        target: &DriveDavTarget,
    ) -> Result<DavIfResourceState, DavBackendError> {
        let etag = if target.path() == self.target_path {
            self.representation.etag()
        } else {
            match self.filesystem.metadata(target).await {
                Ok(metadata) => metadata.etag(),
                Err(error) if error.kind == DavBackendErrorKind::NotFound => None,
                Err(error) => return Err(error),
            }
        };
        let now = self.lock_system.now()?;
        let lock_tokens = self
            .lock_system
            .discover(target)
            .await?
            .into_iter()
            .filter(|lock| lock.timeout_at.is_none_or(|timeout_at| timeout_at > now))
            .map(|lock| lock.token)
            .collect();
        Ok(DavIfResourceState { etag, lock_tokens })
    }
}

pub(crate) async fn enforce_get_if<L: DavLockSystem<Target = DriveDavTarget>>(
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    representation: &AsterDavRepresentation,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
) -> Result<(), DavIfEvaluationError> {
    let resolver = RepresentationIfResolver::new(
        dav_fs,
        lock_system,
        representation,
        resource.target().path(),
    );
    enforce_if_header(&resolver, resource, prefix).await
}

enum DownloadAttempt {
    Response(aster_forge_webdav::wire::response::DavResponse),
    Retry,
    Failed(HttpResponse),
}

pub(crate) async fn handle_get_head<L: DavLockSystem<Target = DriveDavTarget>>(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    head_only: bool,
) -> HttpResponse {
    let headers = match aster_forge_webdav::transport::actix::convert_header_map(req.headers()) {
        Ok(headers) => headers,
        Err(error) => {
            return aster_forge_webdav::transport::actix::protocol_error_response(&error);
        }
    };
    let method = if head_only {
        DavDownloadMethod::Head
    } else {
        DavDownloadMethod::Get
    };
    let response = match open_planned_download(
        dav_fs,
        lock_system,
        request_head,
        resource,
        prefix,
        &headers,
        method,
        head_only,
    )
    .await
    {
        DownloadAttempt::Response(response) => response,
        DownloadAttempt::Retry => {
            // The selected version disappeared before its bytes could be opened;
            // resolve and plan once more against the resource that is current now.
            let target = match dav_fs.resolve(request_head.target()).await {
                Ok(target) => target,
                Err(error) => {
                    return aster_forge_webdav::transport::actix::into_response(
                        aster_forge_webdav::wire::response::backend_error_response(&error.into()),
                    );
                }
            };
            let resource = match DavRequestResource::bind(request_head, target) {
                Ok(resource) => resource,
                Err(_) => {
                    return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
                }
            };
            match open_planned_download(
                dav_fs,
                lock_system,
                request_head,
                &resource,
                prefix,
                &headers,
                method,
                head_only,
            )
            .await
            {
                DownloadAttempt::Response(response) => response,
                DownloadAttempt::Retry | DownloadAttempt::Failed(_) => {
                    return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
        }
        DownloadAttempt::Failed(response) => return response,
    };
    let mut response = response;
    let content_type = response
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    apply_browser_content_isolation(&mut response, &content_type);
    aster_forge_webdav::transport::actix::into_response(response)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Download planning takes the parsed request, resource, adapters, mount prefix and HTTP headers."
)]
async fn open_planned_download<L: DavLockSystem<Target = DriveDavTarget>>(
    dav_fs: &AsterDavFs,
    lock_system: &L,
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    prefix: &str,
    headers: &http::HeaderMap,
    method: DavDownloadMethod,
    head_only: bool,
) -> DownloadAttempt {
    let target = resource.target();
    let representation = match dav_fs.representation_for_target(target).await {
        Ok(representation) => representation,
        Err(error) => {
            return DownloadAttempt::Failed(aster_forge_webdav::transport::actix::into_response(
                aster_forge_webdav::wire::response::backend_error_response(&error),
            ));
        }
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    if let Err(error) =
        enforce_get_if(request_head, resource, &representation, dav_fs, lock_system, prefix)
            .await
    {
        return DownloadAttempt::Failed(aster_forge_webdav::transport::actix::into_response(
            if_evaluation_error_response(&error),
        ));
    }
    let downloaded = match plan_download_response_with_multi_range(
        headers,
        method,
        representation,
        MULTI_RANGE_POLICY,
    ) {
        Ok(plan) => plan,
        Err(aster_forge_webdav::wire::response::DavDownloadPlanError::Protocol(error)) => {
            return DownloadAttempt::Failed(
                aster_forge_webdav::transport::actix::protocol_error_response(&error),
            );
        }
        Err(aster_forge_webdav::wire::response::DavDownloadPlanError::InvalidRepresentation) => {
            tracing::warn!(path = %target.path(), "invalid WebDAV download response metadata");
            return DownloadAttempt::Failed(responses::empty(StatusCode::INTERNAL_SERVER_ERROR));
        }
    };
    let served_ranges = match downloaded.download.body() {
        aster_forge_webdav::wire::response::DavDownloadBody::Empty
        | aster_forge_webdav::wire::response::DavDownloadBody::Full { .. } => 0,
        aster_forge_webdav::wire::response::DavDownloadBody::Range(_) => 1,
        aster_forge_webdav::wire::response::DavDownloadBody::Multipart(plan) => {
            plan.segments().len()
        }
    };
    let requested_ranges = requested_range_count(headers);
    crate::webdav::observation::set_ranges(requested_ranges, served_ranges);

    let opened = match downloaded.download.open().await {
        Ok(opened) => opened,
        Err(DavDownloadOpenError::RepresentationGone) => {
            tracing::warn!(path = %target.path(), "WebDAV representation disappeared before open");
            return DownloadAttempt::Retry;
        }
        Err(DavDownloadOpenError::Backend(error)) => {
            return DownloadAttempt::Failed(aster_forge_webdav::transport::actix::into_response(
                aster_forge_webdav::wire::response::backend_error_response(&error),
            ));
        }
        Err(DavDownloadOpenError::LengthMismatch { planned, opened }) => {
            tracing::warn!(
                path = %target.path(),
                planned,
                opened,
                "WebDAV download length contract drift"
            );
            return DownloadAttempt::Failed(responses::empty(StatusCode::INTERNAL_SERVER_ERROR));
        }
    };
    let mut response = downloaded.response;
    if let Some(opened) = opened {
        let stream: aster_forge_webdav::ports::backend::DavContentStream =
            if dav_fs.metrics().enabled() {
                Box::pin(crate::storage::transfer_metrics::stream(
                    opened.stream,
                    dav_fs.metrics().clone(),
                    aster_drive_metrics::TransferLabels {
                        direction: aster_drive_metrics::TransferDirection::Egress,
                        source: aster_drive_metrics::TransferSource::Webdav,
                        mode: if served_ranges == 0 {
                            aster_drive_metrics::TransferMode::Stream
                        } else {
                            aster_drive_metrics::TransferMode::Range
                        },
                    },
                    Some(opened.expected_length),
                ))
            } else {
                opened.stream
            };
        response.body = DavResponseBody::Stream(stream);
    } else if head_only {
        response.body = DavResponseBody::Empty;
    }
    DownloadAttempt::Response(response)
}

/// Runs a PUT through Forge's method runner and observes the request body as it streams.
///
/// The ingress transfer metric starts on the first body chunk and completes with the status
/// Forge's runner produced: a write whose body reached the store still counts the bytes it
/// carried, even when the finalization refuses them.
#[expect(
    clippy::too_many_arguments,
    reason = "PUT planning takes the resolved resource, adapters, principal, capability snapshot and mount prefix."
)]
pub(crate) async fn handle_put<L: DavLockSystem<Target = DriveDavTarget>>(
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    principal: DavPrincipal,
    capability_snapshot: &DavCapabilitySnapshot,
    payload: &mut web::Payload,
    prefix: &str,
) -> HttpResponse {
    let metrics = dav_fs.metrics().clone();
    let metrics_enabled = metrics.enabled();
    let labels = aster_drive_metrics::TransferLabels {
        direction: aster_drive_metrics::TransferDirection::Ingress,
        source: aster_drive_metrics::TransferSource::Webdav,
        mode: aster_drive_metrics::TransferMode::Stream,
    };
    let guard = Rc::new(RefCell::new(None::<aster_drive_metrics::TransferGuard>));
    let observed = Rc::clone(&guard);
    let body = aster_forge_webdav::transport::actix::body_stream(payload).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            crate::webdav::observation::add_bytes_received(bytes.len());
            if metrics_enabled {
                let mut slot = observed.borrow_mut();
                let guard = slot.get_or_insert_with(|| {
                    aster_drive_metrics::TransferGuard::new(metrics.clone(), labels)
                });
                guard.bytes(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            }
        }
        chunk
    });
    let response = aster_forge_webdav::methods::put::put(
        dav_fs,
        lock_system,
        resource,
        principal,
        capability_snapshot,
        body,
        prefix,
    )
    .await;
    if let Some(guard) = guard.borrow_mut().as_mut() {
        let outcome = if response.status.as_u16() < 400 {
            aster_drive_metrics::TransferOutcome::Success
        } else {
            aster_drive_metrics::TransferOutcome::Failure
        };
        guard.finish(outcome);
    }
    aster_forge_webdav::transport::actix::into_response(response)
}

fn requested_range_count(headers: &http::HeaderMap) -> usize {
    headers
        .get(http::header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once('=').map(|(_, ranges)| ranges))
        .map(|ranges| {
            ranges
                .split(',')
                .filter(|range| !range.trim().is_empty())
                .count()
        })
        .unwrap_or(0)
}
