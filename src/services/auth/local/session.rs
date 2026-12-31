//! Browser sessions on Forge's `Sessions`/`BrowserSessions`: authentication, refresh, sign-out,
//! the device list and revocations. Drive's per-session extras (client address, user agent, last
//! activity) live in `auth_session_extras`, keyed by Forge's `sid` with `ON DELETE CASCADE`.

use actix_web::HttpRequest;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::AccountLock;
use aster_forge_auth::accounts::lifecycle::AdminChange;
use aster_forge_auth::browser::{BrowserAuth, BrowserRefresh, SignOut};
use aster_forge_auth::cookies::CookieIntent;
use aster_forge_auth::flows::AdminOutcome;
use aster_forge_auth::sessions::{
    Actor, AdminLock, IssuedSession, LiveRequest, Recency, RefreshRefusal, Revocation,
    SessionCredential, SessionLock, SessionProof, SessionProofError,
};
use aster_forge_auth::tokens::{Restriction, TokenLifetimes};
use aster_forge_auth::{AccountId, SessionId};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::{with_transaction, with_transaction_effects};
use aster_forge_middleware::browser::BrowserHeaders;
use sea_orm::IntoActiveModel;

use super::context::{browser, refusal_error};
use super::{
    AuthSessionInfo, AuthSnapshot, Claims, UserAuditInfo, auth_user_info_for_account,
    user_audit_info_from_account,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{account_profile_repo, auth_session_extra_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::kernel::{map_flow_error, token_lifetimes};
use crate::services::commit_effects::CommitEffects;
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use aster_drive_model::types::{TokenType, UserRole, UserStatus};

/// Which kind of session delivery a freshly issued session takes.
pub enum SessionDelivery {
    /// Browser cookies, from the request's checked source.
    Browser(aster_forge_auth::browser::SourceChecked),
    /// Tokens in the response body for a Bearer client.
    Bearer,
}

/// Session state carried by a token pair and `/auth/me`: a full session or a restricted session
/// that may only finish one step first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AuthTokenStatus {
    /// Full access session.
    Authenticated,
    /// Restricted session whose user must change the password first.
    PasswordChangeRequired,
    /// Restricted session whose user must finish the access review opened by a password
    /// reset first.
    AccessReviewRequired,
}

impl AuthTokenStatus {
    /// The status of a session with `restriction`.
    #[must_use]
    pub const fn of(restriction: Restriction) -> Self {
        match restriction {
            Restriction::None => Self::Authenticated,
            Restriction::MustChangePassword => Self::PasswordChangeRequired,
            Restriction::ReviewAccess => Self::AccessReviewRequired,
        }
    }
}

/// A completed sign-in or refresh whose session was issued by Forge.
#[derive(Debug)]
pub struct PanelSession {
    cookies: Vec<CookieIntent>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: u64,
    account_id: i64,
    username: String,
    restriction: Restriction,
    session_id: String,
}

impl PanelSession {
    /// Wraps an issued session into the delivery the request asked for.
    pub(crate) fn issue<S: SharedRuntimeState>(
        state: &S,
        delivery: SessionDelivery,
        issued: IssuedSession,
        lifetimes: TokenLifetimes,
    ) -> Result<Self> {
        let session_id = issued.session().as_str().to_owned();
        let account_id = issued.account().get();
        let username = issued.username().to_owned();
        let restriction = issued.restriction();
        match delivery {
            SessionDelivery::Browser(checked) => {
                let answered = browser(state).issue(checked, issued)?;
                Ok(Self {
                    cookies: answered.cookies,
                    access_token: None,
                    refresh_token: None,
                    expires_in: lifetimes.access.as_secs(),
                    account_id: answered.answer.account().get(),
                    username: answered.answer.username().to_owned(),
                    restriction: answered.answer.restriction(),
                    session_id: answered.answer.session().as_str().to_owned(),
                })
            }
            SessionDelivery::Bearer => {
                let tokens = issued.into_tokens();
                Ok(Self {
                    cookies: Vec::new(),
                    access_token: Some(tokens.access_token),
                    refresh_token: Some(tokens.refresh_token),
                    expires_in: lifetimes.access.as_secs(),
                    account_id,
                    username,
                    restriction,
                    session_id,
                })
            }
        }
    }

    /// A rotated browser session's answer (cookies from `BrowserSessions::refresh`).
    pub(crate) fn rotated(
        session: aster_forge_auth::browser::BrowserSession,
        cookies: Vec<CookieIntent>,
        lifetimes: TokenLifetimes,
        extra_cookies: Vec<CookieIntent>,
    ) -> Self {
        let mut all = cookies;
        all.extend(extra_cookies);
        Self {
            cookies: all,
            access_token: None,
            refresh_token: None,
            expires_in: lifetimes.access.as_secs(),
            account_id: session.account().get(),
            username: session.username().to_owned(),
            restriction: session.restriction(),
            session_id: session.session().as_str().to_owned(),
        }
    }

    /// Appends clearing cookies (a consumed pending sign-in, say) to the session's answer.
    pub(crate) fn push_cookies(&mut self, extra: Vec<CookieIntent>) {
        self.cookies.extend(extra);
    }

    /// The cookies to set on the response.
    #[must_use]
    pub fn cookies(&self) -> &[CookieIntent] {
        &self.cookies
    }

    /// The access token for a Bearer client, if any.
    #[must_use]
    pub fn access_token(&self) -> Option<&str> {
        self.access_token.as_deref()
    }

    /// The refresh token for a Bearer client, if any.
    #[must_use]
    pub fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_deref()
    }

    /// Access token lifetime in seconds.
    #[must_use]
    pub const fn expires_in(&self) -> u64 {
        self.expires_in
    }

    /// Account id of the session.
    #[must_use]
    pub const fn account_id(&self) -> i64 {
        self.account_id
    }

    /// Account username at issuance.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Session restriction.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        self.restriction
    }

    /// The session status clients receive on token and `/auth/me` responses.
    #[must_use]
    pub const fn auth_token_status(&self) -> AuthTokenStatus {
        AuthTokenStatus::of(self.restriction)
    }

    /// The issued session id.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Whether the client must change its password before further use.
    #[must_use]
    pub const fn password_change_required(&self) -> bool {
        matches!(self.restriction, Restriction::MustChangePassword)
    }
}

