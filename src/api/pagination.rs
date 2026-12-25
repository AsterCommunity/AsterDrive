//! API 分页查询参数、游标类型与响应模型共享定义。

use crate::errors::Result;
use aster_drive_model::entities::{file, folder};
pub use aster_drive_model::types::SortBy;
use aster_forge_api::{
    SortOrder, parse_datetime_id_cursor, parse_id_cursor, parse_sort_order_name_id_cursor,
    parse_string_id_cursor,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};

/// Query for a `(sort value, id)` cursor on a sortable list.
///
/// `after_value` is the sort column's value of the previous page's last item,
/// JSON-encoded so nullable columns and blank strings stay unambiguous;
/// `after_id` is the stable tie-breaker row id.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct StringIdCursorQuery {
    /// JSON-encoded sort value of the previous page's last item.
    pub after_value: Option<String>,
    /// Tie-breaker id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl StringIdCursorQuery {
    /// Validates and returns the `(value, id)` cursor, or `None` on the first page.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<(String, i64)>> {
        parse_string_id_cursor(self.after_value.clone(), self.after_id, cursor)
            .map_err(Into::into)
    }
}

/// Query for an id-only cursor on a list ordered by row id.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct IdCursorQuery {
    /// Id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl IdCursorQuery {
    /// Validates and returns the id cursor, or `None` on the first page.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<i64>> {
        parse_id_cursor(self.after_id, cursor).map_err(Into::into)
    }
}

/// Query for a `(sort_order, name, id)` cursor on manually ordered named lists.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct SortOrderNameIdCursorQuery {
    /// Sort-order value of the previous page's last item.
    pub after_sort_order: Option<i32>,
    /// Name of the previous page's last item.
    pub after_name: Option<String>,
    /// Tie-breaker id of the previous page's last item.
    pub after_id: Option<i64>,
}

impl SortOrderNameIdCursorQuery {
    /// Validates and returns the `(sort_order, name, id)` cursor, or `None` on the first page.
    pub fn cursor(&self, cursor: &'static str) -> Result<Option<(i32, String, i64)>> {
        parse_sort_order_name_id_cursor(
            self.after_sort_order,
            self.after_name.clone(),
            self.after_id,
            cursor,
        )
        .map_err(Into::into)
    }
}

/// 从文件 Model 提取对应排序字段的字符串值，用于 cursor。
pub fn file_cursor_value(f: &file::Model, sort_by: SortBy) -> String {
    match sort_by {
        SortBy::Name => f.name.clone(),
        SortBy::Size => f.size.to_string(),
        SortBy::CreatedAt => f.created_at.to_rfc3339(),
        SortBy::UpdatedAt => f.updated_at.to_rfc3339(),
        SortBy::Type => f.mime_type.clone(),
    }
}

