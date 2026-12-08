//! WebDAV PROPFIND / PROPPATCH handlers.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant, SystemTime};

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavCancellationToken, DavCapabilitySnapshot,
    DavDirectoryEntry, DavDirectoryPageLimits, DavDirectoryPageState, DavDirectoryReadError,
    DavExtensionPackage, DavFileSystem, DavLiveProperty, DavLivePropertyMetadata,
    DavLivePropertyRequirements, DavLivePropertyValueSnapshot, DavLock, DavLockSystem, DavLockXml,
    DavMetaData, DavMultiStatusItem, DavMultiStatusLimits, DavMultiStatusSourceError, DavPath,
    DavProp, DavPropfindRequest, DavQuotaSnapshot, DavRequestHead, DavResourceState, DavXmlElement,
    Depth, FsError, build_live_propfind_item, build_proppatch_item, dav_dead_property_element,
    live_property_requirements, multistatus_stream_response_with_cancellation,
    property_multistatus_response, propfind_finite_depth_response, propfind_request_label,
    propfind_xml_error_response, proppatch_xml_error_response, read_next_directory_page,
};
use futures::Stream;

use crate::webdav::backend::AsterDavFs;
use crate::webdav::capability::DriveDavCapabilityProvider;
use crate::webdav::responses;
use crate::webdav::{
    child_relative_path, display_name, fs_error_response, href_for_dav_path, href_for_relative,
};
use aster_drive_model::types::EntityType;

const PROPFIND_PAGE_ENTRIES: usize = 256;
const PROPFIND_MAXIMUM_PAGES: usize = 40;
const PROPFIND_DIRECTORY_LIMITS: DavDirectoryPageLimits = DavDirectoryPageLimits {
    maximum_entries: PROPFIND_PAGE_ENTRIES,
    maximum_pages: PROPFIND_MAXIMUM_PAGES,
};
const PROPFIND_MAXIMUM_RESOURCES: usize = 10_000;
const PROPFIND_MAXIMUM_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const PROPFIND_MAXIMUM_PROPERTIES_PER_RESOURCE: usize = 512;
const PROPFIND_CHUNK_BYTES: usize = 16 * 1024;
pub(crate) const PROPFIND_MAXIMUM_DURATION: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct PropfindDeadline {
    cancellation: DavCancellationToken,
    deadline: tokio::time::Instant,
}

