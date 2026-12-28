//! WebDAV PROPFIND / PROPPATCH handlers.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant, SystemTime};

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use aster_forge_webdav::discovery::capability::{DavResourceState, DavVersioningState};
use aster_forge_webdav::discovery::extension::DavLiveProperty;
use aster_forge_webdav::methods::lock::{enforce_unlocked, member_locks, write_error_response};
use aster_forge_webdav::methods::property::{
    DavActiveLocks, DavLivePropertyRequirements, DavLivePropertyValueSnapshot,
    DavPropertyMaterializationLimits, DavPropertyProtection, DavQuotaSnapshot,
    build_live_propfind_item, build_proppatch_item, live_property_protection,
    live_property_requirements, plan_atomic_proppatch, property_multistatus_response,
    propfind_finite_depth_response, propfind_xml_error_response, proppatch_xml_error_response,
};
use aster_forge_webdav::methods::traversal::{
    DavDirectoryPageLimits, DavDirectoryPageState, DavDirectoryReadError, read_next_directory_page,
};
use aster_forge_webdav::path::{
    DavPath, child_relative_path, display_name, href_for_dav_path, href_for_relative,
};
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavDirectoryEntry, DavFileSystem, DavLock, DavLockSystem,
    DavMetaData, DavProp, DavRequestResource,
};
use aster_forge_webdav::ports::credential::{DavPrincipal, resolve_mutation_credentials};
use aster_forge_webdav::wire::headers::{DavTreeDepth, Depth, enforce_if_header_with_backends};
use aster_forge_webdav::wire::multistatus::{
    DavMultiStatusLimits, DavMultiStatusSourceError, multistatus_stream_response_with_cancellation,
};
use aster_forge_webdav::wire::request::DavRequestHead;
use aster_forge_webdav::wire::response::{backend_error_response, if_evaluation_error_response};
use aster_forge_webdav::wire::xml::response::{DavMultiStatusItem, dav_property_name_element};
use aster_forge_webdav::wire::xml::{
    DavPropertyPatchAction, DavPropfindRequest, DavRequestedProperty, DavXmlElement,
    parse_propfind_request, parse_proppatch_request,
};
use futures::Stream;

use crate::db::repository::property_repo;
use crate::webdav::backend::{AsterDavFs, AsterDavMeta, DavMutationConditions, DriveDavTarget};
use crate::webdav::capability::DriveDavCapabilityProvider;
use crate::webdav::{deltav, responses};

const PROPFIND_PAGE_ENTRIES: usize = 256;
// Depth: 1 must include a response for every member (RFC 4918 §9.1), so the
// bounds are sized for large collections rather than cutting the response off.
const PROPFIND_MAXIMUM_PAGES: usize = 4_096;
const PROPFIND_MAXIMUM_RESOURCES: usize = 1_000_000;
const PROPFIND_MAXIMUM_OUTPUT_BYTES: usize = 512 * 1024 * 1024;
const PROPFIND_MAXIMUM_PROPERTIES_PER_RESOURCE: usize = 512;
const PROPFIND_CHUNK_BYTES: usize = 16 * 1024;
pub(crate) const PROPFIND_MAXIMUM_DURATION: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct PropfindDeadline {
    cancellation: aster_forge_webdav::methods::traversal::DavCancellationToken,
    deadline: tokio::time::Instant,
}

impl PropfindDeadline {
    fn new(maximum_duration: Duration) -> Self {
        let cancellation = aster_forge_webdav::methods::traversal::DavCancellationToken::new();
        if maximum_duration.is_zero() {
            cancellation.cancel();
        }
        Self {
            cancellation,
            deadline: tokio::time::Instant::now()
                .checked_add(maximum_duration)
                .unwrap_or_else(tokio::time::Instant::now),
        }
    }

    async fn run<F: Future>(&self, future: F) -> Result<F::Output, PropfindCancelled> {
        if self.cancellation.is_cancelled() {
            return Err(PropfindCancelled);
        }
        tokio::time::timeout_at(self.deadline, future)
            .await
            .map_err(|_| {
                self.cancellation.cancel();
                PropfindCancelled
            })
    }
}

