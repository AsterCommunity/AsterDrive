//! 服务模块：`direct_link`。

use actix_web::http::header::HeaderValue;
use base64::Engine;
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::db::repository::{file_repo, team_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    files::file as file_ops,
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::file;
use aster_forge_utils::numbers::{u64_to_usize, usize_to_u64};

const BASE62: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const DIRECT_LINK_SIG_LEN: usize = 6;
const DIRECT_LINK_V2_PREFIX: &str = "v2";

/// Direct-link token returned after minting a public download link.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct DirectLinkTokenInfo {
    /// Opaque signed token to append to a public direct-link URL.
    pub token: String,
}

pub(crate) async fn create_token_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<DirectLinkTokenInfo> {
    let file = storage::verify_file_access(state, scope, file_id).await?;
    let token = build_token(&file, &state.config().auth.direct_link_secret)?;
    Ok(DirectLinkTokenInfo { token })
}

pub(crate) async fn load_public_file(
    state: &impl SharedRuntimeState,
    file_id: i64,
) -> Result<file::Model> {
    let file = file_repo::find_by_id(state.reader_db(), file_id).await?;
    validate_file_scope(state, &file).await?;
    Ok(file)
}

pub(crate) async fn download_file(
    state: &PrimaryAppState,
    token: &str,
    requested_name: &str,
    force_download: bool,
    if_none_match: Option<&str>,
    range_header: Option<&HeaderValue>,
) -> Result<file_ops::DownloadOutcome> {
    let parsed = parse_token(token)?;
    let (file, blob, revision) =
        file_ops::load_current_download_snapshot(state, parsed.file_id()).await?;
    validate_file_scope(state, &file).await?;
    if !verify_token_signature(&file, &parsed, &state.config().auth.direct_link_secret)? {
        return Err(AsterError::share_not_found(
            "direct link token signature mismatch",
        ));
    }
    validate_public_file_name(&file, requested_name)?;
    let range = file_ops::resolve_range_for_download_snapshot(&file, range_header)?;
    let disposition = if force_download {
        file_ops::DownloadDisposition::Attachment
    } else {
        file_ops::DownloadDisposition::Inline
    };

    file_ops::build_download_outcome_with_disposition_and_range(
        state,
        &file,
        &blob,
        disposition,
        if_none_match,
        range,
        &revision.etag,
    )
    .await
}

