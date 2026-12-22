# WebDAV API 与协议能力

WebDAV 相关内容可以分成三块：账号、挂载入口、协议能力。

当前产品适配层位于 `src/webdav/**`：`mod.rs` 负责 Actix 挂载、运行时开关、审计上下文和方法分派；`auth.rs` 负责 WebDAV 专用 Basic Auth；`handlers/` 适配属性、传输、资源 mutation 和锁；`backend/` 实现路径解析、文件系统、下载/写入、目录分页和锁持久化。路径、header/body parsing、preconditions、能力声明、响应 grammar 和 backend ports 由 AsterForge 的 `aster_forge_webdav` 提供。

## 账号接口

以下路径都相对于 `/api/v1`，且都需要认证。

### 个人空间账号

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/webdav-accounts` | 列出当前用户的 WebDAV 账号 |
| `POST` | `/webdav-accounts` | 创建 WebDAV 账号 |
| `DELETE` | `/webdav-accounts/{id}` | 删除 WebDAV 账号 |
| `POST` | `/webdav-accounts/{id}/toggle` | 启用或停用账号 |
| `POST` | `/webdav-accounts/{id}/access-mode` | 设置账号的只读 / 读写访问模式 |
| `GET` | `/webdav-accounts/settings` | 读取当前挂载前缀和客户端可直接使用的挂载地址 |
| `POST` | `/webdav-accounts/test` | 测试一组 WebDAV 凭据 |

### 团队空间账号

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/teams/{team_id}/webdav-accounts` | 列出团队 WebDAV 账号 |
| `POST` | `/teams/{team_id}/webdav-accounts` | 创建团队 WebDAV 账号 |
| `DELETE` | `/teams/{team_id}/webdav-accounts/{account_id}` | 删除团队 WebDAV 账号 |
| `POST` | `/teams/{team_id}/webdav-accounts/{account_id}/toggle` | 启用或停用团队 WebDAV 账号 |
| `POST` | `/teams/{team_id}/webdav-accounts/{account_id}/access-mode` | 设置团队账号的只读 / 读写访问模式 |

常用点：

- 创建账号时，`password` 为空会自动生成随机密码
- 明文密码只在创建时返回一次
- 个人账号的 `root_folder_id` 为空表示可访问整个用户空间；团队账号的 `root_folder_id` 为空表示可访问整个团队空间
- 创建账号时如果传了 `root_folder_id`，服务端会校验该文件夹确实属于账号所在的个人或团队工作空间
- `/toggle` 没有请求体，每调用一次就在启用 / 停用之间切换
- 创建账号时的 `access_mode` 可选 `read_write`（默认）或 `read_only`；`/access-mode` 请求体 `{"access_mode": "read_only"}` 随时切换
- `read_only` 账户的 `PUT` / `MKCOL` / `DELETE` / `COPY` / `MOVE` / `PROPPATCH` / `LOCK` / `UNLOCK` 一律返回 `403` 且不产生任何副作用；`PROPFIND` / `GET` / `HEAD` / `OPTIONS` 正常；只读策略不会额外禁止 `REPORT`，但 `REPORT` 的响应取决于报告类型与资源能力（已支持的报告执行查询，未知报告返回 `422`，已知但不可用的报告返回 `409`）。有效权限始终是所有者当前产品权限与账户访问模式的交集，模式变更立即生效，不因认证缓存保留旧权限
- `/settings` 会返回两个字段：
  - `prefix`：服务端当前实际启用的挂载前缀
  - `endpoint`：面向客户端的可访问地址；如果配置了 `public_site_url`，这里会是绝对 URL，否则返回相对路径。多来源配置下，服务端会用当前请求 Origin（scheme + host[:port]）精确匹配 `public_site_url` 列表。命中时返回对应来源下的 WebDAV 地址，未命中时回退第一项。
