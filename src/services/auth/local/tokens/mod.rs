//! 认证服务子模块：`tokens`。
//!
//! TODO(#878): Forge's `Sessions`/`BrowserSessions` replaces this jsonwebtoken-backed adapter in
//! the account-kernel adoption; Drive keeps session ownership, rotation fences and audit until
//! then.

use chrono::{Duration as ChronoDuration, Utc};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use sea_orm::{ActiveValue::Set, ConnectionTrait};

use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::db::repository::auth_session_repo;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{auth_session, user};
use aster_drive_model::types::TokenType;
use aster_forge_utils::numbers::{i64_to_u64, u64_to_i64, u64_to_usize};

use super::{AuthSnapshot, Claims};

mod refresh;

pub use refresh::refresh_tokens;

/// HS256 signing key size; matches `AuthConfig`'s startup validation.
const HS256_MINIMUM_KEY_BYTES: usize = 32;

#[derive(Debug)]
pub struct IssuedTokens {
    access_token: String,
    refresh_token: String,
    session_id: String,
    refresh_jti: String,
    refresh_expires_at: chrono::DateTime<Utc>,
}

/// Enforces the product caller's intended credential purpose after strict verification.
fn ensure_token_type(claims: &Claims, expected: TokenType) -> Result<()> {
    if claims.token_type != expected {
        return Err(AsterError::auth_token_invalid(format!(
            "not an {} token",
            expected.as_str()
        )));
    }

    Ok(())
}

/// Compares the signed generation to the writer's current account generation.
fn ensure_session_current(claims: &Claims, snapshot: AuthSnapshot) -> Result<()> {
    if claims.session_version != snapshot.session_version {
        return Err(AsterError::auth_token_invalid("session revoked"));
    }

    Ok(())
}

/// Rejects both missing required restrictions and obsolete restricted-login credentials.
fn ensure_password_change_scope(claims: &Claims, password_change_required: bool) -> Result<()> {
    if password_change_required && !claims.password_change {
        return Err(AsterError::auth_token_invalid("password change required"));
    }
    if !password_change_required && claims.password_change {
        return Err(AsterError::auth_token_invalid(
            "password change session is no longer valid",
        ));
    }

    Ok(())
}

/// Verifies an access JWT and current writer-side account state, generation and login restriction.
/// Individual session revocation is immediate: signed access credentials still require the
/// writer's live session row. A delayed refresh response cannot reinstall usable credentials.
///
/// # Errors
/// Returns the product authentication rejection or original writer query failure.
pub async fn authenticate_access_token(
    state: &impl SharedRuntimeState,
    token: &str,
) -> Result<(Claims, AuthSnapshot)> {
    let expected_type = TokenType::Access;
    tracing::debug!(
        expected_type = expected_type.as_str(),
        "authenticating token"
    );
    let claims = verify_token(token, &state.config().auth.jwt_secret)?;
    ensure_token_type(&claims, expected_type)?;

    // Authorization uses writer state. The retired auth cache and the reader, which may lag by
    // contract, are never consulted, so a late legacy cache fill cannot restore permission.
    let snapshot = match super::get_current_auth_snapshot(state, claims.user_id).await {
        Ok(snapshot) => snapshot,
        Err(AsterError::RecordNotFound(_)) => {
            return Err(AsterError::auth_token_invalid("account unavailable"));
        }
        Err(error) => return Err(error),
    };
    if !snapshot.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    ensure_session_current(&claims, snapshot)?;
    let session =
        auth_session_repo::find_by_id_for_user(state.writer_db(), claims.user_id, &claims.sid)
            .await?
            .ok_or_else(|| AsterError::auth_token_invalid("session unavailable"))?;
    match session.revoked_at.is_none() && session.refresh_expires_at > Utc::now() {
        true => {}
        false => return Err(AsterError::auth_token_invalid("session revoked or expired")),
    }
    ensure_password_change_scope(
        &claims,
        super::password_change_required_for_snapshot(state, snapshot),
    )?;

    tracing::debug!(
        user_id = claims.user_id,
        expected_type = expected_type.as_str(),
        session_version = snapshot.session_version,
        "authenticated token"
    );

    Ok((claims, snapshot))
}