#[derive(Debug)]
struct PropfindCancelled;

enum PropfindPreloadError {
    Cancelled,
    Backend(DavBackendError),
}

struct PropfindValues<'p> {
    metadata: AsterDavMeta,
    display_name: String,
    locks: Vec<DavLock>,
    now: SystemTime,
    prefix: &'p str,
    dead_properties: Vec<DavProp>,
    quota: Option<DavQuotaSnapshot>,
    extension_values: Vec<(DavLiveProperty, DavXmlElement)>,
}

impl DavLivePropertyValueSnapshot for PropfindValues<'_> {
    type Metadata = AsterDavMeta;

    fn metadata(&self) -> Option<&Self::Metadata> {
        Some(&self.metadata)
    }

    fn display_name(&self) -> Option<&str> {
        Some(&self.display_name)
    }

    fn active_locks(&self) -> DavActiveLocks<'_> {
        DavActiveLocks::new(&self.locks, self.now, self.prefix)
    }

    fn dead_properties(&self) -> &[DavProp] {
        &self.dead_properties
    }

    fn quota(&self) -> Option<DavQuotaSnapshot> {
        self.quota
    }

    fn extension_value(&self, property: DavLiveProperty) -> Option<&DavXmlElement> {
        self.extension_values
            .iter()
            .find_map(|(candidate, value)| (*candidate == property).then_some(value))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The handler receives the parsed protocol request, resolved product target, adapters and configured limits."
)]
pub(crate) async fn handle_propfind<L: DavLockSystem<Target = DriveDavTarget>>(
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    body: &[u8],
    capability_snapshot: &aster_forge_webdav::discovery::capability::DavCapabilitySnapshot,
    maximum_duration: Duration,
) -> HttpResponse {
    let deadline = PropfindDeadline::new(maximum_duration);
    match deadline
        .run(enforce_if_header_with_backends(
            dav_fs,
            lock_system,
            resource,
            prefix,
        ))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return force_response(if_evaluation_error_response(&error));
        }
        Err(_) => return propfind_deadline_response(maximum_duration),
    }
    let root_target = resource.target();
    let root_path = request_head.target().clone();
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let request_kind = match parse_propfind_request(body) {
        Ok(kind) => kind,
        Err(error) => return force_response_result(propfind_xml_error_response(error)),
    };

    let request_started_at = Instant::now();
    let metadata_started_at = Instant::now();
    let root_meta = match deadline.run(dav_fs.metadata(root_target)).await {
        Ok(Ok(meta)) => meta,
        Ok(Err(error)) => return force_response(backend_error_response(&error)),
        Err(_) => return propfind_deadline_response(maximum_duration),
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let metadata_elapsed_ms = metadata_started_at.elapsed().as_millis();
    if depth == Depth::Infinity && root_meta.is_dir() {
        return force_response_result(propfind_finite_depth_response());
    }
    let root_is_dir = root_meta.is_dir();

    let relative = root_path.as_str().to_owned();
    let requirements = live_property_requirements(capability_snapshot, &request_kind);
    let include_property_content = !matches!(request_kind, DavPropfindRequest::PropName);
    let quota = match load_quota(dav_fs, requirements, &deadline).await {
        Ok(quota) => quota,
        Err(PropfindPreloadError::Backend(error)) => {
            return force_response(backend_error_response(&error));
        }
        Err(PropfindPreloadError::Cancelled) => {
            return propfind_deadline_response(maximum_duration);
        }
    };
    let now = if requirements.locks {
        match lock_system.now() {
            Ok(now) => now,
            Err(error) => return force_response(backend_error_response(&error)),
        }
    } else {
        SystemTime::UNIX_EPOCH
    };
    let all_member_locks = if requirements.locks && depth == Depth::One && root_is_dir {
        match deadline.run(member_locks(lock_system, root_target)).await {
            Ok(Ok(locks)) => locks,
            Ok(Err(error)) => return force_response(backend_error_response(&error)),
            Err(_) => return propfind_deadline_response(maximum_duration),
        }
    } else if requirements.locks {
        match deadline.run(lock_system.discover(root_target)).await {
            Ok(Ok(mut locks)) => {
                locks.retain(|lock| lock.timeout_at.is_none_or(|timeout_at| timeout_at > now));
                locks
            }
            Ok(Err(error)) => return force_response(backend_error_response(&error)),
            Err(_) => return propfind_deadline_response(maximum_duration),
        }
    } else {
        Vec::new()
    };
    let root_locks = active_locks_for_path(&root_path, &all_member_locks);
    let preload_started_at = Instant::now();
    let mut root_dead_properties = match preload_dead_properties(
        dav_fs,
        std::slice::from_ref(&root_path),
        requirements,
        include_property_content,
        &deadline,
    )
    .await
    {
        Ok(properties) => properties,
        Err(PropfindPreloadError::Backend(error)) => {
            return force_response(backend_error_response(&error));
        }
        Err(PropfindPreloadError::Cancelled) => {
            return propfind_deadline_response(maximum_duration);
        }
    };
    let root_extension_values = if requirements.extension_values
        && capability_snapshot.declaration().resource == DavResourceState::File
    {
        match deltav::live_extension_values_for_path(dav_fs, &root_path, prefix).await {
            Ok(values) => values,
            Err(error) => return force_response(backend_error_response(&error)),
        }
    } else {
        Vec::new()
    };
    let root_values = PropfindValues {
        metadata: root_meta,
        display_name: display_name(&relative).to_owned(),
        locks: root_locks,
        now,
        prefix,
        dead_properties: root_dead_properties.remove(&root_path).unwrap_or_default(),
        quota: quota.filter(|_| {
            capability_snapshot.supports_extension(
                aster_forge_webdav::discovery::extension::DavExtensionPackage::Quota,
            )
        }),
        extension_values: root_extension_values,
    };
    let root_item = match build_live_propfind_item(
        href_for_relative(prefix, &relative),
        capability_snapshot,
        &request_kind,
        &root_values,
        DavPropertyMaterializationLimits::default(),
    ) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(error = %error, "failed to render WebDAV root live properties");
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    tracing::debug!(
        depth = ?depth,
        kind = aster_forge_webdav::methods::property::propfind_request_label(&request_kind),
        resource_count = 1,
        metadata_elapsed_ms,
        preload_elapsed_ms = preload_started_at.elapsed().as_millis(),
        total_elapsed_ms = request_started_at.elapsed().as_millis(),
        "WebDAV PROPFIND response stream prepared"
    );

    let source = propfind_item_stream(
        root_item,
        depth,
        root_is_dir,
        root_target.clone(),
        relative,
        dav_fs.clone(),
        prefix.to_owned(),
        request_kind,
        requirements,
        quota,
        all_member_locks,
        now,
        deadline.clone(),
        crate::webdav::observation::current(),
    );
    force_response_result(multistatus_stream_response_with_cancellation(
        source,
        DavMultiStatusLimits::new(
            PROPFIND_MAXIMUM_OUTPUT_BYTES,
            PROPFIND_MAXIMUM_RESOURCES,
            PROPFIND_MAXIMUM_PROPERTIES_PER_RESOURCE,
            PROPFIND_CHUNK_BYTES,
        ),
        deadline.cancellation,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "The PROPPATCH handler receives the parsed protocol request, resolved target, adapters and snapshot."
)]
pub(crate) async fn handle_proppatch<L: DavLockSystem<Target = DriveDavTarget>>(
    request_head: &DavRequestHead,
    resource: &DavRequestResource<'_, DriveDavTarget>,
    dav_fs: &AsterDavFs,
    lock_system: &L,
    prefix: &str,
    body: &[u8],
    capability_snapshot: &aster_forge_webdav::discovery::capability::DavCapabilitySnapshot,
    principal: DavPrincipal,
) -> HttpResponse {
    let path = request_head.target().clone();
    if path.as_str() == "/" {
        return responses::unsupported_root_proppatch();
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
        Err(error) => return force_response(if_evaluation_error_response(&error)),
    };
    if let Err(error) = enforce_unlocked(
        lock_system,
        resource.target(),
        DavTreeDepth::Zero,
        &credentials,
    )
    .await
    {
        return force_response(write_error_response(prefix, &error));
    }
    let patches = match parse_proppatch_request(body) {
        Ok(patches) => patches,
        Err(error) => return force_response_result(proppatch_xml_error_response(error)),
    };
    let mut prepared = Vec::with_capacity(patches.len());
    let mut protections = Vec::with_capacity(patches.len());
    for patch in patches {
        let property = &patch.property;
        let namespace = property.namespace().map(str::to_owned);
        let requested = DavRequestedProperty {
            name: property.name().to_owned(),
            prefix: property.prefix().map(str::to_owned),
            namespace: namespace.clone(),
        };
        let protected_namespace =
            property_repo::is_protected_namespace(namespace.as_deref().unwrap_or(""));
        let protection = if protected_namespace
            || matches!(
                live_property_protection(capability_snapshot, &requested),
                DavPropertyProtection::Protected
            ) {
            DavPropertyProtection::Protected
        } else {
            DavPropertyProtection::Writable
        };
        protections.push(protection);
        let set = patch.action == DavPropertyPatchAction::Set;
        prepared.push((
            set,
            DavProp {
                name: requested.name.clone(),
                prefix: requested.prefix.clone(),
                namespace: requested.namespace.clone(),
                xml: Some(property.as_str().as_bytes().to_vec()),
            },
            requested,
        ));
    }
    let protocol_plan = plan_atomic_proppatch(protections);
    let apply = protocol_plan.apply;
    let outcomes = protocol_plan.outcomes;
    if apply {
        let conditions = DavMutationConditions {
            submitted_tokens: dav_fs.submitted_lock_tokens(),
            credentials: &credentials,
        };
        let patches = prepared
            .iter()
            .map(|(set, prop, _)| (*set, prop.clone()))
            .collect();
        if let Err(error) = dav_fs
            .patch_properties(&path, patches, Some(conditions))
            .await
        {
            return force_response(backend_error_response(&error));
        }
    }
    let item = build_proppatch_item(
        href_for_dav_path(prefix, &path),
        outcomes.into_iter().zip(
            prepared
                .iter()
                .map(|(_, _, requested)| dav_property_name_element(requested)),
        ),
    );
    force_response_result(property_multistatus_response(vec![item]))
}

#[expect(
    clippy::too_many_arguments,
    reason = "The stream owns the resolved collection and immutable per-request PROPFIND contract."
)]
fn propfind_item_stream(
    root_item: DavMultiStatusItem,
    depth: Depth,
    root_is_dir: bool,
    root_target: DriveDavTarget,
    root_relative: String,
    dav_fs: AsterDavFs,
    prefix: String,
    request_kind: DavPropfindRequest,
    requirements: DavLivePropertyRequirements,
    quota: Option<DavQuotaSnapshot>,
    all_member_locks: Vec<DavLock>,
    now: SystemTime,
    deadline: PropfindDeadline,
    observation: Option<std::sync::Arc<crate::webdav::observation::DavObservation>>,
) -> impl Stream<Item = Result<DavMultiStatusItem, DavMultiStatusSourceError>> + Send + 'static {
    async_stream::stream! {
        yield Ok(root_item);
        if depth != Depth::One || !root_is_dir {
            return;
        }
        let Ok(page_limits) = DavDirectoryPageLimits::new(PROPFIND_PAGE_ENTRIES, PROPFIND_MAXIMUM_PAGES) else {
            yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(DavBackendErrorKind::Internal)));
            return;
        };
        let include_content = !matches!(request_kind, DavPropfindRequest::PropName);
        let mut state = DavDirectoryPageState::new();
        let mut resource_count = 1usize;

        loop {
            let page = match deadline.run(read_next_directory_page(
                    &dav_fs,
                    &root_target,
                    &mut state,
                    PROPFIND_PAGE_ENTRIES,
                    page_limits,
                    &deadline.cancellation,
                )).await {
                Err(_) => {
                    yield Err(DavMultiStatusSourceError::Cancelled);
                    break;
                }
                Ok(Ok(Some(page))) => page,
                Ok(Ok(None)) => break,
                Ok(Err(DavDirectoryReadError::Cancelled)) => {
                    yield Err(DavMultiStatusSourceError::Cancelled);
                    break;
                }
                Ok(Err(DavDirectoryReadError::Backend(error))) => {
                    yield Err(DavMultiStatusSourceError::Backend(error));
                    break;
                }
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "bounded WebDAV directory enumeration failed");
                    yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                        DavBackendErrorKind::Internal,
                    )));
                    break;
                }
            };
            if let Some(observation) = &observation {
                observation.add_backend_call();
            }

            let mut resources = Vec::with_capacity(page.entries.len());
            for entry in page.entries {
                let is_dir = entry.metadata().is_dir();
                let child_relative = match child_relative_path(
                    &root_relative,
                    entry.name(),
                    if is_dir {
                        aster_forge_webdav::ports::backend::DavResourceKind::Collection
                    } else {
                        aster_forge_webdav::ports::backend::DavResourceKind::File
                    },
                ) {
                    Ok(relative) => relative,
                    Err(error) => {
                        tracing::warn!(error = %error, "invalid WebDAV directory entry path");
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                            DavBackendErrorKind::Internal,
                        )));
                        return;
                    }
                };
                let child_path = match DavPath::new(&child_relative) {
                    Ok(path) => path,
                    Err(error) => {
                        tracing::warn!(error = %error, "invalid WebDAV child path");
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                            DavBackendErrorKind::Internal,
                        )));
                        return;
                    }
                };
                let resource_state = if is_dir {
                    DavResourceState::Collection
                } else {
                    DavResourceState::File
                };
                let capabilities = match DriveDavCapabilityProvider::snapshot_for(
                    resource_state,
                    if is_dir { DavVersioningState::Unsupported } else { entry.versioning_state() },
                ) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        tracing::warn!(error = %error, "failed to plan WebDAV child capabilities");
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                            DavBackendErrorKind::Internal,
                        )));
                        return;
                    }
                };
                let extension_values = if requirements.extension_values {
                    entry.current_revision().map_or_else(Vec::new, |revision| {
                        deltav::live_extension_values(
                            revision,
                            entry.versioning_state() == DavVersioningState::CheckedIn,
                            &prefix,
                        )
                    })
                } else {
                    Vec::new()
                };
                resources.push(PropfindPageResource {
                    path: child_path,
                    relative: child_relative,
                    metadata: entry.metadata().clone(),
                    capabilities,
                    extension_values,
                });
            }

            let paths = resources
                .iter()
                .map(|resource| resource.path.clone())
                .collect::<Vec<_>>();
            let mut preload = match preload_dead_properties(
                &dav_fs,
                &paths,
                requirements,
                include_content,
                &deadline,
            )
            .await
            {
                Ok(preload) => preload,
                Err(PropfindPreloadError::Cancelled) => {
                    yield Err(DavMultiStatusSourceError::Cancelled);
                    break;
                }
                Err(PropfindPreloadError::Backend(error)) => {
                    yield Err(DavMultiStatusSourceError::Backend(error));
                    break;
                }
            };

            for resource in resources {
                if deadline.cancellation.is_cancelled() {
                    yield Err(DavMultiStatusSourceError::Cancelled);
                    return;
                }
                resource_count = match resource_count.checked_add(1) {
                    Some(count) if count <= PROPFIND_MAXIMUM_RESOURCES => count,
                    _ => {
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                            DavBackendErrorKind::PayloadTooLarge,
                        )));
                        return;
                    }
                };
                if let Some(observation) = &observation {
                    observation.add_resource();
                }
                let locks = if requirements.locks {
                    active_locks_for_path(&resource.path, &all_member_locks)
                } else {
                    Vec::new()
                };
                let values = PropfindValues {
                    metadata: resource.metadata,
                    display_name: display_name(&resource.relative).to_owned(),
                    locks,
                    now,
                    prefix: &prefix,
                    dead_properties: preload.remove(&resource.path).unwrap_or_default(),
                    quota: quota.filter(|_| resource.capabilities.supports_extension(
                        aster_forge_webdav::discovery::extension::DavExtensionPackage::Quota,
                    )),
                    extension_values: resource.extension_values,
                };
                match build_live_propfind_item(
                    href_for_relative(&prefix, &resource.relative),
                    &resource.capabilities,
                    &request_kind,
                    &values,
                    DavPropertyMaterializationLimits::default(),
                ) {
                    Ok(item) => yield Ok(item),
                    Err(error) => {
                        tracing::warn!(error = %error, "failed to render WebDAV child live properties");
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::new(
                            DavBackendErrorKind::Internal,
                        )));
                        return;
                    }
                }
            }

            if !page.has_more {
                break;
            }
        }
    }
}

