//! API 路由：`frontend`。

use crate::config::branding;
use crate::runtime::PrimaryAppState;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_utils::html::escape_html;
use rust_embed::Embed;
use std::path::PathBuf;

#[derive(Embed)]
#[folder = "$ASTER_FRONTEND_DIST_DIR"]
struct FrontendAssets;

/// 运行时可覆盖的前端目录
const CUSTOM_FRONTEND_DIR: &str = "./frontend-override";
const FILE_NOT_FOUND_MESSAGE: &str = "File not found";
const INDEX_CACHE_CONTROL: &str = "no-cache";
const IMMUTABLE_ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const STATIC_ASSET_CACHE_CONTROL: &str = "public, max-age=86400";
const PWA_CACHE_CONTROL: &str = "no-cache";

/// 响应头版内容安全策略，随每个 HTML 响应下发。
pub const FRONTEND_CSP_HEADER: &str = concat!(
    "default-src 'self'; ",
    "base-uri 'self'; ",
    "object-src 'none'; ",
    "frame-ancestors 'self'; ",
    "script-src 'self'; ",
    "style-src 'self' 'unsafe-inline'; ",
    "img-src 'self' data: blob: http: https:; ",
    "font-src 'self' data:; ",
    // presigned upload / download 可能直接命中外部对象存储或 remote follower，
    // 这里必须允许浏览器向任意 http(s) 终点发起 XHR/fetch/WebSocket 连接。
    "connect-src 'self' http: https: ws: wss: blob:; ",
    // 预签名预览 / 流媒体链接可能解析到 blob URL 或外部对象存储媒体资源。
    "media-src 'self' blob: http: https:; ",
    "worker-src 'self' blob:; ",
    "frame-src 'self' http: https:; ",
    "manifest-src 'self'"
);

/// 注入 index.html `<meta>` 标签的 CSP；不能承载 `frame-ancestors`，该约束仍由响应头版生效。
pub const FRONTEND_CSP_META: &str = concat!(
    "default-src 'self'; ",
    "base-uri 'self'; ",
    "object-src 'none'; ",
    "script-src 'self'; ",
    "style-src 'self' 'unsafe-inline'; ",
    "img-src 'self' data: blob: http: https:; ",
    "font-src 'self' data:; ",
    // meta CSP 不能承载 frame-ancestors；该约束仍由响应头版 CSP 生效。
    "connect-src 'self' http: https: ws: wss: blob:; ",
    // 预签名预览 / 流媒体链接可能解析到 blob URL 或外部对象存储媒体资源。
    "media-src 'self' blob: http: https:; ",
    "worker-src 'self' blob:; ",
    "frame-src 'self' http: https:; ",
    "manifest-src 'self'"
);

/// The meta-tag form of a configured CSP override: `frame-ancestors` is a
/// header-only directive, so remove it from the `<meta>` copy.
fn meta_csp_from_header(header: &str) -> String {
    let directives: Vec<&str> = header
        .split(';')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
        .filter(|directive| {
            directive
                .split_whitespace()
                .next()
                .is_none_or(|name| !name.eq_ignore_ascii_case("frame-ancestors"))
        })
        .collect();
    directives.join("; ")
}

/// 前端静态资源服务：优先读运行时覆盖目录，再回退到编译期嵌入的前端产物。
pub struct FrontendService;

impl FrontendService {
    /// 优先从自定义目录加载，fallback 到嵌入资源
    async fn load_file(file_path: &str) -> Option<Vec<u8>> {
        if file_path.contains("..") {
            return None;
        }

        let custom_path = PathBuf::from(CUSTOM_FRONTEND_DIR).join(file_path);
        if let Ok(data) = tokio::fs::read(&custom_path).await {
            tracing::trace!("serving from custom dir: {file_path}");
            return Some(data);
        }

        FrontendAssets::get(file_path).map(|c| c.data.into_owned())
    }

