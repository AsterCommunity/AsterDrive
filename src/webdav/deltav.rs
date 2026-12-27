//! AsterDrive RFC 3253 core resource adapter.

use actix_web::http::StatusCode;
use actix_web::{HttpRequest, HttpResponse};
use aster_drive_model::entities::{file_revision, file_revision_property};
use aster_forge_utils::http_validators;
use aster_forge_webdav::discovery::capability::{DavCapabilitySnapshot, DavVersioningState};
use aster_forge_webdav::discovery::extension::DavLiveProperty;
use aster_forge_webdav::methods::deltav::{
    DavExpandPropertyProvider, DavExpandPropertyValue, DavReportErrorResponsePolicy,
    DavReportLimits, DavReportPlanError, DavReportRequest, DavVersionControlPlan,
    DavVersionControlPort, DavVersionControlResult, DavVersionProperty, DavVersionPropertyResult,
    DavVersionReportItem, DavVersioningPrecondition, execute_expand_property,
    execute_version_control, expand_property_error_response, plan_report_request_with_limits,
    plan_version_control_request, report_plan_error_response, version_control_plan_error_response,
    version_control_response, version_tree_response, versioning_precondition_response,
};
use aster_forge_webdav::methods::lock::{enforce_unlocked, write_error_response};
use aster_forge_webdav::methods::traversal::DavCancellationToken;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavDownloadOpenError, DavLockSystem, DavMetaData,
    DavRequestResource,
};
use aster_forge_webdav::ports::credential::{DavPrincipal, resolve_mutation_credentials};
use aster_forge_webdav::wire::headers::{DavTreeDepth, enforce_if_header_with_backends};
use aster_forge_webdav::wire::multistatus::DavMultiStatusLimits;
use aster_forge_webdav::wire::request::{DavMethod, DavRequestHead};
use aster_forge_webdav::wire::response::{
    DavDownloadBody, DavDownloadMethod, DavDownloadPlanError, DavResponse, DavResponseBody,
    backend_error_response, if_evaluation_error_response, plan_download_response_with_multi_range,
};
use aster_forge_webdav::wire::xml::response::{dav_element, dav_text_element};
use aster_forge_webdav::wire::xml::{
    DavPropertyElement, DavRequestedProperty, DavXmlElement, DavXmlNode,
};
use std::collections::HashMap;
use std::time::Duration;

use crate::webdav::{
    backend::{self, AsterDavFs},
    handlers::transfer::MULTI_RANGE_POLICY,
    responses,
};

pub(crate) const DELTAV_NAMESPACE_PATH: &str = "/.asterdrive-deltav";
const VERSION_RESOURCE_PREFIX: &str = "/.asterdrive-deltav/versions/";
const REPORT_LIMITS: DavReportLimits = DavReportLimits {
    maximum_input_bytes: 1024 * 1024,
    maximum_xml_depth: 32,
    maximum_selection_depth: 16,
    maximum_selection_properties: 512,
    maximum_expansion_depth: 16,
    maximum_expanded_resources: 10_000,
    maximum_expanded_properties: 10_000,
    multistatus: DavMultiStatusLimits {
        maximum_output_bytes: 16 * 1024 * 1024,
        maximum_items: 10_000,
        maximum_properties_per_item: 512,
        chunk_bytes: 16 * 1024,
    },
};
const REPORT_MAXIMUM_DURATION: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReservedDeltavPath {
    Ordinary,
    Reserved,
    Version(String),
}

pub(crate) fn classify_reserved_path(path: &DavPath) -> ReservedDeltavPath {
    let value = path.as_str().trim_end_matches('/');
    if let Some(public_id) = value.strip_prefix(VERSION_RESOURCE_PREFIX)
        && !public_id.is_empty()
        && !public_id.contains('/')
        && uuid::Uuid::parse_str(public_id).is_ok()
    {
        return ReservedDeltavPath::Version(public_id.to_owned());
    }
    if value == DELTAV_NAMESPACE_PATH || value.starts_with(&format!("{DELTAV_NAMESPACE_PATH}/")) {
        ReservedDeltavPath::Reserved
    } else {
        ReservedDeltavPath::Ordinary
    }
}