/// What a browser refresh did.
pub enum PanelRefresh {
    /// The session's new pair in the answer's cookies.
    Rotated(PanelSession),
    /// Refused: clear the cookies and answer 401.
    Refused {
        /// Cookies that clear the browser's session.
        cleared: Vec<CookieIntent>,
        /// Why Forge refused; mapped to the response error by the route.
        reason: RefreshRefusal,
    },
}

/// What a browser sign-out did.
pub struct PanelSignOut {
    /// Whether a live session was revoked.
    pub revoked: bool,
    /// Cookies that clear the browser's session.
    pub cookies: Vec<CookieIntent>,
}

fn map_account_store_error(error: aster_forge_auth::accounts::AccountStoreError) -> AsterError {
    AsterError::from(error)
}

/// Maps a restricted session to Drive's error code for the restriction in force, so the
/// session learns which step it must finish before the operation is allowed.
pub(crate) fn restriction_error(restriction: Restriction, message: &str) -> AsterError {
    match restriction {
        Restriction::MustChangePassword => {
            auth_forbidden_with_code(ApiErrorCode::AuthPasswordChangeRequired, message)
        }
        Restriction::ReviewAccess => {
            auth_forbidden_with_code(ApiErrorCode::AuthAccessReviewPending, message)
        }
        Restriction::None => {
            AsterError::internal_error("a restricted-session check refused an unrestricted session")
        }
    }
}

/// Maps a refused session proof to the error code of the restriction in force.
pub(crate) fn session_proof_error(error: SessionProofError, message: &str) -> AsterError {
    let SessionProofError::Restricted(restriction) = error;
    restriction_error(restriction, message)
}

