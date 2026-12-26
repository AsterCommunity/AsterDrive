//! Refresh token rotation and reuse handling.
//!
//! The security rule is deliberately strict: a refresh token is single-use.
//! Once it has been rotated, seeing the old JTI again is treated as a possible
//! token theft unless the stored client fingerprint identifies a harmless stale
//! retry. The two evidence sources are:
//!
//! 1. The request waited on this process's per-JTI rotation lock, so it is a
//!    true same-process loser of an in-flight refresh race.
//! 2. The old JTI matches `previous_refresh_jti`, the rotation is recent, and
//!    the stored client fingerprint matches the current request.
//!
//! A stale retry returns E019 only. A confirmed reuse bumps
//! `users.session_version`, purges auth sessions, and commits its security audit
//! row in the same transaction.
//!
//! TODO(#878): Forge's `Sessions`/`BrowserSessions` replaces this adapter in the account-kernel
//! adoption; the per-JTI lock and rotation fences stay Drive's until then.

use std::sync::{Arc, LazyLock, Weak};

use aster_forge_db::transaction::{self, InTransaction};
use chrono::Utc;
use dashmap::{DashMap, mapref::entry::Entry};
use sea_orm::ConnectionTrait;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{ensure_token_type, issue_tokens_for_session_id, verify_token};
use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{auth_session_repo, user_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::Claims;
use crate::services::auth::local::password_change_required_for_login;
use crate::services::ops::audit::{
    self, AuditAction, AuditContext, AuditEntityType, AuditLogInput,
};
use aster_drive_model::entities::{auth_session, user};
use aster_drive_model::types::TokenType;

// This window is only for classifying an already-rotated previous JTI. It does
// not allow a second successful refresh; stale callers still receive E019.
const REFRESH_REUSE_GRACE_SECS: i64 = 15;

// Process-local serialization for a single refresh JTI.
//
// The database conditional update remains the source of truth. This lock only
// lets a same-process race loser observe the winner's committed session before
// classifying its stale retry. Values are Weak so completed refreshes do not
// leak one mutex per historical JTI.
static REFRESH_ROTATION_LOCKS: LazyLock<DashMap<String, Weak<Mutex<()>>>> =
    LazyLock::new(DashMap::new);

struct RefreshRotationLockGuard {
    refresh_jti: String,
    lock: Option<Arc<Mutex<()>>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for RefreshRotationLockGuard {
    fn drop(&mut self) {
        // Drop the mutex guard before dropping our strong Arc, then remove the
        // DashMap entry only when the Weak can no longer be upgraded.
        drop(self.guard.take());
        drop(self.lock.take());
        REFRESH_ROTATION_LOCKS.remove_if(&self.refresh_jti, |_, lock| lock.upgrade().is_none());
    }
}

async fn acquire_refresh_rotation_lock(refresh_jti: &str) -> RefreshRotationLockGuard {
    let lock = refresh_rotation_lock(refresh_jti);
    let guard = lock.clone().lock_owned().await;
    RefreshRotationLockGuard {
        refresh_jti: refresh_jti.to_string(),
        lock: Some(lock),
        guard: Some(guard),
    }
}

fn refresh_rotation_lock(refresh_jti: &str) -> Arc<Mutex<()>> {
    // Best-effort process-local coordination, not distributed locking. A live
    // Weak entry is upgraded; an expired one is replaced.
    match REFRESH_ROTATION_LOCKS.entry(refresh_jti.to_string()) {
        Entry::Occupied(mut entry) => match entry.get().upgrade() {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(Mutex::new(()));
                entry.insert(Arc::downgrade(&lock));
                lock
            }
        },
        Entry::Vacant(entry) => {
            let lock = Arc::new(Mutex::new(()));
            entry.insert(Arc::downgrade(&lock));
            lock
        }
    }
}

/// Authentication classification of a refresh request; persistence and commit errors bypass it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshRejection {
    Unavailable,
    Expired,
    AccountDisabled,
    Restricted,
    Stale,
    ReuseDetected,
}

