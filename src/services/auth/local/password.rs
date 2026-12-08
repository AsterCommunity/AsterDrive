//! 认证服务子模块：`password`。

use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::db::repository::{auth_session_repo, user_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use aster_forge_db::transaction;

use super::shared::{DUMMY_PASSWORD_HASH, find_user_by_identifier, update_password_in_connection};
use super::validate_password;
use crate::services::auth::mfa::{self, PrimaryLoginCompletion};

use super::{AuthUserInfo, is_email_verified};

/// Pure policy check behind [`ensure_password_login_enabled`]; kept total so tests can pin the
/// exact error code and message for disabled password login.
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
///
/// Gate every password-bearing path (login, registration, activation resend, reset) with this so
/// a mid-flight policy switch cannot complete older flows.
pub(crate) fn ensure_password_login_enabled(state: &impl SharedRuntimeState) -> Result<()> {
    ensure_password_login_policy(RuntimeAuthPolicy::from_runtime_config(
        state.runtime_config(),
    ))
}

/// First-factor login by identifier (email or username) plus password.
///
/// Every rejection path returns the same generic invalid-credentials error after one Argon2
/// verification: unknown identifiers verify against a dummy hash, and the password of an existing
/// account is verified before its state, so disabled and unactivated accounts pay for and answer
/// exactly like a wrong password, even when the password is right. The verification cost follows
/// the stored verifier's parameters (the dummy uses Argon2's default work factor), so timing only
/// matches as closely as the stored hashes match that default. The precise reason is kept for
/// the login metric only. On success the flow hands off to MFA: either session issuance (no
/// second factor configured) or a pending `MfaChallengeStart` challenge.
///
/// # Errors
/// Returns invalid credentials, disabled policy, or rate-limit/session errors; never reveals
/// which check failed.
pub async fn login(
    state: &impl SharedRuntimeState,
    identifier: &str,
    password: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<PrimaryLoginCompletion> {
    let identifier_kind = if identifier.trim().contains('@') {
        "email"
    } else {
        "username"
    };
    tracing::debug!(identifier_kind, "login attempt");

    let mut failure_reason = None;
    let outcome = async {
        ensure_password_login_enabled(state)?;
        let user = find_user_by_identifier(state.writer_db(), identifier).await?;
        // One verification for every outcome: unknown identifiers burn the dummy hash, and the
        // account state is only looked at afterwards.
        let verification = state
            .runtime_config()
            .password_hash_runtime()
            .verify_password(
                password,
                user.as_ref()
                    .map_or(DUMMY_PASSWORD_HASH, |user| user.password_hash.as_str()),
            )
            .await?;
        let rejection = match &user {
            None => Some(LoginFailureReason::InvalidCredentials),
            Some(_) if !verification.is_valid => Some(LoginFailureReason::InvalidCredentials),
            Some(user) if !user.status.is_active() => Some(LoginFailureReason::AccountDisabled),
            Some(user) if !is_email_verified(user) => Some(LoginFailureReason::PendingActivation),
            Some(_) => None,
        };
        let (Some(user), None) = (user, rejection) else {
            tracing::debug!(identifier_kind, reason = ?rejection, "login rejected");
            failure_reason = rejection;
            return Err(AsterError::auth_invalid_credentials("Invalid Credentials"));
        };
        // Rehash only for a login that succeeds: upgrading a disabled account's hash would make
        // its right password slower to reject than a wrong one.
        if verification.needs_rehash {
            upgrade_user_password_hash(state, &user, password).await;
        }

        let completion = mfa::complete_primary_login_or_start_mfa(
            state,
            &user,
            aster_drive_model::types::MfaFirstFactor::Password,
            None,
            ip_address,
            user_agent,
            None,
        )
        .await?;

        tracing::debug!(
            user_id = user.id,
            session_version = user.session_version,
            "login succeeded"
        );

        Ok(completion)
    }
    .await;

    record_login_metric(state, &outcome, failure_reason);
    outcome
}

#[derive(Debug, Clone, Copy)]
enum LoginFailureReason {
    InvalidCredentials,
    AccountDisabled,
    PendingActivation,
}

fn record_login_metric(
    state: &impl SharedRuntimeState,
    result: &Result<PrimaryLoginCompletion>,
    failure_reason: Option<LoginFailureReason>,
) {
    let (status, reason) = match result {
        Ok(_) => ("success", "ok"),
        Err(AsterError::AuthInvalidCredentials(_)) => (
            "failure",
            match failure_reason {
                Some(LoginFailureReason::AccountDisabled) => "account_disabled",
                Some(LoginFailureReason::PendingActivation) => "pending_activation",
                _ => "invalid_credentials",
            },
        ),
        Err(AsterError::AuthForbidden(_)) => ("failure", "forbidden"),
        Err(AsterError::AuthPendingActivation(_)) => ("failure", "pending_activation"),
        Err(AsterError::RateLimited(_)) => ("failure", "rate_limited"),
        Err(_) => ("failure", "error"),
    };
    state.metrics().record_auth_event("login", status, reason);
}

/// Authenticated self-service password change.
///
/// Requires the current password, rejects reuse of the old value, and commits through
/// `commit_verified_password_change`, which re-checks account status, password hash,
/// session version, and session liveness under locks so a concurrent credential change or
/// revocation aborts the swap.
///
/// # Errors
/// Returns forbidden, invalid-credentials, stale-credential, or persistence errors.
pub async fn change_password(
    state: &impl SharedRuntimeState,
    claims: &super::Claims,
    current_password: &str,
    new_password: &str,
) -> Result<AuthUserInfo> {
    let user_id = claims.user_id;
    tracing::debug!(user_id, "changing password");
    let user = user_repo::find_by_id(state.writer_db(), user_id).await?;

    if !user.status.is_active() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthAccountDisabled,
            "account is disabled",
        ));
    }

    if !state
        .runtime_config()
        .password_hash_runtime()
        .verify_password(current_password, &user.password_hash)
        .await?
        .is_valid
    {
        return Err(AsterError::auth_invalid_credentials("wrong password"));
    }

    if new_password == current_password {
        return Err(AsterError::validation_error(
            "new password must be different from current password",
        ));
    }

    validate_password(new_password)?;
    let new_password_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(new_password)
        .await?;
    commit_verified_password_change(state, &user, claims, new_password_hash).await
}

