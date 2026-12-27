use chrono::Utc;
use sea_orm::{ActiveValue::Set, ConnectionTrait, IntoActiveModel};

use crate::db::repository::{auth_policy_repo, external_auth_provider_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::external_auth_provider;
use aster_drive_model::types::external_auth_provider::{
    ExternalAuthCallbackMode, StoredExternalAuthProviderOptions,
};
use aster_forge_api::NullablePatch;
use aster_forge_api::{CursorPage, PageLimit, StringIdCursor};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::{self, with_transaction};
use aster_forge_external_auth::provider::microsoft::{
    normalize_microsoft_tenant_input, normalize_microsoft_tenant_or_issuer_url,
};
use aster_forge_external_auth::provider::normalize::EndpointRequirement;
use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderKind,
    ExternalAuthProviderOptions, ExternalAuthProviderRegistry, ExternalAuthProviderTestResult,
    MicrosoftExternalAuthProviderOptions, ProviderEndpoint, default_registry,
    normalize as external_auth_normalize, parse_external_auth_provider_options,
    serialize_external_auth_provider_options,
};
use aster_forge_utils::id;

use super::REDACTED_SECRET;
use super::normalize::{normalize_secret_create, normalize_secret_update};
use super::{
    AdminExternalAuthProviderInfo, CreateExternalAuthProviderInput,
    ExternalAuthProviderCreateDefaults, ExternalAuthProviderKindInfo,
    ExternalAuthProviderTestParamsInput, ExternalAuthPublicProvider, ExternalAuthRequestOrigin,
    UpdateExternalAuthProviderInput,
};

/// Reads the process clock outside a transaction for provider timestamps.
fn state_clock_now(state: &impl SharedRuntimeState) -> Result<chrono::DateTime<Utc>> {
    state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(|problem| {
            AsterError::internal_error(format!("provider clock reading failed: {problem}"))
        })
}

fn descriptor_to_info(
    descriptor: ExternalAuthProviderDescriptor,
    unified_callback_uri: String,
) -> ExternalAuthProviderKindInfo {
    let create_defaults = provider_create_defaults(&descriptor);
    let issuer_url_supported =
        descriptor.issuer_url_required || descriptor.manual_endpoint_configuration_supported;
    ExternalAuthProviderKindInfo {
        kind: descriptor.kind,
        protocol: descriptor.protocol,
        display_name: descriptor.display_name.to_string(),
        description: descriptor.description.to_string(),
        default_scopes: descriptor.default_scopes.to_string(),
        create_defaults,
        issuer_url_supported,
        issuer_url_required: descriptor.issuer_url_required,
        manual_endpoint_configuration_supported: descriptor.manual_endpoint_configuration_supported,
        authorization_url_required: descriptor.authorization_url_required,
        token_url_required: descriptor.token_url_required,
        userinfo_url_required: descriptor.userinfo_url_required,
        supports_discovery: descriptor.supports_discovery,
        supports_pkce: descriptor.supports_pkce,
        supports_email_verified_claim: descriptor.supports_email_verified_claim,
        unified_callback_uri,
    }
}

fn provider_create_defaults(
    descriptor: &ExternalAuthProviderDescriptor,
) -> ExternalAuthProviderCreateDefaults {
    let require_email_verified = !matches!(
        descriptor.kind,
        ExternalAuthProviderKind::Microsoft | ExternalAuthProviderKind::Qq
    );
    let options = if descriptor.kind == ExternalAuthProviderKind::Microsoft {
        ExternalAuthProviderOptions {
            microsoft: Some(MicrosoftExternalAuthProviderOptions::new("common")),
        }
    } else {
        ExternalAuthProviderOptions::default()
    };
    let has_fixed_connection =
        !descriptor.issuer_url_required && !descriptor.manual_endpoint_configuration_supported;
    ExternalAuthProviderCreateDefaults {
        display_name: if has_fixed_connection {
            descriptor.display_name.to_string()
        } else {
            Default::default()
        },
        options,
        scopes: descriptor.default_scopes.to_string(),
        enabled: true,
        auto_provision_enabled: false,
        auto_link_verified_email_enabled: false,
        require_email_verified,
    }
}

