//! 服务模块：`preview_link`。

use actix_web::http::header::HeaderValue;
use aster_forge_utils::url::RequestOrigin;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::config::site_url;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    files::{direct_link, file as file_ops},
    share::{
        load_shared_file_ignoring_download_limit, load_shared_folder_file_ignoring_download_limit,
    },
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::{file, share};
use aster_forge_crypto::HmacSha256Key;

const PREVIEW_LINK_TTL_SECS: i64 = 5 * 60;

/// Signed short-lived preview link returned to clients.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PreviewLinkInfo {
    /// Absolute or site-relative `/pv/{token}/{name}` URL to open the
    /// preview with.
    pub path: String,
    /// Instant the signed token expires, 5 minutes after issuance.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
    /// Quoted current-revision ETag, usable for conditional preview fetches.
    pub etag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PreviewSubject {
    File {
        file_id: i64,
    },
    /// Identifiers are not share credentials. Only this signed file-scoped delegation is public;
    /// the parent bearer remains on the server and is included only as MAC keying context.
    SharedFile {
        share_id: i64,
        file_id: i64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PreviewTokenPayload {
    subject: PreviewSubject,
    exp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
}

enum ResolvedPreviewTarget {
    File { file: file::Model },
    Shared { file: file::Model },
}

pub(crate) async fn create_token_for_file_in_scope_for_origin(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    request_origin: &RequestOrigin,
) -> Result<PreviewLinkInfo> {
    let file = storage::verify_file_access(state, scope, file_id).await?;
    let payload = build_payload(PreviewSubject::File { file_id: file.id });
    build_link_for_file(state, &file, &payload, Some(request_origin)).await
}

/// Mints a preview link for a file shared through a direct share token.
pub async fn create_token_for_shared_file(
    state: &impl SharedRuntimeState,
    share_token: &str,
) -> Result<PreviewLinkInfo> {
    let (share, file) = load_shared_file_ignoring_download_limit(state, share_token).await?;
    let payload = build_payload(PreviewSubject::SharedFile {
        share_id: share.id,
        file_id: file.id,
    });
    build_link_for_shared_file(state, &share, &file, &payload, None).await
}

/// Same as [`create_token_for_shared_file`], but the request origin is
/// matched against the configured public site URLs to build an absolute link.
pub async fn create_token_for_shared_file_for_origin(
    state: &impl SharedRuntimeState,
    share_token: &str,
    request_origin: &RequestOrigin,
) -> Result<PreviewLinkInfo> {
    let (share, file) = load_shared_file_ignoring_download_limit(state, share_token).await?;
    let payload = build_payload(PreviewSubject::SharedFile {
        share_id: share.id,
        file_id: file.id,
    });
    build_link_for_shared_file(state, &share, &file, &payload, Some(request_origin)).await
}

/// Mints a preview link for a file inside a folder shared by
/// `share_token`, after verifying the file belongs to the shared tree.
pub async fn create_token_for_shared_folder_file(
    state: &impl SharedRuntimeState,
    share_token: &str,
    file_id: i64,
) -> Result<PreviewLinkInfo> {
    let (share, file) =
        load_shared_folder_file_ignoring_download_limit(state, share_token, file_id).await?;
    let payload = build_payload(PreviewSubject::SharedFile {
        share_id: share.id,
        file_id: file.id,
    });
    build_link_for_shared_file(state, &share, &file, &payload, None).await
}

/// Same as [`create_token_for_shared_folder_file`], but the request
/// origin is matched against the configured public site URLs to build an
/// absolute link.
pub async fn create_token_for_shared_folder_file_for_origin(
    state: &impl SharedRuntimeState,
    share_token: &str,
    file_id: i64,
    request_origin: &RequestOrigin,
) -> Result<PreviewLinkInfo> {
    let (share, file) =
        load_shared_folder_file_ignoring_download_limit(state, share_token, file_id).await?;
    let payload = build_payload(PreviewSubject::SharedFile {
        share_id: share.id,
        file_id: file.id,
    });
    build_link_for_shared_file(state, &share, &file, &payload, Some(request_origin)).await
}

pub(crate) async fn download_file(
    state: &PrimaryAppState,
    token: &str,
    requested_name: &str,
    if_none_match: Option<&str>,
    range_header: Option<&HeaderValue>,
) -> Result<file_ops::DownloadOutcome> {
    let resolved = resolve_token(state, token).await?;
    let authorized = match &resolved {
        ResolvedPreviewTarget::File { file, .. } => file,
        ResolvedPreviewTarget::Shared { file, .. } => file,
    };
    let (file, blob, revision) =
        file_ops::load_current_download_snapshot(state, authorized.id).await?;
    if file.deleted_at.is_some()
        || file.owner_user_id != authorized.owner_user_id
        || file.team_id != authorized.team_id
        || file.folder_id != authorized.folder_id
    {
        return Err(AsterError::share_not_found(
            "preview target changed after token validation",
        ));
    }
    direct_link::validate_public_file_name(&file, requested_name)?;
    let range = file_ops::resolve_range_for_download_snapshot(&file, range_header)?;
    file_ops::build_download_outcome_with_disposition_and_range(
        state,
        &file,
        &blob,
        file_ops::DownloadDisposition::Inline,
        if_none_match,
        range,
        &revision.etag,
    )
    .await
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn build_payload(subject: PreviewSubject) -> PreviewTokenPayload {
    PreviewTokenPayload {
        subject,
        exp: (Utc::now()
            .checked_add_signed(Duration::seconds(PREVIEW_LINK_TTL_SECS))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC))
        .timestamp(),
        nonce: Some(aster_forge_utils::id::new_short_token()),
    }
}

async fn build_link_for_file(
    state: &impl SharedRuntimeState,
    file: &file::Model,
    payload: &PreviewTokenPayload,
    request_origin: Option<&RequestOrigin>,
) -> Result<PreviewLinkInfo> {
    let token = encode_file_token(file, payload, &state.config().auth.direct_link_secret)?;
    let etag = canonical_file_etag(state, file).await?;
    Ok(PreviewLinkInfo {
        path: preview_path(state.runtime_config(), &token, &file.name, request_origin),
        expires_at: decode_expiry(payload.exp)?,
        etag,
    })
}

async fn build_link_for_shared_file(
    state: &impl SharedRuntimeState,
    share: &share::Model,
    file: &file::Model,
    payload: &PreviewTokenPayload,
    request_origin: Option<&RequestOrigin>,
) -> Result<PreviewLinkInfo> {
    let token = encode_shared_token(
        share,
        file,
        payload,
        &state.config().auth.direct_link_secret,
    )?;
    let etag = canonical_file_etag(state, file).await?;
    Ok(PreviewLinkInfo {
        path: preview_path(state.runtime_config(), &token, &file.name, request_origin),
        expires_at: decode_expiry(payload.exp)?,
        etag,
    })
}

async fn canonical_file_etag(
    state: &impl SharedRuntimeState,
    file: &file::Model,
) -> Result<String> {
    let etag =
        crate::db::repository::revision_repo::current_etag(state.reader_db(), file.id).await?;
    Ok(format!("\"{etag}\""))
}

fn preview_path(
    runtime_config: &crate::config::RuntimeConfig,
    token: &str,
    file_name: &str,
    request_origin: Option<&RequestOrigin>,
) -> String {
    let path = format!("/pv/{token}/{}", urlencoding::encode(file_name));
    request_origin
        .and_then(|origin| site_url::public_app_url_for_origin(runtime_config, &path, origin))
        .unwrap_or_else(|| site_url::public_app_url_or_path(runtime_config, &path))
}

fn encode_file_token(
    file: &file::Model,
    payload: &PreviewTokenPayload,
    secret: &str,
) -> Result<String> {
    let payload_segment = encode_payload(payload)?;
    let signature = sign_file_payload(file, &payload_segment, secret)?;
    Ok(format!("{payload_segment}.{signature}"))
}

fn encode_shared_token(
    share: &share::Model,
    file: &file::Model,
    payload: &PreviewTokenPayload,
    secret: &str,
) -> Result<String> {
    let payload_segment = encode_payload(payload)?;
    let signature = sign_shared_payload(share, file, &payload_segment, secret)?;
    Ok(format!("{payload_segment}.{signature}"))
}

fn encode_payload(payload: &PreviewTokenPayload) -> Result<String> {
    let bytes = serde_json::to_vec(payload)
        .map_aster_err_ctx("failed to encode preview token", AsterError::internal_error)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn resolve_token(
    state: &impl SharedRuntimeState,
    token: &str,
) -> Result<ResolvedPreviewTarget> {
    let (payload_segment, signature) = split_token(token)?;
    let payload = decode_payload(payload_segment)?;
    let expires_at = decode_expiry(payload.exp)?;
    if expires_at <= Utc::now() {
        return Err(AsterError::share_expired("preview link expired"));
    }

    match &payload.subject {
        PreviewSubject::File { file_id } => {
            let file = direct_link::load_public_file(state, *file_id).await?;
            if !verify_file_payload(
                &file,
                payload_segment,
                signature,
                &state.config().auth.direct_link_secret,
            )? {
                return Err(AsterError::share_not_found(
                    "preview link token signature mismatch",
                ));
            }
            Ok(ResolvedPreviewTarget::File { file })
        }
        PreviewSubject::SharedFile { share_id, file_id } => {
            // Load authoritative share metadata by internal ID. Never serialize or accept the
            // parent's bearer as a preview claim. Unknown legacy bearer-bearing payloads fail
            // closed; these URLs last five minutes and callers can request a fresh delegation.
            let share =
                crate::db::repository::share_repo::find_by_id(state.writer_db(), *share_id).await?;
            let file = direct_link::load_public_file(state, *file_id).await?;
            if !verify_shared_payload(
                &share,
                &file,
                payload_segment,
                signature,
                &state.config().auth.direct_link_secret,
            )? {
                return Err(AsterError::share_not_found(
                    "preview link token signature mismatch",
                ));
            }
            // Authorize against the share's current file/root and team lifecycle. An ID cannot
            // substitute another child, and moving the file out of the shared tree invalidates it.
            let access = crate::services::workspace::scope::authorize_share_resources_on(
                state.writer_db(),
                &share,
            )
            .await?;
            access.file_on(state.writer_db(), &file).await?;
            Ok(ResolvedPreviewTarget::Shared { file })
        }
    }
}

fn split_token(token: &str) -> Result<(&str, &str)> {
    let (payload_segment, signature) = token
        .split_once('.')
        .ok_or_else(|| AsterError::share_not_found("invalid preview link token"))?;
    if payload_segment.is_empty() || signature.is_empty() {
        return Err(AsterError::share_not_found("invalid preview link token"));
    }
    Ok((payload_segment, signature))
}

fn decode_payload(payload_segment: &str) -> Result<PreviewTokenPayload> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_segment)
        .map_aster_err_with(|| AsterError::share_not_found("invalid preview link token"))?;
    serde_json::from_slice::<PreviewTokenPayload>(&bytes)
        .map_aster_err_with(|| AsterError::share_not_found("invalid preview link token"))
}

fn decode_expiry(exp: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(exp, 0)
        .ok_or_else(|| AsterError::share_not_found("invalid preview link expiry"))
}

fn file_scope_signature(file: &file::Model) -> Result<String> {
    if let Some(team_id) = file.team_id {
        Ok(format!("team:{team_id}"))
    } else {
        Ok(format!(
            "user:{}",
            file.owner_user_id
                .ok_or_else(|| AsterError::auth_forbidden("file has no personal owner"))?
        ))
    }
}

fn file_payload_message(file: &file::Model, payload_segment: &str) -> Result<String> {
    Ok(format!(
        "preview_link:file:{}:{}:{payload_segment}",
        file_scope_signature(file)?,
        file.id
    ))
}

fn shared_payload_message(
    share: &share::Model,
    file: &file::Model,
    payload_segment: &str,
) -> Result<String> {
    // Password and resource-scope edits invalidate already delegated reads. Only their keyed
    // digest is disclosed: the raw password hash and parent bearer never leave this function.
    Ok(format!(
        "preview_link:share:{}:password:{}:scope:{}:target:{}:root:{}:{}:{}:{payload_segment}",
        share.token,
        share.password.as_deref().unwrap_or_default(),
        file_scope_signature(file)?,
        share.file_id.unwrap_or_default(),
        share.folder_id.unwrap_or_default(),
        share.id,
        file.id,
    ))
}

fn preview_link_key(secret: &str) -> Result<HmacSha256Key> {
    HmacSha256Key::new(secret.as_bytes())
        .ok_or_else(|| AsterError::config_error("auth.direct_link_secret must not be empty"))
}

fn sign_file_payload(file: &file::Model, payload_segment: &str, secret: &str) -> Result<String> {
    let message = file_payload_message(file, payload_segment)?;
    let tag = preview_link_key(secret)?.mac(&[message.as_bytes()]);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&tag[..]))
}

