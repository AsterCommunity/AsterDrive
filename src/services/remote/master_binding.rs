//! 服务模块：`remote::master_binding`。

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::master_binding_repo;
use crate::errors::{AsterError, Result, precondition_failed_with_code};
use crate::runtime::FollowerRuntimeState;
use crate::services::remote::storage_target;
use crate::storage::remote_protocol::{
    INTERNAL_AUTH_ACCESS_KEY_HEADER, INTERNAL_AUTH_NONCE_HEADER, INTERNAL_AUTH_NONCE_TTL_SECS,
    INTERNAL_AUTH_SIGNATURE_HEADER, INTERNAL_AUTH_SKEW_SECS, INTERNAL_AUTH_TIMESTAMP_HEADER,
    PRESIGNED_AUTH_ACCESS_KEY_QUERY, PRESIGNED_AUTH_EXPIRES_QUERY, PRESIGNED_AUTH_SIGNATURE_QUERY,
    REMOTE_POLICY_MAX_FILE_SIZE_QUERY, REMOTE_STORAGE_TARGET_KEY_QUERY, normalize_remote_base_url,
    verify_internal_request_signature, verify_presigned_request_signature,
};
use aster_drive_model::entities::master_binding;
use aster_drive_model::types::ResolvedRemoteTransport;
use aster_drive_storage::StorageDriver;
use chrono::Utc;
use sea_orm::{ConnectionTrait, Set};
use std::sync::Arc;

const STORAGE_NAMESPACE_ALLOCATION_ATTEMPTS: usize = 8;

/// 已通过签名认证的 master 请求上下文：绑定的 master 记录，加上按请求
/// `target_key` 解析出的 ingress 存储驱动与策略侧文件大小上限。
#[derive(Clone)]
pub struct AuthorizedMasterBinding {
    /// 认证通过的 master binding 记录。
    pub binding: master_binding::Model,
    /// 请求 `target_key` 对应的 follower 侧 storage target 的就绪驱动。
    pub ingress_driver: Arc<dyn StorageDriver>,
    /// 请求方存储策略允许的最大文件字节数；`0` 表示该请求不校验大小
    /// （读取与容量类请求）。
    pub ingress_max_file_size: i64,
}

/// Follower-side enrollment 输入：从 master bootstrap payload 建立或更新
/// 本地 master binding。字段原样对应 master 签发的凭证。
#[derive(Debug, Clone)]
pub struct UpsertMasterBindingInput {
    /// Binding 名称，取自 master 上的远端节点显示名。
    pub name: String,
    /// Master 公网 base URL。
    pub master_url: String,
    /// Master 签发的内部 access key；同 key 重复 enrollment 视为更新。
    pub access_key: String,
    /// 与 access key 配对的 secret；同 key 但不同 secret 会被拒绝。
    pub secret_key: String,
    /// Binding 建立后是否立即启用。
    pub is_enabled: bool,
}

/// Master 经控制平面推送的 binding 期望状态，`sync_from_primary` 的输入。
#[derive(Debug, Clone)]
pub struct SyncMasterBindingInput {
    /// 期望的 binding 名称。
    pub name: String,
    /// 期望的启用状态。
    pub is_enabled: bool,
    /// 期望的传输方式（direct 或 reverse tunnel）。
    pub resolved_transport: ResolvedRemoteTransport,
    /// 期望 revision，只增不减；回退的推送被静默忽略。
    pub desired_revision: i64,
}