pub(crate) fn version_resource_path(public_id: &str) -> String {
    format!("{VERSION_RESOURCE_PREFIX}{public_id}")
}

fn href_property(local_name: &str, hrefs: impl IntoIterator<Item = String>) -> DavXmlElement {
    let mut property = dav_element(local_name);
    property.children.extend(
        hrefs
            .into_iter()
            .map(|href| DavXmlNode::Element(dav_text_element("href", href))),
    );
    property
}

fn auto_version_property() -> DavXmlElement {
    let mut property = dav_element("auto-version");
    property
        .children
        .push(DavXmlNode::Element(dav_element("checkout-checkin")));
    property
}

pub(crate) fn live_extension_values(
    revision: &file_revision::Model,
    controlled: bool,
    prefix: &str,
) -> Vec<(DavLiveProperty, DavXmlElement)> {
    let mut values = vec![
        (
            DavLiveProperty::Comment,
            dav_text_element("comment", revision.comment.as_deref().unwrap_or("")),
        ),
        (
            DavLiveProperty::CreatorDisplayName,
            dav_text_element(
                "creator-displayname",
                revision.creator_display_name.as_deref().unwrap_or(""),
            ),
        ),
    ];
    if controlled {
        values.push((
            DavLiveProperty::CheckedIn,
            href_property(
                "checked-in",
                [crate::webdav::href_for_relative(
                    prefix,
                    &version_resource_path(&revision.public_id),
                )],
            ),
        ));
        values.push((DavLiveProperty::AutoVersion, auto_version_property()));
    }
    values
}

fn version_href(prefix: &str, revision: &file_revision::Model) -> String {
    crate::webdav::href_for_relative(prefix, &version_resource_path(&revision.public_id))
}

fn version_property_name(name: &str) -> DavRequestedProperty {
    DavRequestedProperty {
        name: name.to_owned(),
        prefix: Some("D".to_owned()),
        namespace: Some("DAV:".to_owned()),
    }
}

fn version_properties(
    revision: &file_revision::Model,
    revisions: &[file_revision::Model],
    snapshots: &[file_revision_property::Model],
    prefix: &str,
) -> Vec<DavVersionProperty> {
    let by_id = revisions
        .iter()
        .map(|candidate| (candidate.id, candidate))
        .collect::<HashMap<_, _>>();
    let predecessors = revision
        .predecessor_revision_id
        .and_then(|id| {
            by_id
                .get(&id)
                .map(|candidate| version_href(prefix, candidate))
        })
        .into_iter()
        .collect::<Vec<_>>();
    let successors = revisions
        .iter()
        .filter(|candidate| candidate.predecessor_revision_id == Some(revision.id))
        .map(|candidate| version_href(prefix, candidate))
        .collect::<Vec<_>>();
    let mut values = vec![
        DavVersionProperty::text(
            version_property_name("version-name"),
            revision.sequence.to_string(),
        ),
        DavVersionProperty::text(
            version_property_name("creator-displayname"),
            revision.creator_display_name.as_deref().unwrap_or(""),
        ),
        DavVersionProperty::text(
            version_property_name("comment"),
            revision.comment.as_deref().unwrap_or(""),
        ),
        DavVersionProperty::hrefs(version_property_name("predecessor-set"), predecessors),
        DavVersionProperty::hrefs(version_property_name("successor-set"), successors),
        DavVersionProperty::hrefs(version_property_name("checkout-set"), Vec::new()),
        DavVersionProperty::text(version_property_name("getetag"), revision.etag.clone()),
        DavVersionProperty::text(
            version_property_name("getcontentlength"),
            revision.logical_size.to_string(),
        ),
        DavVersionProperty::text(
            version_property_name("getcontenttype"),
            revision
                .mime_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
        ),
        DavVersionProperty::text(
            version_property_name("getlastmodified"),
            http_validators::try_format_http_date(revision.created_at.into()).unwrap_or_default(),
        ),
    ];
    values.extend(snapshots.iter().filter_map(|property| {
        let xml = property.xml_value.as_deref()?;
        let name = DavRequestedProperty {
            name: property.name.clone(),
            prefix: None,
            namespace: (!property.namespace.is_empty()).then(|| property.namespace.clone()),
        };
        let element: DavPropertyElement =
            match aster_forge_webdav::wire::xml::DavXmlFragment::from_stored(xml.as_bytes()) {
                Ok(fragment) => DavPropertyElement::Fragment(fragment),
                Err(_) => {
                    aster_forge_webdav::wire::xml::response::dav_property_text_element(&name, xml)
                        .into()
                }
            };
        Some(DavVersionProperty::value(name, element))
    }));
    values
}

