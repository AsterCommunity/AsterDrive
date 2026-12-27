//! Password login and password changes on Forge's credential admission and account flows.

use aster_forge_auth::AccountId;

use super::context::RequestClient;
use super::flows::set_password_with_context;
use super::session::SessionDelivery;
use super::sign_in::{PasswordLoginOutcome, password_first_factor, sign_in_with_password};
use super::{AuthUserInfo, Claims, LoginResult};
use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::mfa::{MfaChallengeStart, PrimaryLoginCompletion};
use crate::services::ops::audit::AuditRequestInfo;

/// Pure policy check behind [`ensure_password_login_enabled`].
fn ensure_password_login_policy(policy: RuntimeAuthPolicy) -> Result<()> {
    if policy.password_login_enabled {
        return Ok(());
    }
    Err(auth_forbidden_with_code(
        ApiErrorCode::AuthPasswordLoginDisabled,
        "password login is disabled by administrator policy",
    ))
}

/// Rejects with a stable forbidden error when password login is disabled by runtime policy.
pub(crate) fn ensure_password_login_enabled(state: &impl SharedRuntimeState) -> Result<()> {
    ensure_password_login_policy(RuntimeAuthPolicy::from_runtime_config(
        state.runtime_config(),
    ))
}

fn backoff_error(retry_after_seconds: u64) -> AsterError {
    let seconds = retry_after_seconds.max(1);
    AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
        .with_retry_after(seconds)
}

/// Legacy service-level password login: completes through Forge's admission and returns bearer
/// tokens (or the pending MFA challenge). HTTP routes use [`sign_in_with_password`] with browser
/// cookies instead.
pub async fn login(
    state: &impl SharedRuntimeState,
    identifier: &str,
    password: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<PrimaryLoginCompletion> {
    let client = RequestClient::synthetic(ip_address, user_agent);
    let context = AuditRequestInfo {
        ip_address: ip_address.map(str::to_string),
        user_agent: user_agent.map(str::to_string),
    };
    match sign_in_with_password(
        state,
        identifier,
        password,
        SessionDelivery::Bearer,
        &client,
        &context,
    )
    .await?
    {
        PasswordLoginOutcome::SignedIn(session) => {
            Ok(PrimaryLoginCompletion::Authenticated(LoginResult {
                access_token: session
                    .access_token()
                    .ok_or_else(|| AsterError::internal_error("bearer access token missing"))?
                    .to_owned(),
                refresh_token: session
                    .refresh_token()
                    .ok_or_else(|| AsterError::internal_error("bearer refresh token missing"))?
                    .to_owned(),
                user_id: session.account_id(),
                password_change_required: session.password_change_required(),
            }))
        }
        PasswordLoginOutcome::MfaRequired(pending) => {
            Ok(PrimaryLoginCompletion::MfaRequired(MfaChallengeStart {
                user_id: pending.user_id,
                flow_token: pending.flow_token,
                expires_in: pending.expires_in,
                methods: pending.methods,
                browser_binding: None,
            }))
        }
        PasswordLoginOutcome::Backoff {
            retry_after_seconds,
        } => Err(backoff_error(retry_after_seconds)),
    }
}

/// Authenticated self-service password change through Forge's admission checks and admin change
/// flow (the HTTP route uses [`super::change_password_for_request`] with the session proof).
pub async fn change_password(
    state: &impl SharedRuntimeState,
    claims: &Claims,
    current_password: &str,
    new_password: &str,
) -> Result<AuthUserInfo> {
    if new_password == current_password {
        return Err(AsterError::validation_error(
            "new password must be different from current password",
        ));
    }
    let account = state
        .account_kernel()
        .accounts()
        .find_in(state.writer_db(), AccountId::new(claims.user_id))
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{}", claims.user_id)))?;
    if account.status() != aster_forge_auth::accounts::AccountStatus::Active {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthAccountDisabled,
            "account is disabled",
        ));
    }
    let version = i64::try_from(account.session_version().value()).unwrap_or(i64::MAX);
    if version != claims.session_version {
        return Err(AsterError::auth_token_invalid("session revoked"));
    }
    let client = RequestClient::synthetic(Some("127.0.0.1"), None);
    match password_first_factor(state, account.username(), current_password, &client).await? {
        Ok(_factor) => {}
        Err(retry_after_seconds) => return Err(backoff_error(retry_after_seconds)),
    }
    let context = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let info = set_password_with_context(state, claims.user_id, new_password, &context).await?;
    tracing::debug!(user_id = info.id, "changed own password");
    Ok(info)
}

/// Sets a new password without requiring the old one (administrator reset / forced change).
pub async fn set_password(
    state: &impl SharedRuntimeState,
    user_id: i64,
    new_password: &str,
) -> Result<AuthUserInfo> {
    let context = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    set_password_with_context(state, user_id, new_password, &context).await
}
