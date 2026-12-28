pub(crate) mod audit;

use sea_orm::ActiveValue::Set;
use serde::{Deserialize, Serialize};
use std::fmt;

use crate::db::repository::{policy_repo, storage_policy_authorization_flow_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{SharedRuntimeState, StorageConnectorRuntimeState};
use crate::services::commit_effects::{CommitEffects, StorageTopologyReload};
use crate::services::ops::audit::{AuditContext, AuditRequestInfo};
use crate::storage::StorageConnectorCredentialInfo;
use aster_drive_model::entities::storage_policy_authorization_flow;
use aster_drive_model::types::StorageAuthorizationFlowStatus;

use audit::{
    OAUTH_AUDIT_EVENT_AUTHORIZATION_COMPLETED, OAUTH_AUDIT_EVENT_AUTHORIZATION_FAILED,
    OAUTH_AUDIT_EVENT_AUTHORIZATION_STARTED, OAUTH_AUDIT_RESULT_FAILED, OAUTH_AUDIT_RESULT_SUCCESS,
    StorageCredentialOauthAuditDetails, log_storage_credential_oauth_audit,
};

/// Consent hand-off returned when an OAuth authorization flow starts.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct StorageAuthorizationStartResponse {
    /// Provider-hosted consent URL the administrator must open.
    pub authorization_url: String,
    /// Seconds the persisted flow stays consumable before it expires.
    pub expires_in: u64,
}

/// Query parameters a storage provider sends to the authorization callback.
#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(utoipa::IntoParams, utoipa::ToSchema)
)]
pub struct StorageAuthorizationCallbackQuery {
    /// Authorization code issued by the provider; required for a successful flow.
    pub code: Option<String>,
    /// One-time flow state used to look up and consume the pending flow row.
    pub state: Option<String>,
    /// Provider error code set when consent was denied or the request failed.
    pub error: Option<String>,
    /// Human-readable provider detail accompanying `error`.
    pub error_description: Option<String>,
}

/// Result of a completed storage credential authorization callback.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct StorageAuthorizationCallbackOutcome {
    /// Sanitized credential info persisted for the policy.
    pub credential: StorageConnectorCredentialInfo,
}

/// Callback failure carrying the audit reason the authorization flow failed for.
#[derive(Debug)]
pub(crate) struct StorageAuthorizationCallbackError {
    reason: crate::storage::connectors::StorageAuthorizationFailureReason,
    source: AsterError,
}

impl StorageAuthorizationCallbackError {
    fn new(
        reason: crate::storage::connectors::StorageAuthorizationFailureReason,
        source: AsterError,
    ) -> Self {
        Self { reason, source }
    }

    pub(crate) const fn reason(
        &self,
    ) -> crate::storage::connectors::StorageAuthorizationFailureReason {
        self.reason
    }
}

impl fmt::Display for StorageAuthorizationCallbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.reason.as_str(), self.source)
    }
}

impl std::error::Error for StorageAuthorizationCallbackError {}

impl From<aster_forge_utils::time::TimestampProblem> for StorageAuthorizationCallbackError {
    fn from(problem: aster_forge_utils::time::TimestampProblem) -> Self {
        storage_authorization_callback_server_error(AsterError::from(problem))
    }
}

/// Starts an OAuth authorization flow for a policy's storage credential.
///
/// Asks the connector for a consent URL and PKCE material, cancels any pending
/// flow for the policy, and persists the new flow so exactly one callback with
/// the matching state can consume it. Audits a successful start.
pub async fn start_authorization(
    state: &(impl SharedRuntimeState + Sync),
    req: &actix_web::HttpRequest,
    policy_id: i64,
    created_by_user_id: i64,
) -> Result<StorageAuthorizationStartResponse> {
    let policy = policy_repo::find_by_id(state.writer_db(), policy_id).await?;
    let registry = state.driver_registry().connectors();
    let expected_provider =
        crate::storage::connectors::ensure_storage_authorization_supported(registry, &policy)?;
    let connector = registry.require_policy(&policy)?;
    let redirect_uri = callback_redirect_uri(state, req)?;
    let context = crate::storage::connectors::shared_connector_context(state);
    let start = connector
        .start_authorization(&context, &policy, &redirect_uri)
        .await?;
    if start.provider != expected_provider || start.audit.provider != start.provider {
        return Err(AsterError::internal_error(format!(
            "storage connector '{}' returned inconsistent authorization provider metadata",
            policy.connector_id
        )));
    }

    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    let ttl =
        aster_forge_utils::numbers::u64_to_i64(start.expires_in, "storage authorization flow ttl")?;
    let state_hash = super::crypto::token_hash(&start.state);
    storage_policy_authorization_flow_repo::cancel_pending_for_policy(
        state.writer_db(),
        policy_id,
        now,
    )
    .await?;
    storage_policy_authorization_flow_repo::create(
        state.writer_db(),
        storage_policy_authorization_flow::ActiveModel {
            provider: Set(start.provider),
            policy_id: Set(Some(policy_id)),
            created_by_user_id: Set(created_by_user_id),
            state_hash: Set(state_hash),
            pkce_verifier: Set(start.pkce_verifier),
            redirect_uri: Set(redirect_uri),
            scopes: Set(serialize_scopes(&start.scopes)?),
            context: Set(start.context),
            status: Set(StorageAuthorizationFlowStatus::Pending),
            created_at: Set(now),
            expires_at: Set(now
                .checked_add_signed(chrono::Duration::seconds(ttl))
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)),
            consumed_at: Set(None),
            ..Default::default()
        },
    )
    .await?;
    log_storage_credential_oauth_audit(
        state,
        &AuditRequestInfo::from_request(req).to_context(created_by_user_id),
        StorageCredentialOauthAuditDetails {
            event: OAUTH_AUDIT_EVENT_AUTHORIZATION_STARTED,
            result: OAUTH_AUDIT_RESULT_SUCCESS,
            policy_id: Some(policy_id),
            connector_id: Some(&policy.connector_id),
            provider: Some(start.provider),
            fields: Some(&start.audit.fields),
            ..Default::default()
        },
    )
    .await;

    Ok(StorageAuthorizationStartResponse {
        authorization_url: start.authorization_url,
        expires_in: start.expires_in,
    })
}

