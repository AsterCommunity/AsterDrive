//! API 路由：`share_public`。

#![cfg_attr(
    test,
    expect(
        clippy::wildcard_enum_match_arm,
        reason = "test code: a panic fails the test"
    )
)]
use crate::api::api_error_code::ApiErrorCode;
use crate::api::dto::batch::ArchiveDownloadReq;
use crate::api::dto::files::{ArchivePreviewQuery, DownloadQuery};
use crate::api::dto::share_public::DirectLinkQuery;
pub use crate::api::dto::share_public::VerifyPasswordReq;
use crate::api::dto::validate_request;
use crate::api::middleware::rate_limit;
use crate::api::pagination::FolderListQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::routes::files;
use crate::config::operations;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::AuditRequestInfo;
use crate::services::{
    files::archive::preview,
    files::{direct_link, file, preview_link},
    media::metadata,
    share,
    share::stream,
    share::ticket,
    task,
    user::profile,
};
use actix_web::FromRequest;
use actix_web::dev::Payload;
use actix_web::http::header;
use actix_web::{HttpRequest, HttpResponse, web};
use futures::future::LocalBoxFuture;

const SHARE_COOKIE_PREFIX: &str = "aster_share_";

fn thumbnail_pending_response() -> HttpResponse {
    HttpResponse::Accepted()
        .insert_header(("Retry-After", "2"))
        .finish()
}

fn media_metadata_response(lookup: metadata::MediaMetadataLookup) -> HttpResponse {
    match lookup {
        metadata::MediaMetadataLookup::Ready(info) => {
            HttpResponse::Ok().json(crate::api::response::success(info))
        }
        metadata::MediaMetadataLookup::Pending => HttpResponse::Accepted()
            .insert_header((header::RETRY_AFTER, "2"))
            .json(crate::api::response::empty_success()),
    }
}

fn share_cookie_name(token: &str) -> String {
    format!("{SHARE_COOKIE_PREFIX}{token}")
}

fn share_cookie_path(token: &str) -> String {
    format!("/api/v1/s/{token}")
}

/// Share password cookies follow the same request-scheme rule as Forge's
/// `CookieTransport::for_request`: the scheme of a configured public origin matching the
/// request host, otherwise the request's own scheme.
fn share_cookie_secure(
    request_origin: &aster_forge_utils::url::RequestOrigin,
    public_origins: &aster_forge_utils::url::PublicSiteOrigins,
) -> bool {
    matches!(
        public_origins
            .scheme_for(request_origin)
            .or(request_origin.scheme()),
        Some(aster_forge_utils::net::Scheme::Https)
    )
}

fn build_share_cookie(
    token: &str,
    value: String,
    secure: bool,
) -> actix_web::cookie_0_18::Cookie<'static> {
    actix_web::cookie_0_18::Cookie::build((share_cookie_name(token), value))
        .path(share_cookie_path(token))
        .http_only(true)
        .same_site(actix_web::cookie_0_18::SameSite::Lax)
        .secure(secure)
        // 服务端 verify_share_cookie 按同一时长校验时效，两处必须一致
        .max_age(actix_web::cookie_0_18::time::Duration::seconds(
            share::SHARE_COOKIE_MAX_AGE_SECS,
        ))
        .build()
}

fn share_cookie_value(req: &actix_web::HttpRequest, token: &str) -> Option<String> {
    req.cookie_0_18(&share_cookie_name(token))
        .map(|cookie| cookie.value().to_string())
}

fn share_cookie_binding(req: &actix_web::HttpRequest) -> share::ShareCookieBinding {
    let request_info = AuditRequestInfo::from_request(req);
    share::ShareCookieBinding::from_request_parts(
        request_info.user_agent.as_deref(),
        request_info.ip_address.as_deref(),
    )
}

/// 公开分享端点的 Cookie 访问证明。
///
/// `IGNORE_DOWNLOAD_LIMIT = false` 用于常规分享访问；`true` 仅用于已经
/// 通过独立会话或预览令牌控制下载计数的端点。
/// `REQUIRE_ARCHIVE_DOWNLOAD_ENABLED = true` 保留归档端点先检查功能开关、
/// 再检查 Cookie 的既有错误优先级。目标资源的分享范围校验仍由对应 share
/// service 负责。
pub struct ShareAccess<
    const IGNORE_DOWNLOAD_LIMIT: bool,
    const REQUIRE_ARCHIVE_DOWNLOAD_ENABLED: bool,
>;

/// Extractor type for share endpoints that count downloads normally.
pub type VerifiedShareAccess = ShareAccess<false, false>;
/// Extractor type for share endpoints whose download counting is handled by an
/// independent session or preview token.
pub type VerifiedShareAccessIgnoringDownloadLimit = ShareAccess<true, false>;
/// Extractor type for archive endpoints that require the archive download feature
/// flag in addition to a valid share cookie.
pub type VerifiedShareArchiveDownloadAccess = ShareAccess<false, true>;
/// Extractor type for paid archive endpoints: independent download counting plus
/// the archive download feature flag.
pub type VerifiedPaidShareArchiveDownloadAccess = ShareAccess<true, true>;

impl<const IGNORE_DOWNLOAD_LIMIT: bool, const REQUIRE_ARCHIVE_DOWNLOAD_ENABLED: bool> FromRequest
    for ShareAccess<IGNORE_DOWNLOAD_LIMIT, REQUIRE_ARCHIVE_DOWNLOAD_ENABLED>
{
    type Error = AsterError;
    type Future = LocalBoxFuture<'static, std::result::Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        let state = req.app_data::<web::Data<PrimaryAppState>>().cloned();
        let token = req.match_info().get("token").map(str::to_owned);
        let cookie_value = token
            .as_deref()
            .and_then(|token| share_cookie_value(req, token));
        let binding = state.as_ref().map(|_| share_cookie_binding(req));

        Box::pin(async move {
            let state =
                state.ok_or_else(|| AsterError::internal_error("PrimaryAppState not found"))?;
            let token = token.ok_or_else(|| {
                AsterError::internal_error("share token path parameter is missing")
            })?;
            let binding = binding.ok_or_else(|| {
                AsterError::internal_error("share cookie binding context is missing")
            })?;

            if REQUIRE_ARCHIVE_DOWNLOAD_ENABLED {
                ensure_share_archive_download_enabled(state.get_ref())?;
            }

            if IGNORE_DOWNLOAD_LIMIT {
                share::check_share_password_cookie_ignoring_download_limit(
                    state.get_ref(),
                    &token,
                    cookie_value.as_deref(),
                    &binding,
                )
                .await?;
            } else {
                share::check_share_password_cookie(
                    state.get_ref(),
                    &token,
                    cookie_value.as_deref(),
                    &binding,
                )
                .await?;
            }

            Ok(Self)
        })
    }
}

