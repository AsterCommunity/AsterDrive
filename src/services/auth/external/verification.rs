use aster_forge_db::transaction;
use chrono::{Duration, Utc};
use sea_orm::ActiveValue::Set;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::{auth_runtime::RuntimeAuthPolicy, branding};
use crate::db::repository::{
    external_auth_email_verification_flow_repo, external_auth_provider_repo, user_repo,
};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::flow::{
    AuthFlowCommand, AuthFlowState, AuthFlowTransitionError, external_recovery_snapshot,
    plan_transition,
};
use crate::services::commit_effects::CommitEffects;
use crate::services::{mail::outbox, mail::sender, mail::template::MailTemplatePayload};
use aster_drive_model::entities::{external_auth_email_verification_flow, external_auth_provider};
use aster_forge_external_auth::normalize as external_auth_normalize;
use aster_forge_utils::numbers::u64_to_i64;

use super::normalize::normalize_email_for_external_auth;
use super::resolution::{
    ExternalAuthUserClaims, claims_with_verified_local_email, hash_random_internal_password,
    resolve_external_auth_user_with_verified_email,
};
use super::{
    EMAIL_VERIFICATION_FLOW_TTL_SECS, ExternalAuthEmailVerificationConfirmResult,
    ExternalAuthEmailVerificationStartRequest, ExternalAuthEmailVerificationStartResponse,
    ExternalAuthPrimaryLogin, PendingExternalAuthEmailVerification,
};

fn format_mail_duration_seconds(total_secs: i64) -> String {
    let total_secs = total_secs.max(1);
    let (value, unit) = if total_secs >= 86_400 && total_secs % 86_400 == 0 {
        (total_secs / 86_400, "day")
    } else if total_secs >= 3_600 && total_secs % 3_600 == 0 {
        (total_secs / 3_600, "hour")
    } else if total_secs >= 60 {
        ((total_secs + 59) / 60, "minute")
    } else {
        (total_secs, "second")
    };
    let suffix = if value == 1 { "" } else { "s" };
    format!("{value} {unit}{suffix}")
}

pub(super) async fn create_pending_email_verification_flow(
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    return_path: Option<String>,
    browser_pfoxum: &str,
    verified_email: Option<&str>,
) -> Result<PendingExternalAuthEmailVerification> {
    let flow_token = format!("oev_{}", aster_forge_utils::id::new_short_token());
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?;
    let ttl = u64_to_i64(
        EMAIL_VERIFICATION_FLOW_TTL_SECS,
        "external auth email verification flow ttl",
    )?;
    if ttl <= 0 {
        return Err(AsterError::contact_verification_invalid(
            "external recovery flow ttl must be positive",
        ));
    }
    let flow = external_auth_email_verification_flow_repo::create(
        state.writer_db(),
        external_auth_email_verification_flow::ActiveModel {
            provider_id: Set(provider.id),
            identity_namespace: Set(claims.identity_namespace.clone()),
            subject: Set(claims.subject.clone()),
            target_email: Set(verified_email.map(str::to_string)),
            display_name_snapshot: Set(claims.display_name.clone()),
            preferred_username_snapshot: Set(claims.preferred_username.clone()),
            return_path: Set(return_path.clone()),
            browser_binding_hash: Set(Some(
                external_auth_normalize::token_hash(browser_pfoxum).into(),
            )),
            flow_token_hash: Set(external_auth_normalize::token_hash(&flow_token).into()),
            verification_token_hash: Set(None),
            email_requested_at: Set(None),
            created_at: Set(now),
            expires_at: Set(now + Duration::seconds(ttl)),
            consumed_at: Set(None),
            ..Default::default()
        },
    )
    .await?;

    Ok(PendingExternalAuthEmailVerification {
        flow_id: flow.id,
        browser_pfoxum: browser_pfoxum.to_string(),
        flow_token,
        return_path: return_path.unwrap_or_else(|| "/".to_string()),
    })
}

