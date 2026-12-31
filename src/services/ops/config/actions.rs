//! 运行时系统配置动作服务：执行设置界面触发的内建动作（SMTP 测试、CLI 探测、
//! WOPI discovery 导入、aria2 RPC 探测）并统一记录审计。

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use crate::api::api_error_code::ApiErrorCode;
use crate::config::preview_apps as apps;
use crate::config::{media_processing, operations};
use crate::db::repository::user_repo;
use crate::errors::{AsterError, MapAsterErr, Result, validation_error_with_code};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::{
    mail::audit as mail_audit,
    mail::sender,
    media::processing,
    ops::audit::{self, AuditContext},
    preview::wopi,
    task,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use super::system::set;

/// Action target key identifying the mail configuration subsystem.
pub const MAIL_CONFIG_ACTION_KEY: &str = "mail";
const PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT: &str = "__wopi_discovery__";

/// A built-in action that can be invoked on a config target from the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum ConfigActionType {
    /// Rebuild the WOPI preview app registry from a discovery URL.
    BuildWopiDiscoveryPreviewConfig,
    /// Send a test email through the configured SMTP settings.
    SendTestEmail,
    /// Probe the configured `vips` CLI command.
    TestVipsCli,
    /// Probe the configured `ffmpeg` CLI command.
    TestFfmpegCli,
    /// Probe the configured `ffprobe` CLI command.
    TestFfprobeCli,
    /// Probe the configured aria2 RPC endpoint.
    TestAria2Rpc,
}

impl ConfigActionType {
    /// Returns the canonical snake_case action identifier used in audit details.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuildWopiDiscoveryPreviewConfig => "build_wopi_discovery_preview_config",
            Self::SendTestEmail => "send_test_email",
            Self::TestVipsCli => "test_vips_cli",
            Self::TestFfmpegCli => "test_ffmpeg_cli",
            Self::TestFfprobeCli => "test_ffprobe_cli",
            Self::TestAria2Rpc => "test_aria2_rpc",
        }
    }
}

/// Outcome of a successful config action, presented back to the admin UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigActionResult {
    /// Human-readable result message, already localized for display.
    pub message: String,
    /// Recipient address for mail actions; empty for other action kinds.
    pub target_email: Option<String>,
    /// Computed payload (e.g. the rebuilt preview apps JSON) when the action produces one.
    pub value: Option<String>,
}

/// Inputs for executing one config action against a config target key.
#[derive(Debug, Clone, Copy)]
pub struct ExecuteConfigActionInput<'a> {
    /// Config key identifying the action target (e.g. [`MAIL_CONFIG_ACTION_KEY`]).
    pub key: &'a str,
    /// Action to perform; must be supported by the target key.
    pub action: ConfigActionType,
    /// ID of the authenticated user triggering the action, for audit logging.
    pub actor_user_id: i64,
    /// Unsaved editor values; preferred over stored runtime config values.
    pub draft_values: Option<&'a BTreeMap<String, String>>,
    /// Optional recipient overriding the actor's own email for the test email action.
    pub target_email: Option<&'a str>,
    /// Optional config value override for the target key, replacing the stored value.
    pub value: Option<&'a str>,
    /// WOPI discovery document URL for the discovery import action.
    pub discovery_url: Option<&'a str>,
}

/// Executes the action selected by `input.key` and records a config action audit entry.
pub async fn execute_action_with_audit(
    state: &impl MailRuntimeState,
    input: ExecuteConfigActionInput<'_>,
    audit_ctx: &AuditContext,
) -> Result<ConfigActionResult> {
    let ExecuteConfigActionInput {
        key,
        action,
        actor_user_id,
        draft_values,
        target_email,
        value,
        discovery_url,
    } = input;
    let action_result = match key {
        MAIL_CONFIG_ACTION_KEY => {
            execute_mail_action(state, action, actor_user_id, target_email, audit_ctx).await
        }
        crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY => {
            execute_preview_app_action(state, action, actor_user_id, value, discovery_url).await
        }
        media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY => {
            execute_media_processing_action(state, action, actor_user_id, value).await
        }
        operations::OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY => {
            execute_offline_download_action(state, action, actor_user_id, value, draft_values).await
        }
        _ => Err(AsterError::record_not_found(format!(
            "config action target '{key}'"
        ))),
    }?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::ConfigActionExecute,
        audit::AuditEntityType::SystemConfig,
        None,
        Some(input.key),
        || {
            audit::details(audit::ConfigActionDetails {
                action: input.action.as_str(),
                target_email: action_result.target_email.as_deref(),
            })
        },
    )
    .await;
    Ok(action_result)
}