/// Extension methods for `DirectLinkQuery`.
impl DirectLinkQuery {
    pub(crate) fn force_download(&self) -> bool {
        self.download
            .as_deref()
            .map(|value| matches!(value, "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
    }
}

/// Builds the unauthenticated public share scope `/api/v1/s/{token}/...` with
/// public-tier rate limiting and a stricter limit on password verification.
pub fn routes(limits: &rate_limit::RateLimits) -> impl actix_web::dev::HttpServiceFactory + use<> {
    web::scope("/s")
        .wrap(limits.public())
        .route("/{token}", web::get().to(get_share_info))
        .service(
            web::resource("/{token}/verify")
                .wrap(limits.auth())
                .route(web::post().to(verify_password)),
        )
        .route("/{token}/preview-link", web::post().to(create_preview_link))
        .route("/{token}/archive-preview", web::get().to(archive_preview))
        .route(
            "/{token}/archive-download",
            web::post().to(archive_download),
        )
        .route(
            "/{token}/archive-download/{ticket}",
            web::get().to(archive_download_stream),
        )
        .route("/{token}/download", web::get().to(download_shared))
        .route(
            "/{token}/files/{file_id}/download",
            web::get().to(download_shared_folder_file_handler),
        )
        .route(
            "/{token}/files/{file_id}/preview-link",
            web::post().to(create_folder_file_preview_link),
        )
        .route(
            "/{token}/files/{file_id}/archive-preview",
            web::get().to(folder_file_archive_preview),
        )
        .route(
            "/{token}/stream-session",
            web::post().to(create_stream_session),
        )
        .route(
            "/{token}/files/{file_id}/stream-session",
            web::post().to(create_folder_file_stream_session),
        )
        .route(
            "/{token}/stream/{session_token}/{filename}",
            web::get().to(stream_shared_video),
        )
        .route("/{token}/content", web::get().to(list_shared_content))
        .route(
            "/{token}/folders/{folder_id}/content",
            web::get().to(list_shared_subfolder_content),
        )
        .route(
            "/{token}/folders/{folder_id}/ancestors",
            web::get().to(get_shared_subfolder_ancestors),
        )
        .route("/{token}/thumbnail", web::get().to(shared_thumbnail))
        .route(
            "/{token}/media-metadata",
            web::get().to(shared_media_metadata),
        )
        .route(
            "/{token}/image-preview",
            web::get().to(shared_image_preview),
        )
        .route(
            "/{token}/files/{file_id}/thumbnail",
            web::get().to(shared_folder_file_thumbnail),
        )
        .route(
            "/{token}/files/{file_id}/media-metadata",
            web::get().to(shared_folder_file_media_metadata),
        )
        .route(
            "/{token}/files/{file_id}/image-preview",
            web::get().to(shared_folder_file_image_preview),
        )
        .route("/{token}/avatar/{size}", web::get().to(shared_avatar))
}

/// Builds the short-link download routes `/d/{token}/{filename}` (direct link) and
/// `/pv/{token}/{filename}` (preview link) with public-tier rate limiting.
pub fn direct_routes(
    limits: &rate_limit::RateLimits,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    (
        web::resource("/d/{token}/{filename}")
            .wrap(limits.public())
            .route(web::get().to(download_direct)),
        web::resource("/pv/{token}/{filename}")
            .wrap(limits.public())
            .route(web::get().to(download_preview)),
    )
}

/// Returns the public metadata of a share (name, size, type, expiry), without any
/// file content.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}",
    tag = "shares",
    operation_id = "get_share_info",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Share info", body = inline(ApiResponse<share::SharePublicInfo>)),
        (status = 404, description = "Share not found or expired"),
    ),
)]
pub async fn get_share_info(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let info = share::get_share_info(state.get_ref(), &path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(info)))
}

