//! 服务模块：`remote::node_enrollment`。

use aster_forge_db::transaction;
use std::time::Duration;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::master_binding_repo;
use crate::errors::{AsterError, Result};
use crate::services::{remote::enrollment, remote::master_binding};
use crate::storage::remote_protocol::{ApiEnvelope, normalize_remote_base_url};
use aster_drive_model::entities::master_binding as master_binding_entity;
use sea_orm::{DatabaseConnection, Set};
use serde::Deserialize;

/// Environment variable carrying the master base URL for unattended
/// follower enrollment bootstrap.
pub const BOOTSTRAP_REMOTE_MASTER_URL_ENV: &str = "ASTER_BOOTSTRAP_REMOTE_MASTER_URL";
/// Environment variable carrying the one-time enrollment token; must be set
/// together with [`BOOTSTRAP_REMOTE_MASTER_URL_ENV`].
pub const BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV: &str = "ASTER_BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN";
/// Bind host seeded into generated follower configuration so the follower
/// accepts connections from outside its own host.
pub const FOLLOWER_DEFAULT_SERVER_HOST: &str = "0.0.0.0";

/// Follower-side enrollment input, taken from the CLI or the bootstrap env.
#[derive(Debug, Clone)]
pub struct NodeEnrollmentInput {
    /// Public base URL of the master to enroll with.
    pub master_url: String,
    /// One-time enrollment token issued by the master.
    pub token: String,
}

/// Result of a completed follower enrollment: how the binding landed and
/// the persisted binding itself.
#[derive(Debug, Clone)]
pub struct NodeEnrollmentResult {
    /// `"created"` when a new binding was inserted, `"updated"` when an
    /// existing binding with the same access key was refreshed.
    pub action: &'static str,
    /// The follower-side master binding written by this enrollment.
    pub binding: master_binding_entity::Model,
}

/// Outcome of the unattended env-driven enrollment bootstrap at startup.
#[derive(Debug, Clone)]
pub enum NodeEnrollmentBootstrapOutcome {
    /// Neither bootstrap environment variable was set.
    NotConfigured,
    /// Enrollment ran to completion; `action` mirrors the binding upsert
    /// result (`"created"` or `"updated"`).
    Enrolled {
        /// How the binding landed: `"created"` or `"updated"`.
        action: &'static str,
    },
    /// Bootstrap envs match a binding that already exists, so startup
    /// proceeds without enrolling again.
    AlreadyConfigured,
}

/// Seeds the follower configuration baseline: default config forced into
/// follower mode, bound to [`FOLLOWER_DEFAULT_SERVER_HOST`].
pub fn follower_seed_config() -> crate::config::Config {
    let mut default = crate::config::Config::default();
    default.server.start_mode = crate::config::node_mode::NodeRuntimeMode::Follower;
    default.server.host = FOLLOWER_DEFAULT_SERVER_HOST.to_string();
    default
}

/// Before the database exists, materializes a follower seed config file when
/// the bootstrap envs are present so startup can enroll from configuration
/// alone. Returns `Ok(None)` when no bootstrap env is set; an existing
/// config file is kept as-is.
pub fn prepare_follower_bootstrap_config<F>(
    location: &crate::config::ConfigLocation,
    get_env: &F,
) -> Result<Option<std::path::PathBuf>>
where
    F: Fn(&str) -> Option<String>,
{
    if read_bootstrap_input(get_env)?.is_none() {
        return Ok(None);
    }
    location.ensure_default(&follower_seed_config()).map(Some)
}

