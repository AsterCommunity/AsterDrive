use crate::api::api_error_code::ApiErrorCode;
use crate::config::site_url;
use crate::errors::{Result, validation_error_with_code};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::types::external_auth_provider::ExternalAuthCallbackMode;
use aster_forge_api::NullablePatch;
use aster_forge_external_auth::provider::ExternalAuthProviderKind;

use super::ExternalAuthRequestOrigin;

use super::REDACTED_SECRET;

pub(super) fn normalize_secret_create(value: Option<String>) -> Option<String> {
    value
        .map(|secret| secret.trim().to_string())
        .filter(|secret| !secret.is_empty() && secret != REDACTED_SECRET)
}

/// What a PATCH's `client_secret` asks for: keep the stored sealed secret, clear it, or
/// replace it with a new plaintext value to seal.
pub(super) enum SecretChange {
    /// The field was omitted or carried the redacted placeholder.
    Keep,
    /// The field was `null` or blank.
    Clear,
    /// The field carried a new secret to seal.
    Replace(String),
}

pub(super) fn secret_change(value: NullablePatch<String>) -> SecretChange {
    match value.into_option() {
        None => SecretChange::Keep,
        Some(None) => SecretChange::Clear,
        Some(Some(secret)) => {
            let trimmed = secret.trim();
            if trimmed.is_empty() {
                SecretChange::Clear
            } else if trimmed == REDACTED_SECRET {
                SecretChange::Keep
            } else {
                SecretChange::Replace(trimmed.to_string())
            }
        }
    }
}

pub const UNIFIED_CALLBACK_PATH: &str = "/api/v1/auth/external-auth/callback";

fn legacy_callback_path(provider_kind: ExternalAuthProviderKind, provider_key: &str) -> String {
    format!(
        "/api/v1/auth/external-auth/{}/{provider_key}/callback",
        provider_kind.as_str()
    )
}

/// Builds the absolute OAuth callback redirect URI for a provider from the request origin,
/// selecting the unified or legacy per-provider path according to the callback mode.
pub fn callback_redirect_uri(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    callback_mode: ExternalAuthCallbackMode,
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
) -> Result<String> {
    let path = match callback_mode {
        ExternalAuthCallbackMode::Legacy => legacy_callback_path(provider_kind, provider_key),
        ExternalAuthCallbackMode::Unified => UNIFIED_CALLBACK_PATH.to_string(),
    };
    callback_uri_for_path(state, origin, &path)
}

pub fn display_callback_uri(
    state: &impl SharedRuntimeState,
    origin: &ExternalAuthRequestOrigin,
    path: &str,
) -> Result<String> {
    let uri = site_url::public_app_url_for_request(
        state.runtime_config(),
        path,
        &origin.scheme,
        &origin.host,
    )
    .ok_or_else(|| {
        validation_error_with_code(
            ApiErrorCode::ExternalAuthCallbackRedirectUriRequired,
            "cannot build external auth callback redirect URI; configure public_site_url",
        )
    })?;
    if uri.starts_with('/') {
        return Err(validation_error_with_code(
            ApiErrorCode::ExternalAuthCallbackRedirectUriRequired,
            "external auth callback redirect URI must be absolute; configure public_site_url",
        ));
    }
    Ok(uri)
}

fn callback_uri_for_path(
    state: &impl SharedRuntimeState,
    origin: ExternalAuthRequestOrigin,
    path: &str,
) -> Result<String> {
    let uri = site_url::public_app_url_for_request(
        state.runtime_config(),
        path,
        &origin.scheme,
        &origin.host,
    )
    .ok_or_else(|| {
        validation_error_with_code(
            ApiErrorCode::ExternalAuthCallbackRedirectUriRequired,
            "cannot build external auth callback redirect URI; configure public_site_url",
        )
    })?;
    if uri.starts_with('/') {
        return Err(validation_error_with_code(
            ApiErrorCode::ExternalAuthCallbackRedirectUriRequired,
            "external auth callback redirect URI must be absolute; configure public_site_url",
        ));
    }
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_paths_are_mode_specific() {
        assert_eq!(
            legacy_callback_path(ExternalAuthProviderKind::Oidc, "provider-key"),
            "/api/v1/auth/external-auth/oidc/provider-key/callback"
        );
        assert_eq!(UNIFIED_CALLBACK_PATH, "/api/v1/auth/external-auth/callback");
    }
}