async fn commit_verified_password_change(
    state: &impl SharedRuntimeState,
    verified_user: &aster_drive_model::entities::user::Model,
    claims: &super::Claims,
    new_password_hash: String,
) -> Result<AuthUserInfo> {
    transaction::with_transaction(state.writer_db(), async |txn| {
        let user = user_repo::lock_by_id(txn, verified_user.id).await?;
        if !user.status.is_active() {
            return Err(auth_forbidden_with_code(
                ApiErrorCode::AuthAccountDisabled,
                "account is disabled",
            ));
        }
        if user.password_hash != verified_user.password_hash
            || user.session_version != verified_user.session_version
            || user.session_version != claims.session_version
        {
            return Err(AsterError::auth_token_invalid(
                "credentials changed while authorizing password change",
            ));
        }
        let session = auth_session_repo::lock_by_id_for_user(txn, user.id, &claims.sid)
            .await?
            .ok_or_else(|| AsterError::auth_token_invalid("session revoked"))?;
        if session.revoked_at.is_some()
            || session.refresh_expires_at <= state.forge_stores().clock.now(&user)?
            || claims.exp
                <= usize::try_from(state.forge_stores().clock.now(&user)?.timestamp())
                    .unwrap_or(usize::MAX)
        {
            return Err(AsterError::auth_token_invalid("session expired or revoked"));
        }
        let updated = update_password_in_connection(
            txn,
            user,
            new_password_hash,
            state.forge_stores().clock.now(&user)?,
        )
        .await?;
        auth_session_repo::delete_all_for_user(txn, updated.id).await?;
        Ok(AuthUserInfo::from(updated))
    })
    .await
}

