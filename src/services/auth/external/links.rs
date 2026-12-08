use crate::db::repository::{
    external_auth_email_verification_flow_repo, external_auth_identity_repo,
    external_auth_login_flow_repo, external_auth_provider_repo,
};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{external_auth_identity, external_auth_provider};

use super::ExternalAuthLinkInfo;

/// Lists every external identity linked to a user, enriched with the current provider
/// display data. Identities whose provider row no longer resolves are omitted.
pub async fn list_links(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<Vec<ExternalAuthLinkInfo>> {
    let identities = external_auth_identity_repo::list_for_user(state.writer_db(), user_id).await?;
    let providers = external_auth_provider_repo::find_all(state.writer_db()).await?;
    let provider_lookup = providers
        .into_iter()
        .map(|provider| (provider.id, provider))
        .collect::<std::collections::HashMap<_, _>>();
    Ok(identities
        .into_iter()
        .filter_map(|identity| {
            let provider = provider_lookup.get(&identity.provider_id)?;
            Some(link_to_info(identity, provider))
        })
        .collect())
}

fn link_to_info(
    identity: external_auth_identity::Model,
    provider: &external_auth_provider::Model,
) -> ExternalAuthLinkInfo {
    ExternalAuthLinkInfo {
        id: identity.id,
        provider_id: identity.provider_id,
        provider_key: provider.key.clone(),
        provider_kind: provider.provider_kind,
        provider_display_name: provider.display_name.clone(),
        provider_icon_url: provider.icon_url.clone(),
        issuer: identity.identity_namespace,
        subject: identity.subject,
        email_snapshot: identity.email_snapshot,
        display_name_snapshot: identity.display_name_snapshot,
        created_at: identity.created_at,
        updated_at: identity.updated_at,
        last_login_at: identity.last_login_at,
    }
}

/// Removes one external identity link owned by the user.
///
/// Returns whether a row was deleted; `false` means the link does not exist for that user.
pub async fn delete_link(state: &impl SharedRuntimeState, user_id: i64, id: i64) -> Result<bool> {
    external_auth_identity_repo::delete_for_user(state.writer_db(), id, user_id).await
}

/// Deletes expired external login flows and pending email-verification flows.
///
/// Returns the total number of rows removed; intended for the periodic cleanup task.
pub async fn cleanup_expired_flows(state: &impl SharedRuntimeState) -> Result<u64> {
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?;
    let login_flows =
        external_auth_login_flow_repo::cleanup_expired(state.writer_db(), now).await?;
    let email_flows =
        external_auth_email_verification_flow_repo::cleanup_expired(state.writer_db(), now).await?;
    Ok(login_flows + email_flows)
}