async fn execute_offline_download_action(
    state: &impl SharedRuntimeState,
    action: ConfigActionType,
    actor_user_id: i64,
    value: Option<&str>,
    draft_values: Option<&BTreeMap<String, String>>,
) -> Result<ConfigActionResult> {
    match action {
        ConfigActionType::TestAria2Rpc => {
            if let Some(value) = value {
                crate::config::offline_download::parse_offline_download_engine_registry_config_value(
                    value,
                )?;
            }

            let rpc_url = offline_download_action_config_value(
                state,
                draft_values,
                operations::OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY,
            )
            .map(|value| operations::normalize_offline_download_aria2_rpc_url_config_value(&value))
            .transpose()?
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                AsterError::validation_error(
                    "offline_download_aria2_rpc_url is required to test aria2 RPC",
                )
            })?;
            let draft_secret = draft_values
                .and_then(|values| values.get(operations::OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY));
            let rpc_secret = match draft_secret {
                Some(secret) => Some(secret.clone()),
                None => {
                    let saved_secret = state
                        .runtime_config()
                        .get(operations::OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY);
                    let saved_url = state
                        .runtime_config()
                        .get(operations::OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY)
                        .map(|value| {
                            operations::normalize_offline_download_aria2_rpc_url_config_value(
                                &value,
                            )
                        })
                        .transpose()?;
                    let has_saved_secret = saved_secret
                        .as_ref()
                        .is_some_and(|secret| !secret.trim().is_empty());
                    if has_saved_secret && saved_url.as_deref() != Some(rpc_url.as_str()) {
                        return Err(AsterError::validation_error(
                            "provide an explicit draft aria2 secret when testing a different RPC endpoint",
                        ));
                    }
                    saved_secret
                }
            };
            let rpc_secret = rpc_secret
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            let request_timeout = offline_download_action_config_value(
                state,
                draft_values,
                operations::OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY,
            )
            .map(|value| {
                operations::normalize_interval_config_value(
                    operations::OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY,
                    &value,
                )
            })
            .transpose()?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| {
                operations::offline_download_aria2_request_timeout_secs(state.runtime_config())
            })
            .max(1);
            let request_timeout = std::time::Duration::from_secs(request_timeout);

            tracing::debug!(
                actor_user_id,
                action = %action.as_str(),
                rpc_url = %rpc_url,
                "config: executing offline download action"
            );

            let message = task::offline_download::probe_aria2_rpc(
                task::offline_download::ProbeAria2RpcInput {
                    rpc_url,
                    rpc_secret,
                    request_timeout,
                },
            )
            .await
            .map_err(aria2_rpc_probe_error)?;

            Ok(ConfigActionResult {
                message,
                target_email: None,
                value: None,
            })
        }
        ConfigActionType::BuildWopiDiscoveryPreviewConfig
        | ConfigActionType::SendTestEmail
        | ConfigActionType::TestVipsCli
        | ConfigActionType::TestFfmpegCli
        | ConfigActionType::TestFfprobeCli => Err(AsterError::validation_error(format!(
            "action '{}' is not supported for '{}'",
            action.as_str(),
            operations::OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY
        ))),
    }
}

fn offline_download_action_config_value(
    state: &impl SharedRuntimeState,
    draft_values: Option<&BTreeMap<String, String>>,
    key: &str,
) -> Option<String> {
    draft_values
        .and_then(|values| values.get(key))
        .cloned()
        .or_else(|| state.runtime_config().get(key))
}

