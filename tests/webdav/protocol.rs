//! 集成测试：`webdav`。

use crate::common;

use actix_web::test;
use actix_web::{App, HttpServer, web};
use aster_drive::config::{RateLimitConfig, RateLimitTier, WebDavConfig};
use aster_drive::db::repository::{file_repo, folder_repo, lock_repo, property_repo, user_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::entities::{audit_log, folder, user, webdav_account};
use aster_drive_model::types::{AuditAction, EntityType, UserRole, UserStatus};
use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
};
use aster_forge_webdav::observe::DavEventOutcome;
use aster_forge_xml::{BorrowedDocument, ElementRef};
use base64::Engine;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    PaginatorTrait, QueryFilter, Set,
};
use std::num::{NonZeroU32, NonZeroU64};
use tokio::task::JoinHandle;

#[path = "upload_limits.rs"]
mod upload_limits;

fn basic_auth_header(username: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    )
}

fn webdav_test_username(label: &str) -> String {
    format!("webdav-{label}-{}", uuid::Uuid::new_v4().simple())
}

fn webdav_test_password(label: &str) -> String {
    format!("TEST_PASSWORD_{label}_{}", uuid::Uuid::new_v4().simple())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        None
    } else {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }
}

fn multipart_payload_for_range<'a>(
    body: &'a [u8],
    boundary: &str,
    content_range: &str,
) -> Option<&'a [u8]> {
    let range_header = format!("Content-Range: {content_range}\r\n");
    let header_offset = find_bytes(body, range_header.as_bytes())?;
    let part_headers = &body[header_offset..];
    let payload_offset = find_bytes(part_headers, b"\r\n\r\n")? + 4;
    let payload = &part_headers[payload_offset..];
    let next_boundary = format!("\r\n--{boundary}");
    let payload_end = find_bytes(payload, next_boundary.as_bytes())?;
    Some(&payload[..payload_end])
}

#[derive(Clone, Copy)]
enum ResourceLockFailureEvent {
    Insert,
    Update,
    Delete,
}

impl ResourceLockFailureEvent {
    const fn sql(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }

    const fn postgres_return_row(self) -> &'static str {
        match self {
            Self::Delete => "OLD",
            Self::Insert | Self::Update => "NEW",
        }
    }
}

async fn install_resource_lock_failure_trigger(
    db: &DatabaseConnection,
    name: &str,
    event: ResourceLockFailureEvent,
    predicate: Option<&str>,
    message: &str,
) {
    let postgres_return_row = event.postgres_return_row();
    let event = event.sql();
    match db.get_database_backend() {
        DbBackend::Sqlite => {
            let when = predicate
                .map(|predicate| format!(" WHEN {predicate}"))
                .unwrap_or_default();
            db.execute_unprepared(&format!(
                "CREATE TRIGGER {name} BEFORE {event} ON resource_locks{when} BEGIN \
                 SELECT RAISE(ABORT, '{message}'); END;"
            ))
            .await
            .expect("SQLite resource lock failure trigger should install");
        }
        DbBackend::Postgres => {
            let function_name = format!("{name}_fn");
            let failure = predicate.map_or_else(
                || format!("RAISE EXCEPTION '{message}';"),
                |predicate| format!("IF {predicate} THEN RAISE EXCEPTION '{message}'; END IF;"),
            );
            db.execute_unprepared(&format!(
                "CREATE FUNCTION {function_name}() RETURNS trigger AS $trigger$ BEGIN \
                 {failure} RETURN {}; END; $trigger$ LANGUAGE plpgsql",
                postgres_return_row
            ))
            .await
            .expect("PostgreSQL resource lock failure function should install");
            db.execute_unprepared(&format!(
                "CREATE TRIGGER {name} BEFORE {event} ON resource_locks \
                 FOR EACH ROW EXECUTE FUNCTION {function_name}()"
            ))
            .await
            .expect("PostgreSQL resource lock failure trigger should install");
        }
        DbBackend::MySql => {
            let body = predicate.map_or_else(
                || format!("SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = '{message}'"),
                |predicate| {
                    format!(
                        "BEGIN IF {predicate} THEN SIGNAL SQLSTATE '45000' \
                         SET MESSAGE_TEXT = '{message}'; END IF; END"
                    )
                },
            );
            db.execute_unprepared(&format!(
                "CREATE TRIGGER {name} BEFORE {event} ON resource_locks FOR EACH ROW {body}"
            ))
            .await
            .expect("MySQL resource lock failure trigger should install");
        }
        backend => panic!("unsupported resource lock failure trigger backend: {backend:?}"),
    }
}

async fn remove_resource_lock_failure_trigger(db: &DatabaseConnection, name: &str) {
    match db.get_database_backend() {
        DbBackend::Postgres => {
            db.execute_unprepared(&format!("DROP TRIGGER {name} ON resource_locks"))
                .await
                .expect("PostgreSQL resource lock failure trigger should be removed");
            db.execute_unprepared(&format!("DROP FUNCTION {name}_fn()"))
                .await
                .expect("PostgreSQL resource lock failure function should be removed");
        }
        DbBackend::MySql | DbBackend::Sqlite => {
            db.execute_unprepared(&format!("DROP TRIGGER {name}"))
                .await
                .expect("resource lock failure trigger should be removed");
        }
        backend => panic!("unsupported resource lock failure trigger backend: {backend:?}"),
    }
}

async fn count_file_download_audit_rows(state: &PrimaryAppState, entity_name: &str) -> u64 {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
    audit_log::Entity::find()
        .filter(audit_log::Column::Action.eq(AuditAction::FileDownload))
        .filter(audit_log::Column::EntityName.eq(entity_name))
        .count(state.writer_db())
        .await
        .expect("file download audit count should query successfully")
}

fn runtime_number_config(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 0,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::Number,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        namespace: String::new(),
        category: "webdav".to_string(),
        description: "test runtime config".to_string(),
        updated_at: Utc::now(),
        updated_by: None,
    }
}

fn runtime_bool_config(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 0,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::Boolean,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        namespace: String::new(),
        category: "webdav".to_string(),
        description: "test runtime config".to_string(),
        updated_at: Utc::now(),
        updated_by: None,
    }
}

fn parse_xml(xml: &str) -> BorrowedDocument<'_> {
    BorrowedDocument::parse(xml.as_bytes()).expect("WebDAV XML should parse")
}

fn child<'a, S: AsRef<[u8]>>(element: ElementRef<'a, S>, name: &'static str) -> Option<ElementRef<'a, S>> {
    element.child_elements().find(|child| child.name() == name)
}

fn child_text<S: AsRef<[u8]>>(element: ElementRef<'_, S>, name: &str) -> Option<String> {
    child(element, name).and_then(|child| child.text()).map(|text| text.into_owned())
}

fn proppatch_statuses_by_property(xml: &str) -> Vec<(String, String)> {
    let document = parse_xml(xml);
    let mut statuses = Vec::new();

    for response in document
        .root()
        .child_elements()
        .filter(|element| element.name() == "response")
    {
        for propstat in response
            .child_elements()
            .filter(|element| element.name() == "propstat")
        {
            let status = child_text(propstat, "status")
                .expect("every PROPPATCH propstat should contain a status");
            let properties =
                child(propstat, "prop").expect("every PROPPATCH propstat should contain properties");
            statuses.extend(
                properties
                    .child_elements()
                    .map(|property| (property.name().to_owned(), status.clone())),
            );
        }
    }

    statuses
}

fn propfind_statuses_by_property(xml: &str) -> Vec<(String, String)> {
    proppatch_statuses_by_property(xml)
}

fn propfind_status_for_href_property(
    xml: &str,
    expected_href: &str,
    property_name: &str,
) -> Option<String> {
    let document = parse_xml(xml);
    for response in document
        .root()
        .child_elements()
        .filter(|element| element.name() == "response")
    {
        let href = child_text(response, "href");
        if href.as_deref() != Some(expected_href) {
            continue;
        }
        for propstat in response
            .child_elements()
            .filter(|element| element.name() == "propstat")
        {
            let contains_property = child(propstat, "prop").is_some_and(|properties| {
                properties
                    .child_elements()
                    .any(|property| property.name() == property_name)
            });
            if contains_property {
                return child_text(propstat, "status");
            }
        }
    }
    None
}

fn propfind_dav_property_text(xml: &str, property_name: &str) -> Option<String> {
    let document = parse_xml(xml);
    let root = document.root();
    root.child_elements()
        .filter(|element| element.name() == "response")
        .flat_map(|response| {
            response
                .child_elements()
                .filter(|element| element.name() == "propstat")
        })
        .filter(|propstat| {
            child_text(*propstat, "status").as_deref() == Some("HTTP/1.1 200 OK")
        })
        .filter_map(|propstat| child(propstat, "prop"))
        .flat_map(|properties| properties.child_elements())
        .find(|property| {
            property.name() == property_name && property.namespace() == Some("DAV:")
        })
        .and_then(|property| property.text())
        .map(|text| text.into_owned())
}

fn multistatus_hrefs(xml: &str) -> Vec<String> {
    let document = parse_xml(xml);
    document
        .root()
        .child_elements()
        .filter(|element| element.name() == "response")
        .filter_map(|response| child_text(response, "href"))
        .collect()
}

#[actix_web::test]
async fn dav_event_failures_include_routine_client_responses() {
    assert!(matches!(
        DavEventOutcome::from_status(399, None),
        DavEventOutcome::Succeeded { status: 399 }
    ));
    for status in [400, 401, 404, 409, 412, 423, 499, 500] {
        assert!(matches!(
            DavEventOutcome::from_status(status, None),
            DavEventOutcome::Failed {
                status: observed,
                backend_error: None,
            } if observed == status
        ));
    }
}

struct RunningWebdavServer {
    base_url: String,
    handle: actix_web::dev::ServerHandle,
    task: JoinHandle<std::io::Result<()>>,
}

impl RunningWebdavServer {
    async fn stop(self) {
        self.handle.stop(true).await;
        let _ = self.task.await;
    }
}

async fn start_real_webdav_server(state: PrimaryAppState) -> RunningWebdavServer {
    let db = state.writer_db().clone();
    let webdav_config = state.config.webdav.clone();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("real WebDAV test server should bind to a random local port");
    let addr = listener
        .local_addr()
        .expect("real WebDAV test server local addr should be available");
    let server = HttpServer::new(move || {
        let db = db.clone();
        let webdav_config = webdav_config.clone();
        App::new()
            .wrap(actix_web::middleware::Compress::default())
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| aster_drive::webdav::configure(cfg, &webdav_config, &db))
    })
    .listen(listener)
    .expect("real WebDAV test server should listen")
    .run();
    let handle = server.handle();
    let task = tokio::spawn(server);
    RunningWebdavServer {
        base_url: format!("http://{addr}"),
        handle,
        task,
    }
}

async fn seed_real_webdav_account(state: &PrimaryAppState) -> (String, String) {
    let now = Utc::now();
    let default_policy_group =
        aster_drive::db::repository::policy_group_repo::find_default_group(state.writer_db())
            .await
            .expect("default policy group lookup should succeed")
            .expect("default policy group should exist");
    let user = user::ActiveModel {
        username: Set("real-webdav-user".to_string()),
        email: Set("real-webdav-user@example.com".to_string()),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(Some(default_policy_group.id)),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("real WebDAV test user should be inserted");
    state
        .policy_snapshot
        .set_user_policy_group(user.id, default_policy_group.id);

    let username = webdav_test_username("real-account");
    let password = webdav_test_password("REAL_ACCOUNT");
    webdav_account::ActiveModel {
        user_id: Set(user.id),
        username: Set(username.clone()),
        password_hash: Set(aster_forge_crypto::hash_password(&password)
            .expect("real WebDAV test password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("real WebDAV account should be inserted");

    (username, password)
}

/// Create team and personal WebDAV accounts through the product team-creation path.
/// Publish the routing snapshot as a real deployment does before serving team writes.
async fn seed_real_team_webdav_accounts(
    state: &PrimaryAppState,
) -> (String, String, String, String, i64) {
    let now = Utc::now();
    let default_policy_group =
        aster_drive::db::repository::policy_group_repo::find_default_group(state.writer_db())
            .await
            .expect("default policy group lookup should succeed")
            .expect("default policy group should exist");
    let user = user::ActiveModel {
        username: Set("real-team-webdav-user".to_string()),
        email: Set("real-team-webdav-user@example.com".to_string()),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(Some(default_policy_group.id)),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("real team WebDAV test user should be inserted");
    state
        .policy_snapshot
        .set_user_policy_group(user.id, default_policy_group.id);

    // Use the product creation path so both membership and the routing snapshot
    // are published, matching real deployments after compatibility readers retire.
    let team = aster_drive::services::workspace::team::create_team(
        state,
        user.id,
        aster_drive::services::workspace::team::CreateTeamInput {
            name: "Real Team WebDAV".to_string(),
            description: Some("WebDAV team workspace".to_string()),
        },
    )
    .await
    .expect("real team WebDAV team should be created");

    let personal_username = webdav_test_username("real-team-personal");
    let personal_password = webdav_test_password("REAL_TEAM_PERSONAL");
    webdav_account::ActiveModel {
        user_id: Set(user.id),
        team_id: Set(None),
        username: Set(personal_username.clone()),
        password_hash: Set(aster_forge_crypto::hash_password(&personal_password)
            .expect("personal WebDAV password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("personal WebDAV account should be inserted");

    let team_username = webdav_test_username("real-team-account");
    let team_password = webdav_test_password("REAL_TEAM_ACCOUNT");
    webdav_account::ActiveModel {
        user_id: Set(user.id),
        team_id: Set(Some(team.id)),
        username: Set(team_username.clone()),
        password_hash: Set(aster_forge_crypto::hash_password(&team_password)
            .expect("team WebDAV password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("team WebDAV account should be inserted");

    (
        team_username,
        team_password,
        personal_username,
        personal_password,
        team.id,
    )
}

macro_rules! create_webdav_basic_auth {
    ($app:expr, $token:expr) => {{
        let username = webdav_test_username("basic");
        let password = webdav_test_password("BASIC");
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts")
            .insert_header(("Cookie", common::access_cookie_header(&$token)))
            .insert_header(common::csrf_header_for(&$token))
            .set_json(serde_json::json!({
                "username": &username,
                "password": &password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 201, "create WebDAV account should return 201");
        basic_auth_header(&username, &password)
    }};
}

fn snapshot_dir_tree(
    path: &std::path::Path,
) -> std::io::Result<std::collections::BTreeSet<String>> {
    fn walk(
        root: &std::path::Path,
        current: &std::path::Path,
        entries: &mut std::collections::BTreeSet<String>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                entries.insert(format!("{relative}/"));
                walk(root, &path, entries)?;
            } else {
                entries.insert(relative);
            }
        }
        Ok(())
    }

    let mut entries = std::collections::BTreeSet::new();
    if !path.exists() {
        return Ok(entries);
    }
    walk(path, path, &mut entries)?;
    Ok(entries)
}

async fn setup_with_custom_webdav_config(
    webdav_config: WebDavConfig,
) -> impl actix_web::dev::Service<
    actix_http::Request,
    Response = actix_web::dev::ServiceResponse,
    Error = actix_web::Error,
> {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let limits = common::test_rate_limits(&state.config.rate_limit).await;

    test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db);
                aster_drive::api::configure_primary(
                    cfg,
                    &db,
                    &Default::default(),
                    &Default::default(),
                );
                let _ = &limits;
            }),
    )
    .await
}

async fn setup_with_webdav_rate_limit(
    rate_limit: RateLimitConfig,
    network_trust: aster_drive::config::NetworkTrustConfig,
) -> (
    impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    >,
    PrimaryAppState,
) {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let webdav_config = WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .app_data(web::PayloadConfig::new(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure_with_rate_limit(
                    cfg,
                    &webdav_config,
                    &db,
                    &rate_limit,
                    &network_trust,
                );
            }),
    )
    .await;
    (app, state)
}

fn strict_webdav_auth_rate_limit(burst_size: u32) -> RateLimitConfig {
    RateLimitConfig {
        enabled: true,
        auth: RateLimitTier {
            seconds_per_request: NonZeroU64::new(60).unwrap(),
            burst_size: NonZeroU32::new(burst_size).unwrap(),
        },
        ..RateLimitConfig::default()
    }
}

#[actix_web::test]
async fn test_webdav_protocol_ip_rate_limit_returns_compatible_401() {
    let (app, state) = setup_with_webdav_rate_limit(
        strict_webdav_auth_rate_limit(1),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, _) = seed_real_webdav_account(&state).await;

    for expected_retry_after in [false, true] {
        let req = test::TestRequest::get()
            .uri("/webdav/")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .insert_header((
                "Authorization",
                basic_auth_header(&username, &format!("wrong-{expected_retry_after}")),
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.headers()
                .get("WWW-Authenticate")
                .and_then(|value| value.to_str().ok()),
            Some("Basic realm=\"AsterDrive WebDAV\"")
        );
        assert_eq!(
            resp.headers().contains_key("Retry-After"),
            expected_retry_after
        );
    }
}

#[actix_web::test]
async fn test_webdav_protocol_username_backoff_survives_ip_rotation() {
    let (app, state) = setup_with_webdav_rate_limit(
        strict_webdav_auth_rate_limit(100),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, _) = seed_real_webdav_account(&state).await;

    for index in 0..3 {
        let req = test::TestRequest::get()
            .uri("/webdav/")
            .peer_addr(format!("198.51.100.{}:12345", index + 10).parse().unwrap())
            .insert_header((
                "Authorization",
                basic_auth_header(&username, &format!("wrong-{index}")),
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
        assert!(!resp.headers().contains_key("Retry-After"));
    }

    let req = test::TestRequest::get()
        .uri("/webdav/")
        .peer_addr("198.51.100.99:12345".parse().unwrap())
        .insert_header((
            "Authorization",
            basic_auth_header(&username, "wrong-after-backoff"),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    assert!(resp.headers().contains_key("Retry-After"));
}

#[actix_web::test]
async fn test_webdav_cached_authenticated_propfind_is_not_rate_limited() {
    let (app, state) = setup_with_webdav_rate_limit(
        strict_webdav_auth_rate_limit(1),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);

    for _ in 0..8 {
        let req = test::TestRequest::default()
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .uri("/webdav/")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
        assert!(!resp.headers().contains_key("Retry-After"));
    }
}

async fn setup_webdav_with_runtime_config(
    key: &str,
    value: &str,
) -> impl actix_web::dev::Service<
    actix_http::Request,
    Response = actix_web::dev::ServiceResponse,
    Error = actix_web::Error,
> {
    let state = common::setup().await;
    state
        .runtime_config
        .apply(common::system_config_model(key, value));
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = WebDavConfig::default();

    test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await
}

#[actix_web::test]
async fn test_webdav_propfind_root() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in ["/webdav", "/webdav/"] {
        // PROPFIND 根目录 (Depth: 0)
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            207,
            "PROPFIND root should return 207 for {uri}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_proppatch_root_is_explicitly_unsupported() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:color>blue</A:color>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    for uri in ["/webdav", "/webdav/"] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::METHOD_NOT_ALLOWED,
            "PROPPATCH on the WebDAV mount root is intentionally unsupported for {uri}"
        );
        let allow = resp
            .headers()
            .get("Allow")
            .and_then(|value| value.to_str().ok())
            .expect("405 must advertise the root capability set");
        assert!(
            !allow.split(',').any(|method| method.trim() == "PROPPATCH"),
            "root Allow must not advertise PROPPATCH for {uri}: {allow}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_propfind_root_custom_dead_property_is_missing() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:color />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("color") && xml.contains("HTTP/1.1 404 Not Found"),
        "root custom dead properties should be reported missing, not persisted: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_propfind_missing_depth_uses_infinity_semantics() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "missing PROPFIND Depth defaults to infinity; collection infinity is explicitly rejected"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("propfind-finite-depth"),
        "collection Depth: infinity rejection should include RFC 4918 propfind-finite-depth precondition: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_propfind_infinity_file_behaves_as_single_resource() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/propfind-infinity-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("file")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/propfind-infinity-file.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "infinity"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        207,
        "Depth: infinity on a non-collection resource should not be rejected as a collection traversal"
    );
}

#[actix_web::test]
async fn test_webdav_mkcol_and_list() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    // MKCOL 创建目录
    let req = test::TestRequest::with_uri("/webdav/testdir/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "MKCOL should return 201");

    // PROPFIND 根目录 (Depth: 1) — 应包含 testdir
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("testdir"),
        "PROPFIND should list testdir: {xml}"
    );
}

#[actix_web::test]
async fn test_webdav_mkcol_body_boundaries() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/body-empty/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .set_payload(Vec::<u8>::new())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "empty MKCOL body should be accepted");

    let req = test::TestRequest::with_uri("/webdav/body-non-empty/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .set_payload("x")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        415,
        "non-empty MKCOL body should be rejected"
    );

    let req = test::TestRequest::with_uri("/webdav/body-large/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .set_payload(vec![b'x'; 2 * 1024 * 1024])
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        415,
        "large non-empty MKCOL body should be rejected without requiring full body collection"
    );
}

#[actix_web::test]
async fn test_webdav_mkcol_rejects_existing_targets_and_missing_parent() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let existing_file_uri = "/webdav/mkcol-over-plain-%E2%82%AC";

    let req = test::TestRequest::put()
        .uri(existing_file_uri)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("plain resource")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "file fixture should be created");

    let req = test::TestRequest::with_uri(existing_file_uri)
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        405,
        "MKCOL over an existing non-collection resource should be rejected"
    );

    let req = test::TestRequest::get()
        .uri(existing_file_uri)
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "failed MKCOL should preserve the file");
    let body = test::read_body(resp).await;
    assert_eq!(body.as_ref(), b"plain resource");

    let existing_collection_uri = "/webdav/mkcol-existing/";
    for expected_status in [201, 405] {
        let req = test::TestRequest::with_uri(existing_collection_uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected_status,
            "MKCOL should create a new collection once and reject the existing target"
        );
    }

    let req = test::TestRequest::with_uri("/webdav/mkcol-missing/child/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        409,
        "MKCOL below a missing parent should return Conflict"
    );

    let req = test::TestRequest::with_uri("/webdav/mkcol-new/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "MKCOL should create a new collection");
}

#[actix_web::test]
async fn test_webdav_bodyless_methods_reject_non_empty_request_bodies() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/bodyless-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/bodyless-source.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::OPTIONS)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("ignored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 415, "OPTIONS body must not be ignored");

    let req = test::TestRequest::delete()
        .uri("/webdav/bodyless-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("ignored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 415, "DELETE body must not be ignored");

    let req = test::TestRequest::with_uri("/webdav/bodyless-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/bodyless-copy.txt"))
        .set_payload("ignored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 415, "COPY body must not be ignored");

    let req = test::TestRequest::with_uri("/webdav/bodyless-source.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/bodyless-move.txt"))
        .set_payload("ignored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 415, "MOVE body must not be ignored");

    let req = test::TestRequest::with_uri("/webdav/bodyless-source.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token))
        .set_payload("ignored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 415, "UNLOCK body must not be ignored");
}

#[actix_web::test]
async fn test_webdav_propfind_rejects_xml_body_over_limit() {
    let webdav_config = WebDavConfig {
        xml_payload_limit: 8,
        ..WebDavConfig::default()
    };
    let app = setup_with_custom_webdav_config(webdav_config).await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .set_payload("<propfind />")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[actix_web::test]
async fn test_webdav_xml_methods_reject_body_over_limit() {
    let webdav_config = WebDavConfig {
        xml_payload_limit: 8,
        ..WebDavConfig::default()
    };
    let app = setup_with_custom_webdav_config(webdav_config).await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let over_limit_xml = "<?xml version=\"1.0\"?><D:x xmlns:D=\"DAV:\">too-large</D:x>";

    let req = test::TestRequest::put()
        .uri("/webdav/xml-limit.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("content")
        .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        actix_web::http::StatusCode::CREATED
    );

    for (method, uri) in [
        ("PROPFIND", "/webdav/"),
        ("PROPPATCH", "/webdav/xml-limit.txt"),
        ("LOCK", "/webdav/xml-limit.txt"),
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(over_limit_xml)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::PAYLOAD_TOO_LARGE,
            "{method} should reject XML bodies over webdav.xml_payload_limit"
        );
    }

    for method in ["REPORT", "VERSION-CONTROL"] {
        let req = test::TestRequest::with_uri("/webdav/")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(over_limit_xml)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::METHOD_NOT_ALLOWED
        );
    }
}

#[actix_web::test]
async fn test_webdav_small_xml_methods_still_reach_handlers() {
    let webdav_config = WebDavConfig {
        xml_payload_limit: 128,
        ..WebDavConfig::default()
    };
    let app = setup_with_custom_webdav_config(webdav_config).await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/xml-limit-small.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "text/plain"))
        .insert_header(("Content-Length", "5"))
        .set_payload("hello")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);

    let cases = [
        (
            "PROPFIND",
            "/webdav/",
            "<D:propfind xmlns:D=\"DAV:\"><D:allprop/></D:propfind>",
            actix_web::http::StatusCode::MULTI_STATUS,
        ),
        (
            "PROPPATCH",
            "/webdav/xml-limit-small.txt",
            "<D:propertyupdate xmlns:D=\"DAV:\" xmlns:A=\"urn:a\"><D:set><D:prop><A:x>y</A:x></D:prop></D:set></D:propertyupdate>",
            actix_web::http::StatusCode::MULTI_STATUS,
        ),
    ];

    for (method, uri, payload, expected_status) in cases {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(payload)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected_status,
            "{method} should accept XML bodies within webdav.xml_payload_limit"
        );
    }

    for (method, expected_status) in [
        ("REPORT", actix_web::http::StatusCode::METHOD_NOT_ALLOWED),
        ("VERSION-CONTROL", actix_web::http::StatusCode::BAD_REQUEST),
    ] {
        let req = test::TestRequest::with_uri("/webdav/xml-limit-small.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload("<D:x xmlns:D=\"DAV:\"/>")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected_status,
            "{method} should reach its parser/dispatch boundary"
        );
    }

    let lock_body = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/xml-limit-small.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::OK,
        "LOCK should accept XML bodies within webdav.xml_payload_limit"
    );
}