struct PropfindPageResource {
    path: DavPath,
    relative: String,
    metadata: AsterDavMeta,
    capabilities: aster_forge_webdav::discovery::capability::DavCapabilitySnapshot,
    extension_values: Vec<(DavLiveProperty, DavXmlElement)>,
}

fn active_locks_for_path(path: &DavPath, locks: &[DavLock]) -> Vec<DavLock> {
    locks
        .iter()
        .filter(|lock| lock.covers(path))
        .cloned()
        .collect()
}

async fn preload_dead_properties(
    dav_fs: &AsterDavFs,
    paths: &[DavPath],
    requirements: DavLivePropertyRequirements,
    include_property_content: bool,
    deadline: &PropfindDeadline,
) -> Result<HashMap<DavPath, Vec<DavProp>>, PropfindPreloadError> {
    if !requirements.dead_properties {
        return Ok(HashMap::new());
    }
    if let Some(observation) = crate::webdav::observation::current() {
        observation.add_backend_call();
    }
    deadline
        .run(dav_fs.get_props_many(paths, include_property_content))
        .await
        .map_err(|_| PropfindPreloadError::Cancelled)?
        .map_err(PropfindPreloadError::Backend)
}

async fn load_quota(
    dav_fs: &AsterDavFs,
    requirements: DavLivePropertyRequirements,
    deadline: &PropfindDeadline,
) -> Result<Option<DavQuotaSnapshot>, PropfindPreloadError> {
    if !requirements.quota {
        return Ok(None);
    }
    let (used_bytes, total_bytes) = deadline
        .run(dav_fs.get_quota())
        .await
        .map_err(|_| PropfindPreloadError::Cancelled)?
        .map_err(PropfindPreloadError::Backend)?;
    crate::webdav::observation::add_backend_call();
    Ok(Some(DavQuotaSnapshot {
        used_bytes,
        available_bytes: total_bytes.map(|total| total.saturating_sub(used_bytes)),
    }))
}

fn propfind_deadline_response(maximum_duration: Duration) -> HttpResponse {
    tracing::warn!(
        maximum_duration_ms = maximum_duration.as_millis(),
        "WebDAV PROPFIND execution deadline exceeded before response streaming started"
    );
    responses::empty(StatusCode::SERVICE_UNAVAILABLE)
}

fn force_response(response: aster_forge_webdav::wire::response::DavResponse) -> HttpResponse {
    aster_forge_webdav::transport::actix::into_response(response)
}

fn force_response_result<E: std::fmt::Debug>(
    response: Result<aster_forge_webdav::wire::response::DavResponse, E>,
) -> HttpResponse {
    match response {
        Ok(response) => aster_forge_webdav::transport::actix::into_response(response),
        Err(error) => {
            tracing::warn!(error = ?error, "failed to build WebDAV response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