/// Sends the verification email for a pending external auth flow.
///
/// Re-checks the browser binding and flow state, applies the provider's email domain
/// allowlist and the local registration policy, then records the target email plus token
/// hash and enqueues the mail inside one transaction.
pub async fn start_email_verification(
    state: &impl SharedRuntimeState,
    input: ExternalAuthEmailVerificationStartRequest,
    browser_proof: Option<&str>,
) -> Result<ExternalAuthEmailVerificationStartResponse> {
    let flow_token = external_auth_normalize::normalize_flow_token(&input.flow_token, 128)?;
    let email = normalize_email_for_external_auth(&input.email)?;
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?;
    let flow = external_auth_email_verification_flow_repo::find_active_by_flow_token_hash(
        state.writer_db(),
        external_auth_normalize::token_hash(&flow_token).as_str(),
        now,
    )
    .await?
    .ok_or_else(|| {
        AsterError::contact_verification_invalid("external auth email verification flow is invalid")
    })?;
    ensure_recovery_browser(&flow, browser_proof)?;
    ensure_external_recovery_can_process(&flow, now)?;
    if flow.verification_token_hash.is_some() {
        return Err(AsterError::contact_verification_invalid(
            "external auth email verification request has already been started",
        ));
    }

    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), flow.provider_id).await?;
    if !provider.enabled {
        return Err(AsterError::auth_forbidden(
            "external auth provider is disabled",
        ));
    }
    if !external_auth_normalize::email_domain_allowed(provider.allowed_domains.as_deref(), &email)?
    {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }

    match user_repo::find_by_email(state.writer_db(), &email).await? {
        Some(user) => {
            if !user.status.is_active() {
                return Err(AsterError::auth_forbidden("account is disabled"));
            }
            if user.email_verified_at.is_none() {
                return Err(AsterError::auth_forbidden(
                    "local account email is not verified",
                ));
            }
        }
        None => {
            let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
            if !auth_policy.allow_user_registration {
                return Err(auth_forbidden_with_code(
                    ApiErrorCode::AuthRegistrationDisabled,
                    "new user registration is disabled",
                ));
            }
        }
    }

    let verification_token = sender::build_verification_token();
    let verification_token_hash = external_auth_normalize::token_hash(&verification_token);
    let provider_name = provider.display_name.clone();
    let site_name = branding::title_or_default(state.runtime_config());
    let expires_in = format_mail_duration_seconds((flow.expires_at - now).num_seconds());
    let txn = transaction::begin(state.writer_db()).await?;
    let result = async {
        external_auth_email_verification_flow_repo::update_email_request(
            &txn,
            flow,
            &email,
            verification_token_hash.as_str(),
            now,
        )
        .await?
        .then_some(())
        .ok_or_else(|| {
            AsterError::contact_verification_invalid(
                "external auth email verification request has already been started",
            )
        })?;
        outbox::enqueue(
            &state.forge_stores().mail_outbox,
            &txn,
            &email,
            None,
            MailTemplatePayload::external_auth_email_verification(
                &email,
                &verification_token,
                &provider_name,
                &site_name,
                &expires_in,
            ),
        )
        .await?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            transaction::commit(txn).await?;
            Ok(ExternalAuthEmailVerificationStartResponse {
                message: "external auth email verification email sent".to_string(),
            })
        }
        Err(error) => Err(error),
    }
}

