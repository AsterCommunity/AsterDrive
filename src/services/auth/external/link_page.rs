//! The external sign-in's link page on Forge's external flows: a signed-in account links the
//! identity of a pending sign-in started in the same browser, or declines it.

use aster_forge_auth::cookies::{Answered, CookieHeaders};
use aster_forge_auth::external::sign_in::{
    LinkCompletion, NotLinked, PendingLink, ReportedAddress,
};
use aster_forge_auth::sessions::SessionProof;
use aster_forge_external_auth::provider::ExternalAuthProviderKind;
use serde::Serialize;

use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::AuditRequestInfo;

use super::kernel::ExternalAuthKernel;
use super::map_external_flow_error;

/// What the link page shows about a pending sign-in.
#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct ExternalLinkDescription {
    /// The provider's kind.
    pub provider_kind: ExternalAuthProviderKind,
    /// The provider's name.
    pub provider_display_name: String,
    /// The provider's icon.
    pub provider_icon_url: Option<String>,
    /// The external account: its login, else its id at the provider.
    pub external_account: String,
    /// The address the provider reported verified, and whether another account here has it.
    pub address: ExternalLinkAddress,
}

/// The address a pending sign-in's provider reported verified, as the link page shows it.
#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExternalLinkAddress {
    /// The provider reported no verified address.
    None,
    /// No other account here has the address.
    NoOtherAccount {
        /// The address.
        email: String,
    },
    /// Another account here has the address.
    AnotherAccount {
        /// The address.
        email: String,
    },
}

impl From<ReportedAddress> for ExternalLinkAddress {
    fn from(address: ReportedAddress) -> Self {
        match address {
            ReportedAddress::None => Self::None,
            ReportedAddress::NoOtherAccount(email) => Self::NoOtherAccount { email },
            ReportedAddress::AnotherAccount(email) => Self::AnotherAccount { email },
        }
    }
}

/// What linking did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ExternalLinkStatus {
    /// Linked: the account got a notice of the new way to sign in.
    Linked,
    /// The identity was linked to this account already (a repeated request).
    AlreadyLinked,
}

fn parse_pending(value: &str) -> std::result::Result<PendingLink, AsterError> {
    PendingLink::parse(value.trim()).ok_or_else(start_again)
}

fn start_again() -> AsterError {
    AsterError::contact_verification_invalid("the sign-in is no longer valid; start again")
}

/// What the link page shows for the pending sign-in `pending` started in this browser (`cookies`),
/// to the account of the session `by`.
pub async fn describe_link(
    state: &PrimaryAppState,
    by: &SessionProof,
    pending: &str,
    cookies: CookieHeaders<'_>,
) -> Result<ExternalLinkDescription> {
    let link = parse_pending(pending)?;
    let kernel = ExternalAuthKernel::connect(state).await?;
    let description = kernel
        .flows()
        .describe_link(by, &link, cookies)
        .await
        .map_err(map_external_flow_error)?
        .ok_or_else(start_again)?;
    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), description.provider.get())
            .await?;
    Ok(ExternalLinkDescription {
        provider_kind: provider.provider_kind,
        provider_display_name: provider.display_name,
        provider_icon_url: provider.icon_url,
        external_account: description.external_account,
        address: description.email.into(),
    })
}

/// Links the identity of the pending sign-in `pending` (this browser, `cookies`) to the account
/// of the session `by`.
pub async fn complete_link(
    state: &PrimaryAppState,
    by: &SessionProof,
    pending: &str,
    cookies: CookieHeaders<'_>,
    audit_info: &AuditRequestInfo,
) -> Result<Answered<Result<ExternalLinkStatus>>> {
    let link = match parse_pending(pending) {
        Ok(link) => link,
        Err(error) => {
            return Ok(Answered {
                answer: Err(error),
                cookies: Vec::new(),
            });
        }
    };
    let kernel = ExternalAuthKernel::connect(state).await?;
    let completed = kernel
        .flows()
        .complete_link(by, &link, cookies, audit_info)
        .await
        .map_err(map_external_flow_error)?;
    let answer = match completed.answer {
        LinkCompletion::Linked => Ok(ExternalLinkStatus::Linked),
        LinkCompletion::AlreadyLinked => Ok(ExternalLinkStatus::AlreadyLinked),
        LinkCompletion::SignInAgain => Err(AsterError::auth_forbidden(
            "confirm it's you to link this account",
        )),
        LinkCompletion::NotLinked(reason) => Err(not_linked(reason)),
    };
    Ok(Answered {
        answer,
        cookies: completed.cookies,
    })
}

/// Declines the pending sign-in `pending` started in this browser (`cookies`).
pub async fn decline_link(
    state: &PrimaryAppState,
    pending: &str,
    cookies: CookieHeaders<'_>,
) -> Result<Answered<Result<()>>> {
    let link = match parse_pending(pending) {
        Ok(link) => link,
        Err(error) => {
            return Ok(Answered {
                answer: Err(error),
                cookies: Vec::new(),
            });
        }
    };
    let kernel = ExternalAuthKernel::connect(state).await?;
    let Answered {
        answer: (),
        cookies,
    } = kernel
        .flows()
        .decline_link(&link, cookies)
        .await
        .map_err(map_external_flow_error)?;
    Ok(Answered {
        answer: Ok(()),
        cookies,
    })
}

fn not_linked(reason: NotLinked) -> AsterError {
    match reason {
        NotLinked::IdentityTaken => {
            AsterError::auth_forbidden("the external account is linked to another account")
        }
        NotLinked::ProviderSlotTaken => {
            AsterError::auth_forbidden("the account already has an account of this provider linked")
        }
        NotLinked::ProviderUnavailable => {
            AsterError::auth_forbidden("external auth provider is disabled")
        }
        NotLinked::DomainNotAllowed => AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ),
        NotLinked::Expired => start_again(),
    }
}