fn build_token(file: &file::Model, secret: &str) -> Result<String> {
    let file_id = u64::try_from(file.id)
        .map_aster_err_with(|| AsterError::validation_error("file id must be non-negative"))?;
    let file_part = encode_base62(file_id);
    let signature = sign_v2_file(file, secret)?;
    Ok(format!("{DIRECT_LINK_V2_PREFIX}.{file_part}.{signature}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedDirectLinkToken<'a> {
    V2 { file_id: i64, signature: &'a str },
    // Legacy tokens are historical public direct links. They use the old compact
    // `<base62 file id><6-char signature>` shape, so they have no explicit
    // version marker. Keep verification support here to avoid breaking copied
    // links, but never mint new tokens in this format.
    // TODO(1.0.0): remove this variant and all legacy parsing/signature helpers.
    // Finding 59 is intentionally retained during 0.x, not cryptographically hardened.
    Legacy { file_id: i64, signature: &'a str },
}

impl ParsedDirectLinkToken<'_> {
    fn file_id(&self) -> i64 {
        match self {
            Self::V2 { file_id, .. } | Self::Legacy { file_id, .. } => *file_id,
        }
    }
}

fn parse_token(token: &str) -> Result<ParsedDirectLinkToken<'_>> {
    // New direct links are explicit and unambiguous:
    // `v2.<base62 file id>.<base64url HMAC-SHA256 signature>`.
    // The prefix lets us change token construction again later without guessing
    // where the file id ends.
    if let Some(rest) = token.strip_prefix("v2.") {
        let (file_part, signature) = rest
            .split_once('.')
            .ok_or_else(|| AsterError::share_not_found("invalid direct link token"))?;
        if file_part.is_empty() || signature.is_empty() {
            return Err(AsterError::share_not_found("invalid direct link token"));
        }
        let file_id = decode_base62_file_id(file_part)?;
        return Ok(ParsedDirectLinkToken::V2 { file_id, signature });
    }

    // No prefix means an old direct link. The old format appended a fixed-width
    // 6-character signature to the base62 file id, so parsing is only possible
    // by cutting the suffix. TODO(1.0.0): remove this compatibility branch and
    // reject all pre-v2 public direct links (product decision for finding 59).
    // Legacy tokens consist entirely of base62 ASCII. Validate before slicing
    // at a byte offset, so malformed Unicode can never reach str::split_at.
    if token.len() <= DIRECT_LINK_SIG_LEN || !token.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(AsterError::share_not_found("invalid direct link token"));
    }

    let Some(split_at) = token.len().checked_sub(DIRECT_LINK_SIG_LEN) else {
        return Err(AsterError::share_not_found("invalid direct link token"));
    };
    let Some((file_part, signature)) = token.split_at_checked(split_at) else {
        return Err(AsterError::share_not_found("invalid direct link token"));
    };
    let file_id = decode_base62_file_id(file_part)?;

    Ok(ParsedDirectLinkToken::Legacy { file_id, signature })
}

async fn validate_file_scope(state: &impl SharedRuntimeState, file: &file::Model) -> Result<()> {
    if file.deleted_at.is_some() {
        return Err(AsterError::file_not_found(format!(
            "file #{} is in trash",
            file.id
        )));
    }

    if let Some(team_id) = file.team_id {
        match team_repo::find_active_by_id(state.reader_db(), team_id).await {
            Ok(_) => {}
            Err(AsterError::RecordNotFound(_)) => {
                return Err(AsterError::share_not_found("direct link team is inactive"));
            }
            Err(error) => return Err(error),
        }
    } else {
        storage::ensure_personal_file_scope(file)?;
    }

    Ok(())
}

fn file_scope_signature(file: &file::Model) -> Result<String> {
    // Bind tokens to the namespace that owns the file, not just the file id.
    // That prevents a token from remaining valid if inconsistent data points
    // the same id at a different personal/team scope.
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

/// The HMAC-SHA256 message of a v2 direct link: a purpose string, scope and file id, so the
/// same secret cannot accidentally sign another token family.
fn direct_link_message(file: &file::Model) -> Result<String> {
    Ok(format!(
        "direct_link:v2:{}:{}",
        file_scope_signature(file)?,
        file.id
    ))
}

fn direct_link_key(secret: &str) -> Result<aster_forge_crypto::HmacSha256Key> {
    aster_forge_crypto::HmacSha256Key::new(secret.as_bytes())
        .ok_or_else(|| AsterError::config_error("auth.direct_link_secret must not be empty"))
}

fn sign_v2_file(file: &file::Model, secret: &str) -> Result<String> {
    let message = direct_link_message(file)?;
    let tag = direct_link_key(secret)?.mac(&[message.as_bytes()]);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&tag[..]))
}

fn verify_token_signature(
    file: &file::Model,
    parsed: &ParsedDirectLinkToken<'_>,
    secret: &str,
) -> Result<bool> {
    match parsed {
        ParsedDirectLinkToken::V2 { signature, .. } => {
            let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(signature)
                .map_aster_err_with(|| AsterError::share_not_found("invalid direct link token"))?;
            let message = direct_link_message(file)?;
            Ok(direct_link_key(secret)?
                .verify(&[message.as_bytes()], &decoded)
                .is_ok())
        }
        ParsedDirectLinkToken::Legacy { signature, .. } => {
            // TODO(1.0.0): remove verification of the truncated 32-bit legacy
            // authenticator together with its parser and compatibility tests.
            // Compatibility only: legacy_signature_for_file reproduces the old
            // 6-character signature algorithm, but verification still depends
            // on auth.direct_link_secret, so rotating that secret invalidates
            // legacy links. New tokens never use this path.
            let expected = legacy_signature_for_file(file, secret)?;
            Ok(*signature == expected)
        }
    }
}

fn legacy_signature_for_file(file: &file::Model, secret: &str) -> Result<String> {
    // Historical algorithm for pre-v2 direct links:
    // SHA256("direct_link:{secret}:{scope}:{file_id}") -> first 32 bits ->
    // fixed-width base62. This is much weaker than v2 HMAC and remains here only
    // as a migration bridge for already-shared links.
    let scope_part = if let Some(team_id) = file.team_id {
        format!("team:{team_id}")
    } else {
        format!(
            "user:{}",
            file.owner_user_id
                .ok_or_else(|| AsterError::auth_forbidden("file has no personal owner"))?
        )
    };

    let mut hasher = aster_forge_crypto::Sha256Hasher::new();
    hasher.update(format!("direct_link:{secret}:{scope_part}:{}", file.id).as_bytes());
    let digest = hasher.finalize();
    let signature_value = u64::from(u32::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3],
    ]));

    encode_base62_fixed(signature_value, DIRECT_LINK_SIG_LEN)
}