/// Runs the full follower enrollment flow: redeems the token with the
/// master, upserts the master binding in one transaction (reconciling
/// transport and desired revision from the bootstrap payload), then acks the
/// session so the master marks enrollment completed.
pub async fn enroll(
    db: &DatabaseConnection,
    clock: &aster_forge_db::clock::Clock,
    input: NodeEnrollmentInput,
) -> Result<NodeEnrollmentResult> {
    let master_url = normalize_remote_base_url(&input.master_url)?;
    let bootstrap = redeem_enrollment(&master_url, &input.token).await?;

    let (binding, action) = transaction::with_transaction(db, async |txn| {
        let (binding, action) = master_binding::upsert_from_enrollment(
            txn,
            master_binding::UpsertMasterBindingInput {
                name: bootstrap.remote_node_name.clone(),
                master_url: bootstrap.master_url.clone(),
                access_key: bootstrap.access_key.clone(),
                secret_key: bootstrap.secret_key.clone(),
                is_enabled: bootstrap.is_enabled,
            },
            clock.now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
        )
        .await?;
        let binding = if binding.resolved_transport == bootstrap.resolved_transport
            && binding.desired_revision == bootstrap.desired_revision
        {
            binding
        } else {
            let mut active: master_binding_entity::ActiveModel = binding.into();
            active.resolved_transport = Set(bootstrap.resolved_transport);
            active.desired_revision = Set(bootstrap.desired_revision);
            active.applied_revision = Set(0);
            master_binding_repo::update(txn, active).await?
        };
        Ok::<_, AsterError>((binding, action))
    })
    .await?;

    ack_enrollment(&master_url, &bootstrap.ack_token).await?;

    Ok(NodeEnrollmentResult { action, binding })
}

/// Unattended startup bootstrap: when both enrollment envs are set, enrolls
/// against the master. Terminal enrollment errors (completed, expired,
/// redeemed, or replaced token) are downgraded to [`NodeEnrollmentBootstrapOutcome::AlreadyConfigured`]
/// when a binding for the same master URL already exists, so restarts do not
/// fail on an already-consumed token; all other errors propagate.
pub async fn bootstrap_from_env_if_configured<F>(
    db: &DatabaseConnection,
    clock: &aster_forge_db::clock::Clock,
    get_env: &F,
) -> Result<NodeEnrollmentBootstrapOutcome>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(input) = read_bootstrap_input(get_env)? else {
        return Ok(NodeEnrollmentBootstrapOutcome::NotConfigured);
    };
    let normalized_master_url = normalize_remote_base_url(&input.master_url)?;

    match enroll(db, clock, input).await {
        Ok(result) => {
            tracing::info!(
                master_url = result.binding.master_url,
                binding_id = result.binding.id,
                "bootstrapped follower enrollment from environment"
            );
            Ok(NodeEnrollmentBootstrapOutcome::Enrolled {
                action: result.action,
            })
        }
        Err(error)
            if should_treat_bootstrap_error_as_already_configured(&error)
                && has_binding_for_master_url(db, &normalized_master_url).await? =>
        {
            tracing::info!(
                master_url = normalized_master_url,
                error = %error,
                "follower enrollment bootstrap env already matches an existing binding; skipping"
            );
            Ok(NodeEnrollmentBootstrapOutcome::AlreadyConfigured)
        }
        Err(error) => Err(error),
    }
}

fn read_bootstrap_input<F>(get_env: &F) -> Result<Option<NodeEnrollmentInput>>
where
    F: Fn(&str) -> Option<String>,
{
    let master_url = env_string(get_env, BOOTSTRAP_REMOTE_MASTER_URL_ENV);
    let token = env_string(get_env, BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV);

    if master_url.is_none() && token.is_none() {
        return Ok(None);
    }

    let (Some(master_url), Some(token)) = (master_url, token) else {
        return Err(AsterError::validation_error(format!(
            "{} and {} must both be set to bootstrap follower enrollment",
            BOOTSTRAP_REMOTE_MASTER_URL_ENV, BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV
        )));
    };

    Ok(Some(NodeEnrollmentInput { master_url, token }))
}