pub(super) fn provider_to_public(
    model: external_auth_provider::Model,
) -> ExternalAuthPublicProvider {
    ExternalAuthPublicProvider {
        key: model.key,
        kind: model.provider_kind,
        display_name: model.display_name,
        icon_url: model.icon_url,
    }
}

fn nullable_patch_to_update<T>(value: NullablePatch<T>) -> Option<Option<T>> {
    match value {
        NullablePatch::Absent => None,
        NullablePatch::Null => Some(None),
        NullablePatch::Value(value) => Some(Some(value)),
    }
}

fn provider_to_admin(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    model: external_auth_provider::Model,
) -> Result<AdminExternalAuthProviderInfo> {
    let allowed_domains =
        external_auth_normalize::parse_allowed_domains(model.allowed_domains.as_deref())?;
    let options = admin_provider_options(
        model.provider_kind,
        model.options.as_ref(),
        model.issuer_url.as_deref(),
    )?;
    let issuer_url = admin_issuer_url(model.provider_kind, model.issuer_url, &options);
    let authorization_url = admin_manual_endpoint(model.provider_kind, model.authorization_url);
    let token_url = admin_manual_endpoint(model.provider_kind, model.token_url);
    let userinfo_url = admin_manual_endpoint(model.provider_kind, model.userinfo_url);
    let legacy_path = format!(
        "/api/v1/auth/external-auth/{}/{}/callback",
        model.provider_kind.as_str(),
        model.key
    );
    let legacy_callback_uri = super::normalize::display_callback_uri(state, &origin, &legacy_path)?;
    let unified_callback_uri = super::normalize::display_callback_uri(
        state,
        &origin,
        super::normalize::UNIFIED_CALLBACK_PATH,
    )?;
    let callback_uri = match model.callback_mode {
        ExternalAuthCallbackMode::Legacy => legacy_callback_uri.clone(),
        ExternalAuthCallbackMode::Unified => unified_callback_uri.clone(),
    };
    Ok(AdminExternalAuthProviderInfo {
        id: model.id,
        key: model.key,
        provider_kind: model.provider_kind,
        protocol: model.protocol,
        callback_mode: model.callback_mode,
        callback_uri,
        legacy_callback_uri,
        unified_callback_uri,
        display_name: model.display_name,
        icon_url: model.icon_url,
        options,
        issuer_url,
        authorization_url,
        token_url,
        userinfo_url,
        client_id: model.client_id,
        client_secret: model
            .client_secret
            .as_ref()
            .filter(|secret| !secret.is_empty())
            .map(|_| REDACTED_SECRET.to_string()),
        client_secret_configured: model
            .client_secret
            .as_ref()
            .is_some_and(|secret| !secret.is_empty()),
        scopes: model.scopes,
        enabled: model.enabled,
        auto_provision_enabled: model.auto_provision_enabled,
        auto_link_verified_email_enabled: model.auto_link_verified_email_enabled,
        require_email_verified: model.require_email_verified,
        subject_claim: model.subject_claim,
        username_claim: model.username_claim,
        display_name_claim: model.display_name_claim,
        email_claim: model.email_claim,
        email_verified_claim: model.email_verified_claim,
        groups_claim: model.groups_claim,
        avatar_url_claim: model.avatar_url_claim,
        allowed_domains,
        created_at: model.created_at,
        updated_at: model.updated_at,
    })
}