fn decode_base62_file_id(file_part: &str) -> Result<i64> {
    let file_id = decode_base62(file_part)
        .ok_or_else(|| AsterError::share_not_found("invalid direct link token"))?;
    i64::try_from(file_id)
        .map_aster_err_with(|| AsterError::share_not_found("invalid direct link token"))
}

fn encode_base62(mut value: u64) -> String {
    if value == 0 {
        return "a".to_string();
    }

    let mut encoded = Vec::new();
    while value > 0 {
        let digit_index = u64_to_usize(value % 62, "base62 digit index").unwrap_or(0);
        encoded.push(char::from(BASE62.get(digit_index).copied().unwrap_or(b'a')));
        value /= 62;
    }
    encoded.iter().rev().collect()
}

fn encode_base62_fixed(mut value: u64, width: usize) -> Result<String> {
    let default_digit = char::from(BASE62.first().copied().unwrap_or(b'a'));
    let mut encoded = vec![default_digit; width];
    for index in (0..width).rev() {
        let digit_index = u64_to_usize(value % 62, "base62 digit index")?;
        let digit = char::from(BASE62.get(digit_index).copied().unwrap_or(b'a'));
        let Some(slot) = encoded.get_mut(index) else {
            return Err(AsterError::internal_error(
                "direct link signature index out of range",
            ));
        };
        *slot = digit;
        value /= 62;
    }

    if value > 0 {
        return Err(AsterError::internal_error(
            "direct link signature overflowed fixed width",
        ));
    }

    Ok(encoded.into_iter().collect())
}

fn decode_base62(value: &str) -> Option<u64> {
    if value.is_empty() {
        return None;
    }

    let mut decoded = 0u64;
    for byte in value.bytes() {
        let digit = usize_to_u64(
            BASE62.iter().position(|candidate| *candidate == byte)?,
            "base62 digit index",
        )
        .ok()?;
        decoded = decoded.checked_mul(62)?.checked_add(digit)?;
    }
    Some(decoded)
}