#[actix_web::test]
async fn test_webdav_put_is_not_limited_by_xml_body_limit() {
    let webdav_config = WebDavConfig {
        xml_payload_limit: 8,
        ..WebDavConfig::default()
    };
    let app = setup_with_custom_webdav_config(webdav_config).await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let data = vec![b'p'; 32];
    let req = test::TestRequest::put()
        .uri("/webdav/xml-limit-put.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/octet-stream"))
        .insert_header(("Content-Length", data.len().to_string()))
        .set_payload(data.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);

    let req = test::TestRequest::get()
        .uri("/webdav/xml-limit-put.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let body = test::read_body(resp).await;
    assert_eq!(body.as_ref(), data.as_slice());
}

#[actix_web::test]
async fn test_webdav_get_supports_binary_range_requests() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let data: Vec<u8> = (0..=255).cycle().take(4099).collect();
    let req = test::TestRequest::put()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/octet-stream"))
        .insert_header(("Content-Length", data.len().to_string()))
        .set_payload(data.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=1024-2047"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PARTIAL_CONTENT,
        "WebDAV GET should honor byte ranges"
    );
    assert_eq!(
        resp.headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes 1024-2047/4099")
    );
    assert_eq!(
        resp.headers()
            .get("Accept-Ranges")
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        resp.headers()
            .get("Content-Encoding")
            .and_then(|value| value.to_str().ok()),
        Some("identity")
    );
    let body = test::read_body(resp).await;
    assert_eq!(body.as_ref(), &data[1024..=2047]);

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=-9"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
    let body = test::read_body(resp).await;
    assert_eq!(body.as_ref(), &data[data.len() - 9..]);

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=4099-5000"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE,
        "GET with an unsatisfiable byte range should return 416"
    );
    assert_eq!(
        resp.headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes */4099"),
        "GET 416 must report the current representation length"
    );

    for ignored_range in ["items=0-1"] {
        let req = test::TestRequest::get()
            .uri("/webdav/range-image.bin")
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Range", ignored_range))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::OK,
            "unsupported range form {ignored_range} should be ignored"
        );
        assert!(resp.headers().get("Content-Range").is_none());
        let body = test::read_body(resp).await;
        assert_eq!(body.as_ref(), data.as_slice());
    }

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=0-1,100-101"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
    assert!(
        resp.headers().get("Content-Range").is_none(),
        "RFC 9110 multipart responses must not carry a top-level Content-Range"
    );
    let content_type = resp
        .headers()
        .get("Content-Type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("multipart/byteranges; boundary="));
    let boundary = content_type
        .strip_prefix("multipart/byteranges; boundary=")
        .expect("multipart response should declare its boundary");
    let body = test::read_body(resp).await;
    assert!(find_bytes(&body, b"Content-Type: application/octet-stream\r\n").is_some());
    assert_eq!(
        multipart_payload_for_range(&body, boundary, "bytes 0-1/4099"),
        Some(&data[0..=1])
    );
    assert_eq!(
        multipart_payload_for_range(&body, boundary, "bytes 100-101/4099"),
        Some(&data[100..=101])
    );

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=-0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE,
        "a zero-length suffix byte range should return 416"
    );
    assert_eq!(
        resp.headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes */4099")
    );

    // Forge's pinned single-range contract classifies an inverted range as
    // unsatisfiable. Keep Drive's 416 behavior explicit until that shared
    // RFC/Litmus policy changes upstream.
    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=9-5"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE,
        "an inverted byte range should follow the pinned Forge 416 contract"
    );
    assert_eq!(
        resp.headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes */4099")
    );

    let req = test::TestRequest::put()
        .uri("/webdav/empty-range.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/octet-stream"))
        .insert_header(("Content-Length", "0"))
        .set_payload(Vec::<u8>::new())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);

    let req = test::TestRequest::get()
        .uri("/webdav/empty-range.bin")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=0-0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE
    );
    assert_eq!(
        resp.headers()
            .get("Content-Range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes */0")
    );

    let req = test::TestRequest::with_uri("/webdav/range-image.bin")
        .method(actix_web::http::Method::HEAD)
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Range", "bytes=4099-5000"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::OK,
        "HEAD should ignore Range instead of returning 416"
    );
    assert_eq!(
        resp.headers()
            .get("Content-Length")
            .and_then(|value| value.to_str().ok()),
        Some("4099")
    );

    let req = test::TestRequest::get()
        .uri("/webdav/range-image.bin")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let body = test::read_body(resp).await;
    assert_eq!(body.as_ref(), data.as_slice());
}

#[actix_web::test]
async fn test_webdav_virtual_empty_download_is_audited_without_storage_object() {
    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let file_name = "virtual-empty-audit.txt";
    let create = test::TestRequest::post()
        .uri("/api/v1/files/new")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": file_name, "folder_id": null }))
        .to_request();
    let response = test::call_service(&app, create).await;
    assert_eq!(response.status(), actix_web::http::StatusCode::CREATED);

    let before = count_file_download_audit_rows(&state, file_name).await;
    let request = test::TestRequest::get()
        .uri(&format!("/webdav/{file_name}"))
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), actix_web::http::StatusCode::OK);
    assert!(test::read_body(response).await.is_empty());
    assert_eq!(
        count_file_download_audit_rows(&state, file_name).await - before,
        1
    );

    // A byte range over a zero-length representation is unsatisfiable and is
    // rejected before a download stream is opened, so it must not fabricate a
    // second audit event.
    let before_range = count_file_download_audit_rows(&state, file_name).await;
    let request = test::TestRequest::get()
        .uri(&format!("/webdav/{file_name}"))
        .insert_header(("Authorization", auth))
        .insert_header(("Range", "bytes=0-0"))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(
        response.status(),
        actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE
    );
    assert_eq!(
        count_file_download_audit_rows(&state, file_name).await,
        before_range
    );
}

#[actix_web::test]
async fn test_webdav_range_download_audit_is_coalesced_by_default() {
    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let file_name = "range-audit-coalesced.bin";
    let data: Vec<u8> = (0..=255).cycle().take(4096).collect();

    let req = test::TestRequest::put()
        .uri(&format!("/webdav/{file_name}"))
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/octet-stream"))
        .insert_header(("Content-Length", data.len().to_string()))
        .set_payload(data.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CREATED);

    let before = count_file_download_audit_rows(&state, file_name).await;
    for range in ["bytes=0-127", "bytes=128-255", "bytes=256-383"] {
        let req = test::TestRequest::get()
            .uri(&format!("/webdav/{file_name}"))
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Range", range))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
        let _ = test::read_body(resp).await;
    }

    let after_ranges = count_file_download_audit_rows(&state, file_name).await;
    assert_eq!(
        after_ranges - before,
        1,
        "repeated WebDAV range reads should be coalesced into one file_download audit row"
    );

    for _ in 0..2 {
        let req = test::TestRequest::get()
            .uri(&format!("/webdav/{file_name}"))
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let _ = test::read_body(resp).await;
    }

    let after_full_reads = count_file_download_audit_rows(&state, file_name).await;
    assert_eq!(
        after_full_reads - after_ranges,
        1,
        "full and ranged WebDAV reads should be coalesced independently"
    );

    state.runtime_config().apply(runtime_number_config(
        aster_drive::config::definitions::WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS_KEY,
        "0",
    ));

    for range in ["bytes=512-639", "bytes=640-767"] {
        let req = test::TestRequest::get()
            .uri(&format!("/webdav/{file_name}"))
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Range", range))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::PARTIAL_CONTENT);
        let _ = test::read_body(resp).await;
    }

    let after_disabled_coalescing = count_file_download_audit_rows(&state, file_name).await;
    assert_eq!(
        after_disabled_coalescing - after_full_reads,
        2,
        "setting the WebDAV download audit coalescing window to 0 should record every read"
    );

    state.runtime_config().apply(runtime_bool_config(
        aster_drive::config::definitions::AUDIT_LOG_ENABLED_KEY,
        "false",
    ));
    let before_disabled_audit = count_file_download_audit_rows(&state, file_name).await;
    let req = test::TestRequest::get()
        .uri(&format!("/webdav/{file_name}"))
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let _ = test::read_body(resp).await;
    assert_eq!(
        count_file_download_audit_rows(&state, file_name).await,
        before_disabled_audit,
        "service-level should_record must skip WebDAV download audit writes"
    );
}

