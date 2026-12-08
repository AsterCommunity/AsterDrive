use base64::Engine as _;
use chrono::Duration;
use sea_orm::ActiveValue::Set;

use crate::db::repository::{external_auth_login_flow_repo, external_auth_provider_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::flow::{
    AuthFlowCommand, AuthFlowKind, AuthFlowState, AuthFlowTransitionError, external_login_snapshot,
    new_primary_flow, plan_transition,
};
use aster_drive_model::entities::external_auth_login_flow;
use aster_forge_crypto as hash;
use aster_forge_external_auth::{
    ExternalAuthCallback, ExternalAuthError, ExternalAuthProviderKind,
    ExternalAuthProviderRegistry, ProviderFailureClass, normalize as external_auth_normalize,
};
use aster_forge_utils::numbers::u64_to_i64;

use super::normalize::callback_redirect_uri;
use super::providers::external_auth_provider_config;
use super::resolution::{
    external_auth_claims_missing_email, resolve_existing_external_auth_identity,
    resolve_external_auth_user,
};
use super::verification::create_pending_email_verification_flow;
use super::{
    BROWSER_BINDING_SECRET_BYTES, ExternalAuthBrowserBinding, ExternalAuthCallbackOutcome,
    ExternalAuthCallbackQuery, ExternalAuthCallbackResult, ExternalAuthCallbackRoute,
    ExternalAuthPrimaryLogin, ExternalAuthRequestOrigin, ExternalAuthStartLoginResponse,
    ExternalAuthStartLoginResult, FLOW_TTL_SECS,
};

/// The product error for a provider driver failing during sign-in. The driver runs on the stored
/// provider settings, so a setting it refuses is a configuration error here, where the same
/// refusal of an administrator's draft is a validation error. Everything else maps as everywhere
/// else.
///
/// An invalid provider fails every user's sign-in until an administrator fixes it, so it is logged
/// with the provider's name. Forge's error text never holds the provider's reply or a secret.
fn sign_in_error(
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
    error: ExternalAuthError,
) -> AsterError {
    match error {
        ExternalAuthError::InvalidInput { .. } => AsterError::config_error(error.to_string()),
        other => {
            if let ExternalAuthError::Provider(failure) = &other
                && failure.class() == ProviderFailureClass::Invalid
            {
                tracing::error!(
                    provider_kind = provider_kind.as_str(),
                    provider_key,
                    error = %failure,
                    "external sign-in fails until the provider or its settings are fixed"
                );
            }
            other.into()
        }
    }
}

fn browser_binding_secret() -> String {
    let mut bytes = [0_u8; BROWSER_BINDING_SECRET_BYTES];
    let mut rng = rand::rng();
    rand::RngExt::fill(&mut rng, &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Starts an external login: validates the enabled provider, normalizes the return path,
/// asks the provider driver for the authorization URL, and persists a one-shot login flow.
///
/// The flow stores only hashed `state` and browser binding values, plus the OAuth nonce,
/// PKCE verifier and redirect URI needed for the later token exchange. The returned
/// browser binding must be carried to the callback as a cookie by the route layer.
pub async fn start_login(
    state: &impl SharedRuntimeState,
    registry: &ExternalAuthProviderRegistry,
    origin: ExternalAuthRequestOrigin,
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
    return_path: Option<&str>,
) -> Result<ExternalAuthStartLoginResult> {
    let provider_key = external_auth_normalize::normalize_provider_key(provider_key)?;
    let provider = external_auth_provider_repo::find_by_kind_key(
        state.writer_db(),
        provider_kind,
        &provider_key,
    )
    .await?
    .ok_or_else(|| {
        AsterError::record_not_found(format!(
            "external auth provider '{}:{provider_key}'",
            provider_kind.as_str()
        ))
    })?;
    if !provider.enabled {
        return Err(AsterError::auth_forbidden(
            "external auth provider is disabled",
        ));
    }

    let return_path = external_auth_normalize::normalize_return_path(
        return_path,
        super::EXTERNAL_AUTH_URL_MAX_LEN,
    )?;
    let redirect_uri = callback_redirect_uri(
        state,
        origin,
        provider.callback_mode,
        provider.provider_kind,
        &provider.key,
    )?;
    let runtime_provider = external_auth_provider_config(&provider)?;
    let auth_start = registry
        .driver_for_provider(&runtime_provider)?
        .start_authorization(&runtime_provider, &redirect_uri)
        .await
        .map_err(|error| sign_in_error(provider.provider_kind, &provider.key, error))?;
    let now = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    let ttl = u64_to_i64(FLOW_TTL_SECS, "external auth login flow ttl")?;
    let browser_binding_secret = browser_binding_secret();
    new_primary_flow(
        AuthFlowKind::ExternalLogin,
        format!(
            "external-login:{}",
            aster_forge_crypto::TokenHash::of(&auth_start.state).as_str()
        ),
        now + Duration::seconds(ttl),
        now,
    )
    .map_err(|_| AsterError::auth_invalid_credentials("external auth flow could not start"))?;
    let flow = external_auth_login_flow::ActiveModel {
        provider_id: Set(provider.id),
        state_hash: Set(aster_forge_crypto::TokenHash::of(&auth_start.state).into()),
        browser_binding_hash: Set(Some(hash::sha256_hex(browser_binding_secret.as_bytes()))),
        nonce: Set(auth_start.nonce),
        pkce_verifier: Set(auth_start.pkce_verifier),
        redirect_uri: Set(redirect_uri),
        return_path: Set(Some(return_path)),
        created_at: Set(now),
        expires_at: Set(now + Duration::seconds(ttl)),
        consumed_at: Set(None),
        ..Default::default()
    };
    external_auth_login_flow_repo::create(state.writer_db(), flow).await?;

    Ok(ExternalAuthStartLoginResult {
        response: ExternalAuthStartLoginResponse {
            authorization_url: auth_start.authorization_url,
        },
        browser_binding: ExternalAuthBrowserBinding {
            state: auth_start.state,
            secret: browser_binding_secret,
            max_age_secs: ttl,
        },
    })
}

/// Completes an external login from the OAuth provider redirect.
///
/// Validates the `state` and browser binding cookie against the stored flow hashes,
/// checks the flow state machine, then consumes the flow exactly once before exchanging
/// the authorization code at the provider. Legacy callbacks must match the flow's provider
/// kind and key. The provider settings are re-read after the external token exchange, and
/// resolution follows the provider's verified-email and auto-link policy: an existing
/// identity logs in directly, a matching verified email may require account MFA before
/// the link commits, and otherwise a pending email-verification flow is created.
pub async fn finish_callback(
    state: &impl SharedRuntimeState,
    registry: &ExternalAuthProviderRegistry,
    callback_route: ExternalAuthCallbackRoute,
    query: &ExternalAuthCallbackQuery,
    browser_binding_secret: Option<&str>,
    _ip_address: Option<&str>,
    _user_agent: Option<&str>,
) -> Result<ExternalAuthCallbackOutcome> {
    let state_value = query.state.as_deref().ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth callback missing state")
    })?;
    let browser_binding_secret = browser_binding_secret.ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth login flow is invalid or expired")
    })?;

    let state_hash = aster_forge_crypto::TokenHash::of(state_value);
    let browser_binding_hash = hash::sha256_hex(browser_binding_secret.as_bytes());
    let candidate =
        external_auth_login_flow_repo::find_active_by_state_and_browser_binding_hash(
            state.writer_db(),
            state_hash.as_str(),
            &browser_binding_hash,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
            )?,
        )
        .await?
        .ok_or_else(|| {
            AsterError::auth_invalid_credentials("external auth login flow is invalid or expired")
        })?;
    plan_transition(
        &external_login_snapshot(
            &candidate,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
            )?,
        ),
        AuthFlowCommand::Transition {
            expected_revision: external_login_snapshot(
                &candidate,
                state.forge_stores().clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
                )?,
            )
            .revision,
            to: AuthFlowState::Processing,
        },
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?,
    )
    .map_err(|error| match error {
        AuthFlowTransitionError::Expired | AuthFlowTransitionError::Terminal(_) => {
            AsterError::auth_invalid_credentials("external auth login flow is invalid or expired")
        }
        _ => AsterError::auth_invalid_credentials("external auth login flow transition is invalid"),
    })?;

    let flow =
        external_auth_login_flow_repo::consume_by_state_and_browser_binding_hash(
            state.writer_db(),
            state_hash.as_str(),
            &browser_binding_hash,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
            )?,
        )
        .await?
        .ok_or_else(|| {
            AsterError::auth_invalid_credentials("external auth login flow is invalid or expired")
        })?;
    if let Some(error) = query.error.as_deref() {
        let description = query
            .error_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(error);
        return Err(AsterError::auth_invalid_credentials(format!(
            "external auth provider returned error: {description}"
        )));
    }
    let code = query.code.as_deref().ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth callback missing code")
    })?;
    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), flow.provider_id).await?;
    if let ExternalAuthCallbackRoute::Legacy {
        provider_kind,
        provider_key,
    } = callback_route
    {
        if provider.provider_kind != provider_kind {
            return Err(AsterError::auth_invalid_credentials(
                "external auth callback provider kind does not match login flow",
            ));
        }
        let expected_key = external_auth_normalize::normalize_provider_key(&provider_key)?;
        if provider.key != expected_key {
            return Err(AsterError::auth_invalid_credentials(
                "external auth callback provider does not match login flow",
            ));
        }
    }
    if !provider.enabled {
        return Err(AsterError::auth_forbidden(
            "external auth provider is disabled",
        ));
    }
    let runtime_provider = external_auth_provider_config(&provider)?;
    let user_claims = registry
        .driver_for_provider(&runtime_provider)?
        .exchange_callback(
            &runtime_provider,
            ExternalAuthCallback {
                code: code.to_string(),
                nonce: flow.nonce,
                pkce_verifier: flow.pkce_verifier,
                redirect_uri: flow.redirect_uri.clone(),
            },
        )
        .await
        .map_err(|error| sign_in_error(provider.provider_kind, &provider.key, error))?;

    // Provider exchange is external I/O. Re-read its current settings afterwards instead of
    // authorizing a returned identity with an enabled/domain/verified-email snapshot from before
    // the exchange. Any concurrent settings change requires a fresh login rather than mixing configurations.
    let current_provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), provider.id).await?;
    match current_provider.enabled && current_provider == provider {
        true => {}
        false => {
            return Err(AsterError::auth_forbidden(
                "external auth provider changed during login",
            ));
        }
    }
    let provider = current_provider;

    if external_auth_claims_missing_email(&user_claims) {
        // Issuer + subject remains the identity. A missing email is allowed only where the
        // provider's current verified-email/domain policy permits that login explicitly.
        if let Some(resolved) = resolve_existing_external_auth_identity(
            state.writer_db(),
            &provider,
            &user_claims,
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
            )?,
        )
        .await?
        {
            return Ok(ExternalAuthCallbackOutcome::Login(
                ExternalAuthCallbackResult {
                    primary_login: ExternalAuthPrimaryLogin {
                        user: resolved.user,
                        return_path: flow.return_path.unwrap_or_else(|| "/".to_string()),
                        provider_key: provider.key,
                        issuer: user_claims.identity_namespace,
                        subject: user_claims.subject,
                        linked: resolved.linked,
                        auto_provisioned: resolved.auto_provisioned,
                        pending_link: None,
                    },
                },
            ));
        }
        if provider.provider_kind == ExternalAuthProviderKind::GitHub
            && provider.require_email_verified
        {
            return Err(AsterError::auth_forbidden(
                "GitHub provider requires a verified primary email",
            ));
        }
        let pending = create_pending_email_verification_flow(
            state,
            &provider,
            &user_claims,
            flow.return_path.clone(),
            browser_binding_secret,
            None,
        )
        .await?;
        return Ok(ExternalAuthCallbackOutcome::EmailVerificationRequired(
            pending,
        ));
    }

    let resolved = match resolve_external_auth_user(state, &provider, &user_claims).await? {
        Some(resolved) => resolved,
        None => {
            let pending = create_pending_email_verification_flow(
                state,
                &provider,
                &user_claims,
                flow.return_path.clone(),
                browser_binding_secret,
                None,
            )
            .await?;
            return Ok(ExternalAuthCallbackOutcome::EmailVerificationRequired(
                pending,
            ));
        }
    };

    let pending_link = if resolved.linked && !resolved.auto_provisioned {
        // Even verified-email automatic association must wait for this account's MFA.
        let pending = create_pending_email_verification_flow(
            state,
            &provider,
            &user_claims,
            flow.return_path.clone(),
            browser_binding_secret,
            user_claims.email.as_deref(),
        )
        .await?;
        Some(super::PendingExternalLink {
            flow_id: pending.flow_id,
            browser_pfoxum: browser_binding_secret.to_string(),
        })
    } else {
        None
    };
    Ok(ExternalAuthCallbackOutcome::Login(
        ExternalAuthCallbackResult {
            primary_login: ExternalAuthPrimaryLogin {
                user: resolved.user,
                return_path: flow.return_path.unwrap_or_else(|| "/".to_string()),
                provider_key: provider.key,
                issuer: user_claims.identity_namespace,
                subject: user_claims.subject,
                linked: resolved.linked && pending_link.is_none(),
                auto_provisioned: resolved.auto_provisioned,
                pending_link,
            },
        },
    ))
}