pub(crate) async fn live_extension_values_for_path(
    filesystem: &AsterDavFs,
    path: &DavPath,
    prefix: &str,
) -> Result<Vec<(DavLiveProperty, DavXmlElement)>, DavBackendError> {
    let target = filesystem.deltav_history_target(path).await?;
    if let Some(revision) = target.selected_revision {
        let revisions = filesystem
            .deltav_revisions(
                &target.history,
                REPORT_LIMITS.multistatus.maximum_items as u64 + 1,
            )
            .await?;
        if revisions.len() > REPORT_LIMITS.multistatus.maximum_items {
            return Err(DavBackendError::new(DavBackendErrorKind::PayloadTooLarge));
        }
        let ids = revisions
            .iter()
            .map(|revision| revision.id)
            .collect::<Vec<_>>();
        let snapshots = filesystem.deltav_revision_properties(&ids).await?;
        return Ok(version_properties(
            &revision,
            &revisions,
            snapshots
                .get(&revision.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            prefix,
        )
        .into_iter()
        .filter_map(|property| {
            let live = match property.property.name.as_str() {
                "comment" => DavLiveProperty::Comment,
                "creator-displayname" => DavLiveProperty::CreatorDisplayName,
                "predecessor-set" => DavLiveProperty::PredecessorSet,
                "successor-set" => DavLiveProperty::SuccessorSet,
                "checkout-set" => DavLiveProperty::CheckoutSet,
                "version-name" => DavLiveProperty::VersionName,
                _ => return None,
            };
            match property.result {
                DavVersionPropertyResult::Value(DavPropertyElement::Element(element)) => {
                    Some((live, element))
                }
                DavVersionPropertyResult::Value(DavPropertyElement::Fragment(_))
                | DavVersionPropertyResult::Missing
                | DavVersionPropertyResult::BackendError(_) => None,
            }
        })
        .collect());
    }
    let revision = filesystem.deltav_current_revision(target.file.id).await?;
    Ok(live_extension_values(
        &revision,
        target.history.deltav_controlled_at.is_some(),
        prefix,
    ))
}

pub(crate) fn immutable_method_rejection(
    method: DavMethod,
    snapshot: &DavCapabilitySnapshot,
) -> Option<HttpResponse> {
    if snapshot.declaration().versioning.state != DavVersioningState::Version {
        return None;
    }
    let precondition = match method {
        DavMethod::Put | DavMethod::Proppatch => DavVersioningPrecondition::CannotModifyVersion,
        DavMethod::Move => DavVersioningPrecondition::CannotRenameVersion,
        DavMethod::Delete => DavVersioningPrecondition::NoVersionDelete,
        _ => return None,
    };
    Some(forge_response_result(versioning_precondition_response(
        snapshot,
        precondition,
    )))
}

struct DriveVersionControlPort<'a> {
    filesystem: &'a AsterDavFs,
    path: &'a DavPath,
}

impl DavVersionControlPort for DriveVersionControlPort<'_> {
    async fn version_control(
        &self,
        _plan: DavVersionControlPlan,
    ) -> Result<DavVersionControlResult, aster_forge_webdav::ports::backend::DavWriteError> {
        self.filesystem
            .activate_deltav(self.path)
            .await
            .map_err(aster_forge_webdav::ports::backend::DavWriteError::Backend)?;
        Ok(DavVersionControlResult {
            response_extensions: Vec::new(),
        })
    }
}