#[actix_web::test]
async fn test_webdav_propfind_lockdiscovery_chunks_large_depth_one_directories() {
    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let owner = user::Entity::find()
        .filter(user::Column::Username.eq("testuser"))
        .one(state.writer_db())
        .await
        .expect("test user query should succeed")
        .expect("test user should exist");
    let now = Utc::now();
    let parent = folder::ActiveModel {
        name: Set("large-lockdiscovery".to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(owner.id)),
        created_by_user_id: Set(Some(owner.id)),
        created_by_username: Set(owner.username.clone()),
        policy_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("large lockdiscovery parent folder should insert");

    let children = (0..520)
        .map(|index| folder::ActiveModel {
            name: Set(format!("child-{index:04}")),
            parent_id: Set(Some(parent.id)),
            team_id: Set(None),
            owner_user_id: Set(Some(owner.id)),
            created_by_user_id: Set(Some(owner.id)),
            created_by_username: Set(owner.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    folder::Entity::insert_many(children)
        .exec(state.writer_db())
        .await
        .expect("large lockdiscovery child folders should insert");

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:lockdiscovery />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/large-lockdiscovery/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "1"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::MULTI_STATUS);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    let hrefs = multistatus_hrefs(&xml);
    let unique_hrefs = hrefs
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(hrefs.len(), 521, "root plus every child must be returned");
    assert_eq!(
        unique_hrefs.len(),
        hrefs.len(),
        "paged PROPFIND must not duplicate hrefs"
    );
    assert_eq!(
        hrefs.first().map(String::as_str),
        Some("/webdav/large-lockdiscovery/")
    );
    for index in 0..520 {
        let expected = format!("/webdav/large-lockdiscovery/child-{index:04}/");
        assert!(
            unique_hrefs.contains(&expected),
            "paged PROPFIND omitted {expected}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_real_http_put_with_content_length_persists_bytes() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let data: Vec<u8> = (0..=255).cycle().take(8193).collect();

    let put = client
        .put(format!("{}/webdav/finder-length.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, data.len().to_string())
        .body(data.clone())
        .send()
        .await
        .expect("real WebDAV PUT with Content-Length should receive a response");
    let put_status = put.status();
    let put_body = put
        .text()
        .await
        .expect("real WebDAV PUT error body should be readable");
    assert!(
        put_status == reqwest::StatusCode::CREATED || put_status == reqwest::StatusCode::NO_CONTENT,
        "real WebDAV PUT should create or overwrite the file, got {put_status}: {put_body}"
    );

    let get = client
        .get(format!("{}/webdav/finder-length.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("real WebDAV GET should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::OK);
    let bytes = get.bytes().await.expect("real WebDAV GET body should read");
    assert_eq!(bytes.as_ref(), data.as_slice());

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_percent_encoded_hash_filename_round_trip() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let encoded_hash_url = format!("{}/webdav/windows%23name.txt", server.base_url);

    let put = client
        .put(&encoded_hash_url)
        .basic_auth(&username, Some(&password))
        .body("windows hash filename")
        .send()
        .await
        .expect("percent-encoded hash filename should be created");
    assert_eq!(put.status(), reqwest::StatusCode::CREATED);

    let get = client
        .get(&encoded_hash_url)
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("percent-encoded hash filename should be readable");
    assert_eq!(get.status(), reqwest::StatusCode::OK);
    assert_eq!(
        get.text()
            .await
            .expect("percent-encoded hash filename body should be readable"),
        "windows hash filename"
    );

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_rclone_propfind_reports_uploaded_size_with_declared_prefix() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let data: Vec<u8> = (0..=255).cycle().take(129106).collect();
    let url = format!("{}/webdav/rclone-size-check.bin", server.base_url);

    let put = client
        .put(&url)
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, data.len().to_string())
        .body(data)
        .send()
        .await
        .expect("real WebDAV PUT for rclone PROPFIND check should receive a response");
    assert!(
        put.status() == reqwest::StatusCode::CREATED
            || put.status() == reqwest::StatusCode::NO_CONTENT,
        "real WebDAV PUT should create or overwrite the file, got {}",
        put.status()
    );

    let propfind_body = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:">
 <d:prop>
  <d:displayname/>
  <d:getlastmodified/>
  <d:getcontentlength/>
  <d:resourcetype/>
 </d:prop>
</d:propfind>"#;
    let propfind = client
        .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), &url)
        .basic_auth(&username, Some(&password))
        .header("Depth", "0")
        .header(reqwest::header::CONTENT_TYPE, "application/xml")
        .body(propfind_body)
        .send()
        .await
        .expect("rclone-style PROPFIND should receive a response");
    assert_eq!(propfind.status(), reqwest::StatusCode::MULTI_STATUS);
    let body = propfind
        .text()
        .await
        .expect("rclone-style PROPFIND response body should be readable");
    assert!(
        body.contains("xmlns:d=\"DAV:\""),
        "PROPFIND response must declare the lowercase DAV prefix used in echoed props: {body}"
    );
    assert!(
        body.contains("<d:getcontentlength xmlns:d=\"DAV:\">129106</d:getcontentlength>"),
        "PROPFIND response should report uploaded size under the requested DAV prefix: {body}"
    );
    parse_xml(body);

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_chunked_put_persists_bytes() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let data: Vec<u8> = (0..=251).cycle().take(16 * 1024 + 17).collect();
    let chunks = futures::stream::iter(
        data.chunks(1024)
            .map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>(),
    );

    let put = client
        .put(format!("{}/webdav/finder-chunked.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .expect("real WebDAV chunked PUT should receive a response");
    let put_status = put.status();
    let put_body = put
        .text()
        .await
        .expect("real WebDAV chunked PUT error body should be readable");
    assert!(
        put_status == reqwest::StatusCode::CREATED || put_status == reqwest::StatusCode::NO_CONTENT,
        "real WebDAV chunked PUT should create or overwrite the file, got {put_status}: {put_body}"
    );

    let get = client
        .get(format!("{}/webdav/finder-chunked.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("real WebDAV GET after chunked PUT should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::OK);
    let bytes = get
        .bytes()
        .await
        .expect("real WebDAV GET after chunked PUT body should read");
    assert_eq!(bytes.as_ref(), data.as_slice());

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_finder_expected_length_put_persists_bytes() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let data: Vec<u8> = (0..=253).cycle().take(32 * 1024 + 29).collect();
    let chunks = futures::stream::iter(
        data.chunks(2048)
            .map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>(),
    );

    let put = client
        .put(format!(
            "{}/webdav/finder-expected-length.bin",
            server.base_url
        ))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Expected-Entity-Length", data.len().to_string())
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .expect("Finder-style expected-length PUT should receive a response");
    assert!(
        put.status() == reqwest::StatusCode::CREATED
            || put.status() == reqwest::StatusCode::NO_CONTENT,
        "Finder-style expected-length PUT should create or overwrite the file, got {}",
        put.status()
    );

    let get = client
        .get(format!(
            "{}/webdav/finder-expected-length.bin",
            server.base_url
        ))
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("Finder-style expected-length GET should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::OK);
    let bytes = get
        .bytes()
        .await
        .expect("Finder-style expected-length GET body should read");
    assert_eq!(bytes.as_ref(), data.as_slice());

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_expected_length_mismatch_does_not_create_empty_file() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");

    let put = client
        .put(format!("{}/webdav/finder-empty-shell.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Expected-Entity-Length", "4096")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("mismatched expected-length PUT should receive a response");
    assert_eq!(
        put.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "mismatched expected length must be rejected instead of creating a zero-byte file"
    );

    let get = client
        .get(format!("{}/webdav/finder-empty-shell.bin", server.base_url))
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("GET after mismatched expected-length PUT should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::NOT_FOUND);

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_put_with_own_lock_overwrites_placeholder() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let url = format!("{}/webdav/finder-locked-overwrite.jar", server.base_url);

    let placeholder = client
        .put(&url)
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_LENGTH, "0")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("Finder-style placeholder PUT should receive a response");
    assert!(
        placeholder.status() == reqwest::StatusCode::CREATED
            || placeholder.status() == reqwest::StatusCode::NO_CONTENT,
        "placeholder PUT should create or overwrite the file, got {}",
        placeholder.status()
    );

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>finder</D:href></D:owner>
</D:lockinfo>"#;
    let lock = client
        .request(reqwest::Method::from_bytes(b"LOCK").unwrap(), &url)
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/xml")
        .header("Timeout", "Second-3600")
        .body(lock_body)
        .send()
        .await
        .expect("LOCK before Finder overwrite should receive a response");
    assert_eq!(lock.status(), reqwest::StatusCode::OK);
    let lock_token = lock
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();
    let submitted_lock_token = lock_token.trim_matches(|c| c == '<' || c == '>');

    let data: Vec<u8> = (0..=251).cycle().take(128 * 1024 + 31).collect();
    let overwrite = client
        .put(&url)
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, data.len().to_string())
        .header("If", format!("(<{submitted_lock_token}>)"))
        .body(data.clone())
        .send()
        .await
        .expect("PUT with own WebDAV lock token should receive a response");
    let overwrite_status = overwrite.status();
    let overwrite_body = overwrite
        .text()
        .await
        .expect("locked overwrite response body should be readable");
    assert!(
        overwrite_status == reqwest::StatusCode::CREATED
            || overwrite_status == reqwest::StatusCode::NO_CONTENT,
        "PUT with own WebDAV lock token should overwrite the placeholder, got {overwrite_status}: {overwrite_body}"
    );

    let get = client
        .get(&url)
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("GET after locked overwrite should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::OK);
    let bytes = get
        .bytes()
        .await
        .expect("GET after locked overwrite body should read");
    assert_eq!(bytes.as_ref(), data.as_slice());

    let unlock = client
        .request(reqwest::Method::from_bytes(b"UNLOCK").unwrap(), &url)
        .basic_auth(&username, Some(&password))
        .header("Lock-Token", lock_token)
        .send()
        .await
        .expect("UNLOCK after locked overwrite should receive a response");
    assert!(
        unlock.status() == reqwest::StatusCode::NO_CONTENT
            || unlock.status() == reqwest::StatusCode::OK,
        "UNLOCK should succeed after locked overwrite, got {}",
        unlock.status()
    );

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_team_account_uses_team_workspace() {
    let state = common::setup().await;
    let (team_username, team_password, personal_username, personal_password, _team_id) =
        seed_real_team_webdav_accounts(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let url = format!("{}/webdav/team-scope.bin", server.base_url);
    let data: Vec<u8> = (0..=247).cycle().take(64 * 1024 + 13).collect();

    let put = client
        .put(&url)
        .basic_auth(&team_username, Some(&team_password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, data.len().to_string())
        .body(data.clone())
        .send()
        .await
        .expect("team WebDAV PUT should receive a response");
    let put_status = put.status();
    let put_body = put
        .text()
        .await
        .expect("team WebDAV PUT response body should be readable");
    assert!(
        put_status == reqwest::StatusCode::CREATED || put_status == reqwest::StatusCode::NO_CONTENT,
        "team WebDAV PUT should create the file, got {put_status}: {put_body}"
    );

    let team_get = client
        .get(&url)
        .basic_auth(&team_username, Some(&team_password))
        .send()
        .await
        .expect("team WebDAV GET should receive a response");
    assert_eq!(team_get.status(), reqwest::StatusCode::OK);
    let bytes = team_get
        .bytes()
        .await
        .expect("team WebDAV GET body should read");
    assert_eq!(bytes.as_ref(), data.as_slice());

    let personal_get = client
        .get(&url)
        .basic_auth(&personal_username, Some(&personal_password))
        .send()
        .await
        .expect("personal WebDAV GET should receive a response");
    assert_eq!(
        personal_get.status(),
        reqwest::StatusCode::NOT_FOUND,
        "personal account must not see files written through a team WebDAV account"
    );

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_team_account_is_rejected_after_team_archive() {
    let state = common::setup().await;
    let (team_username, team_password, _, _, team_id) =
        seed_real_team_webdav_accounts(&state).await;
    let server = start_real_webdav_server(state.clone()).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let url = format!("{}/webdav/team-archive-check.bin", server.base_url);

    let before_archive = client
        .put(&url)
        .basic_auth(&team_username, Some(&team_password))
        .header(reqwest::header::CONTENT_LENGTH, "5")
        .body("ready".to_string())
        .send()
        .await
        .expect("team WebDAV PUT before archive should receive a response");
    assert!(
        before_archive.status() == reqwest::StatusCode::CREATED
            || before_archive.status() == reqwest::StatusCode::NO_CONTENT,
        "team WebDAV account should work before archive, got {}",
        before_archive.status()
    );

    let team = aster_drive::db::repository::team_repo::find_by_id(state.writer_db(), team_id)
        .await
        .expect("team should exist");
    aster_drive::services::workspace::team::archive_team(&state, team_id, team.created_by)
        .await
        .expect("team should archive");
    let after_archive = client
        .get(&url)
        .basic_auth(&team_username, Some(&team_password))
        .send()
        .await
        .expect("team WebDAV GET after archive should receive a response");
    assert_eq!(
        after_archive.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "archived team WebDAV account must be rejected at auth boundary"
    );

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_real_http_large_chunked_put_uses_webdav_payload_limit() {
    let state = common::setup().await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let server = start_real_webdav_server(state).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let data: Vec<u8> = (0..=250).cycle().take(11 * 1024 * 1024).collect();
    let chunks = futures::stream::iter(
        data.chunks(64 * 1024)
            .map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>(),
    );

    let put = client
        .put(format!(
            "{}/webdav/finder-large-chunked.bin",
            server.base_url
        ))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .expect("large real WebDAV chunked PUT should receive a response");
    let put_status = put.status();
    let put_body = put
        .text()
        .await
        .expect("large real WebDAV chunked PUT error body should be readable");
    assert!(
        put_status == reqwest::StatusCode::CREATED || put_status == reqwest::StatusCode::NO_CONTENT,
        "large real WebDAV chunked PUT should create or overwrite the file, got {put_status}: {put_body}"
    );

    let get = client
        .get(format!(
            "{}/webdav/finder-large-chunked.bin",
            server.base_url
        ))
        .basic_auth(&username, Some(&password))
        .header(reqwest::header::RANGE, "bytes=10485760-10485887")
        .send()
        .await
        .expect("large real WebDAV range GET should receive a response");
    assert_eq!(get.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    let bytes = get
        .bytes()
        .await
        .expect("large real WebDAV range GET body should read");
    assert_eq!(
        bytes.as_ref(),
        &data[10 * 1024 * 1024..10 * 1024 * 1024 + 128]
    );

    server.stop().await;
}

#[actix_web::test]
async fn test_webdav_put_get_delete() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    // PUT 上传文件
    let req = test::TestRequest::put()
        .uri("/webdav/hello.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "text/plain"))
        .set_payload("WebDAV test content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT should return 201 or 204, got {}",
        resp.status()
    );

    // GET 下载文件
    let req = test::TestRequest::get()
        .uri("/webdav/hello.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET should return 200");
    let body = test::read_body(resp).await;
    assert!(
        String::from_utf8_lossy(&body).contains("WebDAV test content"),
        "GET content mismatch"
    );

    // DELETE 删除文件
    let req = test::TestRequest::delete()
        .uri("/webdav/hello.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 200 || resp.status() == 204,
        "DELETE should return 200 or 204, got {}",
        resp.status()
    );

    // GET 应该 404
    let req = test::TestRequest::get()
        .uri("/webdav/hello.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_empty_put_creates_and_overwrites_file() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Length", "0"))
        .set_payload(Vec::<u8>::new())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "empty PUT should create the file");

    let req = test::TestRequest::get()
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "GET after empty PUT should find the file"
    );
    let body = test::read_body(resp).await;
    assert!(body.is_empty(), "empty PUT should store zero bytes");

    let req = test::TestRequest::put()
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "text/plain"))
        .set_payload("non-empty")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204, "PUT should overwrite the existing file");

    let req = test::TestRequest::put()
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Length", "0"))
        .set_payload(Vec::<u8>::new())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "empty PUT should overwrite the existing file"
    );

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "HEAD should find the overwritten file");
    assert_eq!(
        resp.headers()
            .get("Content-Length")
            .and_then(|value| value.to_str().ok()),
        Some("0"),
        "empty overwrite should update the stored size"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/empty.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET should still find exact path");
    let body = test::read_body(resp).await;
    assert!(body.is_empty(), "empty overwrite should store zero bytes");
}

#[actix_web::test]
async fn test_webdav_put_existing_collection_returns_method_not_allowed() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/put-collection/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/put-collection/")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("not a collection")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        405,
        "PUT to an existing collection should be rejected explicitly"
    );

    let req = test::TestRequest::with_uri("/webdav/put-collection/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        207,
        "failed PUT must leave the collection addressable as a collection"
    );
}

#[actix_web::test]
async fn test_webdav_put_below_missing_parent_returns_conflict() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let uri = "/webdav/missing-put-parent/child.txt";

    let req = test::TestRequest::put()
        .uri(uri)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("must not be stored")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        409,
        "PUT below a missing parent collection should return Conflict"
    );

    let req = test::TestRequest::get()
        .uri(uri)
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404, "failed PUT must not create a resource");
}

#[actix_web::test]
async fn test_webdav_get_and_head_do_not_create_runtime_temp_files() {
    let state = common::setup().await;
    let runtime_temp_dir =
        aster_forge_utils::paths::runtime_temp_dir(&state.config.server.temp_dir);
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    upload_test_file_named!(app, token, "streamed-read.txt");
    let auth = create_webdav_basic_auth!(app, token);
    let runtime_path = std::path::Path::new(&runtime_temp_dir);

    let temp_snapshot_before_get = snapshot_dir_tree(runtime_path).unwrap();
    let req = test::TestRequest::get()
        .uri("/webdav/streamed-read.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET should return 200");
    let body = test::read_body(resp).await;
    assert!(
        String::from_utf8_lossy(&body).contains("test content"),
        "GET content mismatch"
    );
    let temp_snapshot_after_get = snapshot_dir_tree(runtime_path).unwrap();
    assert_eq!(
        temp_snapshot_after_get, temp_snapshot_before_get,
        "WebDAV GET should stream from storage without creating runtime temp files"
    );

    let temp_snapshot_before_head = snapshot_dir_tree(runtime_path).unwrap();
    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/streamed-read.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "HEAD should return 200");
    assert_eq!(
        resp.headers()
            .get("Content-Length")
            .and_then(|value| value.to_str().ok()),
        Some("12"),
        "HEAD should keep the file size header"
    );
    let temp_snapshot_after_head = snapshot_dir_tree(runtime_path).unwrap();
    assert_eq!(
        temp_snapshot_after_head, temp_snapshot_before_head,
        "WebDAV HEAD should not create runtime temp files"
    );
}

#[actix_web::test]
async fn test_webdav_put_local_fast_path_avoids_runtime_temp_files() {
    let state = common::setup().await;
    let runtime_temp_dir =
        aster_forge_utils::paths::runtime_temp_dir(&state.config.server.temp_dir);
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let runtime_path = std::path::Path::new(&runtime_temp_dir);
    let temp_snapshot_before_put = snapshot_dir_tree(runtime_path).unwrap();

    let body = "WebDAV local fast path";
    let req = test::TestRequest::put()
        .uri("/webdav/local-fast-path.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "text/plain"))
        .insert_header(("Content-Length", body.len().to_string()))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT should return 201 or 204, got {}",
        resp.status()
    );

    let temp_snapshot_after_put = snapshot_dir_tree(runtime_path).unwrap();
    assert_eq!(
        temp_snapshot_after_put, temp_snapshot_before_put,
        "WebDAV PUT should use local staging instead of runtime temp when size is known"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/local-fast-path.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert!(
        String::from_utf8_lossy(&body).contains("WebDAV local fast path"),
        "GET content mismatch after local fast-path PUT"
    );
}

#[actix_web::test]
async fn test_webdav_put_without_content_length_avoids_runtime_temp_files() {
    let state = common::setup().await;
    let runtime_temp_dir =
        aster_forge_utils::paths::runtime_temp_dir(&state.config.server.temp_dir);
    let upload_temp_dir = state.config.server.upload_temp_dir.clone();
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let runtime_path = std::path::Path::new(&runtime_temp_dir);
    let upload_path = std::path::Path::new(&upload_temp_dir);
    let runtime_snapshot_before_put = snapshot_dir_tree(runtime_path).unwrap();
    let upload_snapshot_before_put = snapshot_dir_tree(upload_path).unwrap();

    let body = "WebDAV unknown size fallback";
    let req = test::TestRequest::put()
        .uri("/webdav/unknown-size.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "text/plain"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT should return 201 or 204, got {}",
        resp.status()
    );

    let runtime_snapshot_after_put = snapshot_dir_tree(runtime_path).unwrap();
    assert_eq!(
        runtime_snapshot_after_put, runtime_snapshot_before_put,
        "WebDAV PUT without Content-Length should not create runtime temp files"
    );

    let upload_snapshot_after_put = snapshot_dir_tree(upload_path).unwrap();
    assert_eq!(
        upload_snapshot_after_put, upload_snapshot_before_put,
        "WebDAV fallback staging should be cleaned up from upload temp dir"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/unknown-size.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert!(
        String::from_utf8_lossy(&body).contains("WebDAV unknown size fallback"),
        "GET content mismatch after unknown-size PUT"
    );
}

#[actix_web::test]
async fn test_webdav_runtime_toggle_takes_effect_immediately() {
    use actix_web::{App, web};
    use serde_json::Value;

    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_enabled")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": "false" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["key"], "webdav_enabled");
    assert_eq!(body["data"]["value"], "false");

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 503);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_enabled")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": "true" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
}

#[actix_web::test]
async fn test_webdav_copy_move() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    // PUT 创建源文件
    let req = test::TestRequest::put()
        .uri("/webdav/source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy me")
        .to_request();
    test::call_service(&app, req).await;

    // COPY 复制文件
    let req = test::TestRequest::with_uri("/webdav/source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copied.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY should return 201/204, got {}",
        resp.status()
    );
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "COPY responses must not be cacheable"
    );

    // 验证副本存在
    let req = test::TestRequest::get()
        .uri("/webdav/copied.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // MOVE 移动文件
    let req = test::TestRequest::with_uri("/webdav/source.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/moved.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "MOVE should return 201/204, got {}",
        resp.status()
    );
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "MOVE responses must not be cacheable"
    );

    // 原文件不存在
    let req = test::TestRequest::get()
        .uri("/webdav/source.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);

    // 新位置存在
    let req = test::TestRequest::get()
        .uri("/webdav/moved.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_webdav_copy_move_missing_destination_parent_returns_conflict() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/missing-parent-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source")
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);

    for method in ["COPY", "MOVE"] {
        let req = test::TestRequest::with_uri("/webdav/missing-parent-source.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header((
                "Destination",
                format!("/webdav/missing-{method}-parent/child.txt"),
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::CONFLICT,
            "{method} below a missing destination parent should return 409"
        );
    }

    let req = test::TestRequest::get()
        .uri("/webdav/missing-parent-source.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
}

#[actix_web::test]
async fn test_webdav_immediate_read_after_write_operations() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/read-after-write.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("read after put")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::get()
        .uri("/webdav/read-after-write.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET must see a just-written file");
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "read after put");

    let req = test::TestRequest::with_uri("/webdav/read-after-write.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/read-after-copy.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::get()
        .uri("/webdav/read-after-copy.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET must see a just-copied file");
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "read after put");

    let req = test::TestRequest::with_uri("/webdav/read-after-copy.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/read-after-move.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::get()
        .uri("/webdav/read-after-copy.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404, "GET must not see a just-moved source");

    let req = test::TestRequest::get()
        .uri("/webdav/read-after-move.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "GET must see a just-moved target");

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>read-after-write-test</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/read-after-move.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let propfind_lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:lockdiscovery />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/read-after-move.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains(lock_token.trim_matches(&['<', '>'][..])),
        "PROPFIND lockdiscovery must see a just-created lock: {xml}"
    );

    let req = test::TestRequest::with_uri("/webdav/read-after-move.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 200 || resp.status() == 204,
        "UNLOCK should succeed, got {}",
        resp.status()
    );

    let req = test::TestRequest::with_uri("/webdav/read-after-move.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains("activelock"),
        "PROPFIND lockdiscovery must not see a just-unlocked lock: {xml}"
    );

    let req = test::TestRequest::delete()
        .uri("/webdav/read-after-move.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 200 || resp.status() == 204);

    let req = test::TestRequest::get()
        .uri("/webdav/read-after-move.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404, "GET must not see a just-deleted file");
}

#[actix_web::test]
async fn test_webdav_copy_move_rejects_similar_destination_prefix() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (method, source, destination) in [
        (
            "COPY",
            "/webdav/copy-prefix-source.txt",
            "/webdav-team/copied.txt",
        ),
        (
            "MOVE",
            "/webdav/move-prefix-source.txt",
            "/webdav-team/moved.txt",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(source)
            .insert_header(("Authorization", auth.clone()))
            .set_payload("prefix boundary")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);

        let req = test::TestRequest::with_uri(source)
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", destination))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "{method} should reject destination outside the WebDAV prefix"
        );

        let req = test::TestRequest::get()
            .uri(source)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
    }
}

#[actix_web::test]
async fn test_webdav_copy_folder_recursively() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/srcdir/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::with_uri("/webdav/srcdir/sub/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/srcdir/sub/nested.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("recursive copy content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/srcdir/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copied-dir/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY folder should return 201/204, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/copied-dir/sub/nested.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "recursive copy content");
}

#[actix_web::test]
async fn test_webdav_copy_folder_depth_zero_copies_collection_without_children() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in ["/webdav/shallow-src/", "/webdav/shallow-src/sub/"] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    let req = test::TestRequest::put()
        .uri("/webdav/shallow-src/sub/nested.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("depth zero should not copy this")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/shallow-src/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/shallow-dst/"))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY Depth: 0 folder should create the destination collection, got {}",
        resp.status()
    );

    let req = test::TestRequest::with_uri("/webdav/shallow-dst/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::get()
        .uri("/webdav/shallow-dst/sub/nested.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "COPY Depth: 0 must not copy collection descendants"
    );
}