/// Verifies a password-protected share's password and sets the signed access cookie
/// for subsequent share requests.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/verify",
    tag = "shares",
    operation_id = "verify_share_password",
    params(("token" = String, Path, description = "Share token")),
    request_body = VerifyPasswordReq,
    responses(
        (status = 200, description = "Password verified"),
        (status = 401, description = "Wrong password"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn verify_password(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    body: web::Json<VerifyPasswordReq>,
    req: actix_web::HttpRequest,
) -> Result<HttpResponse> {
    let request_origin = crate::config::site_url::request_origin(&req)?;
    let public_origins =
        crate::config::site_url::public_site_origins(state.get_ref().runtime_config());
    let secure = share_cookie_secure(&request_origin, &public_origins);
    let binding = share_cookie_binding(&req);
    let result =
        share::verify_password_and_sign(state.get_ref(), &path, &body.password, &binding).await?;
    let cookie = build_share_cookie(path.as_str(), result.cookie_signature, secure);

    Ok(HttpResponse::Ok()
        .cookie_0_18(cookie)
        .json(crate::api::response::empty_success()))
}

/// Creates a preview link token for a shared file, bound to the request origin.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/preview-link",
    tag = "shares",
    operation_id = "create_shared_file_preview_link",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Preview link", body = inline(ApiResponse<crate::services::files::preview_link::PreviewLinkInfo>)),
        (status = 403, description = "Password required"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn create_preview_link(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccessIgnoringDownloadLimit,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    let request_origin = crate::config::site_url::request_origin(&req)?;
    let link = preview_link::create_token_for_shared_file_for_origin(
        state.get_ref(),
        &token,
        &request_origin,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(link)))
}

/// Returns an archive preview manifest for a shared archive file; queues generation
/// and returns 202 while it is being built.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/archive-preview",
    tag = "shares",
    operation_id = "get_shared_file_archive_preview",
    params(("token" = String, Path, description = "Share token"), ArchivePreviewQuery),
    responses(
        (status = 200, description = "Archive preview manifest", body = inline(ApiResponse<preview::ArchivePreviewManifest>)),
        (status = 202, description = "Archive preview generation has been queued"),
        (status = 304, description = "Archive preview not modified"),
        (status = 400, description = "Not a supported archive or archive rejected by limits"),
        (status = 403, description = "Password required or archive preview disabled"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn archive_preview(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    query: web::Query<ArchivePreviewQuery>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    match preview::preview_shared_file(state.get_ref(), &token, query.filename_encoding).await? {
        preview::ArchivePreviewManifestLookup::Ready(manifest) => {
            files::archive_preview_manifest_response(
                manifest,
                req.headers()
                    .get(header::IF_NONE_MATCH)
                    .and_then(|value| value.to_str().ok()),
                "public, max-age=0, must-revalidate",
            )
        }
        preview::ArchivePreviewManifestLookup::Pending => {
            Ok(files::archive_preview_pending_response())
        }
    }
}

/// Issues a one-time ticket for streaming an archive of the shared selection,
/// subject to the share's download limits.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/archive-download",
    tag = "shares",
    operation_id = "create_shared_archive_download",
    params(("token" = String, Path, description = "Share token")),
    request_body = ArchiveDownloadReq,
    responses(
        (status = 200, description = "Shared archive download ticket", body = inline(ApiResponse<ticket::StreamTicketInfo>)),
        (status = 400, description = "Invalid archive selection"),
        (status = 403, description = "Password required, download limit, file outside shared folder, or archive downloads disabled"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn archive_download(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    body: web::Json<ArchiveDownloadReq>,
    _access: VerifiedShareArchiveDownloadAccess,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    let body = body.into_inner();
    validate_request(&body)?;
    let ticket = ticket::create_shared_archive_download_ticket(
        state.get_ref(),
        &token,
        &task::types::CreateArchiveTaskParams {
            file_ids: body.file_ids,
            folder_ids: body.folder_ids,
            archive_name: body.archive_name,
        },
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(ticket)))
}

/// Streams the shared archive for a previously issued download ticket, counting
/// against the share's download limit.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/archive-download/{ticket}",
    tag = "shares",
    operation_id = "download_shared_archive",
    params(
        ("token" = String, Path, description = "Share token"),
        ("ticket" = String, Path, description = "Shared archive download ticket")
    ),
    responses(
        (status = 200, description = "Shared archive stream download"),
        (status = 400, description = "Invalid ticket"),
        (status = 403, description = "Password required, download limit, file outside shared folder, or archive downloads disabled"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn archive_download_stream(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, String)>,
    _access: VerifiedPaidShareArchiveDownloadAccess,
) -> Result<HttpResponse> {
    let (token, ticket) = path.into_inner();
    let params =
        ticket::resolve_shared_archive_download_ticket(state.get_ref(), &token, &ticket).await?;
    task::archive::stream_shared_archive_download(state.get_ref(), &token, params).await
}

/// Creates a streaming session for a shared media file, bound to the request
/// origin, for later Range-based playback.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/stream-session",
    tag = "shares",
    operation_id = "create_shared_file_stream_session",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Stream session", body = inline(ApiResponse<crate::services::share::stream::ShareStreamSessionInfo>)),
        (status = 403, description = "Password required or download limit"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn create_stream_session(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    let request_origin = crate::config::site_url::request_origin(&req)?;
    let session =
        stream::create_session_for_shared_file_for_origin(state.get_ref(), &token, &request_origin)
            .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(session)))
}

/// Rejects shared archive downloads while the feature is disabled by the administrator.
fn ensure_share_archive_download_enabled(state: &PrimaryAppState) -> Result<()> {
    if !operations::archive_download_share_enabled(state.runtime_config()) {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::ArchiveDownloadShareDisabled,
            "archive downloads for shared files are disabled by the administrator",
        ));
    }
    Ok(())
}

/// Downloads the shared file's content, counting against the share's download
/// limit; honors `If-None-Match` and Range requests (200/206/304).
#[aster_forge_api_docs_macros::path(
    get,
	path = "/api/v1/s/{token}/download",
	tag = "shares",
	operation_id = "download_shared_file",
	params(("token" = String, Path, description = "Share token"), DownloadQuery),
    responses(
        (status = 200, description = "File content"),
        (status = 206, description = "Partial file content"),
        (status = 403, description = "Password required or download limit"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn download_shared(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    query: web::Query<DownloadQuery>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccessIgnoringDownloadLimit,
) -> Result<HttpResponse> {
    let range_header = req.headers().get(header::RANGE);
    let has_range = range_header.is_some();

    let outcome = file::record_download_result(
        state.get_ref(),
        "share",
        has_range,
        share::download_shared_file_with_disposition_and_range_header(
            state.get_ref(),
            &path,
            files::access::download_disposition_from_query(&query)?,
            req.headers()
                .get("If-None-Match")
                .and_then(|v| v.to_str().ok()),
            range_header,
        ),
    )
    .await?;
    Ok(file::outcome_to_response(outcome))
}

/// Short-link download endpoint for direct-link tokens (`/d/...`); supports Range
/// and conditional requests and counts the download.
pub async fn download_direct(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, String)>,
    query: web::Query<DirectLinkQuery>,
    req: actix_web::HttpRequest,
) -> Result<HttpResponse> {
    let (token, filename) = path.into_inner();
    let range_header = req.headers().get(header::RANGE);
    let has_range = range_header.is_some();
    let outcome = file::record_download_result(
        state.get_ref(),
        "direct_link",
        has_range,
        direct_link::download_file(
            state.get_ref(),
            &token,
            &filename,
            query.force_download(),
            req.headers()
                .get("If-None-Match")
                .and_then(|v| v.to_str().ok()),
            range_header,
        ),
    )
    .await?;
    Ok(file::outcome_to_response(outcome))
}

/// Short-link download endpoint for preview-link tokens (`/pv/...`); supports Range
/// and conditional requests without counting a download.
pub async fn download_preview(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, String)>,
    req: actix_web::HttpRequest,
) -> Result<HttpResponse> {
    let (token, filename) = path.into_inner();
    let range_header = req.headers().get(header::RANGE);
    let has_range = range_header.is_some();
    let outcome = file::record_download_result(
        state.get_ref(),
        "preview_link",
        has_range,
        preview_link::download_file(
            state.get_ref(),
            &token,
            &filename,
            req.headers()
                .get("If-None-Match")
                .and_then(|v| v.to_str().ok()),
            range_header,
        ),
    )
    .await?;
    Ok(file::outcome_to_response(outcome))
}

/// Streams a shared media file for a streaming session, supporting Range-based
/// playback; the share's download limit is charged once when the session is created,
/// not for each Range request.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/stream/{session_token}/{filename}",
    tag = "shares",
    operation_id = "stream_shared_video",
    params(
        ("token" = String, Path, description = "Share token"),
        ("session_token" = String, Path, description = "Stream session token"),
        ("filename" = String, Path, description = "File name")
    ),
    responses(
        (status = 200, description = "File content"),
        (status = 206, description = "Partial file content"),
        (status = 403, description = "Password required or download limit"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn stream_shared_video(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, String, String)>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccessIgnoringDownloadLimit,
) -> Result<HttpResponse> {
    let (token, session_token, filename) = path.into_inner();
    let range_header = req.headers().get(header::RANGE);
    let has_range = range_header.is_some();
    let outcome = file::record_download_result(
        state.get_ref(),
        "share_stream",
        has_range,
        stream::stream_file(
            state.get_ref(),
            &token,
            &session_token,
            &filename,
            range_header,
        ),
    )
    .await?;
    Ok(file::outcome_to_response(outcome))
}

/// Downloads one file inside a shared folder, counting against the share's download
/// limit; honors `If-None-Match` and Range requests (200/206/304).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/files/{file_id}/download",
    tag = "shares",
    operation_id = "download_shared_folder_file",
	params(
		("token" = String, Path, description = "Share token"),
		("file_id" = i64, Path, description = "File ID inside shared folder"),
		DownloadQuery
	),
    responses(
        (status = 200, description = "File content"),
        (status = 206, description = "Partial file content"),
        (status = 403, description = "Password required or file outside shared folder"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn download_shared_folder_file_handler(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    query: web::Query<DownloadQuery>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccessIgnoringDownloadLimit,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();
    let range_header = req.headers().get(header::RANGE);
    let has_range = range_header.is_some();

    let outcome = file::record_download_result(
        state.get_ref(),
        "share",
        has_range,
        share::download_shared_folder_file_with_disposition_and_range_header(
            state.get_ref(),
            &token,
            file_id,
            files::access::download_disposition_from_query(&query)?,
            req.headers()
                .get("If-None-Match")
                .and_then(|v| v.to_str().ok()),
            range_header,
        ),
    )
    .await?;
    Ok(file::outcome_to_response(outcome))
}

/// Creates a preview link token for one file inside a shared folder, bound to the
/// request origin.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/files/{file_id}/preview-link",
    tag = "shares",
    operation_id = "create_shared_folder_file_preview_link",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder")
    ),
    responses(
        (status = 200, description = "Preview link", body = inline(ApiResponse<crate::services::files::preview_link::PreviewLinkInfo>)),
        (status = 403, description = "Password required or file outside shared folder"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn create_folder_file_preview_link(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccessIgnoringDownloadLimit,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    let request_origin = crate::config::site_url::request_origin(&req)?;
    let link = preview_link::create_token_for_shared_folder_file_for_origin(
        state.get_ref(),
        &token,
        file_id,
        &request_origin,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(link)))
}

/// Returns an archive preview manifest for one file inside a shared folder; queues
/// generation and returns 202 while it is being built.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/files/{file_id}/archive-preview",
    tag = "shares",
    operation_id = "get_shared_folder_file_archive_preview",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder"),
        ArchivePreviewQuery
    ),
    responses(
        (status = 200, description = "Archive preview manifest", body = inline(ApiResponse<preview::ArchivePreviewManifest>)),
        (status = 202, description = "Archive preview generation has been queued"),
        (status = 304, description = "Archive preview not modified"),
        (status = 400, description = "Not a supported archive or archive rejected by limits"),
        (status = 403, description = "Password required, file outside shared folder, or archive preview disabled"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn folder_file_archive_preview(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    req: actix_web::HttpRequest,
    query: web::Query<ArchivePreviewQuery>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    match preview::preview_shared_folder_file(
        state.get_ref(),
        &token,
        file_id,
        query.filename_encoding,
    )
    .await?
    {
        preview::ArchivePreviewManifestLookup::Ready(manifest) => {
            files::archive_preview_manifest_response(
                manifest,
                req.headers()
                    .get(header::IF_NONE_MATCH)
                    .and_then(|value| value.to_str().ok()),
                "public, max-age=0, must-revalidate",
            )
        }
        preview::ArchivePreviewManifestLookup::Pending => {
            Ok(files::archive_preview_pending_response())
        }
    }
}

/// Creates a streaming session for one media file inside a shared folder, bound to
/// the request origin.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/s/{token}/files/{file_id}/stream-session",
    tag = "shares",
    operation_id = "create_shared_folder_file_stream_session",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder")
    ),
    responses(
        (status = 200, description = "Stream session", body = inline(ApiResponse<crate::services::share::stream::ShareStreamSessionInfo>)),
        (status = 403, description = "Password required or file outside shared folder"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn create_folder_file_stream_session(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    let request_origin = crate::config::site_url::request_origin(&req)?;
    let session = stream::create_session_for_shared_folder_file_for_origin(
        state.get_ref(),
        &token,
        file_id,
        &request_origin,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(session)))
}

/// Lists the contents of the shared folder root.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/content",
    tag = "shares",
    operation_id = "list_shared_content",
    params(("token" = String, Path, description = "Share token"), FolderListQuery),
    responses(
        (status = 200, description = "Folder contents", body = inline(ApiResponse<crate::services::files::folder::FolderContents>)),
        (status = 403, description = "Password required"),
        (status = 404, description = "Share not found"),
    ),
)]
pub async fn list_shared_content(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    query: web::Query<FolderListQuery>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let params = crate::services::files::folder::FolderListParams::from_query(&query.0)?;
    let contents = share::list_shared_folder(state.get_ref(), &path, &params).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(contents)))
}

/// Lists the contents of a subfolder inside a shared folder.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/folders/{folder_id}/content",
    tag = "shares",
    operation_id = "list_shared_subfolder_content",
    params(
        ("token" = String, Path, description = "Share token"),
        ("folder_id" = i64, Path, description = "Subfolder ID inside shared folder"),
        FolderListQuery,
    ),
    responses(
        (status = 200, description = "Subfolder contents", body = inline(ApiResponse<crate::services::files::folder::FolderContents>)),
        (status = 403, description = "Password required or folder outside shared scope"),
        (status = 404, description = "Share or folder not found"),
    )
)]
pub async fn list_shared_subfolder_content(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    query: web::Query<FolderListQuery>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, folder_id) = path.into_inner();

    let params = crate::services::files::folder::FolderListParams::from_query(&query.0)?;
    let contents =
        share::list_shared_subfolder(state.get_ref(), &token, folder_id, &params).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(contents)))
}