    /// 服务 index.html，替换配置占位符
    async fn serve_index(state: &PrimaryAppState) -> HttpResponse {
        let html = match Self::load_file("index.html").await {
            Some(data) => String::from_utf8_lossy(&data).into_owned(),
            None => {
                include_str!(concat!(env!("ASTER_FRONTEND_DIST_DIR"), "/index.html")).to_string()
            }
        };
        let (header_csp, meta_csp) = match state.config.frontend.csp_override() {
            Some(csp) => (csp.to_owned(), meta_csp_from_header(csp)),
            None => (FRONTEND_CSP_HEADER.to_owned(), FRONTEND_CSP_META.to_owned()),
        };

        let processed = html
            .replace(
                "%ASTERDRIVE_TITLE%",
                &escape_html(branding::title_or_default(state.runtime_config())),
            )
            .replace(
                "%ASTERDRIVE_DESCRIPTION%",
                &escape_html(branding::description_or_default(state.runtime_config())),
            )
            .replace(
                "%ASTERDRIVE_FAVICON_URL%",
                &escape_html(branding::favicon_url_or_default(state.runtime_config())),
            )
            .replace(
                "%ASTERDRIVE_WORDMARK_DARK_URL%",
                &escape_html(branding::wordmark_dark_url_or_default(
                    state.runtime_config(),
                )),
            )
            .replace(
                "%ASTERDRIVE_WORDMARK_LIGHT_URL%",
                &escape_html(branding::wordmark_light_url_or_default(
                    state.runtime_config(),
                )),
            )
            .replace("%ASTERDRIVE_CSP%", &escape_html(&meta_csp));

        HttpResponse::Ok()
            .insert_header(("Content-Security-Policy", header_csp))
            .insert_header(("Cache-Control", INDEX_CACHE_CONTROL))
            .content_type("text/html; charset=utf-8")
            .body(processed)
    }

    /// 处理站点首页请求。
    pub async fn handle_index(
        state: web::Data<PrimaryAppState>,
        _req: HttpRequest,
    ) -> HttpResponse {
        Self::serve_index(state.get_ref()).await
    }

    /// 处理带内容哈希的 `assets/` 构建产物，使用不可变缓存策略。
    pub async fn handle_assets(req: HttpRequest) -> HttpResponse {
        let path = req.match_info().query("path");
        let asset_path = format!("assets/{path}");
        let content_type = Self::get_content_type(path);

        match Self::load_file(&asset_path).await {
            Some(data) => HttpResponse::Ok()
                .insert_header(("Cache-Control", IMMUTABLE_ASSET_CACHE_CONTROL))
                .content_type(content_type)
                .body(data),
            None => HttpResponse::NotFound().body(FILE_NOT_FOUND_MESSAGE),
        }
    }

    /// 处理 `static/` 下的非哈希静态文件，使用每日缓存策略。
    pub async fn handle_static(req: HttpRequest) -> HttpResponse {
        let path = req.match_info().query("path");
        let asset_path = format!("static/{path}");
        let content_type = Self::get_content_type(path);

        match Self::load_file(&asset_path).await {
            Some(data) => HttpResponse::Ok()
                .insert_header(("Cache-Control", STATIC_ASSET_CACHE_CONTROL))
                .content_type(content_type)
                .body(data),
            None => HttpResponse::NotFound().body(FILE_NOT_FOUND_MESSAGE),
        }
    }

    /// 处理 `pdfjs/` 下的 PDF.js 查看器资源；缺失时直接 404，不回退到 SPA。
    pub async fn handle_pdfjs_assets(req: HttpRequest) -> HttpResponse {
        let path = req.match_info().query("path");
        let asset_path = format!("pdfjs/{path}");
        let content_type = Self::get_content_type(path);

        match Self::load_file(&asset_path).await {
            Some(data) => HttpResponse::Ok()
                .insert_header(("Cache-Control", IMMUTABLE_ASSET_CACHE_CONTROL))
                .content_type(content_type)
                .body(data),
            None => HttpResponse::NotFound().body(FILE_NOT_FOUND_MESSAGE),
        }
    }

    /// 处理站点图标请求；图标缺失时返回空的 SVG 响应而不是 404。
    pub async fn handle_favicon(_req: HttpRequest) -> HttpResponse {
        match Self::load_file("favicon.svg").await {
            Some(data) => HttpResponse::Ok()
                .insert_header(("Cache-Control", STATIC_ASSET_CACHE_CONTROL))
                .content_type("image/svg+xml")
                .body(data),
            None => HttpResponse::Ok()
                .insert_header(("Cache-Control", STATIC_ASSET_CACHE_CONTROL))
                .content_type("image/svg+xml")
                .body(Vec::new()),
        }
    }