fn admin_provider_options(
    provider_kind: ExternalAuthProviderKind,
    raw_options: &str,
    legacy_issuer_url: Option<&str>,
) -> Result<ExternalAuthProviderOptions> {
    // Admin input, not a stored row: a malformed document is the request's fault.
    let mut options = parse_external_auth_provider_options(raw_options).map_err(|_| {
        AsterError::validation_error("external auth provider options must be a JSON object")
    })?;
    if provider_kind == ExternalAuthProviderKind::Microsoft && options.microsoft.is_none() {
        let Some(legacy_issuer_url) = legacy_issuer_url else {
            return normalize_provider_options(provider_kind, options);
        };
        let Some(tenant) = microsoft_tenant_from_legacy_issuer_url(legacy_issuer_url) else {
            return Ok(options);
        };
        options.microsoft = Some(MicrosoftExternalAuthProviderOptions::new(tenant));
    }
    normalize_provider_options(provider_kind, options)
}

fn admin_issuer_url(
    provider_kind: ExternalAuthProviderKind,
    issuer_url: Option<String>,
    options: &ExternalAuthProviderOptions,
) -> Option<String> {
    match provider_kind {
        ExternalAuthProviderKind::Oidc | ExternalAuthProviderKind::GenericOAuth2 => issuer_url,
        ExternalAuthProviderKind::Microsoft => {
            if options.microsoft.is_some() {
                None
            } else {
                issuer_url
            }
        }
        ExternalAuthProviderKind::GitHub
        | ExternalAuthProviderKind::Google
        | ExternalAuthProviderKind::Qq => None,
    }
}

fn admin_manual_endpoint(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
) -> Option<String> {
    match provider_kind {
        ExternalAuthProviderKind::Oidc | ExternalAuthProviderKind::GenericOAuth2 => value,
        ExternalAuthProviderKind::GitHub
        | ExternalAuthProviderKind::Google
        | ExternalAuthProviderKind::Microsoft
        | ExternalAuthProviderKind::Qq => None,
    }
}