/// Consumes the provider callback and persists the authorized credential.
///
/// Validates the provider error/code/state parameters, atomically consumes the
/// pending flow by state hash, then exchanges the code with the connector
/// outside the transaction so a failed exchange still leaves the flow spent.
/// On success the credential is encrypted, reloaded into the driver registry,
/// a storage topology reload is published, and the flow is audited.
pub(crate) async fn finish_authorization_callback(
    state: &(impl SharedRuntimeState + Sync),
    query: &StorageAuthorizationCallbackQuery,
) -> std::result::Result<StorageAuthorizationCallbackOutcome, StorageAuthorizationCallbackError> {
    use crate::storage::connectors::StorageAuthorizationFailureReason;

    if let Some(error) = query.error.as_deref() {
        let description = query
            .error_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(error);
        log_storage_credential_oauth_audit(
            state,
            &AuditContext::system(),
            StorageCredentialOauthAuditDetails {
                event: OAUTH_AUDIT_EVENT_AUTHORIZATION_FAILED,
                result: OAUTH_AUDIT_RESULT_FAILED,
                reason: Some(StorageAuthorizationFailureReason::ProviderError.as_str()),
                ..Default::default()
            },
        )
        .await;
        return Err(StorageAuthorizationCallbackError::new(
            StorageAuthorizationFailureReason::ProviderError,
            AsterError::auth_invalid_credentials(format!(
                "storage credential provider returned error: {description}"
            )),
        ));
    }
    let code = query.code.as_deref().ok_or_else(|| {
        StorageAuthorizationCallbackError::new(
            StorageAuthorizationFailureReason::InvalidRequest,
            AsterError::auth_invalid_credentials("storage credential callback missing code"),
        )
    })?;
    let state_value = query.state.as_deref().ok_or_else(|| {
        StorageAuthorizationCallbackError::new(
            StorageAuthorizationFailureReason::InvalidRequest,
            AsterError::auth_invalid_credentials("storage credential callback missing state"),
        )
    })?;

    let txn = aster_forge_db::transaction::begin_write(state.writer_db())
        .await
        .map_err(|error| storage_authorization_callback_server_error(error.into()))?;
    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    let flow = storage_policy_authorization_flow_repo::consume_by_state_hash(
        &txn,
        &super::crypto::token_hash(state_value),
        now,
    )
    .await
    .map_err(storage_authorization_callback_server_error)?
    .ok_or_else(|| {
        StorageAuthorizationCallbackError::new(
            StorageAuthorizationFailureReason::InvalidState,
            AsterError::auth_invalid_credentials("storage credential state is invalid or expired"),
        )
    })?;
    let policy_id = flow.policy_id.ok_or_else(|| {
        storage_authorization_callback_server_error(AsterError::database_operation(
            "storage authorization flow missing policy_id",
        ))
    })?;
    let policy = policy_repo::find_by_id(&txn, policy_id)
        .await
        .map_err(storage_authorization_callback_server_error)?;
    let registry = state.driver_registry().connectors();
    let expected_provider =
        crate::storage::connectors::ensure_storage_authorization_supported(registry, &policy)
            .map_err(|error| {
                StorageAuthorizationCallbackError::new(
                    StorageAuthorizationFailureReason::UnsupportedProvider,
                    error,
                )
            })?;
    if expected_provider != flow.provider {
        return Err(StorageAuthorizationCallbackError::new(
            StorageAuthorizationFailureReason::UnsupportedProvider,
            AsterError::unsupported_driver(format!(
                "storage authorization flow provider '{}' does not match connector '{}'",
                flow.provider.as_str(),
                policy.connector_id
            )),
        ));
    }
    aster_forge_db::transaction::commit(txn)
        .await
        .map_err(|error| storage_authorization_callback_server_error(error.into()))?;

    // Provider network calls stay outside the transaction. The consumed flow
    // remains one-time even when token exchange or remote discovery fails.
    let connector = registry
        .require_policy(&policy)
        .map_err(storage_authorization_callback_server_error)?;
    let connector_context = crate::storage::connectors::shared_connector_context(state);
    let callback = connector
        .finish_authorization(
            &connector_context,
            &policy,
            &flow,
            code,
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
        )
        .await
        .map_err(|error| {
            StorageAuthorizationCallbackError::new(error.reason(), error.into_source())
        });
    let callback = match callback {
        Ok(callback) => callback,
        Err(error) => {
            log_storage_credential_oauth_audit(
                state,
                &AuditContext {
                    user_id: flow.created_by_user_id,
                    ip_address: None,
                    user_agent: None,
                },
                StorageCredentialOauthAuditDetails {
                    event: OAUTH_AUDIT_EVENT_AUTHORIZATION_FAILED,
                    result: OAUTH_AUDIT_RESULT_FAILED,
                    policy_id: Some(policy_id),
                    connector_id: Some(&policy.connector_id),
                    provider: Some(flow.provider),
                    reason: Some(error.reason().as_str()),
                    ..Default::default()
                },
            )
            .await;
            return Err(error);
        }
    };
    if callback.audit.provider != flow.provider {
        return Err(storage_authorization_callback_server_error(
            AsterError::internal_error(format!(
                "storage connector '{}' returned inconsistent callback provider metadata",
                policy.connector_id
            )),
        ));
    }

    let descriptor = connector.descriptor();
    let credential = aster_forge_db::transaction::with_transaction_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let credential = crate::storage::connectors::persist_authorization_callback(
                txn,
                state
                    .config()
                    .auth
                    .envelope_sealer(crate::config::MasterKeySetting::StorageCredential),
                &policy,
                &descriptor,
                callback.credential_payload,
                callback.expected_credential_revision,
            )
            .await?;
            effects.reload_storage_topology(
                StorageTopologyReload::notify("authorize", "storage_policy_credential", policy_id)
                    .reload_credentials(true),
            );
            Ok::<_, AsterError>(credential)
        },
    )
    .await
    .map_err(storage_authorization_callback_server_error)?;
    log_storage_credential_oauth_audit(
        state,
        &AuditContext {
            user_id: flow.created_by_user_id,
            ip_address: None,
            user_agent: None,
        },
        StorageCredentialOauthAuditDetails {
            event: OAUTH_AUDIT_EVENT_AUTHORIZATION_COMPLETED,
            result: OAUTH_AUDIT_RESULT_SUCCESS,
            policy_id: Some(policy_id),
            connector_id: Some(&policy.connector_id),
            provider: Some(flow.provider),
            fields: Some(&callback.audit.fields),
            ..Default::default()
        },
    )
    .await;
    let credential_info = crate::storage::connectors::credential_info(
        registry,
        state.config().as_ref(),
        &policy,
        &credential,
    )
    .map_err(storage_authorization_callback_server_error)?
    .ok_or_else(|| {
        storage_authorization_callback_server_error(AsterError::record_not_found(
            "storage policy connector credential after authorization",
        ))
    })?;
    Ok(StorageAuthorizationCallbackOutcome {
        credential: credential_info,
    })
}