/// Returns the ancestor chain of a subfolder inside a shared folder, from the
/// shared root down to it.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/folders/{folder_id}/ancestors",
    tag = "shares",
    operation_id = "get_shared_subfolder_ancestors",
    params(
        ("token" = String, Path, description = "Share token"),
        ("folder_id" = i64, Path, description = "Subfolder ID inside shared folder"),
    ),
    responses(
        (status = 200, description = "Folder ancestors relative to the shared root", body = inline(ApiResponse<Vec<crate::services::files::folder::FolderAncestorItem>>)),
        (status = 403, description = "Password required or folder outside shared scope"),
        (status = 404, description = "Share or folder not found"),
    ),
)]
pub async fn get_shared_subfolder_ancestors(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, folder_id) = path.into_inner();

    let ancestors =
        share::get_shared_subfolder_ancestors(state.get_ref(), &token, folder_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(ancestors)))
}

/// Returns the share owner's avatar image in WebP format at the requested size
/// (512 or 1024).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/avatar/{size}",
    tag = "shares",
    operation_id = "shared_avatar",
    params(
        ("token" = String, Path, description = "Share token"),
        ("size" = u32, Path, description = "Avatar size (512 or 1024)"),
    ),
    responses(
        (status = 200, description = "Share owner avatar image (WebP)"),
        (status = 403, description = "Password required"),
        (status = 404, description = "Share or avatar not found"),
    )
)]
pub async fn shared_avatar(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, u32)>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, size) = path.into_inner();

    let bytes = share::get_share_avatar_bytes(state.get_ref(), &token, size).await?;
    Ok(profile::avatar_image_response(bytes))
}

