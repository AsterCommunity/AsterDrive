//! External sign-in start and callback on Forge's external flows.

use aster_forge_auth::cookies::{Answered, CookieHeaders};
use aster_forge_auth::external::sign_in::{
    ExternalRejection, ExternalSignIn, LoginStart, SignedInHow,
};
use aster_forge_external_auth::provider::{
    ExternalAuthProviderKind, ExternalAuthProviderRegistry, normalize as external_auth_normalize,
};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{account_profile_repo, external_auth_provider_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::AuditRequestInfo;

use super::normalize::callback_redirect_uri;
use super::provider_config::external_auth_provider_config;
use super::{
    EXTERNAL_AUTH_URL_MAX_LEN, ExternalAuthCallbackOutcome, ExternalAuthCallbackQuery,
    ExternalAuthCallbackRoute, ExternalAuthRequestOrigin, ExternalAuthSignedIn,
};
use crate::services::auth::kernel::map_external_flow_error;

/// Starts an external sign-in through `provider_kind`/`provider_key`: Forge creates the login
/// flow bound to this browser and answers the authorization URL plus the cookie intents the route
/// renders.
pub async fn start_login(
    state: &PrimaryAppState,
    registry: &ExternalAuthProviderRegistry,
    origin: ExternalAuthRequestOrigin,
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
    return_path: Option<&str>,
) -> Result<Answered<LoginStart>> {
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
    let return_path =
        external_auth_normalize::normalize_return_path(return_path, EXTERNAL_AUTH_URL_MAX_LEN)?;
    let redirect_uri = callback_redirect_uri(
        state,
        origin,
        provider.callback_mode,
        provider.provider_kind,
        &provider.key,
    )?;
    let runtime_provider = external_auth_provider_config(state.config(), &provider)?;
    let driver = registry.driver_for_provider(&runtime_provider)?;
    let started = state
        .account_kernel()
        .external()
        .start_login(
            &runtime_provider,
            driver.as_ref(),
            &redirect_uri,
            &return_path,
        )
        .await
        .map_err(map_external_flow_error)?;
    tracing::debug!(provider_id = provider.id, "external sign-in started");
    Ok(started)
}

/// Takes the provider callback on Forge's external flows: consumes the login flow in the browser
/// that started it, exchanges the code with the provider, and lets Forge decide the sign-in.
///
/// The returned cookies include the Forge browser-binding cookie clearances; the route copies
/// them onto its response whatever the answer is.
pub async fn finish_callback(
    state: &PrimaryAppState,
    registry: &ExternalAuthProviderRegistry,
    callback_route: ExternalAuthCallbackRoute,
    query: &ExternalAuthCallbackQuery,
    cookies: CookieHeaders<'_>,
    audit_info: &AuditRequestInfo,
) -> Result<Answered<Result<ExternalAuthCallbackOutcome>>> {
    let refused = |error| Answered {
        answer: Err(error),
        cookies: Vec::new(),
    };
    let state_value = query.state.as_deref().ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth callback missing state")
    })?;
    if let Some(error) = query.error.as_deref() {
        let description = query
            .error_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(error);
        return Ok(refused(AsterError::auth_invalid_credentials(format!(
            "external auth provider returned error: {description}"
        ))));
    }
    let Some(code) = query.code.as_deref() else {
        return Ok(refused(AsterError::auth_invalid_credentials(
            "external auth callback missing code",
        )));
    };
    let kernel = state.account_kernel();
    let Answered {
        answer: callback,
        cookies: mut cleared,
    } = kernel
        .external()
        .begin_callback(state_value, cookies)
        .await
        .map_err(map_external_flow_error)?;
    let Some(callback) = callback else {
        return Ok(Answered {
            answer: Err(AsterError::auth_invalid_credentials(
                "external auth login flow is invalid or expired",
            )),
            cookies: cleared,
        });
    };
    let provider =
        match external_auth_provider_repo::find_by_id(state.writer_db(), callback.provider().get())
            .await
        {
            Ok(provider) => provider,
            Err(error) => {
                return Ok(Answered {
                    answer: Err(error),
                    cookies: cleared,
                });
            }
        };
    if let ExternalAuthCallbackRoute::Legacy {
        provider_kind,
        provider_key,
    } = callback_route
    {
        let expected_key = external_auth_normalize::normalize_provider_key(&provider_key)?;
        if provider.provider_kind != provider_kind || provider.key != expected_key {
            return Ok(Answered {
                answer: Err(AsterError::auth_invalid_credentials(
                    "external auth callback provider does not match login flow",
                )),
                cookies: cleared,
            });
        }
    }
    let runtime_provider = match external_auth_provider_config(state.config(), &provider) {
        Ok(config) => config,
        Err(error) => {
            return Ok(Answered {
                answer: Err(error),
                cookies: cleared,
            });
        }
    };
    let driver = match registry.driver_for_provider(&runtime_provider) {
        Ok(driver) => driver,
        Err(error) => {
            return Ok(Answered {
                answer: Err(AsterError::from(error)),
                cookies: cleared,
            });
        }
    };
    let profile = match driver
        .exchange_callback(&runtime_provider, callback.exchange(code.to_owned()))
        .await
    {
        Ok(profile) => profile,
        Err(error) => {
            return Ok(Answered {
                answer: Err(AsterError::from(error)),
                cookies: cleared,
            });
        }
    };
    let decided = match kernel
        .external()
        .finish_callback(callback, &profile, audit_info)
        .await
    {
        Ok(decided) => decided,
        Err(error) => return Err(map_external_flow_error(error)),
    };
    cleared.extend(decided.cookies);
    let answer = match decided.answer {
        ExternalSignIn::SignedIn {
            first_factor,
            how,
            return_path,
            checked,
        } => {
            let account_id = first_factor.account();
            match load_user_model(state, account_id.get()).await {
                Ok(user) => {
                    if how == SignedInHow::Created {
                        super::verification::sync_created_account_policy_group(state, &user);
                    }
                    Ok(ExternalAuthCallbackOutcome::SignedIn(
                        ExternalAuthSignedIn {
                            user,
                            return_path,
                            provider_key: provider.key.clone(),
                            issuer: profile.identity_namespace.clone(),
                            subject: profile.subject.clone(),
                            created: how == SignedInHow::Created,
                            first_factor,
                            checked,
                        },
                    ))
                }
                Err(error) => Err(error),
            }
        }
        ExternalSignIn::SignInToLink { link, return_path } => {
            Ok(ExternalAuthCallbackOutcome::SignInToLink {
                pending: link,
                return_path,
            })
        }
        ExternalSignIn::VerificationRequired { link, return_path } => {
            Ok(ExternalAuthCallbackOutcome::VerificationRequired {
                pending: link,
                return_path,
            })
        }
        ExternalSignIn::Rejected(rejection) => Err(rejected(rejection)),
    };
    Ok(Answered {
        answer,
        cookies: cleared,
    })
}