/// Confirms the emailed verification token and finishes the external login.
///
/// The browser proof must match the hash stored for the token's flow, so a stolen link
/// alone is not enough. If the email matches an active verified local account, the login
/// returns with a pending link; otherwise the flow is consumed exactly once inside a
/// transaction that links or auto-provisions the external identity, assigning a random
/// internal password to newly created accounts.
pub async fn confirm_email_verification(
    state: &impl SharedRuntimeState,
    token: &str,
    browser_proofs: &std::collections::HashMap<String, String>,
    _ip_address: Option<&str>,
    _user_agent: Option<&str>,
) -> Result<ExternalAuthEmailVerificationConfirmResult> {
    let token = token.trim();
    if token.is_empty() {
        return Err(AsterError::contact_verification_invalid(
            "external auth email verification token is missing",
        ));
    }
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?;
    let flow = external_auth_email_verification_flow_repo::find_active_by_verification_token_hash(
        state.writer_db(),
        external_auth_normalize::token_hash(token).as_str(),
        now,
    )
    .await?
    .ok_or_else(|| {
        AsterError::contact_verification_invalid("external auth email verification link is invalid")
    })?;
    // Cookie names and extraction belong to the HTTP adapter. The service accepts proofs
    // indexed only by the persisted flow identity, so transport cannot broaden a binding.
    let browser_proof = browser_proofs
        .get(&flow.flow_token_hash)
        .map(String::as_str);
    ensure_recovery_browser(&flow, browser_proof)?;
    ensure_external_recovery_can_process(&flow, now)?;
    let email = flow.target_email.clone().ok_or_else(|| {
        AsterError::contact_verification_invalid(
            "external auth email verification target is missing",
        )
    })?;
    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), flow.provider_id).await?;
    if !provider.enabled {
        return Err(AsterError::auth_forbidden(
            "external auth provider is disabled",
        ));
    }

    if let Some(user) = user_repo::find_by_email(state.writer_db(), &email).await? {
        if !user.status.is_active() || user.email_verified_at.is_none() {
            return Err(AsterError::auth_forbidden(
                "local account is not eligible for recovery",
            ));
        }
        return Ok(ExternalAuthEmailVerificationConfirmResult {
            primary_login: ExternalAuthPrimaryLogin {
                user,
                return_path: flow.return_path.clone().unwrap_or_else(|| "/".to_string()),
                provider_key: provider.key,
                issuer: flow.identity_namespace.clone(),
                subject: flow.subject.clone(),
                linked: false,
                auto_provisioned: false,
                pending_link: Some(super::PendingExternalLink {
                    flow_id: flow.id,
                    browser_pfoxum: browser_proof.unwrap_or_default().to_string(),
                }),
            },
        });
    }
    let claims = claims_with_verified_local_email(&flow, &email);
    let new_user_password_hash = hash_random_internal_password(state).await?;
    let resolved = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let provider = external_auth_provider_repo::lock_by_id(txn, provider.id).await?;
            if !provider.enabled {
                return Err(AsterError::auth_forbidden(
                    "external auth provider is disabled",
                ));
            }
            let consumed = external_auth_email_verification_flow_repo::mark_consumed_if_unused(
                txn,
                flow.id,
                state.forge_stores().clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
                )?,
            )
            .await?;
            if !consumed {
                return Err(AsterError::contact_verification_invalid(
                    "external auth email verification link has already been used",
                ));
            }
            let resolved = resolve_external_auth_user_with_verified_email(
                txn,
                state,
                &provider,
                &claims,
                &new_user_password_hash,
                now,
            )
            .await?;
            if resolved.auto_provisioned && resolved.user.policy_group_id.is_some() {
                effects.publish_user_policy_group(
                    resolved.user.id,
                    resolved.user.policy_group_id,
                    "external_email_verification",
                );
            }
            Ok::<_, AsterError>(resolved)
        },
    )
    .await?;
    Ok(ExternalAuthEmailVerificationConfirmResult {
        primary_login: ExternalAuthPrimaryLogin {
            user: resolved.user,
            return_path: flow.return_path.unwrap_or_else(|| "/".to_string()),
            provider_key: provider.key,
            issuer: claims.identity_namespace,
            subject: claims.subject,
            linked: resolved.linked,
            auto_provisioned: resolved.auto_provisioned,
            pending_link: None,
        },
    })
}

fn ensure_external_recovery_can_process(
    flow: &external_auth_email_verification_flow::Model,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    plan_transition(
        &external_recovery_snapshot(flow, now),
        AuthFlowCommand::Transition {
            expected_revision: external_recovery_snapshot(flow, now).revision,
            to: AuthFlowState::Processing,
        },
        now,
    )
    .map(|_| ())
    .map_err(|error| match error {
        AuthFlowTransitionError::Expired => AsterError::contact_verification_expired(
            "external auth email verification flow has expired",
        ),
        AuthFlowTransitionError::Terminal(_) => AsterError::contact_verification_invalid(
            "external auth email verification flow has already been used",
        ),
        _ => AsterError::contact_verification_invalid(
            "external auth email verification flow transition is invalid",
        ),
    })
}

