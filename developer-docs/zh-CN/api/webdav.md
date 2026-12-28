# WebDAV API 与协议能力

WebDAV 相关内容可以分成三块：账号、挂载入口、协议能力。

当前产品适配层位于 `src/webdav/**`：`mod.rs` 负责 Actix 挂载、运行时开关、审计上下文和方法分派；`auth.rs` 负责 WebDAV 专用 Basic Auth；`handlers/` 适配属性、传输和资源 mutation；`backend/` 实现路径解析、文件系统、下载/写入、目录分页和锁持久化。路径、header/body parsing、preconditions、能力声明、响应 grammar 和 backend ports 由 AsterForge 的 `aster_forge_webdav` 提供；`LOCK`/`UNLOCK`、`PUT`、`MKCOL`、配额判断和递归 `COPY`/`MOVE`/`DELETE` 的执行由 Forge 的方法 runner 负责，Drive 只实现存储端口。

## 账号接口

以下路径都相对于 `/api/v1`，且都需要认证。

### 个人空间账号

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/webdav-accounts` | 列出当前用户的 WebDAV 账号 |
| `POST` | `/webdav-accounts` | 创建 WebDAV 账号 |
| `PATCH` | `/webdav-accounts/{id}` | 更新账号的访问范围（`root_folder_id`）、访问模式（`access_mode`）和/或启用状态（`is_active`） |
| `DELETE` | `/webdav-accounts/{id}` | 删除 WebDAV 账号 |
| `GET` | `/webdav-accounts/settings` | 读取当前挂载前缀和客户端可直接使用的挂载地址 |
| `POST` | `/webdav-accounts/test` | 测试一组 WebDAV 凭据 |

### 团队空间账号

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/teams/{team_id}/webdav-accounts` | 列出团队 WebDAV 账号 |
| `POST` | `/teams/{team_id}/webdav-accounts` | 创建团队 WebDAV 账号 |
| `PATCH` | `/teams/{team_id}/webdav-accounts/{account_id}` | 更新团队 WebDAV 账号的访问范围、访问模式和/或启用状态 |
| `DELETE` | `/teams/{team_id}/webdav-accounts/{account_id}` | 删除团队 WebDAV 账号 |

常用点：

- 创建账号时，`password` 为空会自动生成随机密码
- 明文密码只在创建时返回一次
- 个人账号的 `root_folder_id` 为空表示可访问整个用户空间；团队账号的 `root_folder_id` 为空表示可访问整个团队空间
- 创建或通过 `PATCH` 更新账号时如果传了 `root_folder_id`，服务端会校验该文件夹未进入回收站且确实属于账号所在的个人或团队工作空间（跨空间目录会被拒绝）
- `PATCH` 只更新传入的字段，且至少需要提供 `root_folder_id`、`access_mode`、`is_active` 之一。省略 `root_folder_id` 保留现有范围，传 `null` 放开到整个工作空间，传文件夹 ID 限制到该目录。省略 `access_mode` 保留当前访问模式；省略 `is_active` 保留当前启用状态（传 `false` 立即停用账号）。响应包含只读的 `username`，不返回密码或密码哈希。用户名和密码均不能通过此接口修改。
- 原目录被彻底删除后，账号仍保留 `root_folder_id`，列表中的 `root_folder_path` 为 `null`。此时不会自动放开访问范围，仍可通过 `PATCH` 指定新目录或明确清空限制。
- 访问范围（`root_folder_id`）、访问模式或启用状态变更在 WebDAV 协议入口即时生效：密码验证缓存保留不清空，但缓存凭据路径在每次请求重载账号行并重新执行 workspace 授权；变更会记录 `webdav_account_update` / `team_webdav_account_update` 审计事件（含变更前后的目录 ID、解析路径、访问模式与启用状态）
- 创建账号时的 `access_mode` 可选 `read_write`（默认）或 `read_only`；随时可用 `PATCH` 传 `{"access_mode": "read_only"}` 切换
- `read_only` 账户的 `PUT` / `MKCOL` / `DELETE` / `COPY` / `MOVE` / `PROPPATCH` / `LOCK` / `UNLOCK` 一律返回 `403` 且不产生任何副作用；`PROPFIND` / `GET` / `HEAD` / `OPTIONS` 正常；只读策略不会额外禁止 `REPORT`，但 `REPORT` 的响应取决于报告类型与资源能力（已支持的报告执行查询，未知报告返回 `422`，已知但不可用的报告返回 `409`）。有效权限始终是所有者当前产品权限与账户访问模式的交集，模式变更立即生效，不因认证缓存保留旧权限
- `/settings` 会返回两个字段：
  - `prefix`：服务端当前实际启用的挂载前缀
  - `endpoint`：面向客户端的可访问地址；如果配置了 `public_site_url`，这里会是绝对 URL，否则返回相对路径。多来源配置下，服务端会用当前请求 Origin（scheme + host[:port]）精确匹配 `public_site_url` 列表。命中时返回对应来源下的 WebDAV 地址，未命中时回退第一项。
- `/test` 用来先验账号密码，不必真的挂载客户端
- `GET /webdav-accounts` 是 cursor 分页接口：支持 `limit`（默认 `50`，最大 `100`）和 `after_id`，响应为 `items` / `total` / `limit` / `next_cursor`（cursor 为 `{ "id": <id> }` 或 `null`）
- `GET /teams/{team_id}/webdav-accounts` 使用同样的 `limit` 与 `after_id` cursor 分页
- 团队成员可以创建团队 WebDAV 账号；普通成员只能列出、编辑、删除自己创建的账号，团队 `owner` / `admin` 可以列出和管理该团队的全部 WebDAV 账号
- 团队 WebDAV 账号必须通过 `/teams/{team_id}/webdav-accounts/*` 管理；个人 `/webdav-accounts/{id}` 接口遇到团队账号会返回无权操作