#[actix_web::test]
async fn test_webdav_copy_folder_rejects_destination_inside_source_tree() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in ["/webdav/self-copy/", "/webdav/self-copy/sub/"] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    let req = test::TestRequest::with_uri("/webdav/self-copy/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/self-copy/sub/copy/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "recursive collection COPY into its own tree must be rejected"
    );

    let req = test::TestRequest::with_uri("/webdav/self-copy/sub/copy/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "rejected self-COPY must not create the destination subtree"
    );
}

#[actix_web::test]
async fn test_webdav_move_and_delete_reject_non_infinity_depth_headers() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/depth-dir/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::with_uri("/webdav/depth-dir/")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/depth-moved-dir/"))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let req = test::TestRequest::delete()
        .uri("/webdav/depth-dir/")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let req = test::TestRequest::get()
        .uri("/webdav/depth-dir/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 405);
}

#[actix_web::test]
async fn test_webdav_file_operations_ignore_depth_header() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/depth-delete-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("delete")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::delete()
        .uri("/webdav/depth-delete-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "Depth header must be ignored for DELETE on non-collection resources"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/depth-move-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("move")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/depth-move-file.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/depth-moved-file.txt"))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "Depth header must be ignored for MOVE on non-collection resources, got {}",
        resp.status()
    );

    let req = test::TestRequest::put()
        .uri("/webdav/depth-copy-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/depth-copy-file.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/depth-copied-file.txt"))
        .insert_header(("Depth", "1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "COPY must reject Depth: 1 per RFC 4918, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/depth-copied-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404, "rejected COPY must not create target");
}

#[actix_web::test]
async fn test_webdav_move_overwrites_existing_destination() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (path, content) in [
        ("/webdav/source-overwrite.txt", "fresh content"),
        ("/webdav/existing-target.txt", "stale content"),
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(content)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let req = test::TestRequest::with_uri("/webdav/source-overwrite.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/existing-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "MOVE overwrite should return 201/204, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/source-overwrite.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);

    let req = test::TestRequest::get()
        .uri("/webdav/existing-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "fresh content");
}

#[actix_web::test]
async fn test_webdav_blocks_system_file_write_targets_by_default() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for path in [
        "/webdav/.DS_Store",
        "/webdav/Thumbs.db",
        "/webdav/desktop.ini",
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload("artifact")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 403, "PUT {path} should be blocked");

        let req = test::TestRequest::get()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "blocked PUT {path} should not create a file"
        );
    }

    for path in ["/webdav/.Spotlight-V100/", "/webdav/$RECYCLE.BIN/"] {
        let req = test::TestRequest::with_uri(path)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 403, "MKCOL {path} should be blocked");
    }

    let req = test::TestRequest::put()
        .uri("/webdav/source-system-block.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    for (method, destination) in [
        ("COPY", "/webdav/Thumbs.db"),
        ("MOVE", "/webdav/desktop.ini"),
    ] {
        let req = test::TestRequest::with_uri("/webdav/source-system-block.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", destination))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "{method} to {destination} should be blocked"
        );

        let req = test::TestRequest::get()
            .uri(destination)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "blocked {method} should not create destination {destination}"
        );
    }

    let req = test::TestRequest::get()
        .uri("/webdav/source-system-block.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "blocked MOVE should leave source intact"
    );
}

#[actix_web::test]
async fn test_webdav_system_file_names_are_visible_when_blocking_is_disabled() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_block_system_files_enabled")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": "false" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    for path in [
        "/webdav/._hidden",
        "/webdav/.DS_Store",
        "/webdav/visible.txt",
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload("artifact")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(
            resp.status() == 201 || resp.status() == 204,
            "PUT {path} should be allowed after disabling blocking"
        );
    }

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);

    assert!(
        xml.contains("visible.txt"),
        "visible file should be listed: {xml}"
    );
    assert!(
        xml.contains("._hidden"),
        "._hidden should remain visible when blocking is disabled: {xml}"
    );
    assert!(
        xml.contains(".DS_Store"),
        ".DS_Store should remain visible when blocking is disabled: {xml}"
    );
}

#[actix_web::test]
async fn test_webdav_system_file_patterns_use_json_list_runtime_config() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_block_system_file_patterns")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": ["blocked-*"] }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::put()
        .uri("/webdav/blocked-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("blocked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let req = test::TestRequest::put()
        .uri("/webdav/.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("custom patterns replaced defaults")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "custom JSON list should replace default system-file patterns"
    );
}

#[actix_web::test]
async fn test_webdav_empty_system_file_pattern_list_blocks_nothing() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_block_system_file_patterns")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": [] }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    for path in ["/webdav/.DS_Store", "/webdav/Thumbs.db"] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload("empty pattern list")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(
            resp.status() == 201 || resp.status() == 204,
            "empty pattern list should allow {path}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_system_file_matching_uses_decoded_basename_only() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/metadata/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/metadata/%2eDS_Store")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("encoded system file")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "percent-encoded .DS_Store basename should be blocked"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/metadata/report.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("normal file with similar suffix")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "system-file matching should only compare the basename, not suffix substrings"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/System%20Volume%20Information")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("encoded spaces")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "decoded basename with spaces should be blocked"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/metadata/report.docx")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("business file")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "normal nested business file should not be blocked"
    );
}

#[actix_web::test]
async fn test_webdav_existing_system_files_remain_readable_and_deletable() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_block_system_files_enabled")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": "false" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::put()
        .uri("/webdav/.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("historical metadata")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/webdav_block_system_files_enabled")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "value": "true" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri("/webdav/.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "historical metadata");

    let req = test::TestRequest::delete()
        .uri("/webdav/.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "blocking should not prevent users from deleting historical system files"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/.DS_Store")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_copy_overwrites_existing_destination() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (path, content) in [
        ("/webdav/source-copy.txt", "copy fresh"),
        ("/webdav/existing-copy-target.txt", "copy stale"),
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(content)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let req = test::TestRequest::with_uri("/webdav/source-copy.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/existing-copy-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY overwrite should return 201/204, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/source-copy.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri("/webdav/existing-copy-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "copy fresh");
}

#[actix_web::test]
async fn test_webdav_copy_file_overwrites_existing_collection_destination() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/file-over-collection-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("file replaces collection")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/file-over-collection-target.txt/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/file-over-collection-target.txt/old-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("old child")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/file-over-collection-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/file-over-collection-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY file over existing collection should overwrite it, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/file-over-collection-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "file replaces collection");

    let req = test::TestRequest::get()
        .uri("/webdav/file-over-collection-target.txt/old-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "overwritten collection descendants must be removed"
    );
}

#[actix_web::test]
async fn test_webdav_copy_file_over_collection_checks_locked_descendants() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/locked-overwrite-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("must not overwrite locked collection")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/locked-overwrite-target.txt/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/locked-overwrite-target.txt/locked-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked child")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/locked-overwrite-target.txt/locked-child.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/locked-overwrite-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/locked-overwrite-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        207,
        "COPY over a collection with locked descendants should return Multi-Status"
    );
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "COPY Multi-Status responses must not be cacheable"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("/webdav/locked-overwrite-target.txt/locked-child.txt")
            && xml.contains("423 Locked"),
        "{xml}"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/locked-overwrite-target.txt/locked-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "failed overwrite must leave the locked collection subtree intact"
    );
}

#[actix_web::test]
async fn test_webdav_copy_rejects_invalid_overwrite_header() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/overwrite-invalid-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/overwrite-invalid-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/overwrite-invalid-target.txt"))
        .insert_header(("Overwrite", "maybe"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "invalid Overwrite values must be rejected instead of treated as T"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/overwrite-invalid-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "COPY with invalid Overwrite must not create the destination"
    );
}

#[actix_web::test]
async fn test_webdav_copy_rejects_absolute_destination_on_other_host() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/other-host-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/other-host-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header((
            "Destination",
            "http://remote.example/webdav/other-host-target.txt",
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "absolute Destination URIs for another host must not be treated as local paths"
    );
    let body = test::read_body(resp).await;
    let body_text = String::from_utf8_lossy(&body);
    assert!(
        body_text.contains("Destination must stay on this WebDAV server"),
        "Destination host mismatch should keep the existing error text: {body_text}"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/other-host-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_custom_property_roundtrip() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/props.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:color>blue</A:color>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:color />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("blue"),
        "custom property value should roundtrip: {xml}"
    );

    let remove_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:remove>
    <D:prop>
      <A:color />
    </D:prop>
  </D:remove>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(remove_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::with_uri("/webdav/props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains(">blue<"),
        "removed property should be absent: {xml}"
    );
}

#[actix_web::test]
async fn test_webdav_custom_property_preserves_xml_subtree() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/props-xml.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:" xmlns:B="urn:aster:child">
  <D:set>
    <D:prop>
      <A:complex>
        <B:item key="one">alpha</B:item>
        <B:item key="two"><B:nested>beta</B:nested></B:item>
      </A:complex>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props-xml.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:complex />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props-xml.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("urn:aster:child")
            && xml.contains("key=\"one\"")
            && xml.contains("alpha")
            && xml.contains("nested")
            && xml.contains("beta"),
        "complex dead property XML subtree should roundtrip: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_dead_property_preserves_xml_lang_on_property_name() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/props-lang.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:title xml:lang="zh-CN">标题</A:title>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props-lang.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:title />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props-lang.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("xml:lang=\"zh-CN\""), "{xml}");
    assert!(xml.contains("标题"), "{xml}");
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_dead_property_inherits_xml_lang_from_prop_container() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/props-lang-inherited.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop xml:lang="fr">
      <A:title>Bonjour</A:title>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props-lang-inherited.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:title />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props-lang-inherited.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("xml:lang=\"fr\""), "{xml}");
    assert!(xml.contains("Bonjour"), "{xml}");
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_copy_file_preserves_dead_properties() {
    let (app, db, _) = setup_with_webdav_and_mail!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/props-copy-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:color>blue</A:color>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props-copy-source.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let user = user_repo::find_by_username(&db, "testuser")
        .await
        .unwrap()
        .unwrap();
    let source = file_repo::find_by_name_in_folder(&db, user.id, None, "props-copy-source.txt")
        .await
        .unwrap()
        .unwrap();
    aster_drive::db::repository::property_repo::upsert(
        &db,
        EntityType::File,
        source.id,
        "system.preview",
        "cache",
        Some("internal"),
    )
    .await
    .unwrap();

    let req = test::TestRequest::with_uri("/webdav/props-copy-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/props-copy-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY file should return 201/204, got {}",
        resp.status()
    );

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:color />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props-copy-target.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains(">blue<"),
        "COPY must preserve file dead properties: {xml}"
    );

    let copied = file_repo::find_by_name_in_folder(&db, user.id, None, "props-copy-target.txt")
        .await
        .unwrap()
        .unwrap();
    let revisions = aster_drive::db::repository::revision_repo::find_by_file_id(&db, copied.id)
        .await
        .unwrap();
    assert_eq!(revisions.len(), 1);
    let snapshot =
        aster_drive::db::repository::revision_repo::find_properties(&db, revisions[0].id)
            .await
            .unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].namespace, "urn:aster:");
    assert_eq!(snapshot[0].name, "color");
    let xml_value = snapshot[0].xml_value.as_deref().unwrap();
    let property = aster_forge_webdav::wire::xml::DavXmlFragment::from_stored(xml_value.as_bytes())
        .expect("snapshot property XML should parse");
    assert_eq!(property.name(), "color");
    assert_eq!(property.namespace(), Some("urn:aster:"));
    assert!(property.as_str().contains(">blue<"));
}

#[actix_web::test]
async fn test_webdav_copy_folder_depth_zero_preserves_collection_dead_properties() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/props-shallow-source/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::with_uri("/webdav/props-shallow-source/child/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let set_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:label>shallow-root</A:label>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/props-shallow-source/")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(set_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::with_uri("/webdav/props-shallow-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/props-shallow-target/"))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY Depth: 0 collection should return 201/204, got {}",
        resp.status()
    );

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:label />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/props-shallow-target/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains(">shallow-root<"),
        "COPY Depth: 0 must preserve collection dead properties: {xml}"
    );

    let req = test::TestRequest::with_uri("/webdav/props-shallow-target/child/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "COPY Depth: 0 still must not copy collection members"
    );
}

#[actix_web::test]
async fn test_webdav_copy_folder_recursively_preserves_descendant_dead_properties() {
    let (app, db, _) = setup_with_webdav_and_mail!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/props-tree-source/",
        "/webdav/props-tree-source/sub/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    let req = test::TestRequest::put()
        .uri("/webdav/props-tree-source/sub/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("tree props")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    for (uri, value) in [
        ("/webdav/props-tree-source/", "root-prop"),
        ("/webdav/props-tree-source/sub/", "sub-prop"),
        ("/webdav/props-tree-source/sub/file.txt", "file-prop"),
    ] {
        let set_body = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:marker>{value}</A:marker>
    </D:prop>
  </D:set>
</D:propertyupdate>"#
        );
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(set_body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
    }

    let req = test::TestRequest::with_uri("/webdav/props-tree-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/props-tree-target/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "recursive COPY collection should return 201/204, got {}",
        resp.status()
    );

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:marker />
  </D:prop>
</D:propfind>"#;
    for (uri, expected) in [
        ("/webdav/props-tree-target/", "root-prop"),
        ("/webdav/props-tree-target/sub/", "sub-prop"),
        ("/webdav/props-tree-target/sub/file.txt", "file-prop"),
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(propfind_body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        assert!(
            xml.contains(expected),
            "recursive COPY must preserve dead property '{expected}' for {uri}: {xml}"
        );
    }

    let user = user_repo::find_by_username(&db, "testuser")
        .await
        .unwrap()
        .unwrap();
    let copied_root = folder_repo::find_by_name_in_parent(&db, user.id, None, "props-tree-target")
        .await
        .unwrap()
        .unwrap();
    let copied_sub = folder_repo::find_by_name_in_parent(&db, user.id, Some(copied_root.id), "sub")
        .await
        .unwrap()
        .unwrap();
    let copied_file =
        file_repo::find_by_name_in_folder(&db, user.id, Some(copied_sub.id), "file.txt")
            .await
            .unwrap()
            .unwrap();
    let revisions =
        aster_drive::db::repository::revision_repo::find_by_file_id(&db, copied_file.id)
            .await
            .unwrap();
    assert_eq!(revisions.len(), 1);
    let snapshot =
        aster_drive::db::repository::revision_repo::find_properties(&db, revisions[0].id)
            .await
            .unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].namespace, "urn:aster:");
    assert_eq!(snapshot[0].name, "marker");
    let xml_value = snapshot[0].xml_value.as_deref().unwrap();
    let property = aster_forge_webdav::wire::xml::DavXmlFragment::from_stored(xml_value.as_bytes())
        .expect("snapshot property XML should parse");
    assert_eq!(property.name(), "marker");
    assert_eq!(property.namespace(), Some("urn:aster:"));
    assert!(property.as_str().contains(">file-prop<"));
}