    /// SPA 回退入口：未命中任何 API 或静态路由的 GET 请求统一返回 index.html。
    pub async fn handle_spa_fallback(
        state: web::Data<PrimaryAppState>,
        _req: HttpRequest,
    ) -> HttpResponse {
        Self::serve_index(state.get_ref()).await
    }

    /// 处理 PWA 文件（service worker、workbox 运行时、web manifest），始终要求重新验证。
    pub async fn handle_pwa_file(req: HttpRequest) -> HttpResponse {
        let filename = req.uri().path().trim_start_matches('/');
        let content_type = Self::get_content_type(filename);
        match Self::load_file(filename).await {
            Some(data) => HttpResponse::Ok()
                .insert_header(("Cache-Control", PWA_CACHE_CONTROL))
                .content_type(content_type)
                .body(data),
            None => HttpResponse::NotFound().body(FILE_NOT_FOUND_MESSAGE),
        }
    }

    /// 按文件扩展名推断静态资源的 `Content-Type`，未知类型回落到 `application/octet-stream`。
    fn get_content_type(path: &str) -> &'static str {
        match path.rsplit('.').next() {
            Some("css") => "text/css",
            Some("js" | "mjs") => "application/javascript",
            Some("json") => "application/json",
            Some("webmanifest") => "application/manifest+json",
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("svg") => "image/svg+xml",
            Some("ico") => "image/x-icon",
            Some("woff") => "font/woff",
            Some("woff2") => "font/woff2",
            Some("ttf") => "font/ttf",
            Some("bcmap") => "application/octet-stream",
            _ => "application/octet-stream",
        }
    }
}

/// 前端路由，挂在 `/` 下，必须最后注册
pub fn routes() -> actix_web::Scope {
    web::scope("")
        .route("/", web::get().to(FrontendService::handle_index))
        .route(
            "/assets/{path:.*}",
            web::get().to(FrontendService::handle_assets),
        )
        .route(
            "/static/{path:.*}",
            web::get().to(FrontendService::handle_static),
        )
        .route(
            "/pdfjs/{path:.*}",
            web::get().to(FrontendService::handle_pdfjs_assets),
        )
        .route(
            "/favicon.svg",
            web::get().to(FrontendService::handle_favicon),
        )
        // PWA 文件（sw.js, workbox-*.js, manifest.webmanifest）
        .route("/sw.js", web::get().to(FrontendService::handle_pwa_file))
        .route(
            "/manifest.webmanifest",
            web::get().to(FrontendService::handle_pwa_file),
        )
        .route(
            "/{filename:workbox-[^/]*}",
            web::get().to(FrontendService::handle_pwa_file),
        )
        // SPA fallback（最后）
        .route(
            "/{path:.*}",
            web::get().to(FrontendService::handle_spa_fallback),
        )
}

#[cfg(test)]
mod tests {
    use super::{FrontendAssets, routes};
    use crate::config::{Config, RuntimeConfig};
    use crate::runtime::PrimaryAppState;
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use actix_web::{App, http::StatusCode, http::header, test};
    use aster_drive_migration::Migrator;
    use aster_forge_cache::CacheConfig;
    use std::sync::Arc;