fn aria2_rpc_probe_error(error: AsterError) -> AsterError {
    if error.api_error_code_override() == Some(ApiErrorCode::OfflineDownloadAria2RpcAuthFailed) {
        return validation_error_with_code(
            ApiErrorCode::OfflineDownloadAria2RpcAuthFailed,
            "aria2 RPC authentication failed: check offline_download_aria2_rpc_secret",
        );
    }

    // aster-allow(message-classification): display only: drops the transient prefix before echoing
    // the message
    let message = error
        .message()
        .strip_prefix("transient: ")
        .unwrap_or_else(|| error.message());
    validation_error_with_code(
        ApiErrorCode::OfflineDownloadAria2RpcProbeFailed,
        format!("aria2 RPC probe failed: {message}"),
    )
}

async fn execute_mail_action(
    state: &impl MailRuntimeState,
    action: ConfigActionType,
    actor_user_id: i64,
    target_email: Option<&str>,
    audit_ctx: &AuditContext,
) -> Result<ConfigActionResult> {
    match action {
        ConfigActionType::SendTestEmail => {
            let actor =
                user_repo::find_by_id(state.writer_db(), state.account_store(), actor_user_id)
                    .await?;
            let requested_target = target_email.unwrap_or(&actor.email);
            let normalized_target = requested_target
                .parse::<aster_forge_mail::MailFromAddress>()
                .map(|address| address.into_string())
                .map_err(|error| AsterError::validation_error(error.to_string()))?;
            if normalized_target.is_empty() {
                return Err(AsterError::validation_error("target_email is required"));
            }

            tracing::debug!(
                actor_user_id,
                actor_username = %actor.username,
                target_email = %normalized_target,
                action = %action.as_str(),
                "config: executing mail action"
            );

            let result =
                sender::send_test_email(state, &normalized_target, Some(&actor.username)).await;
            let ip_address = audit_ctx.ip_address.as_deref();
            let user_agent = audit_ctx.user_agent.as_deref();
            match &result {
                Ok(()) => {
                    mail_audit::log_send(
                        state,
                        mail_audit::MailAuditInput {
                            actor_user_id,
                            ip_address,
                            user_agent,
                            to_address: &normalized_target,
                            to_name: None,
                            template_code: "smtp_test",
                            subject: Some("AsterDrive SMTP test"),
                            outbox_id: None,
                            attempt_count: None,
                            error: None,
                            correlation_id: None,
                        },
                    )
                    .await;
                }
                Err(error) => {
                    let error_message = error.to_string();
                    mail_audit::log_delivery_failed(
                        state,
                        mail_audit::MailAuditInput {
                            actor_user_id,
                            ip_address,
                            user_agent,
                            to_address: &normalized_target,
                            to_name: None,
                            template_code: "smtp_test",
                            subject: Some("AsterDrive SMTP test"),
                            outbox_id: None,
                            attempt_count: None,
                            error: Some(&error_message),
                            correlation_id: None,
                        },
                    )
                    .await;
                }
            }
            result?;

            Ok(ConfigActionResult {
                message: format!("Test email sent to {normalized_target}"),
                target_email: Some(normalized_target),
                value: None,
            })
        }
        ConfigActionType::BuildWopiDiscoveryPreviewConfig
        | ConfigActionType::TestVipsCli
        | ConfigActionType::TestFfmpegCli
        | ConfigActionType::TestFfprobeCli
        | ConfigActionType::TestAria2Rpc => Err(AsterError::validation_error(format!(
            "action '{}' is not supported for '{MAIL_CONFIG_ACTION_KEY}'",
            action.as_str()
        ))),
    }
}