#[actix_web::test]
async fn test_webdav_copy_folder_batches_initial_revisions_and_property_snapshots() {
    let (app, db, _) = setup_with_webdav_and_mail!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/batch-props-source/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    for index in 0..51 {
        let req = test::TestRequest::put()
            .uri(&format!("/webdav/batch-props-source/file-{index:02}.txt"))
            .insert_header(("Authorization", auth.clone()))
            .set_payload(format!("content-{index}"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let user = user_repo::find_by_username(&db, "testuser")
        .await
        .unwrap()
        .unwrap();
    let source_root = folder_repo::find_by_name_in_parent(&db, user.id, None, "batch-props-source")
        .await
        .unwrap()
        .unwrap();
    for name in ["file-00.txt", "file-50.txt"] {
        let source = file_repo::find_by_name_in_folder(&db, user.id, Some(source_root.id), name)
            .await
            .unwrap()
            .unwrap();
        property_repo::upsert(
            &db,
            EntityType::File,
            source.id,
            "urn:aster:",
            "marker",
            Some(&format!(
                r#"<X:marker xmlns:X="urn:aster:">{name}</X:marker>"#
            )),
        )
        .await
        .unwrap();
        property_repo::upsert(
            &db,
            EntityType::File,
            source.id,
            "DAV:",
            "displayname",
            Some("protected"),
        )
        .await
        .unwrap();
        property_repo::upsert(
            &db,
            EntityType::File,
            source.id,
            "system.private",
            "marker",
            Some("protected"),
        )
        .await
        .unwrap();
    }

    let req = test::TestRequest::with_uri("/webdav/batch-props-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/batch-props-target/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let copied_root = folder_repo::find_by_name_in_parent(&db, user.id, None, "batch-props-target")
        .await
        .unwrap()
        .unwrap();
    let copied_files = file_repo::find_by_folder(&db, user.id, Some(copied_root.id))
        .await
        .unwrap();
    assert_eq!(copied_files.len(), 51);
    for copied in &copied_files {
        let history =
            aster_drive::db::repository::revision_repo::find_history_by_file_id(&db, copied.id)
                .await
                .unwrap();
        let revisions = aster_drive::db::repository::revision_repo::find_by_file_id(&db, copied.id)
            .await
            .unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].reason, "copy");
        assert_eq!(revisions[0].sequence, 1);
        assert_eq!(revisions[0].predecessor_revision_id, None);
        assert_eq!(history.current_revision_id, Some(revisions[0].id));
        assert_eq!(history.next_sequence, 2);

        if copied.name == "file-00.txt" || copied.name == "file-50.txt" {
            let snapshot =
                aster_drive::db::repository::revision_repo::find_properties(&db, revisions[0].id)
                    .await
                    .unwrap();
            assert_eq!(snapshot.len(), 1);
            assert_eq!(snapshot[0].namespace, "urn:aster:");
            assert_eq!(snapshot[0].name, "marker");
            let property =
                aster_forge_webdav::wire::xml::DavXmlFragment::from_stored(
                    snapshot[0].xml_value.as_deref().unwrap().as_bytes(),
                )
                .unwrap();
            assert_eq!(property.name(), "marker");
            assert_eq!(property.namespace(), Some("urn:aster:"));
            assert!(property.as_str().contains(&copied.name));
        }
    }
}

#[actix_web::test]
async fn test_webdav_propfind_allprop_honors_include() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/allprop-include.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("allprop include")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:allprop />
  <D:include>
    <D:quota-used-bytes />
    <D:getcontentlength />
  </D:include>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/allprop-include.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("HTTP/1.1 200 OK") && xml.contains("HTTP/1.1 404 Not Found"),
        "allprop/include should return default allprop values plus missing included props: {xml}"
    );
    assert!(
        xml.contains("quota-used-bytes"),
        "included DAV properties outside allprop must be reported instead of ignored: {xml}"
    );
    assert_eq!(
        xml.matches("getcontentlength").count(),
        2,
        "include should not duplicate properties already returned by allprop: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_quota_live_properties_follow_rfc_4331_boundaries() {
    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(
                aster_drive::api::extractors::DEFAULT_PAYLOAD_LIMIT,
            ))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &WebDavConfig::default(), &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let req = test::TestRequest::put()
        .uri("/webdav/quota-file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("1234567")
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let req = test::TestRequest::default()
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .uri("/webdav/quota-collection/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);

    let owner = user::Entity::find()
        .filter(user::Column::Username.eq("testuser"))
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    let owner_id = owner.id;
    let mut owner_active: aster_drive_model::entities::user::ActiveModel = owner.into();
    owner_active.storage_quota = Set(5);
    owner_active.update(state.writer_db()).await.unwrap();

    let explicit_quota = r#"<D:propfind xmlns:D="DAV:"><D:prop><D:quota-used-bytes/><D:quota-available-bytes/></D:prop></D:propfind>"#;
    for uri in ["/webdav/", "/webdav/quota-collection/"] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(explicit_quota)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        let statuses = propfind_statuses_by_property(&xml);
        assert!(statuses.contains(&(
            "quota-used-bytes".to_string(),
            "HTTP/1.1 200 OK".to_string()
        )));
        assert!(statuses.contains(&(
            "quota-available-bytes".to_string(),
            "HTTP/1.1 200 OK".to_string()
        )));
        assert_eq!(
            propfind_dav_property_text(&xml, "quota-used-bytes").as_deref(),
            Some("7"),
            "{xml}"
        );
        assert_eq!(
            propfind_dav_property_text(&xml, "quota-available-bytes").as_deref(),
            Some("0"),
            "used > total must saturate available bytes to zero: {xml}"
        );
    }

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "1"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(explicit_quota)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert_eq!(
        propfind_status_for_href_property(&xml, "/webdav/quota-collection/", "quota-used-bytes")
            .as_deref(),
        Some("HTTP/1.1 200 OK")
    );
    assert_eq!(
        propfind_status_for_href_property(&xml, "/webdav/quota-file.txt", "quota-used-bytes")
            .as_deref(),
        Some("HTTP/1.1 404 Not Found")
    );

    let req = test::TestRequest::with_uri("/webdav/quota-file.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(explicit_quota)
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body = test::read_body(resp).await;
    let statuses = propfind_statuses_by_property(&String::from_utf8_lossy(&body));
    for property in ["quota-used-bytes", "quota-available-bytes"] {
        assert!(statuses.contains(&(property.to_string(), "HTTP/1.1 404 Not Found".to_string())));
    }

    let allprop = r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/quota-collection/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(allprop)
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(!xml.contains("quota-used-bytes"));
    assert!(!xml.contains("quota-available-bytes"));

    let include = r#"<D:propfind xmlns:D="DAV:"><D:allprop/><D:include><D:quota-used-bytes/><D:quota-available-bytes/></D:include></D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/quota-collection/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(include)
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("quota-used-bytes"));
    assert!(xml.contains("quota-available-bytes"));

    let mut owner_active: aster_drive_model::entities::user::ActiveModel =
        user::Entity::find_by_id(owner_id)
            .one(state.writer_db())
            .await
            .unwrap()
            .unwrap()
            .into();
    owner_active.storage_quota = Set(0);
    owner_active.update(state.writer_db()).await.unwrap();

    let propname = r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/quota-collection/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propname)
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("quota-used-bytes"));
    assert!(
        !xml.contains("quota-available-bytes"),
        "infinite quota must leave available bytes undefined in propname: {xml}"
    );

    let req = test::TestRequest::with_uri("/webdav/quota-collection/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(explicit_quota)
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body = test::read_body(resp).await;
    let statuses = propfind_statuses_by_property(&String::from_utf8_lossy(&body));
    assert!(statuses.contains(&(
        "quota-used-bytes".to_string(),
        "HTTP/1.1 200 OK".to_string()
    )));
    assert!(statuses.contains(&(
        "quota-available-bytes".to_string(),
        "HTTP/1.1 404 Not Found".to_string()
    )));
}

#[actix_web::test]
async fn test_webdav_propfind_collection_does_not_report_getcontentlength() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/collection-length/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let allprop_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:allprop />
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/collection-length/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(allprop_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains("getcontentlength"),
        "allprop on a collection must not report getcontentlength: {xml}"
    );

    let propname_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:propname />
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/collection-length/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propname_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains("getcontentlength"),
        "propname on a collection must not list getcontentlength: {xml}"
    );

    let prop_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:getcontentlength />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/collection-length/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(prop_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("getcontentlength") && xml.contains("HTTP/1.1 404 Not Found"),
        "named getcontentlength on a collection should be reported missing: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_propfind_depth_one_large_directory_live_props() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/live-large/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    for index in 0..24 {
        let req = test::TestRequest::put()
            .uri(&format!("/webdav/live-large/file-{index}.txt"))
            .insert_header(("Authorization", auth.clone()))
            .set_payload(format!("live prop fixture {index}"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(
            resp.status() == 201 || resp.status() == 204,
            "PUT fixture file {index} should succeed, got {}",
            resp.status()
        );
    }

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:displayname />
    <D:resourcetype />
    <D:getcontentlength />
    <D:getlastmodified />
    <D:creationdate />
    <D:getetag />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/live-large/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "1"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);

    assert_eq!(
        xml.matches("<D:response>").count(),
        25,
        "Depth: 1 should include the directory plus all children: {xml}"
    );
    for index in 0..24 {
        assert!(
            xml.contains(&format!("file-{index}.txt")),
            "Depth: 1 live prop response should include file-{index}.txt: {xml}"
        );
    }
    assert!(
        xml.contains("getlastmodified") && xml.contains("getetag"),
        "live prop response should include requested live metadata: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_propfind_ignores_unknown_xml_extensions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let cases = [
        (
            "Litmus unknown DAV element before allprop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<propfind xmlns="DAV:">
  <foobar />
  <allprop />
</propfind>"#,
        ),
        (
            "unknown DAV and extension elements after allprop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <D:allprop />
  <D:future-selector />
  <X:future-selector />
</D:propfind>"#,
        ),
        (
            "unknown subtree containing DAV selectors",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <X:wrapper>
    <D:propname />
    <D:prop><D:getetag /></D:prop>
    <D:include><D:quota-used-bytes /></D:include>
  </X:wrapper>
  <D:allprop />
</D:propfind>"#,
        ),
        (
            "extension local names must not activate DAV selectors",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <X:propname />
  <X:prop><D:getetag /></X:prop>
  <X:allprop />
  <X:include><D:quota-used-bytes /></X:include>
  <D:allprop />
</D:propfind>"#,
        ),
        (
            "unknown attributes on root and selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension" X:mode="future">
  <D:allprop X:mode="future" />
</D:propfind>"#,
        ),
        (
            "unknown element between include and allprop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <D:include><D:quota-used-bytes /></D:include>
  <X:between />
  <D:allprop />
</D:propfind>"#,
        ),
    ];

    for (label, body) in cases {
        let req = test::TestRequest::with_uri("/webdav/")
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            207,
            "valid PROPFIND extension should be ignored for case: {label}"
        );
        assert_eq!(
            resp.headers()
                .get(actix_web::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/xml; charset=utf-8"),
            "PROPFIND should return XML for case: {label}"
        );
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        assert!(
            xml.contains("<D:multistatus") && xml.contains("<D:displayname"),
            "recognized allprop selector should remain active for case {label}: {xml}"
        );
        parse_xml(xml);
    }
}

#[actix_web::test]
async fn test_webdav_propfind_validates_unknown_subtrees_before_ignoring_them() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<!DOCTYPE propfind [
  <!ENTITY external SYSTEM "file:///TARGET">
]>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <X:ignored>&external;</X:ignored>
  <D:allprop />
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "XML safety validation must run before unknown subtrees are ignored"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("no-external-entities"),
        "external entity rejection should retain the DAV error condition: {xml}"
    );
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_propfind_rejects_invalid_request_grammar() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let cases = [
        (
            "include without allprop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:include><D:getcontentlength /></D:include>
</D:propfind>"#,
        ),
        (
            "mixed propname and prop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:propname />
  <D:prop><D:displayname /></D:prop>
</D:propfind>"#,
        ),
        (
            "allprop with prop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:allprop />
  <D:prop><D:displayname /></D:prop>
</D:propfind>"#,
        ),
        (
            "duplicate allprop selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:allprop />
  <D:allprop />
</D:propfind>"#,
        ),
        (
            "duplicate propname selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:propname />
  <D:propname />
</D:propfind>"#,
        ),
        (
            "duplicate prop selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop><D:displayname /></D:prop>
  <D:prop><D:getetag /></D:prop>
</D:propfind>"#,
        ),
        (
            "duplicate include selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:allprop />
  <D:include><D:getetag /></D:include>
  <D:include><D:quota-used-bytes /></D:include>
</D:propfind>"#,
        ),
        (
            "non-empty propfind without selector",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" />"#,
        ),
        (
            "unknown-only propfind",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:X="urn:aster:extension">
  <X:future-selector />
</D:propfind>"#,
        ),
        (
            "propfind root outside DAV namespace",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<X:propfind xmlns:X="urn:aster:extension">
  <X:allprop />
</X:propfind>"#,
        ),
    ];

    for (label, body) in cases {
        let req = test::TestRequest::with_uri("/webdav/")
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "invalid PROPFIND grammar should be rejected for case: {label}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_proppatch_rejects_dav_namespace_changes() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/dav-props.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("dav")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:">
  <D:set>
    <D:prop>
      <D:displayname>blocked</D:displayname>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/dav-props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("403") || xml.contains("Forbidden"),
        "DAV namespace writes should be rejected: {xml}"
    );

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:displayname />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/dav-props.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains("blocked"),
        "rejected DAV: property should not be persisted: {xml}"
    );
}

#[actix_web::test]
async fn test_webdav_proppatch_rejects_invalid_request_grammar() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/proppatch-invalid.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("invalid")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let cases = [
        (
            "empty propertyupdate",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" />"#,
        ),
        (
            "unknown instruction",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:">
  <D:foo />
</D:propertyupdate>"#,
        ),
        (
            "set without prop",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:">
  <D:set />
</D:propertyupdate>"#,
        ),
        (
            "set with unknown child",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <A:color>blue</A:color>
  </D:set>
</D:propertyupdate>"#,
        ),
        (
            "set with multiple prop containers",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop><A:color>blue</A:color></D:prop>
    <D:prop><A:size>large</A:size></D:prop>
  </D:set>
</D:propertyupdate>"#,
        ),
    ];

    for (label, body) in cases {
        let req = test::TestRequest::with_uri("/webdav/proppatch-invalid.txt")
            .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "invalid PROPPATCH grammar should be rejected for case: {label}"
        );
    }
}

#[actix_web::test]
async fn test_webdav_proppatch_is_atomic_when_one_property_fails() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/proppatch-atomic.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("atomic")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set>
    <D:prop>
      <A:color>green</A:color>
      <A:size>large</A:size>
    </D:prop>
  </D:set>
  <D:set>
    <D:prop>
      <D:displayname>blocked</D:displayname>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/proppatch-atomic.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("403") && xml.contains("424"),
        "mixed PROPPATCH failure should mark the protected property and dependent properties: {xml}"
    );
    let statuses = proppatch_statuses_by_property(&xml);
    assert_eq!(
        statuses.len(),
        3,
        "the adapter must not drop any property while pairing Forge's atomic statuses"
    );
    for expected in [
        ("color", "HTTP/1.1 424 Failed Dependency"),
        ("size", "HTTP/1.1 424 Failed Dependency"),
        ("displayname", "HTTP/1.1 403 Forbidden"),
    ] {
        assert!(
            statuses
                .iter()
                .any(|(property, status)| property == expected.0 && status == expected.1),
            "missing PROPPATCH property/status pair {expected:?}: {statuses:?}"
        );
    }

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:prop>
    <A:color />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/proppatch-atomic.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("404") && !xml.contains(">green<"),
        "failed PROPPATCH must not persist earlier successful-looking properties: {xml}"
    );
}

#[actix_web::test]
async fn test_webdav_hides_and_rejects_system_property_namespace() {
    use aster_drive::services::auth::local;

    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let claims = local::verify_token(&token, &state.config.auth.jwt_secret)
        .expect("access token should verify");
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/system-props.zip")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("zip")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let file = file_repo::find_by_name_in_folder(
        state.writer_db(),
        claims.user_id,
        None,
        "system-props.zip",
    )
    .await
    .expect("file lookup should succeed")
    .expect("uploaded file should exist");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "system.archive_preview",
        "zip_manifest.v2",
        Some("cached"),
    )
    .await
    .expect("internal system property should be writable through repo");

    let propfind_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:" xmlns:S="system.archive_preview">
  <D:prop>
    <S:zip_manifest.v2 />
  </D:prop>
</D:propfind>"#;
    let req = test::TestRequest::with_uri("/webdav/system-props.zip")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(propfind_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        !xml.contains("cached") && xml.contains("zip_manifest.v2") && xml.contains("404"),
        "requested system properties must be reported as missing without exposing values: {xml}"
    );

    let proppatch_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:S="system.archive_preview">
  <D:set>
    <D:prop>
      <S:zip_manifest.v2>tampered</S:zip_manifest.v2>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/system-props.zip")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(proppatch_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("403") || xml.contains("Forbidden"),
        "system namespace writes should be rejected: {xml}"
    );

    let cached = property_repo::find_by_key(
        state.writer_db(),
        EntityType::File,
        file.id,
        "system.archive_preview",
        "zip_manifest.v2",
    )
    .await
    .expect("system property lookup should succeed")
    .expect("system property should still exist");
    assert_eq!(
        cached.value.as_deref(),
        Some("cached"),
        "rejected PROPPATCH must not overwrite system property"
    );
}

