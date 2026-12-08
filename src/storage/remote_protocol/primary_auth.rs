use crate::db::repository::managed_follower_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::managed_follower;

use super::{
    INTERNAL_AUTH_ACCESS_KEY_HEADER, INTERNAL_AUTH_NONCE_HEADER, INTERNAL_AUTH_NONCE_TTL_SECS,
    INTERNAL_AUTH_SIGNATURE_HEADER, INTERNAL_AUTH_SKEW_SECS, INTERNAL_AUTH_TIMESTAMP_HEADER,
};

/// `body`：接收方已读完整 body 时传 `Some(bytes)`（签名覆盖其 digest）；
/// 流式 body 传 `None`（只接受空串占位与旧版格式）。
/// 签名声明的 body digest（见 master_binding::declared_body_sha256）。
fn declared_body_sha256(headers: &actix_web::http::header::HeaderMap) -> Result<String> {
    Ok(headers
        .get(crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned())
}

pub async fn authorize_remote_node_request<S: SharedRuntimeState>(
    state: &S,
    method: &actix_web::http::Method,
    path_and_query: &str,
    headers: &actix_web::http::header::HeaderMap,
    content_length: Option<u64>,
) -> Result<managed_follower::Model> {
    let access_key = header_value(headers, INTERNAL_AUTH_ACCESS_KEY_HEADER)?;
    let timestamp = header_value(headers, INTERNAL_AUTH_TIMESTAMP_HEADER)?
        .parse::<i64>()
        .map_err(|_| AsterError::auth_token_invalid("invalid remote node auth timestamp"))?;
    let nonce = header_value(headers, INTERNAL_AUTH_NONCE_HEADER)?;
    let signature = header_value(headers, INTERNAL_AUTH_SIGNATURE_HEADER)?;

    let now = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?
        .timestamp();
    if (now - timestamp).abs() > INTERNAL_AUTH_SKEW_SECS {
        return Err(AsterError::auth_token_invalid(
            "remote node auth timestamp is outside allowed skew",
        ));
    }

    let remote_node = managed_follower_repo::find_by_access_key(state.writer_db(), &access_key)
        .await?
        .ok_or_else(|| AsterError::auth_invalid_credentials("unknown remote node access_key"))?;
    if !super::verify_internal_request_signature(
        &remote_node.secret_key,
        method.as_str(),
        path_and_query,
        timestamp,
        &nonce,
        content_length,
        Some(&declared_body_sha256(headers)?),
        &signature,
    ) {
        return Err(AsterError::auth_invalid_credentials(
            "remote node auth signature mismatch",
        ));
    }

    let nonce_state_key = format!("remote_node_nonce:{access_key}:{nonce}");
    // The nonce window is checked by the peer's clock as well: a plain reading (`NoLock`).
    let now = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    if !crate::db::repository::auth_once_state_repo::reserve(
        state.writer_db(),
        &nonce_state_key,
        "",
        now + chrono::Duration::seconds(INTERNAL_AUTH_NONCE_TTL_SECS as i64),
        now,
    )
    .await?
    {
        return Err(AsterError::auth_token_invalid(
            "remote node auth nonce has already been used",
        ));
    }

    Ok(remote_node)
}

fn header_value(headers: &actix_web::http::header::HeaderMap, name: &str) -> Result<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AsterError::auth_token_invalid(format!("missing header {name}")))
}