fn rejected(rejection: ExternalRejection) -> AsterError {
    match rejection {
        ExternalRejection::ProviderUnavailable => {
            AsterError::auth_forbidden("external auth provider is disabled")
        }
        ExternalRejection::DomainNotAllowed => AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ),
        ExternalRejection::LinkedThroughAnotherProvider => {
            AsterError::auth_forbidden("external auth identity is linked through another provider")
        }
        ExternalRejection::AccountUnavailable => {
            AsterError::auth_invalid_credentials("invalid credentials")
        }
        ExternalRejection::RegistrationClosed => auth_forbidden_with_code(
            ApiErrorCode::AuthRegistrationDisabled,
            "new user registration is disabled",
        ),
        ExternalRejection::MailUnavailable => {
            AsterError::mail_not_configured("mail delivery is not configured")
        }
        ExternalRejection::TryAgain => AsterError::validation_error(
            "failed to allocate unique username for external auth user",
        ),
        ExternalRejection::ProviderChanged | ExternalRejection::LoginExpired => {
            AsterError::auth_invalid_credentials("external auth login flow is invalid or expired")
        }
    }
}

/// Loads a Forge account and its Drive profile as Drive's internal user projection.
pub(super) async fn load_user_model(
    state: &PrimaryAppState,
    account_id: i64,
) -> Result<aster_drive_model::entities::user::Model> {
    let account = state
        .account_kernel()
        .accounts()
        .find_in(
            state.writer_db(),
            aster_forge_auth::AccountId::new(account_id),
        )
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{account_id}")))?;
    let profile = account_profile_repo::find_by_id(state.writer_db(), account_id).await?;
    Ok(
        crate::services::auth::local::auth_user_info_for_account(&account, profile.as_ref())
            .into_user_model(),
    )
}