- `/test` 用来先验账号密码，不必真的挂载客户端
- `GET /webdav-accounts` 是分页接口，支持 `limit` 和 `offset`
- `GET /teams/{team_id}/webdav-accounts` 也是分页接口，支持 `limit` 和 `offset`
- 团队成员可以创建团队 WebDAV 账号；普通成员只能列出、删除、切换自己创建的账号，团队 `owner` / `admin` 可以列出和管理该团队的全部 WebDAV 账号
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

- AsterDrive 使用不可变 `file_revision_histories` / `file_revisions` 作为 REST、WebDAV 写入和 WOPI writeback 共用的产品版本事实；每次成功创建/覆盖都追加 revision，restore 也追加新 head，不截断历史。在该 ledger 之上，WebDAV 实现了 RFC 3253（DeltaV）的一个子集：文件和版本资源声明 `version-control`，挂载根、文件夹和不存在的路径不声明。尚未纳入版本控制的文件只开放 `VERSION-CONTROL`，纳入后同时开放 `REPORT`；版本资源只读，开放 `REPORT` 但不开放 `VERSION-CONTROL`。资源未开放的方法返回带资源级 `Allow` 的 `405 Method Not Allowed`。`REPORT` 支持 `version-tree` / `expand-property`，未知报告返回 `422`，已知但当前不可用的报告返回 `409`。各资源的完整行为见 [WebDAV 协议兼容](https://drive.docs.astercosm.com/reference/webdav-compat/)。
- `/webdav/` 挂载根只是一个虚拟入口，不是持久化的文件夹实体。`PROPFIND /webdav/` 可以列目录和读取 live DAV 属性，但 `PROPPATCH /webdav/` 明确返回 `403 Forbidden`；自定义 dead properties 只支持具体文件或文件夹。
- `PROPFIND` 的 `Depth` 缺省按 `infinity` 解析；如果目标是目录，会返回 `403` 和 `DAV:propfind-finite-depth`，不会做无界递归。
- `COPY` 接受 `Depth: 0` 或缺省 / `infinity`，明确拒绝 `Depth: 1`；`COPY Depth: 0` 只复制目录自身和 dead properties，不复制子项。
- `GET` 支持 `Range: bytes=...`，部分内容返回 `206 Partial Content`；`GET` / `HEAD` 支持 `If-None-Match` 命中返回 `304`。
- `PUT`、`DELETE`、`COPY`、`MOVE` 会执行标准 ETag 条件判断和 WebDAV `If` header 锁 token 判断。
- `MKCOL` 要求请求体为空；非空请求体返回 `415 Unsupported Media Type`。
- `Destination` 必须留在当前 WebDAV server 和当前 WebDAV prefix 下。
- `LOCK` 支持 exclusive 和 shared write lock；多个 shared lock 可以并存，exclusive lock 会阻止其他 shared / exclusive lock。
- 对不存在的非目录路径创建 `LOCK` 会创建 0 字节文件并返回 `201 Created`。

## 认证与运行时开关

- Basic Auth：使用 WebDAV 专用账号，可限制到 `root_folder_id`，并可限制为 `read_only` 访问模式
- 当前 WebDAV 挂载入口不接受普通 `Authorization: Bearer <jwt>`；Bearer 会按 unsupported auth scheme 拒绝
- `webdav_enabled = false` 时，WebDAV 请求会直接返回 `503`
- `webdav_block_system_files_enabled = true` 时，WebDAV 写入 / 移动 / 复制会按 `webdav_block_system_file_patterns` 拦截系统文件名，默认包含 `.DS_Store`、`._*`、`Thumbs.db`、`desktop.ini`、`$RECYCLE.BIN` 等常见客户端垃圾文件；REST 文件夹列表不会应用这层过滤

如果部署在反向代理后面，还要确认代理层允许 WebDAV 方法和相关请求头，见 [反向代理部署](https://drive.docs.astercosm.com/deploy/reverse-proxy/)。

## 合规与客户端兼容性测试

协议修改的本地检查、Litmus 固定基线、known-difference 管理、真实客户端矩阵和 CI 产物说明见 [WebDAV 合规与兼容性检查](../testing/webdav-compliance-testing.md)。
