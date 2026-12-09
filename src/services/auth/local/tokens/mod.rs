//! 认证服务子模块：`tokens`。

use aster_forge_auth::{
    AccountPublicId, AuthError as ForgeAuthError, AuthTokenType as ForgeTokenType, JwtDomain,
    JwtKey, JwtLeeway, JwtSigner, JwtVerifier, Restriction as ForgeRestriction,
    SessionId as ForgeSessionId, SessionVersion as ForgeSessionVersion, TokenClaims,
    TokenLifetimes,
};
use aster_forge_utils::time::TimeSource;
use chrono::Utc;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseConnection};
use std::sync::Arc;

use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::db::repository::{auth_session_repo, user_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{auth_session, user};
use aster_drive_model::types::TokenType;

use super::{AuthSnapshot, Claims};

mod refresh;

pub use refresh::refresh_tokens;

struct IssuedTokens {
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
    let claims = token_verifier(
        &state.config().auth.jwt_secret,
        &state.forge_stores().time_source,
    )?
    .verify(token, ForgeTokenType::Access)
    .map_err(map_forge_auth_error)?
    .into_claims();
    let claims = product_claims(state.writer_db(), claims).await?;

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
    let session_id = claims.sid.as_str();
    let session =
        auth_session_repo::find_by_id_for_user(state.writer_db(), claims.user_id, session_id)
            .await?
            .ok_or_else(|| AsterError::auth_token_invalid("session unavailable"))?;
    // A plain read of the session row: no lock precedes the expiry comparison.
    let now = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    match session.revoked_at.is_none() && session.refresh_expires_at > now {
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

/// Builds Forge credentials from validated Drive identifiers; persistence must precede delivery.
fn issue_tokens(
    public_id: &str,
    session_version: i64,
    jwt_secret: &str,
    auth_policy: RuntimeAuthPolicy,
    session_id: Option<&str>,
    password_change: bool,
    time_source: &Arc<dyn TimeSource>,
) -> Result<IssuedTokens> {
    let session_id = session_id
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let pair = token_signer(jwt_secret, time_source)?
        .issue(
            public_id
                .parse::<AccountPublicId>()
                .map_err(|_| AsterError::internal_error("invalid account public id"))?,
            ForgeSessionId::new(session_id.clone())
                .map_err(|_| AsterError::internal_error("invalid session id"))?,
            ForgeSessionVersion::new(
                u64::try_from(session_version)
                    .map_err(|_| AsterError::internal_error("invalid session version"))?,
            ),
            if password_change {
                ForgeRestriction::MustChangePassword
            } else {
                ForgeRestriction::None
            },
            token_lifetimes(auth_policy),
        )
        .map_err(|_| AsterError::internal_error("failed to issue auth token pair"))?;
    Ok(IssuedTokens {
        access_token: pair.access_token,
        refresh_token: pair.refresh_token,
        session_id,
        refresh_jti: pair.refresh_jti.as_str().to_string(),
        refresh_expires_at: chrono::DateTime::<Utc>::from_timestamp(pair.refresh_expires_at, 0)
            .ok_or_else(|| AsterError::internal_error("invalid refresh expiry"))?,
    })
}

/// Inserts the issued session/JTI into the supplied writer connection or active transaction.
async fn persist_auth_session<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    tokens: &IssuedTokens,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    // The insert may wait for the user row a concurrent account transaction holds.
    let now = clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
        "a user account transaction",
    ))?;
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
        &user.public_id,
        user.session_version,
        None,
        super::password_change_required_for_login(state, user),
    )?;
    persist_auth_session(
        db,
        user.id,
        &tokens,
        ip_address,
        user_agent,
        &state.forge_stores().clock,
    )
    .await?;
    Ok((tokens.access_token, tokens.refresh_token))
}

/// Injects the current Drive TTL configuration and signing key into the shared issuer.
fn issue_tokens_for_session_id(
    state: &impl SharedRuntimeState,
    public_id: &str,
    session_version: i64,
    session_id: Option<&str>,
    password_change: bool,
) -> Result<IssuedTokens> {
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    issue_tokens(
        public_id,
        session_version,
        &state.config().auth.jwt_secret,
        auth_policy,
        session_id,
        password_change,
        &state.forge_stores().time_source,
    )
}

