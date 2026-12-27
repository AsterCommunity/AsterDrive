//! Linked external identities: Forge's identity store for reads, and the temporary drive-side
//! unlink bridge until Forge's browser sessions give the routes a `SessionProof` (#878).

use std::num::NonZeroU32;

use aster_drive_model::entities::{external_auth_provider, forge_external_auth_identities};
use aster_forge_api::PageLimit;
use aster_forge_auth::AccountId;
use aster_forge_auth::external::store::IdentityCursor;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;

use super::ExternalAuthLinkInfo;
use super::kernel::ExternalAuthKernel;

/// Lists every external identity linked to an account, enriched with the current provider
/// display data. Identities whose provider row no longer resolves are omitted.
pub async fn list_links(
    state: &PrimaryAppState,
    account_id: i64,
) -> Result<Vec<ExternalAuthLinkInfo>> {
    let kernel = ExternalAuthKernel::connect(state).await?;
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

/// Removes one external identity link owned by the account.
///
/// TODO(#878): route through `ExternalFlows::unlink_in` once Drive's request authentication
/// carries a Forge `SessionProof`; the Forge store exposes no unlink without one. Until then the
/// row is deleted under the account filter in the same table Forge owns, and no audit row is
/// written here (the route writes Drive's audit entry).
pub async fn delete_link(state: &PrimaryAppState, account_id: i64, id: i64) -> Result<bool> {
    let removed = with_transaction(state.writer_db(), async |txn| -> Result<u64> {
        KeyOrdered::rows(
            forge_external_auth_identities::Entity::find()
                .filter(forge_external_auth_identities::Column::Id.eq(id))
                .filter(forge_external_auth_identities::Column::AccountId.eq(account_id)),
        )
        .delete(txn)
        .await
        .map_err(AsterError::from)
    })
    .await?;
    Ok(removed == 1)
}

/// Deletes identities through `provider` inside the provider-deletion transaction.
pub async fn delete_for_provider_in_txn<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    provider_id: i64,
) -> Result<u64> {
    KeyOrdered::rows(
        forge_external_auth_identities::Entity::find()
            .filter(forge_external_auth_identities::Column::ProviderId.eq(provider_id)),
    )
    .delete(db)
    .await
    .map_err(AsterError::from)
}

/// Deletes expired external login and pending flows (Forge upkeep).
pub async fn cleanup_expired_flows(state: &PrimaryAppState) -> Result<u64> {
    let kernel = ExternalAuthKernel::connect(state).await?;
    let limit = NonZeroU32::new(1000).ok_or_else(|| {
        AsterError::internal_error("external auth cleanup limit must be positive")
    })?;
    kernel
        .external_stores()
        .delete_expired_flows(limit)
        .await
        .map_err(|error| AsterError::database_operation(error.to_string()))
}