pub(crate) async fn handle_version_control<L: DavLockSystem<Target = backend::DriveDavTarget>>(
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, backend::DriveDavTarget>,
    filesystem: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    body: &[u8],
    snapshot: &DavCapabilitySnapshot,
    principal: DavPrincipal,
) -> HttpResponse {
    let path = request_head.target().clone();
    if let Err(error) =
        enforce_if_header_with_backends(filesystem, lock_system, resource, prefix).await
    {
        return forge_response(if_evaluation_error_response(&error));
    }
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, resource, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return forge_response(if_evaluation_error_response(&error)),
        };
    if let Err(error) = enforce_unlocked(
        lock_system,
        resource.target(),
        DavTreeDepth::Zero,
        &credentials,
    )
    .await
    {
        return forge_response(write_error_response(prefix, &error));
    }
    let plan = match plan_version_control_request(snapshot, body) {
        Ok(plan) => plan,
        Err(error) => {
            return forge_response_result(version_control_plan_error_response(snapshot, error));
        }
    };
    let port = DriveVersionControlPort {
        filesystem,
        path: &path,
    };
    match execute_version_control(&port, plan).await {
        Ok(result) => forge_response_result(version_control_response(result)),
        Err(error) => forge_response(write_error_response(prefix, &error)),
    }
}

struct ReportResponsePolicy;

impl DavReportErrorResponsePolicy for ReportResponsePolicy {
    fn unknown_type(&self, namespace: Option<&str>, name: &str) -> DavResponse {
        let mut response = DavResponse::bytes(
            http::StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown REPORT {namespace:?}:{name}"),
        );
        response.headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        response
    }

    fn not_available(
        &self,
        report: aster_forge_webdav::discovery::extension::DavReportType,
    ) -> DavResponse {
        let mut response = DavResponse::bytes(
            http::StatusCode::CONFLICT,
            format!("REPORT {} is not available", report.local_name()),
        );
        response.headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        response
    }
}

