//! WebDAV 模块导出。

use std::time::{Duration, Instant};

pub mod auth;
pub mod backend;
mod capability;
mod deltav;
mod handlers;
mod observation;
pub(crate) mod responses;
pub mod system_file;

use actix_web::{HttpRequest, HttpResponse, web};

use crate::config::{NetworkTrustConfig, RateLimitConfig, WebDavConfig};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit;
use aster_forge_utils::numbers::u64_to_usize;
use aster_forge_webdav::discovery::capability::plan_capabilities;
use aster_forge_webdav::ports::backend::DavRequestResource;
use aster_forge_webdav::ports::backend::DavResolve;
use aster_forge_webdav::wire::headers::{DavPropfindDepthPolicy, IfHeader};
use aster_forge_webdav::wire::request::{DavMethod, DavRequestHead, DavRequestOrigin};
use aster_forge_webdav::wire::response::{
    capability_plan_error_response, method_not_allowed_response, options_response,
};

pub(crate) use aster_forge_webdav::path::{display_name, href_for_dav_path, href_for_relative};

const MAX_LOCK_DURATION_SECS: u64 = 604_800;

/// WebDAV 共享状态（单例）
pub struct WebDavState {
    /// URL path prefix the WebDAV scope is mounted under.
    pub prefix: String,
    /// Maximum XML request body size in bytes (PROPFIND, PROPPATCH, LOCK bodies).
    pub xml_payload_limit: usize,
    /// Maximum total request body size in bytes for WebDAV requests.
    pub payload_limit: u64,
}

fn is_mutating_method(method: Option<DavMethod>) -> bool {
    matches!(
        method,
        Some(
            DavMethod::Put
                | DavMethod::Patch
                | DavMethod::Mkcol
                | DavMethod::Delete
                | DavMethod::Copy
                | DavMethod::Move
                | DavMethod::Lock
                | DavMethod::Unlock
                | DavMethod::Proppatch
                | DavMethod::VersionControl
        )
    )
}