/// 从文件夹 Model 提取对应排序字段的字符串值，用于 cursor。
///
/// 文件夹只在 `name`、`created_at`、`updated_at` 上有序；其余排序列沿用名称排序。
pub fn folder_cursor_value(f: &folder::Model, sort_by: SortBy) -> String {
    match sort_by {
        SortBy::CreatedAt => f.created_at.to_rfc3339(),
        SortBy::UpdatedAt => f.updated_at.to_rfc3339(),
        SortBy::Name | SortBy::Size | SortBy::Type => f.name.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端用户列表的排序字段。
pub enum AdminUserSortBy {
    /// 用户 ID。
    Id,
    /// 用户名。
    Username,
    /// 邮箱。
    Email,
    /// 角色。
    Role,
    /// 账号状态。
    Status,
    /// 已用存储量（字节）。
    StorageUsed,
    /// 存储配额上限（字节）。
    StorageQuota,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端团队列表的排序字段。
pub enum AdminTeamSortBy {
    /// 团队 ID。
    Id,
    /// 团队名称。
    Name,
    /// 已用存储量（字节）。
    StorageUsed,
    /// 存储配额上限（字节）。
    StorageQuota,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
    /// 归档时间。
    ArchivedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端团队成员列表的排序字段。
pub enum AdminTeamMemberSortBy {
    /// 用户名。
    Username,
    /// 邮箱。
    Email,
    /// 成员角色。
    Role,
    /// 成员状态。
    Status,
    /// 加入团队时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端存储策略列表的排序字段。
pub enum AdminPolicySortBy {
    /// 策略 ID。
    Id,
    /// 策略名称。
    Name,
    /// 绑定的存储连接器 ID。
    ConnectorId,
    /// 是否为默认策略。
    IsDefault,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端策略组列表的排序字段。
pub enum AdminPolicyGroupSortBy {
    /// 策略组 ID。
    Id,
    /// 策略组名称。
    Name,
    /// 是否启用。
    IsEnabled,
    /// 是否为默认策略组。
    IsDefault,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端远端节点列表的排序字段。
pub enum AdminRemoteNodeSortBy {
    /// 节点 ID。
    Id,
    /// 节点名称。
    Name,
    /// 节点基础 URL。
    BaseUrl,
    /// 是否启用。
    IsEnabled,
    /// 最近一次探测时间。
    LastProbeAt,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端分享列表的排序字段。
pub enum AdminShareSortBy {
    /// 分享 ID。
    Id,
    /// 分享 token。
    Token,
    /// 创建者用户 ID。
    UserId,
    /// 累计下载次数。
    DownloadCount,
    /// 下载次数上限（0 表示不限）。
    MaxDownloads,
    /// 过期时间。
    ExpiresAt,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端后台任务列表的排序字段。
pub enum AdminTaskSortBy {
    /// 任务 ID。
    Id,
    /// 展示名称。
    DisplayName,
    /// 任务类型。
    Kind,
    /// 任务状态。
    Status,
    /// 当前进度（已完成步数 `progress_current`）。
    Progress,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
    /// 开始执行时间。
    StartedAt,
    /// 执行结束时间。
    FinishedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端资源锁列表的排序字段。
pub enum AdminLockSortBy {
    /// 锁 ID。
    Id,
    /// 锁定的 lockroot 路径。
    LockrootPath,
    /// 锁根类型（文件或文件夹）。
    RootKind,
    /// 持锁用户 ID。
    HolderUserId,
    /// 锁超时时间。
    TimeoutAt,
    /// 锁模式（`exclusive` 或 `shared`）。
    Mode,
    /// 锁深度（`resource` 或 `infinity`）。
    Depth,
    /// 创建时间。
    CreatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端审计日志列表的排序字段。
pub enum AdminAuditLogSortBy {
    /// 日志 ID。
    Id,
    /// 记录时间。
    CreatedAt,
    /// 操作者用户 ID。
    UserId,
    /// 操作动作。
    Action,
    /// 目标实体类型。
    EntityType,
    /// 目标实体名称。
    EntityName,
    /// 客户端 IP 地址。
    IpAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端文件列表的排序字段。
pub enum AdminFileSortBy {
    /// 文件 ID。
    Id,
    /// 文件名。
    Name,
    /// 文件大小（字节）。
    Size,
    /// 关联 blob ID。
    BlobId,
    /// 存储策略 ID。
    PolicyId,
    /// 所有者用户 ID。
    OwnerUserId,
    /// 所属团队 ID。
    TeamId,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
    /// 删除时间。
    DeletedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
/// 管理端文件 blob 列表的排序字段。
pub enum AdminFileBlobSortBy {
    /// blob ID。
    Id,
    /// 内容哈希。
    Hash,
    /// blob 大小（字节）。
    Size,
    /// 存储策略 ID。
    PolicyId,
    /// 存储路径。
    StoragePath,
    /// 引用计数。
    RefCount,
    /// 创建时间。
    CreatedAt,
    /// 更新时间。
    UpdatedAt,
}

/// 文件列表分页参数：文件夹和文件分别使用 `(sort_value, id)` cursor。
#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct FolderListQuery {
    /// 文件夹最大返回数量（默认 200，最大 1000；传 0 跳过文件夹查询）
    pub folder_limit: Option<u64>,
    /// 文件夹 cursor：上一页最后一条文件夹的排序字段值
    pub folder_after_value: Option<String>,
    /// 文件夹 cursor：上一页最后一条文件夹的 id
    pub folder_after_id: Option<i64>,
    /// 文件最大返回数量（默认 100，最大 1000；传 0 跳过文件查询）
    pub file_limit: Option<u64>,
    /// 排序字段（name|size|created_at|updated_at|type，默认 name）
    pub sort_by: Option<SortBy>,
    /// 排序方向（asc|desc，默认 asc）
    pub sort_order: Option<SortOrder>,
    /// cursor 分页：上一页最后一条文件的排序字段值（序列化为字符串）
    pub file_after_value: Option<String>,
    /// cursor 分页：上一页最后一条文件的 id
    pub file_after_id: Option<i64>,
}

impl FolderListQuery {
    /// 生效的文件夹上限：显式值截断到 `MAX_PAGE_SIZE`，缺省取 200（0 表示跳过查询）。
    pub fn folder_limit(&self) -> u64 {
        self.folder_limit
            .map(|v| v.min(aster_forge_api::MAX_PAGE_SIZE))
            .unwrap_or(200)
    }

    /// 生效的文件上限：显式值截断到 `MAX_PAGE_SIZE`，缺省取 `DEFAULT_FILE_LIMIT`（0 表示跳过查询）。
    pub fn file_limit(&self) -> u64 {
        self.file_limit
            .map(|v| v.min(aster_forge_api::MAX_PAGE_SIZE))
            .unwrap_or(aster_forge_api::DEFAULT_FILE_LIMIT)
    }

    /// 生效的排序字段，未指定时用默认的 name。
    pub fn sort_by(&self) -> SortBy {
        self.sort_by.unwrap_or_default()
    }

    /// 生效的排序方向，未指定时用默认的 asc。
    pub fn sort_order(&self) -> SortOrder {
        self.sort_order.unwrap_or_default()
    }

    /// 文件夹 cursor：两个字段同时存在且合法时返回，否则为第一页或校验错误。
    pub fn folder_cursor(&self) -> Result<Option<(String, i64)>> {
        parse_string_id_cursor(self.folder_after_value.clone(), self.folder_after_id, "folder")
            .map_err(Into::into)
    }

    /// 文件 cursor：两个字段同时存在且合法时返回，否则为第一页或校验错误。
    pub fn file_cursor(&self) -> Result<Option<(String, i64)>> {
        parse_string_id_cursor(self.file_after_value.clone(), self.file_after_id, "file")
            .map_err(Into::into)
    }
}

/// 回收站列表分页参数
#[derive(Debug, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct TrashListQuery {
    /// 文件夹最大返回数量（默认 200，最大 1000；传 0 跳过文件夹查询）
    pub folder_limit: Option<u64>,
    /// 文件夹 cursor：上一页最后一条文件夹的过期时间（ISO 8601）
    pub folder_after_expires_at: Option<String>,
    /// 文件夹 cursor：上一页最后一条文件夹的 id
    pub folder_after_id: Option<i64>,
    /// 文件最大返回数量（默认 100，最大 1000；传 0 跳过文件查询）
    pub file_limit: Option<u64>,
    /// cursor 分页：上一页最后一条文件的 expires_at（ISO 8601）
    pub file_after_expires_at: Option<String>,
    /// cursor 分页：上一页最后一条文件的 id
    pub file_after_id: Option<i64>,
}

impl TrashListQuery {
    /// 生效的文件夹上限：显式值截断到 `MAX_PAGE_SIZE`，缺省取 200（0 表示跳过查询）。
    pub fn folder_limit(&self) -> u64 {
        self.folder_limit
            .map(|v| v.min(aster_forge_api::MAX_PAGE_SIZE))
            .unwrap_or(200)
    }

    /// 生效的文件上限：显式值截断到 `MAX_PAGE_SIZE`，缺省取 `DEFAULT_FILE_LIMIT`（0 表示跳过查询）。
    pub fn file_limit(&self) -> u64 {
        self.file_limit
            .map(|v| v.min(aster_forge_api::MAX_PAGE_SIZE))
            .unwrap_or(aster_forge_api::DEFAULT_FILE_LIMIT)
    }

    fn parse_expires_cursor(
        value: Option<&str>,
        id: Option<i64>,
        cursor: &'static str,
    ) -> Result<Option<(DateTime<Utc>, i64)>> {
        let parsed = match value {
            None => None,
            Some(value) => Some(
                value.parse::<DateTime<Utc>>().map_err(|_| {
                    crate::errors::AsterError::validation_error(format!(
                        "invalid {cursor} cursor: expires_at must be an ISO 8601 timestamp"
                    ))
                })?,
            ),
        };
        parse_datetime_id_cursor(parsed, id, cursor).map_err(Into::into)
    }

    /// 解析文件夹 cursor 为 `(expires_at, id)`；可导出至少一个字段但组合不完整时报错。
    pub fn folder_cursor(&self) -> Result<Option<(DateTime<Utc>, i64)>> {
        Self::parse_expires_cursor(
            self.folder_after_expires_at.as_deref(),
            self.folder_after_id,
            "trash folder",
        )
    }

    /// 解析文件 cursor 为 `(expires_at, id)`；可导出至少一个字段但组合不完整时报错。
    pub fn file_cursor(&self) -> Result<Option<(DateTime<Utc>, i64)>> {
        Self::parse_expires_cursor(
            self.file_after_expires_at.as_deref(),
            self.file_after_id,
            "trash file",
        )
    }
}