#[derive(Debug)]
enum RefreshRotationOutcome {
    Rotated {
        access_token: String,
        refresh_token: String,
        session_version: i64,
    },
    Rejected(RefreshRejection),
    /// The row existed at the read, but the conditional update matched zero rows; reclassify in a
    /// fresh transaction after the winner commits.
    RotateConflict,
}

/// Maps refresh mechanism facts into Drive's existing HTTP error codes.
fn map_refresh_rejection(reason: RefreshRejection) -> AsterError {
    match reason {
        RefreshRejection::Unavailable => AsterError::auth_token_invalid("session revoked"),
        RefreshRejection::Expired => AsterError::auth_token_expired("session expired"),
        RefreshRejection::AccountDisabled => {
            auth_forbidden_with_code(ApiErrorCode::AuthAccountDisabled, "account is disabled")
        }
        RefreshRejection::Restricted => auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordChangeRequired,
            "password change required",
        ),
        RefreshRejection::Stale => AsterError::auth_refresh_token_stale("stale refresh token"),
        RefreshRejection::ReuseDetected => {
            AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected")
        }
    }
}

enum AccountState {
    Ready(user::Model),
    Rejected(RefreshRejection),
}

/// Rechecks writer-side account state under the account row lock before touching session state.
async fn check_account<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    claims: &Claims,
) -> Result<AccountState> {
    let user = match user_repo::lock_by_id(db, claims.user_id).await {
        Ok(user) => user,
        Err(AsterError::RecordNotFound(_)) => {
            return Ok(AccountState::Rejected(RefreshRejection::Unavailable));
        }
        Err(error) => return Err(error),
    };
    if !user.status.is_active() {
        return Ok(AccountState::Rejected(RefreshRejection::AccountDisabled));
    }
    if claims.session_version != user.session_version {
        return Ok(AccountState::Rejected(RefreshRejection::Unavailable));
    }
    if password_change_required_for_login(state, &user) || claims.password_change {
        return Ok(AccountState::Rejected(RefreshRejection::Restricted));
    }
    Ok(AccountState::Ready(user))
}

/// Loads and validates the persisted session identified by the signed `sid`.
async fn load_refresh_session<C: ConnectionTrait>(
    db: &C,
    claims: &Claims,
    now: chrono::DateTime<Utc>,
) -> Result<std::result::Result<auth_session::Model, RefreshRejection>> {
    let Some(session) =
        auth_session_repo::find_by_id_for_user(db, claims.user_id, &claims.sid).await?
    else {
        return Ok(Err(RefreshRejection::Unavailable));
    };
    validate_persisted_session(&session)?;
    if session.revoked_at.is_some() {
        return Ok(Err(RefreshRejection::Unavailable));
    }
    if session.refresh_expires_at <= now {
        return Ok(Err(RefreshRejection::Expired));
    }
    Ok(Ok(session))
}

/// Persisted identifiers are infrastructure data; corrupt values fail closed as internal errors,
/// never as client authentication rejections.
fn validate_persisted_session(session: &auth_session::Model) -> Result<()> {
    let invalid = |_| AsterError::internal_error("invalid persisted authentication session");
    aster_forge_auth::SessionId::new(session.id.clone()).map_err(invalid)?;
    aster_forge_auth::RefreshJti::new(session.current_refresh_jti.clone()).map_err(invalid)?;
    if let Some(previous) = session.previous_refresh_jti.clone() {
        aster_forge_auth::RefreshJti::new(previous).map_err(invalid)?;
    }
    Ok(())
}

fn is_recent_refresh_rotation(session: &auth_session::Model, now: chrono::DateTime<Utc>) -> bool {
    now.signed_duration_since(session.last_seen_at)
        .num_seconds()
        .abs()
        <= REFRESH_REUSE_GRACE_SECS
}