/// Builds session credentials from validated Drive identifiers; persistence must precede delivery.
fn issue_tokens(
    user_id: i64,
    session_version: i64,
    jwt_secret: &str,
    auth_policy: RuntimeAuthPolicy,
    session_id: Option<&str>,
    password_change: bool,
) -> Result<IssuedTokens> {
    let session_id = session_id
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let refresh_jti = uuid::Uuid::new_v4().to_string();
    let access = create_token(
        user_id,
        session_version,
        TokenType::Access,
        auth_policy.access_token_ttl_secs,
        jwt_secret,
        &session_id,
        None,
        password_change,
    )?;
    let refresh = create_token(
        user_id,
        session_version,
        TokenType::Refresh,
        auth_policy.refresh_token_ttl_secs,
        jwt_secret,
        &session_id,
        Some(refresh_jti.clone()),
        password_change,
    )?;
    Ok(IssuedTokens {
        access_token: access.token,
        refresh_token: refresh.token,
        session_id,
        refresh_jti,
        refresh_expires_at: refresh.expires_at,
    })
}

/// Inserts the issued session/JTI into the supplied writer connection or active transaction.
async fn persist_auth_session<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    tokens: &IssuedTokens,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<()> {
    let now = Utc::now();
    auth_session_repo::create(
        db,
        auth_session::ActiveModel {
            id: Set(tokens.session_id.clone()),
            user_id: Set(user_id),
            current_refresh_jti: Set(tokens.refresh_jti.clone()),
            previous_refresh_jti: Set(None),
            refresh_expires_at: Set(tokens.refresh_expires_at),
            ip_address: Set(ip_address.map(str::to_string)),
            user_agent: Set(user_agent.map(str::to_string)),
            created_at: Set(now),
            last_seen_at: Set(now),
            revoked_at: Set(None),
        },
    )
    .await?;
    Ok(())
}

/// Issues and persists a session in the caller's writer transaction using current runtime TTLs.
/// Restriction follows the effective password-login policy, so disabling password login does not
/// accidentally issue a forced-password-change session. The caller supplies the writer or its
/// active transaction, validates account policy, and commits before sending either credential.
///
/// # Errors
/// Returns signing/configuration or persistence errors; an enclosing transaction must roll back.
pub async fn issue_tokens_for_user<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user: &user::Model,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<(String, String)> {
    let tokens = issue_tokens_for_session_id(
        state,
        user.id,
        user.session_version,
        None,
        super::password_change_required_for_login(state, user),
    )?;
    persist_auth_session(db, user.id, &tokens, ip_address, user_agent).await?;
    Ok((tokens.access_token, tokens.refresh_token))
}

/// Injects the current Drive TTL configuration and signing key into the shared issuer.
fn issue_tokens_for_session_id(
    state: &impl SharedRuntimeState,
    user_id: i64,
    session_version: i64,
    session_id: Option<&str>,
    password_change: bool,
) -> Result<IssuedTokens> {
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    issue_tokens(
        user_id,
        session_version,
        &state.config().auth.jwt_secret,
        auth_policy,
        session_id,
        password_change,
    )
}