fn env_string<F>(get_env: &F, name: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    get_env(name).and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn should_treat_bootstrap_error_as_already_configured(error: &AsterError) -> bool {
    matches!(
        error.message(),
        enrollment::ENROLLMENT_TOKEN_COMPLETED_MESSAGE
            | enrollment::ENROLLMENT_TOKEN_EXPIRED_MESSAGE
            | enrollment::ENROLLMENT_TOKEN_REDEEMED_MESSAGE
            | enrollment::ENROLLMENT_TOKEN_REPLACED_MESSAGE
    )
}

async fn has_binding_for_master_url(db: &DatabaseConnection, master_url: &str) -> Result<bool> {
    Ok(master_binding_repo::find_all(db)
        .await?
        .into_iter()
        .any(|binding| binding.master_url == master_url))
}

async fn redeem_enrollment(
    master_url: &str,
    token: &str,
) -> Result<enrollment::RemoteEnrollmentBootstrap> {
    let url = format!("{master_url}/api/v1/public/remote-enrollment/redeem");
    let response = node_enrollment_http_client()?
        .post(url)
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .map_err(|error| {
            AsterError::config_error(format!(
                "failed to reach master enrollment endpoint: {error}"
            ))
        })?;

    parse_api_response(response, "master enrollment request").await
}

async fn ack_enrollment(master_url: &str, ack_token: &str) -> Result<()> {
    let url = format!("{master_url}/api/v1/public/remote-enrollment/ack");
    let response = node_enrollment_http_client()?
        .post(url)
        .json(&serde_json::json!({ "ack_token": ack_token }))
        .send()
        .await
        .map_err(|error| {
            AsterError::config_error(format!(
                "failed to reach master enrollment ack endpoint: {error}"
            ))
        })?;

    parse_empty_api_response(response, "master enrollment ack request").await
}

fn node_enrollment_http_client() -> Result<aster_forge_http::HttpClient> {
    aster_drive_outbound::ClientConfig::new(aster_drive_outbound::Profile::InternalControl)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| {
            AsterError::internal_error(format!(
                "failed to build node enrollment HTTP client: {error}"
            ))
        })
}

async fn parse_api_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    action: &str,
) -> Result<T> {
    let status = response.status();
    let body = response.bytes().await.map_err(|error| {
        AsterError::config_error(format!("failed to read {action} response body: {error}"))
    })?;
    let envelope: ApiEnvelope<T> = serde_json::from_slice(&body).map_err(|error| {
        AsterError::config_error(format!("failed to parse {action} response: {error}"))
    })?;

    if !status.is_success() || *envelope.code() != ApiErrorCode::Success {
        let message = if envelope.message().trim().is_empty() {
            format!("{action} failed with HTTP {status}")
        } else {
            envelope.message().to_string()
        };
        return Err(AsterError::validation_error(message));
    }

    envelope
        .into_data()
        .ok_or_else(|| AsterError::config_error(format!("{action} response is missing data")))
}