fn refresh_client_matches(
    session: &auth_session::Model,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> bool {
    // User agent is the required fingerprint because it is stable across the
    // normal browser retry path. IP is a refinement: trusted-proxy handling can
    // legitimately leave it absent, so absence on either side does not turn a
    // matching UA into a compromise signal.
    let Some(stored_user_agent) = session.user_agent.as_deref() else {
        return false;
    };
    if stored_user_agent.trim().is_empty() {
        return false;
    }
    let Some(current_user_agent) = user_agent else {
        return false;
    };
    if stored_user_agent != current_user_agent {
        return false;
    }
    session.ip_address.is_none()
        || ip_address.is_none()
        || session.ip_address.as_deref() == ip_address
}

/// Classifies a presented token that is not the session's current refresh JTI.
fn classify_rotated_refresh(
    session: &auth_session::Model,
    refresh_jti: &str,
    now: chrono::DateTime<Utc>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> RefreshRejection {
    let stale = session.previous_refresh_jti.as_deref() == Some(refresh_jti)
        && is_recent_refresh_rotation(session, now)
        && refresh_client_matches(session, ip_address, user_agent);
    if stale {
        RefreshRejection::Stale
    } else {
        RefreshRejection::ReuseDetected
    }
}

/// Confirmed reuse bumps the account generation, purges auth sessions, and commits its required
/// security audit row in the caller's transaction. No token or raw refresh JTI enters details.
async fn revoke_sessions_for_reuse<C: ConnectionTrait + InTransaction>(
    db: &C,
    state: &impl SharedRuntimeState,
    user_id: i64,
    session_id: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<()> {
    user_repo::bump_session_version(db, user_id).await?;
    auth_session_repo::delete_all_for_user(db, user_id).await?;
    let ctx = AuditContext {
        user_id,
        ip_address: ip_address.map(str::to_string),
        user_agent: user_agent.map(str::to_string),
    };
    let details = serde_json::json!({
        "session_id": session_id,
        "reason": "refresh_reuse",
    });
    audit::log_with_transaction(
        db,
        state,
        AuditLogInput {
            ctx: &ctx,
            action: AuditAction::UserRefreshTokenReuseDetected,
            entity_type: AuditEntityType::User,
            entity_id: Some(user_id),
            entity_name: None,
        },
        || Some(details.clone()),
    )
    .await
}

async fn rotate_refresh_in_transaction<C: ConnectionTrait + InTransaction>(
    db: &C,
    state: &impl SharedRuntimeState,
    claims: &Claims,
    refresh_jti: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<RefreshRotationOutcome> {
    let user = match check_account(db, state, claims).await? {
        AccountState::Ready(user) => user,
        AccountState::Rejected(reason) => return Ok(RefreshRotationOutcome::Rejected(reason)),
    };
    // Read the wall clock after the account lock (D1); waiting must not extend the session.
    let now = Utc::now();
    let session = match load_refresh_session(db, claims, now).await? {
        Ok(session) => session,
        Err(reason) => return Ok(RefreshRotationOutcome::Rejected(reason)),
    };
    if session.current_refresh_jti != refresh_jti {
        let reason = classify_rotated_refresh(&session, refresh_jti, now, ip_address, user_agent);
        if reason == RefreshRejection::ReuseDetected {
            revoke_sessions_for_reuse(db, state, user.id, &session.id, ip_address, user_agent)
                .await?;
        }
        return Ok(RefreshRotationOutcome::Rejected(reason));
    }

    // The refresh JTI is generated before the conditional update, but it is not
    // usable unless the update below wins. Losers never return these tokens.
    let tokens = issue_tokens_for_session_id(
        state,
        user.id,
        user.session_version,
        Some(session.id.as_str()),
        false,
    )?;
    let rotated = auth_session_repo::rotate_refresh_fenced(
        db,
        auth_session_repo::RefreshRotation {
            user_id: user.id,
            session_id: session.id.as_str(),
            current_refresh_jti: refresh_jti,
            next_refresh_jti: tokens.refresh_jti.as_str(),
            refresh_expires_at: tokens.refresh_expires_at,
            ip_address,
            user_agent,
            last_seen_at: now,
        },
    )
    .await?;
    if !rotated {
        return Ok(RefreshRotationOutcome::RotateConflict);
    }
    Ok(RefreshRotationOutcome::Rotated {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        session_version: user.session_version,
    })
}

/// Reclassifies a lost CAS in a fresh transaction after the winner commits. A still-matching
/// current JTI is unresolved; the losing candidate is never rotated again.
async fn resolve_refresh_conflict<C: ConnectionTrait + InTransaction>(
    db: &C,
    state: &impl SharedRuntimeState,
    claims: &Claims,
    refresh_jti: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<RefreshRejection> {
    let user = match check_account(db, state, claims).await? {
        AccountState::Ready(user) => user,
        AccountState::Rejected(reason) => return Ok(reason),
    };
    let now = Utc::now();
    let session = match load_refresh_session(db, claims, now).await? {
        Ok(session) => session,
        Err(reason) => return Ok(reason),
    };
    if session.current_refresh_jti == refresh_jti {
        return Err(AsterError::database_operation(
            "unresolved refresh rotation conflict",
        ));
    }
    let reason = classify_rotated_refresh(&session, refresh_jti, now, ip_address, user_agent);
    if reason == RefreshRejection::ReuseDetected {
        revoke_sessions_for_reuse(db, state, user.id, &session.id, ip_address, user_agent).await?;
    }
    Ok(reason)
}

/// Refreshes a browser session using the current product TTL snapshot.
///
/// Reuse rejection is returned only after generation, purge and audit commit.
/// Authorization reads current writer state and does not depend on cache eviction. A database
/// failure remains a product infrastructure error, never a fabricated authentication success.
///
/// # Errors
/// Returns Drive's mapped authentication rejection or the original store/commit error. No failed
/// outcome releases candidate tokens; confirmed reuse is returned only after security effects commit.
pub async fn refresh_tokens(
    state: &impl SharedRuntimeState,
    refresh: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<(String, String)> {
    let result = async {
        tracing::debug!("refreshing auth tokens");
        let claims = verify_token(refresh, &state.config().auth.jwt_secret)?;
        ensure_token_type(&claims, TokenType::Refresh)?;
        let refresh_jti = claims
            .jti
            .clone()
            .ok_or_else(|| AsterError::auth_token_invalid("refresh token missing jti"))?;

        let _rotation_lock = acquire_refresh_rotation_lock(&refresh_jti).await;
        let outcome = transaction::with_transaction(state.writer_db(), async |txn| {
            rotate_refresh_in_transaction(txn, state, &claims, &refresh_jti, ip_address, user_agent)
                .await
        })
        .await?;

        match outcome {
            RefreshRotationOutcome::Rotated {
                access_token,
                refresh_token,
                session_version,
            } => {
                tracing::debug!(
                    user_id = claims.user_id,
                    session_version,
                    "refreshed auth tokens"
                );
                Ok((access_token, refresh_token))
            }
            RefreshRotationOutcome::Rejected(reason) => Err(map_refresh_rejection(reason)),
            RefreshRotationOutcome::RotateConflict => {
                let reason = transaction::with_transaction(state.writer_db(), async |txn| {
                    resolve_refresh_conflict(
                        txn,
                        state,
                        &claims,
                        &refresh_jti,
                        ip_address,
                        user_agent,
                    )
                    .await
                })
                .await?;
                Err(map_refresh_rejection(reason))
            }
        }
    }
    .await;

    record_refresh_metric(state, &result);
    result
}

fn record_refresh_metric(state: &impl SharedRuntimeState, result: &Result<(String, String)>) {
    let (status, reason) = match result {
        Ok(_) => ("success", "ok"),
        Err(AsterError::AuthTokenExpired(_)) => ("failure", "expired"),
        Err(AsterError::AuthRefreshTokenStale(_)) => ("failure", "stale"),
        Err(AsterError::AuthRefreshTokenReuseDetected(_)) => ("failure", "reuse_detected"),
        Err(AsterError::AuthTokenInvalid(_)) => ("failure", "invalid"),
        Err(AsterError::AuthForbidden(_)) => ("failure", "forbidden"),
        Err(AsterError::RateLimited(_)) => ("failure", "rate_limited"),
        Err(_) => ("failure", "error"),
    };
    state.metrics().record_auth_event("refresh", status, reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    fn make_auth_session(now: chrono::DateTime<Utc>) -> auth_session::Model {
        auth_session::Model {
            id: "session-id".to_string(),
            user_id: 1,
            current_refresh_jti: "next-jti".to_string(),
            previous_refresh_jti: Some("refresh-jti".to_string()),
            refresh_expires_at: now + ChronoDuration::days(1),
            ip_address: Some("203.0.113.10".to_string()),
            user_agent: Some("browser".to_string()),
            created_at: now,
            last_seen_at: now,
            revoked_at: None,
        }
    }

    fn classify(
        session: &auth_session::Model,
        now: chrono::DateTime<Utc>,
        ip: Option<&str>,
        ua: Option<&str>,
    ) -> RefreshRejection {
        classify_rotated_refresh(session, "refresh-jti", now, ip, ua)
    }

    #[test]
    fn same_client_grace_is_stale() {
        let now = Utc::now();
        let session = make_auth_session(now);
        assert_eq!(
            classify(&session, now, Some("203.0.113.10"), Some("browser")),
            RefreshRejection::Stale
        );
    }

    #[test]
    fn different_client_is_reuse() {
        let now = Utc::now();
        let session = make_auth_session(now);
        assert_eq!(
            classify(&session, now, Some("203.0.113.11"), Some("other-browser")),
            RefreshRejection::ReuseDetected
        );
    }

    #[test]
    fn grace_boundary_is_inclusive_and_just_outside_is_reuse() {
        let now = Utc::now();
        let mut session = make_auth_session(now);
        session.last_seen_at = now - ChronoDuration::seconds(REFRESH_REUSE_GRACE_SECS);
        assert_eq!(
            classify(&session, now, Some("203.0.113.10"), Some("browser")),
            RefreshRejection::Stale
        );
        session.last_seen_at = now - ChronoDuration::seconds(REFRESH_REUSE_GRACE_SECS + 1);
        assert_eq!(
            classify(&session, now, Some("203.0.113.10"), Some("browser")),
            RefreshRejection::ReuseDetected
        );
    }

    #[test]
    fn missing_or_mismatched_client_evidence_is_reuse() {
        let now = Utc::now();
        let session = make_auth_session(now);
        assert_eq!(
            classify(&session, now, None, None),
            RefreshRejection::ReuseDetected
        );
        assert_eq!(
            classify(&session, now, Some("203.0.113.10"), None),
            RefreshRejection::ReuseDetected
        );
        let mut blank = make_auth_session(now);
        blank.user_agent = Some("   ".to_string());
        assert_eq!(
            classify(&blank, now, Some("203.0.113.10"), Some("   ")),
            RefreshRejection::ReuseDetected
        );
    }

    #[test]
    fn only_the_previous_jti_is_eligible_for_stale_classification() {
        let now = Utc::now();
        let mut session = make_auth_session(now);
        session.previous_refresh_jti = Some("older-jti".to_string());
        assert_eq!(
            classify(&session, now, Some("203.0.113.10"), Some("browser")),
            RefreshRejection::ReuseDetected
        );
    }

    #[tokio::test]
    async fn rotation_lock_cleans_up_after_release() {
        let refresh_jti = format!("refresh-jti-{}", uuid::Uuid::new_v4());
        let guard = acquire_refresh_rotation_lock(&refresh_jti).await;
        assert!(REFRESH_ROTATION_LOCKS.get(&refresh_jti).is_some());
        drop(guard);
        assert!(REFRESH_ROTATION_LOCKS.get(&refresh_jti).is_none());
    }
}