async fn execute_preview_app_action(
    state: &impl SharedRuntimeState,
    action: ConfigActionType,
    actor_user_id: i64,
    value: Option<&str>,
    discovery_url: Option<&str>,
) -> Result<ConfigActionResult> {
    match action {
        ConfigActionType::BuildWopiDiscoveryPreviewConfig => {
            let raw_value = value.map(str::to_string).unwrap_or_else(|| {
                state
                    .runtime_config()
                    .get(crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY)
                    .unwrap_or_else(|| {
                        crate::config::preview_apps::DEFAULT_PUBLIC_PREVIEW_APPS_JSON.to_string()
                    })
            });
            let normalized = apps::normalize_public_preview_apps_config_value(&raw_value)?;
            let mut config: apps::PublicPreviewAppsConfig = serde_json::from_str(&normalized)
                .map_aster_err_ctx(
                    "failed to parse normalized preview apps config",
                    AsterError::internal_error,
                )?;

            let requested_discovery_url =
                discovery_url.map(str::trim).filter(|url| !url.is_empty());
            let Some(discovery_url) = requested_discovery_url else {
                return Err(AsterError::validation_error("discovery_url is required"));
            };
            build_wopi_discovery_preview_apps_into_config(state, &mut config, discovery_url)
                .await?;
            let serialized = serde_json::to_string_pretty(&config).map_aster_err_ctx(
                "failed to serialize imported preview apps config",
                AsterError::internal_error,
            )?;

            if value.is_none() {
                set(
                    state,
                    crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY,
                    &serialized,
                    actor_user_id,
                )
                .await?;
            }

            Ok(ConfigActionResult {
                message: format!(
                    "Built WOPI apps from {discovery_url} into the current app registry draft"
                ),
                target_email: None,
                value: Some(serialized),
            })
        }
        ConfigActionType::SendTestEmail
        | ConfigActionType::TestVipsCli
        | ConfigActionType::TestFfmpegCli
        | ConfigActionType::TestFfprobeCli
        | ConfigActionType::TestAria2Rpc => Err(AsterError::validation_error(format!(
            "action '{}' is not supported for '{}'",
            action.as_str(),
            crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY
        ))),
    }
}

async fn execute_media_processing_action(
    state: &impl SharedRuntimeState,
    action: ConfigActionType,
    actor_user_id: i64,
    value: Option<&str>,
) -> Result<ConfigActionResult> {
    match action {
        ConfigActionType::TestVipsCli => {
            let raw_value = value.map(str::to_string).unwrap_or_else(|| {
                state
                    .runtime_config()
                    .get(media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY)
                    .unwrap_or_else(media_processing::default_media_processing_registry_json)
            });
            let command = media_processing::vips_command_from_registry_value(&raw_value)?;

            tracing::debug!(
                actor_user_id,
                action = %action.as_str(),
                command = %command,
                "config: executing media processing action"
            );

            let message = processing::probe_vips_cli_command(&command).await?;

            Ok(ConfigActionResult {
                message,
                target_email: None,
                value: None,
            })
        }
        ConfigActionType::TestFfmpegCli => {
            let raw_value = value.map(str::to_string).unwrap_or_else(|| {
                state
                    .runtime_config()
                    .get(media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY)
                    .unwrap_or_else(media_processing::default_media_processing_registry_json)
            });
            let command = media_processing::ffmpeg_command_from_registry_value(&raw_value)?;

            tracing::debug!(
                actor_user_id,
                action = %action.as_str(),
                command = %command,
                "config: executing media processing action"
            );

            let message = processing::probe_ffmpeg_cli_command(&command).await?;

            Ok(ConfigActionResult {
                message,
                target_email: None,
                value: None,
            })
        }
        ConfigActionType::TestFfprobeCli => {
            let raw_value = value.map(str::to_string).unwrap_or_else(|| {
                state
                    .runtime_config()
                    .get(media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY)
                    .unwrap_or_else(media_processing::default_media_processing_registry_json)
            });
            let command = media_processing::ffprobe_command_from_registry_value(&raw_value)?;

            tracing::debug!(
                actor_user_id,
                action = %action.as_str(),
                command = %command,
                "config: executing media processing action"
            );

            let message =
                crate::services::media::metadata::probe_ffprobe_cli_command(&command).await?;

            Ok(ConfigActionResult {
                message,
                target_email: None,
                value: None,
            })
        }
        ConfigActionType::BuildWopiDiscoveryPreviewConfig
        | ConfigActionType::SendTestEmail
        | ConfigActionType::TestAria2Rpc => Err(AsterError::validation_error(format!(
            "action '{}' is not supported for '{}'",
            action.as_str(),
            media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY
        ))),
    }
}

