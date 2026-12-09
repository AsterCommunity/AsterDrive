//! Fixtures for lock tests between several principals: one team, two members, three accounts.

use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::entities::{team_member, user, webdav_account};
use aster_drive_model::types::{TeamMemberRole, UserRole, UserStatus};
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use base64::Engine;
use sea_orm::{ActiveModelTrait, Set};

pub(crate) const EXCLUSIVE: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>test</D:owner>
</D:lockinfo>"#;

pub(crate) const SHARED: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:shared/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>test</D:owner>
</D:lockinfo>"#;

pub(crate) const LOCKDISCOVERY: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:"><D:prop><D:lockdiscovery/></D:prop></D:propfind>"#;

/// The first lock token a response body names.
pub(crate) fn token_in(body: &str) -> String {
    let start = body.find("urn:uuid:").expect("the body names a lock token");
    body[start..start + "urn:uuid:".len() + 36].to_owned()
}

pub(crate) const PROPPATCH: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:test">
  <D:set><D:prop><Z:note>changed</Z:note></D:prop></D:set>
</D:propertyupdate>"#;

/// Two members of one team. Alice has two WebDAV accounts on the team, Bob one.
pub(crate) struct TeamPrincipals {
    pub(crate) team_id: i64,
    pub(crate) alice_id: i64,
    pub(crate) bob_id: i64,
    pub(crate) alice: String,
    pub(crate) alice_second: String,
    pub(crate) bob: String,
}

fn basic(username: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    )
}

async fn member(state: &PrimaryAppState, name: &str) -> user::Model {
    let now = SystemClock.now();
    let group =
        aster_drive::db::repository::policy_group_repo::find_default_group(state.writer_db())
            .await
            .unwrap()
            .expect("default policy group");
    let user = user::ActiveModel {
        username: Set(format!("{name}-{}", uuid::Uuid::new_v4().simple())),
        email: Set(format!(
            "{name}-{}@example.com",
            uuid::Uuid::new_v4().simple()
        )),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(Some(group.id)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    state
        .policy_snapshot
        .set_user_policy_group(user.id, group.id);
    user
}

/// A WebDAV account of `user_id` on a team (`None`: the personal workspace), mounted at
/// `root_folder_id` (`None`: the whole workspace).
pub(crate) async fn account(
    state: &PrimaryAppState,
    user_id: i64,
    team_id: Option<i64>,
    root_folder_id: Option<i64>,
) -> String {
    let now = SystemClock.now();
    let username = format!("dav-{}", uuid::Uuid::new_v4().simple());
    let password = format!("TEST_PASSWORD_{}", uuid::Uuid::new_v4().simple());
    webdav_account::ActiveModel {
        user_id: Set(user_id),
        team_id: Set(team_id),
        username: Set(username.clone()),
        password_hash: Set(aster_forge_crypto::hash_password(&password).unwrap()),
        root_folder_id: Set(root_folder_id),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    basic(&username, &password)
}

/// The id of the folder or file the WebDAV path resolver finds at `href`, a percent-encoded
/// `/webdav/...` path in `user_id`'s personal workspace.
///
/// Tests about other spellings of a name ask this rather than a name lookup: the path walk is
/// what WebDAV uses, and on SQLite and PostgreSQL it compares personal folder names byte for
/// byte, while name lookups also match another Unicode normalization (AsterDrive#857).
pub(crate) async fn resolved_id(state: &PrimaryAppState, user_id: i64, href: &str) -> Option<i64> {
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};
    let decoded = percent_encoding::percent_decode_str(href.trim_start_matches("/webdav"))
        .decode_utf8()
        .unwrap();
    let path = aster_forge_webdav::DavPath::new(&decoded).unwrap();
    match resolve_path(state.writer_db(), user_id, &path, None).await {
        Ok(ResolvedNode::Folder(folder)) => Some(folder.id),
        Ok(ResolvedNode::File(file)) => Some(file.id),
        Ok(ResolvedNode::Root) | Err(_) => None,
    }
}

/// A user and a WebDAV account on their whole personal workspace. `name` is the username, so it
/// follows the username rule: 4 to 16 bytes.
pub(crate) async fn personal(state: &PrimaryAppState, name: &str) -> (i64, String) {
    assert!(
        (4..=16).contains(&name.len()),
        "test username {name:?} must be 4 to 16 bytes long, like every username"
    );
    let user =
        crate::common::create_test_account(state, name, &format!("{name}@example.com"), "pass1234")
            .await
            .unwrap();
    (user.id, account(state, user.id, None, None).await)
}

pub(crate) async fn team_principals(state: &PrimaryAppState) -> TeamPrincipals {
    let alice = member(state, "alice").await;
    let bob = member(state, "bob").await;
    let team = aster_drive::services::workspace::team::create_team(
        state,
        alice.id,
        aster_drive::services::workspace::team::CreateTeamInput {
            name: "Lock principals".to_string(),
            description: None,
        },
    )
    .await
    .unwrap();
    let now = SystemClock.now();
    team_member::ActiveModel {
        team_id: Set(team.id),
        user_id: Set(bob.id),
        role: Set(TeamMemberRole::Member),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    TeamPrincipals {
        team_id: team.id,
        alice_id: alice.id,
        bob_id: bob.id,
        alice: account(state, alice.id, Some(team.id), None).await,
        alice_second: account(state, alice.id, Some(team.id), None).await,
        bob: account(state, bob.id, Some(team.id), None).await,
    }
}

/// Sends one WebDAV request and returns its status, its `Lock-Token` header and its body.
macro_rules! dav {
    ($app:expr, $auth:expr, $method:expr, $path:expr) => {
        dav!($app, $auth, $method, $path, [], "")
    };
    ($app:expr, $auth:expr, $method:expr, $path:expr, [$($header:expr),* $(,)?]) => {
        dav!($app, $auth, $method, $path, [$($header),*], "")
    };
    ($app:expr, $auth:expr, $method:expr, $path:expr, [$($header:expr),* $(,)?], $body:expr) => {{
        let request = actix_web::test::TestRequest::with_uri($path)
            .method(actix_web::http::Method::from_bytes($method.as_bytes()).unwrap())
            .insert_header(("Authorization", $auth.clone()))
            $(.insert_header($header))*
            .set_payload($body)
            .to_request();
        let response = actix_web::test::call_service(&$app, request).await;
        let status = response.status().as_u16();
        let lock_token = response
            .headers()
            .get("Lock-Token")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim_matches(|c| c == '<' || c == '>').to_owned());
        let body = actix_web::test::read_body(response).await;
        (status, lock_token, String::from_utf8_lossy(&body).into_owned())
    }};
}

/// The WebDAV and REST app over an existing state, for a state built with its own clock.
macro_rules! webdav_app {
    ($state:expr) => {{
        use actix_web::{App, test, web};
        let state = $state.clone();
        let db1 = state.writer_db().clone();
        let db2 = state.writer_db().clone();
        let webdav_config = aster_drive::config::WebDavConfig::default();
        let limiters = common::route_limiters(&state);
        test::init_service(
            App::new()
                .app_data(web::PayloadConfig::new(
                    aster_drive::api::extractors::DEFAULT_PAYLOAD_LIMIT,
                ))
                .app_data(web::JsonConfig::default().limit(1024 * 1024))
                .app_data(web::Data::new(state.clone()))
                .configure(move |cfg| {
                    aster_drive::webdav::configure(cfg, &webdav_config, &db2);
                    aster_drive::api::configure_primary(cfg, &db1, &Default::default(), &limiters);
                }),
        )
        .await
    }};
}