#[actix_web::test]
async fn test_webdav_basic_auth_root_scope() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "scope-root" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: serde_json::Value = test::read_body_json(resp).await;
    let root_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "inside", "parent_id": root_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "outside" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let basic_scope_username = webdav_test_username("basic-scope");
    let basic_scope_password = webdav_test_password("BASIC_SCOPE");
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": &basic_scope_username,
            "password": &basic_scope_password,
            "root_folder_id": root_id,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let basic = basic_auth_header(&basic_scope_username, &basic_scope_password);

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", basic.clone()))
        .insert_header(("Depth", "1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("inside"));
    assert!(!xml.contains("outside"));

    let req = test::TestRequest::get()
        .uri("/webdav/outside/")
        .insert_header(("Authorization", basic.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status().is_client_error());
}

#[actix_web::test]
async fn test_webdav_options() {
    let app = setup_with_webdav!();

    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    // OPTIONS 应返回 DAV header
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::OPTIONS)
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let dav_header = resp
        .headers()
        .get("DAV")
        .map(|v| v.to_str().unwrap_or(""))
        .unwrap_or("");
    assert!(
        dav_header.contains("1"),
        "DAV header should contain '1', got: '{dav_header}'"
    );
    assert!(
        dav_header.contains("2"),
        "DAV header should advertise class 2 locking support, got: '{dav_header}'"
    );
}

#[actix_web::test]
async fn test_webdav_lock_unlock() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    // PUT 创建文件
    let req = test::TestRequest::put()
        .uri("/webdav/lockme.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("lock test")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    // LOCK 文件
    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;

    let req = test::TestRequest::with_uri("/webdav/lockme.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "LOCK should return 200, got {}",
        resp.status()
    );

    // 提取 Lock-Token header
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    assert!(
        !lock_token.is_empty(),
        "Lock-Token header should be present"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("lockroot") && xml.contains("/webdav/lockme.txt"),
        "LOCK response should include RFC 4918 lockroot for the locked resource: {xml}"
    );
    parse_xml(xml);

    // 删除应该失败（被锁了，没提交 token）
    let req = test::TestRequest::delete()
        .uri("/webdav/lockme.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 423 || resp.status() == 403,
        "DELETE locked file should fail, got {}",
        resp.status()
    );

    let req = test::TestRequest::with_uri("/webdav/lockme.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "Lock-Token",
            lock_token.trim_matches(|c| c == '<' || c == '>'),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "UNLOCK must reject malformed Lock-Token headers before token lookup"
    );

    let req = test::TestRequest::with_uri("/webdav/not-lockme.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        409,
        "UNLOCK request URI must identify the locked resource or its deep lock scope"
    );

    let req = test::TestRequest::delete()
        .uri("/webdav/lockme.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 423 || resp.status() == 403,
        "failed UNLOCK on another URI must leave the original lock active, got {}",
        resp.status()
    );

    // UNLOCK
    let req = test::TestRequest::with_uri("/webdav/lockme.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 200 || resp.status() == 204,
        "UNLOCK should return 200/204, got {}",
        resp.status()
    );

    // 解锁后删除应该成功
    let req = test::TestRequest::delete()
        .uri("/webdav/lockme.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 200 || resp.status() == 204,
        "DELETE after unlock should succeed, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_lock_resource_abuse_limit_rejects_new_placeholder_without_creating_file() {
    let app = setup_webdav_with_runtime_config(
        aster_drive::config::definitions::WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY,
        "1",
    )
    .await;
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;

    let req = test::TestRequest::with_uri("/webdav/locked-empty-1.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "first LOCK on an unmapped file should still create an RFC 4918 locked empty resource"
    );

    let req = test::TestRequest::with_uri("/webdav/locked-empty-2.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        507,
        "second active LOCK should hit the per-user resource-abuse guard"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/locked-empty-2.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "failed LOCK must not create the placeholder resource"
    );
}

#[actix_web::test]
async fn test_webdav_copy_locked_source_does_not_require_source_lock_token() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/copy-locked-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy locked source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/copy-locked-source.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/copy-locked-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-source-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY must not require source lock token because source is not modified, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/copy-locked-source-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "copy locked source");

    let req = test::TestRequest::with_uri("/webdav/copy-locked-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-source-if-target.txt"))
        .insert_header(("If", "(<urn:uuid:00000000-0000-0000-0000-000000000000>)"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "COPY source lock token is optional, but an explicitly submitted false token must fail"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/copy-locked-source-if-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "a failed COPY If condition must not create the destination"
    );

    let req = test::TestRequest::with_uri("/webdav/copy-locked-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-source-if-target.txt"))
        .insert_header(("If", format!("({lock_token})")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY with the explicitly submitted source token should proceed, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_copy_locked_destination_without_token_is_locked() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (uri, body) in [
        ("/webdav/copy-locked-dest-source.txt", "source replacement"),
        ("/webdav/copy-locked-dest-target.txt", "locked destination"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/copy-locked-dest-target.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let req = test::TestRequest::with_uri("/webdav/copy-locked-dest-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-dest-target.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::LOCKED,
        "COPY over a locked destination must require the destination lock token"
    );
}

#[actix_web::test]
async fn test_webdav_copy_locked_destination_accepts_tagged_destination_lock_token() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (uri, body) in [
        (
            "/webdav/copy-locked-dest-token-source.txt",
            "source replacement",
        ),
        (
            "/webdav/copy-locked-dest-token-target.txt",
            "locked destination",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/copy-locked-dest-token-target.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/copy-locked-dest-token-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-locked-dest-token-target.txt"))
        .insert_header((
            "If",
            format!(r#"</webdav/copy-locked-dest-token-target.txt> ({lock_token})"#),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY should proceed when the tagged destination token is submitted, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/copy-locked-dest-token-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "source replacement");

    let req = test::TestRequest::with_uri("/webdav/copy-locked-dest-token-target.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "the destination-root token must remain bound to the replacement file"
    );
}

#[actix_web::test]
async fn test_webdav_delete_rolls_back_when_rooted_lock_cleanup_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let path = "/webdav/atomic-delete-lock.txt";

    let req = test::TestRequest::put()
        .uri(path)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("delete rollback content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri(path)
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_delete_lock_failure",
        ResourceLockFailureEvent::Delete,
        None,
        "injected lock cleanup failure",
    )
    .await;
    let req = test::TestRequest::with_uri(path)
        .method(actix_web::http::Method::from_bytes(b"DELETE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("({lock_token})")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 500);
    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_delete_lock_failure").await;

    assert_eq!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-delete-lock.txt")
            .await
            .unwrap()
            .len(),
        1
    );

    let req = test::TestRequest::get()
        .uri(path)
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(test::read_body(resp).await, "delete rollback content");
}

#[actix_web::test]
async fn test_webdav_unlock_rolls_back_when_locked_flag_sync_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let path = "/webdav/atomic-unlock.txt";

    let req = test::TestRequest::put()
        .uri(path)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("unlock rollback content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri(path)
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_unlock_lock_row_failure",
        ResourceLockFailureEvent::Delete,
        None,
        "injected WebDAV unlock lock-row failure",
    )
    .await;
    let req = test::TestRequest::with_uri(path)
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 500);

    assert_eq!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-unlock.txt")
            .await
            .unwrap()
            .len(),
        1,
        "UNLOCK must retain the lock row when lock-row deletion fails"
    );

    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_unlock_lock_row_failure").await;
    let req = test::TestRequest::with_uri(path)
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Lock-Token", lock_token.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 204);
    assert!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-unlock.txt")
            .await
            .unwrap()
            .is_empty()
    );
}

#[actix_web::test]
async fn test_webdav_move_rolls_back_when_source_lock_cleanup_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let source = "/webdav/atomic-move-source.txt";
    let destination = "/webdav/atomic-move-target.txt";

    let req = test::TestRequest::put()
        .uri(source)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("move rollback content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_string();

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_move_lock_failure",
        ResourceLockFailureEvent::Delete,
        None,
        "injected source lock cleanup failure",
    )
    .await;
    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", destination))
        .insert_header(("If", format!("({lock_token})")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 500);
    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_move_lock_failure").await;

    for (uri, status) in [(source, 200), (destination, 404)] {
        let req = test::TestRequest::get()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), status, "unexpected state for {uri}");
    }
    assert_eq!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-move-source.txt")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[actix_web::test]
async fn test_webdav_recursive_delete_keeps_namespace_when_child_lock_cleanup_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let root = "/webdav/atomic-folder-delete/";
    let child = "/webdav/atomic-folder-delete/child.txt";

    let req = test::TestRequest::with_uri(root)
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let req = test::TestRequest::put()
        .uri(child)
        .insert_header(("Authorization", auth.clone()))
        .set_payload("child rollback content")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri(child)
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_string();

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_child_lock_failure",
        ResourceLockFailureEvent::Delete,
        None,
        "injected child lock cleanup failure",
    )
    .await;
    let req = test::TestRequest::with_uri(root)
        .method(actix_web::http::Method::from_bytes(b"DELETE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "If",
            format!("</webdav/atomic-folder-delete/child.txt> ({lock_token})"),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        500,
        "an atomic DELETE transaction failure must fail the whole request"
    );
    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_child_lock_failure").await;

    let req = test::TestRequest::get()
        .uri(child)
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "the failed child and its collection ancestor must both remain addressable"
    );
    assert_eq!(test::read_body(resp).await, "child rollback content");
    assert_eq!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-folder-delete/child.txt")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[actix_web::test]
async fn test_webdav_copy_rolls_back_when_destination_lock_rebind_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let source = "/webdav/atomic-copy-source.txt";
    let destination = "/webdav/atomic-copy-target.txt";

    for (uri, body) in [
        (source, "new copy content"),
        (destination, "old target content"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri(destination)
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_string();
    let old_lock = lock_repo::find_by_path(state.writer_db(), "/atomic-copy-target.txt")
        .await
        .unwrap()
        .pop()
        .unwrap();

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_rebind_lock_failure",
        ResourceLockFailureEvent::Update,
        Some("OLD.lockroot_path = '/atomic-copy-target.txt'"),
        "injected destination lock rebind failure",
    )
    .await;
    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", destination))
        .insert_header((
            "If",
            format!("</webdav/atomic-copy-target.txt> ({lock_token})"),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 500);
    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_rebind_lock_failure").await;

    let req = test::TestRequest::get()
        .uri(destination)
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(test::read_body(resp).await, "old target content");
    let current_lock = lock_repo::find_by_path(state.writer_db(), "/atomic-copy-target.txt")
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(current_lock.entity_id(), old_lock.entity_id());
    assert_eq!(current_lock.entity_type(), old_lock.entity_type());
}

#[actix_web::test]
async fn test_webdav_move_preserves_destination_lock_and_destroys_source_lock() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let source = "/webdav/move-lock-source.txt";
    let destination = "/webdav/move-lock-target.txt";

    for (uri, body) in [(source, "moved content"), (destination, "replaced content")] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let mut lock_tokens = Vec::new();
    for path in [source, destination] {
        let req = test::TestRequest::with_uri(path)
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(lock_body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        lock_tokens.push(
            resp.headers()
                .get("Lock-Token")
                .and_then(|value| value.to_str().ok())
                .unwrap()
                .to_string(),
        );
    }

    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", destination))
        .insert_header((
            "If",
            format!(
                "<{source}> ({}) <{destination}> ({})",
                lock_tokens[0], lock_tokens[1]
            ),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri(destination)
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_tokens[1].clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "the destination lock must be rebound to the moved replacement"
    );

    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Lock-Token", lock_tokens[0].clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        409,
        "a successful MOVE must destroy the lock rooted on the source"
    );
}

#[actix_web::test]
async fn test_webdav_copy_rebinds_all_shared_destination_root_locks() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let source = "/webdav/shared-copy-source.txt";
    let destination = "/webdav/shared-copy-target.txt";

    for (uri, body) in [
        (source, "shared replacement"),
        (destination, "old shared target"),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let shared_lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:shared/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let mut lock_tokens = Vec::new();
    for _ in 0..2 {
        let req = test::TestRequest::with_uri(destination)
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(shared_lock_body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        lock_tokens.push(
            resp.headers()
                .get("Lock-Token")
                .and_then(|value| value.to_str().ok())
                .unwrap()
                .to_string(),
        );
    }

    let req = test::TestRequest::with_uri(source)
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", destination))
        .insert_header(("If", format!("<{destination}> ({})", lock_tokens[0])))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "one shared token should satisfy one destination lock root"
    );

    for lock_token in lock_tokens {
        let req = test::TestRequest::with_uri(destination)
            .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Lock-Token", lock_token))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            204,
            "every shared destination-root lock must follow the replacement entity"
        );
    }
}

#[actix_web::test]
async fn test_webdav_lock_missing_file_creates_locked_empty_resource() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;

    let req = test::TestRequest::with_uri("/webdav/missing-lock-target.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "LOCK on a missing file URL should create a locked empty resource"
    );
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::get()
        .uri("/webdav/missing-lock-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert!(
        body.is_empty(),
        "locked empty resource should be zero bytes"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/missing-lock-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("blocked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "PUT without the lock token should not overwrite locked empty resource"
    );

    let submitted_lock_token = lock_token.trim_matches(|c| c == '<' || c == '>');
    let req = test::TestRequest::put()
        .uri("/webdav/missing-lock-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{submitted_lock_token}>)")))
        .set_payload("written after lock")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT with own lock token should overwrite locked empty resource, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/missing-lock-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "written after lock");
}

#[actix_web::test]
async fn test_webdav_lock_null_missing_parent_returns_conflict_without_side_effects() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let auth = basic_auth_header(&username, &password);
    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;

    let req = test::TestRequest::with_uri("/webdav/missing-parent/lock-null.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        409,
        "LOCK cannot create a lock-null resource when its parent collection is unmapped"
    );
    assert!(
        lock_repo::find_by_path(state.writer_db(), "/missing-parent/lock-null.txt")
            .await
            .unwrap()
            .is_empty(),
        "a missing lock-null parent must not leave a lock row"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/missing-parent/lock-null.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_lock_null_rolls_back_file_when_lock_insert_fails() {
    let (app, state) = setup_with_webdav_rate_limit(
        RateLimitConfig::default(),
        aster_drive::config::NetworkTrustConfig::default(),
    )
    .await;
    let (username, password) = seed_real_webdav_account(&state).await;
    let account = aster_drive::db::repository::webdav_account_repo::find_by_username(
        state.writer_db(),
        &username,
    )
    .await
    .unwrap()
    .expect("seeded WebDAV account should exist");
    let auth = basic_auth_header(&username, &password);

    install_resource_lock_failure_trigger(
        state.writer_db(),
        "webdav_lock_null_insert_failure",
        ResourceLockFailureEvent::Insert,
        None,
        "injected lock-null lock insert failure",
    )
    .await;

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/atomic-lock-null.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 500);

    remove_resource_lock_failure_trigger(state.writer_db(), "webdav_lock_null_insert_failure")
        .await;

    assert!(
        file_repo::find_by_name_in_folder(
            state.writer_db(),
            account.user_id,
            None,
            "atomic-lock-null.txt",
        )
        .await
        .unwrap()
        .is_none(),
        "a failed lock insert must roll back the lock-null file row"
    );
    assert!(
        lock_repo::find_by_path(state.writer_db(), "/atomic-lock-null.txt")
            .await
            .unwrap()
            .is_empty(),
        "a failed lock insert must not leave a lock row"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/atomic-lock-null.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_lock_mount_root_returns_success_instead_of_backend_error() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Timeout", "Second-3600"))
        .insert_header(("Depth", "infinity"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "LOCK on an existing mount root should succeed"
    );
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("root LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Lock-Token", lock_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "UNLOCK on the mount root should succeed"
    );
}

#[actix_web::test]
async fn test_webdav_depth_zero_collection_lock_protects_member_urls() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/parent-lock/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    for (path, body) in [
        ("/webdav/parent-lock/existing.txt", "existing"),
        ("/webdav/copy-into-parent-lock.txt", "copy"),
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/parent-lock/")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/parent-lock/new.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("new")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "PUT creating a member URL must submit the depth-0 parent collection lock token"
    );

    let req = test::TestRequest::with_uri("/webdav/parent-lock/lock-null.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "LOCK creating a lock-null member must submit the parent collection lock token"
    );

    let req = test::TestRequest::with_uri("/webdav/parent-lock/lock-null.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .insert_header(("If", format!("</webdav/parent-lock/> (<{lock_token}>)")))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "a tagged parent token should authorize lock-null member creation"
    );

    let req = test::TestRequest::delete()
        .uri("/webdav/parent-lock/existing.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "DELETE of a member URL must submit the depth-0 parent collection lock token"
    );

    let req = test::TestRequest::with_uri("/webdav/parent-lock/existing.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/moved-out-of-parent-lock.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "MOVE out of a depth-0 locked collection must submit the parent lock token"
    );

    let req = test::TestRequest::with_uri("/webdav/copy-into-parent-lock.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/parent-lock/copied.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "COPY into a depth-0 locked collection must submit the destination parent lock token"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/parent-lock/untagged.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{lock_token}>)")))
        .set_payload("untagged")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "an untagged parent token must not match the child Request-URI state"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/parent-lock/untagged.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "failed DAV If must not create the member"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/parent-lock/submitted.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{lock_token}>) (Not <DAV:no-lock>)")))
        .set_payload("submitted")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "a separately true If list must allow an untagged parent token to be submitted, got {}",
        resp.status()
    );

    let req = test::TestRequest::put()
        .uri("/webdav/parent-lock/tagged.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("</webdav/parent-lock/> (<{lock_token}>)")))
        .set_payload("tagged")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "a token tagged to the locked parent collection should allow member creation, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_depth_infinity_lock_accepts_tagged_root_token_for_descendant() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/deep-parent/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/deep-lock-copy-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/deep-parent/")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "infinity"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();
    let tagged_if = format!("</webdav/deep-parent/> (<{lock_token}>)");

    let req = test::TestRequest::put()
        .uri("/webdav/deep-parent/member.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", tagged_if.clone()))
        .set_payload("created")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "the tagged collection-root token should authorize descendant creation"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/deep-parent/member.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", tagged_if.clone()))
        .set_payload("updated")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "the tagged collection-root token should authorize descendant overwrite"
    );

    let property_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:">
  <D:set><D:prop><A:deep-lock>owner</A:deep-lock></D:prop></D:set>
</D:propertyupdate>"#;
    let req = test::TestRequest::with_uri("/webdav/deep-parent/member.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("If", tagged_if.clone()))
        .set_payload(property_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        207,
        "the tagged collection-root token should authorize descendant PROPPATCH"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/deep-parent/member.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("</webdav/unrelated/> (<{lock_token}>)")))
        .set_payload("wrong tag")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "a valid token tagged for an unrelated resource must not authorize the descendant"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/deep-parent/member.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("missing token")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "PUT without the token must remain locked"
    );

    let req = test::TestRequest::with_uri("/webdav/deep-parent/member.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPPATCH").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(property_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "PROPPATCH without the token must remain locked"
    );

    let req = test::TestRequest::delete()
        .uri("/webdav/deep-parent/member.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "DELETE without the token must remain locked"
    );

    let req = test::TestRequest::with_uri("/webdav/deep-parent/member.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/moved-out-of-deep-parent.txt"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "MOVE without the token must remain locked"
    );

    let req = test::TestRequest::with_uri("/webdav/deep-lock-copy-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "Destination",
            "/webdav/deep-parent/copied-without-token.txt",
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "COPY into the locked collection without the token must remain locked"
    );
}

#[actix_web::test]
async fn test_webdav_tagged_if_token_only_unlocks_matching_resource() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-scope.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/if-scope.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/if-scope.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("</webdav/other.txt> (<{lock_token}>)")))
        .set_payload("wrong resource")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "tagged If token for a different resource must fail the If precondition"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/if-scope.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("</webdav/if-scope.txt> (<{lock_token}>)")))
        .set_payload("matching resource")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "tagged If token for the request resource should unlock it, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_lock_enforces_lockinfo_grammar_and_timeout_headers() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (label, body) in [
        (
            "non-DAV lockinfo",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<X:lockinfo xmlns:X="urn:not-dav">
  <X:lockscope><X:exclusive/></X:lockscope>
  <X:locktype><X:write/></X:locktype>
</X:lockinfo>"#,
        ),
        (
            "ambiguous lockscope",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/><D:shared/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#,
        ),
        (
            "duplicate known locktype",
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/><D:write/></D:locktype>
</D:lockinfo>"#,
        ),
    ] {
        let req = test::TestRequest::with_uri("/webdav/invalid-lockinfo.txt")
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "LOCK should reject invalid lockinfo body for case: {label}"
        );
    }

    let extension_lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/><D:future-scope/></D:lockscope>
  <D:locktype><D:write/><D:other/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/extended-lockinfo.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(extension_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "unknown DAV: lockinfo extensions must be ignored"
    );

    let valid_lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/invalid-timeout.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .insert_header(("Timeout", "Second-x"))
        .set_payload(valid_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400, "invalid Timeout must be rejected");

    let req = test::TestRequest::with_uri("/webdav/overflow-timeout.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .insert_header(("Timeout", "Second-9223372036854775808"))
        .set_payload(valid_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "oversized numeric Timeout values should be clamped to the server maximum"
    );

    let req = test::TestRequest::with_uri("/webdav/infinite-timeout.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .insert_header(("Timeout", "Infinite"))
        .set_payload(valid_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "Infinite Timeout should be clamped to the server maximum"
    );

    let req = test::TestRequest::with_uri("/webdav/later-timeout.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .insert_header(("Timeout", "nonsense, Second-60"))
        .set_payload(valid_lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "Timeout parser should skip unsupported candidates and accept a later valid one"
    );
}

#[actix_web::test]
async fn test_webdav_lock_token_header_does_not_submit_write_lock_token() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/lock-token-header.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/lock-token-header.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/lock-token-header.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token.clone()))
        .set_payload("must stay locked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "Lock-Token request header must not replace If token submission for PUT"
    );

    let submitted_lock_token = lock_token.trim_matches(|c| c == '<' || c == '>');
    let req = test::TestRequest::put()
        .uri("/webdav/lock-token-header.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{submitted_lock_token}>)")))
        .set_payload("if unlocks")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "If token submission should still satisfy the lock, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_absolute_tagged_if_token_uses_request_origin_for_lock_submission() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-lock-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/if-lock-origin.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/if-lock-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header((
            "If",
            format!("<http://remote.example/webdav/if-lock-origin.txt> (<{lock_token}>)"),
        ))
        .set_payload("wrong origin")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "absolute tagged If token for another origin must fail precondition evaluation"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/if-lock-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header((
            "If",
            format!("<http://local.example/webdav/if-lock-origin.txt> (<{lock_token}>)"),
        ))
        .set_payload("same origin")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "absolute tagged If token for the request origin should satisfy the lock, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_lock_refresh_requires_if_header_token_submission() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/lock-refresh-if.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/lock-refresh-if.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/lock-refresh-if.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "empty-body LOCK refresh must not accept Lock-Token without If"
    );

    let submitted_lock_token = lock_token.trim_matches(|c| c == '<' || c == '>');
    let req = test::TestRequest::with_uri("/webdav/other-lock-refresh-if.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{submitted_lock_token}>)")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "empty-body LOCK refresh must target the locked resource or its deep lock scope"
    );

    let req = test::TestRequest::with_uri("/webdav/lock-refresh-if.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{submitted_lock_token}>")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "malformed If headers must be rejected instead of scanned for lock tokens"
    );

    let req = test::TestRequest::with_uri("/webdav/lock-refresh-if.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(<{submitted_lock_token}>)")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "empty-body LOCK refresh should accept token submitted through If"
    );
    assert!(
        resp.headers().get("Lock-Token").is_none(),
        "LOCK refresh response must not include a Lock-Token response header"
    );
}

#[actix_web::test]
async fn test_webdav_lock_refresh_counts_negated_tokens_as_submission() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/lock-refresh-not-token.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/lock-refresh-not-token.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/lock-refresh-not-token.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "If",
            format!("(<{lock_token}>) (Not <urn:uuid:not-submitted>)"),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "LOCK refresh requires exactly one submitted lock token; RFC 4918 still counts a negated state-token as submitted"
    );
}