async fn build_wopi_discovery_preview_apps_into_config(
    state: &impl SharedRuntimeState,
    config: &mut apps::PublicPreviewAppsConfig,
    discovery_url: &str,
) -> Result<()> {
    let discovery_url = discovery_url.trim();
    if discovery_url.is_empty() {
        return Err(AsterError::validation_error("discovery_url is required"));
    }

    let discovered_apps = wopi::discover_apps(state, discovery_url).await?;
    let existing_generated_apps = config
        .apps
        .iter()
        .filter(|app| is_generated_wopi_discovery_app(app, discovery_url))
        .filter_map(|app| {
            generated_preview_app_suffix(&app.key).map(|suffix| (suffix.to_string(), app.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let imported_apps =
        build_imported_wopi_apps(discovery_url, &existing_generated_apps, discovered_apps)?;

    let mut next_apps = Vec::with_capacity(config.apps.len().saturating_add(imported_apps.len()));
    for app in &config.apps {
        if is_generated_wopi_discovery_app(app, discovery_url) {
            continue;
        }
        next_apps.push(app.clone());
    }

    next_apps.extend(imported_apps);
    config.apps = next_apps;
    Ok(())
}

fn build_imported_wopi_apps(
    discovery_url: &str,
    existing_generated_apps: &BTreeMap<String, apps::PublicPreviewAppDefinition>,
    discovered_apps: Vec<wopi::DiscoveredWopiApp>,
) -> Result<Vec<apps::PublicPreviewAppDefinition>> {
    let mut imported = Vec::new();

    for discovered_app in discovered_apps {
        let key = format!(
            "{}{}",
            generated_preview_app_key_prefix(discovery_url),
            discovered_app.key_suffix
        );
        let enabled = existing_generated_apps
            .get(&discovered_app.key_suffix)
            .map(|app| app.enabled)
            .unwrap_or(true);

        imported.push(apps::PublicPreviewAppDefinition {
            key,
            provider: apps::PreviewAppProvider::Wopi,
            icon: discovered_app
                .icon_url
                .unwrap_or_else(|| "/static/preview-apps/file.svg".to_string()),
            enabled,
            labels: BTreeMap::from([
                ("en".to_string(), discovered_app.label.clone()),
                ("zh".to_string(), discovered_app.label.clone()),
            ]),
            extensions: discovered_app.extensions,
            config: apps::PublicPreviewAppConfig {
                delimiter: None,
                mode: Some(apps::PreviewOpenMode::Iframe),
                url_template: None,
                allowed_origins: Vec::new(),
                action: Some(discovered_app.action),
                action_url: None,
                action_url_template: None,
                discovery_url: Some(discovery_url.to_string()),
                form_fields: BTreeMap::new(),
            },
        });
    }

    if imported.is_empty() {
        return Err(AsterError::validation_error(format!(
            "WOPI discovery '{discovery_url}' did not produce any importable apps"
        )));
    }

    Ok(imported)
}

fn is_generated_wopi_discovery_app(
    app: &apps::PublicPreviewAppDefinition,
    discovery_url: &str,
) -> bool {
    app.provider == apps::PreviewAppProvider::Wopi
        && app.key.contains(PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT)
        && app.config.discovery_url.as_deref() == Some(discovery_url)
}

fn generated_preview_app_key_prefix(discovery_url: &str) -> String {
    format!(
        "custom.wopi.{}{PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT}",
        discovery_key_segment(discovery_url)
    )
}

fn generated_preview_app_suffix(key: &str) -> Option<&str> {
    key.split_once(PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT)
        .map(|(_, suffix)| suffix)
        .filter(|suffix| !suffix.trim().is_empty())
}

fn discovery_key_segment(discovery_url: &str) -> String {
    let value = Url::parse(discovery_url)
        .ok()
        .map(|url| {
            let mut next = url.host_str().unwrap_or_default().to_string();
            if let Some(port) = url.port() {
                if !next.is_empty() {
                    next.push('.');
                }
                next.push_str(&port.to_string());
            }
            let path = url
                .path_segments()
                .map(|segments| {
                    segments
                        .filter(|segment| !segment.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .unwrap_or_default();
            if !path.is_empty() {
                if !next.is_empty() {
                    next.push('.');
                }
                next.push_str(&path);
            }
            next
        })
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| discovery_url.trim().to_string());
    slugify_preview_app_key_segment(&value)
}

fn slugify_preview_app_key_segment(value: &str) -> String {
    let mut slug = String::new();
    let mut last_was_separator = false;

    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_separator = false;
            continue;
        }

        if !last_was_separator {
            slug.push('.');
            last_was_separator = true;
        }
    }

    let trimmed = slug.trim_matches('.');
    if trimmed.is_empty() {
        "discovery".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT, build_imported_wopi_apps,
        generated_preview_app_key_prefix, generated_preview_app_suffix,
        is_generated_wopi_discovery_app,
    };
    use crate::config::preview_apps as apps;
    use crate::services::preview::wopi;
    use std::collections::BTreeMap;

    #[test]
    fn generated_preview_app_key_prefix_uses_reserved_segment() {
        assert_eq!(
            generated_preview_app_key_prefix("https://office.example.com/hosting/discovery"),
            format!(
                "custom.wopi.office.example.com.hosting.discovery{PREVIEW_APP_DISCOVERY_GENERATED_SEGMENT}"
            )
        );
    }

    #[test]
    fn build_imported_wopi_apps_preserves_existing_enabled_state() {
        let discovery_url = "http://localhost:8080/hosting/discovery";
        let existing_key =
            "custom.wopi.localhost.8080.hosting.discovery__wopi_discovery__word".to_string();
        let existing_generated = BTreeMap::from([(
            "word".to_string(),
            apps::PublicPreviewAppDefinition {
                key: existing_key,
                provider: apps::PreviewAppProvider::Wopi,
                icon: "http://localhost:8080/word.ico".to_string(),
                enabled: false,
                labels: BTreeMap::from([("en".to_string(), "Word".to_string())]),
                extensions: vec!["docx".to_string()],
                config: apps::PublicPreviewAppConfig {
                    mode: Some(apps::PreviewOpenMode::Iframe),
                    action: Some("view".to_string()),
                    discovery_url: Some(discovery_url.to_string()),
                    ..Default::default()
                },
            },
        )]);

        let imported = build_imported_wopi_apps(
            discovery_url,
            &existing_generated,
            vec![wopi::DiscoveredWopiApp {
                action: "view".to_string(),
                extensions: vec!["doc".to_string(), "docx".to_string()],
                icon_url: Some("http://localhost:8080/word.ico".to_string()),
                key_suffix: "word".to_string(),
                label: "Word".to_string(),
            }],
        )
        .unwrap();

        assert_eq!(imported.len(), 1);
        assert_eq!(
            imported[0].key,
            "custom.wopi.localhost.8080.hosting.discovery__wopi_discovery__word"
        );
        assert!(!imported[0].enabled);
        assert_eq!(imported[0].config.action.as_deref(), Some("view"));
        assert_eq!(
            imported[0].config.discovery_url.as_deref(),
            Some(discovery_url)
        );
        assert_eq!(imported[0].extensions, vec!["doc", "docx"]);
    }

    #[test]
    fn build_imported_wopi_apps_enables_new_entries_by_default() {
        let imported = build_imported_wopi_apps(
            "http://localhost:8080/hosting/discovery",
            &BTreeMap::new(),
            vec![wopi::DiscoveredWopiApp {
                action: "view".to_string(),
                extensions: vec!["docx".to_string()],
                icon_url: Some("http://localhost:8080/word.ico".to_string()),
                key_suffix: "word".to_string(),
                label: "Word".to_string(),
            }],
        )
        .unwrap();

        assert_eq!(imported.len(), 1);
        assert!(imported[0].enabled);
    }

    #[test]
    fn generated_preview_app_suffix_extracts_suffix() {
        assert_eq!(
            generated_preview_app_suffix("custom.wopi.office.example.com__wopi_discovery__word"),
            Some("word")
        );
    }

    #[test]
    fn legacy_wopi_seed_is_not_treated_as_generated_app() {
        let discovery_url = "http://localhost:8080/hosting/discovery";
        let legacy_seed = apps::PublicPreviewAppDefinition {
            key: "custom.wopi.word".to_string(),
            provider: apps::PreviewAppProvider::Wopi,
            icon: "http://localhost:8080/word.ico".to_string(),
            enabled: true,
            labels: BTreeMap::from([("en".to_string(), "Word".to_string())]),
            extensions: Vec::new(),
            config: apps::PublicPreviewAppConfig {
                discovery_url: Some(discovery_url.to_string()),
                ..Default::default()
            },
        };

        assert!(!is_generated_wopi_discovery_app(
            &legacy_seed,
            discovery_url
        ));
    }
}
