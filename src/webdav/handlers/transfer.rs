//! WebDAV GET/HEAD/PUT transfer handlers.

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavCapabilitySnapshot, DavDownloadBody,
    DavDownloadMethod, DavDownloadOpenError, DavDownloadPlan, DavDownloadPlanError, DavMetaData,
    DavMultiRangeLimits, DavMultiRangePolicy, DavPutResourceState, DavPutWritePlan,
    DavRangeLimitBehavior, DavRequestHead, DavResponse, DavResponseBody, DavWriteHandle,
    DavWriteOptions, plan_download_response_with_multi_range, plan_put_request,
    put_plan_error_response, put_success_response,
};
use futures::StreamExt;

use crate::webdav::{
    backend, ensure_system_file_name_allowed, fs_error_response, responses, system_file,
};
use aster_forge_webdav::{DavLockSystem, FsError};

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
    response: &mut aster_forge_webdav::DavResponse,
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

/// GET or HEAD of the request's resolved target: its current version, planned once and re-planned
/// once if that version is replaced before its bytes open. The `If` header is evaluated before
/// each selection, so a condition that held for the replaced version does not serve its
/// successor.
pub(crate) async fn handle_get_head(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    target: &backend::ResolvedTarget,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    method: DavDownloadMethod,
) -> HttpResponse {
    let path = target.path();
    let request_scheme = request_head.origin.scheme.as_str();
    let request_host = request_head.origin.host.as_str();

    serve_download(
        req,
        dav_fs,
        method,
        path.as_str(),
        || async {
            aster_forge_webdav::actix::enforce_if_header_with_backends(
                request_head.if_header.as_ref(),
                dav_fs,
                lock_system,
                path,
                prefix,
                request_scheme,
                request_host,
            )
            .await
            .map_err(|error| {
                DownloadSelectionError::Refused(crate::webdav::if_evaluation_error_response(error))
            })?;
            match dav_fs.representation_of(target).await {
                Ok(Some(representation)) => Ok(representation),
                // A collection has no representation to download.
                Ok(None) => Err(DavBackendError::new(DavBackendErrorKind::Unsupported).into()),
                Err(error) => Err(error.into()),
            }
        },
        apply_browser_content_isolation,
    )
    .await
}

/// Why no representation was selected for a download.
pub(crate) enum DownloadSelectionError {
    /// The backend failed or found nothing to serve.
    Backend(DavBackendError),
    /// A request condition refused the selection; the response says why.
    Refused(HttpResponse),
}

impl From<DavBackendError> for DownloadSelectionError {
    fn from(error: DavBackendError) -> Self {
        Self::Backend(error)
    }
}

