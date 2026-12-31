//! External-auth provider connection tests: saved providers and unsaved drafts.

use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderRegistry, ExternalAuthProviderTestResult,
    ProviderEndpoint, default_registry, normalize as external_auth_normalize,
};

use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;

use super::ExternalAuthProviderTestParamsInput;
use super::normalize::normalize_secret_create;
use super::provider_config::external_auth_provider_config;
use super::providers::{
    normalize_provider_issuer_url_input, normalize_provider_options_from_test_params,
    state_clock_now,
};

fn external_auth_provider_config_from_test_params(
    input: ExternalAuthProviderTestParamsInput,
) -> Result<ExternalAuthProviderConfig> {
    let descriptor = default_registry().descriptor_for(input.provider_kind)?;
    let options = normalize_provider_options_from_test_params(
        input.provider_kind,
        input.options,
        input.issuer_url.as_deref(),
    )?;
    Ok(ExternalAuthProviderConfig {
        id: 0,
        key: "draft".to_string(),
        provider_kind: input.provider_kind,
        protocol: descriptor.protocol,
        options,
        issuer_url: normalize_provider_issuer_url_input(
            input.provider_kind,
            input.issuer_url,
            descriptor.requirement(ProviderEndpoint::Issuer),
            true,
        )?,
        authorization_url: external_auth_normalize::normalize_manual_endpoint_input(
            input.authorization_url,
            "authorization_url",
            descriptor.requirement(ProviderEndpoint::Authorization),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?,
        token_url: external_auth_normalize::normalize_manual_endpoint_input(
            input.token_url,
            "token_url",
            descriptor.requirement(ProviderEndpoint::Token),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?,
        userinfo_url: external_auth_normalize::normalize_manual_endpoint_input(
            input.userinfo_url,
            "userinfo_url",
            descriptor.requirement(ProviderEndpoint::Userinfo),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?,
        client_id: external_auth_normalize::normalize_required_field(
            &input.client_id,
            "client_id",
            512,
        )?,
        client_secret: normalize_secret_create(input.client_secret),
        scopes: external_auth_normalize::normalize_scopes_with_default(
            input.scopes.as_deref(),
            descriptor.default_scopes,
            descriptor.protocol,
        )?,
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: Some(aster_drive_outbound::OUTBOUND_HTTP_USER_AGENT.to_string()),
        outbound_http_client: Some(
            aster_drive_outbound::ClientConfig::new(aster_drive_outbound::Profile::ExternalAuth)
                .build()
                .map_err(|_| AsterError::internal_error("build external auth transport"))?,
        ),
    })
}

/// Runs the kind driver's connection test against the provider's stored settings and
/// records the attempt by bumping `updated_at`.
pub async fn test_provider(
    state: &impl SharedRuntimeState,
    registry: &ExternalAuthProviderRegistry,
    id: i64,
) -> Result<ExternalAuthProviderTestResult> {
    let provider = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    let runtime_provider = external_auth_provider_config(state.config(), &provider)?;
    let result = registry
        .driver_for_provider(&runtime_provider)
        .map_err(map_provider_test_error)?
        .test_provider(&runtime_provider)
        .await
        .map_err(map_provider_test_error)?;
    external_auth_provider_repo::touch_updated_at(state.writer_db(), id, state_clock_now(state)?)
        .await?;
    Ok(result)
}

/// Runs the kind driver's connection test against administrator-supplied settings that
/// are not persisted, used to verify a draft configuration before creating the provider.
pub async fn test_provider_params(
    _state: &impl SharedRuntimeState,
    registry: &ExternalAuthProviderRegistry,
    input: ExternalAuthProviderTestParamsInput,
) -> Result<ExternalAuthProviderTestResult> {
    let provider = external_auth_provider_config_from_test_params(input)?;
    registry
        .driver_for_provider(&provider)
        .map_err(map_provider_test_error)?
        .test_provider(&provider)
        .await
        .map_err(map_provider_test_error)
}

/// Administrator provider tests report a wrong reply or configuration as a validation error:
/// the administrator can fix the submitted settings, while a provider outage stays a service
/// unavailable from [`From<ExternalAuthError>`].
fn map_provider_test_error(error: aster_forge_external_auth::ExternalAuthError) -> AsterError {
    use aster_forge_external_auth::ExternalAuthError as E;
    if let E::Provider(failure) = &error
        && failure.class() == aster_forge_external_auth::ProviderFailureClass::Invalid
    {
        return AsterError::validation_error(error.to_string());
    }
    AsterError::from(error)
}