    async fn frontend_test_state() -> PrimaryAppState {
        let db = crate::db::connect_with_metrics(
            &crate::config::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("frontend test DB should connect");
        Migrator::up(&db, None)
            .await
            .expect("frontend test DB should migrate");

        let cache = aster_forge_cache::create_cache(
            &CacheConfig::default(),
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("frontend test memory cache should build");
        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
        let runtime_config = Arc::new(RuntimeConfig::new());
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .expect("frontend test runtime config should load");
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        let outbox_dispatcher = forge_stores.mail_outbox(
            runtime_config.clone(),
            aster_forge_mail::testing::MemoryMailSender::default().sender(),
        );
        PrimaryAppState {
            audit_writer: forge_stores.audit_writer.clone(),
            clock: forge_stores.clock.clone(),
            audit_store: forge_stores.audit_store.clone(),
            account_store: forge_stores.account_store.clone(),
            account_kernel: forge_stores
                .account_kernel(
                    &db,
                    runtime_config.clone(),
                    Config::default(),
                    cache.clone(),
                    &outbox_dispatcher,
                )
                .await,
            audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
            logging_health: Default::default(),
            logging_sink_baseline: Default::default(),
            system_config: forge_stores.system_config.clone(),
            runtime_lease_store: forge_stores.runtime_lease_store.clone(),
            scheduled_task_store: forge_stores.scheduled_task_store.clone(),
            mail_outbox_store: forge_stores.mail_outbox_store.clone(),
            db_handles: aster_forge_db::DbHandles::single(db),
            driver_registry: Arc::new(
                DriverRegistry::noop().expect("built-in storage connector registry"),
            ),
            runtime_config,
            policy_snapshot: Arc::new(PolicySnapshot::new()),
            config: Arc::new(Config::default()),
            cache,
            config_sync: aster_forge_config::system::ConfigSyncRuntime::disabled(
                crate::services::ops::config::runtime::CONFIG_RELOAD_NAMESPACE,
                aster_forge_utils::id::RuntimeId::generate(),
            ),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: aster_forge_mail::testing::MemoryMailSender::default().sender(),
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: PrimaryAppState::new_remote_protocol(),
            mail_outbox: outbox_dispatcher,
            task_queue: forge_stores.task_queue.clone(),
        }
    }

    async fn frontend_test_app() -> impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    > {
        let state = frontend_test_state().await;
        test::init_service(
            App::new()
                .app_data(actix_web::web::Data::new(state))
                .service(routes()),
        )
        .await
    }

    #[actix_web::test]
    async fn pdfjs_requests_do_not_fall_back_to_spa() {
        let app = frontend_test_app().await;
        let req = test::TestRequest::get()
            .uri("/pdfjs/test/cmaps/__missing_test_asset__.bcmap")
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn index_is_revalidated() {
        let app = frontend_test_app().await;
        let req = test::TestRequest::get().uri("/").to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-cache")
        );
    }

    #[actix_web::test]
    async fn index_csp_allows_external_presigned_media_sources() {
        let app = frontend_test_app().await;
        let req = test::TestRequest::get().uri("/").to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|value| value.to_str().ok())
            .expect("index response should include CSP header");
        assert!(
            csp.contains("media-src 'self' blob: http: https:;"),
            "frontend CSP should allow presigned audio/video media URLs, got {csp}"
        );
        assert!(
            csp.contains("script-src 'self';")
                && !csp.contains("script-src 'self' 'unsafe-inline'"),
            "built-in CSP must not grant unsafe-inline scripts, got {csp}"
        );
    }

    #[actix_web::test]
    async fn configured_frontend_csp_override_replaces_header_and_meta() {
        let mut state = frontend_test_state().await;
        state.config = Arc::new(Config {
            frontend: crate::config::frontend::FrontendConfig {
                csp:
                    "default-src 'self'; frame-ancestors 'none'; script-src 'self' 'unsafe-inline'"
                        .to_string(),
            },
            ..Config::default()
        });
        let app = test::init_service(
            App::new()
                .app_data(actix_web::web::Data::new(state))
                .service(routes()),
        )
        .await;

        let resp = test::call_service(&app, test::TestRequest::get().uri("/").to_request()).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|value| value.to_str().ok()),
            Some("default-src 'self'; frame-ancestors 'none'; script-src 'self' 'unsafe-inline'")
        );
        let body = test::read_body(resp).await;
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("script-src &#39;self&#39; &#39;unsafe-inline&#39;"),
            "meta CSP should carry the configured script-src"
        );
        assert!(
            !body.contains("frame-ancestors"),
            "meta CSP must drop the header-only frame-ancestors directive"
        );
    }

    #[actix_web::test]
    async fn hashed_assets_are_served_with_immutable_cache_control() {
        let asset = FrontendAssets::iter()
            .find(|path| path.starts_with("assets/"))
            .expect("frontend dist should include at least one hashed asset");
        let route = asset
            .strip_prefix("assets/")
            .expect("asset path should have assets prefix");
        let app = frontend_test_app().await;
        let req = test::TestRequest::get()
            .uri(&format!("/assets/{route}"))
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
    }

    #[actix_web::test]
    async fn pwa_files_are_revalidated() {
        let app = frontend_test_app().await;
        let req = test::TestRequest::get().uri("/sw.js").to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-cache")
        );
    }
}
