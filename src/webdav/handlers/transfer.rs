//! WebDAV GET/HEAD transfer handler.

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse};
use aster_forge_webdav::ports::backend::{DavDownloadOpenError, DavRepresentation};
use aster_forge_webdav::ports::backend::DavRequestResource;
use aster_forge_webdav::wire::headers::enforce_if_header_with_backends;
use aster_forge_webdav::wire::request::DavRequestHead;
use aster_forge_webdav::wire::response::{
    DavDownloadMethod, DavMultiRangeLimits, DavMultiRangePolicy, DavRangeLimitBehavior,
    DavResponseBody, if_evaluation_error_response, plan_download_response_with_multi_range,
};

use crate::webdav::backend::{AsterDavFs, DriveDavTarget};
use crate::webdav::responses;
use crate::webdav::backend::lock::DbLockSystem;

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

pub(crate) async fn handle_get_head(
    req: &HttpRequest,
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &DbLockSystem,
    prefix: &str,
    head_only: bool,
) -> HttpResponse {
    if let Err(error) =
        enforce_if_header_with_backends(dav_fs, lock_system, resource, prefix).await
    {
        return aster_forge_webdav::transport::actix::into_response(if_evaluation_error_response(
            &error,
        ));
    }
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
    let mut response = match open_planned_download(dav_fs, resource, &headers, method, head_only)
        .await
    {
        Ok(response) => response,
        Err(response) => return response,
    };
    let content_type = response
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    apply_browser_content_isolation(&mut response, &content_type);
    aster_forge_webdav::transport::actix::into_response(response)
}

async fn open_planned_download(
    dav_fs: &AsterDavFs,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    headers: &http::HeaderMap,
    method: DavDownloadMethod,
    head_only: bool,
) -> Result<aster_forge_webdav::wire::response::DavResponse, HttpResponse> {
    let target = resource.target();
    let representation = match dav_fs.representation_for_target(target).await {
        Ok(representation) => representation,
        Err(error) => {
            return Err(aster_forge_webdav::transport::actix::into_response(
                aster_forge_webdav::wire::response::backend_error_response(&error),
            ));
        }
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let downloaded = match plan_download_response_with_multi_range(
        headers,
        method,
        representation,
        MULTI_RANGE_POLICY,
    ) {
        Ok(plan) => plan,
        Err(aster_forge_webdav::wire::response::DavDownloadPlanError::Protocol(error)) => {
            return Err(aster_forge_webdav::transport::actix::protocol_error_response(
                &error,
            ));
        }
        Err(aster_forge_webdav::wire::response::DavDownloadPlanError::InvalidRepresentation) => {
            tracing::warn!(path = %target.path(), "invalid WebDAV download response metadata");
            return Err(responses::empty(StatusCode::INTERNAL_SERVER_ERROR));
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
            return Err(responses::empty(StatusCode::INTERNAL_SERVER_ERROR));
        }
        Err(DavDownloadOpenError::Backend(error)) => {
            return Err(aster_forge_webdav::transport::actix::into_response(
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
            return Err(responses::empty(StatusCode::INTERNAL_SERVER_ERROR));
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
    Ok(response)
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