/// WebDAV handler — 所有协议方法都由 Forge 协议引擎驱动，Drive 提供端口适配。
pub async fn webdav_handler(
    req: HttpRequest,
    mut payload: web::Payload,
    state: web::Data<PrimaryAppState>,
    webdav: web::Data<WebDavState>,
) -> HttpResponse {
    if !state
        .get_ref()
        .runtime_config()
        .get_bool_or("webdav_enabled", true)
    {
        return responses::webdav_disabled();
    }

    let auth_result = match auth::authenticate_webdav(&req, state.get_ref()).await {
        Ok(result) => result,
        Err(auth::WebdavAuthError::RateLimited { retry_after }) => {
            return responses::unauthorized_retry_after(retry_after);
        }
        Err(auth::WebdavAuthError::Rejected) => return responses::unauthorized(),
    };
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    let audit_ctx = audit_info.to_context(auth_result.scope.actor_user_id());

    let raw_method = DavMethod::from_name(req.method().as_str());
    let dav_fs = backend::AsterDavFs::new_with_audit(
        state.get_ref().clone(),
        Some(auth_result.account_id),
        auth_result.scope,
        auth_result.root_folder_id,
        audit_ctx.clone(),
        webdav.payload_limit,
    )
    .with_access_constraints(auth_result.access_constraints.clone())
    .with_writer_authoritative(is_mutating_method(raw_method));
    let lock_system = backend::lock::DbLockSystem::new_with_audit(
        state.get_ref().clone(),
        auth_result.scope,
        auth_result.root_folder_id,
        audit_ctx,
    )
    .with_access_constraints(auth_result.access_constraints.clone());

    // The WebDAV origin comes from the configured public site origin: the client-address
    // middleware resolves the request origin from the connection and trusted proxies, and
    // only configured origins are echoed. Without that middleware, fall back to the configured
    // origin matching the connection's Host (never an untrusted forwarded header).
    let configured_origin = {
        let runtime = state.get_ref().runtime_config();
        let configured = match crate::config::site_url::request_origin(&req) {
            Ok(request_origin) => {
                crate::config::site_url::public_origin_for_request(runtime, &request_origin)
            }
            Err(_) => {
                let connection = req.connection_info();
                crate::config::site_url::public_site_url_for_request(
                    runtime,
                    connection.scheme(),
                    connection.host(),
                )
            }
        };
        configured.and_then(|origin| origin.parse::<DavRequestOrigin>().ok())
    };
    let request_target = match aster_forge_webdav::transport::actix::request_target(
        &req,
        &webdav.prefix,
        configured_origin.as_ref(),
    ) {
        Ok(target) => target,
        Err(error) => {
            return aster_forge_webdav::transport::actix::protocol_error_response(&error);
        }
    };
    let target = match dav_fs.resolve(request_target.target()).await {
        Ok(target) => target,
        Err(error) => {
            return responses::fs_error_response(error.into());
        }
    };
    let declaration = capability::DriveDavCapabilityProvider::declaration_for(&target);
    let capability_snapshot =
        match plan_capabilities::<capability::DriveDavCapabilityProvider>(declaration) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return aster_forge_webdav::transport::actix::into_response(
                    capability_plan_error_response(&error),
                );
            }
        };
    let method =
        match aster_forge_webdav::wire::response::gate_method(raw_method, &capability_snapshot) {
            Ok(method) => method,
            Err(_) => {
                return aster_forge_webdav::transport::actix::into_response(
                    method_not_allowed_response(&capability_snapshot),
                );
            }
        };
    let request_headers =
        match aster_forge_webdav::transport::actix::convert_header_map(req.headers()) {
            Ok(headers) => headers,
            Err(error) => {
                return aster_forge_webdav::transport::actix::protocol_error_response(&error);
            }
        };
    let propfind_depth = if target.is_collection() {
        DavPropfindDepthPolicy::FiniteOnly
    } else {
        DavPropfindDepthPolicy::AllowInfinity
    };
    let request_head = match DavRequestHead::parse_known_method(
        method,
        &request_target,
        &request_headers,
        propfind_depth,
    ) {
        Ok(head) => head,
        Err(error) => {
            return aster_forge_webdav::transport::actix::protocol_error_response(&error);
        }
    };
    let submitted_tokens = request_head
        .if_header
        .as_ref()
        .map_or_else(Vec::new, IfHeader::submitted_lock_tokens);
    let dav_fs = dav_fs.with_submitted_lock_tokens(submitted_tokens.clone());
    let lock_system = lock_system.with_submitted_lock_tokens(submitted_tokens);
    let body_policy = match capability_snapshot.body_policy(method, webdav.xml_payload_limit) {
        Ok(Some(policy)) => policy,
        Ok(None) | Err(_) => {
            return aster_forge_webdav::transport::actix::into_response(
                method_not_allowed_response(&capability_snapshot),
            );
        }
    };

    let operation_started_at = Instant::now();
    let request_body =
        match aster_forge_webdav::transport::actix::prepare_request_body(body_policy, &mut payload)
            .await
        {
            Ok(body) => body,
            Err(error) => {
                let response = aster_forge_webdav::transport::actix::into_response(
                    aster_forge_webdav::wire::response::body_error_response(error),
                );
                let observation =
                    observation::DavObservation::new(request_head, operation_started_at);
                return observation::observe_response(response, observation);
            }
        };
    let observation = observation::DavObservation::new(request_head.clone(), operation_started_at);
    observation.add_bytes_received(
        u64::try_from(
            request_body
                .xml()
                .len()
                .saturating_add(request_body.bytes().len()),
        )
        .unwrap_or(u64::MAX),
    );
    let resource = match DavRequestResource::bind(&request_head, target) {
        Ok(resource) => resource,
        Err(error) => {
            tracing::warn!(error = %error, "WebDAV request target mismatch");
            return observation::observe_response(
                responses::empty(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR),
                observation,
            );
        }
    };
    let principal = backend::dav_principal(auth_result.scope);
    let system_file_policy =
        system_file::SystemFileBlockPolicy::from_runtime_config(state.get_ref().runtime_config());
    // Each protocol handler owns a large async state machine; boxing the called future keeps
    // the dispatch future's frame small enough for debug/test stacks while polling one branch.
    let response = observation::scope(observation.clone(), async {
        match request_head.method {
            DavMethod::Options => aster_forge_webdav::transport::actix::into_response(
                options_response(&capability_snapshot),
            ),
            DavMethod::Propfind => {
                Box::pin(handlers::properties::handle_propfind(
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    request_body.xml(),
                    &capability_snapshot,
                    handlers::properties::PROPFIND_MAXIMUM_DURATION,
                ))
                .await
            }
            DavMethod::Proppatch => {
                Box::pin(handlers::properties::handle_proppatch(
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    request_body.xml(),
                    &capability_snapshot,
                    principal.clone(),
                ))
                .await
            }
            DavMethod::Get | DavMethod::Head => {
                let head_only = request_head.method == DavMethod::Head;
                if capability_snapshot.declaration().versioning.state
                    == aster_forge_webdav::discovery::capability::DavVersioningState::Version
                {
                    Box::pin(deltav::handle_version_get_head(
                        &req,
                        &resource,
                        &dav_fs,
                        lock_system.as_ref(),
                        &webdav.prefix,
                        head_only,
                    ))
                    .await
                } else {
                    Box::pin(handlers::transfer::handle_get_head(
                        &req,
                        &request_head,
                        &resource,
                        &dav_fs,
                        lock_system.as_ref(),
                        &webdav.prefix,
                        head_only,
                    ))
                    .await
                }
            }
            DavMethod::Put => {
                let relative = request_head.target().as_str();
                if let Err(error) = ensure_system_file_name_allowed(&system_file_policy, relative) {
                    return error.into_response();
                }
                Box::pin(handlers::transfer::handle_put(
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    principal,
                    &capability_snapshot,
                    &mut payload,
                    &webdav.prefix,
                ))
                .await
            }
            DavMethod::Mkcol => {
                let relative = request_head.target().as_str();
                if let Err(error) = ensure_system_file_name_allowed(&system_file_policy, relative) {
                    return error.into_response();
                }
                let response = Box::pin(aster_forge_webdav::methods::resource::mkcol(
                    &dav_fs,
                    lock_system.as_ref(),
                    &resource,
                    principal,
                    &webdav.prefix,
                ))
                .await;
                aster_forge_webdav::transport::actix::into_response(response)
            }
            DavMethod::Delete => {
                Box::pin(handlers::resources::handle_delete(
                    &req,
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    &capability_snapshot,
                    principal.clone(),
                ))
                .await
            }
            DavMethod::Copy | DavMethod::Move => {
                Box::pin(handlers::resources::handle_copy_move(
                    &req,
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    &system_file_policy,
                    &capability_snapshot,
                    principal.clone(),
                ))
                .await
            }
            DavMethod::Lock => {
                let response = Box::pin(aster_forge_webdav::methods::lock::lock(
                    &dav_fs,
                    lock_system.as_ref(),
                    &resource,
                    principal,
                    request_body.xml(),
                    Duration::from_secs(MAX_LOCK_DURATION_SECS),
                    &webdav.prefix,
                ))
                .await;
                aster_forge_webdav::transport::actix::into_response(response)
            }
            DavMethod::Unlock => {
                let response = Box::pin(aster_forge_webdav::methods::lock::unlock(
                    &dav_fs,
                    lock_system.as_ref(),
                    &resource,
                    principal,
                    &webdav.prefix,
                ))
                .await;
                aster_forge_webdav::transport::actix::into_response(response)
            }
            DavMethod::VersionControl => {
                Box::pin(deltav::handle_version_control(
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    request_body.xml(),
                    &capability_snapshot,
                    principal.clone(),
                ))
                .await
            }
            DavMethod::Report => {
                Box::pin(deltav::handle_report(
                    &request_head,
                    &resource,
                    &dav_fs,
                    lock_system.as_ref(),
                    &webdav.prefix,
                    request_body.xml(),
                    &capability_snapshot,
                ))
                .await
            }
            DavMethod::Patch
            | DavMethod::Acl
            | DavMethod::Checkout
            | DavMethod::Checkin
            | DavMethod::Uncheckout
            | DavMethod::Mkworkspace
            | DavMethod::Update
            | DavMethod::Label
            | DavMethod::Merge
            | DavMethod::BaselineControl
            | DavMethod::Mkactivity
            | DavMethod::Search
            | DavMethod::Orderpatch
            | DavMethod::Mkredirectref
            | DavMethod::Updateredirectref
            | DavMethod::Bind
            | DavMethod::Unbind
            | DavMethod::Rebind
            | DavMethod::Post => aster_forge_webdav::transport::actix::into_response(
                method_not_allowed_response(&capability_snapshot),
            ),
        }
    })
    .await;
    observation::observe_response(response, observation)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemFileNameBlocked;