/// Loads the account and product profile for `account` into Drive's full info projection.
pub async fn auth_user_info<S: SharedRuntimeState>(
    state: &S,
    account: &aster_forge_auth::accounts::Account,
) -> Result<super::AuthUserInfo> {
    let profile = account_profile_repo::find_by_id(state.writer_db(), account.id().get()).await?;
    Ok(auth_user_info_for_account(account, profile.as_ref()))
}

fn snapshot_of(
    account: &aster_forge_auth::accounts::Account,
    profile: Option<&aster_drive_model::entities::account_profile::Model>,
) -> AuthSnapshot {
    AuthSnapshot {
        status: match account.status() {
            aster_forge_auth::accounts::AccountStatus::Active => UserStatus::Active,
            aster_forge_auth::accounts::AccountStatus::Disabled => UserStatus::Disabled,
        },
        role: profile.map_or(UserRole::User, |profile| profile.role),
        session_version: i64::try_from(account.session_version().value()).unwrap_or(i64::MAX),
        must_change_password: account.must_change_password(),
    }
}

/// Reads the current authorization projection from the writer for security decisions.
pub async fn get_current_auth_snapshot<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
) -> Result<AuthSnapshot> {
    let account = state
        .account_kernel()
        .accounts()
        .find_in(state.writer_db(), AccountId::new(user_id))
        .await
        .map_err(map_account_store_error)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{user_id}")))?;
    let profile = account_profile_repo::find_by_id(state.writer_db(), user_id).await?;
    Ok(snapshot_of(&account, profile.as_ref()))
}

fn claims_from_live(
    live: &LiveRequest,
    now: i64,
    exp: i64,
    iat: i64,
    jti: Option<String>,
) -> Claims {
    let account = live.account();
    Claims {
        sid: live.session().as_str().to_owned(),
        sub: account.public_id().to_string(),
        user_id: account.id().get(),
        session_version: i64::try_from(account.session_version().value()).unwrap_or(i64::MAX),
        password_change: live.restriction() != Restriction::None,
        jti,
        token_type: TokenType::Access,
        exp: usize::try_from(exp.max(now)).unwrap_or(usize::MAX),
        iat: usize::try_from(iat.max(0)).unwrap_or(0),
    }
}

async fn snapshot_for_live<S: SharedRuntimeState>(
    state: &S,
    live: &LiveRequest,
) -> Result<AuthSnapshot> {
    let account = live.account();
    let profile = account_profile_repo::find_by_id(state.writer_db(), account.id().get()).await?;
    Ok(snapshot_of(account, profile.as_ref()))
}

/// Builds Drive's route-facing claims and snapshot from Forge's live session for the middleware.
pub async fn authenticate_live<S: SharedRuntimeState>(
    state: &S,
    live: &LiveRequest,
) -> Result<(Claims, AuthSnapshot)> {
    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(|error| AsterError::internal_error(error.to_string()))?
        .timestamp();
    let policy =
        crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    let exp = now.saturating_add(i64::try_from(policy.access_token_ttl_secs).unwrap_or(i64::MAX));
    let claims = claims_from_live(live, now, exp, now, None);
    let snapshot = snapshot_for_live(state, live).await?;
    Ok((claims, snapshot))
}

/// Authenticates an access token directly against Forge's session store.
pub async fn authenticate_access_token<S: SharedRuntimeState>(
    state: &S,
    token: &str,
) -> Result<(Claims, AuthSnapshot)> {
    let kernel = state.account_kernel();
    let live = kernel
        .sessions()
        .live(token)
        .await
        .map_err(map_account_store_error)?
        .ok_or_else(|| AsterError::auth_token_invalid("session unavailable"))?;
    let token_claims = kernel
        .access_token_claims(token)
        .ok_or_else(|| AsterError::auth_token_invalid("invalid token"))?;
    let claims = claims_from_live(
        &live,
        token_claims.iat,
        token_claims.exp,
        token_claims.iat,
        token_claims.jti.as_ref().map(|jti| jti.as_str().to_owned()),
    );
    let snapshot = snapshot_for_live(state, &live).await?;
    Ok((claims, snapshot))
}