/// 按 access key upsert follower 侧的 master binding。已存在且 secret 匹配
/// 时更新并返回 `updated`；不存在时分配唯一 `mb_` 存储命名空间创建并返回
/// `created`，命名空间冲突在重试预算内重试。同一 access key 携带不同
/// secret 会被拒绝，防止跨 master 抢占绑定。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn upsert_from_enrollment<C: ConnectionTrait>(
    db: &C,
    input: UpsertMasterBindingInput,
) -> Result<(master_binding::Model, &'static str)> {
    let normalized = normalize_upsert_input(input)?;
    let now = Utc::now();

    match master_binding_repo::find_by_access_key(db, &normalized.access_key).await? {
        Some(existing) => update_existing_from_enrollment(db, existing, &normalized, now).await,
        None => {
            let mut candidates = Vec::with_capacity(STORAGE_NAMESPACE_ALLOCATION_ATTEMPTS);
            for _ in 0..STORAGE_NAMESPACE_ALLOCATION_ATTEMPTS {
                let storage_namespace = new_storage_namespace();
                let created = master_binding_repo::create_ignoring_storage_namespace_conflict(
                    db,
                    master_binding::ActiveModel {
                        name: Set(normalized.name.clone()),
                        master_url: Set(normalized.master_url.clone()),
                        access_key: Set(normalized.access_key.clone()),
                        secret_key: Set(normalized.secret_key.clone()),
                        storage_namespace: Set(storage_namespace.clone()),
                        is_enabled: Set(normalized.is_enabled),
                        created_at: Set(now),
                        updated_at: Set(now),
                        ..Default::default()
                    },
                )
                .await?;

                if let Some(created) = created {
                    return Ok((created, "created"));
                }

                if let Some(existing) =
                    master_binding_repo::find_by_access_key(db, &normalized.access_key).await?
                {
                    return update_existing_from_enrollment(db, existing, &normalized, now).await;
                }

                candidates.push(storage_namespace);
            }

            tracing::error!(
                attempts = STORAGE_NAMESPACE_ALLOCATION_ATTEMPTS,
                candidates = ?candidates,
                "failed to allocate unique master binding storage namespace after aster_forge_utils::id::new_short_token candidates conflicted during insert"
            );
            Err(AsterError::internal_error(
                "failed to allocate unique master binding storage namespace",
            ))
        }
    }
}

async fn update_existing_from_enrollment<C: ConnectionTrait>(
    db: &C,
    existing: master_binding::Model,
    normalized: &UpsertMasterBindingInput,
    now: chrono::DateTime<Utc>,
) -> Result<(master_binding::Model, &'static str)> {
    if existing.secret_key != normalized.secret_key {
        return Err(AsterError::validation_error(
            "master binding access_key already exists with different credentials",
        ));
    }
    let mut active: master_binding::ActiveModel = existing.into();
    active.name = Set(normalized.name.clone());
    active.master_url = Set(normalized.master_url.clone());
    active.secret_key = Set(normalized.secret_key.clone());
    active.is_enabled = Set(normalized.is_enabled);
    active.updated_at = Set(now);
    let updated = master_binding_repo::update(db, active).await?;
    Ok((updated, "updated"))
}

/// body digest 取自 `x-aster-content-sha256` 声明头：签名 canonical 的第 6
/// 行与之同值，非空即先承诺（follower 收完 tee 对账），空串即 relay 直推的
/// 占位签（内容完整性由响应签名对账补齐）。
pub async fn authorize_internal_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<AuthorizedMasterBinding> {
    let binding = authorize_binding_request(state, req, false).await?;
    resolve_authorized_ingress(state, binding, required_remote_storage_target_key(req)?, 0).await
}

/// 认证内部写请求：除内部签名外还要求 `target_key` 与策略侧
/// `max_file_size` 查询参数，并解析出用于上传入站的 ingress 驱动。
pub async fn authorize_internal_write_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<AuthorizedMasterBinding> {
    let binding = authorize_binding_request(state, req, false).await?;
    resolve_authorized_ingress(
        state,
        binding,
        required_remote_storage_target_key(req)?,
        required_policy_max_file_size(req)?,
    )
    .await
}

/// 认证内部控制面请求：只验证内部签名并返回绑定记录，不做 storage
/// target 解析，供绑定状态上报等无对象负载的端点使用。
pub async fn authorize_internal_binding_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<master_binding::Model> {
    authorize_binding_request(state, req, false).await
}