pub(super) fn external_auth_provider_config(
    provider: &external_auth_provider::Model,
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
        client_secret: provider.client_secret.clone(),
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

fn normalize_provider_issuer_url_input(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
    requirement: EndpointRequirement,
    allow_test_override: bool,
) -> Result<Option<String>> {
    match provider_kind {
        ExternalAuthProviderKind::Oidc | ExternalAuthProviderKind::GenericOAuth2 => {
            Ok(external_auth_normalize::normalize_issuer_url_input(
                value,
                requirement,
                super::EXTERNAL_AUTH_IDENTITY_NAMESPACE_MAX_LEN,
            )?)
        }
        ExternalAuthProviderKind::Microsoft if allow_test_override => {
            Ok(normalize_microsoft_tenant_or_issuer_url(value)?)
        }
        ExternalAuthProviderKind::Microsoft => normalize_specialized_issuer_url_input(
            provider_kind,
            value,
            "Use options.microsoft.tenant for Microsoft providers",
        ),
        ExternalAuthProviderKind::GitHub
        | ExternalAuthProviderKind::Google
        | ExternalAuthProviderKind::Qq => normalize_specialized_issuer_url_input(
            provider_kind,
            value,
            "Dedicated external auth providers use fixed endpoints",
        ),
    }
}

fn normalize_specialized_issuer_url_input(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
    message: &str,
) -> Result<Option<String>> {
    if value.as_deref().is_none_or(|value| value.trim().is_empty()) {
        return Ok(None);
    }
    Err(AsterError::validation_error(format!(
        "issuer_url is not configurable for {} providers. {message}.",
        provider_kind.as_str()
    )))
}

fn normalize_provider_options(
    provider_kind: ExternalAuthProviderKind,
    mut options: ExternalAuthProviderOptions,
) -> Result<ExternalAuthProviderOptions> {
    options = options.normalized();
    match provider_kind {
        ExternalAuthProviderKind::Microsoft => {
            let tenant = normalize_microsoft_tenant_input(
                options
                    .microsoft
                    .as_ref()
                    .map(|options| options.tenant.clone()),
            )?;
            options.microsoft = Some(MicrosoftExternalAuthProviderOptions::new(tenant));
        }
        _ if options.microsoft.is_some() => {
            return Err(AsterError::validation_error(format!(
                "microsoft provider options are not valid for {} providers",
                provider_kind.as_str()
            )));
        }
        _ => {}
    }
    Ok(options)
}

fn normalize_provider_options_from_create(
    provider_kind: ExternalAuthProviderKind,
    options: Option<ExternalAuthProviderOptions>,
) -> Result<ExternalAuthProviderOptions> {
    let mut options = options.unwrap_or_default().normalized();
    if provider_kind == ExternalAuthProviderKind::Microsoft && options.microsoft.is_none() {
        let tenant = normalize_microsoft_tenant_input(None)?;
        options.microsoft = Some(MicrosoftExternalAuthProviderOptions::new(tenant));
    }
    normalize_provider_options(provider_kind, options)
}

fn normalize_provider_options_from_test_params(
    provider_kind: ExternalAuthProviderKind,
    options: Option<ExternalAuthProviderOptions>,
    issuer_url: Option<&str>,
) -> Result<ExternalAuthProviderOptions> {
    if provider_kind == ExternalAuthProviderKind::Microsoft && issuer_url.is_some() {
        return Ok(options.unwrap_or_default().normalized());
    }
    normalize_provider_options(provider_kind, options.unwrap_or_default())
}

fn microsoft_tenant_from_legacy_issuer_url(value: &str) -> Option<String> {
    normalize_microsoft_tenant_input(Some(value.to_string())).ok()
}

fn serialize_options(
    options: &ExternalAuthProviderOptions,
) -> Result<StoredExternalAuthProviderOptions> {
    serialize_external_auth_provider_options(options)
        .map(StoredExternalAuthProviderOptions)
        .map_err(|error| {
            AsterError::internal_error(format!("serialize external auth provider options: {error}"))
        })
}

/// Lists enabled providers of kinds the default registry supports, as exposed to
/// anonymous visitors on login screens.
pub async fn list_public_providers(
    state: &impl SharedRuntimeState,
) -> Result<Vec<ExternalAuthPublicProvider>> {
    Ok(external_auth_provider_repo::find_enabled(state.writer_db())
        .await?
        .into_iter()
        .filter(|provider| default_registry().contains(provider.provider_kind))
        .map(provider_to_public)
        .collect())
}

/// Lists enabled providers of one kind, filtered to kinds the default registry supports.
pub async fn list_public_providers_by_kind(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
) -> Result<Vec<ExternalAuthPublicProvider>> {
    Ok(
        external_auth_provider_repo::find_enabled_by_kind(state.writer_db(), provider_kind)
            .await?
            .into_iter()
            .filter(|provider| default_registry().contains(provider.provider_kind))
            .map(provider_to_public)
            .collect(),
    )
}

/// Lists all configured providers for administrators as a paginated page, with secrets
/// redacted and callback URIs resolved against the request origin.
pub async fn list_admin_providers(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<AdminExternalAuthProviderInfo, StringIdCursor>> {
    let page = external_auth_provider_repo::find_cursor(
        state.writer_db(),
        limit,
        after,
        default_registry().supported_kinds(),
    )
    .await?;
    let items = page
        .items
        .into_iter()
        .map(|provider| provider_to_admin(state, origin.clone(), provider))
        .collect::<Result<Vec<_>>>()?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Describes every supported provider kind with its capability flags and create defaults.
///
/// The unified callback URI is left empty because no request origin is available.
pub fn list_provider_kinds() -> Vec<ExternalAuthProviderKindInfo> {
    default_registry()
        .descriptors()
        .into_iter()
        .map(|descriptor| descriptor_to_info(descriptor, String::new()))
        .collect()
}

/// Describes every supported provider kind like [`list_provider_kinds`], but resolves the
/// unified callback URI against the request origin.
pub fn list_provider_kinds_with_origin(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
) -> Result<Vec<ExternalAuthProviderKindInfo>> {
    let unified_callback_uri = super::normalize::display_callback_uri(
        state,
        &origin,
        super::normalize::UNIFIED_CALLBACK_PATH,
    )?;
    let kinds = default_registry()
        .descriptors()
        .into_iter()
        .map(|descriptor| descriptor_to_info(descriptor, unified_callback_uri.clone()))
        .collect::<Vec<_>>();
    Ok(kinds)
}

/// Returns one provider as the administrator projection, with secrets redacted.
///
/// Errors with record-not-found when the provider kind is not in the default registry.
pub async fn get_admin_provider(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    id: i64,
) -> Result<AdminExternalAuthProviderInfo> {
    let provider = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    if !default_registry().contains(provider.provider_kind) {
        return Err(AsterError::record_not_found(format!(
            "external auth provider #{id}"
        )));
    }
    provider_to_admin(state, origin, provider)
}

/// Creates a provider: validates every field against the kind's descriptor, generates a
/// unique key via best-effort UUID collision probing, and persists the row.
///
/// Returns the administrator projection of the created provider.
pub async fn create_provider(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    input: CreateExternalAuthProviderInput,
) -> Result<AdminExternalAuthProviderInfo> {
    let descriptor = default_registry().descriptor_for(input.provider_kind)?;
    let create_defaults = provider_create_defaults(&descriptor);
    let key = id::new_best_effort_uuid("external auth provider key", |candidate| {
        let db = state.writer_db();
        let provider_kind = input.provider_kind;
        async move {
            let candidate_key = candidate.to_string();
            external_auth_provider_repo::find_by_kind_key(db, provider_kind, &candidate_key)
                .await
                .map(|provider| provider.is_some())
        }
    })
    .await?
    .to_string();
    let provider_kind = input.provider_kind;
    let legacy_issuer_url = input.issuer_url.clone();
    let display_name = external_auth_normalize::normalize_required_field(
        &input.display_name,
        "display_name",
        128,
    )?;
    let icon_url = external_auth_normalize::normalize_icon_url_input(
        input.icon_url,
        super::EXTERNAL_AUTH_URL_MAX_LEN,
    )?;
    let options = normalize_provider_options_from_create(provider_kind, input.options)?;
    let issuer_url = normalize_provider_issuer_url_input(
        provider_kind,
        legacy_issuer_url,
        descriptor.requirement(ProviderEndpoint::Issuer),
        false,
    )?;
    let authorization_url = external_auth_normalize::normalize_manual_endpoint_input(
        input.authorization_url,
        "authorization_url",
        descriptor.requirement(ProviderEndpoint::Authorization),
        super::EXTERNAL_AUTH_URL_MAX_LEN,
    )?;
    let token_url = external_auth_normalize::normalize_manual_endpoint_input(
        input.token_url,
        "token_url",
        descriptor.requirement(ProviderEndpoint::Token),
        super::EXTERNAL_AUTH_URL_MAX_LEN,
    )?;
    let userinfo_url = external_auth_normalize::normalize_manual_endpoint_input(
        input.userinfo_url,
        "userinfo_url",
        descriptor.requirement(ProviderEndpoint::Userinfo),
        super::EXTERNAL_AUTH_URL_MAX_LEN,
    )?;
    let client_id =
        external_auth_normalize::normalize_required_field(&input.client_id, "client_id", 512)?;
    let scopes = external_auth_normalize::normalize_scopes_with_default(
        input.scopes.as_deref(),
        descriptor.default_scopes,
        descriptor.protocol,
    )?;
    let allowed_domains =
        external_auth_normalize::normalize_allowed_domains(input.allowed_domains)?;
    let now = state_clock_now(state)?;
    let model = external_auth_provider::ActiveModel {
        key: Set(key),
        display_name: Set(display_name),
        icon_url: Set(icon_url),
        provider_kind: Set(provider_kind),
        protocol: Set(descriptor.protocol),
        callback_mode: Set(input
            .callback_mode
            .unwrap_or(ExternalAuthCallbackMode::Unified)),
        options: Set(serialize_options(&options)?),
        issuer_url: Set(issuer_url),
        authorization_url: Set(authorization_url),
        token_url: Set(token_url),
        userinfo_url: Set(userinfo_url),
        client_id: Set(client_id),
        client_secret: Set(normalize_secret_create(input.client_secret)),
        scopes: Set(scopes),
        enabled: Set(input.enabled.unwrap_or(create_defaults.enabled)),
        auto_provision_enabled: Set(input
            .auto_provision_enabled
            .unwrap_or(create_defaults.auto_provision_enabled)),
        auto_link_verified_email_enabled: Set(input
            .auto_link_verified_email_enabled
            .unwrap_or(create_defaults.auto_link_verified_email_enabled)),
        require_email_verified: Set(input
            .require_email_verified
            .unwrap_or(create_defaults.require_email_verified)),
        subject_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.subject_claim,
            "subject_claim",
        )?),
        username_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.username_claim,
            "username_claim",
        )?),
        display_name_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.display_name_claim,
            "display_name_claim",
        )?),
        email_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.email_claim,
            "email_claim",
        )?),
        email_verified_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.email_verified_claim,
            "email_verified_claim",
        )?),
        groups_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.groups_claim,
            "groups_claim",
        )?),
        avatar_url_claim: Set(external_auth_normalize::normalize_optional_claim(
            input.avatar_url_claim,
            "avatar_url_claim",
        )?),
        allowed_domains: Set(allowed_domains),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let provider = external_auth_provider_repo::create(state.writer_db(), model).await?;
    provider_to_admin(state, origin, provider)
}