/// Plans and opens one GET/HEAD response from a representation `resolve` selects.
///
/// The response's headers and its bytes come from that one version. If its bytes disappear
/// between the plan and the open, the version was replaced: it is resolved and planned once more,
/// so the preconditions, `If-Range` and `Range` apply to what is current. A second loss is a
/// storage fault (500), never 404. A selection `resolve` refuses answers with its own response.
pub(crate) async fn serve_download<'f, Resolve, Selected>(
    req: &HttpRequest,
    dav_fs: &'f backend::AsterDavFs,
    method: DavDownloadMethod,
    relative: &str,
    mut resolve: Resolve,
    decorate: impl Fn(&mut DavResponse, &str),
) -> HttpResponse
where
    Resolve: FnMut() -> Selected,
    Selected: std::future::Future<
            Output = Result<backend::AsterDavRepresentation<'f>, DownloadSelectionError>,
        >,
{
    let headers = match aster_forge_webdav::actix::converted_headers(req.headers()) {
        Ok(headers) => headers,
        Err(error) => return aster_forge_webdav::actix::protocol_error_response(error),
    };
    for attempt in 0..2 {
        let representation = match resolve().await {
            Ok(representation) => representation,
            Err(DownloadSelectionError::Backend(error)) => {
                return aster_forge_webdav::actix::into_response(
                    aster_forge_webdav::backend_error_response(&error),
                );
            }
            Err(DownloadSelectionError::Refused(response)) => return response,
        };
        crate::webdav::observation::add_backend_call();
        crate::webdav::observation::add_resource();
        let content_type = representation
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_owned();
        let DavDownloadPlan {
            mut response,
            download,
        } = match plan_download_response_with_multi_range(
            &headers,
            method,
            representation,
            MULTI_RANGE_POLICY,
        ) {
            Ok(plan) => plan,
            Err(DavDownloadPlanError::Protocol(error)) => {
                return aster_forge_webdav::actix::protocol_error_response(error);
            }
            Err(DavDownloadPlanError::Backend(error)) => {
                return aster_forge_webdav::actix::into_response(
                    aster_forge_webdav::backend_error_response(&error),
                );
            }
            Err(DavDownloadPlanError::InvalidRepresentation) => {
                tracing::warn!(path = %relative, "invalid WebDAV download response metadata");
                return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        decorate(&mut response, &content_type);
        let served_ranges = match download.body() {
            DavDownloadBody::Empty | DavDownloadBody::Full { .. } => 0,
            DavDownloadBody::Range(_) => 1,
            DavDownloadBody::Multipart(plan) => plan.segments().len(),
        };
        crate::webdav::observation::set_ranges(requested_range_count(req), served_ranges);
        aster_forge_db::pause_point!("webdav_download.before_open");
        match download.open().await {
            Ok(Some(opened)) => {
                let stream: aster_forge_webdav::DavContentStream = if dav_fs.metrics().enabled() {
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
            }
            Ok(None) if method == DavDownloadMethod::Head => {
                // Actix derives a zero Content-Length from an empty body at the real HTTP
                // boundary. A metadata-only stream keeps the length the HEAD plan selected while
                // still opening no storage stream.
                response.body = DavResponseBody::Stream(Box::pin(futures::stream::empty()));
            }
            Ok(None) => {}
            Err(DavDownloadOpenError::RepresentationGone) if attempt == 0 => continue,
            Err(DavDownloadOpenError::RepresentationGone) => {
                tracing::warn!(path = %relative, "WebDAV download lost its representation twice");
                return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
            }
            Err(DavDownloadOpenError::Backend(error)) => {
                return aster_forge_webdav::actix::into_response(
                    aster_forge_webdav::backend_error_response(&error),
                );
            }
            Err(DavDownloadOpenError::LengthMismatch { planned, opened }) => {
                tracing::warn!(path = %relative, planned, opened, "WebDAV download length contract drift");
                return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
        return aster_forge_webdav::actix::into_response(response);
    }
    responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The WebDAV PUT adapter receives the parsed protocol context and product-owned write dependencies explicitly."
)]
pub(crate) async fn handle_put(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    dav_fs: &backend::AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    system_file_policy: &system_file::SystemFileBlockPolicy,
    payload: &mut web::Payload,
    capabilities: &DavCapabilitySnapshot,
) -> HttpResponse {
    let path = request_head.target.clone();
    let relative = path.as_str().to_owned();
    if let Err(error) = ensure_system_file_name_allowed(system_file_policy, &relative) {
        return error.into_response();
    }
    let target_meta = match dav_fs.metadata_for_write(&path).await {
        Ok(meta) => Some(meta),
        Err(FsError::NotFound) => None,
        Err(err) => return fs_error_response(err),
    };
    let headers = match aster_forge_webdav::actix::converted_headers(req.headers()) {
        Ok(headers) => headers,
        Err(error) => return aster_forge_webdav::actix::protocol_error_response(error),
    };
    let target_is_collection = target_meta.as_ref().is_some_and(|meta| meta.is_dir());
    let target_etag = target_meta.as_ref().and_then(|meta| meta.etag());
    let target_last_modified = match target_meta.as_ref() {
        Some(meta) => match meta.modified() {
            Ok(modified) => Some(modified),
            Err(error) => return fs_error_response(error),
        },
        None => None,
    };
    let resource_state = if target_is_collection {
        DavPutResourceState::Collection
    } else if target_meta.is_some() {
        DavPutResourceState::File {
            etag: target_etag.as_deref(),
            last_modified: target_last_modified,
        }
    } else {
        DavPutResourceState::Missing
    };
    let plan = match plan_put_request(capabilities, &headers, resource_state) {
        Ok(plan) => plan,
        Err(error) => {
            return aster_forge_webdav::actix::into_response(put_plan_error_response(
                capabilities,
                &error,
            ));
        }
    };
    let has_write_precondition = headers.contains_key(http::header::IF_MATCH)
        || headers.contains_key(http::header::IF_UNMODIFIED_SINCE)
        || headers.contains_key(http::header::IF_NONE_MATCH);
    let file_precondition = has_write_precondition.then(|| {
        target_meta
            .as_ref()
            .and_then(|metadata| metadata.file_model())
            .map_or(
                crate::services::workspace::storage::FileWritePrecondition::Missing,
                crate::services::workspace::storage::FileWritePrecondition::existing,
            )
    });

    let credentials = match aster_forge_webdav::resolve_mutation_credentials(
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
    // An existing resource is the target; a new one changes only its parent.
    let checked = if plan.resource_existed {
        aster_forge_webdav::enforce_unlocked(
            lock_system,
            &path,
            aster_forge_webdav::DavTreeDepth::Zero,
            &credentials,
        )
        .await
    } else {
        aster_forge_webdav::enforce_parent_unlocked(lock_system, &path, &credentials).await
    };
    if let Err(error) = checked {
        return aster_forge_webdav::actix::into_response(aster_forge_webdav::write_error_response(
            prefix, &error,
        ));
    }

    let DavPutWritePlan::Replace { mode } = plan.write else {
        return responses::bad_request_text("Partial WebDAV writes are disabled");
    };
    aster_forge_db::pause_point!("webdav_put.before_open");
    let mut writer = match dav_fs
        .open_write_with_precondition(
            &path,
            mode,
            DavWriteOptions {
                expected_length: plan.content_length_hint,
                checksum: None,
                credentials,
            },
            file_precondition,
        )
        .await
    {
        Ok(writer) => writer,
        Err(error) => {
            tracing::warn!(path = %relative, error = %error, "WebDAV PUT open failed");
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::write_error_response(prefix, &error),
            );
        }
    };

    let mut transfer = aster_drive_metrics::TransferGuard::new(
        dav_fs.metrics().clone(),
        aster_drive_metrics::TransferLabels {
            direction: aster_drive_metrics::TransferDirection::Ingress,
            source: aster_drive_metrics::TransferSource::Webdav,
            mode: aster_drive_metrics::TransferMode::Stream,
        },
    );
    while let Some(chunk) = payload.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(_) => {
                transfer.finish(aster_drive_metrics::TransferOutcome::Failure);
                if let Err(error) = writer.abort().await {
                    tracing::warn!(path = %relative, error = %error, "WebDAV PUT abort after body read failure failed");
                }
                return responses::request_body_read_error();
            }
        };
        crate::webdav::observation::add_bytes_received(chunk.len());
        transfer.bytes(chunk.len() as u64);
        if let Err(error) = writer.write_bytes(chunk).await {
            transfer.finish(aster_drive_metrics::TransferOutcome::Failure);
            tracing::warn!(path = %relative, error = %error, "WebDAV PUT write failed");
            if let Err(abort_error) = writer.abort().await {
                tracing::warn!(path = %relative, error = %abort_error, "WebDAV PUT abort after write failure failed");
            }
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::backend_error_response(&error),
            );
        }
    }

    aster_forge_db::pause_point!("webdav_put.before_finish");
    if let Err(error) = writer.finish().await {
        transfer.finish(aster_drive_metrics::TransferOutcome::Failure);
        tracing::warn!(path = %relative, error = %error, "WebDAV PUT finish failed");
        return aster_forge_webdav::actix::into_response(aster_forge_webdav::write_error_response(
            prefix, &error,
        ));
    }

    transfer.finish(aster_drive_metrics::TransferOutcome::Success);
    match put_success_response(&plan, prefix, &path) {
        Ok(response) => aster_forge_webdav::actix::into_response(response),
        Err(_) => responses::empty(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn requested_range_count(req: &HttpRequest) -> usize {
    req.headers()
        .get(actix_web::http::header::RANGE)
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
