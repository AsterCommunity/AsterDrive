//! Linked external identities: Forge's identity store for reads, and unlink through
//! `ExternalFlows::unlink_in` under the request's live session proof.

use std::num::NonZeroU32;

use actix_web::HttpRequest;
use aster_forge_api::PageLimit;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::AccountId;
use aster_forge_auth::external::store::{IdentityCursor, IdentityId, Unlink};
use aster_forge_auth::sessions::{Recency, SessionLock, SessionProof};
use aster_forge_db::transaction::with_transaction;

use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::auth::kernel::map_external_flow_error;
use crate::services::auth::local;
use crate::services::ops::audit::AuditRequestInfo;

use super::ExternalAuthLinkInfo;
use aster_drive_model::entities::external_auth_provider;

/// Lists every external identity linked to an account, enriched with the current provider
/// display data. Identities whose provider row no longer resolves are omitted.
pub async fn list_links(
    state: &PrimaryAppState,
    account_id: i64,
) -> Result<Vec<ExternalAuthLinkInfo>> {
    let kernel = state.account_kernel();
    let page_limit = PageLimit::new(
        aster_forge_auth::external::store::MAX_IDENTITY_PAGE,
        aster_forge_auth::external::store::MAX_IDENTITY_PAGE,
    );
    let mut identities = Vec::new();
    let mut cursor: Option<IdentityCursor> = None;
    loop {
        let page = kernel
            .identities()
            .list_for_account(AccountId::new(account_id), page_limit, cursor.as_ref())
            .await
            .map_err(|error| AsterError::database_operation(error.to_string()))?;
        identities.extend(page.items);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let providers = external_auth_provider_repo::find_all(state.writer_db()).await?;
    let provider_lookup = providers
        .into_iter()
        .map(|provider| (provider.id, provider))
        .collect::<std::collections::HashMap<_, _>>();
    Ok(identities
        .into_iter()
        .filter_map(|identity| {
            let provider = provider_lookup.get(&identity.provider.get())?;
            Some(link_to_info(identity, provider))
        })
        .collect())
}

fn link_to_info(
    identity: aster_forge_auth::external::store::ExternalIdentity,
    provider: &external_auth_provider::Model,
) -> ExternalAuthLinkInfo {
    ExternalAuthLinkInfo {
        id: identity.id.get(),
        provider_id: identity.provider.get(),
        provider_key: provider.key.clone(),
        provider_kind: provider.provider_kind,
        provider_display_name: provider.display_name.clone(),
        provider_icon_url: provider.icon_url.clone(),
        issuer: identity.namespace.as_str().to_owned(),
        subject: identity.subject.as_str().to_owned(),
        email_snapshot: identity.email_snapshot,
        display_name_snapshot: identity.display_name_snapshot,
        created_at: identity.created_at,
        updated_at: identity.updated_at,
        last_login_at: identity.last_login_at,
    }
}

/// Unlinks one external identity owned by the signed-in account through
/// `ExternalFlows::unlink_in`, under the request's session proof. `true` when unlinked, `false`
/// when no identity of this account has the id.
pub async fn delete_link_for_request(
    state: &PrimaryAppState,
    req: &HttpRequest,
    _account_id: i64,
    identity_id: i64,
    audit_info: &AuditRequestInfo,
) -> Result<bool> {
    let live = local::current_live(state, req).await?;
    let proof = SessionProof::new(&live).map_err(|_| {
        crate::errors::auth_forbidden_with_code(
            crate::api::api_error_code::ApiErrorCode::AuthPasswordChangeRequired,
            "a restricted session cannot unlink external accounts",
        )
    })?;
    let external = state.account_kernel().external();
    let result = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Unlink> {
            let SessionLock::Held(held) = state
                .account_kernel()
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            unlink_in_session(external, held, identity_id, audit_info).await
        },
    )
    .await?;
    Ok(result == Unlink::Unlinked)
}

async fn unlink_in_session(
    external: &aster_forge_auth::external::sign_in::ExternalFlows<
        crate::services::auth::hooks::DriveAccountHooks,
    >,
    held: aster_forge_auth::sessions::HeldSession<'_>,
    identity_id: i64,
    audit_info: &AuditRequestInfo,
) -> Result<Unlink> {
    external
        .unlink_in(held, IdentityId::new(identity_id), audit_info)
        .await
        .map_err(map_external_flow_error)
}

/// Deletes expired external login and pending flows (Forge upkeep).
pub async fn cleanup_expired_flows(state: &PrimaryAppState) -> Result<u64> {
    let limit = NonZeroU32::new(1000).ok_or_else(|| {
        AsterError::internal_error("external auth cleanup limit must be positive")
    })?;
    state
        .account_kernel()
        .external_stores()
        .delete_expired_flows(limit)
        .await
        .map_err(|error| AsterError::database_operation(error.to_string()))
}