/// Patches a provider field by field: present values are re-validated against the kind's
/// descriptor, `NullablePatch` clears or restores nullable fields, and the redacted client
/// secret placeholder keeps the stored secret.
///
/// Enabling changes run inside the login-method lock so the last usable login method
/// cannot be turned off; returns the administrator projection of the updated provider.
pub async fn update_provider(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    id: i64,
    input: UpdateExternalAuthProviderInput,
) -> Result<AdminExternalAuthProviderInfo> {
    let existing = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    if !default_registry().contains(existing.provider_kind) {
        return Err(AsterError::record_not_found(format!(
            "external auth provider #{id}"
        )));
    }
    let descriptor = default_registry().descriptor_for(existing.provider_kind)?;
    let mut active = existing.clone().into_active_model();
    if let Some(callback_mode) = input.callback_mode {
        active.callback_mode = Set(callback_mode);
    }
    if let Some(display_name) = input.display_name {
        active.display_name = Set(external_auth_normalize::normalize_required_field(
            &display_name,
            "display_name",
            128,
        )?);
    }
    if let Some(icon_url) = nullable_patch_to_update(input.icon_url) {
        active.icon_url = Set(external_auth_normalize::normalize_icon_url_input(
            icon_url,
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?);
    }
    if let Some(issuer_url) = nullable_patch_to_update(input.issuer_url) {
        active.issuer_url = Set(normalize_provider_issuer_url_input(
            existing.provider_kind,
            issuer_url,
            descriptor.requirement(ProviderEndpoint::Issuer),
            false,
        )?);
    }
    if let Some(options) = input.options {
        let options = normalize_provider_options(existing.provider_kind, options)?;
        active.options = Set(serialize_options(&options)?);
        if existing.provider_kind == ExternalAuthProviderKind::Microsoft {
            active.issuer_url = Set(None);
        }
    }
    if let Some(authorization_url) = nullable_patch_to_update(input.authorization_url) {
        active.authorization_url = Set(external_auth_normalize::normalize_manual_endpoint_input(
            authorization_url,
            "authorization_url",
            descriptor.requirement(ProviderEndpoint::Authorization),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?);
    }
    if let Some(token_url) = nullable_patch_to_update(input.token_url) {
        active.token_url = Set(external_auth_normalize::normalize_manual_endpoint_input(
            token_url,
            "token_url",
            descriptor.requirement(ProviderEndpoint::Token),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?);
    }
    if let Some(userinfo_url) = nullable_patch_to_update(input.userinfo_url) {
        active.userinfo_url = Set(external_auth_normalize::normalize_manual_endpoint_input(
            userinfo_url,
            "userinfo_url",
            descriptor.requirement(ProviderEndpoint::Userinfo),
            super::EXTERNAL_AUTH_URL_MAX_LEN,
        )?);
    }
    if let Some(client_id) = input.client_id {
        active.client_id = Set(external_auth_normalize::normalize_required_field(
            &client_id,
            "client_id",
            512,
        )?);
    }
    if input.client_secret.is_present() {
        active.client_secret = Set(normalize_secret_update(
            input.client_secret,
            existing.client_secret.clone(),
        ));
    }
    if let Some(scopes) = input.scopes {
        active.scopes = Set(external_auth_normalize::normalize_scopes(
            Some(&scopes),
            existing.protocol,
        )?);
    }
    if let Some(enabled) = input.enabled {
        active.enabled = Set(enabled);
    }
    if let Some(value) = input.auto_provision_enabled {
        active.auto_provision_enabled = Set(value);
    }
    if let Some(value) = input.auto_link_verified_email_enabled {
        active.auto_link_verified_email_enabled = Set(value);
    }
    if let Some(value) = input.require_email_verified {
        active.require_email_verified = Set(value);
    }
    if let Some(value) = nullable_patch_to_update(input.subject_claim) {
        active.subject_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "subject_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.username_claim) {
        active.username_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "username_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.display_name_claim) {
        active.display_name_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "display_name_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.email_claim) {
        active.email_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "email_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.email_verified_claim) {
        active.email_verified_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "email_verified_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.groups_claim) {
        active.groups_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "groups_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.avatar_url_claim) {
        active.avatar_url_claim = Set(external_auth_normalize::normalize_optional_claim(
            value,
            "avatar_url_claim",
        )?);
    }
    if let Some(value) = nullable_patch_to_update(input.allowed_domains) {
        active.allowed_domains = Set(external_auth_normalize::normalize_allowed_domains(value)?);
    }
    active.updated_at = Set(state_clock_now(state)?);

    let provider = if input.enabled.is_some() {
        let txn = transaction::begin_write(state.writer_db()).await?;
        let result = async {
            auth_policy_repo::acquire_login_method_lock(state.system_config(), &txn).await?;
            let current = external_auth_provider_repo::find_by_id(&txn, existing.id).await?;
            if current.enabled
                && !auth_policy_repo::any_builtin_login_method_enabled(state.system_config(), &txn)
                    .await?
            {
                ensure_external_provider_remains_available(&txn, Some(existing.id)).await?;
            }
            external_auth_provider_repo::update(&txn, active).await
        }
        .await;
        match result {
            Ok(provider) => {
                transaction::commit(txn).await?;
                provider
            }
            Err(error) => {
                transaction::rollback(txn).await?;
                return Err(error);
            }
        }
    } else {
        external_auth_provider_repo::update(state.writer_db(), active).await?
    };
    provider_to_admin(state, origin, provider)
}

/// Deletes a provider configuration.
///
/// Like enablement changes, the deletion runs inside the login-method lock and is
/// rejected if it would leave no enabled external provider while local login is disabled.
pub async fn delete_provider(
    state: &impl SharedRuntimeState,
    by: &aster_forge_auth::sessions::SessionProof,
    id: i64,
) -> Result<()> {
    let provider = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    if !default_registry().contains(provider.provider_kind) {
        return Err(AsterError::record_not_found(format!(
            "external auth provider #{id}"
        )));
    }
    let kernel = state.account_kernel();
    let deleted = with_transaction(
        &aster_forge_auth::AuthConnection::new(state.writer_db()),
        async |auth| -> Result<bool> {
            let aster_forge_auth::sessions::SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, by, aster_forge_auth::sessions::Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            let txn = held.held().auth().transaction();
            auth_policy_repo::acquire_login_method_lock(state.system_config(), &txn).await?;
            let current = external_auth_provider_repo::find_by_id(&txn, id).await?;
            if current.enabled
                && !auth_policy_repo::any_builtin_login_method_enabled(state.system_config(), &txn)
                    .await?
            {
                ensure_external_provider_remains_available(&txn, Some(id)).await?;
            }
            let found = kernel
                .external()
                .delete_provider_in(
                    held,
                    aster_forge_auth::external::store::ProviderId::new(id),
                )
                .await
                .map_err(super::super::kernel::map_external_flow_error)?;
            Ok(found)
        },
    )
    .await?;
    if !deleted {
        // Forge still removed any identities left for the provider even when the row was gone.
        return Ok(());
    }
    Ok(())
}

async fn ensure_external_provider_remains_available<C: ConnectionTrait>(
    db: &C,
    excluded_provider_id: Option<i64>,
) -> Result<()> {
    let remaining = external_auth_provider_repo::find_enabled(db)
        .await?
        .into_iter()
        .filter(|provider| default_registry().contains(provider.provider_kind))
        .filter(|provider| Some(provider.id) != excluded_provider_id)
        .count();
    ensure_external_provider_count(remaining)
}

fn ensure_external_provider_count(remaining: usize) -> Result<()> {
    if remaining > 0 {
        return Ok(());
    }
    Err(AsterError::auth_forbidden(
        "at least one enabled external auth provider is required while local login is disabled",
    ))
}

#[cfg(test)]
mod policy_tests {
    use super::ensure_external_provider_count;

    #[test]
    fn last_external_provider_is_protected() {
        assert!(ensure_external_provider_count(0).is_err());
        assert!(ensure_external_provider_count(1).is_ok());
    }
}

/// Runs the kind driver's connection test against the provider's stored settings and
/// records the attempt by bumping `updated_at`.
pub async fn test_provider(
    state: &impl SharedRuntimeState,
    registry: &ExternalAuthProviderRegistry,
    id: i64,
) -> Result<ExternalAuthProviderTestResult> {
    let provider = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    let runtime_provider = external_auth_provider_config(&provider)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_kind_info_exposes_authoritative_create_defaults() {
        let kinds = list_provider_kinds();
        let oidc = kinds
            .iter()
            .find(|kind| kind.kind == ExternalAuthProviderKind::Oidc)
            .expect("OIDC descriptor");
        assert!(oidc.create_defaults.require_email_verified);
        assert!(oidc.create_defaults.display_name.is_empty());
        assert!(oidc.issuer_url_supported);
        assert_eq!(
            oidc.create_defaults.options,
            ExternalAuthProviderOptions::default()
        );

        let generic_oauth2 = kinds
            .iter()
            .find(|kind| kind.kind == ExternalAuthProviderKind::GenericOAuth2)
            .expect("Generic OAuth2 descriptor");
        assert!(generic_oauth2.issuer_url_supported);
        assert!(!generic_oauth2.issuer_url_required);

        let microsoft = kinds
            .iter()
            .find(|kind| kind.kind == ExternalAuthProviderKind::Microsoft)
            .expect("Microsoft descriptor");
        assert!(!microsoft.create_defaults.require_email_verified);
        assert_eq!(microsoft.create_defaults.display_name, "Microsoft");
        assert!(!microsoft.issuer_url_supported);
        assert_eq!(
            microsoft
                .create_defaults
                .options
                .microsoft
                .as_ref()
                .map(|options| options.tenant.as_str()),
            Some("common")
        );

        let qq = kinds
            .iter()
            .find(|kind| kind.kind == ExternalAuthProviderKind::Qq)
            .expect("QQ descriptor");
        assert!(!qq.create_defaults.require_email_verified);
        assert_eq!(qq.create_defaults.display_name, "QQ");
        assert_eq!(
            qq.create_defaults.options,
            ExternalAuthProviderOptions::default()
        );
    }
}