#[actix_web::test]
async fn test_webdav_if_not_matching_current_lock_token_fails_precondition() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-not-lock.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/if-not-lock.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/if-not-lock.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("(Not <{lock_token}>)")))
        .set_payload("should fail")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "If: Not <current-lock-token> must fail as a precondition"
    );
}

#[actix_web::test]
async fn test_webdav_if_header_evaluates_etag_conditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-etag.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial etag")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/if-etag.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/if-etag.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", r#"(["definitely-wrong"])"#))
        .set_payload("wrong etag")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "PUT with non-matching If ETag must fail"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/if-etag.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", format!("([{etag}])")))
        .set_payload("matching etag")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT with matching If ETag should proceed, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/if-etag.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "matching etag");
}

#[actix_web::test]
async fn test_webdav_get_head_if_none_match_matching_etag_returns_not_modified() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/http-if-none-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("etag body")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/http-if-none-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();

    for method in [actix_web::http::Method::GET, actix_web::http::Method::HEAD] {
        let req = test::TestRequest::with_uri("/webdav/http-if-none-match.txt")
            .method(method.clone())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("If-None-Match", etag.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::NOT_MODIFIED,
            "{method} with matching If-None-Match should return 304"
        );
        assert_eq!(
            resp.headers()
                .get("ETag")
                .and_then(|value| value.to_str().ok()),
            Some(etag.as_str())
        );
    }
}

#[actix_web::test]
async fn test_webdav_get_head_return_last_modified() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/http-last-modified.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("last modified body")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let mut observed = Vec::new();
    for method in [actix_web::http::Method::GET, actix_web::http::Method::HEAD] {
        let req = test::TestRequest::with_uri("/webdav/http-last-modified.txt")
            .method(method.clone())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::OK,
            "{method} should succeed"
        );
        let last_modified = resp
            .headers()
            .get("Last-Modified")
            .and_then(|value| value.to_str().ok())
            .expect("GET/HEAD should return Last-Modified")
            .to_string();
        assert!(
            last_modified
                .parse::<actix_web::http::header::HttpDate>()
                .is_ok(),
            "Last-Modified should be a valid HTTP date: {last_modified}"
        );
        observed.push(last_modified);
    }

    assert_eq!(
        observed[0], observed[1],
        "GET and HEAD should expose the same Last-Modified for the same resource"
    );
}

#[actix_web::test]
async fn test_webdav_get_head_http_date_preconditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("date validator body")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    let last_modified = resp
        .headers()
        .get("Last-Modified")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return Last-Modified")
        .to_string();
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();
    let old_http_date = "Sun, 06 Nov 1994 08:49:37 GMT";

    for method in [actix_web::http::Method::GET, actix_web::http::Method::HEAD] {
        let req = test::TestRequest::with_uri("/webdav/http-date-preconditions.txt")
            .method(method.clone())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("If-Modified-Since", last_modified.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::NOT_MODIFIED,
            "{method} with matching If-Modified-Since should return 304"
        );
        assert_eq!(
            resp.headers()
                .get("Last-Modified")
                .and_then(|value| value.to_str().ok()),
            Some(last_modified.as_str())
        );
    }

    let req = test::TestRequest::get()
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Modified-Since", old_http_date))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::OK,
        "stale If-Modified-Since should not suppress the response body"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Unmodified-Since", old_http_date))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "If-Unmodified-Since should fail when the resource changed after the supplied timestamp"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-None-Match", "\"definitely-wrong\""))
        .insert_header(("If-Modified-Since", last_modified.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::OK,
        "If-None-Match should take precedence over If-Modified-Since when it is present"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/http-date-preconditions.txt")
        .insert_header(("Authorization", auth))
        .insert_header(("If-None-Match", etag))
        .insert_header(("If-Modified-Since", old_http_date))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::NOT_MODIFIED,
        "matching If-None-Match should still return 304 regardless of If-Modified-Since"
    );
}

#[actix_web::test]
async fn test_webdav_put_http_if_match_preconditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/http-if-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/http-if-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/http-if-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Match", "\"definitely-wrong\""))
        .set_payload("must not write")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "PUT with non-matching HTTP If-Match must fail"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/http-if-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "initial");

    let req = test::TestRequest::put()
        .uri("/webdav/http-if-match.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Match", etag))
        .set_payload("updated")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "PUT with matching HTTP If-Match should proceed, got {}",
        resp.status()
    );

    let req = test::TestRequest::put()
        .uri("/webdav/http-if-match-missing.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Match", "*"))
        .set_payload("must not create")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "PUT with If-Match: * must not create a missing resource"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/http-if-match-missing.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_webdav_mutations_http_etag_preconditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (path, body) in [
        ("/webdav/http-if-delete.txt", "delete source"),
        ("/webdav/http-if-copy.txt", "copy source"),
        ("/webdav/http-if-move.txt", "move source"),
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let req = test::TestRequest::delete()
        .uri("/webdav/http-if-delete.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-Match", "\"wrong-delete-etag\""))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED
    );

    let req = test::TestRequest::with_uri("/webdav/http-if-copy.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/http-if-copy-target.txt"))
        .insert_header(("If-Match", "\"wrong-copy-etag\""))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED
    );

    let req = test::TestRequest::with_uri("/webdav/http-if-move.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/http-if-move-target.txt"))
        .insert_header(("If-Match", "\"wrong-move-etag\""))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED
    );

    for (path, expected) in [
        ("/webdav/http-if-delete.txt", 200),
        ("/webdav/http-if-copy-target.txt", 404),
        ("/webdav/http-if-move-target.txt", 404),
    ] {
        let req = test::TestRequest::get()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected,
            "{path} precondition result mismatch"
        );
    }

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/http-if-delete.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let delete_etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();

    let req = test::TestRequest::delete()
        .uri("/webdav/http-if-delete.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If-None-Match", delete_etag))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PRECONDITION_FAILED,
        "DELETE with matching If-None-Match must fail with 412"
    );

    let req = test::TestRequest::with_uri("/webdav/http-if-copy.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/http-if-copy-target.txt"))
        .insert_header(("If-Match", "*"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::with_uri("/webdav/http-if-move.txt")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/http-if-move-target.txt"))
        .insert_header(("If-None-Match", "\"definitely-not-current\""))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);
}

#[actix_web::test]
async fn test_webdav_copy_evaluates_dav_if_etag_and_state_token_conditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/copy-if-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("copy If source")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/copy-if-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return source ETag")
        .to_string();

    for condition in [
        r#"(["wrong-copy-if-etag"])"#.to_string(),
        "(<urn:uuid:00000000-0000-0000-0000-000000000000>)".to_string(),
    ] {
        let req = test::TestRequest::with_uri("/webdav/copy-if-source.txt")
            .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", "/webdav/copy-if-target.txt"))
            .insert_header(("If", condition))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::PRECONDITION_FAILED,
            "COPY must reject a false DAV If condition"
        );
    }

    let req = test::TestRequest::get()
        .uri("/webdav/copy-if-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);

    let req = test::TestRequest::with_uri("/webdav/copy-if-source.txt")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/copy-if-target.txt"))
        .insert_header(("If", format!("([{etag}])")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "COPY with a matching DAV If ETag should proceed, got {}",
        resp.status()
    );
}

#[actix_web::test]
async fn test_webdav_read_methods_apply_if_header_preconditions() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-read.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("read precondition")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::get()
        .uri("/webdav/if-read.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", r#"(["wrong-etag"])"#))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 412, "GET must enforce failed If headers");

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/if-read.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", r#"(["wrong-etag"])"#))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 412, "HEAD must enforce failed If headers");

    let req = test::TestRequest::with_uri("/webdav/if-read.txt")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "0"))
        .insert_header(("If", r#"(["wrong-etag"])"#))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "PROPFIND must enforce failed If headers"
    );
}

#[actix_web::test]
async fn test_webdav_absolute_tagged_if_uri_uses_request_origin() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::HEAD)
        .uri("/webdav/if-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("HEAD should return ETag")
        .to_string();

    let req = test::TestRequest::put()
        .uri("/webdav/if-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header((
            "If",
            format!(r#"<http://local.example/webdav/if-origin.txt> ([{etag}])"#),
        ))
        .set_payload("same origin")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "absolute tagged If URI for the request origin should match, got {}",
        resp.status()
    );

    let req = test::TestRequest::put()
        .uri("/webdav/if-origin.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Host", "local.example"))
        .insert_header((
            "If",
            format!(r#"<http://remote.example/webdav/if-origin.txt> ([{etag}])"#),
        ))
        .set_payload("other origin")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "absolute tagged If URI for another origin must not match this resource"
    );
}

#[actix_web::test]
async fn test_webdav_if_header_allows_any_matching_state_list() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/if-or.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("initial")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::put()
        .uri("/webdav/if-or.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("If", r#"(["wrong-etag"]) (Not <DAV:no-lock>)"#))
        .set_payload("or branch")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status() == 201 || resp.status() == 204,
        "second If state-list should allow the request, got {}",
        resp.status()
    );

    let req = test::TestRequest::get()
        .uri("/webdav/if-or.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "or branch");
}

#[actix_web::test]
async fn test_webdav_if_header_uses_or_between_tagged_resource_groups() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for (path, body) in [
        ("/webdav/if-tagged-a.txt", "a"),
        ("/webdav/if-tagged-b.txt", "b"),
    ] {
        let req = test::TestRequest::put()
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let mut etags = Vec::new();
    for path in ["/webdav/if-tagged-a.txt", "/webdav/if-tagged-b.txt"] {
        let req = test::TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        etags.push(
            resp.headers()
                .get("ETag")
                .and_then(|value| value.to_str().ok())
                .expect("HEAD should return ETag")
                .to_string(),
        );
    }

    let req = test::TestRequest::put()
        .uri("/webdav/if-tagged-a.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "If",
            format!(
                r#"</webdav/if-tagged-a.txt> (["wrong-a"]) </webdav/if-tagged-b.txt> ([{}])"#,
                etags[1]
            ),
        ))
        .set_payload("one group matches")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        204,
        "a matching tagged-list production for another resource should satisfy the If header"
    );

    let req = test::TestRequest::put()
        .uri("/webdav/if-tagged-a.txt")
        .insert_header(("Authorization", auth.clone()))
        .insert_header((
            "If",
            r#"</webdav/if-tagged-a.txt> (["wrong-a"]) </webdav/if-tagged-b.txt> (["wrong-b"])"#,
        ))
        .set_payload("none match")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        412,
        "If must fail when no tagged-list production matches"
    );
}

#[actix_web::test]
async fn test_webdav_recursive_delete_is_atomic_when_a_descendant_is_locked() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/partial-delete/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/partial-delete/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked child")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-delete/locked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::delete()
        .uri("/webdav/partial-delete/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "recursive DELETE must reject the whole tree before deleting any resource"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/partial-delete/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "locked descendant should remain after atomic tree rejection"
    );
}

#[actix_web::test]
async fn test_webdav_recursive_delete_rejects_locked_root_before_deleting_children() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/locked-root/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/locked-root/child.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("must remain")
        .to_request();
    assert!(matches!(
        test::call_service(&app, req).await.status().as_u16(),
        201 | 204
    ));

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/locked-root/")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let req = test::TestRequest::delete()
        .uri("/webdav/locked-root/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 423);

    let req = test::TestRequest::get()
        .uri("/webdav/locked-root/child.txt")
        .insert_header(("Authorization", auth))
        .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        200,
        "root lock rejection must happen before any child is deleted"
    );
}

#[actix_web::test]
async fn test_webdav_recursive_move_reports_locked_children_as_multistatus() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in ["/webdav/partial-move/", "/webdav/move-target-parent/"] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    let req = test::TestRequest::put()
        .uri("/webdav/partial-move/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked child")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>testuser</D:href></D:owner>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-move/locked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-move/")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/move-target-parent/partial-move/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        207,
        "recursive MOVE with locked descendants should return Multi-Status"
    );
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "MOVE Multi-Status responses must not be cacheable"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("/webdav/partial-move/locked.txt"), "{xml}");
    assert!(xml.contains("423 Locked"), "{xml}");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "locked descendant should remain at the source after Multi-Status preflight failure"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/move-target-parent/partial-move/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "failed recursive MOVE should not create the destination subtree"
    );
}

#[actix_web::test]
async fn test_webdav_recursive_copy_continues_unlocked_siblings_after_locked_destination_child() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-copy-source/",
        "/webdav/partial-copy-source/open/",
        "/webdav/partial-copy-dest/",
        "/webdav/partial-copy-dest/locked/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    for (uri, body) in [
        (
            "/webdav/partial-copy-source/open/file.txt",
            "unlocked sibling",
        ),
        (
            "/webdav/partial-copy-source/locked/file.txt",
            "locked replacement",
        ),
        (
            "/webdav/partial-copy-dest/locked/file.txt",
            "locked existing",
        ),
    ] {
        if uri.contains("/partial-copy-source/locked/") {
            let req = test::TestRequest::with_uri("/webdav/partial-copy-source/locked/")
                .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
                .insert_header(("Authorization", auth.clone()))
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), 201);
        }
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-copy-dest/locked/file.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-copy-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-copy-dest/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("/webdav/partial-copy-dest/locked/file.txt"),
        "{xml}"
    );
    assert!(xml.contains("423 Locked"), "{xml}");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-copy-dest/open/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "deep COPY should still copy unlocked siblings when another member fails"
    );
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "unlocked sibling");
}

#[actix_web::test]
async fn test_webdav_recursive_copy_overwrite_removes_unmatched_destination_members() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-overwrite-source/",
        "/webdav/partial-overwrite-dest/",
        "/webdav/partial-overwrite-dest/orphan/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201, "MKCOL {uri} should succeed");
    }

    for (uri, body) in [
        (
            "/webdav/partial-overwrite-source/current.txt",
            "current source member",
        ),
        (
            "/webdav/partial-overwrite-dest/stale.txt",
            "stale destination member",
        ),
        (
            "/webdav/partial-overwrite-dest/orphan/open.txt",
            "unlocked orphan member",
        ),
        (
            "/webdav/partial-overwrite-dest/orphan/locked.txt",
            "locked orphan member",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-overwrite-dest/orphan/locked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-overwrite-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-overwrite-dest/"))
        .insert_header(("Overwrite", "T"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("/webdav/partial-overwrite-dest/orphan/locked.txt"),
        "{xml}"
    );
    assert!(xml.contains("423 Locked"), "{xml}");

    for (uri, expected_status) in [
        ("/webdav/partial-overwrite-dest/current.txt", 200),
        ("/webdav/partial-overwrite-dest/stale.txt", 404),
        ("/webdav/partial-overwrite-dest/orphan/open.txt", 404),
        ("/webdav/partial-overwrite-dest/orphan/locked.txt", 200),
    ] {
        let req = test::TestRequest::get()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status().as_u16(),
            expected_status,
            "unexpected overwrite result for {uri}"
        );
    }

    for (uri, expected_body) in [
        (
            "/webdav/partial-overwrite-dest/current.txt",
            "current source member",
        ),
        (
            "/webdav/partial-overwrite-dest/orphan/locked.txt",
            "locked orphan member",
        ),
    ] {
        let req = test::TestRequest::get()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "{uri} should remain readable");
        let body = test::read_body(resp).await;
        assert_eq!(String::from_utf8_lossy(&body), expected_body, "{uri}");
    }
}

#[actix_web::test]
async fn test_webdav_recursive_copy_preserves_locked_destination_root_file() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::with_uri("/webdav/partial-root-file-source/")
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/partial-root-file-source/child.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("source child")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::put()
        .uri("/webdav/partial-root-file-target")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked target file")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-root-file-target")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-root-file-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-root-file-target"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        423,
        "a lock on the request destination root is a request-level failure"
    );
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("/webdav/partial-root-file-target"), "{xml}");
    assert!(xml.contains("lock-token-submitted"), "{xml}");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-root-file-target")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "locked target file");
}

#[actix_web::test]
async fn test_webdav_recursive_move_replaces_destination_root_file_before_partial_move() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-move-over-file-source/",
        "/webdav/partial-move-over-file-source/open/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201, "MKCOL {uri} should succeed");
    }

    for (uri, body) in [
        (
            "/webdav/partial-move-over-file-source/open/file.txt",
            "movable child",
        ),
        (
            "/webdav/partial-move-over-file-source/locked.txt",
            "locked source child",
        ),
        (
            "/webdav/partial-move-over-file-target",
            "old destination file",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-move-over-file-source/locked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-move-over-file-source/")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-move-over-file-target/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-over-file-target/open/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "movable child");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-over-file-source/open/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        404,
        "successfully moved source members must be removed"
    );

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-over-file-source/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_webdav_recursive_copy_replaces_unlocked_destination_file_with_collection() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-file-to-dir-source/",
        "/webdav/partial-file-to-dir-source/replaced/",
        "/webdav/partial-file-to-dir-dest/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201, "MKCOL {uri} should succeed");
    }

    for (uri, body) in [
        (
            "/webdav/partial-file-to-dir-source/replaced/nested.txt",
            "nested source",
        ),
        (
            "/webdav/partial-file-to-dir-source/blocked.txt",
            "blocked replacement",
        ),
        (
            "/webdav/partial-file-to-dir-dest/replaced",
            "old destination file",
        ),
        (
            "/webdav/partial-file-to-dir-dest/blocked.txt",
            "locked destination",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-file-to-dir-dest/blocked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-file-to-dir-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-file-to-dir-dest/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);

    let req = test::TestRequest::get()
        .uri("/webdav/partial-file-to-dir-dest/replaced/nested.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "nested source");
}

#[actix_web::test]
async fn test_webdav_recursive_copy_file_does_not_replace_collection_with_locked_descendant() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-file-over-dir-source/",
        "/webdav/partial-file-over-dir-dest/",
        "/webdav/partial-file-over-dir-dest/replaced/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201, "MKCOL {uri} should succeed");
    }

    let req = test::TestRequest::put()
        .uri("/webdav/partial-file-over-dir-source/replaced")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("must not replace locked collection")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let req = test::TestRequest::put()
        .uri("/webdav/partial-file-over-dir-dest/replaced/locked-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked descendant")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req =
        test::TestRequest::with_uri("/webdav/partial-file-over-dir-dest/replaced/locked-child.txt")
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(lock_body)
            .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-file-over-dir-source/")
        .method(actix_web::http::Method::from_bytes(b"COPY").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-file-over-dir-dest/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("/webdav/partial-file-over-dir-dest/replaced/locked-child.txt"),
        "{xml}"
    );
    assert!(xml.contains("423 Locked"), "{xml}");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-file-over-dir-dest/replaced/locked-child.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "locked descendant");
}

#[actix_web::test]
async fn test_webdav_recursive_copy_move_stops_when_existing_destination_collection_is_locked() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;

    for method in ["COPY", "MOVE"] {
        let label = method.to_ascii_lowercase();
        let source_root = format!("/webdav/partial-dest-root-lock-{label}-source/");
        let source_child = format!("{source_root}open/");
        let source_file = format!("{source_child}file.txt");
        let destination_root = format!("/webdav/partial-dest-root-lock-{label}-dest/");
        let destination_child_file = format!("{destination_root}open/file.txt");

        for uri in [&source_root, &source_child, &destination_root] {
            let req = test::TestRequest::with_uri(uri)
                .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
                .insert_header(("Authorization", auth.clone()))
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), 201, "MKCOL {uri} should succeed");
        }

        let req = test::TestRequest::put()
            .uri(&source_file)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(format!("{method} must not write into locked destination"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);

        let req = test::TestRequest::with_uri(&destination_root)
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(lock_body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "LOCK {destination_root} should succeed");

        let req = test::TestRequest::with_uri(&source_root)
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Destination", destination_root.as_str()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            423,
            "{method} failure at a locked destination root is request-level"
        );
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        assert!(xml.contains(&destination_root), "{xml}");
        assert!(xml.contains("lock-token-submitted"), "{xml}");

        let req = test::TestRequest::get()
            .uri(&destination_child_file)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "{method} must not create descendants inside the locked destination collection"
        );

        let req = test::TestRequest::get()
            .uri(&source_file)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "{method} failure at the destination root must leave the source tree intact"
        );
    }
}