/// Serializes the consented OAuth scopes into the flow row's JSON form.
fn serialize_scopes(scopes: &[String]) -> Result<String> {
    serde_json::to_string(scopes).map_err(|error| {
        AsterError::internal_error(format!("serialize storage authorization scopes: {error}"))
    })
}

/// Wraps an infrastructure failure as a `ServerError` callback error.
fn storage_authorization_callback_server_error(
    error: AsterError,
) -> StorageAuthorizationCallbackError {
    StorageAuthorizationCallbackError::new(
        crate::storage::connectors::StorageAuthorizationFailureReason::ServerError,
        error,
    )
}

/// Builds the absolute public redirect URI the provider must call back.
///
/// Derived from the request's scheme and host against the configured public
/// site URL; fails when the site URL is unconfigured (relative result) because
/// OAuth providers require an absolute redirect URI.
fn callback_redirect_uri(
    state: &impl StorageConnectorRuntimeState,
    req: &actix_web::HttpRequest,
) -> Result<String> {
    let request_origin = crate::config::site_url::request_origin(req)?;
    let uri = crate::config::site_url::public_app_url_for_origin(
        state.runtime_config(),
        "/api/v1/admin/policies/storage-authorization/callback",
        &request_origin,
    )
    .ok_or_else(|| {
        AsterError::validation_error(
            "cannot build storage credential callback redirect URI; configure public_site_url",
        )
    })?;
    if uri.starts_with('/') {
        return Err(AsterError::validation_error(
            "storage credential callback redirect URI must be absolute; configure public_site_url",
        ));
    }
    Ok(uri)
}