/// Sets a new password without requiring the old one (administrator reset and forced-change
/// completion).
///
/// The password update, forced-change flag clear, and revocation of every existing session run
/// in one transaction; a failure rolls the whole swap back.
///
/// # Errors
/// Returns validation or persistence errors.
pub async fn set_password(
    state: &impl SharedRuntimeState,
    user_id: i64,
    new_password: &str,
) -> Result<AuthUserInfo> {
    tracing::debug!(user_id, "setting password");
    validate_password(new_password)?;
    let new_password_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(new_password)
        .await?;
    let txn = transaction::begin(state.writer_db()).await?;
    let result = async {
        let user = user_repo::lock_by_id(&txn, user_id).await?;
        let was_forced = user.must_change_password;
        let updated = update_password_in_connection(
            &txn,
            user,
            new_password_hash,
            state.forge_stores().clock.now(&user)?,
        )
        .await?;
        auth_session_repo::delete_all_for_user(&txn, updated.id).await?;
        Ok::<_, AsterError>((updated, was_forced))
    }
    .await;
    let (updated, was_forced) = match result {
        Ok(updated) => {
            transaction::commit(txn).await?;
            updated
        }
        Err(error) => {
            transaction::rollback(txn).await?;
            return Err(error);
        }
    };
    tracing::debug!(
        user_id = updated.id,
        session_version = updated.session_version,
        "set password"
    );
    if was_forced {
        tracing::info!(user_id = updated.id, "completed forced password change");
    }
    Ok(AuthUserInfo::from(updated))
}

/// Verifies a candidate password against the stored hash.
///
/// On success with a stale hash parameter it also triggers a transparent rehash upgrade;
/// verification therefore doubles as the migration hook for the configured hash policy.
pub(crate) async fn verify_user_password(
    state: &impl SharedRuntimeState,
    user: &aster_drive_model::entities::user::Model,
    password: &str,
) -> Result<bool> {
    let verification = state
        .runtime_config()
        .password_hash_runtime()
        .verify_password(password, &user.password_hash)
        .await?;
    if !verification.is_valid {
        return Ok(false);
    }

    if verification.needs_rehash {
        upgrade_user_password_hash(state, user, password).await;
    }
    Ok(true)
}

async fn upgrade_user_password_hash(
    state: &impl SharedRuntimeState,
    user: &aster_drive_model::entities::user::Model,
    password: &str,
) {
    let new_hash = match state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(password)
        .await
    {
        Ok(hash) => hash,
        Err(error) => {
            tracing::warn!(
                user_id = user.id,
                "failed to generate upgraded user password hash: {error}"
            );
            return;
        }
    };

    match user_repo::update_password_hash_if_current(
        state.writer_db(),
        user.id,
        &user.password_hash,
        &new_hash,
    )
    .await
    {
        Ok(true) => tracing::info!(user_id = user.id, "upgraded user password hash policy"),
        Ok(false) => tracing::debug!(
            user_id = user.id,
            "skipped user password hash upgrade after concurrent credential change"
        ),
        Err(error) => tracing::warn!(
            user_id = user.id,
            "failed to persist upgraded user password hash: {error}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::ensure_password_login_policy;
    use crate::api::api_error_code::ApiErrorCode;
    use crate::config::auth_runtime::{
        DEFAULT_AUTH_ACCESS_TOKEN_TTL_SECS, DEFAULT_AUTH_ALLOW_USER_REGISTRATION,
        DEFAULT_AUTH_COOKIE_SECURE, DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED,
        DEFAULT_AUTH_REFRESH_TOKEN_TTL_SECS, DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED,
        RuntimeAuthPolicy,
    };

    fn policy(password_login_enabled: bool) -> RuntimeAuthPolicy {
        RuntimeAuthPolicy {
            cookie_secure: DEFAULT_AUTH_COOKIE_SECURE,
            allow_user_registration: DEFAULT_AUTH_ALLOW_USER_REGISTRATION,
            passkey_login_enabled: DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED,
            password_login_enabled,
            register_activation_enabled: DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED,
            access_token_ttl_secs: DEFAULT_AUTH_ACCESS_TOKEN_TTL_SECS,
            refresh_token_ttl_secs: DEFAULT_AUTH_REFRESH_TOKEN_TTL_SECS,
        }
    }

    #[test]
    fn password_login_policy_allows_enabled_login() {
        assert!(ensure_password_login_policy(policy(true)).is_ok());
    }

    #[test]
    fn password_login_policy_returns_stable_forbidden_error_when_disabled() {
        let error =
            ensure_password_login_policy(policy(false)).expect_err("login should be blocked");

        assert_eq!(
            error.api_error_code(),
            ApiErrorCode::AuthPasswordLoginDisabled
        );
        assert_eq!(
            error.message(),
            "password login is disabled by administrator policy"
        );
    }
}
