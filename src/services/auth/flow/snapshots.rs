use chrono::{DateTime, Utc};

use aster_drive_model::entities::{auth_session, contact_verification_token};
use aster_drive_model::types::VerificationPurpose;

use super::{AuthFlowKind, AuthFlowSnapshot, AuthFlowState};

fn state_from_single_use(
    consumed_at: Option<DateTime<Utc>>,
    expires_at: DateTime<Utc>,
    active: AuthFlowState,
    now: DateTime<Utc>,
) -> AuthFlowState {
    if consumed_at.is_some() {
        AuthFlowState::Consumed
    } else if expires_at <= now {
        AuthFlowState::Expired
    } else {
        active
    }
}

/// Projects a contact-verification token into a flow snapshot.
///
/// The token's purpose selects the flow kind (registration activation, email change, or password
/// reset); the token hash itself never enters the snapshot.
pub fn contact_verification_snapshot(
    token: &contact_verification_token::Model,
    now: DateTime<Utc>,
) -> AuthFlowSnapshot {
    let kind = match token.purpose {
        VerificationPurpose::RegisterActivation => AuthFlowKind::RegistrationActivation,
        VerificationPurpose::ContactChange => AuthFlowKind::EmailChange,
        VerificationPurpose::PasswordReset => AuthFlowKind::PasswordReset,
    };
    AuthFlowSnapshot {
        flow_id: format!("contact-verification:{}", token.id),
        kind,
        state: state_from_single_use(
            token.consumed_at,
            token.expires_at,
            AuthFlowState::RecoveryPending,
            now,
        ),
        revision: u64::from(token.consumed_at.is_some()),
        attempt_count: 0,
        max_attempts: Some(1),
        expires_at: token.expires_at,
    }
}

/// Derived lifecycle state of a refresh session; revocation takes precedence over expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSessionLifecycleState {
    /// Revocation flag unset and the refresh window still open.
    Active,
    /// Refresh deadline passed; the session can no longer mint access tokens.
    Expired,
    /// Explicitly revoked (logout, admin revoke, or credential rotation).
    Revoked,
}

/// Snapshot of a persisted auth session's refresh-window state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSessionSnapshot {
    /// Session identifier matching the `sid` claim of issued access tokens.
    pub session_id: String,
    /// Derived lifecycle state at the instant of projection.
    pub state: AuthSessionLifecycleState,
    /// Deadline after which the session can no longer be refreshed.
    pub refresh_expires_at: DateTime<Utc>,
}

/// Projects a persisted auth session into its refresh-window lifecycle state.
///
/// Revocation is checked before expiry so a revoked session never reports `Active` even when both
/// flags would apply.
pub fn auth_session_snapshot(
    session: &auth_session::Model,
    now: DateTime<Utc>,
) -> AuthSessionSnapshot {
    let state = if session.revoked_at.is_some() {
        AuthSessionLifecycleState::Revoked
    } else if session.refresh_expires_at <= now {
        AuthSessionLifecycleState::Expired
    } else {
        AuthSessionLifecycleState::Active
    };
    AuthSessionSnapshot {
        session_id: session.id.clone(),
        state,
        refresh_expires_at: session.refresh_expires_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_model::types::VerificationChannel;
    use chrono::Duration;

    #[test]
    fn single_use_state_precedence_is_consumed_then_expired() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        assert_eq!(
            state_from_single_use(
                Some(now),
                now - Duration::seconds(1),
                AuthFlowState::RecoveryPending,
                now
            ),
            AuthFlowState::Consumed
        );
        assert_eq!(
            state_from_single_use(None, now, AuthFlowState::RecoveryPending, now),
            AuthFlowState::Expired
        );
    }

    #[test]
    fn contact_verification_purpose_maps_to_typed_kind_without_token_material() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let token = contact_verification_token::Model {
            id: 9,
            user_id: 3,
            channel: VerificationChannel::Email,
            purpose: VerificationPurpose::PasswordReset,
            target: "alice@example.com".to_string(),
            token_hash: "secret-hash".to_string(),
            expires_at: now + Duration::minutes(5),
            consumed_at: None,
            created_at: now,
        };
        let snapshot = contact_verification_snapshot(&token, now);
        assert_eq!(snapshot.kind, AuthFlowKind::PasswordReset);
        assert_eq!(snapshot.flow_id, "contact-verification:9");
        assert!(!snapshot.flow_id.contains("secret"));
    }

    #[test]
    fn revoked_session_precedes_expiry() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let session = auth_session::Model {
            id: "session".to_string(),
            user_id: 4,
            current_refresh_jti: "current".to_string(),
            previous_refresh_jti: None,
            refresh_expires_at: now - Duration::minutes(1),
            ip_address: None,
            user_agent: None,
            created_at: now - Duration::hours(1),
            last_seen_at: now - Duration::hours(1),
            revoked_at: Some(now),
        };
        assert_eq!(
            auth_session_snapshot(&session, now).state,
            AuthSessionLifecycleState::Revoked
        );
    }
}