/// Resolves the request's live session through Forge's browser transport.
///
/// # Errors
///
/// A refused cookie request's CSRF/source error, or `auth_token_invalid` without a live session.
pub async fn current_live<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<LiveRequest> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    match browser(state)
        .authenticate(&headers.request())
        .await
        .map_err(map_account_store_error)?
    {
        BrowserAuth::Cookie(live) | BrowserAuth::Bearer(live) => Ok(live),
        BrowserAuth::Anonymous => Err(AsterError::auth_token_invalid("no live session")),
        BrowserAuth::Refused(refusal) => Err(refusal_error(refusal)),
    }
}

/// Authenticates the request's live session and returns the proof of an unrestricted session.
///
/// # Errors
///
/// `auth_token_invalid` without a live session, the browser transport's CSRF/source refusal, and
/// the restriction error for a restricted session.
pub async fn current_session_proof<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<SessionProof> {
    let live = current_live(state, req).await?;
    SessionProof::new(&live)
        .map_err(|error| session_proof_error(error, "a restricted session cannot continue"))
}

/// Lists live browser sessions, newest first, enriched with Drive's extras.
pub async fn list_auth_sessions<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    current_session_id: Option<&str>,
) -> Result<Vec<AuthSessionInfo>> {
    let sessions = state
        .account_kernel()
        .sessions()
        .list_in(state.writer_db(), AccountId::new(user_id))
        .await
        .map_err(map_account_store_error)?
        .into_iter()
        .filter(|session| session.credential == SessionCredential::Browser)
        .collect::<Vec<_>>();
    let ids: Vec<String> = sessions
        .iter()
        .map(|session| session.session.as_str().to_owned())
        .collect();
    let mut extras = auth_session_extra_repo::find_by_session_ids(state.writer_db(), &ids).await?;
    Ok(sessions
        .into_iter()
        .map(|session| {
            let id = session.session.as_str().to_owned();
            let extra = extras.remove(&id);
            AuthSessionInfo {
                is_current: current_session_id.is_some_and(|current| current == id),
                ip_address: extra.as_ref().and_then(|extra| extra.ip_address.clone()),
                user_agent: extra.as_ref().and_then(|extra| extra.user_agent.clone()),
                last_seen_at: extra
                    .as_ref()
                    .map_or(session.signed_in_at, |extra| extra.last_seen_at),
                created_at: session.created_at,
                expires_at: session.refresh_expires_at,
                id,
            }
        })
        .collect())
}

fn not_found_session(session_id: &str) -> AsterError {
    AsterError::record_not_found(format!("auth session '{session_id}'"))
}

/// Revokes one session of `user_id` under the account's lock. Returns whether it was the
/// caller's current session.
pub async fn revoke_auth_session<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    session_id: &str,
    current_session_id: Option<&str>,
) -> Result<bool> {
    let target = SessionId::new(session_id).map_err(|_| not_found_session(session_id))?;
    let kernel = state.account_kernel();
    let revocation = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Revocation> {
            let AccountLock::Held(held) = kernel
                .accounts()
                .lock(auth, AccountId::new(user_id))
                .await
                .map_err(map_account_store_error)?
            else {
                return Err(not_found_session(session_id));
            };
            kernel
                .sessions()
                .revoke_in(&held, &target)
                .await
                .map_err(map_account_store_error)
        },
    )
    .await?;
    if revocation == Revocation::NotLive {
        return Err(not_found_session(session_id));
    }
    Ok(current_session_id.is_some_and(|current| current == session_id))
}

/// Revokes every other browser session of the signed-in request, under its session proof.
pub async fn revoke_other_sessions_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<u64> {
    let live = current_live(state, req).await?;
    let proof = SessionProof::new(&live).map_err(|error| {
        session_proof_error(error, "a restricted session cannot revoke other sessions")
    })?;
    let kernel = state.account_kernel();
    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<u64> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await
                .map_err(map_account_store_error)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            kernel
                .sessions()
                .revoke_others_in(&held)
                .await
                .map_err(map_account_store_error)
        },
    )
    .await
}