/// 认证 master 的 legacy 绑定同步（推送）请求。允许已禁用的绑定通过认证
/// （`allow_disabled`），否则 master 无法推送 `is_enabled = false` 的期望
/// 状态把绑定关掉。
pub async fn authorize_binding_sync_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<master_binding::Model> {
    authorize_binding_request(state, req, true).await
}

/// 认证浏览器直传的 presigned PUT：仅接受 PUT 方法，用 query 参数签名
/// 验证绑定，并要求 `target_key` 与 `max_file_size` 查询参数解析 ingress。
pub async fn authorize_presigned_put_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<AuthorizedMasterBinding> {
    if req.method() != actix_web::http::Method::PUT {
        return Err(AsterError::auth_token_invalid(
            "remote presigned auth only supports PUT",
        ));
    }

    let binding = authorize_presigned_binding_request(state, req)?;
    resolve_authorized_ingress(
        state,
        binding,
        required_remote_storage_target_key(req)?,
        required_policy_max_file_size(req)?,
    )
    .await
}

/// 认证浏览器直连的 presigned GET：仅接受 GET 方法，用 query 参数签名
/// 验证绑定并要求 `target_key`；读取类请求不携带文件大小上限。
pub async fn authorize_presigned_get_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<AuthorizedMasterBinding> {
    if req.method() != actix_web::http::Method::GET {
        return Err(AsterError::auth_token_invalid(
            "remote presigned auth only supports GET",
        ));
    }

    let binding = authorize_presigned_binding_request(state, req)?;
    resolve_authorized_ingress(state, binding, required_remote_storage_target_key(req)?, 0).await
}

/// 应用 master 推送的 binding 期望状态（legacy 同步路径）。`desired_revision`
/// 低于现有值的推送按陈旧忽略，避免修订号回退；其余原样落库并重载驱动
/// registry，使传输方式切换立即生效。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn sync_from_primary<S: FollowerRuntimeState>(
    state: &S,
    access_key: &str,
    input: SyncMasterBindingInput,
) -> Result<master_binding::Model> {
    let existing = master_binding_repo::find_by_access_key(state.writer_db(), access_key)
        .await?
        .ok_or_else(|| AsterError::auth_invalid_credentials("unknown internal access_key"))?;
    let normalized = normalize_sync_input(input)?;
    if normalized.desired_revision < existing.desired_revision {
        return Ok(existing);
    }

    let mut active: master_binding::ActiveModel = existing.into();
    active.name = Set(normalized.name);
    active.is_enabled = Set(normalized.is_enabled);
    active.resolved_transport = Set(normalized.resolved_transport);
    active.desired_revision = Set(normalized.desired_revision);
    active.updated_at = Set(Utc::now());

    let updated = master_binding_repo::update(state.writer_db(), active).await?;
    state
        .driver_registry()
        .reload_master_bindings(state.writer_db())
        .await?;
    Ok(updated)
}

