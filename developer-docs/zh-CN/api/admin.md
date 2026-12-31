# 管理 API

以下路径都相对于 `/api/v1`。除存储 OAuth provider 回调 `/admin/policies/storage-authorization/callback` 外，本页接口都需要管理员权限。

这页只保留管理端最值得记住的接口分组；更偏使用体验的内容见 [管理面板](https://drive.docs.astercosm.com/admin/)。

管理端列表接口使用 cursor 分页：通用参数是 `limit` 和对应 cursor 字段，响应统一为 `CursorPage`（`items`、`total`、`limit`、`next_cursor`），不再接受 `offset`：

- 可按任意列排序的列表（策略、策略组、远端节点、用户、团队、成员、分享、文件、blob、锁、外部认证提供商、审计日志）：`limit` + `after_value` / `after_id`
- 任务列表、配置列表、WebDAV 账号列表：`limit` + `after_id`
- 邀请列表：`limit` + `after_created_at` / `after_id`
- `next_cursor` 为 `null` 表示最后一页；否则把 cursor 对象里的字段原样作为对应 `after_*` 参数传回

涉及的管理端列表包括：

- `/admin/policies`
- `/admin/policy-groups`
- `/admin/remote-nodes`
- `/admin/external-auth/providers`
- `/admin/users`
- `/admin/users/invitations`
- `/admin/teams`
- `/admin/teams/{id}/members`
- `/admin/shares`
- `/admin/tasks`
- `/admin/files`
- `/admin/file-blobs`
- `/admin/config`
- `/admin/locks`
- `/admin/audit-logs`

这些分页接口的默认排序不完全一样，具体字段以 DTO 为准。常见默认值是：

- 用户、团队、存储策略、策略组、远端节点、分享、文件、blob、审计日志、外部认证提供商：按 `created_at desc`
- 后台任务：按 `id desc`
- 锁：按 `id asc`
- 团队成员：按 `role asc`

## 总览面板

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/overview` | 读取管理后台总览所需的聚合数据 |
| `GET` | `/admin/system-info` | 读取需要管理员身份的版本和构建时间 |

当前返回内容包含：

- 总用户数、启用中用户、禁用用户
- 总文件数、总文件字节数、总 blob 数、总 blob 字节数、总分享数
- 今日审计事件数、今日新增用户数、今日上传数、今日新分享数
- 最近 N 天日报（默认 7）
- 最近一批审计事件
- 最近一批后台任务 / 系统运行任务

支持这些查询参数：

- `days`：日报天数，默认 `7`，最大 `90`
- `timezone`：IANA 时区名，例如 `UTC`、`Asia/Shanghai`
- `event_limit`：最近活动返回数量，默认 `8`，最大 `50`

这个接口当前的日报和“最近活动”都基于审计日志统计，因此如果审计日志关闭，对应数据会偏少或为 0。总量类指标（用户 / 文件 / blob / 分享 / 字节数）不依赖审计日志。

`GET /admin/system-info` 返回 `{ "version": "...", "build_time": "..." }`。版本和构建信息只通过认证后的管理接口暴露；匿名 `/health` 只返回服务状态，不包含构建指纹。

## 存储策略

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/policies` | 分页列出存储策略；`keyword` 按名称搜索，忽略首尾空白与大小写 |
| `POST` | `/admin/policies` | 创建存储策略 |
| `GET` | `/admin/policies/{id}` | 读取策略详情 |
| `GET` | `/admin/policies/{id}/capacity` | 读取策略容量观测状态 |
| `PATCH` | `/admin/policies/{id}` | 更新策略 |
| `DELETE` | `/admin/policies/{id}` | 删除策略 |
| `GET` | `/admin/policies/storage-drivers` | 列出存储 connector descriptor |
| `GET` | `/admin/policies/storage-drivers/localizations` | 列出存储 connector 本地化 catalog，可带 `locale` |
| `POST` | `/admin/policies/{id}/test` | 测试已保存策略 |
| `POST` | `/admin/policies/{id}/recovery-probe` | 只读抽样检查源策略是否有可恢复内容 |
| `POST` | `/admin/policies/{id}/forced-purge-preview` | 生成永久清除的实时影响摘要、阻塞项和确认短语 |
| `POST` | `/admin/policies/{id}/forced-purge` | 创建经过摘要与短语确认的永久清除任务 |
| `POST` | `/admin/policies/{id}/action` | 对已保存策略执行存储 action |
| `POST` | `/admin/policies/{id}/promote-connector` | 把策略的 connector 提升到 descriptor 声明的目标 connector |
| `POST` | `/admin/policies/{id}/storage-authorization/start` | 为策略启动存储 OAuth 授权 |
| `GET` | `/admin/policies/{id}/storage-credentials` | 列出策略已保存的存储 OAuth 凭据 |
| `POST` | `/admin/policies/{id}/storage-credentials/validate` | 验证策略已保存的存储 OAuth 凭据 |
| `GET` | `/admin/policies/storage-authorization/callback` | 存储 OAuth provider 回调入口，不要求管理员 JWT，处理后重定向到管理页 |
| `POST` | `/admin/policies/test` | 用临时参数测试连接 |
| `POST` | `/admin/policies/action` | 用草稿策略参数执行存储 action |

### 创建策略示例（connector-owned connection）

```json
{
  "name": "archive-s3",
  "connection": {
    "connector_config": {
      "format_version": 1,
      "connector_id": "asterdrive.storage.s3",
      "schema_version": 1,
      "values": {
        "endpoint": "https://s3.example.com",
        "bucket": "archive",
        "base_path": "asterdrive/"
      }
    },
    "credential": {
      "mode": "static",
      "values": {
        "access_key": "AKIA...",
        "secret_key": "..."
      }
    },
    "behavior": {}
  },
  "max_file_size": 10737418240,
  "chunk_size": 10485760,
  "is_default": false
}
```

当前实现注意点：

- `driver_type` 当前支持 `local`、`s3`、`alibaba_oss`、`huawei_obs`、`sftp`、`azure_blob`、`tencent_cos`、`remote` 和 `one_drive`
- `GET /admin/policies/storage-drivers` 返回 `StorageConnectorDescriptor` 列表，前端应以 descriptor 的 `capabilities`、`fields`、`upload_workflows`、`actions` 和 `credential_mode` 决定表单、连接测试、上传/下载策略和操作入口，不要在前端维护一份 driver-type 能力矩阵
- 创建和更新都会采用请求里的 `chunk_size`
- `options` 当前承载策略级行为：
  - S3-compatible / Alibaba OSS / Azure Blob / Tencent COS 这类对象存储 connector 使用 `object_storage_upload_strategy` / `object_storage_download_strategy` 表达传输策略，例如 `{"object_storage_upload_strategy":"presigned","object_storage_download_strategy":"presigned"}`；旧 `s3_upload_strategy` / `s3_download_strategy` JSON 字段仍作为兼容 alias 接受
  - Huawei OBS 同样声明 `custom_download_base_url`。`download_delivery` 默认 `obs_origin`，可选 `huawei_cdn_type_a_sha256`；CDN 使用独立 HTTPS `download_base_url`、`obs_cdn_auth_validity_seconds`（1–31536000 秒，默认 300）、`obs_cdn_auth_param`（默认 `auth_key`）及加密凭据 `obs_cdn_auth_key`（6–32 位英文字母或数字）。字段由 descriptor 条件显示并必填，创建、更新、草稿测试和运行时均校验完整性；编辑留空保留已有密钥。Type A 对最终编码路径、十进制时间、无中划线 UUID、uid=0 和密钥计算 SHA-256；短请求回拨 timestamp，使到期点对应控制台时长与请求时长的较小值。`relay_stream` 优先覆盖 CDN 交付并保留设置，OBS 上传、multipart、清理和 API 请求保持源站签名。
  - Tencent COS descriptor 声明 `custom_download_base_url`，复用 `download_base_url` 配置下载交付根地址。`download_delivery` 默认为 `cos_origin`（COS Q-Sign），`tencent_cdn_type_d_sha256` 使用独立加密凭据 `tencent_cdn_auth_key` 和 `cdn_auth_validity_seconds`（1–3600 秒，与云端一致）；缺少密钥时创建、更新和运行时均拒绝 CDN 模式。普通 I/O、上传、清理、CORS 和管理继续使用 Endpoint。
  - CDN Type D 仅签编码路径和时间戳，不附加 COS 签名或未签名响应参数。授权后的 Blob 预览可走 CDN；要求精确附件名/响应头的请求保留同源中继。资源句柄先校验文件权限，返回不携带站点凭据的 URL 及真实过期点。CDN 全路径鉴权、私有回源授权、缓存命中/未命中负向用例必须另做真实环境验收。
  - 字段条件默认在本 scope 求值；静态凭据的 `visible_when` / `required_when` 可用 `scope: "connector_config"` 显式依赖非敏感配置。禁止反向依赖秘密或跨 scope 推导默认值。前端必须按 scope 求值，不把配置混入凭据 payload。
  - Alibaba OSS 原生字段：公网 `endpoint`、可选 `oss_server_side_endpoint`、`oss_region`、`oss_use_cname`。后端 I/O 优先使用服务端 endpoint；presigned URL 固定使用公网 endpoint。CNAME 模式只接受自定义域名，普通模式只接受 `aliyuncs.com` OSS endpoint
  - Remote 上传下载策略，例如 `{"remote_upload_strategy":"presigned","remote_download_strategy":"presigned"}`
  - 本地策略的内容去重开关 `content_dedup`
  - 通用 S3 path-style 访问开关：`s3_path_style`，默认 `true`
  - S3 SigV4 签名 region：`s3_region`。该字段为可选字符串，首尾空白会被清理，空值或纯空白会规范化为未配置，运行时使用 `auto`。非空值必须为 1–128 个可打印 ASCII 字符，且不能包含空白字符或 `/`；无效值会以 `BadRequest`（HTTP 400，响应码 `bad_request`）拒绝。自定义 S3-compatible endpoint 若要求固定 region，应填写服务商提供的值。草稿连接测试和保存后的 S3 runtime driver 使用同一个 region
  - S3 连接 / 读取 / 操作超时：`s3_connect_timeout_secs`、`s3_read_timeout_secs`、`s3_operation_timeout_secs`
  - Huawei OBS 字段：区域或自定义域名 `endpoint`、`bucket`、可选 `obs_region` 和 `obs_use_cname`；OBS 使用 marker-based ListObjects 分页，并复用其他 S3 形态 connector 的对象存储上传/下载策略；`obs_use_cname` 默认为 `false`，开启后直接使用已绑定的自定义域名。升级 migration 将旧 `virtual_hosted` / `custom_domain` 分别转换为 `false` / `true`，覆盖策略、远端目标和删除后清理快照；所有节点须同步升级
  - core-owned 存储原生缩略图 / 图片预览：`storage_native_thumbnail_enabled`、`storage_native_thumbnail_extensions`；connector descriptor 只声明支持能力
  - core-owned 存储原生媒体元数据：`storage_native_media_metadata_enabled`、`storage_native_media_metadata_extensions`；connector descriptor 只声明支持能力
  - OneDrive 位置选项：`onedrive_account_mode`、`onedrive_tenant`、`onedrive_site_id`、`onedrive_drive_id`、`onedrive_group_id`、`onedrive_root_item_id`
  - OneDrive 大文件上传策略：`provider_resumable_upload_strategy`，取值为 `server_relay`（默认）或 `frontend_direct`
  - OneDrive 下载策略：`provider_download_strategy`，取值为 `server_relay`（默认）或 `frontend_direct`
  - OneDrive 下载文件名语义：`provider_download_filename_mode`，取值为 `provider_native`（默认）或 `strict_current`
  - SFTP 主机密钥固定：`sftp_host_key_fingerprint`
- `application_config.microsoft_graph` 用于保存 OneDrive / Microsoft Graph 应用配置；client secret 只写入加密存储，API 响应只暴露 `client_secret_configured`
- `driver_type = "azure_blob"` 使用 Azure Blob Block Blob 能力，预签名上传使用 SAS URL，前端直传时需要带 `x-ms-blob-type: BlockBlob`
- `driver_type = "one_drive"` 使用 Microsoft Graph OAuth 凭据，授权前需要先保存策略和 `application_config.microsoft_graph`
- `driver_type = "sftp"` 使用 SSH 用户名 / 密码连接 SFTP 服务器；Endpoint 支持 `sftp://host:port`、裸 `host` 和 `host:port`，远程根目录放在 `base_path`。未知或不匹配的 SSH 主机密钥会以 `StorageErrorKind::Precondition` 拒绝，并通过诊断提示 actual / expected 指纹；确认后的指纹保存在 `options.sftp_host_key_fingerprint`。
- `driver_type = "tencent_cos"` 普通读写复用 S3-compatible 对象存储路径，会校验 Tencent COS endpoint 形态；可选 `download_base_url` 接受带受控 path prefix 的 HTTPS 下载交付域，并拒绝 userinfo、非默认端口、query、fragment、反斜杠和路径穿越；策略启用后可通过 COS CI 暴露原生缩略图、图片预览和媒体元数据能力
- Tencent COS 的可选 `cos_use_cname` 默认为 `false`，保留现有官方域名寻址；开启后允许 bucket-bound 自定义源站 endpoint，读写、multipart、预签名、COS/CI 和 Bucket CORS 都直接使用该 host，不向 host 或路径添加 bucket。endpoint 不接受 userinfo、query、fragment、反斜杠和控制字符，CNAME 模式还禁止 path prefix；对象前缀使用 `base_path`。最终 host 与请求路径参与 COS Q-Sign，不执行 `GET Bucket domain` 绑定校验，也不自动回退到推测的官方域名。
- `driver_type = "alibaba_oss"` 复用 AWS S3 SDK 的对象、流式和 multipart 编排，但使用原生 `OSS4-HMAC-SHA256` header/query 签名；普通请求和 generated presign 分别验证
- `driver_type = "huawei_obs"` 复用 AWS S3 SDK 的对象、流式和 multipart 序列化，但使用华为原生 OBS 签名；虚拟托管与自定义域名、marker-based 列表、普通请求和 generated presign 分别验证
- 内置 Local、S3-compatible、Alibaba OSS、Huawei OBS、SFTP、Azure Blob、OneDrive 和 Remote driver 不提供存储原生缩略图、图片预览或媒体元数据能力
- 旧配置 `{"presigned_upload":true}` 仍兼容，等价于 S3 预签名上传策略
- `POST /admin/policies/{id}/promote-connector` 把策略提升到目标 connector 声明的 promotion；请求体为 `{ "target_connector_id": "asterdrive.storage.tencent_cos", "promotion_id": "promote_from_s3" }`。只有当前 connector descriptor 声明了该 promotion 且策略满足其约束（例如无活动上传 session、endpoint / bucket 兼容）时才会接受
- REST 已经可以通过 `allowed_types` 管理策略允许的 MIME / 类型列表；不传时创建会使用空列表，更新会保持原值
- 新建 `driver_type = "remote"` 策略时必须同时提供 `remote_node_id` 和 `remote_storage_target_key`。target 必须属于所选节点的当前 binding、没有 `last_error`，并满足 `applied_revision >= desired_revision`
- 策略创建 / 编辑 UI 会在选择节点后加载该节点的 target 列表和 driver descriptors；管理员可以在同一流程快速创建 target，成功后新 target 会被自动选中。字段和 capability 仍以后端 descriptor 为准
- 每条 remote policy 都必须提供显式 `remote_storage_target_key`。旧版本创建但没有 target key 的策略，必须重新编辑并选择 target 后才能读写或查询容量
- 当前 `PATCH` 不能修改 `driver_type`
- `GET /admin/policies` 支持 `limit`（默认 `50`，最大 `100`）、`after_value` / `after_id`、`sort_by`、`sort_order`，响应为 `CursorPage`（`next_cursor` 是 `{ "value": "...", "id": <id> }`）
- `GET /admin/policies/{id}/capacity` 返回 `StoragePolicyCapacityInfo`，其中 `capacity.status` 为 `supported` / `unsupported` / `unavailable`：
  - Local 驱动通过文件系统容量接口返回 `total_bytes`、`available_bytes`、`used_bytes`
  - S3-compatible 和 Azure Blob 驱动明确返回 `StorageErrorKind::Unsupported`，服务层转换成 `unsupported` 状态，不伪造 bucket / account 容量
  - OneDrive 驱动通过 Microsoft Graph drive quota 返回容量信息
  - Remote 驱动通过 follower 内部协议 `/internal/storage/capacity` 转发当前远端存储目标的容量能力
- `DELETE /admin/policies/{id}` 支持 `?force=true`；这只会强制清理仍引用该策略的上传 session，仍有 blob 或策略组项引用时照样拒绝删除。删除最后一个默认策略后系统会回到 `needs_storage`；若清理后还有临时对象或 multipart upload 需要延后处理，会创建 `storage_policy_temp_cleanup` 后台任务

### 存储连接测试

`POST /admin/policies/{id}/test` 和 `POST /admin/policies/test` 成功时返回普通空成功响应：

```json
{
  "code": "success",
  "msg": "",
  "data": {}
}
```

连接失败时不再返回 `StoragePolicyProbeResult` 这类成功 payload，而是走标准错误响应，并通过 `error.diagnostic` 暴露脱敏诊断：

```json
{
  "code": "storage.auth_failed",
  "msg": "storage authentication failed",
  "error": {
    "retryable": false,
    "diagnostic": {
      "kind": "auth",
      "message": "credentials were rejected by the storage provider"
    }
  }
}
```

草稿测试请求支持可选 `policy_id`。编辑已保存策略时，如果 `access_key`、`secret_key` 等敏感字段为空，S3-compatible、SFTP、Azure Blob 和 Tencent COS connector 会从该策略已保存凭据补齐空白字段；新建未保存策略时仍必须传完整凭据。

### 存储 OAuth 凭据

这组接口当前主要服务 OneDrive / Microsoft Graph 和 Google Drive connector；支持的授权 provider 由各 connector descriptor 声明，不再有单独的 provider 列表接口：

Google Drive 使用 `asterdrive.storage.google_drive` connector（schema version 1）。连接配置为可选的 `root_folder_id`、`shared_drive_id` 和布尔值 `app_data_folder`；应用数据目录与前两个字段互斥。凭据使用 `authorization_application` 模式，包含 `client_id` 和 `client_secret`。保存策略后通过通用授权动作完成管理员 OAuth；token 使用现有加密凭据库和 revision CAS 刷新，不返回普通用户。上传固定使用服务端中继 resumable upload，下载与 Range 经过 AsterDrive。此功能是管理员托管的存储后端，不提供用户 Google Drive 导入、浏览或同步。

- 创建或更新 OneDrive 策略时，先通过 `application_config.microsoft_graph` 保存 Microsoft Graph app 配置；client secret 会加密落库
- `POST /admin/policies/{id}/storage-authorization/start` 不需要请求体，服务端按策略的 connector 推导 provider，并复用已保存的 application config 发起授权
- 授权成功后，回调入口会写入 `storage_policy_credentials` 并重定向到 `/admin/policies?storage_authorization=success&policy_id=...`；这条 callback 不要求管理员 JWT，因为它由 Microsoft Graph 等 provider 从浏览器跳回
- `GET /admin/policies/{id}/storage-credentials` 返回凭据状态、租户、账号标签、scope、过期和刷新时间，不返回 access token / refresh token
- `POST /admin/policies/{id}/storage-credentials/validate` 不需要请求体，按策略 connector 验证已保存凭据的实际可用性，并按结果更新 `authorized`、`reauth_required`、`permission_denied` 或 `invalid`

启动授权请求示例：

```http
POST /api/v1/admin/policies/12/storage-authorization/start
```

成功响应里的 `authorization_url` 交给浏览器跳转：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "authorization_url": "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?...",
    "expires_in": 300,
    "provider": "microsoft_graph",
    "microsoft_graph": {
      "cloud": "global",
      "tenant": "common",
      "client_id": "00000000-0000-0000-0000-000000000000",
      "client_secret_configured": true,
      "scopes": ["offline_access", "Files.ReadWrite.All", "Sites.ReadWrite.All"]
    }
  }
}
```

### 存储策略 action

存储策略 action 是给存储驱动暴露可选管理能力的统一入口。新增默认能力时优先扩展 `StoragePolicyActionType` 枚举，不再为每个云厂商动作单独挂专用 HTTP 路由。后续插件化能力如果需要专有 schema，可以在插件自己的 schema 路由里描述参数，但执行入口仍应尽量保持 action 化。

当前支持的 action：

| action | 支持驱动 | 是否改远端状态 | 说明 |
| --- | --- | --- | --- |
| `configure_tencent_cos_cors` | `tencent_cos` | 是 | 按 `public_site_url` 自动配置腾讯云 COS bucket CORS |

已保存策略请求：

```http
POST /api/v1/admin/policies/12/action
```

```json
{
  "action": "configure_tencent_cos_cors"
}
```

草稿策略请求：

```http
POST /api/v1/admin/policies/action
```

```json
{
  "action": "configure_tencent_cos_cors",
  "policy_id": 12,
  "driver_type": "tencent_cos",
  "endpoint": "https://bucket-1250000000.cos.ap-guangzhou.myqcloud.com",
  "bucket": "bucket-1250000000",
  "access_key": "AKID...",
  "secret_key": "...",
  "base_path": "prod/"
}
```

`configure_tencent_cos_cors` 的参数来源和行为：

- 请求体不接受 `allowed_origin` 或 `allowed_origins`
- 草稿请求的连接字段是平铺字段，不包在 `policy` 对象里
- `policy_id` 可选，只用于编辑已保存策略时的草稿 action；如果 `access_key` 或 `secret_key` 为空，后端会从该已保存策略补齐空白密钥字段
- 不传 `policy_id` 时，草稿 action 必须自己携带完整凭证；这用于新建未保存策略或纯临时参数测试
- 后端从运行时配置 `public_site_url` 读取全部公开站点来源，并写成同一条 COS CORS rule 的多个 `AllowedOrigin`
- 如果 `public_site_url` 为空，返回 `policy.action_parameter_required`
- 如果策略不是 `tencent_cos`，返回 `policy.action_unsupported`
- AsterDrive 使用固定 rule id `asterdrive-presigned-access`
- 腾讯云 COS 没有原子追加 CORS rule 的接口；实现是 `GET Bucket cors` 后保留其他 rule、替换同 ID rule，再 `PUT Bucket cors` 写回完整配置
- `PUT Bucket cors` 必须带 `Content-MD5`，服务端会对 XML body 计算 MD5 并参与 COS 签名
- 成功执行会写管理员审计日志，action 字符串统一是 `admin_trigger_storage_action`，details 里包含 `action`、`driver_type`、`used_draft_values` 和 `mutates_remote_state`

成功响应示例：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "action": "configure_tencent_cos_cors",
    "tencent_cos_cors": {
      "rule_id": "asterdrive-presigned-access",
      "allowed_origins": [
        "https://drive.example.com",
        "https://panel.example.com"
      ],
      "request_id": "NmEy...",
      "preserved_rule_count": 1,
      "replaced_existing_rule": true,
      "response_vary": true
    }
  }
}
```