/// Returns the shared file's thumbnail as WebP; queues generation and returns 202
/// while it is being built.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/thumbnail",
    tag = "shares",
    operation_id = "shared_thumbnail",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Thumbnail image (WebP)"),
        (status = 202, description = "Thumbnail generation accepted"),
        (status = 304, description = "Thumbnail not modified"),
        (status = 400, description = "Thumbnail not supported for this file type"),
        (status = 403, description = "Password required"),
        (status = 412, description = "Storage backend is disabled or not ready"),
        (status = 404, description = "Share or file not found, or thumbnail unavailable"),
        (status = 500, description = "Unexpected thumbnail generation failure"),
    ),
)]
pub async fn shared_thumbnail(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let result = share::get_shared_thumbnail(state.get_ref(), &path).await?;
    let if_none_match = req
        .headers()
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());

    match result {
        Some(result) => Ok(files::thumbnail_response(
            result,
            if_none_match,
            "public, max-age=0, must-revalidate".to_string(),
        )),
        None => Ok(thumbnail_pending_response()),
    }
}

/// Returns the shared file's image preview as WebP; queues generation and returns
/// 202 while it is being built.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/image-preview",
    tag = "shares",
    operation_id = "shared_image_preview",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Image preview (WebP)"),
        (status = 202, description = "Image preview is being generated"),
        (status = 304, description = "Image preview not modified"),
        (status = 400, description = "Image preview not supported for this file type"),
        (status = 403, description = "Password required"),
        (status = 412, description = "Storage backend is disabled or not ready"),
        (status = 404, description = "Share or file not found"),
        (status = 500, description = "Unexpected image preview generation failure"),
    ),
)]
pub async fn shared_image_preview(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    let result = share::get_shared_image_preview(state.get_ref(), &token).await?;
    let if_none_match = req
        .headers()
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());

    match result {
        Some(result) => Ok(files::image_preview_response(
            result,
            if_none_match,
            "public, max-age=0, must-revalidate".to_string(),
        )),
        None => Ok(thumbnail_pending_response()),
    }
}