/// Revokes one session of the signed-in request and reports whether it was the current one.
pub async fn revoke_session_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    session_id: &str,
) -> Result<bool> {
    let live = current_live(state, req).await?;
    let proof = SessionProof::new(&live).map_err(|error| {
        session_proof_error(error, "a restricted session cannot revoke sessions")
    })?;
    let target = SessionId::new(session_id).map_err(|_| not_found_session(session_id))?;
    let kernel = state.account_kernel();
    let revocation = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Revocation> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await
                .map_err(map_account_store_error)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            kernel
                .sessions()
                .revoke_in(held.held(), &target)
                .await
                .map_err(map_account_store_error)
        },
    )
    .await?;
    if revocation == Revocation::NotLive {
        return Err(not_found_session(session_id));
    }
    Ok(session_id == live.session().as_str())
}

/// Revokes every other session of `user_id` given the current session id (service/test helper).
pub async fn revoke_other_auth_sessions<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    current_session_id: &str,
) -> Result<u64> {
    let kernel = state.account_kernel();
    let target = AccountId::new(user_id);
    let removed = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<u64> {
            let AccountLock::Held(held) = kernel
                .accounts()
                .lock(auth, target)
                .await
                .map_err(map_account_store_error)?
            else {
                return Err(AsterError::auth_token_invalid("missing current session"));
            };
            // Revoke every live browser session except this one by revoking each live row other
            // than the current id; `revoke_others_in` needs a HeldSession, which service-level
            // callers without a request cannot make. The route path uses
            // `revoke_other_sessions_for_request` and `revoke_others_in`.
            let sessions = kernel
                .sessions()
                .list_in(&held.auth().transaction(), target)
                .await
                .map_err(map_account_store_error)?;
            let mut removed = 0_u64;
            for session in sessions {
                if session.credential != SessionCredential::Browser
                    || session.session.as_str() == current_session_id
                {
                    continue;
                }
                if kernel
                    .sessions()
                    .revoke_in(&held, &session.session)
                    .await
                    .map_err(map_account_store_error)?
                    == Revocation::Revoked
                {
                    removed = removed.saturating_add(1);
                }
            }
            Ok(removed)
        },
    )
    .await?;
    Ok(removed)
}

/// Bumps the account's session version and ends every live session ("sign out everywhere").
pub async fn revoke_user_sessions<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
) -> Result<UserAuditInfo> {
    revoke_user_sessions_with_context(
        state,
        user_id,
        &AuditRequestInfo {
            ip_address: None,
            user_agent: None,
        },
    )
    .await
}

/// Ends every live session of `user_id` through Forge's administration flow,
/// writing its `AdminRevokeUserSessions` audit entry in the transaction.
pub async fn revoke_user_sessions_with_context<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    context: &AuditRequestInfo,
) -> Result<UserAuditInfo> {
    let kernel = state.account_kernel();
    let changes = [AdminChange::EndSessions];
    let (refused, account) = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        CommitEffects::new(state),
        async |auth, effects| -> Result<(bool, Option<aster_forge_auth::accounts::Account>)> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(user_id), Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            let account = held.target().clone();
            let administered = kernel
                .flows()
                .administer_in(held, &changes, context, effects.mail_wake())
                .await
                .map_err(map_flow_error)?;
            match administered.outcome() {
                AdminOutcome::Done | AdminOutcome::NothingToDo => Ok((false, Some(account))),
                AdminOutcome::Refused => Ok((true, None)),
                other @ AdminOutcome::UsernameTaken
                | other @ AdminOutcome::EmailTaken
                | other @ AdminOutcome::AwaitsActivation => Err(AsterError::validation_error(
                    format!("session revocation refused: {}", other.as_str()),
                )),
            }
        },
    )
    .await?;
    if refused {
        return Err(AsterError::validation_error("session revocation refused"));
    }
    let account =
        account.ok_or_else(|| AsterError::internal_error("revoked account was not loaded"))?;
    if let Some(mut profile) = account_profile_repo::find_by_id(state.writer_db(), user_id).await? {
        profile.updated_at = state
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(|error| AsterError::internal_error(error.to_string()))?;
        account_profile_repo::update(state.writer_db(), profile.into_active_model()).await?;
    }
    Ok(user_audit_info_from_account(&account))
}