pub(crate) fn validate_public_file_name(file: &file::Model, requested_name: &str) -> Result<()> {
    if requested_name == file.name {
        return Ok(());
    }

    if let Ok(decoded_name) = urlencoding::decode(requested_name)
        && decoded_name.as_ref() == file.name.as_str()
    {
        return Ok(());
    }

    Err(AsterError::share_not_found(format!(
        "direct link path mismatch for file #{}",
        file.id
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_tokens_reject_unicode_before_suffix_slicing() {
        for token in ["a猫aaaaa", "猫aaaaaa", "abcdef猫", "abcdef!", "éééé"] {
            assert!(parse_token(token).is_err(), "malformed token {token:?}");
        }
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn encode_base62_zero_returns_a() {
        assert_eq!(encode_base62(0), "a");
    }

    #[test]
    fn encode_base62_roundtrip() {
        let original: u64 = 12345678901234567890;
        let encoded = encode_base62(original);
        let decoded = decode_base62(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn decode_base62_empty_returns_none() {
        assert_eq!(decode_base62(""), None);
    }

    #[test]
    fn decode_base62_invalid_char_returns_none() {
        assert_eq!(decode_base62("!@#$"), None);
    }

    #[test]
    fn encode_base62_fixed_width_exact() {
        // value that fits exactly in 6 chars
        let value: u64 = 62 * 62 * 62; // small enough
        let encoded = encode_base62_fixed(value, 6).unwrap();
        assert_eq!(encoded.len(), 6);
    }

    #[test]
    fn encode_base62_fixed_overflow_fails() {
        // u64::MAX doesn't fit in 6 chars
        let result = encode_base62_fixed(u64::MAX, 6);
        assert!(result.is_err());
    }

    #[test]
    fn parse_token_valid_legacy() {
        // "a" encoded 0 + 6 char signature = "aaaaaa"
        let token = "baaaaaa"; // file_part + signature
        let parsed = parse_token(token).unwrap();
        assert_eq!(parsed.file_id(), 1); // "b" is 1 in base62
        assert_eq!(
            parsed,
            ParsedDirectLinkToken::Legacy {
                file_id: 1,
                signature: "aaaaaa"
            }
        );
    }

    #[test]
    fn build_token_uses_v2_hmac_signature() {
        let file = test_file();
        let token = build_token(&file, "secret").unwrap();
        let parsed = parse_token(&token).unwrap();

        assert!(token.starts_with("v2.b."));
        assert_eq!(parsed.file_id(), file.id);
        assert!(verify_token_signature(&file, &parsed, "secret").unwrap());
    }

    /// The Forge hashing helpers must produce the exact bytes the direct-link format always used.
    #[test]
    fn direct_link_token_bytes_are_pinned() {
        let file = test_file();
        assert_eq!(
            build_token(&file, "secret").unwrap(),
            "v2.b.aD2liUwdVCZQA24DOUdgiLhBqFVKLgGVDOLltYcnk_g"
        );
        assert_eq!(
            legacy_signature_for_file(&file, "secret").unwrap(),
            "dhVtom"
        );
        let long_secret =
            "long-secret-key-0123456789abcdefghijklmnopqrstuvwxyz-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        assert_eq!(
            build_token(&file, long_secret).unwrap(),
            "v2.b.NDugQOa8wx0NrwlNYAxZ3gVBhJMArcfHtS9xi4fFLq4"
        );
        let long_token = build_token(&file, long_secret).unwrap();
        let parsed_long = parse_token(&long_token).unwrap();
        assert!(verify_token_signature(&file, &parsed_long, long_secret).unwrap());
        assert!(build_token(&file, "").is_err());
    }

    #[test]
    fn verify_v2_token_rejects_tampered_signature() {
        let file = test_file();
        let token = build_token(&file, "secret").unwrap();
        let tampered = format!("{token}a");
        let parsed = parse_token(&tampered).unwrap();

        assert!(!verify_token_signature(&file, &parsed, "secret").unwrap());
    }

    #[test]
    fn verify_v2_token_rejects_jwt_secret_when_direct_link_secret_differs() {
        let file = test_file();
        let token = build_token(&file, "dedicated-direct-link-secret").unwrap();
        let parsed = parse_token(&token).unwrap();

        assert!(
            !verify_token_signature(&file, &parsed, "jwt-secret").unwrap(),
            "direct link tokens must not validate with auth.jwt_secret"
        );
    }

    #[test]
    fn verify_v2_token_rejects_wrong_scope() {
        let file = test_file();
        let mut other_file = test_file();
        other_file.owner_user_id = Some(2);
        let token = build_token(&file, "secret").unwrap();
        let parsed = parse_token(&token).unwrap();

        assert!(!verify_token_signature(&other_file, &parsed, "secret").unwrap());
    }

    #[test]
    fn verify_legacy_token_still_supported() {
        let file = test_file();
        let signature = legacy_signature_for_file(&file, "secret").unwrap();
        let parsed = ParsedDirectLinkToken::Legacy {
            file_id: file.id,
            signature: &signature,
        };

        assert!(verify_token_signature(&file, &parsed, "secret").unwrap());
    }

    #[test]
    fn verify_legacy_token_rejects_jwt_secret_when_direct_link_secret_differs() {
        let file = test_file();
        let signature = legacy_signature_for_file(&file, "dedicated-direct-link-secret").unwrap();
        let parsed = ParsedDirectLinkToken::Legacy {
            file_id: file.id,
            signature: &signature,
        };

        assert!(
            !verify_token_signature(&file, &parsed, "jwt-secret").unwrap(),
            "legacy direct links must also be scoped to direct_link_secret"
        );
    }

    #[test]
    fn parse_token_too_short_fails() {
        let result = parse_token("short");
        assert!(result.is_err());
    }

    #[test]
    fn validate_public_file_name_exact_match() {
        let file = test_file();
        assert!(validate_public_file_name(&file, "test.txt").is_ok());
    }

    #[test]
    fn validate_public_file_name_url_encoded_match() {
        let file = file::Model {
            name: "hello world.txt".to_string(),
            name_key: aster_forge_validation::name_key::FoldedName::new("hello world.txt").key(),
            ..test_file()
        };
        // URL encoded space as %20
        assert!(validate_public_file_name(&file, "hello%20world.txt").is_ok());
    }

    #[test]
    fn validate_public_file_name_mismatch_fails() {
        let file = test_file();
        assert!(validate_public_file_name(&file, "wrong.txt").is_err());
    }
}