/// Returns the media metadata extracted from the shared file's blob; returns 202
/// while extraction is still in progress.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/media-metadata",
    tag = "shares",
    operation_id = "shared_file_media_metadata",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, description = "Blob media metadata", body = inline(ApiResponse<metadata::MediaMetadataInfo>)),
        (status = 202, description = "Media metadata extraction in progress"),
        (status = 403, description = "Password required"),
        (status = 404, description = "Share or file not found"),
    ),
)]
pub async fn shared_media_metadata(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let token = path.into_inner();

    let lookup = share::get_shared_media_metadata(state.get_ref(), &token).await?;
    Ok(media_metadata_response(lookup))
}

/// Returns the thumbnail of one file inside a shared folder as WebP.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/files/{file_id}/thumbnail",
    tag = "shares",
    operation_id = "shared_folder_file_thumbnail",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder")
    ),
    responses(
        (status = 200, description = "Thumbnail image (WebP)"),
        (status = 202, description = "Thumbnail generation accepted"),
        (status = 304, description = "Thumbnail not modified"),
        (status = 400, description = "Thumbnail not supported for this file type"),
        (status = 403, description = "Password required or file outside shared scope"),
        (status = 412, description = "Storage backend is disabled or not ready"),
        (status = 404, description = "Share or file not found, or thumbnail unavailable"),
        (status = 500, description = "Unexpected thumbnail generation failure"),
    )
)]
pub async fn shared_folder_file_thumbnail(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    let result = share::get_shared_folder_file_thumbnail(state.get_ref(), &token, file_id).await?;
    let if_none_match = req
        .headers()
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());

    match result {
        Some(result) => Ok(files::thumbnail_response(
            result,
            if_none_match,
            "public, max-age=0, must-revalidate".to_string(),
        )),
        None => Ok(thumbnail_pending_response()),
    }
}

/// Returns the media metadata of one file inside a shared folder; returns 202 while
/// extraction is still in progress.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/files/{file_id}/media-metadata",
    tag = "shares",
    operation_id = "shared_folder_file_media_metadata",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder")
    ),
    responses(
        (status = 200, description = "Blob media metadata", body = inline(ApiResponse<metadata::MediaMetadataInfo>)),
        (status = 202, description = "Media metadata extraction in progress"),
        (status = 403, description = "Password required or file outside shared scope"),
        (status = 404, description = "Share or file not found"),
    )
)]
pub async fn shared_folder_file_media_metadata(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    let lookup =
        share::get_shared_folder_file_media_metadata(state.get_ref(), &token, file_id).await?;
    Ok(media_metadata_response(lookup))
}

/// Returns the image preview of one file inside a shared folder as WebP.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/s/{token}/files/{file_id}/image-preview",
    tag = "shares",
    operation_id = "shared_folder_file_image_preview",
    params(
        ("token" = String, Path, description = "Share token"),
        ("file_id" = i64, Path, description = "File ID inside shared folder")
    ),
    responses(
        (status = 200, description = "Image preview (WebP)"),
        (status = 202, description = "Image preview is being generated"),
        (status = 304, description = "Image preview not modified"),
        (status = 400, description = "Image preview not supported for this file type"),
        (status = 403, description = "Password required or file outside shared scope"),
        (status = 412, description = "Storage backend is disabled or not ready"),
        (status = 404, description = "Share or file not found"),
        (status = 500, description = "Unexpected image preview generation failure"),
    )
)]
pub async fn shared_folder_file_image_preview(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(String, i64)>,
    req: actix_web::HttpRequest,
    _access: VerifiedShareAccess,
) -> Result<HttpResponse> {
    let (token, file_id) = path.into_inner();

    let result =
        share::get_shared_folder_file_image_preview(state.get_ref(), &token, file_id).await?;
    let if_none_match = req
        .headers()
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());

    match result {
        Some(result) => Ok(files::image_preview_response(
            result,
            if_none_match,
            "public, max-age=0, must-revalidate".to_string(),
        )),
        None => Ok(thumbnail_pending_response()),
    }
}