/// Rotates the browser session of `req`'s refresh cookie through Forge's browser transport.
pub async fn refresh_browser<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<PanelRefresh> {
    let lifetimes = token_lifetimes(state.runtime_config())?;
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    let answered = browser(state)
        .refresh(&headers.request(), lifetimes)
        .await
        .map_err(map_account_store_error)?;
    match answered.answer {
        BrowserRefresh::Rotated(session) => {
            let session_id = session.session().as_str().to_owned();
            let client = super::context::RequestClient::of(req)?;
            let now = state
                .clock()
                .now_unlocked(WaitBound::NoLock)
                .map_err(|error| AsterError::internal_error(error.to_string()))?;
            auth_session_extra_repo::upsert(
                state.writer_db(),
                &session_id,
                Some(&client.ip_text()),
                client.user_agent.as_deref(),
                now,
            )
            .await?;
            Ok(PanelRefresh::Rotated(PanelSession::rotated(
                session,
                answered.cookies,
                lifetimes,
                Vec::new(),
            )))
        }
        BrowserRefresh::Refused(reason) => Ok(PanelRefresh::Refused {
            cleared: answered.cookies,
            reason,
        }),
        BrowserRefresh::Rejected(refusal) => Err(refusal_error(refusal)),
    }
}

/// Signs the browser out through Forge, auditing a revoked live session.
pub async fn sign_out_browser<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<PanelSignOut> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    let answered = browser(state)
        .sign_out(&headers.request())
        .await
        .map_err(map_account_store_error)?;
    let revoked = match answered.answer {
        SignOut::Revoked { account, username } => {
            let ctx = AuditContext::from_request(
                req,
                &Claims {
                    sid: String::new(),
                    sub: String::new(),
                    user_id: account.get(),
                    session_version: 0,
                    password_change: false,
                    jti: None,
                    token_type: TokenType::Access,
                    exp: 0,
                    iat: 0,
                },
            );
            audit::log(
                state,
                &ctx,
                audit::AuditAction::UserLogout,
                audit::AuditEntityType::AuthSession,
                None,
                Some(username.as_str()),
                None,
            )
            .await;
            true
        }
        SignOut::NothingLive => false,
        SignOut::Rejected(refusal) => return Err(refusal_error(refusal)),
    };
    Ok(PanelSignOut {
        revoked,
        cookies: answered.cookies,
    })
}

/// Finishes the access review a password reset opened, for the session `req` carries: every
/// other session of the account ends and this session goes on with a new pair.
pub async fn finish_access_review_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    delivery: SessionDelivery,
    context: &crate::services::ops::audit::AuditRequestInfo,
) -> Result<PanelSession> {
    use aster_forge_auth::flows::AccessReviewFinish;
    use aster_forge_auth::sessions::AccessReviewProof;

    let live = current_live(state, req).await?;
    let proof = AccessReviewProof::new(&live).map_err(|error| {
        session_proof_error(error, "this session is not restricted to an access review")
    })?;
    let lifetimes = token_lifetimes(state.runtime_config())?;
    let kernel = state.account_kernel();
    match kernel
        .flows()
        .finish_access_review(kernel.sessions(), &proof, lifetimes, context)
        .await
        .map_err(map_flow_error)?
    {
        AccessReviewFinish::Finished(issued) => {
            PanelSession::issue(state, delivery, issued, lifetimes)
        }
        AccessReviewFinish::NothingToDo => Err(AsterError::conflict("no access review is due")
            .with_api_error_code(ApiErrorCode::AuthAccessReviewNotDue)),
        AccessReviewFinish::SignInAgain => Err(crate::errors::auth_sign_in_again(
            "sign in again to finish the access review",
        )),
    }
}

/// Writes a session extras row for a newly issued session inside its transaction.
pub(crate) async fn record_session_extras<C: sea_orm::ConnectionTrait>(
    db: &C,
    session_id: &str,
    client: &super::context::RequestClient,
    last_seen_at: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    auth_session_extra_repo::upsert(
        db,
        session_id,
        Some(&client.ip_text()),
        client.user_agent.as_deref(),
        last_seen_at,
    )
    .await?;
    Ok(())
}