async fn parse_empty_api_response(response: reqwest::Response, action: &str) -> Result<()> {
    let status = response.status();
    let body = response.bytes().await.map_err(|error| {
        AsterError::config_error(format!("failed to read {action} response body: {error}"))
    })?;
    let envelope: ApiEnvelope<serde_json::Value> =
        serde_json::from_slice(&body).map_err(|error| {
            AsterError::config_error(format!("failed to parse {action} response: {error}"))
        })?;

    if !status.is_success() || *envelope.code() != ApiErrorCode::Success {
        let message = if envelope.message().trim().is_empty() {
            format!("{action} failed with HTTP {status}")
        } else {
            envelope.message().to_string()
        };
        return Err(AsterError::validation_error(message));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::node_mode::NodeRuntimeMode;
    use actix_web::{App, HttpResponse, HttpServer, web};
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct TestHttpServer {
        base_url: String,
        handle: actix_web::dev::ServerHandle,
        task: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl TestHttpServer {
        async fn stop(self) {
            self.handle.stop(true).await;
            let _ = self.task.await;
        }
    }

    async fn build_follower_test_db() -> DatabaseConnection {
        let db_path = std::env::temp_dir().join(format!(
            "asterdrive-node-enrollment-service-{}.db",
            uuid::Uuid::new_v4()
        ));
        let database_url = format!("sqlite://{}?mode=rwc", db_path.display());
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: database_url.into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("node enrollment test db should connect")
        .writer()
        .clone();
        crate::runtime::startup::initialize_database_state(
            &db,
            &crate::config::Config {
                server: crate::config::ServerConfig {
                    start_mode: NodeRuntimeMode::Follower,
                    ..Default::default()
                },
                ..Default::default()
            },
            NodeRuntimeMode::Follower,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("node enrollment test db should initialize");
        db
    }

    async fn spawn_enrollment_server(
        redeem_status: actix_web::http::StatusCode,
        redeem_body: serde_json::Value,
        ack_count: Arc<AtomicUsize>,
    ) -> TestHttpServer {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .expect("node enrollment test server should bind");
        let addr = listener
            .local_addr()
            .expect("node enrollment test server should expose addr");
        let ack_count_for_server = ack_count.clone();
        let server = HttpServer::new(move || {
            let redeem_status = redeem_status;
            let redeem_body = redeem_body.clone();
            let ack_count = ack_count_for_server.clone();
            App::new()
                .route(
                    "/api/v1/public/remote-enrollment/redeem",
                    web::post().to(move || {
                        let redeem_body = redeem_body.clone();
                        async move { HttpResponse::build(redeem_status).json(redeem_body) }
                    }),
                )
                .route(
                    "/api/v1/public/remote-enrollment/ack",
                    web::post().to(move || {
                        let ack_count = ack_count.clone();
                        async move {
                            ack_count.fetch_add(1, Ordering::Relaxed);
                            HttpResponse::Ok().json(serde_json::json!({
                                "code": "success",
                                "msg": "",
                                "data": null
                            }))
                        }
                    }),
                )
        })
        .listen(listener)
        .expect("node enrollment test server should listen")
        .run();
        let handle = server.handle();
        let task = tokio::spawn(server);

        TestHttpServer {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            handle,
            task,
        }
    }

    #[test]
    fn read_bootstrap_input_requires_master_url_and_token_together() {
        let error = read_bootstrap_input(&|name| match name {
            BOOTSTRAP_REMOTE_MASTER_URL_ENV => Some("http://localhost:3000".to_string()),
            _ => None,
        })
        .expect_err("partial bootstrap env should be rejected");

        assert!(error.message().contains(BOOTSTRAP_REMOTE_MASTER_URL_ENV));
        assert!(
            error
                .message()
                .contains(BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV)
        );
    }

    #[test]
    fn prepare_follower_bootstrap_config_uses_follower_seed_defaults() {
        let root =
            std::env::temp_dir().join(format!("aster-follower-bootstrap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let config_file = root.join("config.toml");
        let location = crate::config::ConfigLocation::resolve(Some(&config_file), None).unwrap();
        let path = prepare_follower_bootstrap_config(&location, &|name| match name {
            BOOTSTRAP_REMOTE_MASTER_URL_ENV => Some("http://localhost:3000".to_string()),
            BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV => Some("enr_test".to_string()),
            _ => None,
        })
        .expect("bootstrap config preparation should succeed")
        .expect("bootstrap config should be prepared");

        assert_eq!(path, config_file);
        let config = std::fs::read_to_string(&path).unwrap();
        assert!(config.contains("start_mode = \"follower\""));
        assert!(config.contains("host = \"0.0.0.0\""));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_follower_bootstrap_config_is_noop_without_env() {
        let root = std::env::temp_dir().join(format!(
            "aster-follower-bootstrap-empty-{}",
            uuid::Uuid::new_v4()
        ));
        let config_file = root.join("config.toml");
        let location = crate::config::ConfigLocation::resolve(Some(&config_file), None).unwrap();
        let path = prepare_follower_bootstrap_config(&location, &|_| None)
            .expect("empty bootstrap env should be ignored");

        assert!(path.is_none());
        assert!(!config_file.exists());
    }

    #[test]
    fn bootstrap_terminal_error_classification_covers_all_enrollment_end_states() {
        for message in [
            enrollment::ENROLLMENT_TOKEN_COMPLETED_MESSAGE,
            enrollment::ENROLLMENT_TOKEN_EXPIRED_MESSAGE,
            enrollment::ENROLLMENT_TOKEN_REDEEMED_MESSAGE,
            enrollment::ENROLLMENT_TOKEN_REPLACED_MESSAGE,
        ] {
            assert!(should_treat_bootstrap_error_as_already_configured(
                &AsterError::validation_error(message)
            ));
        }

        assert!(!should_treat_bootstrap_error_as_already_configured(
            &AsterError::validation_error("temporary enrollment failure")
        ));
    }

    #[tokio::test]
    async fn bootstrap_from_env_enrolls_and_acks() {
        let db = build_follower_test_db().await;
        let ack_count = Arc::new(AtomicUsize::new(0));
        let server = spawn_enrollment_server(
            actix_web::http::StatusCode::OK,
            serde_json::json!({
                "code": "success",
                "msg": "",
                "data": {
                    "remote_node_id": 7,
                    "remote_node_name": "docker-follower",
                    "master_url": "http://127.0.0.1:3000",
                    "access_key": "ak_test",
                    "secret_key": "sk_test",
                    "is_enabled": true,
                    "resolved_transport": "direct",
                    "desired_revision": 4,
                    "ack_token": "enr_ack_mock"
                }
            }),
            ack_count.clone(),
        )
        .await;

        let outcome = bootstrap_from_env_if_configured(
            &db,
            &aster_forge_db::clock::Clock::new(std::sync::Arc::new(SystemClock)),
            &|name| match name {
                BOOTSTRAP_REMOTE_MASTER_URL_ENV => Some(server.base_url.clone()),
                BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV => Some("enr_test".to_string()),
                _ => None,
            },
        )
        .await
        .expect("bootstrap env enrollment should succeed");

        let NodeEnrollmentBootstrapOutcome::Enrolled { action } = outcome else {
            panic!("bootstrap should enroll a new binding");
        };
        assert_eq!(action, "created");
        assert_eq!(ack_count.load(Ordering::Relaxed), 1);

        let stored = master_binding_repo::find_all(&db)
            .await
            .expect("stored bindings should load");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].name, "docker-follower");
        assert_eq!(stored[0].access_key, "ak_test");
        assert!(stored[0].storage_namespace.starts_with("mb_"));
        assert_eq!(
            stored[0].resolved_transport,
            aster_drive_model::types::ResolvedRemoteTransport::Direct
        );
        assert_eq!(stored[0].desired_revision, 4);

        server.stop().await;
    }

    #[tokio::test]
    async fn bootstrap_from_env_skips_completed_token_when_binding_already_exists() {
        let db = build_follower_test_db().await;
        let ack_count = Arc::new(AtomicUsize::new(0));
        let server = spawn_enrollment_server(
            actix_web::http::StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "auth.token_expired",
                "msg": enrollment::ENROLLMENT_TOKEN_COMPLETED_MESSAGE,
            }),
            ack_count.clone(),
        )
        .await;
        master_binding_entity::ActiveModel {
            name: Set("docker-follower".to_string()),
            master_url: Set(server.base_url.clone()),
            access_key: Set("ak_existing".to_string()),
            secret_key: Set("sk_existing".to_string()),
            storage_namespace: Set("mb_existing".to_string()),
            is_enabled: Set(true),
            created_at: Set(SystemClock.now()),
            updated_at: Set(SystemClock.now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("existing binding should insert");

        let outcome = bootstrap_from_env_if_configured(
            &db,
            &aster_forge_db::clock::Clock::new(std::sync::Arc::new(SystemClock)),
            &|name| match name {
                BOOTSTRAP_REMOTE_MASTER_URL_ENV => Some(server.base_url.clone()),
                BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV => Some("enr_completed".to_string()),
                _ => None,
            },
        )
        .await
        .expect("completed token with existing binding should be treated as already configured");

        assert!(matches!(
            outcome,
            NodeEnrollmentBootstrapOutcome::AlreadyConfigured
        ));
        assert_eq!(ack_count.load(Ordering::Relaxed), 0);

        server.stop().await;
    }
}