fn sign_shared_payload(
    share: &share::Model,
    file: &file::Model,
    payload_segment: &str,
    secret: &str,
) -> Result<String> {
    let message = shared_payload_message(share, file, payload_segment)?;
    let tag = preview_link_key(secret)?.mac(&[message.as_bytes()]);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&tag[..]))
}

fn verify_file_payload(
    file: &file::Model,
    payload_segment: &str,
    signature: &str,
    secret: &str,
) -> Result<bool> {
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .map_aster_err_with(|| AsterError::share_not_found("invalid preview link token"))?;
    let message = file_payload_message(file, payload_segment)?;
    Ok(preview_link_key(secret)?
        .verify(&[message.as_bytes()], &decoded)
        .is_ok())
}

fn verify_shared_payload(
    share: &share::Model,
    file: &file::Model,
    payload_segment: &str,
    signature: &str,
    secret: &str,
) -> Result<bool> {
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .map_aster_err_with(|| AsterError::share_not_found("invalid preview link token"))?;
    let message = shared_payload_message(share, file, payload_segment)?;
    Ok(preview_link_key(secret)?
        .verify(&[message.as_bytes()], &decoded)
        .is_ok())
}

#[cfg(test)]
mod tests {
    use super::{
        PreviewSubject, build_payload, decode_payload, encode_payload, preview_path,
        sign_file_payload, sign_shared_payload, split_token, verify_file_payload,
        verify_shared_payload,
    };
    use crate::config::RuntimeConfig;
    use crate::config::definitions::CONFIG_CATEGORY_SITE;
    use aster_drive_model::entities::{file, share};
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use base64::Engine;
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: CONFIG_CATEGORY_SITE.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    fn req_origin(host: &str) -> aster_forge_utils::url::RequestOrigin {
        aster_forge_utils::net::TrustedProxies::default().request_origin(
            "192.0.2.10".parse().unwrap(),
            aster_forge_utils::net::OriginFields {
                scheme: aster_forge_utils::net::Scheme::Https,
                host: Some(host),
                forwarded_proto: None,
                forwarded_host: None,
            },
        )
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn test_file() -> file::Model {
        aster_drive_model::entities::file::Model {
            id: 1,
            name: "test.txt".to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new("test.txt").key(),
            folder_id: None,
            team_id: None,
            blob_id: 1,
            size: 100,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            compound_extension: None,
            file_category: aster_forge_file_classification::FileCategory::Document,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn test_share() -> share::Model {
        share::Model {
            id: 3,
            token: "tok".to_string(),
            user_id: 1,
            team_id: None,
            file_id: Some(2),
            folder_id: None,
            password: None,
            expires_at: None,
            max_downloads: 0,
            download_count: 0,
            view_count: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// The Forge HMAC helpers must produce the exact bytes the preview-link format always used.
    #[test]
    fn preview_link_signature_bytes_are_pinned() {
        let file = test_file();
        let share = test_share();
        let file_signature = sign_file_payload(&file, "payload", "secret").unwrap();
        assert_eq!(
            file_signature,
            "onKgWHjvkGRpKBnuR0Qh5XoMFJhW97dkpmWAD5YbgCI"
        );
        assert!(verify_file_payload(&file, "payload", &file_signature, "secret").unwrap());
        let shared_signature = sign_shared_payload(&share, &file, "payload", "secret").unwrap();
        assert_eq!(
            shared_signature,
            "FrSDNlGMS_IdGMdzq-xnOXeAQKARsrPVFqt6U2oS-6o"
        );
        assert!(
            verify_shared_payload(&share, &file, "payload", &shared_signature, "secret").unwrap()
        );

        let long_secret =
            "long-secret-key-0123456789abcdefghijklmnopqrstuvwxyz-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let file_long = sign_file_payload(&file, "payload", long_secret).unwrap();
        assert_eq!(file_long, "2a8BYltpyoQj__Howgnw7YH_GwuHI2OMQW9pSM1bh80");
        assert!(verify_file_payload(&file, "payload", &file_long, long_secret).unwrap());
        let shared_long = sign_shared_payload(&share, &file, "payload", long_secret).unwrap();
        assert_eq!(shared_long, "cD_gHhZ8l-DKtLkqS_fA9q-U5yLASw57yD7puRPD4es");
        assert!(
            verify_shared_payload(&share, &file, "payload", &shared_long, long_secret).unwrap()
        );
    }

    #[test]
    fn preview_path_encodes_file_name() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(
            preview_path(&runtime_config, "abc", "deck final.pptx", None),
            "/pv/abc/deck%20final.pptx"
        );
    }

    #[test]
    fn preview_path_uses_public_site_url_when_configured() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            crate::config::site_url::PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com"]"#,
        ));

        assert_eq!(
            preview_path(&runtime_config, "abc", "deck final.pptx", None),
            "https://drive.example.com/pv/abc/deck%20final.pptx"
        );
    }

    #[test]
    fn preview_path_uses_matching_request_origin_from_public_site_url_list() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            crate::config::site_url::PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com","https://panel.example.com"]"#,
        ));

        assert_eq!(
            preview_path(
                &runtime_config,
                "abc",
                "deck final.pptx",
                Some(&req_origin("panel.example.com")),
            ),
            "https://panel.example.com/pv/abc/deck%20final.pptx"
        );
        assert_eq!(
            preview_path(
                &runtime_config,
                "abc",
                "deck final.pptx",
                Some(&req_origin("evil.example.com")),
            ),
            "https://drive.example.com/pv/abc/deck%20final.pptx"
        );
    }

    #[test]
    fn split_token_rejects_invalid_value() {
        assert!(split_token("invalid").is_err());
        assert!(split_token(".sig").is_err());
        assert!(split_token("payload.").is_err());
    }

    #[test]
    fn decode_payload_rejects_garbage() {
        assert!(decode_payload("%%%").is_err());
    }

    #[test]
    fn preview_payload_nonce_makes_each_token_unique() {
        let payload_a = build_payload(PreviewSubject::File { file_id: 1 });
        let payload_b = build_payload(PreviewSubject::File { file_id: 1 });

        let encoded_a = encode_payload(&payload_a).expect("preview payload should encode");
        let encoded_b = encode_payload(&payload_b).expect("preview payload should encode");

        assert_ne!(encoded_a, encoded_b);
        assert!(payload_a.nonce.is_some());
        assert!(payload_b.nonce.is_some());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn decode_payload_accepts_legacy_payload_with_usage_limit_fields() {
        let legacy_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "subject": {
                    "kind": "file",
                    "file_id": 1
                },
                "exp": Utc::now().timestamp() + 60,
                "max_uses": 5
            })
            .to_string(),
        );

        let decoded = decode_payload(&legacy_payload).expect("legacy payload should decode");

        assert!(decoded.nonce.is_none());
    }
}