创建请求示例：

```json
{
  "username": "dav-demo",
  "password": null,
  "root_folder_id": 12,
  "access_mode": "read_write"
}
```

更新请求示例（`PATCH /webdav-accounts/{id}` 或 `PATCH /teams/{team_id}/webdav-accounts/{account_id}`，`root_folder_id` 传 `null` 表示整个工作空间，省略任意字段则保持不变，传 `is_active: false` 停用账号）：

```json
{
  "root_folder_id": null,
  "access_mode": "read_only",
  "is_active": true
}
```

只读账号适合备份拉取、挂载浏览、监控同步这类只消费内容的客户端；挂载型客户端（如 Finder / Windows WebClient）尝试 `LOCK` 失败时会降级为无锁只读访问，这是预期行为。

## 挂载地址

默认 WebDAV 路径是：

```text
/webdav
```

完整地址例如：

```text
http://localhost:3000/webdav
```

如果修改了 `[webdav].prefix`，挂载地址也会一起变化。

## 协议能力

当前已覆盖常见 WebDAV 方法：

- `PROPFIND`
- `PROPPATCH`
- `MKCOL`
- `PUT`
- `GET`
- `HEAD`
- `DELETE`
- `COPY`
- `MOVE`
- `LOCK`
- `UNLOCK`
- `OPTIONS`

限制也很直接：

- AsterDrive 使用不可变 `file_revision_histories` / `file_revisions` 作为 REST、WebDAV 写入和 WOPI writeback 共用的产品版本事实；每次成功创建/覆盖都追加 revision，restore 也追加新 head，不截断历史。文件资源声明 RFC 3253 core versioning 的 `version-control` 扩展（未激活为 `versionable`，`VERSION-CONTROL` 激活后为 `checked-in`，自动版本策略 `checkout-checkin`），版本资源位于 `<prefix>/.asterdrive-deltav/versions/<uuid>` 且只读不可变；`REPORT` 支持 `version-tree` 和 `expand-property`，未知报告返回 `422`，已知但当前不可用的报告返回 `409`。挂载根和文件夹不声明 `version-control`；不支持 checkout/checkin、workspace、baseline 和可变 working resource。能力声明以 `src/webdav/capability.rs` 为准，产品说明见用户文档 [WebDAV 协议兼容](https://drive.docs.astercosm.com/reference/webdav-compat/)。
- `/webdav/` 挂载根只是一个虚拟入口，不是持久化的文件夹实体。`PROPFIND /webdav/` 可以列目录和读取 live DAV 属性，但 `PROPPATCH /webdav/` 明确返回 `403 Forbidden`；自定义 dead properties 只支持具体文件或文件夹。
- `PROPFIND` 的 `Depth` 缺省按 `infinity` 解析；如果目标是目录，会返回 `403` 和 `DAV:propfind-finite-depth`，不会做无界递归。
- `COPY` 接受 `Depth: 0` 或缺省 / `infinity`，明确拒绝 `Depth: 1`；`COPY Depth: 0` 只复制目录自身和 dead properties，不复制子项。
- `GET` 支持 `Range: bytes=...`，部分内容返回 `206 Partial Content`；`GET` / `HEAD` 支持 `If-None-Match` 命中返回 `304`。
- `PUT`、`DELETE`、`COPY`、`MOVE` 会执行标准 ETag 条件判断和 WebDAV `If` header 锁 token 判断。
- `MKCOL` 要求请求体为空；非空请求体返回 `415 Unsupported Media Type`。
- `Destination` 必须留在当前 WebDAV server 和当前 WebDAV prefix 下。
- `LOCK` 支持 exclusive 和 shared write lock；多个 shared lock 可以并存，exclusive lock 会阻止其他 shared / exclusive lock。
- 对不存在的非目录路径创建 `LOCK` 会创建 0 字节文件并返回 `201 Created`。
- 超出存储配额返回 `507 Insufficient Storage`，响应体带 RFC 4331 的 `DAV:quota-not-exceeded` 前置条件；服务端资源上限（遍历预算、锁元数据预算等）也是 `507`，但不带该前置条件。
- 对受保护的 live property 或 `DAV:` 命名空间属性执行 `PROPPATCH` 时，整批原子失败：受保护项返回 `403` 并带 `DAV:cannot-modify-protected-property`，同批其他属性返回 `424 Failed Dependency`。

## 认证与运行时开关

- Basic Auth：使用 WebDAV 专用账号，可限制到 `root_folder_id`，并可限制为 `read_only` 访问模式
- 当前 WebDAV 挂载入口不接受普通 `Authorization: Bearer <jwt>`；Bearer 会按 unsupported auth scheme 拒绝
- `webdav_enabled = false` 时，WebDAV 请求会直接返回 `503`
- `webdav_block_system_files_enabled = true` 时，WebDAV 写入 / 移动 / 复制会按 `webdav_block_system_file_patterns` 拦截系统文件名，默认包含 `.DS_Store`、`._*`、`Thumbs.db`、`desktop.ini`、`$RECYCLE.BIN` 等常见客户端垃圾文件；REST 文件夹列表不会应用这层过滤

如果部署在反向代理后面，还要确认代理层允许 WebDAV 方法和相关请求头，见 [反向代理部署](https://drive.docs.astercosm.com/deploy/reverse-proxy/)。

## 合规与客户端兼容性测试

协议修改的本地检查、Litmus 固定基线、known-difference 管理、真实客户端矩阵和 CI 产物说明见 [WebDAV 合规与兼容性检查](../testing/webdav-compliance-testing.md)。