/// Creates an unrestricted session for account `user_id` (public id `public_id`) through the
/// writer connection. The caller supplies the current validated account generation; credentials
/// are returned only after session persistence succeeds.
///
/// # Errors
/// Returns signing/configuration or persistence errors without releasing replacement credentials.
pub async fn issue_tokens_for_session(
    state: &impl SharedRuntimeState,
    user_id: i64,
    public_id: &str,
    session_version: i64,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<(String, String)> {
    let tokens = issue_tokens_for_session_id(state, public_id, session_version, None, false)?;
    persist_auth_session(
        state.writer_db(),
        user_id,
        &tokens,
        ip_address,
        user_agent,
        &state.forge_stores().clock,
    )
    .await?;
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
    let claims = match verify_token(
        state.writer_db(),
        token,
        &state.config().auth.jwt_secret,
        &state.forge_stores().time_source,
    )
    .await
    {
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
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await
}

/// The one signing domain of all local-web-session entry points.
fn token_domain() -> Result<JwtDomain> {
    JwtDomain::new("aster-drive", "aster-drive-web")
        .map_err(|_| AsterError::internal_error("invalid auth signing domain"))
}

/// The strict verifier of that domain; it accepts no clock skew.
fn token_verifier(secret: &str, time_source: &Arc<dyn TimeSource>) -> Result<JwtVerifier> {
    Ok(JwtVerifier::new(
        JwtKey::hmac(secret.as_bytes()).map_err(map_forge_auth_error)?,
        token_domain()?,
        JwtLeeway::secs::<0>(),
        time_source.clone(),
    ))
}

/// The signer of that domain.
fn token_signer(secret: &str, time_source: &Arc<dyn TimeSource>) -> Result<JwtSigner> {
    Ok(JwtSigner::new(
        JwtKey::hmac(secret.as_bytes()).map_err(map_forge_auth_error)?,
        token_domain()?,
        time_source.clone(),
        Arc::new(aster_forge_auth::RandomIdSource),
    ))
}

/// The current runtime TTLs, for both login and refresh issuance.
fn token_lifetimes(policy: RuntimeAuthPolicy) -> TokenLifetimes {
    TokenLifetimes {
        access: policy.access_token_ttl,
        refresh: policy.refresh_token_ttl,
    }
}

/// Validates either local token purpose for logout/session-identification callers, and resolves
/// its subject (the account's public id) to the account on `db`. Protected-route authentication
/// instead passes its exact expected purpose directly to the Forge verifier.
///
/// # Errors
/// Rejects old formats (an integer subject included), invalid signatures, namespace, identifiers,
/// time boundaries, or a subject no account has. No account state or permission check is
/// performed here; those remain the caller's product responsibility.
pub async fn verify_token(
    db: &DatabaseConnection,
    token: &str,
    secret: &str,
    time_source: &Arc<dyn TimeSource>,
) -> Result<Claims> {
    let verifier = token_verifier(secret, time_source)?;
    let verified = match verifier.verify(token, ForgeTokenType::Access) {
        Err(ForgeAuthError::WrongTokenType) => verifier.verify(token, ForgeTokenType::Refresh),
        other => other,
    }
    .map_err(map_forge_auth_error)?;
    product_claims(db, verified.into_claims()).await
}

/// Converts generic verified claims into Drive's typed account projection, resolving the subject
/// (the account's public id) to the internal account id on `db`. There is only one subject source
/// and one restriction source, so duplicate legacy fields cannot disagree.
async fn product_claims(db: &DatabaseConnection, claims: TokenClaims) -> Result<Claims> {
    let sub = claims.sub.to_string();
    let user_id = user_repo::find_id_by_public_id(db, &sub)
        .await?
        .ok_or_else(|| AsterError::auth_token_invalid("account unavailable"))?;
    Ok(Claims {
        sid: claims.sid.as_str().to_string(),
        sub,
        user_id,
        session_version: i64::try_from(claims.session_version.value())
            .map_err(|_| AsterError::auth_token_invalid("invalid session version"))?,
        password_change: claims.restriction == ForgeRestriction::MustChangePassword,
        jti: claims.jti.map(|id| id.as_str().to_string()),
        token_type: match claims.token_type {
            ForgeTokenType::Access => TokenType::Access,
            ForgeTokenType::Refresh => TokenType::Refresh,
        },
        exp: usize::try_from(claims.exp)
            .map_err(|_| AsterError::auth_token_invalid("invalid token expiry"))?,
    })
}

/// Stable Drive presentation boundary; mechanism diagnostics never become public error text.
fn map_forge_auth_error(error: ForgeAuthError) -> AsterError {
    match error {
        ForgeAuthError::Expired => AsterError::auth_token_expired("token expired"),
        ForgeAuthError::KeyTooShort => AsterError::internal_error(format!(
            "auth.jwt_secret must be at least {} bytes for HS256: {error}",
            aster_forge_auth::JwtAlgorithm::Hs256.minimum_key_bytes()
        )),
        ForgeAuthError::InvalidPolicy | ForgeAuthError::Encoding => {
            AsterError::internal_error("authentication policy failure")
        }
        ForgeAuthError::ResourceLimit => {
            AsterError::rate_limited("refresh request budget exhausted")
        }
        ForgeAuthError::Cancelled => {
            AsterError::internal_error("authentication runtime is closing")
        }
        _ => AsterError::auth_token_invalid("invalid token"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use sea_orm::ActiveModelTrait;

    /// The tests' time source: the system clock, as at startup.
    fn time_source() -> Arc<dyn TimeSource> {
        Arc::new(aster_forge_utils::time::SystemClock)
    }

    const SECRET: &str = "test_secret_32bytes_xxxxxxxxxxxxxxxxx";
    /// A canonical UUID v4 no account has.
    const UNKNOWN_PUBLIC_ID: &str = "7d0c6a3e-9b1f-4e2a-8c5d-1f2e3a4b5c6d";

    fn policy() -> RuntimeAuthPolicy {
        RuntimeAuthPolicy {
            cookie_secure: true,
            allow_user_registration: true,
            passkey_login_enabled: true,
            password_login_enabled: true,
            register_activation_enabled: false,
            access_token_ttl: aster_forge_auth::TokenLifetime::secs::<900>(),
            refresh_token_ttl: aster_forge_auth::TokenLifetime::secs::<604800>(),
        }
    }

    /// A migrated in-memory database with one account; returns it with the account.
    async fn account_db() -> (DatabaseConnection, user::Model) {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap()
        .writer()
        .clone();
        crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap();
        let now = SystemClock.now();
        let user = user::ActiveModel {
            username: Set("token-user".to_string()),
            email: Set("token-user@example.com".to_string()),
            password_hash: Set("unused".to_string()),
            role: Set(aster_drive_model::types::UserRole::User),
            status: Set(aster_drive_model::types::UserStatus::Active),
            session_version: Set(7),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        (db, user)
    }

    fn pair(public_id: &str, password_change: bool) -> IssuedTokens {
        issue_tokens(
            public_id,
            7,
            SECRET,
            policy(),
            Some("session-1"),
            password_change,
            &time_source(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn short_signing_keys_report_safe_configuration_diagnostics() {
        let (db, user) = account_db().await;
        let secret = "short-private-key";
        for error in [
            issue_tokens(
                &user.public_id,
                1,
                secret,
                policy(),
                Some("session-1"),
                false,
                &time_source(),
            )
            .err()
            .unwrap(),
            verify_token(&db, "invalid-token", secret, &time_source())
                .await
                .unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains("auth.jwt_secret"));
            assert!(message.contains("at least 32 bytes for HS256"));
            assert!(message.contains("key is too short"));
            assert!(!message.contains("short-private-key"));
        }
        assert!(matches!(
            map_forge_auth_error(ForgeAuthError::KeyTooShort),
            AsterError::InternalError(_)
        ));
    }

    #[tokio::test]
    async fn new_accounts_get_a_canonical_v4_public_id() {
        let (_db, user) = account_db().await;
        let parsed = uuid::Uuid::parse_str(&user.public_id).unwrap();
        assert_eq!(parsed.get_version_num(), 4);
        assert_eq!(parsed.hyphenated().to_string(), user.public_id);
    }

    #[tokio::test]
    async fn issued_pair_carries_the_public_id_and_resolves_the_account() {
        let (db, user) = account_db().await;
        let tokens = pair(&user.public_id, false);
        let verifier = JwtVerifier::new(
            JwtKey::hmac(SECRET.as_bytes()).unwrap(),
            JwtDomain::new("aster-drive", "aster-drive-web").unwrap(),
            JwtLeeway::secs::<0>(),
            time_source(),
        );
        let access = verifier
            .verify(&tokens.access_token, ForgeTokenType::Access)
            .unwrap()
            .into_claims();
        let refresh = verifier
            .verify(&tokens.refresh_token, ForgeTokenType::Refresh)
            .unwrap()
            .into_claims();
        assert_eq!(access.exp - access.iat, 900);
        assert_eq!(refresh.exp - refresh.iat, 604800);
        assert_eq!(access.sid, refresh.sid);
        assert_eq!(access.sid.as_str(), "session-1");
        assert_eq!(access.sub.to_string(), user.public_id);
        assert_eq!(refresh.sub.to_string(), user.public_id);
        assert_eq!(refresh.jti.unwrap().as_str(), tokens.refresh_jti);

        for token in [&tokens.access_token, &tokens.refresh_token] {
            let claims = verify_token(&db, token, SECRET, &time_source())
                .await
                .unwrap();
            assert_eq!(claims.user_id, user.id);
            assert_eq!(claims.sub, user.public_id);
        }
    }

    #[tokio::test]
    async fn restriction_maps_from_one_verified_source_and_purpose_cannot_cross() {
        let (db, user) = account_db().await;
        let tokens = pair(&user.public_id, true);
        let claims = verify_token(&db, &tokens.access_token, SECRET, &time_source())
            .await
            .unwrap();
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

    #[tokio::test]
    async fn a_public_id_no_account_has_is_rejected() {
        let (db, _user) = account_db().await;
        let tokens = pair(UNKNOWN_PUBLIC_ID, false);
        let error = verify_token(&db, &tokens.access_token, SECRET, &time_source())
            .await
            .unwrap_err();
        assert!(matches!(error, AsterError::AuthTokenInvalid(_)), "{error}");
    }

    #[tokio::test]
    async fn integer_subjects_from_before_the_upgrade_are_rejected() {
        use base64::Engine as _;
        let (db, user) = account_db().await;
        // A token valid in every respect but its subject: the integer account id every token
        // issued before the upgrade carries.
        let valid = pair(&user.public_id, false).access_token;
        let payload = valid.split('.').nth(1).unwrap();
        let mut claims: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap();
        claims["sub"] = serde_json::Value::String(user.id.to_string());
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        // The same claims with the public id restored verify, so only the subject differs.
        claims["sub"] = serde_json::Value::String(user.public_id.clone());
        let control = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            verify_token(&db, &control, SECRET, &time_source())
                .await
                .unwrap()
                .user_id,
            user.id
        );

        let error = verify_token(&db, &token, SECRET, &time_source())
            .await
            .unwrap_err();
        assert!(matches!(error, AsterError::AuthTokenInvalid(_)), "{error}");
    }

    #[tokio::test]
    async fn wrong_signature_is_rejected() {
        let (db, user) = account_db().await;
        assert!(
            verify_token(
                &db,
                &pair(&user.public_id, false).access_token,
                "a_different_secret_32bytes_xxxxxxxxxxx",
                &time_source(),
            )
            .await
            .is_err()
        );
    }
}
