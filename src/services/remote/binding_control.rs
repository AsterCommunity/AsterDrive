//! Follower-side reconciliation of binding state owned by the primary.

#![cfg_attr(
    test,
    expect(
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
use futures::StreamExt;
use reqwest::Method;
use sea_orm::Set;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::master_binding_repo;
use crate::errors::Result;
use crate::runtime::FollowerRuntimeState;
use crate::storage::remote_protocol::{
    ApiEnvelope, REMOTE_CONTROL_PLANE_BODY_LIMIT, REMOTE_NODE_BINDING_STATE_PATH,
    RemoteBindingDesiredState, read_reqwest_response_body_limited, send_signed_master_request,
};
use aster_drive_model::entities::master_binding;
use aster_drive_storage::StorageErrorKind;

/// Pull every primary-owned desired state and refresh the follower's runtime
/// binding projection. Returns `true` only when the persisted bindings are
/// available through the runtime registry and can be acknowledged after the
/// worker topology has also been reconciled.
pub async fn reconcile_all<S: FollowerRuntimeState>(
    state: &S,
    client: &aster_forge_http::HttpClient,
) -> bool {
    let bindings = match master_binding_repo::find_all(state.writer_db()).await {
        Ok(bindings) => bindings,
        Err(error) => {
            tracing::warn!("failed to load master bindings for control reconciliation: {error}");
            return false;
        }
    };
    state
        .binding_health()
        .retain_bindings(&bindings.iter().map(|binding| binding.id).collect());
    let mut all_reconciled = true;
    let mut pulls = futures::stream::iter(bindings.into_iter().map(|binding| async move {
        let result = tokio::time::timeout(
            crate::config::node_mode::FOLLOWER_BINDING_CONTROL_TIMEOUT,
            pull_desired_state(client, &binding),
        )
        .await
        .unwrap_or_else(|_| {
            Err(crate::errors::storage_driver_error(
                StorageErrorKind::Transient,
                "master control-plane pull timed out",
            ))
        });
        (binding, result)
    }))
    .buffer_unordered(crate::config::node_mode::FOLLOWER_BINDING_CONTROL_CONCURRENCY);
    while let Some((binding, result)) = pulls.next().await {
        match result {
            Ok(Some(desired)) => {
                state.binding_health().record_success(binding.id);
                if let Err(error) = apply_desired_state(state, binding, desired).await {
                    all_reconciled = false;
                    tracing::warn!("failed to persist remote binding desired state: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => {
                all_reconciled = false;
                tracing::warn!(
                    binding_id = binding.id,
                    master_url = %binding.master_url,
                    "failed to pull remote binding desired state: {error}"
                );
            }
        }
    }
    if let Err(error) = state
        .driver_registry()
        .reload_master_bindings(state.writer_db())
        .await
    {
        tracing::warn!("failed to reload master bindings after control reconciliation: {error}");
        return false;
    }
    all_reconciled
}

/// Marks each stored master binding as having applied its desired revision.
/// Called by the tunnel worker after a reconciliation round reports the
/// binding registry and worker topology both ready; failure to mark one
/// binding is logged and retried on the next reconcile pass.
pub async fn mark_all_applied<S: FollowerRuntimeState>(state: &S) {
    let bindings = match master_binding_repo::find_all(state.writer_db()).await {
        Ok(bindings) => bindings,
        Err(error) => {
            tracing::warn!("failed to load master bindings for revision apply: {error}");
            return;
        }
    };
    for binding in bindings {
        if binding.applied_revision >= binding.desired_revision {
            continue;
        }
        if let Err(error) = master_binding_repo::mark_applied_revision(
            state.writer_db(),
            binding.id,
            binding.desired_revision,
        )
        .await
        {
            tracing::warn!(
                binding_id = binding.id,
                desired_revision = binding.desired_revision,
                "failed to mark remote binding revision applied: {error}"
            );
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn apply_desired_state<S: FollowerRuntimeState>(
    state: &S,
    binding: master_binding::Model,
    desired: RemoteBindingDesiredState,
) -> Result<()> {
    let state_changed = binding.name != desired.name
        || binding.is_enabled != desired.is_enabled
        || binding.resolved_transport != desired.resolved_transport
        || binding.desired_revision != desired.desired_revision;
    if !state_changed {
        return Ok(());
    }
    let mut active: master_binding::ActiveModel = binding.into();
    active.name = Set(desired.name);
    active.is_enabled = Set(desired.is_enabled);
    active.resolved_transport = Set(desired.resolved_transport);
    active.desired_revision = Set(desired.desired_revision);
    active.applied_revision = Set(0);
    active.updated_at = Set(chrono::Utc::now());
    master_binding_repo::update(state.writer_db(), active).await?;
    Ok(())
}

async fn pull_desired_state(
    client: &aster_forge_http::HttpClient,
    binding: &master_binding::Model,
) -> Result<Option<RemoteBindingDesiredState>> {
    let url = format!(
        "{}{REMOTE_NODE_BINDING_STATE_PATH}?applied_revision={}",
        binding.master_url, binding.applied_revision
    );
    let response = send_signed_master_request(client, binding, Method::GET, &url, None).await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let status = response.status();
    let body = read_reqwest_response_body_limited(
        response,
        "pull remote binding desired state",
        REMOTE_CONTROL_PLANE_BODY_LIMIT,
    )
    .await?;
    if !status.is_success() {
        return Err(crate::errors::storage_driver_error(
            StorageErrorKind::Transient,
            format!("pull remote binding desired state failed with HTTP {status}"),
        ));
    }
    let envelope: ApiEnvelope<RemoteBindingDesiredState> =
        serde_json::from_slice(&body).map_err(|error| {
            crate::errors::storage_driver_error(
                StorageErrorKind::Misconfigured,
                format!("failed to parse remote binding desired state: {error}"),
            )
        })?;
    if *envelope.code() != ApiErrorCode::Success {
        return Err(crate::errors::storage_driver_error(
            StorageErrorKind::Transient,
            if envelope.message().trim().is_empty() {
                format!("pull remote binding desired state failed with HTTP {status}")
            } else {
                envelope.message().to_string()
            },
        ));
    }
    envelope.into_data().map(Some).ok_or_else(|| {
        crate::errors::storage_driver_error(
            StorageErrorKind::Misconfigured,
            "remote binding desired state response missing data",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::pull_desired_state;
    use actix_web::{App, HttpResponse, HttpServer, web};
    use aster_drive_model::entities::master_binding;
    use aster_drive_model::types::ResolvedRemoteTransport;
    use aster_drive_storage::StorageErrorKind;

    #[tokio::test]
    async fn reconciliation_health_requires_valid_responses_and_recovers_after_failure() {
        use crate::runtime::FollowerRuntimeState;
        use std::sync::{
            Arc,
            atomic::{AtomicU8, Ordering},
        };
        use std::time::Duration;

        let mode = Arc::new(AtomicU8::new(0));
        let server_mode = mode.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = HttpServer::new(move || {
            let mode = server_mode.clone();
            App::new().route(
                "/api/v1/internal/remote-node-control/binding-state",
                web::get().to(move || {
                    let mode = mode.clone();
                    async move {
                        match mode.load(Ordering::SeqCst) {
                            1 => HttpResponse::NotFound().finish(),
                            2 => HttpResponse::Unauthorized().finish(),
                            3 => HttpResponse::BadGateway().body("upstream unavailable"),
                            4 => HttpResponse::Ok().body("invalid JSON"),
                            5 => HttpResponse::Ok().json(crate::api::response::empty_success()),
                            6 => HttpResponse::Ok().json(crate::api::response::failure(
                                crate::api::api_error_code::ApiErrorCode::Forbidden,
                                "denied",
                            )),
                            7 => futures::future::pending::<HttpResponse>().await,
                            _ => HttpResponse::Ok().json(crate::api::response::success(
                                crate::storage::remote_protocol::RemoteBindingDesiredState {
                                    name: "master".to_owned(),
                                    is_enabled: true,
                                    resolved_transport: ResolvedRemoteTransport::Direct,
                                    desired_revision: 1,
                                },
                            )),
                        }
                    }
                }),
            )
        })
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        let task = tokio::spawn(server);
        let primary = crate::runtime::tasks::test_support::setup_primary_state().await;
        let state = primary.follower_view();
        let (binding, _) = crate::services::remote::master_binding::upsert_from_enrollment(
            state.writer_db(),
            crate::services::remote::master_binding::UpsertMasterBindingInput {
                name: "master".to_owned(),
                master_url: format!("http://{address}"),
                access_key: "health-access".to_owned(),
                secret_key: "health-secret".to_owned(),
                is_enabled: true,
            },
        )
        .await
        .unwrap();
        let client =
            aster_drive_outbound::ClientConfig::new(aster_drive_outbound::Profile::InternalControl)
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
        let max_age = Duration::from_secs(90);

        for failure in 1..=7 {
            state.binding_health().retain_bindings(&Default::default());
            mode.store(failure, Ordering::SeqCst);
            super::reconcile_all(&state, &client).await;
            assert!(
                !state.binding_health().is_fresh(binding.id, max_age),
                "failure mode {failure} refreshed readiness"
            );
        }
        mode.store(0, Ordering::SeqCst);
        assert!(super::reconcile_all(&state, &client).await);
        assert!(state.binding_health().is_fresh(binding.id, max_age));
        assert_eq!(
            crate::services::ops::health::check_follower_ready(&state)
                .await
                .unwrap(),
            "ready"
        );
        mode.store(3, Ordering::SeqCst);
        assert!(!super::reconcile_all(&state, &client).await);
        assert!(
            state.binding_health().is_fresh(binding.id, max_age),
            "a transient failure must not discard recent successful communication"
        );
        state.binding_health().retain_bindings(&Default::default());
        assert!(
            crate::services::ops::health::check_follower_ready(&state)
                .await
                .is_err()
        );
        mode.store(0, Ordering::SeqCst);
        assert!(super::reconcile_all(&state, &client).await);
        assert_eq!(
            crate::services::ops::health::check_follower_ready(&state)
                .await
                .unwrap(),
            "ready"
        );
        handle.stop(false).await;
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn non_success_html_response_remains_transient_http_failure() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .expect("binding control test listener should bind");
        let address = listener
            .local_addr()
            .expect("binding control test listener should expose address");
        let server = HttpServer::new(|| {
            App::new().route(
                "/api/v1/internal/remote-node-control/binding-state",
                web::get().to(|| async {
                    HttpResponse::BadGateway()
                        .content_type("text/html")
                        .body("<html>bad gateway</html>")
                }),
            )
        })
        .listen(listener)
        .expect("binding control test server should listen")
        .run();
        let handle = server.handle();
        let task = tokio::spawn(server);
        let now = chrono::Utc::now();
        let binding = master_binding::Model {
            id: 1,
            name: "binding".to_string(),
            master_url: format!("http://127.0.0.1:{}", address.port()),
            access_key: "access-key".to_string(),
            secret_key: "secret-key".to_string(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::ReverseTunnel,
            desired_revision: 1,
            applied_revision: 0,
            storage_namespace: "namespace".to_string(),
            created_at: now,
            updated_at: now,
        };

        let error = pull_desired_state(
            &aster_forge_http::HttpClient::builder()
                .build()
                .expect("test HTTP client"),
            &binding,
        )
        .await
        .expect_err("non-success binding control response should fail");

        assert_eq!(
            error.storage_error_kind(),
            Some(StorageErrorKind::Transient)
        );
        assert!(error.message().contains("HTTP 502 Bad Gateway"));
        assert!(!error.message().contains("failed to parse"));

        handle.stop(true).await;
        let _ = task.await;
    }
}
