//! Provider rows as the external sign-in reads them: the driver's configuration, with the
//! sealed client secret opened only here, and Forge's `ProviderPolicy` validation for the
//! trusted Microsoft tenant.

use aster_drive_model::entities::external_auth_provider;
use aster_forge_crypto::MasterKey;
use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderKind, ExternalAuthProviderOptions,
    MicrosoftTenantId, default_registry, parse_external_auth_provider_options,
};

use crate::config::{Config, MasterKeySetting};
use crate::errors::{AsterError, Result};

/// The driver configuration of `provider`, with its sealed client secret opened with
/// `auth.mfa_secret_key`.
///
/// # Errors
///
/// A configuration error naming the provider when its stored secret does not open (another
/// master key): start with that key, or save the secret again. Stored options errors pass
/// through.
pub(super) fn external_auth_provider_config(
    config: &Config,
    provider: &external_auth_provider::Model,
) -> Result<ExternalAuthProviderConfig> {
    let client_secret = provider
        .sealed_client_secret
        .as_deref()
        .map(|envelope| {
            open_client_secret(
                config.auth.envelope_master_key(MasterKeySetting::Master),
                provider.id,
                envelope,
            )
        })
        .transpose()?;
    config_with_secret(provider, client_secret)
}

/// The driver configuration of `provider` with `client_secret` (the opened secret, a draft's,
/// or none where only the provider's endpoints matter).
fn config_with_secret(
    provider: &external_auth_provider::Model,
    client_secret: Option<String>,
) -> Result<ExternalAuthProviderConfig> {
    Ok(ExternalAuthProviderConfig {
        id: provider.id,
        key: provider.key.clone(),
        provider_kind: provider.provider_kind,
        protocol: provider.protocol,
        options: parse_external_auth_provider_options(provider.options.as_ref())?,
        issuer_url: provider.issuer_url.clone(),
        authorization_url: provider.authorization_url.clone(),
        token_url: provider.token_url.clone(),
        userinfo_url: provider.userinfo_url.clone(),
        client_id: provider.client_id.clone(),
        client_secret,
        scopes: provider.scopes.clone(),
        subject_claim: provider.subject_claim.clone(),
        username_claim: provider.username_claim.clone(),
        display_name_claim: provider.display_name_claim.clone(),
        email_claim: provider.email_claim.clone(),
        email_verified_claim: provider.email_verified_claim.clone(),
        groups_claim: provider.groups_claim.clone(),
        avatar_url_claim: provider.avatar_url_claim.clone(),
        outbound_http_user_agent: Some(aster_drive_outbound::OUTBOUND_HTTP_USER_AGENT.to_string()),
        outbound_http_client: Some(
            aster_drive_outbound::ClientConfig::new(aster_drive_outbound::Profile::ExternalAuth)
                .build()
                .map_err(|_| AsterError::internal_error("build external auth transport"))?,
        ),
    })
}

fn open_client_secret(master_key: &MasterKey, provider_id: i64, envelope: &str) -> Result<String> {
    aster_drive_migration::provider_secrets::open_client_secret(master_key, provider_id, envelope)
        .map_err(|error| {
            tracing::warn!(provider_id, %error, "a provider client secret did not open");
            AsterError::config_error(error.to_string())
        })
}

/// `tenant` as the trusted tenant of `provider`: a tenant ID of a Microsoft provider
/// configured with that single tenant. The stored secret is not opened: only the kind,
/// options and issuer matter here.
pub(crate) fn validate_trusted_tenant(
    provider: &external_auth_provider::Model,
    tenant: &str,
) -> Result<MicrosoftTenantId> {
    let config = config_with_secret(provider, None)?;
    aster_forge_external_auth::provider::microsoft::trusted_tenant(&config, tenant)
        .map_err(AsterError::from)
}

/// Validates `tenant` against a provider being created, before its row exists.
pub(super) fn validate_trusted_tenant_parts(
    provider_kind: ExternalAuthProviderKind,
    options: &ExternalAuthProviderOptions,
    issuer_url: Option<&str>,
    tenant: &str,
) -> Result<MicrosoftTenantId> {
    let descriptor = default_registry().descriptor_for(provider_kind)?;
    let config = ExternalAuthProviderConfig {
        id: 0,
        key: String::new(),
        provider_kind,
        protocol: descriptor.protocol,
        options: options.clone(),
        issuer_url: issuer_url.map(str::to_owned),
        authorization_url: None,
        token_url: None,
        userinfo_url: None,
        client_id: String::new(),
        client_secret: None,
        scopes: String::new(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: None,
        outbound_http_client: None,
    };
    aster_forge_external_auth::provider::microsoft::trusted_tenant(&config, tenant)
        .map_err(AsterError::from)
}