/// Recovery tokens are URL capabilities, not proof of browser continuity. Legacy unbound rows
/// fail closed and cannot mail, link identities or issue sessions. Compare only the stored hash.
pub(super) fn ensure_recovery_browser(
    flow: &external_auth_email_verification_flow::Model,
    proof: Option<&str>,
) -> Result<()> {
    match (flow.browser_binding_hash.as_deref(), proof) {
        (Some(expected), Some(proof)) if external_auth_normalize::token_hash(proof) == expected => {
            Ok(())
        }
        _ => Err(AsterError::contact_verification_invalid(
            "external recovery requires its initiating browser",
        )),
    }
}

/// The final full-authentication transaction owns the identity change. It holds the account and
/// flow guards, rechecks provider/domain/identity ownership and consumes the flow exactly once.
/// Errors roll back factor consumption and session creation in the caller's transaction too.
pub(crate) async fn complete_pending_link(
    audit_logs: &aster_forge_audit::AuditLogStore,
    db: &impl aster_forge_db::transaction::InTransaction,
    pending: &super::PendingExternalLink,
    user: &aster_drive_model::entities::user::Model,
    audit_info: &crate::services::ops::audit::AuditRequestInfo,
) -> Result<()> {
    let flow = external_auth_email_verification_flow_repo::lock_by_id(db, pending.flow_id)
        .await?
        .ok_or_else(|| {
            AsterError::contact_verification_invalid("external recovery flow unavailable")
        })?;
    ensure_recovery_browser(&flow, Some(&pending.browser_pfoxum))?;
    ensure_external_recovery_can_process(&flow, Utc::now())?;
    let provider = external_auth_provider_repo::lock_by_id(db, flow.provider_id).await?;
    if !provider.enabled {
        return Err(AsterError::auth_forbidden(
            "external auth provider is disabled",
        ));
    }
    if !external_auth_normalize::email_domain_allowed(
        provider.allowed_domains.as_deref(),
        &user.email,
    )? {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }
    let claims = match flow.target_email.as_deref() {
        Some(email) => {
            if user.email != email
                || user.email_verified_at.is_none()
                || !external_auth_normalize::email_domain_allowed(
                    provider.allowed_domains.as_deref(),
                    email,
                )?
            {
                return Err(AsterError::auth_forbidden(
                    "external recovery email or policy changed",
                ));
            }
            claims_with_verified_local_email(&flow, email)
        }
        None => super::resolution::claims_without_provider_email(&flow),
    };
    let resolved = super::resolution::link_external_auth_identity_to_authenticated_user(
        db,
        &provider,
        &claims,
        user.clone(),
        Utc::now(),
    )
    .await?;
    if resolved.linked {
        // A pending first-factor flow is not a completed link. Persist the security event only
        // with the identity/session transaction, so cancellation and rollback leave no false audit.
        let ctx = crate::services::ops::audit::AuditContext {
            user_id: user.id,
            ip_address: audit_info.ip_address.clone(),
            user_agent: audit_info.user_agent.clone(),
        };
        crate::services::ops::audit::record_in(
            audit_logs,
            db,
            crate::services::ops::audit::AuditLogInput {
                ctx: &ctx,
                action: aster_drive_model::types::AuditAction::UserExternalAuthLink,
                entity_type: crate::services::ops::audit::AuditEntityType::ExternalAuthIdentity,
                entity_id: None,
                entity_name: Some(&provider.key),
            },
            Some(serde_json::json!({
                "provider_key": provider.key,
                "issuer": flow.identity_namespace,
                "subject": flow.subject,
                "linked": true,
                "auto_provisioned": false,
            })),
        )
        .await?;
    }
    match external_auth_email_verification_flow_repo::mark_consumed_if_unused(
        db,
        flow.id,
        chrono::Utc::now(),
    )
    .await?
    {
        true => Ok(()),
        false => Err(AsterError::contact_verification_invalid(
            "external recovery already consumed",
        )),
    }
}