/// 签名声明的 body digest：与 canonical 第 6 行同值，缺失按空串处理只会
/// 让验签失败（v7 primary 总是发送该头）。
fn declared_body_sha256(req: &actix_web::HttpRequest) -> Result<String> {
    Ok(req
        .headers()
        .get(crate::storage::remote_protocol::INTERNAL_CONTENT_SHA256_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned())
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn authorize_binding_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
    allow_disabled: bool,
) -> Result<master_binding::Model> {
    let access_key = header_value(req, INTERNAL_AUTH_ACCESS_KEY_HEADER)?;
    let timestamp = header_value(req, INTERNAL_AUTH_TIMESTAMP_HEADER)?
        .parse::<i64>()
        .map_err(|_| AsterError::auth_token_invalid("invalid internal auth timestamp"))?;
    let nonce = header_value(req, INTERNAL_AUTH_NONCE_HEADER)?;
    let signature = header_value(req, INTERNAL_AUTH_SIGNATURE_HEADER)?;

    let now = Utc::now().timestamp();
    if now.saturating_sub(timestamp).abs() > INTERNAL_AUTH_SKEW_SECS {
        return Err(AsterError::auth_token_invalid(
            "internal auth timestamp is outside allowed skew",
        ));
    }

    let nonce_state_key = format!("internal_remote_nonce:{access_key}:{nonce}");
    let binding = state
        .driver_registry()
        .find_master_binding_by_access_key(&access_key)
        .ok_or_else(|| AsterError::auth_invalid_credentials("unknown internal access_key"))?;
    if !allow_disabled && !binding.is_enabled {
        return Err(precondition_failed_with_code(
            ApiErrorCode::MasterBindingDisabled,
            "master binding is disabled",
        ));
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| req.uri().path());
    let content_length = req
        .headers()
        .get(actix_web::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());

    if !verify_internal_request_signature(
        &binding.secret_key,
        req.method().as_str(),
        path_and_query,
        timestamp,
        &nonce,
        content_length,
        Some(&declared_body_sha256(req)?),
        &signature,
    ) {
        return Err(AsterError::auth_invalid_credentials(
            "internal auth signature mismatch",
        ));
    }

    if !crate::db::repository::remote_request_nonce_repo::reserve(
        state.writer_db(),
        &nonce_state_key,
        chrono::Utc::now()
            .checked_add_signed(chrono::Duration::seconds(
                INTERNAL_AUTH_NONCE_TTL_SECS as i64,
            ))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
    )
    .await?
    {
        return Err(AsterError::auth_token_invalid(
            "internal auth nonce has already been used",
        ));
    }

    Ok(binding)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn authorize_presigned_binding_request<S: FollowerRuntimeState>(
    state: &S,
    req: &actix_web::HttpRequest,
) -> Result<master_binding::Model> {
    let access_key = query_value(req, PRESIGNED_AUTH_ACCESS_KEY_QUERY)?;
    let expires_at = query_value(req, PRESIGNED_AUTH_EXPIRES_QUERY)?
        .parse::<i64>()
        .map_err(|_| AsterError::auth_token_invalid("invalid remote presigned expiry"))?;
    let signature = query_value(req, PRESIGNED_AUTH_SIGNATURE_QUERY)?;

    if Utc::now().timestamp() > expires_at {
        return Err(AsterError::auth_token_invalid(
            "remote presigned URL has expired",
        ));
    }

    let binding = state
        .driver_registry()
        .find_master_binding_by_access_key(&access_key)
        .ok_or_else(|| AsterError::auth_invalid_credentials("unknown internal access_key"))?;
    if !binding.is_enabled {
        return Err(precondition_failed_with_code(
            ApiErrorCode::MasterBindingDisabled,
            "master binding is disabled",
        ));
    }

    if !verify_presigned_request_signature(
        &binding.secret_key,
        req.method().as_str(),
        &presigned_request_target(req),
        &access_key,
        expires_at,
        &signature,
    ) {
        return Err(AsterError::auth_invalid_credentials(
            "remote presigned signature mismatch",
        ));
    }

    Ok(binding)
}

/// 把 master 侧对象 key 归一到该绑定的 `storage_namespace` 前缀下，实现
/// 各 master 在共享 follower 存储里的命名空间隔离；指向命名空间根或越界
/// 的 key 直接报错。
pub fn provider_storage_path(binding: &master_binding::Model, object_key: &str) -> Result<String> {
    let object_key = aster_drive_storage::object_key::normalize_relative_key(object_key)?;
    if object_key == "." || object_key.is_empty() {
        return Err(AsterError::validation_error(
            "object key cannot target the storage namespace root",
        ));
    }
    Ok(aster_drive_storage::object_key::join_key_prefix(
        &binding.storage_namespace,
        &object_key,
    ))
}

/// 同 [`provider_storage_path`]，但空与 `.` 的前缀允许返回命名空间根本身，
/// 供列表类请求按前缀枚举整个命名空间。
pub fn provider_storage_prefix(binding: &master_binding::Model, prefix: &str) -> Result<String> {
    let prefix = aster_drive_storage::object_key::normalize_relative_key(prefix)?;
    if prefix == "." || prefix.is_empty() {
        Ok(binding.storage_namespace.clone())
    } else {
        Ok(aster_drive_storage::object_key::join_key_prefix(
            &binding.storage_namespace,
            &prefix,
        ))
    }
}

async fn resolve_authorized_ingress<S: FollowerRuntimeState>(
    state: &S,
    binding: master_binding::Model,
    target_key: String,
    policy_max_file_size: i64,
) -> Result<AuthorizedMasterBinding> {
    let target = storage_target::resolve_target_by_key(state, &binding, &target_key).await?;

    Ok(AuthorizedMasterBinding {
        binding,
        ingress_driver: target.driver,
        ingress_max_file_size: policy_max_file_size,
    })
}

fn normalize_upsert_input(input: UpsertMasterBindingInput) -> Result<UpsertMasterBindingInput> {
    Ok(UpsertMasterBindingInput {
        name: normalize_non_blank("name", &input.name)?,
        master_url: normalize_remote_base_url(&input.master_url)?,
        access_key: normalize_non_blank("access_key", &input.access_key)?,
        secret_key: normalize_non_blank("secret_key", &input.secret_key)?,
        is_enabled: input.is_enabled,
    })
}

fn normalize_sync_input(input: SyncMasterBindingInput) -> Result<SyncMasterBindingInput> {
    Ok(SyncMasterBindingInput {
        name: normalize_non_blank("name", &input.name)?,
        is_enabled: input.is_enabled,
        resolved_transport: input.resolved_transport,
        desired_revision: input.desired_revision,
    })
}

fn presigned_request_target(req: &actix_web::HttpRequest) -> String {
    let path = req.uri().path();
    let Some(query) = req.uri().query() else {
        return path.to_string();
    };

    let filtered: Vec<&str> = query
        .split('&')
        .filter(|segment| !segment.is_empty())
        .filter(|segment| {
            let key = segment.split('=').next().unwrap_or_default();
            key != PRESIGNED_AUTH_ACCESS_KEY_QUERY
                && key != PRESIGNED_AUTH_EXPIRES_QUERY
                && key != PRESIGNED_AUTH_SIGNATURE_QUERY
        })
        .collect();

    if filtered.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", filtered.join("&"))
    }
}

fn header_value(req: &actix_web::HttpRequest, name: &str) -> Result<String> {
    req.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AsterError::auth_token_invalid(format!("missing header {name}")))
}