fn report_error_response(error: &DavReportPlanError) -> HttpResponse {
    match report_plan_error_response(error, &ReportResponsePolicy) {
        Ok(response) => aster_forge_webdav::transport::actix::into_response(response),
        Err(error) => {
            tracing::warn!(error = %error, "failed to build REPORT planning response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

struct HistoryExpandProvider {
    values: HashMap<String, Vec<DavVersionProperty>>,
}

impl DavExpandPropertyProvider for HistoryExpandProvider {
    async fn property(
        &self,
        href: &str,
        property: &DavRequestedProperty,
    ) -> Result<Option<DavExpandPropertyValue>, DavBackendError> {
        let Some(values) = self.values.get(href) else {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        };
        let Some(value) = values.iter().find(|candidate| {
            candidate.property.name == property.name
                && candidate.property.namespace == property.namespace
        }) else {
            return Ok(None);
        };
        match &value.result {
            DavVersionPropertyResult::Value(DavPropertyElement::Element(element)) => {
                if property.name.ends_with("-set") || property.name == "checked-in" {
                    let hrefs = element
                        .children
                        .iter()
                        .filter_map(|child| match child {
                            DavXmlNode::Element(element) if element.name == "href" => Some(
                                element
                                    .children
                                    .iter()
                                    .filter_map(|child| match child {
                                        DavXmlNode::Text(text) => Some(text.as_str()),
                                        _ => None,
                                    })
                                    .collect::<String>(),
                            ),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    Ok(Some(DavExpandPropertyValue::Hrefs(hrefs)))
                } else {
                    Ok(Some(DavExpandPropertyValue::Element(
                        DavPropertyElement::Element(element.clone()),
                    )))
                }
            }
            DavVersionPropertyResult::Value(fragment) => {
                Ok(Some(DavExpandPropertyValue::Element(fragment.clone())))
            }
            DavVersionPropertyResult::Missing => Ok(None),
            DavVersionPropertyResult::BackendError(kind) => Err(DavBackendError::new(*kind)),
        }
    }
}

fn report_items(
    revisions: &[file_revision::Model],
    properties: &HashMap<i64, Vec<file_revision_property::Model>>,
    prefix: &str,
) -> Vec<DavVersionReportItem> {
    revisions
        .iter()
        .map(|revision| DavVersionReportItem {
            href: version_href(prefix, revision),
            properties: version_properties(
                revision,
                revisions,
                properties
                    .get(&revision.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                prefix,
            ),
        })
        .collect()
}

async fn load_history_report(
    filesystem: &AsterDavFs,
    path: &DavPath,
    prefix: &str,
) -> Result<(Vec<DavVersionReportItem>, String, Vec<DavVersionProperty>), DavBackendError> {
    let target = filesystem.deltav_history_target(path).await?;
    let revisions = filesystem
        .deltav_revisions(
            &target.history,
            REPORT_LIMITS.multistatus.maximum_items as u64 + 1,
        )
        .await?;
    if revisions.len() > REPORT_LIMITS.multistatus.maximum_items {
        return Err(DavBackendError::new(DavBackendErrorKind::PayloadTooLarge));
    }
    let ids = revisions
        .iter()
        .map(|revision| revision.id)
        .collect::<Vec<_>>();
    let properties = filesystem.deltav_revision_properties(&ids).await?;
    let items = report_items(&revisions, &properties, prefix);
    let root_href = crate::webdav::href_for_dav_path(prefix, path);
    let mut root_values = match classify_reserved_path(path) {
        ReservedDeltavPath::Version(public_id) => items
            .iter()
            .find(|item| item.href.ends_with(&public_id))
            .map(|item| item.properties.clone())
            .unwrap_or_default(),
        ReservedDeltavPath::Ordinary | ReservedDeltavPath::Reserved => items
            .last()
            .map(|item| item.properties.clone())
            .unwrap_or_default(),
    };
    if matches!(classify_reserved_path(path), ReservedDeltavPath::Ordinary)
        && let Some(current) = items.last()
    {
        let mut checked_in = dav_element("checked-in");
        checked_in
            .children
            .push(DavXmlNode::Element(dav_text_element(
                "href",
                current.href.clone(),
            )));
        root_values.push(DavVersionProperty::value(
            version_property_name("checked-in"),
            checked_in,
        ));
        root_values.push(DavVersionProperty::value(
            version_property_name("auto-version"),
            auto_version_property(),
        ));
    }
    Ok((items, root_href, root_values))
}

pub(crate) async fn handle_report<L: DavLockSystem<Target = backend::DriveDavTarget>>(
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, backend::DriveDavTarget>,
    filesystem: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    body: &[u8],
    snapshot: &DavCapabilitySnapshot,
) -> HttpResponse {
    if let Err(error) =
        enforce_if_header_with_backends(filesystem, lock_system, resource, prefix).await
    {
        return forge_response(if_evaluation_error_response(&error));
    }
    let plan =
        match plan_report_request_with_limits(snapshot, body, request_head.depth, REPORT_LIMITS) {
            Ok(plan) => plan,
            Err(error) => return report_error_response(&error),
        };
    if let DavReportRequest::Other { report, .. } = &plan {
        return forge_response(ReportResponsePolicy.not_available(*report));
    }
    let (items, root_href, root_values) =
        match load_history_report(filesystem, request_head.target(), prefix).await {
            Ok(value) => value,
            Err(error) => return forge_response(backend_error_response(&error)),
        };
    match plan {
        DavReportRequest::VersionTree(request) => match version_tree_response(&request, items) {
            Ok(response) => forge_response(response),
            Err(error) => {
                tracing::warn!(error = %error, "DeltaV version-tree response exceeded limits");
                responses::empty(StatusCode::INSUFFICIENT_STORAGE)
            }
        },
        DavReportRequest::ExpandProperty(request) => {
            let values = items
                .iter()
                .map(|item| (item.href.clone(), item.properties.clone()))
                .chain(std::iter::once((root_href.clone(), root_values)))
                .collect::<HashMap<_, _>>();
            let provider = HistoryExpandProvider { values };
            let cancellation = DavCancellationToken::new();
            match tokio::time::timeout(
                REPORT_MAXIMUM_DURATION,
                execute_expand_property(
                    &provider,
                    &root_href,
                    &request,
                    REPORT_LIMITS,
                    &cancellation,
                ),
            )
            .await
            {
                Ok(Ok(response)) => forge_response(response),
                Ok(Err(error)) => match expand_property_error_response(&error) {
                    Ok(response) => forge_response(response),
                    Err(_) => responses::empty(StatusCode::INTERNAL_SERVER_ERROR),
                },
                Err(_) => {
                    cancellation.cancel();
                    responses::empty(StatusCode::SERVICE_UNAVAILABLE)
                }
            }
        }
        DavReportRequest::Other { report, .. } => {
            forge_response(ReportResponsePolicy.not_available(report))
        }
    }
}

pub(crate) async fn handle_version_get_head<L: DavLockSystem<Target = backend::DriveDavTarget>>(
    req: &HttpRequest,
    resource: &DavRequestResource<'_, backend::DriveDavTarget>,
    filesystem: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    head_only: bool,
) -> HttpResponse {
    let backend::DriveDavTargetState::DeltavRevision(target) = resource.target().state() else {
        return responses::empty(StatusCode::NOT_FOUND);
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let representation = match filesystem
        .representation_for_target(resource.target())
        .await
    {
        Ok(representation) => representation,
        Err(error) => return forge_response(backend_error_response(&error)),
    };
    if let Err(error) = crate::webdav::handlers::transfer::enforce_get_if(
        resource,
        &representation,
        filesystem,
        lock_system,
        prefix,
    )
    .await
    {
        return forge_response(if_evaluation_error_response(&error));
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
    let content_type = representation
        .content_type()
        .filter(|value| !value.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let downloaded = match plan_download_response_with_multi_range(
        &headers,
        method,
        representation,
        MULTI_RANGE_POLICY,
    ) {
        Ok(plan) => plan,
        Err(DavDownloadPlanError::Protocol(error)) => {
            return aster_forge_webdav::transport::actix::protocol_error_response(&error);
        }
        Err(DavDownloadPlanError::InvalidRepresentation) => {
            tracing::warn!(revision = %target.revision.public_id, "invalid immutable revision download metadata");
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let mut response = downloaded.response;
    crate::webdav::handlers::transfer::apply_browser_content_isolation(
        &mut response,
        &content_type,
    );
    response.headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    let served_ranges = match downloaded.download.body() {
        DavDownloadBody::Empty | DavDownloadBody::Full { .. } => 0,
        DavDownloadBody::Range(_) => 1,
        DavDownloadBody::Multipart(plan) => plan.segments().len(),
    };
    crate::webdav::observation::set_ranges(0, served_ranges);
    match downloaded.download.open().await {
        Ok(Some(opened)) => response.body = DavResponseBody::Stream(opened.stream),
        Ok(None) if head_only => {
            // Actix derives a zero Content-Length from an empty body at the real HTTP
            // boundary. A metadata-only stream preserves the representation length
            // selected by the Forge HEAD plan while still opening no storage stream.
            response.body = DavResponseBody::Stream(Box::pin(futures::stream::empty()));
        }
        Ok(None) => {}
        Err(DavDownloadOpenError::RepresentationGone) => {
            tracing::warn!(revision = %target.revision.public_id, "immutable revision disappeared before open");
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Err(DavDownloadOpenError::Backend(error)) => {
            return forge_response(backend_error_response(&error));
        }
        Err(DavDownloadOpenError::LengthMismatch { planned, opened }) => {
            tracing::warn!(planned, opened, "immutable revision download length drift");
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
    forge_response(response)
}

fn forge_response(response: DavResponse) -> HttpResponse {
    aster_forge_webdav::transport::actix::into_response(response)
}

fn forge_response_result<E: std::fmt::Debug>(response: Result<DavResponse, E>) -> HttpResponse {
    match response {
        Ok(response) => forge_response(response),
        Err(error) => {
            tracing::warn!(error = ?error, "failed to build DeltaV response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_namespace_only_accepts_opaque_version_urls() {
        let id = uuid::Uuid::new_v4().hyphenated().to_string();
        assert_eq!(
            classify_reserved_path(&DavPath::new(&version_resource_path(&id)).unwrap()),
            ReservedDeltavPath::Version(id)
        );
        assert_eq!(
            classify_reserved_path(
                &DavPath::new("/.asterdrive-deltav/versions/not-an-id").unwrap()
            ),
            ReservedDeltavPath::Reserved
        );
        assert_eq!(
            classify_reserved_path(&DavPath::new("/ordinary.txt").unwrap()),
            ReservedDeltavPath::Ordinary
        );
    }
}