#[cfg(test)]
mod tests {
    use super::{direct_routes, routes};
    use crate::config::{Config, DatabaseConfig, RateLimitConfig};
    use crate::db::repository::{file_repo, folder_repo};
    use crate::runtime::PrimaryAppState;
    use crate::services::{mail::sender, media::processing, share};
    use crate::storage::drivers::local::LocalDriver;
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use actix_web::body;
    use actix_web::http::{StatusCode, header};
    use actix_web::{App, HttpResponse, test, web};
    use aster_drive_model::entities::{file, file_blob, folder, user};
    use aster_drive_model::types::BackgroundTaskStatus;
    use aster_drive_storage::StorageDriver;
    use aster_forge_cache as cache;
    use aster_forge_cache::CacheConfig;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder};
    use sea_orm::{ActiveModelTrait, Set};
    use std::io::Cursor;
    use std::sync::Arc;

    #[actix_web::test]
    async fn share_cookie_secure_follows_public_site_origin_then_request_scheme() {
        use super::share_cookie_secure;
        use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
        use aster_forge_utils::url::PublicSiteOrigins;

        let request = |scheme, host| {
            TrustedProxies::default().request_origin(
                "192.0.2.10".parse().unwrap(),
                OriginFields {
                    scheme,
                    host: Some(host),
                    forwarded_proto: None,
                    forwarded_host: None,
                },
            )
        };
        let no_origins = PublicSiteOrigins::default();
        assert!(share_cookie_secure(
            &request(Scheme::Https, "drive.example.com"),
            &no_origins
        ));
        assert!(!share_cookie_secure(
            &request(Scheme::Http, "drive.example.com"),
            &no_origins
        ));

        let https_origin: PublicSiteOrigins = r#"["https://drive.example.com"]"#.parse().unwrap();
        assert!(share_cookie_secure(
            &request(Scheme::Http, "drive.example.com"),
            &https_origin
        ));
        assert!(!share_cookie_secure(
            &request(Scheme::Http, "other.example.com"),
            &https_origin
        ));

        let http_origin: PublicSiteOrigins = r#"["http://drive.example.com"]"#.parse().unwrap();
        assert!(!share_cookie_secure(
            &request(Scheme::Https, "drive.example.com"),
            &http_origin
        ));
        assert!(share_cookie_secure(
            &request(Scheme::Https, "other.example.com"),
            &http_origin
        ));
    }

    async fn latest_image_preview_task(
        state: &PrimaryAppState,
        display_name: &str,
    ) -> aster_forge_tasks::TaskView {
        let page = state
            .task_queue()
            .list(
                &aster_forge_tasks::TaskFilter {
                    kind: aster_forge_tasks::TaskKindFilter::Only(
                        aster_forge_tasks::TaskKindName::new("image_preview_generate"),
                    ),
                    statuses: &[],
                    subject: None,
                },
                aster_forge_api::PageLimit::new(100, 100),
                None,
            )
            .await
            .expect("image preview task lookup should succeed");
        page.items
            .into_iter()
            .find_map(|entry| match entry {
                aster_forge_tasks::TaskEntry::Task(view) if view.display_name() == display_name => {
                    Some(view)
                }
                _ => None,
            })
            .expect("image preview cache miss should enqueue a task")
    }

    fn task_status(view: &aster_forge_tasks::TaskView) -> BackgroundTaskStatus {
        crate::services::task::types::status_from_forge(view.lifecycle().phase.status())
    }

    fn tiny_png() -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        let encoder = PngEncoder::new(&mut buf);
        encoder
            .write_image(&[255, 0, 0], 1, 1, ColorType::Rgb8.into())
            .expect("test png should encode");
        buf.into_inner()
    }

    fn image_preview_blob_hash() -> String {
        aster_forge_crypto::sha256_hex(&tiny_png())
    }

    async fn build_share_image_preview_route_state()
    -> (PrimaryAppState, user::Model, file::Model, folder::Model) {
        let temp_root = std::env::temp_dir().join(format!(
            "asterdrive-share-image-preview-route-{}",
            uuid::Uuid::new_v4()
        ));
        tokio::fs::create_dir_all(&temp_root)
            .await
            .expect("share image preview route temp root should exist");

        let db = crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("share image preview route database should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

        let now = crate::test_support::test_now();
        let storage_root = temp_root.join("storage");
        tokio::fs::create_dir_all(&storage_root)
            .await
            .expect("share image preview route storage root should exist");
        let mut policy = crate::storage::connectors::test_support::local_policy(
            storage_root.to_string_lossy().into_owned(),
        );
        policy.name = "Share Image Preview Route Policy".to_string();
        policy.is_default = true;
        policy.chunk_size = 5_242_880;
        let policy = crate::storage::connectors::test_support::insertable_policy(policy)
            .insert(&db)
            .await
            .expect("share image preview route policy should insert");

        let source_bytes = tiny_png();
        let source_hash = aster_forge_crypto::sha256_hex(&source_bytes);
        let driver = Arc::new(
            LocalDriver::new(&storage_root.to_string_lossy())
                .expect("share image preview route local driver should build"),
        );
        let source_path = "objects/source.png";
        driver
            .put(source_path, &source_bytes)
            .await
            .expect("share image preview route source object should write");
        let blob = file_repo::create_blob(
            &db,
            file_blob::ActiveModel {
                hash: Set(source_hash),
                size: Set(aster_forge_utils::numbers::usize_to_i64(
                    source_bytes.len(),
                    "share image preview route source size",
                )
                .expect("share image preview route source size should fit i64")),
                policy_id: Set(policy.id),
                storage_path: Set(Some(source_path.to_string())),
                thumbnail_path: Set(None),
                thumbnail_processor: Set(None),
                thumbnail_version: Set(None),
                ref_count: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
            crate::test_support::test_now(),
        )
        .await
        .expect("share image preview route blob should insert");

        let driver_registry =
            Arc::new(DriverRegistry::noop().expect("built-in storage connector registry"));
        driver_registry.insert_for_test(policy.id, driver);
        let policy_snapshot = Arc::new(PolicySnapshot::new());
        driver_registry
            .reload_policy_snapshot(&policy_snapshot, &db)
            .await
            .expect("share image preview route policy snapshot should reload");

        let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
        let cache = cache::create_cache(
            &CacheConfig {
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("test memory cache should build");
        let mut config = Config::default();
        config.server.temp_dir = temp_root.join(".tmp").to_string_lossy().into_owned();
        config.server.upload_temp_dir = temp_root.join(".uploads").to_string_lossy().into_owned();

        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
        let outbox_dispatcher = forge_stores.mail_outbox(
            runtime_config.clone(),
            aster_forge_mail::testing::MemoryMailSender::default().sender(),
        );
        let state = PrimaryAppState {
            account_kernel: forge_stores
                .account_kernel(
                    &db,
                    runtime_config.clone(),
                    config.clone(),
                    cache.clone(),
                    &outbox_dispatcher,
                )
                .await,
            audit_writer: forge_stores.audit_writer.clone(),
            clock: forge_stores.clock.clone(),
            audit_store: forge_stores.audit_store.clone(),
            account_store: forge_stores.account_store.clone(),
            audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
            logging_health: Default::default(),
            logging_sink_baseline: Default::default(),
            system_config: forge_stores.system_config.clone(),
            runtime_lease_store: forge_stores.runtime_lease_store.clone(),
            scheduled_task_store: forge_stores.scheduled_task_store.clone(),
            mail_outbox_store: forge_stores.mail_outbox_store.clone(),
            db_handles: aster_forge_db::DbHandles::single(db),
            driver_registry,
            runtime_config: runtime_config.clone(),
            policy_snapshot,
            config: Arc::new(config),
            cache,
            config_sync: crate::test_support::disabled_config_sync(),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: sender::runtime_sender(runtime_config.clone()),
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
            mail_outbox: outbox_dispatcher,
            task_queue: forge_stores.task_queue.clone(),
        };
        let user = crate::runtime::test_support::create_test_account(
            &state,
            "shareuser",
            "share-preview-route@example.com",
        )
        .await
        .expect("share image preview route user should be created");
        let folder = folder_repo::create(
            state.writer_db(),
            folder::ActiveModel {
                name: Set("shared-folder".to_string()),
                parent_id: Set(None),
                team_id: Set(None),
                owner_user_id: Set(Some(user.id)),
                created_by_user_id: Set(Some(user.id)),
                created_by_username: Set(user.username.clone()),
                policy_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                ..Default::default()
            },
        )
        .await
        .expect("share image preview route folder should insert");
        let file = file_repo::create_with_blob(
            state.writer_db(),
            file_repo::CreateFileWithBlobInput {
                name: "source.png",
                folder_id: Some(folder.id),
                team_id: None,
                blob_id: blob.id,
                size: blob.size,
                owner_user_id: Some(user.id),
                created_by_user_id: Some(user.id),
                created_by_username: &user.username,
                mime_type: "image/png",
                now,
            },
        )
        .await
        .expect("share image preview route file should insert");

        (state, user, file, folder)
    }

    async fn init_share_app(
        state: PrimaryAppState,
    ) -> impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    > {
        let limits =
            crate::api::middleware::rate_limit::test_support::limits(&RateLimitConfig::default())
                .await;
        test::init_service(
            App::new()
                .app_data(web::Data::new(state))
                .service(web::scope("/api/v1").service(routes(&limits))),
        )
        .await
    }

    #[actix_web::test]
    async fn direct_routes_do_not_shadow_later_root_services() {
        let limits =
            crate::api::middleware::rate_limit::test_support::limits(&RateLimitConfig::default())
                .await;
        let app = test::init_service(
            App::new()
                .service(direct_routes(&limits))
                .route(
                    "/",
                    web::get().to(|| async { HttpResponse::Ok().body("root") }),
                )
                .route(
                    "/after",
                    web::get().to(|| async { HttpResponse::Ok().finish() }),
                ),
        )
        .await;

        let root_req = test::TestRequest::get().uri("/").to_request();
        let root_resp = test::call_service(&app, root_req).await;
        assert_eq!(root_resp.status(), StatusCode::OK);
        let root_body = body::to_bytes(root_resp.into_body())
            .await
            .expect("root response body should be readable");
        assert_eq!(root_body.as_ref(), b"root");

        let after_req = test::TestRequest::get().uri("/after").to_request();
        let after_resp = test::call_service(&app, after_req).await;
        assert_eq!(after_resp.status(), StatusCode::OK);
    }

    #[actix_web::test]
    async fn shared_image_preview_enqueues_background_task_on_cache_miss() {
        let (state, user, file, _) = build_share_image_preview_route_state().await;
        let share = share::create_share(
            &state,
            user.id,
            share::ShareTarget::file(file.id),
            None,
            None,
            0,
        )
        .await
        .expect("file share should create");
        let app = init_share_app(state.clone()).await;

        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/api/v1/s/{}/image-preview", share.token))
                .to_request(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "2");
        let task = latest_image_preview_task(
            &state,
            &format!(
                "Generate image preview for blob #{} via AsterDrive built-in",
                file.blob_id
            ),
        )
        .await;
        assert_eq!(task_status(&task), BackgroundTaskStatus::Pending);
        let body = body::to_bytes(response.into_body())
            .await
            .expect("shared image preview 202 body should read");
        assert!(body.is_empty());
    }

    #[actix_web::test]
    async fn shared_image_preview_returns_cached_webp_and_honors_if_none_match() {
        let (state, user, file, _) = build_share_image_preview_route_state().await;
        let share = share::create_share(
            &state,
            user.id,
            share::ShareTarget::file(file.id),
            None,
            None,
            0,
        )
        .await
        .expect("file share should create");
        let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
            .await
            .expect("share image preview route blob should load");
        processing::generate_and_store_image_preview(&state, &blob, &file.name, &file.mime_type)
            .await
            .expect("share image preview route cache should pre-generate");
        let app = init_share_app(state.clone()).await;

        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/api/v1/s/{}/image-preview", share.token))
                .to_request(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/webp"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=0, must-revalidate"
        );
        let etag = response
            .headers()
            .get(header::ETAG)
            .expect("shared image preview response should include ETag")
            .to_str()
            .expect("shared image preview ETag should be valid header")
            .to_string();
        let expected_etag = format!(
            "\"{}\"",
            processing::image_preview_etag_value_for(
                &image_preview_blob_hash(),
                crate::services::files::thumbnail::IMAGES_THUMBNAIL_PROCESSOR_NAMESPACE,
                crate::services::files::thumbnail::CURRENT_IMAGE_PREVIEW_VERSION,
            )
        );
        assert_eq!(etag, expected_etag);
        let body = body::to_bytes(response.into_body())
            .await
            .expect("shared image preview route response body should read");
        assert!(!body.is_empty());

        let not_modified = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/api/v1/s/{}/image-preview", share.token))
                .insert_header((header::IF_NONE_MATCH, etag))
                .to_request(),
        )
        .await;

        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_modified.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=0, must-revalidate"
        );
        let body = body::to_bytes(not_modified.into_body())
            .await
            .expect("shared image preview route 304 response body should read");
        assert!(body.is_empty());
    }

    #[actix_web::test]
    async fn shared_folder_file_image_preview_enqueues_background_task_on_cache_miss() {
        let (state, user, file, folder) = build_share_image_preview_route_state().await;
        let share = share::create_share(
            &state,
            user.id,
            share::ShareTarget::folder(folder.id),
            None,
            None,
            0,
        )
        .await
        .expect("folder share should create");
        let app = init_share_app(state.clone()).await;

        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!(
                    "/api/v1/s/{}/files/{}/image-preview",
                    share.token, file.id
                ))
                .to_request(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "2");
        let task = latest_image_preview_task(
            &state,
            &format!(
                "Generate image preview for blob #{} via AsterDrive built-in",
                file.blob_id
            ),
        )
        .await;
        assert_eq!(task_status(&task), BackgroundTaskStatus::Pending);
    }
}