fn query_value(req: &actix_web::HttpRequest, name: &str) -> Result<String> {
    actix_web::web::Query::<std::collections::HashMap<String, String>>::from_query(
        req.query_string(),
    )
    .map_err(|_| AsterError::auth_token_invalid("invalid query string"))?
    .get(name)
    .cloned()
    .filter(|value| !value.is_empty())
    .ok_or_else(|| AsterError::auth_token_invalid(format!("missing query parameter '{name}'")))
}

fn optional_query_value(req: &actix_web::HttpRequest, name: &str) -> Result<Option<String>> {
    Ok(
        actix_web::web::Query::<std::collections::HashMap<String, String>>::from_query(
            req.query_string(),
        )
        .map_err(|_| AsterError::auth_token_invalid("invalid query string"))?
        .get(name)
        .cloned()
        .filter(|value| !value.trim().is_empty()),
    )
}

fn required_remote_storage_target_key(req: &actix_web::HttpRequest) -> Result<String> {
    optional_query_value(req, REMOTE_STORAGE_TARGET_KEY_QUERY)?.ok_or_else(|| {
        precondition_failed_with_code(
            ApiErrorCode::RemoteStorageTargetRequired,
            "remote storage target key is required",
        )
    })
}

fn required_policy_max_file_size(req: &actix_web::HttpRequest) -> Result<i64> {
    let Some(value) = optional_query_value(req, REMOTE_POLICY_MAX_FILE_SIZE_QUERY)? else {
        return Err(AsterError::auth_token_invalid(
            "missing max_file_size query value",
        ));
    };
    let parsed = value
        .parse::<i64>()
        .map_err(|_| AsterError::auth_token_invalid("invalid max_file_size query value"))?;
    if parsed < 0 {
        return Err(AsterError::auth_token_invalid(
            "max_file_size query value cannot be negative",
        ));
    }
    Ok(parsed)
}