#[actix_web::test]
async fn test_webdav_recursive_move_continues_unlocked_siblings_after_locked_child() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    for uri in [
        "/webdav/partial-move-continue/",
        "/webdav/partial-move-continue/mixed/",
        "/webdav/partial-move-continue-target/",
    ] {
        let req = test::TestRequest::with_uri(uri)
            .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    for (uri, body) in [
        (
            "/webdav/partial-move-continue/mixed/open.txt",
            "unlocked sibling",
        ),
        (
            "/webdav/partial-move-continue/mixed/locked.txt",
            "locked child",
        ),
    ] {
        let req = test::TestRequest::put()
            .uri(uri)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status() == 201 || resp.status() == 204);
    }

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/partial-move-continue/mixed/locked.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::with_uri("/webdav/partial-move-continue/")
        .method(actix_web::http::Method::from_bytes(b"MOVE").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Destination", "/webdav/partial-move-continue-target/moved/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(
        xml.contains("/webdav/partial-move-continue/mixed/locked.txt"),
        "{xml}"
    );
    assert!(xml.contains("423 Locked"), "{xml}");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-continue-target/moved/mixed/open.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "deep MOVE should still move unlocked siblings when another member fails"
    );
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "unlocked sibling");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-continue/mixed/open.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404, "moved sibling must leave the source");

    let req = test::TestRequest::get()
        .uri("/webdav/partial-move-continue/mixed/locked.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "locked sibling must remain at the source"
    );
    let body = test::read_body(resp).await;
    assert_eq!(String::from_utf8_lossy(&body), "locked child");
}

#[actix_web::test]
async fn test_webdav_locked_response_includes_lock_token_submitted_error() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/locked-error-body.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/locked-error-body.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::put()
        .uri("/webdav/locked-error-body.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("blocked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::LOCKED);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("lock-token-submitted"), "{xml}");
    assert!(xml.contains("/webdav/locked-error-body.txt"), "{xml}");
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_unlock_wrong_uri_includes_lock_token_matches_request_uri_error() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/unlock-error-source.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("locked")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let lock_body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
</D:lockinfo>"#;
    let req = test::TestRequest::with_uri("/webdav/unlock-error-source.txt")
        .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Content-Type", "application/xml"))
        .insert_header(("Depth", "0"))
        .set_payload(lock_body)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let lock_token = resp
        .headers()
        .get("Lock-Token")
        .and_then(|value| value.to_str().ok())
        .expect("LOCK response should include Lock-Token")
        .to_string();

    let req = test::TestRequest::with_uri("/webdav/unlock-error-other.txt")
        .method(actix_web::http::Method::from_bytes(b"UNLOCK").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Lock-Token", lock_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), actix_web::http::StatusCode::CONFLICT);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("lock-token-matches-request-uri"), "{xml}");
    parse_xml(xml);
}

#[actix_web::test]
async fn test_webdav_unauthorized() {
    let app = setup_with_webdav!();

    // 无认证访问 WebDAV
    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get("WWW-Authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Basic realm=\"AsterDrive WebDAV\"")
    );
}

#[actix_web::test]
async fn test_webdav_xml_entrypoints_reject_probe_depth_without_crashing_process() {
    const PROBE_DEPTH: usize = 30_000;

    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/deep-xml-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("process must survive rejected XML")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let mut body = String::with_capacity(64 + PROBE_DEPTH * 7);
    body.push_str(r#"<D:propfind xmlns:D="DAV:">"#);
    for _ in 0..PROBE_DEPTH {
        body.push_str("<x>");
    }
    for _ in 0..PROBE_DEPTH {
        body.push_str("</x>");
    }
    body.push_str("</D:propfind>");
    assert!(body.len() < 1_048_576);

    for method in ["PROPFIND", "PROPPATCH", "LOCK"] {
        let req = test::TestRequest::with_uri("/webdav/deep-xml-target.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body.clone())
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "{method} must reject XML deeper than the WebDAV parser limit"
        );
    }

    for (method, expected_status) in [
        ("REPORT", actix_web::http::StatusCode::METHOD_NOT_ALLOWED),
        ("VERSION-CONTROL", actix_web::http::StatusCode::BAD_REQUEST),
    ] {
        let req = test::TestRequest::with_uri("/webdav/deep-xml-target.txt")
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body.clone())
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            expected_status,
            "{method} must preserve its capability/parser boundary"
        );
    }

    let req = test::TestRequest::get()
        .uri("/webdav/deep-xml-target.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(
        String::from_utf8_lossy(&body),
        "process must survive rejected XML"
    );
}

#[actix_web::test]
async fn test_webdav_bearer_access_token_is_rejected_with_basic_challenge() {
    let app = setup_with_webdav!();
    let (access, _) = register_and_login!(app);

    let req = test::TestRequest::with_uri("/webdav/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", format!("Bearer {access}")))
        .insert_header(("Depth", "0"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get("WWW-Authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Basic realm=\"AsterDrive WebDAV\"")
    );
}

#[actix_web::test]
async fn test_webdav_activity_is_durable_and_tracks_protocol_source_and_actor() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    state
        .runtime_config
        .apply(common::system_config_model("audit_log_enabled", "false"));
    for (method, path, payload, destination) in [
        ("PUT", "/webdav/activity-657.txt", "first", None),
        ("PUT", "/webdav/activity-657.txt", "edited", None),
        (
            "MOVE",
            "/webdav/activity-657.txt",
            "",
            Some("/webdav/renamed-657.txt"),
        ),
    ] {
        let mut request = test::TestRequest::default()
            .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
            .uri(path)
            .insert_header(("Authorization", auth.clone()))
            .set_payload(payload);
        if let Some(destination) = destination {
            request = request.insert_header(("Destination", destination));
        }
        let response = test::call_service(&app, request.to_request()).await;
        assert!(
            response.status().is_success(),
            "{method}: {}",
            response.status()
        );
    }
    use aster_drive_model::entities::workspace_activity;
    use sea_orm::QueryOrder;
    let records = workspace_activity::Entity::find()
        .order_by_asc(workspace_activity::Column::Id)
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|r| r.source == "webdav" && r.actor_name == "testuser")
    );
    assert_eq!(records[0].action, "file_upload");
    assert_eq!(records[1].action, "file_edit");
    assert_eq!(records[2].action, "file_move");
    assert_eq!(records[2].entity_name, "renamed-657.txt");
    let f = file_repo::find_by_id(state.writer_db(), records[2].entity_id)
        .await
        .unwrap();
    assert_eq!(f.modified_by_username.as_deref(), Some("testuser"));
}

#[actix_web::test]
async fn test_webdav_activity_lock_null_creation_uses_webdav_source() {
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    let body = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let response = test::call_service(
        &app,
        test::TestRequest::default()
            .method(actix_web::http::Method::from_bytes(b"LOCK").unwrap())
            .uri("/webdav/lock-null-source.txt")
            .insert_header(("Authorization", auth))
            .insert_header(("Content-Type", "application/xml"))
            .insert_header(("Depth", "0"))
            .set_payload(body)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 201);
    use aster_drive_model::entities::workspace_activity;
    let records = workspace_activity::Entity::find()
        .filter(workspace_activity::Column::Action.eq("file_create"))
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].source, "webdav");
}

async fn trash_purge_blocks_webdav_deletion(team_scope: bool) {
    use aster_drive_model::{entities::background_task, types::BackgroundTaskStatus};
    use sea_orm::sea_query::Expr;
    let (app, state) = setup_with_webdav!(with_state);
    let (token, _) = register_and_login!(app);
    let base = if team_scope {
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/v1/teams")
                .insert_header(("Cookie", common::access_cookie_header(&token)))
                .insert_header(common::csrf_header_for(&token))
                .set_json(serde_json::json!({"name":"WebDAV trash coordination"}))
                .to_request(),
        )
        .await;
        let body: serde_json::Value = test::read_body_json(response).await;
        format!("/api/v1/teams/{}", body["data"]["id"].as_i64().unwrap())
    } else {
        "/api/v1".into()
    };
    let username = webdav_test_username("trash-purge");
    let password = webdav_test_password("TRASH_PURGE");
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("{base}/webdav-accounts"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({"username":username,"password":password}))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 201);
    let auth = basic_auth_header(&username, &password);
    for (method, url, content) in [
        ("PUT", "/webdav/kept.txt", "retained content"),
        ("MKCOL", "/webdav/kept-folder/", ""),
        ("PUT", "/webdav/kept-folder/child.txt", "retained child"),
    ] {
        let response = test::call_service(
            &app,
            test::TestRequest::default()
                .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
                .uri(url)
                .insert_header(("Authorization", auth.as_str()))
                .set_payload(content)
                .to_request(),
        )
        .await;
        assert!(response.status().is_success());
    }
    let response = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("{base}/trash"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request(),
    )
    .await;
    let body: serde_json::Value = test::read_body_json(response).await;
    let task_id = body["data"]["id"].as_i64().unwrap();
    for status in [
        BackgroundTaskStatus::Pending,
        BackgroundTaskStatus::Processing,
        BackgroundTaskStatus::Retry,
        BackgroundTaskStatus::Canceling,
    ] {
        background_task::Entity::update_many()
            .col_expr(background_task::Column::Status, Expr::value(status))
            .filter(background_task::Column::Id.eq(task_id))
            .exec(state.writer_db())
            .await
            .unwrap();
        for url in ["/webdav/kept.txt", "/webdav/kept-folder/"] {
            let response = test::call_service(
                &app,
                test::TestRequest::delete()
                    .uri(url)
                    .insert_header(("Authorization", auth.as_str()))
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), 409, "{status:?}: {url}");
            let body = test::read_body(response).await;
            assert!(
                !String::from_utf8_lossy(&body).contains("\"code\""),
                "WebDAV must retain protocol responses"
            );
        }
        for url in ["/webdav/kept.txt", "/webdav/kept-folder/child.txt"] {
            let response = test::call_service(
                &app,
                test::TestRequest::get()
                    .uri(url)
                    .insert_header(("Authorization", auth.as_str()))
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), 200, "rejected DELETE must retain bytes");
        }
    }
    background_task::Entity::update_many()
        .col_expr(
            background_task::Column::Status,
            Expr::value(BackgroundTaskStatus::Canceled),
        )
        .filter(background_task::Column::Id.eq(task_id))
        .exec(state.writer_db())
        .await
        .unwrap();
    for url in ["/webdav/kept.txt", "/webdav/kept-folder/"] {
        let response = test::call_service(
            &app,
            test::TestRequest::delete()
                .uri(url)
                .insert_header(("Authorization", auth.as_str()))
                .to_request(),
        )
        .await;
        assert!(response.status().is_success());
    }
}

#[actix_web::test]
async fn test_personal_trash_purge_blocks_webdav_delete() {
    trash_purge_blocks_webdav_deletion(false).await;
}

#[actix_web::test]
async fn test_team_trash_purge_blocks_webdav_delete() {
    trash_purge_blocks_webdav_deletion(true).await;
}

/// Browser isolation is a response policy, not a file rewrite: WebDAV clients retain bytes,
/// metadata and conditional/range semantics for active documents and ordinary binary files.
#[actix_web::test]
async fn test_webdav_active_content_isolation_preserves_bytes_and_protocol_semantics() {
    let app = setup_with_webdav!();
    let (token, _) = register_and_login!(app);
    let auth = create_webdav_basic_auth!(app, token);
    for (name, mime) in [
        ("unsafe.html", "text/html"),
        ("unsafe.xhtml", "application/xhtml+xml"),
        ("unsafe.svg", "image/svg+xml"),
        ("plain.txt", "text/plain"),
    ] {
        let path = format!("/webdav/{name}");
        let bytes = b"<script>parent.document.title='unsafe'</script>";
        let request = test::TestRequest::put()
            .uri(&path)
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Content-Type", mime))
            .set_payload(bytes.to_vec())
            .to_request();
        assert_eq!(test::call_service(&app, request).await.status(), 201);
        let request = test::TestRequest::get()
            .uri(&path)
            .insert_header(("Authorization", auth.clone()))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), 200);
        let etag = response
            .headers()
            .get("ETag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            response.headers().get("X-Content-Type-Options").unwrap(),
            "nosniff"
        );
        match mime {
            "text/plain" => assert!(!response.headers().contains_key("Content-Security-Policy")),
            _ => assert_eq!(
                response.headers().get("Content-Security-Policy").unwrap(),
                "sandbox"
            ),
        }
        assert_eq!(test::read_body(response).await.as_ref(), bytes);
        for (method, range, cached, status) in [
            ("HEAD", None, false, 200),
            ("GET", Some("bytes=0-7"), false, 206),
            ("GET", None, true, 304),
        ] {
            let mut request = test::TestRequest::default()
                .method(actix_web::http::Method::from_bytes(method.as_bytes()).unwrap())
                .uri(&path)
                .insert_header(("Authorization", auth.clone()));
            if let Some(range) = range {
                request = request.insert_header(("Range", range));
            }
            if cached {
                request = request.insert_header(("If-None-Match", etag.clone()));
            }
            let response = test::call_service(&app, request.to_request()).await;
            assert_eq!(response.status(), status);
            match mime {
                "text/plain" => {}
                _ => assert_eq!(
                    response.headers().get("Content-Security-Policy").unwrap(),
                    "sandbox"
                ),
            }
            if range.is_some() {
                assert_eq!(test::read_body(response).await.as_ref(), &bytes[..8]);
            }
        }
    }
}

/// A stored property whose local name or namespace is not valid XML must not break PROPFIND
/// (RFC 4918 §9.1): Forge leaves it out and logs a warning (#863).
#[actix_web::test]
async fn test_webdav_propfind_skips_xml_invalid_stored_property_names() {
    use aster_drive::services::auth::local;

    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let claims = local::verify_token(&token, &state.config.auth.jwt_secret)
        .expect("access token should verify");
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::put()
        .uri("/webdav/xml-names.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("xml names")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let file = file_repo::find_by_name_in_folder(
        state.writer_db(),
        claims.user_id,
        None,
        "xml-names.txt",
    )
    .await
    .expect("file lookup should succeed")
    .expect("uploaded file should exist");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:invalid",
        "my prop",
        Some("<bad/>"),
    )
    .await
    .expect("invalid stored property should be writable through the repo");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:valid",
        "good",
        Some("ok"),
    )
    .await
    .expect("valid stored property should be writable");

    for body in [
        r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#,
        r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#,
    ] {
        let req = test::TestRequest::with_uri("/webdav/xml-names.txt")
            .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
            .insert_header(("Authorization", auth.clone()))
            .insert_header(("Depth", "0"))
            .insert_header(("Content-Type", "application/xml"))
            .set_payload(body)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 207);
        let body = test::read_body(resp).await;
        let xml = String::from_utf8_lossy(&body);
        parse_xml(&xml);
        assert!(
            xml.contains("good"),
            "valid dead property should still be listed: {xml}"
        );
        assert!(
            !xml.contains("my prop"),
            "invalid stored property name should be left out: {xml}"
        );
    }
}

/// The parent listing of a file with an XML-invalid stored property must still render (#863).
#[actix_web::test]
async fn test_webdav_propfind_parent_lists_xml_invalid_property_child() {
    use aster_drive::services::auth::local;

    let state = common::setup().await;
    let db1 = state.writer_db().clone();
    let db2 = state.writer_db().clone();
    let webdav_config = aster_drive::config::WebDavConfig::default();
    let app = test::init_service(
        App::new()
            .wrap(aster_forge_middleware::actix::security_headers::default_headers())
            .app_data(web::PayloadConfig::new(10 * 1024 * 1024))
            .app_data(web::JsonConfig::default().limit(1024 * 1024))
            .app_data(web::Data::new(state.clone()))
            .configure(move |cfg| {
                aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                aster_drive::api::configure_primary(
                    cfg,
                    &db1,
                    &Default::default(),
                    &Default::default(),
                );
            }),
    )
    .await;

    let (token, _) = register_and_login!(app);
    let claims = local::verify_token(&token, &state.config.auth.jwt_secret)
        .expect("access token should verify");
    let auth = create_webdav_basic_auth!(app, token);

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::from_bytes(b"MKCOL").unwrap())
        .uri("/webdav/xml-names-child/")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);

    let req = test::TestRequest::put()
        .uri("/webdav/xml-names-child/file.txt")
        .insert_header(("Authorization", auth.clone()))
        .set_payload("xml names")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 201 || resp.status() == 204);

    let folder = folder_repo::find_by_name_in_parent(
        state.writer_db(),
        claims.user_id,
        None,
        "xml-names-child",
    )
    .await
    .expect("folder lookup should succeed")
    .expect("created folder should exist");
    let file = file_repo::find_by_name_in_folder(
        state.writer_db(),
        claims.user_id,
        Some(folder.id),
        "file.txt",
    )
    .await
    .expect("file lookup should succeed")
    .expect("uploaded file should exist");
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file.id,
        "urn:aster:invalid",
        "1abc",
        Some("<bad/>"),
    )
    .await
    .expect("invalid stored property should be writable");

    let req = test::TestRequest::with_uri("/webdav/xml-names-child/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth))
        .insert_header(("Depth", "1"))
        .set_payload(r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 207);
    let body = test::read_body(resp).await;
    let xml = String::from_utf8_lossy(&body);
    parse_xml(&xml);
    assert!(xml.contains("file.txt"), "child must be listed: {xml}");
}

/// The REST API refuses stored property names that XML cannot express, and still lists and
/// deletes properties already stored under an invalid name (#863).
#[actix_web::test]
async fn test_properties_rest_validates_xml_names_and_keeps_existing_rows() {
    let app = setup_with_webdav!();
    let state = common::setup().await;
    let _ = state;
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file!(app, token);

    let invalid_body = [
        ("aster:", "my prop"),
        ("urn:aster:valid", "1abc"),
        ("urn:aster:invalid ns", "color"),
    ];
    for (namespace, name) in invalid_body {
        let req = test::TestRequest::put()
            .uri(&format!("/api/v1/properties/file/{file_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "namespace": namespace,
                "name": name,
                "value": "red"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "namespace {namespace:?} and name {name:?} are not valid XML"
        );
        let body: serde_json::Value = test::read_body_json(resp).await;
        let message = body["msg"].as_str().unwrap_or_default();
        let expected = if name == "my prop" || name == "1abc" {
            "property name is not a valid XML local name"
        } else {
            "property namespace is not a valid XML namespace name"
        };
        assert_eq!(message, expected);
    }

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/properties/file/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "namespace": "urn:aster:valid",
            "name": "color",
            "value": "blue"
        }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    // Rows stored before validation local names keep listing and deleting through REST.
    let stored = property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file_id,
        "urn:aster:legacy",
        "my prop",
        Some("old"),
    )
    .await
    .expect("legacy invalid property should be writable through the repo");
    assert!(stored.id > 0);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/properties/file/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = test::read_body_json(resp).await;
    let listed = body["data"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|item| item["namespace"] == "urn:aster:legacy" && item["name"] == "my prop"),
        "stored invalid name should list: {listed:?}"
    );

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/properties/file/{file_id}/urn:aster:legacy/my prop"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "stored invalid name should delete");
}
