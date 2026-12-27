//! The external sign-in mail step on Forge's external flows: request the mailed link and confirm
//! it in the browser that started the sign-in.

use aster_forge_api::PageLimit;
use aster_forge_auth::AccountId;
use aster_forge_auth::cookies::{Answered, CookieHeaders};
use aster_forge_auth::external::sign_in::{
    MailStepConfirmation, MailStepRejection, MailStepRequest, PendingLink,
};
use aster_forge_utils::url::RequestOrigin;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::AuditRequestInfo;

use super::login::load_user_model;
use super::{
    ExternalAuthEmailConfirmOutcome, ExternalAuthEmailVerificationConfirmRequest,
    ExternalAuthEmailVerificationStartRequest, ExternalAuthEmailVerificationStartResponse,
    ExternalAuthSignedInWithoutProof,
};
use crate::services::auth::kernel::map_external_flow_error;

/// Queues the mail-step link confirming `email` for the pending sign-in `pending`, started in the
/// browser whose `cookies` the request carries.
pub async fn start_email_verification(
    state: &PrimaryAppState,
    input: ExternalAuthEmailVerificationStartRequest,
    cookies: CookieHeaders<'_>,
    request_origin: &RequestOrigin,
    audit_info: &AuditRequestInfo,
) -> Result<Answered<Result<ExternalAuthEmailVerificationStartResponse>>> {
    let link = match PendingLink::parse(input.pending.trim()) {
        Some(link) => link,
        None => {
            return Ok(Answered {
                answer: Err(start_again()),
                cookies: Vec::new(),
            });
        }
    };
    let requested = state
        .account_kernel()
        .external()
        .request_email_verification(
            &link,
            cookies,
            input.email.trim(),
            request_origin,
            audit_info,
        )
        .await
        .map_err(map_external_flow_error)?;
    let answer = match requested.answer {
        MailStepRequest::Sent => Ok(ExternalAuthEmailVerificationStartResponse {
            message: "external auth email verification email sent".to_string(),
        }),
        MailStepRequest::Limited { retry_after } => Err(AsterError::rate_limited(format!(
            "too many mails for this sign-in; retry in {} seconds",
            retry_after.as_secs().max(1)
        ))),
        MailStepRequest::StartAgain => Err(start_again()),
        MailStepRequest::InvalidAddress => Err(AsterError::validation_error(
            "the address is not a valid email address",
        )),
        MailStepRequest::Refused(rejection) => Err(mail_step_rejected(rejection)),
    };
    Ok(Answered {
        answer,
        cookies: requested.cookies,
    })
}

/// Confirms the mail step with the mailed link's `token` for the pending sign-in `pending`, in
/// this browser (`cookies`).
pub async fn confirm_email_verification(
    state: &PrimaryAppState,
    input: ExternalAuthEmailVerificationConfirmRequest,
    cookies: CookieHeaders<'_>,
    audit_info: &AuditRequestInfo,
) -> Result<Answered<Result<ExternalAuthEmailConfirmOutcome>>> {
    let link = match PendingLink::parse(input.pending.trim()) {
        Some(link) => link,
        None => {
            return Ok(Answered {
                answer: Err(start_again()),
                cookies: Vec::new(),
            });
        }
    };
    let pending = link.clone();
    let kernel = state.account_kernel();
    let confirmed = kernel
        .external()
        .confirm_email_verification(input.token.trim(), &link, cookies, audit_info)
        .await
        .map_err(map_external_flow_error)?;
    let answer = match confirmed.answer {
        MailStepConfirmation::SignedIn {
            first_factor,
            return_path,
        } => {
            let account_id = first_factor.account().get();
            let user = match load_user_model(state, account_id).await {
                Ok(user) => user,
                Err(error) => {
                    return Ok(Answered {
                        answer: Err(error),
                        cookies: confirmed.cookies,
                    });
                }
            };
            sync_created_account_policy_group(state, &user);
            let (provider_key, issuer, subject) =
                confirmed_identity_details(state, account_id).await;
            Ok(ExternalAuthEmailConfirmOutcome::SignedIn(
                ExternalAuthSignedInWithoutProof {
                    user,
                    return_path,
                    provider_key,
                    issuer,
                    subject,
                    created: true,
                    first_factor,
                },
            ))
        }
        MailStepConfirmation::SignInToLink { return_path } => {
            Ok(ExternalAuthEmailConfirmOutcome::SignInToLink {
                pending,
                return_path,
            })
        }
        MailStepConfirmation::PasteInStartingWindow => {
            Ok(ExternalAuthEmailConfirmOutcome::PasteInStartingWindow)
        }
        MailStepConfirmation::Rejected(rejection) => Err(mail_step_rejected(rejection)),
    };
    Ok(Answered {
        answer,
        cookies: confirmed.cookies,
    })
}

/// Publishes the new account's default policy group to the snapshot, as local registration does.
pub(super) fn sync_created_account_policy_group(
    state: &PrimaryAppState,
    user: &aster_drive_model::entities::user::Model,
) {
    if let Some(group_id) = user.policy_group_id {
        state
            .policy_snapshot
            .set_user_policy_group(user.id, group_id);
    }
}

/// The latest identity of a newly confirmed account, for the route's login audit.
async fn confirmed_identity_details(
    state: &PrimaryAppState,
    account_id: i64,
) -> (String, String, String) {
    let page = match state
        .account_kernel()
        .identities()
        .list_for_account(
            AccountId::new(account_id),
            PageLimit::new(
                aster_forge_auth::external::store::MAX_IDENTITY_PAGE,
                aster_forge_auth::external::store::MAX_IDENTITY_PAGE,
            ),
            None,
        )
        .await
    {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!(error = %error, "reading the new external identity for audit failed");
            return (String::new(), String::new(), String::new());
        }
    };
    let Some(identity) = page.items.last() else {
        return (String::new(), String::new(), String::new());
    };
    let provider_key =
        match external_auth_provider_repo::find_by_id(state.writer_db(), identity.provider.get())
            .await
        {
            Ok(provider) => provider.key,
            Err(error) => {
                tracing::warn!(error = %error, "reading the external provider for audit failed");
                String::new()
            }
        };
    (
        provider_key,
        identity.namespace.as_str().to_owned(),
        identity.subject.as_str().to_owned(),
    )
}

fn start_again() -> AsterError {
    AsterError::contact_verification_invalid("external auth sign-in is invalid or expired")
}

fn mail_step_rejected(rejection: MailStepRejection) -> AsterError {
    match rejection {
        MailStepRejection::ProviderUnavailable => {
            AsterError::auth_forbidden("external auth provider is disabled")
        }
        MailStepRejection::DomainNotAllowed => AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ),
        MailStepRejection::RegistrationClosed => auth_forbidden_with_code(
            ApiErrorCode::AuthRegistrationDisabled,
            "new user registration is disabled",
        ),
        MailStepRejection::MailUnavailable => {
            AsterError::mail_not_configured("mail delivery is not configured")
        }
        MailStepRejection::SignInWithProviderAgain | MailStepRejection::ProviderChanged => {
            start_again()
        }
        MailStepRejection::TryAgain => AsterError::validation_error(
            "failed to allocate unique username for external auth user",
        ),
    }
}