/// Creates an unrestricted session through the writer connection. The caller supplies the current
/// validated account generation; credentials are returned only after session persistence succeeds.
///
/// # Errors
/// Returns signing/configuration or persistence errors without releasing replacement credentials.
pub async fn issue_tokens_for_session(
    state: &impl SharedRuntimeState,
    user_id: i64,
    session_version: i64,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<(String, String)> {
    let tokens = issue_tokens_for_session_id(state, user_id, session_version, None, false)?;
    persist_auth_session(state.writer_db(), user_id, &tokens, ip_address, user_agent).await?;
    Ok((tokens.access_token, tokens.refresh_token))
}

/// Revoke the signed session identity, not its rotating JTI. Logout may carry the previous cookie
/// while refresh has committed but its response is still in flight. The stable subject + sid
/// fences this update to one device, and the refresh CAS rejects a session revoked in either order.
/// Invalid/expired or non-refresh credentials return false; no account-wide generation is changed.
///
/// # Errors
/// Returns product signing-policy or writer persistence errors.
pub async fn revoke_refresh_token(state: &impl SharedRuntimeState, token: &str) -> Result<bool> {
    let claims = match verify_token(token, &state.config().auth.jwt_secret) {
        Ok(claims) => claims,
        Err(AsterError::AuthTokenExpired(_) | AsterError::AuthTokenInvalid(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if let Err(error) = ensure_token_type(&claims, TokenType::Refresh) {
        if matches!(error, AsterError::AuthTokenInvalid(_)) {
            return Ok(false);
        }
        return Err(error);
    }
    let session_id = claims.sid;
    auth_session_repo::revoke_by_id_for_user(
        state.writer_db(),
        claims.user_id,
        &session_id,
        Utc::now(),
    )
    .await
}

struct CreatedToken {
    token: String,
    expires_at: chrono::DateTime<Utc>,
}

/// Signs one Drive session claim set. Both credentials carry the stable `sid`; only the refresh
/// token carries a rotating `jti`.
#[expect(
    clippy::too_many_arguments,
    reason = "the claim fields are all independent inputs of a single signed credential"
)]
fn create_token(
    user_id: i64,
    session_version: i64,
    token_type: TokenType,
    ttl_secs: u64,
    secret: &str,
    session_id: &str,
    jti: Option<String>,
    password_change: bool,
) -> Result<CreatedToken> {
    check_signing_secret(secret)?;
    let now = Utc::now();
    let now_secs = i64_to_u64(now.timestamp(), "jwt issued_at unix timestamp")?;
    let exp_secs = now_secs.checked_add(ttl_secs).ok_or_else(|| {
        AsterError::internal_error(format!("jwt exp overflow: {now_secs} + {ttl_secs}"))
    })?;
    let iat = u64_to_usize(now_secs, "jwt iat")?;
    let exp = u64_to_usize(exp_secs, "jwt exp")?;
    let expires_at = now
        .checked_add_signed(ChronoDuration::seconds(u64_to_i64(
            ttl_secs,
            "jwt ttl secs",
        )?))
        .ok_or_else(|| AsterError::internal_error("jwt expires_at overflow"))?;
    let claims = Claims {
        sid: session_id.to_string(),
        sub: user_id.to_string(),
        user_id,
        session_version,
        password_change,
        jti,
        token_type,
        exp,
        iat,
    };
    let key = EncodingKey::from_secret(secret.as_bytes())
        .map_err(|_| AsterError::internal_error("invalid jwt encoding key"))?;
    let token =
        encode(&Header::default(), &claims, &key).map_aster_err(AsterError::internal_error)?;
    Ok(CreatedToken { token, expires_at })
}

/// Decodes and validates either Drive credential locally. The subject is the only account
/// identity source; a token whose `sub` is not a Drive account id is rejected.
///
/// # Errors
/// Rejects short signing keys, old formats, invalid signatures, and expired tokens.
pub fn verify_token(token: &str, secret: &str) -> Result<Claims> {
    check_signing_secret(secret)?;
    let key = DecodingKey::from_secret(secret.as_bytes())
        .map_err(|_| AsterError::internal_error("invalid jwt decoding key"))?;
    let data = match decode::<Claims>(token, &key, &Validation::default()) {
        Ok(data) => data,
        Err(error) => {
            return Err(match error.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => {
                    AsterError::auth_token_expired("token expired")
                }
                _ => AsterError::auth_token_invalid("invalid token"),
            });
        }
    };
    let mut claims = data.claims;
    claims.user_id = claims
        .sub
        .parse::<i64>()
        .map_err(|_| AsterError::auth_token_invalid("invalid token subject"))?;
    Ok(claims)
}

/// Short signing keys are a configuration problem, reported without echoing the secret.
fn check_signing_secret(secret: &str) -> Result<()> {
    if secret.len() < HS256_MINIMUM_KEY_BYTES {
        return Err(AsterError::internal_error(format!(
            "auth.jwt_secret must be at least {HS256_MINIMUM_KEY_BYTES} bytes for HS256: key is too short"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test_secret_32bytes_xxxxxxxxxxxxxxxxx";

    fn policy() -> RuntimeAuthPolicy {
        RuntimeAuthPolicy {
            cookie_secure: true,
            allow_user_registration: true,
            passkey_login_enabled: true,
            password_login_enabled: true,
            register_activation_enabled: false,
            access_token_ttl_secs: 900,
            refresh_token_ttl_secs: 604800,
        }
    }

    fn pair(password_change: bool) -> IssuedTokens {
        issue_tokens(1, 7, SECRET, policy(), Some("session-1"), password_change).unwrap()
    }

    #[test]
    fn short_signing_keys_report_safe_configuration_diagnostics() {
        let secret = "short-private-key";
        for error in [
            issue_tokens(1, 1, secret, policy(), Some("session-1"), false)
                .err()
                .unwrap(),
            verify_token("invalid-token", secret).unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains("auth.jwt_secret"));
            assert!(message.contains("at least 32 bytes for HS256"));
            assert!(message.contains("key is too short"));
            assert!(!message.contains(secret));
        }
        assert!(matches!(
            check_signing_secret(secret),
            Err(AsterError::InternalError(_))
        ));
    }

    #[test]
    fn issued_pair_uses_runtime_lifetimes_and_one_session_identity() {
        let tokens = pair(false);
        let access = verify_token(&tokens.access_token, SECRET).unwrap();
        let refresh = verify_token(&tokens.refresh_token, SECRET).unwrap();
        assert_eq!(access.exp - access.iat, 900);
        assert_eq!(refresh.exp - refresh.iat, 604800);
        assert_eq!(access.sid, refresh.sid);
        assert_eq!(access.sid, "session-1");
        assert_eq!(refresh.jti.as_deref(), Some(tokens.refresh_jti.as_str()));
        assert!(access.jti.is_none());
        assert_eq!(access.token_type, TokenType::Access);
        assert_eq!(refresh.token_type, TokenType::Refresh);
        assert_eq!(access.user_id, 1);
        assert_eq!(access.sub, "1");
    }

    #[test]
    fn restriction_maps_from_one_verified_source_and_purpose_cannot_cross() {
        let tokens = pair(true);
        let claims = verify_token(&tokens.access_token, SECRET).unwrap();
        assert!(claims.password_change);
        assert!(ensure_token_type(&claims, TokenType::Refresh).is_err());
        let snapshot = AuthSnapshot {
            status: aster_drive_model::types::UserStatus::Active,
            role: aster_drive_model::types::UserRole::User,
            session_version: 7,
            must_change_password: true,
        };
        assert!(ensure_session_current(&claims, snapshot).is_ok());
        assert!(
            ensure_session_current(
                &claims,
                AuthSnapshot {
                    session_version: 8,
                    ..snapshot
                }
            )
            .is_err()
        );
        assert!(ensure_password_change_scope(&claims, true).is_ok());
        assert!(ensure_password_change_scope(&claims, false).is_err());
    }

    #[test]
    fn subject_is_the_only_account_identity_source() {
        let mut claims = verify_token(&pair(false).access_token, SECRET).unwrap();
        claims.sub = "42".to_string();
        claims.user_id = 1;
        let key = EncodingKey::from_secret(SECRET.as_bytes()).unwrap();
        let encoded = encode(&Header::default(), &claims, &key).unwrap();
        assert_eq!(verify_token(&encoded, SECRET).unwrap().user_id, 42);

        claims.sub = "not-an-account".to_string();
        let encoded = encode(&Header::default(), &claims, &key).unwrap();
        assert_eq!(verify_token(&encoded, SECRET).unwrap_err().code(), "E012");
    }

    #[test]
    fn legacy_format_and_wrong_signature_are_rejected() {
        let old = serde_json::json!({"sub":"1","user_id":1,"session_version":7,
            "password_change":false,"token_type":"access","exp":4102444800_u64});
        let old = encode(
            &Header::default(),
            &old,
            &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(verify_token(&old, SECRET).is_err());
        assert!(
            verify_token(
                &pair(false).access_token,
                "a_different_secret_32bytes_xxxxxxxxxxx"
            )
            .is_err()
        );
    }
}