#[cfg(test)]
mod tests {
    use aster_forge_external_auth::{
        ExternalAuthError, ExternalAuthFieldProblem, ExternalAuthProviderKind, ProviderFailure,
        ProviderProblem, ProviderStep,
    };

    fn sign_in_error(error: ExternalAuthError) -> crate::errors::AsterError {
        super::sign_in_error(ExternalAuthProviderKind::Oidc, "example", error)
    }

    fn provider(step: ProviderStep, problem: ProviderProblem) -> ExternalAuthError {
        ExternalAuthError::Provider(ProviderFailure::new(step, problem))
    }

    #[test]
    fn sign_in_reports_a_refused_stored_provider_setting_as_configuration() {
        let error = ExternalAuthError::InvalidInput {
            field: "issuer_url",
            problem: ExternalAuthFieldProblem::Empty,
        };
        assert_eq!(sign_in_error(error).code(), "E003");
    }

    #[test]
    fn sign_in_keeps_every_other_error() {
        let cases = [
            (
                provider(ProviderStep::Discovery, ProviderProblem::Request),
                "E067",
            ),
            (
                provider(ProviderStep::TokenExchange, ProviderProblem::Request),
                "E067",
            ),
            (
                provider(ProviderStep::Discovery, ProviderProblem::InvalidResponse),
                "E068",
            ),
            (
                provider(
                    ProviderStep::Jwks,
                    ProviderProblem::MissingField { field: "keys" },
                ),
                "E068",
            ),
            (
                provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::Refused { error_code: None },
                ),
                "E010",
            ),
            (
                ExternalAuthError::InvalidStored {
                    field: "pkce_verifier",
                    problem: ExternalAuthFieldProblem::Missing,
                },
                "E002",
            ),
        ];
        for (error, code) in cases {
            assert_eq!(sign_in_error(error).code(), code);
        }
    }
}