impl SystemFileNameBlocked {
    pub(crate) fn into_response(self) -> HttpResponse {
        responses::system_file_name_blocked()
    }
}

pub(crate) fn ensure_system_file_name_allowed(
    system_file_policy: &system_file::SystemFileBlockPolicy,
    relative: &str,
) -> Result<(), SystemFileNameBlocked> {
    let name = display_name(relative);
    if name.is_empty() || !system_file_policy.is_blocked_name(name) {
        return Ok(());
    }

    Err(SystemFileNameBlocked)
}

/// 注册 WebDAV 路由
pub fn configure(
    cfg: &mut web::ServiceConfig,
    webdav_config: &WebDavConfig,
    db: &sea_orm::DatabaseConnection,
) {
    let config = crate::config::try_get_config()
        .map(|config| (*config).clone())
        .unwrap_or_default();
    configure_with_rate_limit(
        cfg,
        webdav_config,
        db,
        &config.rate_limit,
        &config.network_trust,
    );
}

/// Registers WebDAV routes with explicitly provided rate-limit and network
/// trust settings; [`configure`] is the variant that reads them from global
/// config. Also builds the shared [`WebDavState`] from the WebDAV config.
pub fn configure_with_rate_limit(
    cfg: &mut web::ServiceConfig,
    webdav_config: &WebDavConfig,
    _db: &sea_orm::DatabaseConnection,
    rate_limit: &RateLimitConfig,
    network_trust: &NetworkTrustConfig,
) {
    let payload_limit = u64_to_usize(webdav_config.payload_limit, "webdav.payload_limit")
        .unwrap_or_else(|_| {
            tracing::warn!(
                configured = webdav_config.payload_limit,
                platform_limit = usize::MAX,
                "webdav.payload_limit exceeds platform usize range; using platform limit"
            );
            usize::MAX
        });
    let webdav_state = web::Data::new(WebDavState {
        prefix: webdav_config.prefix.clone(),
        payload_limit: webdav_config.payload_limit,
        xml_payload_limit: u64_to_usize(
            webdav_config.xml_payload_limit,
            "webdav.xml_payload_limit",
        )
        .unwrap_or_else(|_| {
            tracing::warn!(
                configured = webdav_config.xml_payload_limit,
                platform_limit = usize::MAX,
                "webdav.xml_payload_limit exceeds platform usize range; using platform limit"
            );
            usize::MAX
        }),
    });

    let auth_protection = web::Data::new(auth::WebdavAuthProtection::new(
        &rate_limit.auth,
        network_trust.trusted_proxies.clone(),
    ));

    cfg.service(
        web::scope(&webdav_config.prefix)
            .app_data(webdav_state)
            .app_data(auth_protection)
            .app_data(web::PayloadConfig::new(payload_limit))
            .default_service(web::to(webdav_handler)),
    );
}

#[cfg(test)]
mod handler_tests;