常见错误码：

| 错误码 | 含义 |
| --- | --- |
| `policy.action_unsupported` | 当前 action 不支持该策略或驱动类型 |
| `policy.action_parameter_required` | action 需要的后端配置缺失，例如 `public_site_url` 为空 |
| `policy.action_parameter_invalid` | action 参数或后端派生参数非法 |
| `storage.auth_failed` | COS 凭证错误或签名失败 |
| `storage.permission_denied` / `storage.permission` | COS CAM 权限不足，例如缺少 `name/cos:PutBucketCORS` |
| `storage.misconfigured` | COS 返回配置类错误，例如 bucket、endpoint、请求头或 XML 不符合要求 |
| `storage.transient_failure` / `storage.transient` | COS 或网络临时失败，可提示稍后重试 |

## 存储迁移

管理员可以通过这组接口创建和恢复跨存储策略的 blob 迁移任务。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `POST` | `/admin/storage-migrations` | 创建存储策略迁移任务 |
| `POST` | `/admin/storage-migrations/dry-run` | 预检查迁移计划，不创建任务 |
| `POST` | `/admin/storage-migrations/{task_id}/resume` | 继续执行已有迁移任务 |
| `POST` | `/admin/policies/{id}/recovery-probe` | 只读抽样检查源策略是否有可恢复内容 |
| `POST` | `/admin/policies/{id}/forced-purge-preview` | 生成永久清除的实时影响摘要、阻塞项和确认短语 |
| `POST` | `/admin/policies/{id}/forced-purge` | 创建经过摘要与短语确认的永久清除任务 |