fn normalize_non_blank(field: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AsterError::validation_error(format!(
            "{field} cannot be blank"
        )));
    }
    Ok(trimmed.to_string())
}

fn new_storage_namespace() -> String {
    format!("mb_{}", aster_forge_utils::id::new_short_token())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn binding() -> master_binding::Model {
        let now = Utc::now();
        master_binding::Model {
            id: 1,
            name: "binding".to_string(),
            master_url: "https://master.example.com".to_string(),
            access_key: "ak".to_string(),
            secret_key: "sk".to_string(),
            storage_namespace: "mb_test".to_string(),
            is_enabled: true,
            resolved_transport: ResolvedRemoteTransport::ReverseTunnel,
            desired_revision: 1,
            applied_revision: 1,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn provider_storage_path_scopes_safe_keys() {
        assert_eq!(
            provider_storage_path(&binding(), "folder/file.txt").unwrap(),
            "mb_test/folder/file.txt"
        );
    }

    #[test]
    fn provider_storage_path_rejects_namespace_root() {
        assert!(provider_storage_path(&binding(), "").is_err());
        assert!(provider_storage_path(&binding(), ".").is_err());
        assert!(provider_storage_path(&binding(), "/").is_err());
    }

    #[test]
    fn provider_storage_path_rejects_escape_attempts() {
        assert!(provider_storage_path(&binding(), "../secret.txt").is_err());
        assert!(provider_storage_path(&binding(), "folder\\..\\secret.txt").is_err());
    }

    #[test]
    fn provider_storage_prefix_allows_namespace_root() {
        assert_eq!(provider_storage_prefix(&binding(), "").unwrap(), "mb_test");
        assert_eq!(provider_storage_prefix(&binding(), ".").unwrap(), "mb_test");
        assert_eq!(provider_storage_prefix(&binding(), "/").unwrap(), "mb_test");
        assert_eq!(
            provider_storage_prefix(&binding(), "folder").unwrap(),
            "mb_test/folder"
        );
    }

    #[test]
    fn remote_storage_target_key_is_required_and_trimmed() {
        let missing =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin").to_http_request();
        let error = required_remote_storage_target_key(&missing).unwrap_err();
        assert_eq!(
            error.api_error_code_override(),
            Some(ApiErrorCode::RemoteStorageTargetRequired)
        );

        let empty =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?target_key=%20%20")
                .to_http_request();
        assert!(required_remote_storage_target_key(&empty).is_err());

        let present = TestRequest::with_uri(
            "/api/v1/internal/storage/objects/file.bin?target_key=rst_explicit",
        )
        .to_http_request();
        assert_eq!(
            required_remote_storage_target_key(&present).unwrap(),
            "rst_explicit"
        );
    }

    #[test]
    fn policy_max_file_size_parses_signed_query_boundary_values() {
        let positive =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?max_file_size=4096")
                .to_http_request();
        assert_eq!(required_policy_max_file_size(&positive).unwrap(), 4096);

        let zero =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?max_file_size=0")
                .to_http_request();
        assert_eq!(required_policy_max_file_size(&zero).unwrap(), 0);
    }

    #[test]
    fn policy_max_file_size_rejects_invalid_signed_query_values() {
        let missing =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin").to_http_request();
        assert!(required_policy_max_file_size(&missing).is_err());

        let empty =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?max_file_size=%20")
                .to_http_request();
        assert!(required_policy_max_file_size(&empty).is_err());

        let invalid =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?max_file_size=abc")
                .to_http_request();
        assert!(required_policy_max_file_size(&invalid).is_err());

        let negative =
            TestRequest::with_uri("/api/v1/internal/storage/objects/file.bin?max_file_size=-1")
                .to_http_request();
        assert!(required_policy_max_file_size(&negative).is_err());
    }
}