impl PropfindDeadline {
    fn new(maximum_duration: Duration) -> Self {
        let cancellation = DavCancellationToken::new();
        if maximum_duration.is_zero() {
            cancellation.cancel();
        }
        Self {
            cancellation,
            deadline: tokio::time::Instant::now() + maximum_duration,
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
    FileSystem(FsError),
    Backend(DavBackendError),
}

#[derive(Default)]
struct PropfindPreload {
    dead_properties: HashMap<DavPath, Vec<DavProp>>,
    locks: HashMap<DavPath, Vec<DavLockXml>>,
}

struct PropfindValues {
    metadata: PropfindMetadata,
    active_locks: Vec<DavLockXml>,
    dead_properties: Vec<DavProp>,
    quota: Option<DavQuotaSnapshot>,
    extension_values: Vec<(DavLiveProperty, DavXmlElement)>,
}

struct PropfindMetadata {
    creation_date: Option<SystemTime>,
    display_name: String,
    content_length: Option<u64>,
    content_type: Option<String>,
    etag: Option<String>,
    last_modified: Option<SystemTime>,
}

struct PropfindPageResource {
    path: DavPath,
    entity: (EntityType, i64),
    relative: String,
    metadata: PropfindMetadata,
    capabilities: DavCapabilitySnapshot,
    extension_values: Vec<(DavLiveProperty, DavXmlElement)>,
}

impl DavLivePropertyValueSnapshot for PropfindValues {
    fn metadata(&self) -> DavLivePropertyMetadata<'_> {
        DavLivePropertyMetadata {
            creation_date: self.metadata.creation_date,
            display_name: Some(&self.metadata.display_name),
            content_language: None,
            content_length: self.metadata.content_length,
            content_type: self.metadata.content_type.as_deref(),
            etag: self.metadata.etag.as_deref(),
            last_modified: self.metadata.last_modified,
        }
    }

    fn active_locks(&self) -> &[DavLockXml] {
        &self.active_locks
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

pub(crate) async fn handle_propfind(
    request_head: &DavRequestHead,
    dav_fs: &AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    body: &[u8],
    capability_snapshot: &DavCapabilitySnapshot,
    maximum_duration: Duration,
) -> HttpResponse {
    let deadline = PropfindDeadline::new(maximum_duration);
    let path = request_head.target.clone();
    match deadline
        .run(aster_forge_webdav::actix::enforce_if_header_with_backends(
            request_head.if_header.as_ref(),
            dav_fs,
            lock_system,
            &path,
            prefix,
            &request_head.origin.scheme,
            &request_head.origin.host,
        ))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return crate::webdav::if_evaluation_error_response(error),
        Err(_) => return propfind_deadline_response(maximum_duration),
    }
    let Some(depth) = request_head.depth else {
        return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let request_kind = match parse_propfind_request(body) {
        Ok(kind) => kind,
        Err(error) => return forge_response(propfind_xml_error_response(error)),
    };

    let request_started_at = Instant::now();
    let metadata_started_at = Instant::now();
    let root_meta = match deadline.run(dav_fs.metadata(&path)).await {
        Ok(Ok(meta)) => meta,
        Ok(Err(error)) => return fs_error_response(error),
        Err(_) => return propfind_deadline_response(maximum_duration),
    };
    crate::webdav::observation::add_backend_call();
    crate::webdav::observation::add_resource();
    let metadata_elapsed_ms = metadata_started_at.elapsed().as_millis();
    if depth == Depth::Infinity && root_meta.is_dir() {
        return forge_response(propfind_finite_depth_response());
    }

    let relative = path.as_str().to_owned();
    let requirements = live_property_requirements(capability_snapshot, &request_kind);
    let quota = match load_quota(dav_fs, requirements, &deadline).await {
        Ok(quota) => quota,
        Err(PropfindPreloadError::FileSystem(error)) => return fs_error_response(error),
        Err(PropfindPreloadError::Backend(error)) => {
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::backend_error_response(&error),
            );
        }
        Err(PropfindPreloadError::Cancelled) => {
            return propfind_deadline_response(maximum_duration);
        }
    };
    let preload_started_at = Instant::now();
    // The locks of the whole request, read once: those of the resource and of its members.
    let request_locks =
        if requirements.locks && !matches!(request_kind, DavPropfindRequest::PropName) {
            match deadline
                .run(aster_forge_webdav::member_locks(lock_system, &path))
                .await
            {
                Ok(Ok(locks)) => locks,
                Ok(Err(error)) => {
                    return aster_forge_webdav::actix::into_response(
                        aster_forge_webdav::backend_error_response(&error),
                    );
                }
                Err(_) => return propfind_deadline_response(maximum_duration),
            }
        } else {
            Vec::new()
        };
    crate::webdav::observation::add_backend_call();
    let root_identity = dav_fs.read_identity(&path).await;
    let mut root_preload = match preload_property_values(
        dav_fs,
        &request_locks,
        prefix,
        &[(path.clone(), root_identity)],
        requirements,
        !matches!(request_kind, DavPropfindRequest::PropName),
        &deadline,
        crate::webdav::observation::current().as_deref(),
    )
    .await
    {
        Ok(preload) => preload,
        Err(PropfindPreloadError::FileSystem(error)) => return fs_error_response(error),
        Err(PropfindPreloadError::Backend(error)) => {
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::backend_error_response(&error),
            );
        }
        Err(PropfindPreloadError::Cancelled) => {
            return propfind_deadline_response(maximum_duration);
        }
    };
    let root_is_dir = root_meta.is_dir();
    let root_metadata = match propfind_metadata(&relative, root_meta.as_ref()) {
        Ok(metadata) => metadata,
        Err(error) => return fs_error_response(error),
    };
    let root_extension_values = if requirements.extension_values
        && capability_snapshot.declaration().resource == DavResourceState::File
    {
        match crate::webdav::deltav::live_extension_values_for_path(dav_fs, &path, prefix).await {
            Ok(values) => values,
            Err(error) => {
                return aster_forge_webdav::actix::into_response(
                    aster_forge_webdav::backend_error_response(&error),
                );
            }
        }
    } else {
        Vec::new()
    };
    let root_values = values_for(
        path.clone(),
        root_metadata,
        &mut root_preload,
        quota,
        capability_snapshot,
        root_extension_values,
    );
    let root_item = match build_live_propfind_item(
        href_for_relative(prefix, &relative),
        capability_snapshot,
        &request_kind,
        &root_values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    ) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(error = %error, "failed to render WebDAV root live properties");
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    tracing::debug!(
        depth = ?depth,
        kind = propfind_request_label(&request_kind),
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
        path,
        relative,
        dav_fs.clone(),
        std::sync::Arc::new(request_locks),
        prefix.to_owned(),
        request_kind,
        requirements,
        quota,
        deadline.clone(),
        crate::webdav::observation::current(),
    );
    forge_response(multistatus_stream_response_with_cancellation(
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

pub(crate) async fn handle_proppatch(
    request_head: &DavRequestHead,
    dav_fs: &AsterDavFs,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
    body: &[u8],
    http_headers: &http::HeaderMap,
) -> HttpResponse {
    let path = request_head.target.clone();
    if path.as_str() == "/" {
        return responses::unsupported_root_proppatch();
    }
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
    if let Err(error) = aster_forge_webdav::enforce_unlocked(
        lock_system,
        &path,
        aster_forge_webdav::DavTreeDepth::Zero,
        &credentials,
    )
    .await
    {
        return aster_forge_webdav::actix::into_response(aster_forge_webdav::write_error_response(
            prefix, &error,
        ));
    }

    let patches = match parse_proppatch_request(body) {
        Ok(patches) => patches,
        Err(ProppatchRequestError::Request(error)) => {
            return forge_response(proppatch_xml_error_response(error));
        }
        Err(ProppatchRequestError::Serialization) => {
            return responses::empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let conditions = crate::webdav::backend::DavMutationConditions {
        credentials: &credentials,
        http_headers,
        http_method: request_head.method,
        http_target: &path,
    };
    let results = match dav_fs.patch_properties(&path, patches, conditions).await {
        Ok(results) => results,
        Err(error) => {
            return aster_forge_webdav::actix::into_response(
                aster_forge_webdav::write_error_response(prefix, &error),
            );
        }
    };
    let response = build_proppatch_item(
        href_for_dav_path(prefix, &path),
        results
            .into_iter()
            .map(|(status, prop)| (status.as_u16(), prop_element(&prop))),
    );
    forge_response(property_multistatus_response(vec![response]))
}

#[expect(
    clippy::too_many_arguments,
    reason = "The stream owns the authenticated product adapters and immutable per-request PROPFIND contract."
)]
fn propfind_item_stream(
    root_item: DavMultiStatusItem,
    depth: Depth,
    root_is_dir: bool,
    root_path: DavPath,
    root_relative: String,
    dav_fs: AsterDavFs,
    request_locks: std::sync::Arc<Vec<DavLock>>,
    prefix: String,
    request_kind: DavPropfindRequest,
    requirements: DavLivePropertyRequirements,
    quota: Option<DavQuotaSnapshot>,
    deadline: PropfindDeadline,
    observation: Option<std::sync::Arc<crate::webdav::observation::DavObservation>>,
) -> impl Stream<Item = Result<DavMultiStatusItem, DavMultiStatusSourceError>> + Send + 'static {
    async_stream::stream! {
        yield Ok(root_item);
        if depth != Depth::One || !root_is_dir {
            return;
        }

        let mut state = DavDirectoryPageState::new();
        let mut resource_count = 1usize;

        loop {
            let page = match deadline.run(read_next_directory_page(
                    &dav_fs,
                    &root_path,
                    &mut state,
                    PROPFIND_PAGE_ENTRIES,
                    PROPFIND_DIRECTORY_LIMITS,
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
                    is_dir,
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
                let metadata = match propfind_metadata(&child_relative, entry.metadata()) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        yield Err(DavMultiStatusSourceError::Backend(DavBackendError::from(error)));
                        return;
                    }
                };
                let resource = if is_dir {
                    DavResourceState::Collection
                } else {
                    DavResourceState::File
                };
                let capabilities = match DriveDavCapabilityProvider::snapshot_for_versioned(
                    resource,
                    entry.versioning_state(),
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
                        crate::webdav::deltav::live_extension_values(
                            revision,
                            entry.versioning_state() == aster_forge_webdav::DavVersioningState::CheckedIn,
                            &prefix,
                        )
                    })
                } else {
                    Vec::new()
                };
                resources.push(PropfindPageResource {
                    path: child_path,
                    entity: entry.entity(),
                    relative: child_relative,
                    metadata,
                    capabilities,
                    extension_values,
                });
            }

            let targets = resources
                .iter()
                .map(|resource| (resource.path.clone(), Some(resource.entity)))
                .collect::<Vec<_>>();
            let mut preload = match preload_property_values(
                &dav_fs,
                &request_locks,
                &prefix,
                &targets,
                requirements,
                !matches!(request_kind, DavPropfindRequest::PropName),
                &deadline,
                observation.as_deref(),
            )
            .await
            {
                Ok(preload) => preload,
                Err(PropfindPreloadError::Cancelled) => {
                    yield Err(DavMultiStatusSourceError::Cancelled);
                    break;
                }
                Err(PropfindPreloadError::FileSystem(error)) => {
                    yield Err(DavMultiStatusSourceError::Backend(DavBackendError::from(error)));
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
                let values = values_for(
                    resource.path,
                    resource.metadata,
                    &mut preload,
                    quota,
                    &resource.capabilities,
                    resource.extension_values,
                );
                match build_live_propfind_item(
                    href_for_relative(&prefix, &resource.relative),
                    &resource.capabilities,
                    &request_kind,
                    &values,
                    aster_forge_webdav::DavPropertyMaterializationLimits::default(),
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

#[expect(
    clippy::too_many_arguments,
    reason = "The bounded preload receives explicit protocol requirements, deadline, and non-authoritative observation context."
)]
async fn preload_property_values(
    dav_fs: &AsterDavFs,
    request_locks: &[DavLock],
    prefix: &str,
    targets: &[(DavPath, Option<(EntityType, i64)>)],
    requirements: DavLivePropertyRequirements,
    include_property_content: bool,
    deadline: &PropfindDeadline,
    observation: Option<&crate::webdav::observation::DavObservation>,
) -> Result<PropfindPreload, PropfindPreloadError> {
    let mut dead_properties = HashMap::new();
    if requirements.dead_properties {
        if let Some(observation) = observation {
            observation.add_backend_call();
        }
        // One query for the page, by the ids its listing already holds.
        let entities = targets
            .iter()
            .filter_map(|(_, entity)| *entity)
            .collect::<Vec<_>>();
        let mut by_entity = deadline
            .run(dav_fs.dead_properties_of(&entities, include_property_content))
            .await
            .map_err(|_| PropfindPreloadError::Cancelled)?
            .map_err(PropfindPreloadError::FileSystem)?;
        for (path, entity) in targets {
            let properties = match entity {
                Some(entity) => by_entity.remove(entity).unwrap_or_default(),
                // A DeltaV version is no file or folder; its properties are the revision's.
                None if matches!(
                    crate::webdav::deltav::classify_reserved_path(path),
                    crate::webdav::deltav::ReservedDeltavPath::Version(_)
                ) =>
                {
                    deadline
                        .run(dav_fs.deltav_dead_properties(path))
                        .await
                        .map_err(|_| PropfindPreloadError::Cancelled)?
                        .map_err(PropfindPreloadError::Backend)?
                }
                None => Vec::new(),
            };
            dead_properties.insert(path.clone(), properties);
        }
    }
    let mut locks = HashMap::new();
    if requirements.locks && include_property_content {
        let mut remaining = super::lock_budget::PAGE_LOCK_METADATA_BUDGET;
        for (path, _) in targets {
            let mut covering = Vec::new();
            for lock in request_locks.iter().filter(|lock| lock.covers(path)) {
                super::lock_budget::reserve(&mut remaining, super::lock_budget::lock_cost(lock))
                    .map_err(PropfindPreloadError::Backend)?;
                covering.push(lock_xml(lock, prefix));
            }
            locks.insert(path.clone(), covering);
        }
    }
    Ok(PropfindPreload {
        dead_properties,
        locks,
    })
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
        .map_err(PropfindPreloadError::FileSystem)?;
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

fn propfind_metadata(
    relative: &str,
    metadata: &dyn DavMetaData,
) -> Result<PropfindMetadata, FsError> {
    let is_dir = metadata.is_dir();
    Ok(PropfindMetadata {
        creation_date: Some(metadata.created()?),
        display_name: display_name(relative).to_owned(),
        content_length: (!is_dir).then(|| metadata.len()),
        content_type: (!is_dir)
            .then(|| {
                metadata
                    .content_type()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
            .flatten(),
        etag: metadata.etag().map(|etag| format!("\"{etag}\"")),
        last_modified: Some(metadata.modified()?),
    })
}

fn values_for(
    path: DavPath,
    metadata: PropfindMetadata,
    preload: &mut PropfindPreload,
    quota: Option<DavQuotaSnapshot>,
    capabilities: &DavCapabilitySnapshot,
    extension_values: Vec<(DavLiveProperty, DavXmlElement)>,
) -> PropfindValues {
    PropfindValues {
        metadata,
        active_locks: preload.locks.remove(&path).unwrap_or_default(),
        dead_properties: preload.dead_properties.remove(&path).unwrap_or_default(),
        quota: quota.filter(|_| capabilities.supports_extension(DavExtensionPackage::Quota)),
        extension_values,
    }
}

fn lock_xml(lock: &DavLock, prefix: &str) -> DavLockXml {
    DavLockXml {
        token: lock.token.clone(),
        owner: lock.owner.as_deref().cloned(),
        timeout: lock.timeout,
        scope: lock.scope,
        depth: lock.depth,
        root_href: href_for_dav_path(prefix, &lock.path),
    }
}

fn parse_propfind_request(
    body: &[u8],
) -> Result<DavPropfindRequest, aster_forge_webdav::DavXmlError> {
    aster_forge_webdav::parse_propfind_request(body)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProppatchRequestError {
    Request(aster_forge_webdav::DavXmlError),
    Serialization,
}

fn parse_proppatch_request(
    body: &[u8],
) -> Result<Vec<(aster_forge_webdav::DavPropertyPatchAction, DavProp)>, ProppatchRequestError> {
    aster_forge_webdav::parse_proppatch_request(body)
        .map_err(ProppatchRequestError::Request)?
        .into_iter()
        .map(|patch| {
            let xml = patch
                .property
                .element
                .to_bytes()
                .map_err(|_| ProppatchRequestError::Serialization)?;
            Ok((
                patch.action,
                DavProp {
                    name: patch.property.name,
                    prefix: patch.property.prefix,
                    namespace: patch.property.namespace,
                    xml: Some(xml),
                },
            ))
        })
        .collect()
}

fn prop_element(prop: &DavProp) -> DavXmlElement {
    let property = aster_forge_webdav::DavRequestedProperty {
        name: prop.name.clone(),
        namespace: prop.namespace.clone(),
        prefix: prop.prefix.clone(),
    };
    dav_dead_property_element(&property, None, prop.xml.as_deref())
}

fn forge_response<E: std::fmt::Debug>(
    response: Result<aster_forge_webdav::DavResponse, E>,
) -> HttpResponse {
    match response {
        Ok(response) => aster_forge_webdav::actix::into_response(response),
        Err(error) => {
            tracing::warn!(error = ?error, "failed to build WebDAV response");
            responses::empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