创建请求体：

```json
{
  "source_policy_id": 1,
  "target_policy_id": 2,
  "mode": "normal"
}
```

当前实现注意点：

- `source_policy_id` 和 `target_policy_id` 都必须大于 0，而且不能相同
- 存储迁移不提供源策略删除参数；迁移完成后的源策略删除仍是独立管理员操作
- `mode = "recover_available"` 必须提交 `/recovery-probe` 返回的 `recovery_plan_hash`；任务会重新检查 source/target policy revision
- read probe 只执行 metadata 和有限 range 实际读取，不写入或删除源对象；`recoverable` 只证明任务值得启动，不代表所有 blob 都存在
- 恢复任务先迁移 `VirtualEmpty`，再逐个复制 stored blob；缺失对象留在源策略下并计入结果，其余可读数据继续迁移；任务本身始终保留源策略
- `dry-run` 会检查目标策略是否支持 stream upload，并尝试对目标存储做一次写删探测
- `dry-run` 会返回 `target_capacity_check` 和 `target_capacity`。容量判断使用预计仍需复制的 blob 总字节数，不使用源策略总字节数；目标已有的 content SHA-256 blob 不计入预计复制量。
- `target_capacity_check = "insufficient"` 会阻止创建任务；`unsupported` 和 `unavailable` 只会进入 warnings，调用方需要提示管理员自行确认目标容量。
- `dry-run` 会返回 `opaque_key_conflict_count`，表示源策略 opaque blob key 在目标策略已经存在，执行时需要为这些源 blob 生成新的迁移 key。
- 任务本身会落到 `BackgroundTaskKind::StoragePolicyMigration`
- 这类任务有独立 checkpoint，恢复入口只接受该 kind
- 迁移任务完成后，结果里会包含扫描、迁移、合并、跳过、失败、迁移字节数和 `renamed_opaque_blobs`
- 跨策略匹配只允许 content SHA-256 blob 参与：`hash` 必须是 64 位十六进制，且目标 blob 的 `hash` 和 `size` 都匹配。Opaque blob 永不跨策略 merge；如果目标策略已有同 opaque key，执行阶段会把源 blob 改成新的 `migration-...` key 并复制到新路径。
- forced purge 仅由 placement target 阻塞；活动 upload session 会显示在影响摘要中，并由已确认任务放弃本地 session/临时目录。completed session 不计入活动数，也不阻塞灾害清除。
- forced purge 会永久删除所有引用源策略 blob 的完整 file history，因此连带删除 direct share、trash entry 并回收实际全部 retained revision 配额；所有引用清零后才删除 blob 元数据和策略。

## 远端节点

远端节点是 primary 管理的 follower 存储节点，主要给 `driver_type = "remote"` 的存储策略使用。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/remote-nodes` | 分页列出受管 follower 节点 |
| `POST` | `/admin/remote-nodes` | 创建远端节点记录 |
| `GET` | `/admin/remote-nodes/{id}` | 读取远端节点详情 |
| `PATCH` | `/admin/remote-nodes/{id}` | 更新名称、地址、传输模式或启用状态 |
| `DELETE` | `/admin/remote-nodes/{id}` | 删除远端节点；仍被策略引用时会拒绝 |
| `POST` | `/admin/remote-nodes/{id}/test` | 测试已保存远端节点连接 |
| `POST` | `/admin/remote-nodes/test` | 用临时参数测试远端节点连接 |
| `POST` | `/admin/remote-nodes/{id}/enrollment-token` | 生成 follower enrollment 命令 |
| `GET` | `/admin/remote-nodes/{id}/storage-target-connectors` | 列出 follower 侧远程存储目标可用 connector descriptor 与 localization catalog，可带 `locale` |
| `GET` | `/admin/remote-nodes/{id}/storage-targets` | 列出 follower 侧远程存储目标 |
| `POST` | `/admin/remote-nodes/{id}/storage-targets` | 创建 follower 侧远程存储目标 |
| `PATCH` | `/admin/remote-nodes/{id}/storage-targets/{target_key}` | 更新 follower target；被策略引用时拒绝修改 connector config，但允许改显示名称和仅轮换凭据 |
| `DELETE` | `/admin/remote-nodes/{id}/storage-targets/{target_key}` | 删除无引用 follower target；同一 node + target key 仍被任一策略绑定时拒绝 |

远程 target API 与普通 storage policy 共用 connector descriptor 和 connection envelope。旧 `/ingress-profile-drivers`、`/ingress-profiles` 以及 `/storage-target-drivers` 路径都已移除；客户端必须使用 `/storage-target-connectors` 和 `/storage-targets`。DTO 字段名使用 `target_key`。

Remote policy 的 `remote_node_id`、`remote_storage_target_key` 和 `base_path` 在显式绑定后共同构成不可变物理落点。需要更换位置时必须创建新 policy，并走 policy-to-policy storage migration；传输策略等不改变位置的设置仍可编辑。0.5.1 遗留且 target key 为空的 policy 只允许在 node 和 base path 不变时补选一次已应用 target，之后同样锁定。Primary 使用 storage-topology lock 串行化 policy 创建/删除与 target mutation，避免 target 引用检查后并发出现新 policy。

创建远端节点示例：

```json
{
  "name": "edge-sh-01",
  "base_url": "",
  "transport_mode": "auto",
  "is_enabled": true
}
```

当前实现注意点：

- `transport_mode` 支持 `direct`、`reverse_tunnel`、`auto`；创建时不传默认 `direct`，更新时可通过 `PATCH /admin/remote-nodes/{id}` 修改
- `direct` 要求 `base_url` 可由 primary 直连；如果远端策略引用这个节点，`base_url` 不能为空
- `reverse_tunnel` 不要求 follower 被 primary 直连，但 follower 必须能主动连到 primary 的 `/api/v1/internal/remote-tunnel/*`
- `auto` 在 `base_url` 非空时按 direct 连接，`base_url` 为空时走 reverse tunnel
- `base_url` 为空时通常走 enrollment 流程，由 follower 兑换绑定信息后再完成实际接入
- `/enrollment-token` 返回给 CLI 使用的命令信息；follower 会再调用公开 enrollment 接口完成 redeem / ack
- `GET /admin/remote-nodes` 支持 `limit`（默认 `50`，最大 `100`）、`after_value` / `after_id`、`sort_by`、`sort_order`，响应为 `CursorPage`
- 远端节点详情会返回 `transport_mode`、`enrollment_status`、`last_probe_error`、`capabilities`、`last_probe_at` 和 `tunnel`
- `last_probe_error` / `last_probe_at` 属于显式 capability probe 或 connection test；它们描述最近一次探测，不是 reverse tunnel 的运行态
- `tunnel.status` 根据最近 poll / stream handshake 和在线 TTL 推导；`tunnel.last_handshake_at` 是 primary 最近一次成功握手时间
- `tunnel.runtime_error` 是 reverse tunnel 运行态的暂时错误。下一次成功 poll / stream handshake 会清空它；它不是历史错误日志，也不应与节点探测的 `last_probe_error` 混用
- 这些重命名后的字段属于公开管理契约：旧名称不再返回，也不保留响应 alias，API 客户端需要一次性迁移到 `last_probe_error`、`last_probe_at`、`tunnel.runtime_error` 和 `tunnel.last_handshake_at`。数据库迁移只重命名列并保留原值。
- reverse tunnel 模式不能配合 remote 浏览器预签名上传 / 下载策略使用。创建或更新远端策略、切换远端节点传输模式时，如果引用该节点的策略使用 `remote_upload_strategy = "presigned"` 或 `remote_download_strategy = "presigned"`，服务端会拒绝这个组合
- 远程存储目标的请求体和 follower 内部协议一致，见 [内部存储协议](./internal-storage.md)

## 外部认证提供商

外部认证 provider 由管理员配置，匿名登录入口只读取启用后的公开摘要。当前支持的 provider kind 是 `oidc`、`generic_oauth2`、`github`、`qq`、`google` 和 `microsoft`。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/external-auth/provider-kinds` | 列出服务端支持的外部认证类型 |
| `GET` | `/admin/external-auth/providers` | 分页列出外部认证提供商 |
| `POST` | `/admin/external-auth/providers` | 创建外部认证提供商 |
| `POST` | `/admin/external-auth/providers/test` | 用草稿参数测试 provider 配置 |
| `GET` | `/admin/external-auth/providers/{id}` | 读取 provider 详情 |
| `PATCH` | `/admin/external-auth/providers/{id}` | 更新 provider |
| `DELETE` | `/admin/external-auth/providers/{id}` | 删除 provider |
| `POST` | `/admin/external-auth/providers/{id}/test` | 测试已保存 provider |

创建 OIDC provider 示例：

```json
{
  "provider_kind": "oidc",
  "display_name": "Corp SSO",
  "icon_url": "/static/external-auth/corp.svg",
  "issuer_url": "https://idp.example.com",
  "client_id": "asterdrive",
  "client_secret": "secret",
  "scopes": "openid email profile",
  "enabled": true,
  "auto_provision_enabled": true,
  "allowed_domains": ["example.com"],
  "authoritative_domains": ["corp.example"],
  "trusted_tenant": null
}
```

创建 Generic OAuth2 provider 示例：

```json
{
  "provider_kind": "generic_oauth2",
  "display_name": "Logto",
  "icon_url": "/static/external-auth/oauth-logo.svg",
  "issuer_url": "https://id.example.com",
  "authorization_url": "https://id.example.com/oidc/auth",
  "token_url": "https://id.example.com/oidc/token",
  "userinfo_url": "https://id.example.com/oidc/me",
  "client_id": "asterdrive",
  "client_secret": "secret",
  "scopes": "openid email profile",
  "enabled": true,
  "auto_provision_enabled": false,
  "authoritative_domains": ["corp.example"],
  "trusted_tenant": "11111111-2222-3333-4444-555555555555"
}
```

创建 Microsoft provider 示例：

```json
{
  "provider_kind": "microsoft",
  "display_name": "Microsoft",
  "icon_url": "/static/external-auth/microsoft-logo.svg",
  "options": {
    "microsoft": {
      "tenant": "organizations"
    }
  },
  "client_id": "00000000-0000-0000-0000-000000000000",
  "client_secret": "secret-value",
  "scopes": "openid profile email",
  "enabled": true,
  "auto_provision_enabled": false
}
```

当前实现注意点：

- provider `key` 由服务端生成，登录路径使用 `/auth/external-auth/{kind}/{provider}/start`
- `issuer_url`、`authorization_url`、`token_url`、`userinfo_url` 必须是 HTTPS，localhost 例外；fragment 不允许
- `oidc` 支持 discovery；`generic_oauth2` 要手动配置 authorization、token 和 userinfo endpoint
- `github`、`qq`、`google` 和 `microsoft` 是专用 provider kind，端点和默认 claim 语义由后端 driver 固定；不要在请求里传这些 provider 不支持的手动 endpoint
- `microsoft` 的租户配置走 `options.microsoft.tenant`，支持 `common`、`organizations`、`consumers` 或具体 tenant UUID；读取详情时会返回规范化后的 `options`
- `options` 当前主要用于 provider 专用配置；非 Microsoft provider 传 `options.microsoft` 会被拒绝
- provider kind 的能力、默认 scope 和字段要求来自 `GET /admin/external-auth/provider-kinds`
- `client_secret` 在读取详情时会脱敏为 `***REDACTED***`，同时返回 `client_secret_configured`；密钥以 `auth.mfa_secret_key` 按 provider id 绑定加密存储，创建/更新时写入，`null` 清空，省略或 `***REDACTED***` 保留已存密钥，明文不会离开服务端
- `auto_provision_enabled` 控制 provider 证明邮箱后首次登录何时创建本地用户：开=立即创建，关=邮件补验后创建；仍受公开注册开关和 `allowed_domains` 约束。未配置邮件投递时，关等同于立即创建（provider 未证明的地址仍返回 `mail.not_configured`）
- 删除 provider 需要在锁住的 live session 内重新确认调用者仍是管理员，且仍受“最后一个启用的外部登录提供方”保护
- `allowed_domains` 限制新身份和已有绑定登录可接受的邮箱域名
- `authoritative_domains` 列出该 provider 具有权威性的邮箱域名；域名内 provider 已核实的地址按权威处理（更新时传 `null` 清空）
- `trusted_tenant` 是对权威域名受信任的 Microsoft Entra 租户 ID（UUID），必须等于 Microsoft provider 在 `options.microsoft.tenant` 配置的单一租户，保存时规范为小写，更新时传 `null` 清空；修改后仍与已存租户不匹配会返回 400
- provider 没有“按邮箱自动绑定”或“要求已验证邮箱”开关：Forge 登录内核从不按邮箱把身份关联到已有账号（账号主人登录后在绑定页确认），provider 未担保的邮箱固定进入邮件补验，是否担保由登录声明的证据判断（Microsoft 与 QQ 的邮箱声明从不视为已验证）
- Generic OAuth2 有 `client_secret` 时使用 `client_secret_post` 发起一次 token exchange；不会为了探测认证方式重放 authorization code
- 专用 provider 的行为细节见 [外部认证模块](../design/external-auth.md)
- `GET /admin/external-auth/providers` 使用 `limit`（默认 `50`，最大 `100`）和 `after_value` / `after_id` cursor，响应为 `CursorPage`（`next_cursor` 为 `StringIdCursor`）
- 创建、更新、删除和测试都会写管理员审计日志

## 文件与 Blob 管理

这组接口是管理员侧的文件 / blob 观测与维护入口，不是业务 API。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/files` | 查看文件记录、所属 blob 和版本摘要 |
| `GET` | `/admin/files/{id}` | 查看单个文件和该文件的版本摘要 |
| `GET` | `/admin/file-blobs` | 查看 blob 记录、hash 类型和引用计数 |
| `GET` | `/admin/file-blobs/{id}` | 查看单个 blob 的文件与版本引用 |
| `POST` | `/admin/file-blobs/maintenance` | 为指定 blob 创建维护任务 |
| `PUT` | `/admin/folders/{id}/policy` | 跨个人 / 团队作用域设置或清除目录显式策略 |

当前实现注意点：

- `GET /admin/files` 支持 `name`、`blob_id`、`policy_id`、`owner_user_id`、`team_id`、`deleted`、`limit`、`after_value` / `after_id`、`sort_by`、`sort_order`
- `GET /admin/file-blobs` 支持 `hash`、`policy_id`、`storage_path`、`ref_count_min`、`ref_count_max`、`size_min`、`size_max`、`uploader_user_id`、`health`、`hash_kind`、`limit`、`after_value` / `after_id`、`sort_by`、`sort_order`
- `uploader_user_id` 按引用文件的 `created_by_user_id` 过滤，与详情上传者口径一致；同一上传者多次引用不会重复返回 blob
- `health` 可选 `healthy`、`orphan`、`ref_count_mismatch`、`cleanup_claimed`；实际引用为文件引用加有效非当前版本引用，清理认领状态优先于计数异常。过滤在 SQL 层执行，分页与 total 使用相同条件
- `hash_kind` 可选 `content_sha256`、`opaque`：64 个 ASCII 十六进制字符（大小写均可）为 `content_sha256`，其余为 `opaque`；过滤与展示使用相同口径
- `size_min` / `size_max` 始终以字节传输。管理面板支持 B / KB / MB / GB / TB（1024 进制），min / max 各自独立选择展示单位，URL 保存字节边界及 `sizeMinUnit` / `sizeMaxUnit`；旧 `sizeUnit` 链接初始化两个单位后规范化为新格式
- 面板文本和数值输入防抖提交查询；策略及用户通过分页搜索下拉选择，URL 恢复时补查选中项名称。查找结果在当前后台路由会话内使用有界的 30 秒缓存，相同并发查找共用请求；最后一个使用者取消后才取消底层请求，显式重试绕过缓存
- `POST /admin/file-blobs/maintenance` 请求体为 `{ "action": "...", "blob_ids": [...] }`，`blob_ids` 可省略；提供时必须非空且当前最多 1000 个
- `action` 支持 `integrity_check`、`ref_count_reconcile`、`orphan_cleanup`
- `integrity_check` 只检查对象是否存在以及对象大小是否和 blob 记录一致，不修改 blob
- `ref_count_reconcile` 会按当前文件和文件版本引用重新计算并修正 `ref_count`
- `orphan_cleanup` 会先重新计算引用，再只清理实际引用数和 `ref_count` 都为 0 的孤儿 blob

管理员目录策略请求使用 `{ "policy_id": 12 }`；传 `{ "policy_id": null }` 会清除显式目录策略。非空 `policy_id` 必须大于 `0`，并且目标策略必须可用于目录绑定。已锁定或已进入回收站的目录会拒绝修改。成功响应返回更新后的 `FolderInfo`，同时写入 `folder_policy_change` 审计并发布 storage change event。

## 策略组

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/policy-groups` | 列出全部存储策略组 |
| `POST` | `/admin/policy-groups` | 创建策略组 |
| `GET` | `/admin/policy-groups/{id}` | 读取策略组详情 |
| `POST` | `/admin/policy-groups/{id}/simulate` | 按文件名、大小、MIME 和可选目录策略模拟落点 |
| `PATCH` | `/admin/policy-groups/{id}` | 更新策略组 |
| `DELETE` | `/admin/policy-groups/{id}` | 删除策略组 |
| `POST` | `/admin/policy-groups/{id}/migrate-assignments` | 迁移用户与团队的策略组绑定（仅更新 `policy_group_id`），响应统计分别返回受影响用户数、团队数与总绑定数 |

创建示例：

```json
{
  "name": "default-hot-cold",
  "description": "小文件走本地，大文件走对象存储",
  "is_enabled": true,
  "is_default": false,
  "items": [
    {
      "policy_id": 1,
      "priority": 10,
      "min_file_size": 0,
      "max_file_size": 10485760
    },
    {
      "policy_id": 2,
      "priority": 20,
      "min_file_size": 10485761,
      "max_file_size": 0
    }
  ]
}
```

当前实现注意点：

- 策略组配置仍需至少包含一个策略项；删除最后一个默认策略组会使系统回到 `needs_storage`
- 同一组里 `policy_id` 和 `priority` 都不能重复
- `is_default = true` 的组必须保持启用
- 已被用户或团队绑定的策略组不能直接删掉；被绑定时也不能随便禁用
- `/migrate-assignments` 会同时迁移用户和团队的策略组绑定，仅更新各自的 `policy_group_id`；响应中的 `affected_users`、`affected_teams`、`migrated_assignments` 分别表示受影响用户数、团队数与总绑定数
- `GET /admin/policy-groups` 支持 `limit`（默认 `50`，最大 `100`）、`after_value` / `after_id`、`sort_by`、`sort_order`，响应为 `CursorPage`

迁移请求体很简单：

```json
{
  "target_group_id": 9
}
```

## 用户

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/users` | 列出用户 |
| `POST` | `/admin/users` | 管理员直接创建用户 |
| `GET` | `/admin/users/{id}` | 获取用户详情 |
| `PATCH` | `/admin/users/{id}` | 更新角色、状态、总配额、策略组绑定和强制改密标记 |
| `PUT` | `/admin/users/{id}/password` | 管理员直接重置用户密码 |
| `DELETE` | `/admin/users/{id}/mfa` | 清空用户 MFA 配置并吊销会话 |
| `POST` | `/admin/users/{id}/sessions/revoke` | 吊销该用户所有现有会话 |
| `DELETE` | `/admin/users/{id}` | 永久删除用户及其全部数据 |
| `GET` | `/admin/users/{id}/avatar/{size}` | 读取指定用户已上传头像 |
| `POST` | `/admin/users/invitations` | 创建用户邀请 |
| `GET` | `/admin/users/invitations` | 分页列出用户邀请 |
| `POST` | `/admin/users/invitations/{id}/revoke` | 撤销 pending 邀请 |

`GET /admin/users` 现在支持：

- `limit`：默认 `50`，最大 `100`
- `after_value` / `after_id`：`(sort_value, id)` cursor
- `keyword`
- `role`
- `status`
- `standing`：邮箱状态，取 `awaiting_activation`、`unchecked`、`assumed` 或 `proven`，与 `keyword` / `role` / `status` 组合使用，`total` 只统计筛选后的结果
- `sort_by`
- `sort_order`

响应为 `CursorPage`：`items`、`total`、`limit`、`next_cursor`（`{ "value": "...", "id": <id> }` 或 `null`）。用户响应包含 `email_standing` 与 `email_verified_at`（仅 `proven` 地址有所有者验证时间）；`email_verified` 为兼容保留，对 `assumed` 和 `proven` 都是 `true`。

`POST /admin/users` 的请求体与普通注册类似：

```json
{
  "username": "alice",
  "email": "alice@example.com",
  "password": "password",
  "must_change_password": false
}
```

`password` 可省略或留空。此时服务端会生成 24 字符临时密码，自动设置 `must_change_password = true`，并且只在创建响应里返回一次 `generated_password`。如果请求里提供了密码，`must_change_password` 默认是 `false`，除非显式传 `true`。

邀请创建请求为 `{ "email": "new-user@example.com" }`，成功返回 `201`。同一邮箱已有 pending 邀请时，旧邀请会先被撤销；服务端随后创建新 pending 记录并把邀请邮件加入 outbox；链接只通过邮件发给被邀请人，任何 API 响应都不返回链接。创建邀请要求已配置邮件投递和 public site URL，且关闭密码登录时拒绝邀请。列表按 `(issued_at, id)` 倒序使用 cursor 分页：`limit`（默认 `20`，最大 `100`）和 `after_created_at` / `after_id`，响应为 `CursorPage`（`next_cursor` 为 `{ "value": "<issued_at>", "id": <id> }` 或 `null`）。状态包括 `pending`、`accepted`、`expired`、`revoked`；接受后 `email` 为 `null`（地址归接受该邀请的账号），撤销接口只接受仍为 pending 的邀请。

### 更新用户示例

```json
{
  "role": "user",
  "status": "active",
  "storage_quota": 107374182400,
  "policy_group_id": 3
}
```

注意：

- `storage_quota = 0` 表示不限
- `policy_group_id` 不传表示保持不变；当前实现明确拒绝 `null`
- 只有最后一个活跃管理员不能被禁用、降级或删除；存在其他活跃管理员时，初始管理员也可以被调整
- `PATCH /admin/users/{id}` 支持 `must_change_password: true | false`。设为 `true` 会要求用户下次成功登录后先修改密码；设为 `false` 可在用户完成改密前清除这个要求。这个字段变化时会递增 `session_version`、删除该用户现有 refresh session，并在 `admin_update_user` 审计 details 中记录新的 `must_change_password` 值。
- `must_change_password = true` 时，密码登录、MFA 完成、Passkey 登录完成和外部认证登录完成都会返回 `status = "password_change_required"`，并签发只能改密的受限 access token。这个 token 只能调用 `GET /auth/me`、`PUT /auth/password` 和 `POST /auth/logout`；普通认证接口会返回 `403` 和 `auth.password_change_required`。`POST /auth/refresh` 在强制改密状态或改密 token scope 下也会被拒绝。`PUT /auth/password` 仍然必须提供当前临时密码，成功后自动清除 `must_change_password`。
- `PUT /admin/users/{id}/password` 使用 `{ "password": "new-secret" }`
- `DELETE /admin/users/{id}/mfa` 通过 Forge `AdminChange::RemoveSecondFactor` 删除该账号的 TOTP factor、恢复码和旧版恢复码，递增 session version 并结束全部会话与 pending sign-in；用户需要重新登录并重新配置 MFA
- `POST /admin/users/{id}/sessions/revoke` 会让这个用户现有 JWT / Cookie 会话全部失效
- `GET /admin/users/{id}/avatar/{size}` 只会返回“已上传头像”的二进制资源；Gravatar 应看用户详情里的 `profile.avatar.url_*`
- `DELETE /admin/users/{id}` 仅拒绝删除最后一个活跃管理员；这是两步删除：账号的会话、通行密钥和关联登录立即结束，名字立即释放，随后由后台任务（`com.astercosm.forge.auth.account_purge`）分批清理该账号的文件、分享、WebDAV 账号等数据。接口返回时清理尚未完成，不再立即返回各项删除计数；清理结果写入日志

## 团队

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/teams` | 分页查看全部团队 |
| `POST` | `/admin/teams` | 创建团队并指定初始团队管理员 |
| `GET` | `/admin/teams/{id}` | 读取团队详情 |
| `PATCH` | `/admin/teams/{id}` | 更新团队名称、描述、策略组 |
| `DELETE` | `/admin/teams/{id}` |归档团队 |
| `POST` | `/admin/teams/{id}/restore` | 恢复已归档团队 |
| `GET` | `/admin/teams/{id}/audit-logs` | 查看团队审计记录 |
| `GET` | `/admin/teams/{id}/audit-logs/export` | 流式导出指定团队审计 CSV |
| `GET` | `/admin/teams/{id}/members` | 分页查看团队成员 |
| `POST` | `/admin/teams/{id}/members` | 添加团队成员 |
| `PATCH` | `/admin/teams/{id}/members/{member_user_id}` | 调整成员角色 |
| `DELETE` | `/admin/teams/{id}/members/{member_user_id}` | 移除团队成员 |

`GET /admin/teams` 支持：

- `limit`（默认 `50`，最大 `100`）
- `after_value` / `after_id`：`(sort_value, id)` cursor
- `keyword`
- `archived`
- `sort_by`
- `sort_order`

响应为 `CursorPage`（`next_cursor` 为 `StringIdCursor`）。

创建示例：

```json
{
  "name": "Operations",
  "description": "跨职能运营空间",
  "admin_identifier": "lead@example.com",
  "policy_group_id": 4
}
```

当前实现注意点：

- `admin_user_id` 和 `admin_identifier` 二选一，不能同时传，也不能都不传
- 创建团队时如果没传 `policy_group_id`，会退回系统默认策略组；如果系统没有默认组，创建会失败
- 团队更新接口也支持 `policy_group_id`，但和用户一样，当前实现拒绝显式传 `null`
- 团队成员列表支持 `keyword`、`role`、`status`、`sort_by`、`sort_order`，分页使用 `limit`（默认 `20`，最大 `100`）和 `after_value` / `after_id` cursor；响应带 `items` / `total` / `limit` / `next_cursor`，以及团队级 `owner_count` 和 `manager_count`
- 团队审计接口支持 `user_id`、`action`、`entity_type`、`entity_id`、`after`、`before` 筛选，分页使用 `limit`（默认 `20`，最大 `200`）和 `after_value` / `after_id` cursor，响应为 `CursorPage`

## 后台任务

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/tasks` | 分页查看全站后台任务 |
| `POST` | `/admin/tasks/cleanup` | 按条件清理已结束任务记录 |

`GET /admin/tasks` 支持：

- `limit`：默认 `20`，最大 `100`
- `after_id`：上一页最后一条任务的 id
- `kind`
- `status`

响应为 `CursorPage`（`items`、`total`、`limit`、`next_cursor` 为 `{ "id": <id> }` 或 `null`）；`items` 条目是 `{ "entry": "task", ...TaskInfo }` 或 `{ "entry": "undecodable", "id": <id> }`。

清理请求体：

```json
{
  "finished_before": "2026-03-31T12:00:00Z",
  "kind": "archive_extract",
  "status": "succeeded"
}
```

当前实现注意点：

- `finished_before` 必填
- `kind` 和 `status` 不传时表示不按该字段过滤
- `status` 只能清理终态值：`succeeded`、`failed`、`canceled`
- 清理接口只删除终态任务，响应返回 `{ "removed": 3 }`

`GET /admin/tasks` 返回产品任务队列里的后台任务，例如归档、缩略图、媒体元数据、链接导入、回收站清空、目录树变更和存储策略清理。`system_runtime` 是已退役的历史 kind：升级导入不会保留这类历史记录，它只作为 API 过滤值存在。

计划维护任务和 Forge 领域 upkeep 不在这个列表里，它们在计划任务 catalog 中记录状态（`statuses` / `events`）：

- Drive 维护：`task-cleanup`、`upload-cleanup`、`completed-upload-cleanup`、`blob-reconcile`、`system-health-check`、`trash-cleanup`、`team-archive-cleanup`、`lock-cleanup`、`workspace-activity-cleanup`、`wopi-session-cleanup`、`admin-content-access-cleanup`
- Forge 领域 upkeep：`com.astercosm.forge.audit.upkeep`、`com.astercosm.forge.mail.upkeep`、`com.astercosm.forge.auth.upkeep`、`com.astercosm.forge.auth.external.upkeep`、`com.astercosm.forge.tasks.upkeep`

每次运行记录 `Worked`、`Idle` 或 `Failed`；失败保留稳定的错误码，健康且空闲的运行不写事件。

## 系统运行时配置

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/config` | 列出全部运行时配置 |
| `GET` | `/admin/config/schema` | 读取系统配置 schema |
| `GET` | `/admin/config/template-variables` | 读取模板变量清单 |
| `GET` | `/admin/config/media-processing-status` | 读取媒体处理器的已配置、运行时可用和有效启用状态 |
| `GET` | `/admin/config/{key}` | 获取单个配置项 |
| `PUT` | `/admin/config/{key}` | 设置配置项 |
| `DELETE` | `/admin/config/{key}` | 删除配置项 |
| `POST` | `/admin/config/{key}/action` | 对特定配置目标执行动作 |

### 当前常用 key

- 具体定义以 `/admin/config/schema` 和 `src/config/definitions.rs` 为准；下面只列一批当前高频项，不是完整清单。邮件 SMTP、邮件模板、头像上传限制、注册/找回 TTL、分页上限等键也都在 schema 里
- `default_storage_quota`
- `webdav_enabled`
- `webdav_max_active_locks_per_user`
- `webdav_download_audit_coalesce_window_secs`
- `webdav_block_system_files_enabled`
- `webdav_block_system_file_patterns`
- `trash_retention_days`
- `team_archive_retention_days`
- `max_versions_per_file`
- `auth_allow_user_registration`
- `auth_register_activation_enabled`
- `auth_external_first_password_required`
- `auth_local_email_allowlist`
- `auth_local_email_blocklist`
- `auth_passkey_login_enabled`
- `auth_password_login_enabled`
- `auth_email_code_login_enabled`
- `auth_email_code_login_allow_totp_fallback`
- `auth_email_code_login_ttl_secs`
- `auth_email_code_login_resend_cooldown_secs`
- `audit_log_enabled`
- `audit_log_recorded_actions`
- `audit_log_retention_days`
- `public_site_url`
- `cors_enabled`
- `cors_allowed_origins`
- `cors_allow_credentials`
- `cors_max_age_secs`
- `gravatar_base_url`
- `mail_outbox_dispatch_interval_secs`
- `mail_outbox_retention_days`
- `background_task_dispatch_interval_secs`
- `background_task_dispatch_idle_max_interval_secs`
- `background_task_max_concurrency`
- `maintenance_cleanup_interval_secs`
- `blob_reconcile_interval_secs`
- `remote_node_health_test_interval_secs`
- `team_member_list_max_limit`
- `task_list_max_limit`
- `background_task_archive_max_concurrency`
- `background_task_thumbnail_max_concurrency`
- `background_task_storage_migration_max_concurrency`
- `share_stream_session_ttl_secs`
- `offline_download_engine`
- `offline_download_engine_registry_json`
- `offline_download_max_file_size_bytes`
- `offline_download_max_mb_per_sec`
- `offline_download_max_concurrency`
- `offline_download_request_timeout_secs`
- `offline_download_temp_dir`
- `offline_download_aria2_rpc_url`
- `offline_download_aria2_rpc_secret`
- `offline_download_aria2_request_timeout_secs`
- `offline_download_aria2_split`
- `offline_download_aria2_max_connection_per_server`
- `offline_download_aria2_lowest_speed_limit_bytes_per_sec`
- `archive_extract_max_source_bytes`
- `archive_extract_max_uncompressed_bytes`
- `archive_extract_max_entries`
- `archive_extract_max_files`
- `archive_extract_max_directories`
- `archive_extract_max_depth`
- `archive_extract_max_path_bytes`
- `archive_extract_max_compression_ratio`
- `archive_extract_max_entry_compression_ratio`
- `archive_extract_max_duration_secs`
- `archive_build_max_entries`
- `archive_build_max_total_source_bytes`
- `archive_build_max_temp_bytes`
- `archive_compress_enabled`
- `archive_download_user_enabled`
- `archive_download_share_enabled`
- `archive_preview_enabled`
- `archive_preview_user_enabled`
- `archive_preview_share_enabled`
- `archive_preview_max_source_bytes`
- `archive_preview_max_entries`
- `archive_preview_max_manifest_bytes`
- `archive_preview_max_duration_secs`
- `task_retention_days`
- `task_retention_hours`
- `archive_extract_max_staging_bytes`
- `avatar_max_upload_size_bytes`
- `thumbnail_max_source_bytes`
- `thumbnail_max_dimension`
- `image_preview_max_dimension`
- `media_metadata_enabled`
- `media_metadata_max_source_bytes`
- `media_processing_registry_json`
- `frontend_image_preview_preference`
- `mail_template_login_email_code_subject`
- `mail_template_login_email_code_html`

`thumbnail_max_source_bytes` 控制哪些源文件允许进入缩略图生成；`thumbnail_max_dimension` 和 `image_preview_max_dimension` 分别控制列表缩略图和预览面板图片生成后的最长边。调整尺寸会进入带尺寸后缀的 derivative cache namespace，不会覆盖另一种配置尺寸下的缓存。

归档与 WebDAV 的几个开关需要特别区分：

- `archive_compress_enabled` 默认 `true`，控制把选中项目压缩成工作空间内新 ZIP 文件的 `/batch/archive-compress`；关闭时返回 `archive_compress.disabled`。
- `archive_download_user_enabled` 默认 `true`，控制已登录用户在个人和团队空间创建、消费 ZIP 打包下载 ticket；关闭时返回 `archive_download.user_disabled`。
- `archive_download_share_enabled` 默认 `true`，控制公开分享访客创建、消费 ZIP 打包下载 ticket；关闭时返回 `archive_download.share_disabled`。
- `webdav_max_active_locks_per_user` 默认 `1024`，达到上限后拒绝该用户的新 `LOCK`。
- `webdav_download_audit_coalesce_window_secs` 默认 `30` 秒，用于合并同一账号、文件、请求类型和客户端指纹的重复 WebDAV 下载审计；设为 `0` 表示逐次记录。

`media_processing_registry_json` 是统一媒体处理注册表，用来管理内置 `images`、内置 `lofty`、VIPS CLI、FFmpeg CLI、FFprobe CLI 的启用状态、能力用途、后缀绑定和命令路径。缩略图与媒体元数据都走这条注册表；`media_metadata_enabled` 只保留为媒体元数据总开关，单类媒体是否启用由对应处理器控制。

`POST /admin/config/media_processing_registry_json/action` 支持 `test_vips_cli`、`test_ffmpeg_cli` 和 `test_ffprobe_cli`，会用当前草稿注册表或已保存注册表里的命令执行探测，适用于二进制文件改名、不在 PATH 下，或安装在自定义路径的环境。

链接导入由 `offline_download_*` 键控制。当前主要入口是结构化的 `offline_download_engine_registry_json`：它按顺序保存 `builtin` 和 `aria2` 引擎条目，并用 `enabled` 控制是否参与执行。启用多个引擎时会按注册表顺序尝试；全部关闭时链接导入被禁用。旧的 `offline_download_engine` 单值配置仍作为注册表缺失或无效时的兼容兜底。`offline_download_temp_dir` 是链接导入的临时 staging 根目录，留空时使用服务默认临时目录；填写时必须是双方都能访问的同一个绝对路径。

文件大小、单任务速度上限、任务并发数和请求超时对所有引擎都生效。速度键 `offline_download_max_mb_per_sec` 的单位是 MB/s，值为 `0` 表示不限速；在 aria2 引擎下会映射为单任务的 `max-download-limit`，不是全局 daemon 限速。

`offline_download_aria2_rpc_url`、`offline_download_aria2_rpc_secret`、`offline_download_aria2_request_timeout_secs`、`offline_download_aria2_split`、`offline_download_aria2_max_connection_per_server` 和 `offline_download_aria2_lowest_speed_limit_bytes_per_sec` 只在 aria2 引擎启用时使用。RPC URL 只能是 HTTP(S) 且不能带账号密码；RPC secret 是敏感配置，读取时会脱敏。AsterDrive 不透传任意 aria2 参数，只暴露这些管理员控制的安全子集。管理端可以对 `offline_download_engine_registry_json` 执行 `test_aria2_rpc` action，服务端会调用 `aria2.getVersion` 探测 RPC 地址、密钥和连通性。配置 action 可以通过 `value` 和 `draft_values` 携带未保存的前端草稿，所以 aria2 探测会使用当前草稿里的注册表、RPC 地址、密钥和超时，而不是只能测试已保存值。RPC 密钥错误会返回 `code = "offline_download.aria2_rpc_auth_failed"`；其他探测失败会返回 `code = "offline_download.aria2_rpc_probe_failed"`，不会复用 storage driver 错误码。运维部署、临时目录语义和常见问题见 [离线下载](https://drive.docs.astercosm.com/admin/offline-download/)。

内置引擎会把下载流式写入临时文件，再校验 SHA-256 并导入工作空间，不会把整文件先塞进内存。

邮箱验证码 MFA 由 `auth_email_code_login_*` 四个键控制。启用 `auth_email_code_login_enabled` 前，SMTP host、发件人地址必须完整，SMTP 用户名和密码也必须成对配置；如果后续邮件关键配置被改到不可投递状态，服务端会自动把 `auth_email_code_login_enabled` 写回 `false`。邮件正文和主题使用 `mail_template_login_email_code_subject` / `mail_template_login_email_code_html`。

- `wopi_access_token_ttl_secs`
- `wopi_lock_ttl_secs`
- `wopi_discovery_cache_ttl_secs`
- `frontend_preview_apps_json`

### `public_site_url`

`public_site_url` 的数据库 key 保持单数，但值语义是“公开站点来源列表”：

```json
{
  "key": "public_site_url",
  "value": ["https://drive.example.com", "https://panel.example.com"]
}
```

实现约束：

- `value_type` 是 `string_array`，管理 API 写入时必须传字符串数组；数据库中保存为规范化后的 JSON 数组字符串
- 每一项必须是精确 HTTP(S) origin，只包含协议、host 和可选端口
- 不接受路径、查询、片段、通配符、`*` 或非 HTTP(S) scheme
- 第一项是无请求上下文时的默认回退来源
- 有请求上下文时，服务端会用当前请求的 scheme/Host 在列表里做精确匹配，命中后用对应来源生成 WebDAV、分享、预览和 WOPI URL
- 这个列表不是 CORS 白名单；浏览器跨域访问仍然由 `cors_allowed_origins` 控制
- 这个列表会参与 Cookie 认证写操作的 same-site CSRF 来源信任判断

### 自定义配置可见度

`aster_forge_system_config` 里的自定义配置支持 `visibility` 字段，用来控制消费侧是否能通过公开接口读取：

| 可见度 | 行为 |
| --- | --- |
| `private` | 仅管理员可见，不会返回给 `/api/v1/public/custom-config` |
| `public` | 匿名即可读取 |
| `authenticated` | 需要有效访问 token 才会返回 |

`visibility` 只对 `source = "custom"` 的条目生效。系统内置配置不会使用这字段，也不允许通过它改成公开条目。省略该字段时，新建自定义配置默认是 `private`。

`GET /admin/config` 使用 cursor 分页：

- `limit`：默认 `50`，最大 `100`
- `after_id`：上一页最后一条配置项的 id

响应为 `CursorPage`（`items`、`total`、`limit`、`next_cursor` 为 `{ "id": <id> }` 或 `null`）。

### 读取 schema

这个接口会返回：

- `value_type`
- `label_i18n_key`
- `description_i18n_key`
- `category`
- `description`
- `requires_restart`
- `is_sensitive`

`GET /admin/config` 返回的是实际配置项分页，字段还会包含 `id`、`key`、`value`、`source`、`visibility`、`namespace`、`updated_at` 和 `updated_by`。敏感配置项的 `value` 会被脱敏成 `***REDACTED***`。

`GET /admin/config/media-processing-status` 不修改数据库配置，只探测当前实例的运行时命令并返回每个处理器的 `configured_enabled`、`runtime_available`、`effective_enabled` 和可选 `unavailable_reason`。`command_not_found` 不会包含配置中的本地命令路径；full/slim 镜像切换后用这条接口解释“数据库仍启用、当前实例不可生成”的状态。

前端管理后台就是靠它动态渲染设置页，而不是写死每个配置项。

### 配置分区

`category` 来自 `src/config/definitions.rs` 的允许列表，管理后台按一级分区展示，二级分区折叠成分组。当前系统分区如下：

- `site` / `site.preview`：站点公开入口、品牌和预览应用
- `user.registration_and_login` / `user.avatar`：注册登录和头像
- `auth`：认证 Cookie 和 token TTL
- `mail.config` / `mail.template`：发信配置和邮件模板
- `network`：CORS 等网络访问规则
- `runtime.mail` / `runtime.background_task` / `runtime.maintenance` / `runtime.limits` / `runtime.share_stream`：运行时派发、维护和限制
- `storage`：版本、回收站、团队归档和默认配额等存储保留策略
- `file_processing.archive_extract` / `file_processing.archive_preview` / `file_processing.archive_build` / `file_processing.offline_download` / `file_processing.media`：压缩包、链接导入和媒体处理
- `webdav` / `audit`：WebDAV 和审计日志

和自定义前端相关的公开读取接口见 [公共接口](./public.md) 里的 `GET /public/custom-config`。那里只会返回当前身份可见的自定义配置条目，不会暴露管理端字段。

旧的前端设置路径 `/admin/settings/general` 和 `/admin/settings/operations` 只保留为跳转兼容，不应再作为 `aster_forge_system_config.category` 写入。新增系统配置时必须使用已登记分区；如果确实需要新增分区，要同时补允许列表、前端路由 / 图标以及 zh/en 标题和描述文案。分类完整性测试会拦住未登记分区和缺少二级分区文案的配置。

### 读取模板变量

`GET /admin/config/template-variables` 会返回按类别分组的模板变量清单，当前主要给管理后台在邮件、品牌文案等支持模板占位符的配置项旁边做提示，不必把变量表硬编码在前端里。

### 设置配置项示例

```json
{
  "value": "14",
  "visibility": "public"
}
```

`visibility` 只允许对自定义配置使用。系统内置配置仍然只能写 `value`。

### 执行配置动作

当前已经落地三类动作目标：

- `POST /admin/config/mail/action`
- `POST /admin/config/frontend_preview_apps_json/action`
- `POST /admin/config/media_processing_registry_json/action`（`test_vips_cli`、`test_ffmpeg_cli`、`test_ffprobe_cli`）

邮件测试示例：

```json
{
  "action": "send_test_email",
  "target_email": "ops@example.com"
}
```

当前语义：

- `target_email` 不传时，默认发给当前管理员自己的邮箱
- `action = send_test_email` 会立即走运行时邮件发送链路
- 成功响应里会返回一段可直接展示给前端的 `message`
- 这条调用也会写管理员审计日志

预览应用 WOPI discovery 导入示例：

```json
{
  "action": "build_wopi_discovery_preview_config",
  "discovery_url": "https://office.example.com/hosting/discovery"
}
```

这条动作的当前语义：

- 目标 key 必须是 `frontend_preview_apps_json`
- `discovery_url` 必填，用来拉取并解析远端 WOPI discovery XML
- `value` 可选；传了就把它当“预览应用草稿 JSON”来导入并返回结果，不直接落库
- `value` 不传时，会基于当前线上配置或默认配置生成并直接写回 `frontend_preview_apps_json`
- 成功响应除了 `message`，还可能带一份新的 `value`，也就是归一化后的预览应用 JSON 草稿

## 分享审计

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/shares` | 查看全站分享 |
| `DELETE` | `/admin/shares/{id}` | 管理员删除任意分享 |

`GET /admin/shares` 支持 `limit`（默认 `50`，最大 `100`）、`after_value` / `after_id` cursor、`sort_by`、`sort_order`，以及可组合的 `target_type=file|folder` 和 `user_id`。过滤在 SQL 层执行，空结果正常返回空页，`total` 与过滤后的结果一致；响应为 `CursorPage`。

返回的 `ShareInfo.target_name` 是可选目标名称，按文件 / 文件夹 ID 批量装配；已删除或缺失的目标返回 `null`，面板显示“已删除 / 不可用”。公开分享的响应类型和访问行为保持不变。面板筛选同步 URL，修改筛选回到第一页。

## 审计日志

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/audit-logs` | 分页查询审计日志 |
| `GET` | `/admin/audit-logs/export` | 按筛选和排序条件流式导出全站审计 CSV |

当前实现支持这些查询参数：

- `user_id`
- `action`
- `entity_type`
- `entity_id`
- `after`
- `before`
- `limit`（默认 `50`，最大 `200`）
- `after_value` / `after_id` cursor（Forge 审计游标，对外是不透明字符串和 id）
- `sort_by`
- `sort_order`

其中 `after` 和 `before` 使用 RFC3339 时间字符串，是时间过滤条件，不是分页位置。响应为 `CursorPage`（`next_cursor` 为 `StringIdCursor`）。

导出接口忽略 `limit` 和分页 cursor，使用 keyset 游标分批流式读取；匹配结果超过 100000 行时返回 `operation.resource_limit_exceeded`。CSV 默认 UTF-8，按 RFC 4180 转义，固定列顺序为：

`id,created_at,actor_user_id,actor_username,action,entity_type,entity_id,entity_name,detail,ip_address,user_agent,member_user_id,member_username,role,previous_role,next_role`

`created_at` 使用 UTC RFC3339。`detail` 是服务端递归移除 password、token、secret、credential、authorization、cookie、恢复码、密钥和 API key 字段后的结构化 JSON；空值保持为空。

返回结果包含分页信息与日志项，日志项里会带时间、用户、动作、实体、名称、IP 等字段。

日志项同时包含 `presentation` 字段，给前端做结构化展示：

- `presentation.summary`：操作摘要，`code` 通常对应 `AuditAction::as_str()`，`params` 携带展示参数
- `presentation.target`：目标对象摘要，优先描述实际展示对象；服务启动/关闭这类系统事件会使用 `server`
- `presentation.detail`：按动作类型补充的结构化详情；旧记录或无法解析的详情会安全降级为空

远端存储目标审计统一使用 `admin_create_remote_storage_target`、`admin_update_remote_storage_target`、`admin_delete_remote_storage_target`、`follower_storage_target_create/update/delete` 和 entity type `remote_storage_target`。升级 migration 同步规范化历史记录与录制白名单；列表筛选和 CSV 使用新值。自定义客户端、旧书签筛选和配置备份中的 ingress 名称必须更新，服务端不再接受旧 entity type 别名。

审计记录范围由运行时配置 `audit_log_recorded_actions` 控制，值是审计 action 字符串数组。空数组表示审计日志开关开启但不写入任何 action；非法值会在配置写入时被拒绝，运行时读取异常时会回退为记录全部 action。

主节点启动和关闭会分别写入 `server_start`、`server_shutdown`，归在 `system` action 分组。当前 follower 的审计和运行日志补全仍是后续工作。

## 锁管理

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/locks` | 查看全部资源锁 |
| `DELETE` | `/admin/locks/{id}` | 强制解锁 |
| `DELETE` | `/admin/locks/expired` | 清理全部过期锁 |

`GET /admin/locks` 支持：

- `limit`（默认 `50`，最大 `100`）
- `after_value` / `after_id`：`(sort_value, id)` cursor
- `sort_by`
- `sort_order`

响应为 `CursorPage`（`next_cursor` 为 `StringIdCursor`）。

`DELETE /admin/locks/expired` 会返回：

```json
{
  "removed": 3
}
```

## 管理员只读内容访问

`admin_workspace_content_access_enabled` 默认关闭。管理员身份本身不建立内容访问上下文；普通全局文件/blob 元数据观测接口保持原有职责。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/admin/content-access/status` | 当前 writer 配置是否允许内容访问 |
| `POST` | `/admin/content-access` | 以 `scope_kind`、`target_id`、`reason` 和可选 `remark` 建立短期访问上下文 |
| `GET` | `/admin/content-access/folders/{id}` | 在当前访问上下文内读取目录详情、占用空间和直接子项计数（含保留的回收站目录） |
| `GET` | `/admin/content-access/files/{id}` | 在当前访问上下文内读取逻辑文件详情 |
| `GET` | `/admin/content-access/files/{id}/thumbnail` | 使用当前 `access_id` 读取缩略图；200 WebP、202 + Retry-After 或 304 |
| `GET` | `/admin/content-access/files/{id}/versions` | 在当前上下文内按 sequence 分页读取版本 |
| `GET` | `/admin/content-access/trash` | 使用当前 `access_id` 读取目标空间完整回收站，沿用回收站分页与到期时间 cursor |
| `GET` | `/admin/content-access/workspace` | 使用 `access_id`、`folder_id`、`deleted` 与现有目录分页/排序参数读取目录及面包屑 |
| `POST` | `/admin/files/{id}/download-init` | 可选 `access_id` 与 `revision_id`；文件详情直接下载，空间内可沿用当前上下文 |
| `GET` | `/admin/content-access/{id}/download` | init 返回的同源流式下载；支持 Range 和 If-None-Match |

访问原因限定为 `user_support`、`data_recovery`、`security_investigation`、`other`。备注最多 500 个字符，不接受控制字符；原因和备注只通过 POST body 传递，不能写入导航 URL、下载 URL 或普通日志。

访问上下文保存在 `admin_content_accesses`，有效期为 10 分钟，绑定实际管理员和登录 session。每次 Drive 请求重新检查 writer 侧开关、账号角色/状态、session 撤销与目标用户/团队状态。personal scope 不包含用户所属团队；目录祖先链、文件和 revision 必须始终属于明确的目标范围。过期上下文由认证会话维护任务回收。

目录列表的文件夹和文件都使用 cursor 分页；访问目录接口使用 `folder_limit`、`folder_after_value` / `folder_after_id` 与 `file_limit`、`file_after_value` / `file_after_id`，回收站使用相同的 `folder_after_expires_at` / `folder_after_id` 与 `file_after_expires_at` / `file_after_id` 参数，响应分别带 `next_folder_cursor` 和 `next_file_cursor`。管理员文件页左侧「回收站」使用同一访问上下文展示目标个人或团队空间的完整回收站，不按当前目录过滤；复用既有顶层删除资源规则，避免已删除目录与其子项重复展开。列表显示原位置与到期时间。管理员回收站只读，不提供恢复、永久删除或清空；保留内容的逻辑文件仍可受控下载，被清除、退役或失去逻辑文件上下文的内容不开放 blob 旁路。原目录 listing 的 `deleted` 参数保留协议行为，但管理 UI 不再使用它实现回收站。

下载 init 从 writer 的一致快照固定 revision、blob、大小、MIME 和 ETag。附件资源句柄沿现有 connector 能力返回 presigned URL 或绑定该 revision 的同源流地址。**init 即内容访问边界**：presigned 交付时，初始化成功表示管理员已获得内容访问；之后关闭开关或撤销 session 不会撤回供应商已签发的 URL，它只受既有签名期限约束。后续 Drive 流请求仍执行当前授权检查。浏览器直接使用原生附件下载，不将整个响应转为 JavaScript Blob。

`admin_workspace_inspect`、`admin_file_download`、`admin_revision_download` 使用必需的同步持久化审计，不受普通审计开关或动作过滤影响。访问上下文/下载授权和对应审计在同一事务内提交；审计失败时不返回新的访问上下文或下载 init 地址。已经成功 init 的流请求继续检查当前授权，不再次依赖审计写入。审计记录实际管理员、目标、文件/revision、可信来源与 init 结果；沿用空间上下文时附带已填原因与备注，直接下载不写空的原因/备注字段；团队访问记录也进入团队审计和导出。`initialized` 表示 init 成功；后续流响应和 Range 分段不再新增下载审计，传输指标和错误日志继续记录结果。init 成功不宣称客户端已完整接收；presigned 的供应商传输结果不由 Drive 证明。

稳定错误码包括 `admin.content_access_disabled`、`admin.content_context_required`、`admin.content_context_invalid`、`admin.content_target_unavailable`、`admin.content_reason_required`、`admin.content_audit_unavailable`。Range 的非法或不可满足请求沿现有 REST 下载契约返回 400；正常范围返回 206，条件请求命中返回 304。

前端入口为 `/admin/users/:userId/files` 和 `/admin/teams/:teamId/files`；`/admin/files?fileId=...&revisionId=...` 用于可刷新/复制的逻辑文件与版本定位。blob 引用链接交接到此入口，orphan blob 只保留维护操作。

管理员 workspace UI 复用 `FileBrowserProvider`、`FileTable`、`FileGrid`、`FileBrowserNavigationBar`、`FolderTreeRow`、`SidebarNavigation` 和 `WorkspaceSidebarLayout`，只提供读取、导航、排序和受控下载回调。只读排序使用上下文的受控排序接口，不改写普通 workspace 的排序状态；列表、网格、悬停和详情中的缩略图通过当前访问上下文读取，复用现有缩略图生成与展示管线；保留的回收站文件同样支持。缩略图读取不增加下载审计，每次请求（包括条件请求）仍检查当前上下文、会话和目标空间。用户详情左侧基础信息下的操作在新标签页打开独立文件页，团队入口也打开新标签页；普通文件页、普通回收站和管理员文件页共用文件导航工具栏，刷新按钮位于地址区域末端；管理员与用户侧共用完整目录行、导航和 sidebar 布局，目录行整块可点且展开按钮独立。两种管理员入口使用用户端 AppLayout 和文件详情/版本组件，侧栏左下角替换为目标身份。详情、版本和下载复用当前访问上下文，不再弹第二次原因确认。文件和文件夹详情始终挂载共享 `FileInfoDialog`，由其控制进出动画及退出内容保留；版本历史是独立弹窗，打开和关闭都保留详情。目录详情通过共享 `build_authorized_folder_info` 投影读取，统计直接子项数量，URL 的 `infoFolderId` 只选择详情，不改变当前浏览目录。

`database-migrate` 将 `admin_content_accesses` 与认证会话一起迁移，原样保留访问 payload、会话绑定和到期时间，不延长授权，也不重新授权。

管理员内容访问审计写入时保存目标名称快照，查询和导出只读取原始证据，不以当前账号名称重建历史。缺少名称时以稳定 ID 展示；不保留未发布旧记录的兼容补名查询。原因与结果在前端翻译，自由备注以普通文本显示。

“退出视图”清除当前页面的访问状态，不撤销服务端的短期上下文；原上下文仍受到期时间、实例开关与会话状态约束，界面同步提示该语义。

### 内容与动画的所有权

文件详情页直接调用 download-init，不再填原因。不提交 access_id 时由服务端按逻辑文件确定范围；显式提交无效上下文时拒绝，不降级成直接下载。空间查看仍要求原因。持久化授权明确区分 workspace 和 download：前者保存 scope、原因和可选备注，后者仅保存 scope、file_id、revision_id；没有未发布旧格式的兼容解析。

Blob 详情 URL 为 /admin/file-blobs?blobId=...，刷新恢复详情。版本及引用卡片整块可点击，上传用户与其他字段左右对齐。侧栏目标身份复用 UserIdentity 和通用头像兜底。

共享 FileInfoDialog 持有面板，切换目标只替换内部数据和加载态。关闭立即取消或失效化请求，内容保持到退出完成再卸载；VersionHistoryDialog 使用 Base UI 的 onOpenChangeComplete，桌面详情等待实际动画 finished。没有与 CSS 时长平行的清理定时器。
