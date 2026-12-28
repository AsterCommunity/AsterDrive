# AsterDrive 架构概览

本文描述的是当前仓库已经落地的实现，不是早期设计草图。

如果你刚接手这个仓库，建议先看这页，再看 [`module-designs.md`](./module-designs.md)。

## 给新开发者的 60 秒版本

- AsterDrive 现在不是“只有一个运行模式的单体服务”，而是同一套代码支持两种节点模式：
  - `primary`：对外提供主 REST API、公开分享、WebDAV、前端页面，并负责运行时配置和后台任务
  - `follower`：只暴露健康检查和内部对象存储协议，给远端主节点当受管存储节点
- 元数据主要在数据库里，文件内容主要在存储驱动里；两者通过 `files`、`file_blobs`、`file_revision_histories`、`file_revisions`、`upload_sessions` 等表关联。`files` 是 current revision 的物化投影，不是另一份版本事实
- 个人空间和团队空间共用同一条文件主链路，只是在 route / service 层通过 `WorkspaceStorageScope` 切换作用域
- 后端主线仍然是：
  `src/api/routes/*` -> `src/services/*` -> `src/db/repository/*` / `src/storage/*`
- workspace crate 已拆出明确基础边界：`aster_drive_model` 负责领域类型和 Entity，`aster_drive_migration` 负责表结构演进，`aster_drive_storage` 负责存储 trait、descriptor、对象 key 与结构化错误；根包保留产品业务和具体运行时实现
- WebDAV 不是普通 REST 路由的一个分支，而是独立挂载在 `src/webdav/`
- 运行二进制默认启动 HTTP 服务；启用默认 `operations-cli` feature 时，同一入口还提供 `doctor`、`config`、`database-migrate`、`node enroll` 等运维子命令
- 前端代码在 `frontend-panel/`，生产产物由 primary 节点直接服务
- 配置分两层：
  - 静态配置：`data/config.toml` + `ASTER__...` 环境变量
  - 运行时配置：数据库 `aster_forge_system_config`，产品定义单一数据源是 `src/config/definitions.rs`；共享类型、registry、DB store 和进程内 snapshot 由 `aster_forge_config` / `aster_forge_db` 提供

## 先看哪里

| 你想回答的问题 | 先看哪里 | 为什么 |
| --- | --- | --- |
| 服务怎么启动、怎么区分 primary / follower | `src/main.rs`、`src/config/node_mode.rs`、`src/runtime/startup/` | 这里决定启动模式、运行时状态和节点职责 |
| 运维 CLI 怎么执行 | `src/cli/app.rs`、`src/cli/dispatch.rs`、`src/cli/commands/**` | `operations-cli` feature 下的子命令在进入 HTTP 启动前分派 |
| 主节点挂了哪些路由 | `src/api/primary.rs`、`src/api/routes/` | 这里决定 `/api/v1`、`/health`、`/d`、`/pv`、WebDAV 和前端兜底的注册顺序 |
| 从节点到底暴露什么 | `src/api/follower.rs`、`src/api/routes/internal_storage.rs` | follower 只负责内部存储协议和健康检查 |
| 远端节点 binding 与反向隧道怎么走 | `src/api/routes/remote_node_control.rs`、`src/services/remote/binding_control.rs`、`src/api/routes/remote_tunnel.rs`、`src/storage/remote_protocol/tunnel/` | follower 通过独立控制面拉取 binding desired state，只在有效 transport 为 reverse tunnel 时启动数据面 worker |
| 一个 REST 接口怎么实现 | 对应 `src/api/routes/**` 文件 | route 层做参数解析、鉴权包装和响应适配 |
| 文件 / 团队 / 分享 / 上传的业务规则在哪 | `src/services/**` | 业务语义集中在 service 层，不应散落在 route 里 |
| 数据怎么查怎么写 | `src/db/repository/**` | repo 层封装数据库访问和跨库兼容细节 |
| 文件内容怎么落盘 / 上对象存储 / 走 OneDrive 或远端节点 | `crates/aster_drive_storage/**`、`src/storage/**` | 前者定义 trait、descriptor 和结构化错误，后者实现 connector、具体驱动、registry、策略快照和远端协议运行时 |
| WebDAV 为什么和 REST 不一样 | `src/webdav/**` | 这是单独的协议接入层 |
| 团队空间为什么复用个人空间语义 | `src/services/workspace/scope/`、`src/services/workspace/storage/`、`src/services/workspace/models.rs`、`src/services/workspace/storage_core/`、`src/services/files/folder/`、`src/services/files/file/` | scope 切换、上传编排和统一存储核心链路都在这里 |
| 表结构怎么演进 | `crates/aster_drive_migration/`、`crates/aster_drive_model/src/entities/**` | migration 和 entity 必须一起看 |

追一个具体功能时，最省时间的路径通常是：

1. 先从对应 `src/api/routes/**` 找入口
2. 再跳到 `src/services/**`
3. 最后看 `src/db/repository/**`、`crates/aster_drive_storage/**`、`src/storage/**` 或 `src/webdav/**`

## 运行模式与系统边界

### Primary 节点

primary 会注册这些入口：

- REST API：`/api/v1/*`
- 远端节点 binding 控制面：`/api/v1/internal/remote-node-control/*`
- 远端节点反向隧道内部接口：`/api/v1/internal/remote-tunnel/*`
- 健康检查：`/health*`
- 公开分享与直链：
  - `/api/v1/s/{token}*`
  - `/d/{token}/{filename}`
  - `/pv/{token}/{filename}`
- WebDAV：默认 `/webdav`
- 前端页面与静态资源：由 `src/api/routes/frontend.rs` 兜底
- 开发态 OpenAPI：
  - `/swagger-ui`
  - `/api-docs/openapi.json`

### Follower 节点

follower 不提供普通用户 API、WebDAV 或前端页面，只注册：

- 健康检查：`/health*`
- 内部对象存储协议：`/api/v1/internal/storage/*`

这条内部协议当前用于主节点和受管远端节点之间的对象写入、对象拼接、对象列举、绑定同步与远端存储目标控制面。当前协议版本为 `v7`、兼容下限为 `v7`，primary 与 follower 声明的支持区间必须有交集。`0.4.0` 起控制面只保留 `/targets` 路径，旧 `/ingress-profiles` 兼容路由已经移除。

follower 对所有 master binding 周期性请求 primary 的 `/api/v1/internal/remote-node-control/*`，独立收敛 primary 解析后的有效 transport。只有 binding 已启用且 primary 下发的 `resolved_transport` 为 `reverse_tunnel` 时，follower 才启动 tunnel worker 主动连接 `/api/v1/internal/remote-tunnel/*`；direct 和 disabled binding 不启动 tunnel 数据面 worker，但仍保持控制面同步。

## 一个请求如何流转

### Primary 上的普通 REST 请求

1. `src/main.rs` 进入 `run_primary_http_server()`
2. `src/api/primary.rs` 注册 `/api/v1` 下的各模块路由
3. 请求按外到内顺序经过全局中间件：安全响应头 → Request ID → HTTP metrics → 运行时 CORS → 压缩。CORS 策略短路也经过前三层；路由级限流的响应继续经过 CORS。
4. 命中对应 `src/api/routes/**` handler
5. 受保护接口再经过路由级 JWT 鉴权和限流
6. `src/services/**` 执行业务规则
7. `src/db/repository/**` 负责数据库读写；涉及二进制内容时进入 `src/storage/**`
8. route 层返回统一 JSON，或者直接返回文件流 / SSE / WebDAV / Prometheus 文本响应

运行时 CORS 使用 Forge 的显式 `rejection_response`，将来源、preflight 方法和请求头拒绝映射到 Drive 的 HTTP 403 / `forbidden` envelope，不依赖响应状态或 body 大小推断。非法请求仍交给 validation，响应头构造失败仍交给 internal error；拒绝响应不包含 CORS 放行头，并合并必要的 `Vary`。允许、同源、无 Origin、静态豁免和 inactive 请求透传，handler 自身的空 403 保持原样。浏览器扩展来源、凭据策略与热更新继续由运行时配置决定；Follower 的内部存储 CORS 使用独立契约。

HTTP 路由使用 Forge 基于 governor 的 Actix 限流中间件。Drive 负责选择配置中的配额层级及返回 `rate_limited` JSON；HTTP 429 的 `Retry-After` 和 `X-RateLimit-After` 报告同一等待时间。认证限流计数由同进程的 HTTP worker 共享，不跨进程。

例外要记住：

- `/d/...`、`/pv/...`、文件下载、缩略图、分享下载不走统一 JSON 包装
- `GET /api/v1/auth/events/storage` 是 SSE
- `GET /health/metrics` 是 Prometheus text exposition
- 前端兜底路由最后注册，所以 API / WebDAV 必须先于它注册

### Follower 上的内部存储请求

1. `src/api/follower.rs` 只注册 `/api/v1/internal/storage/*`
2. `src/api/routes/internal_storage.rs` 校验内部签名或预签名访问
3. `remote::master_binding` 解析主节点绑定关系，`remote::storage_target` 解析 follower 侧远端存储目标
4. 通过 `driver_registry` 取得实际存储驱动
5. 请求落到本地 / 对象存储 / 远端驱动能力接口

如果你在查远端节点写入问题，不要先去普通 `files` / `upload` 路由里找。

远端节点有两种传输方式：

- `direct`：primary 直接向 follower 的 `/api/v1/internal/storage/*` 发 HTTP 请求。
- `reverse_tunnel`：primary 把内部存储请求登记到 tunnel registry；follower 通过 `/api/v1/internal/remote-tunnel/poll` / `/complete` 或 `/connect` WebSocket 主动取走请求并回传结果。

`auto` 会根据远端节点是否有非空 `base_url` 选择 direct 或 reverse tunnel。

### WebDAV 请求

WebDAV 不走 `src/api/routes/**`，而是：

1. 由 `crate::webdav::configure()` 在 primary 上挂到配置的 prefix
2. 检查运行时开关 `webdav_enabled`
3. 做 WebDAV 专用 Basic Auth 认证
4. 为请求构造带用户上下文的 `AsterDavFs`
5. 使用数据库锁系统和版本能力
6. 进入 WebDAV handler

## 分层结构

```text
┌─────────────────────────────────────────────┐
│ 接入层                                      │
│  - React 前端 / 公开分享页                   │
│  - REST API (primary)                       │
│  - Internal Storage API (follower)          │
│  - WebDAV                                   │
├─────────────────────────────────────────────┤
│ 应用层                                      │
│  - 路由、DTO、统一响应、错误码               │
│  - JWT / Admin / Rate Limit / CORS 等中间件 │
├─────────────────────────────────────────────┤
│ 业务层                                      │
│  - auth / profile / team / file / folder    │
│  - upload / batch / share / trash / task    │
│  - policy / config / audit / webdav / wopi  │
│  - workspace scope / storage core           │
├─────────────────────────────────────────────┤
│ 基础设施层                                  │
│  - SeaORM + migration                       │
│  - StorageConnector descriptor / action     │
│  - StorageDriver(Local/S3/SFTP/Azure)       │
│  - StorageDriver(Tencent COS/OneDrive)      │
│  - StorageDriver(Remote)                    │
│  - CacheBackend(Memory / Redis)             │
├─────────────────────────────────────────────┤
│ 数据层                                      │
│  - users / teams / team_members             │
│  - folders / files / file_blobs / versions  │
│  - shares / upload_sessions / aster_forge_tasks │
│  - webdav_accounts / aster_forge_system_config / locks │
└─────────────────────────────────────────────┘
```

仓库里的实用判断标准仍然是：

- route 层处理 HTTP / 协议适配
- service 层处理业务语义
- repo 层处理数据库读写
- storage 层处理对象内容

## 关键模块

| 模块 | 当前职责 |
| --- | --- |
| `src/main.rs` | 进程和 CLI 入口，完成通用 bootstrap、选择节点模式并把 prepared state 交给 runtime assembly |
| `src/runtime/assembly.rs` | 组装 primary / follower 的完整 Forge component graph；直接使用 Forge factory，不为单个 component 增加改名转发层 |
| `src/runtime/components.rs` | 构造 Drive 自有资源适配所需的 primary / follower HTTP 和 mail outbox component |
| `src/runtime/startup/common.rs` | 连接数据库、跑 migration、准备默认策略和运行时配置、加载 policy snapshot / driver registry / cache |
| `src/runtime/startup/primary.rs` | 构造 primary 运行时：`RuntimeConfig`、邮件发送器、SSE 广播和远端协议运行时 |
| `src/runtime/startup/follower.rs` | 构造 follower 运行时：只保留 follower 需要的共享状态 |
| `src/runtime/tasks.rs` | 声明 Drive 的 primary/follower worker 与周期任务执行体；生命周期、lease、scheduled claim 和关闭由 Forge 管理 |
| `crates/aster_drive_metrics/` | Drive 产品指标 trait、`NoopMetrics` 和 `aster_forge_metrics` 适配；根包不提供旧 metrics 路径兼容导出 |
| `src/api/primary.rs` | primary 路由注册 |
| `src/api/follower.rs` | follower 路由注册 |
| `src/api/routes/auth/mod.rs` | 认证、会话、偏好、头像、SSE |
| `src/api/routes/files/` | 文件读写、上传、缩略图、版本、WOPI 启动 |
| `src/api/routes/folders.rs` | 文件夹接口和团队空间聚合入口；团队 `files` 路由挂在这里 |
| `src/api/routes/tags.rs` | 个人和团队工作空间标签库、实体标签绑定与批量标签操作 |
| `src/api/routes/admin/` | 管理后台接口，包括策略、远端节点、用户、团队、分享审计、后台任务、存储迁移、文件 / Blob 可观测、配置、锁、审计 |
| `src/api/routes/share_public.rs` | 公开分享页 API、`/d` 直链、`/pv` 预览直链 |
| `src/api/routes/internal_storage.rs` | follower 内部对象存储协议 |
| `src/api/routes/remote_tunnel.rs` | primary 侧远端节点 reverse tunnel 内部入口 |
| `src/services/` | 业务规则集中层 |
| AsterForge `aster_forge_http` | 产品无关、严格限制大小的 reqwest 响应体读取；Drive 调用方负责产品错误码和上下文映射 |
| `crates/aster_drive_storage/` | 存储 trait、能力扩展、connector descriptor、对象 key 与结构化错误；根包不提供旧路径兼容导出 |
| `src/storage/connectors/` | 存储 connector：descriptor、字段、action、连接测试、上传工作流和凭据需求 |
| `src/storage/drivers/` | 本地、S3-compatible、SFTP、Azure Blob、Tencent COS、OneDrive 和远端驱动 |
| `src/storage/remote_protocol/tunnel/` | reverse tunnel 传输运行时、鉴权、注册表和流式响应 |
| `src/webdav/` | WebDAV 产品适配、认证、锁持久化与文件系统接入 |
| `frontend-panel/` | React 19 + Vite 前端，构建产物由后端服务 |

## 启动流程

### 通用启动步骤

`src/main.rs` 当前的大致顺序是：

1. 安装 panic hook
2. 由 `src/cli/app.rs` 解析根命令、`src/cli/dispatch.rs` 分派命令和实例路径；`serve all/api/worker` 始终可用，`operations-cli` 只控制运维子命令，执行后直接退出
3. 初始化静态配置（只读取 `config.toml` 和 `ASTER__*` 环境变量，不加载 `.env`）
4. 初始化日志
5. 清理 runtime 临时目录
6. 根据 `config.server.start_mode` 选择 `primary` 或 `follower`
7. 把 prepared primary / follower state 交给 `src/runtime/assembly.rs`，由它使用 `aster_forge_runtime::AsterRuntime` 组装 HTTP、后台任务、mail outbox、audit 和 database component；启动审计作为 required startup phase 执行

优雅关闭不再由 `main.rs` 手写调用顺序。`src/runtime/assembly.rs` 使用 Forge component graph 声明依赖；组件名是 `background_tasks`、`task_consumers`、`task_scheduler`、`mail_outbox`、`account_flows`、`audit` 和 `database`。

任务消费角色（`all` / `worker`）的依赖关系是：

```text
background_tasks
task_consumers
task_scheduler
mail_outbox    -> depends_on background_tasks, task_consumers, task_scheduler
account_flows
audit          -> depends_on mail_outbox
database       -> depends_on background_tasks, task_consumers, task_scheduler,
                  mail_outbox, account_flows, audit
```

只提供 API 的角色不挂载 `task_consumers`、`task_scheduler` 和 `mail_outbox`；follower 同样不挂载它们，且 `audit` 没有 after 依赖。`audit` 组件由 `aster_forge_audit::AuditComponent::new(...)` 构造：primary 任务消费角色传入 `&[MAIL_OUTBOX_COMPONENT]`，只提供 API 的角色和 follower 传入 `&[]`。`database` 由 `database::DatabaseRuntimeComponent::new(db_handles, dependencies)` 构造，依赖集合随角色取 `DB_DEPS_CONSUMING`、`DB_DEPS_API` 或 `DB_DEPS_FOLLOWER`。

共用 startup 构造 `Arc<AuditWriter>`，state 显式持有；构造不启动后台任务，owned bundle 在产品启动审计前启动 writer，并在 producer / mail drain 和产品关闭审计之后限时 drain、取消并 join worker。关闭时先停止后台任务和任务 consumer/scheduler，再 drain `mail_outbox` 和 `account_flows`，`audit` 记录 `server_shutdown` 并 flush 审计缓冲，最后关闭全部 reader / writer DB pool。注册顺序不决定关闭顺序，component graph 会在服务启动前完成校验，writer 的 stop phase 不设置外层 timeout。

Drive 的 action 过滤、惰性 detail 构造与 best-effort 策略留在审计 service；拒绝记录和 direct 失败显式记录安全元数据，不隐式 fallback 或自动重试。mandatory 审计继续使用 Forge DB helper，和产品更新保持同一事务。查询、导出和 retention 清理必须等待当前 state 的限时 flush；失败和超时返回产品错误，审计查询使用 writer DB，避免 flush 后从可能落后的 reader 读到旧数据。

runtime 的 shutdown、startup cleanup、before-shutdown 和 service panic 错误均传播到进程退出结果。清理结束后仍有未确认记录时，Drive 在 `data/audit-recovery/audit-<UUID>.json` 保存独立恢复文件并返回失败；Unix 文件权限为 `0600`，新建恢复目录为 `0700`。文件保留原请求、batch/direct 数量和失败分类，不包含原始 driver 错误。文件写入失败也必须报错。恢复记录可能已在数据库提交，必须先人工核对，不能直接重放；恢复目录不属于临时目录清理范围。

邮件 outbox 的共享边界也已收敛到 Forge：

- `MailTemplateCode`、`StoredMailPayload`、`MailOutboxStatus`、dispatch stats 和 retry policy 使用 `aster_forge_mail`。
- `aster_forge_mail_outbox` SeaORM entity、enqueue、claim/retry/sent/failed 状态机和 active count 由 `aster_forge_mail::MailOutboxStore` 拥有。
- shutdown drain component 使用 `aster_forge_mail::MAIL_OUTBOX_COMPONENT` / `MailOutboxConsumer`，通过 `state.mail_outbox().component(...)` 构造并声明 `MAIL_OUTBOX_AFTER`。
- SMTP sender、message/recipient model、rendered mail 和配置 normalizer 使用 `aster_forge_mail`；Drive 只保留动态 runtime settings provider、产品模板 payload/渲染、测试邮件文案和发送审计 hook。
- 历史 baseline 不回改；`m20260712_000004_align_forge_mail_outbox_contract` 已把 `template_code` 和 Forge schema contract 对齐，`m20261226_000004_import_mail_outbox` 将历史 outbox 行导入 `aster_forge_mail_outbox`。

运行时配置的共享边界同样以 Forge 为准：

- `ConfigValueType`、`ConfigSource`、`ConfigVisibility`、`ConfigValue` 使用 `aster_forge_config`。
- `aster_forge_system_config` 的 SeaORM entity、通用 CRUD/default seed 由 `aster_forge_config::system::SystemConfigStore` 拥有。
- `RuntimeConfig` 的进程内快照使用 `aster_forge_config::system::SyncRuntimeConfig`。
- 跨实例 reload 通知使用 `aster_forge_config::system::ConfigSyncRuntime`。静态 `[config_sync]` 只描述 notification backend 和 endpoint；reload channel 由产品命名空间 `com.astercosm.drive` 与 endpoint 中的 Redis 数据库号派生（`com:astercosm:drive:config_reload:db<N>`），Storage SSE topic 也从同一命名空间派生（`com.astercosm.drive.storage_events`，channel `com:astercosm:drive:storage_events:db<N>`），配置里的 `topic` 键已移除。当前 `redis-pubsub` 只传递 reload hint，配置值仍以数据库为权威存储。
- primary 和 follower 都在 Forge `background_tasks` component 内运行订阅 worker，并复用 `AsterRuntime` 的 root shutdown token。收到其他 runtime 的通知后，从 writer DB 连接重新加载完整快照，避免可能落后的 reader 造成通知后仍读取旧值。
- 管理 API 在事务提交、本进程快照与派生缓存更新后发布 `Api` 通知；`aster_drive config set/delete/import` 在数据库提交后发布 `Cli` 通知。通知携带 changed keys，用于观测和派生缓存失效，但接收方仍全量加载权威快照。
- 默认 backend 为 `disabled`，单实例部署不需要 Redis。启用多实例同步时使用 `backend = "redis"` 和共享 Redis endpoint；同一组实例必须指向同一个 Redis 数据库号，不同部署共用 Redis 时用数据库号隔离。
- `ConfigDefinition` 上直接注册 normalizer 和 dependency validator，API/CLI 写入统一走 `CONFIG_REGISTRY`；不再维护 key 分发表或配置校验 facade。
- Drive 保留具体 key、默认值、领域 normalizer、媒体处理环境引导、preview registry 修复、权限、audit 和 API 响应结构。
- 已发布的历史 migration 不回改；新的 Drive migration 使用 Forge table/index builder 对齐共享 schema contract。

通用工具与加密实现也直接使用 Forge，不在 Drive 保留 re-export 或改名转发层：

- UUID/token、checked numeric conversion、loopback 判断、临时文件清理、RAII guard、runtime/upload/task path builder 使用 `aster_forge_utils`。
- 密码 Argon2 hash/verify、SHA-256 和 hex 编码使用 `aster_forge_crypto`；Drive 只负责把 `CryptoError` 映射为产品内部错误。
- Drive 的静态路径默认值保留在 `src/config/paths.rs`；相对路径和 SQLite URL 的通用解析由 Forge 完成，Drive adapter 只负责映射成 config error。
- HTTP date、`If-Match` 强比较和 `If-None-Match` 弱比较使用 `aster_forge_utils::http_validators`，WebDAV / 文件路由继续负责协议状态码。
- 资源 owner 检查属于 Drive 权限语义，集中在 crate-private `src/ownership.rs`，供 repo 和 service 直接使用，不复制判断，也不制造 repo 到 service 的反向依赖。`AsterDrive/<version>` outbound user-agent 是产品静态配置，保留在 `src/config/mod.rs`。
- 原 `src/utils/` 已删除。新增共享 helper 时先判断应进入具体 Forge crate、产品领域模块还是协议层，不再恢复通用杂物目录。

多实例部署的静态配置示例：

```toml
[config_sync]
backend = "redis"
endpoint = "redis://127.0.0.1:6379/"
```

所有实例必须连接同一份权威数据库，并指向同一个 Redis 和数据库号。Redis 不保存配置值，也不补偿丢失的历史通知；实例启动时总会从数据库加载完整 snapshot，运行期间通知只负责提示其他 runtime 再次全量 reload。配置同步相关回归至少运行：

```bash
cargo nextest run --profile ci --test-threads=1 --lib services::ops::config::
cargo nextest run --profile ci --test-threads=1 --lib cli::commands::config::execute::tests
cargo check --features operations-cli -j 1
cargo check --tests -j 1
```

Prometheus 指标不在 `main.rs` 直接初始化，而是在 `prepare_common()` 中通过 `aster_drive_metrics` 创建产品 `MetricsRecorder`：

- 先创建 config-sync runtime_id，再注入实例级 Forge MetricsProvider；静态配置分别显式开启已编译的 Prometheus/OTLP metrics reader，默认 Noop
- `metrics` 只提供 pull 能力，`otlp-metrics` 只提供 push 能力；单份 typed schema 记录一次，两个 reader 独立导出；未启用时不采样、不推送、不注册端点
- 业务层、存储驱动 wrapper 和后台任务直接依赖 `aster_drive_metrics::MetricsRecorder`；需要接入 Forge middleware / DB runtime 时通过 `forge_recorder()` 暴露 `aster_forge_metrics::MetricsRecorder`

### `prepare_common()`

`src/runtime/startup/common.rs` 会做所有节点共享的准备：

1. 构造 config sync runtime，生成进程内稳定的 runtime_id；随后创建 `MetricsRecorder`，让数据库连接和后续运行时状态共享同一个 recorder
2. 连接 writer 数据库
3. 执行全部 migration
4. 准备 SQLite 搜索加速能力（若当前后端适用）
5. 保持产品存储初始化与 deployment profile 无关；两种 profile 的启动流程都不会创建存储策略
6. primary 模式仅在管理员已经配置默认策略时协调默认策略组；多个 Primary 使用数据库锁串行化同一次协调
7. 写入 `aster_forge_system_config` 默认值并清理废弃配置键
8. follower 模式按需执行环境变量 enrollment bootstrap
9. primary 模式校验当前数据库中的部署拓扑
10. 创建 reader 数据库句柄
11. 重载 `PolicySnapshot`
12. 根据节点模式重载 `DriverRegistry`
13. 以显式 `ReturnError` 策略创建配置指定的 cache backend

### 数据库连接句柄

运行态通过 `DbHandles` 同时保存 writer 和 reader。两者的一致性契约由 AsterForge 定义（[AsterCommunity/AsterForge#114](https://github.com/AsterCommunity/AsterForge/issues/114)），不随部署配置变化：

- `state.db` / `state.writer_db()` 是 writer。所有事务、写入、读后写、配额权威判断、当前账号授权、登录签发 session、refresh token rotation、上传 init/chunk/complete/cancel、依赖 SQLite 单连接模拟锁语义的 repo helper，都必须继续走 writer。
- `state.writer_db()` 强一致。事务、写入，以及所有必须看到最新提交的读都用它：认证、会话、授权、写入的前置条件、写后立即读取。
- `state.reader_db()` 可能读到比最新提交更旧的状态。即使目前没有任何部署使用副本，也要按这个契约对待它：PostgreSQL/MySQL 或内存 SQLite 下它就是 writer 连接池本身；SQLite 文件数据库下它是 writer 完成 migration 和默认数据初始化后打开的独立 reader pool，使用 WAL、`mode=ro` 和 `PRAGMA query_only=ON`。只能用于列表、详情、搜索、上传进度、recoverable sessions、presign 查询阶段、public runtime snapshot、admin overview 统计这类不会做权威写入判断的路径。
- 选择句柄保护不了写入。写入的前置条件（存在性、归属、状态、唯一性、配额、待定值）在写事务内对行加锁后读取并复查；事务外的读取，无论用哪个句柄，都只是提前拒绝（检查与使用之间的时间差，TOCTOU）。
- 多步变更在同一个事务中提交：参与更大操作的代码接收调用方的事务（`*_on(txn)`），不自己开事务。
- 数据库之外的副作用按事务结局执行。写路径通过 Forge 的 `aster_forge_db::transaction::with_transaction_effects`（或 `with_transaction_effects_retrying`）配合 `services::commit_effects` 中的收集器：只需 `SharedRuntimeState` 的流程（账号、团队、分享、存储策略）用 `CommitEffects`，文件流程用 `StorageCommitEffects`，后者额外负责存储变更事件和物理清理。缓存失效、策略快照刷新、reload 广播和存储变更事件在提交**确认成功或结果未知**后执行。确认提交时直接发布事务写入的用户或团队策略组；结果未知时该值可能并未提交，因此改为从 writer 重新读取，存储变更事件的字节增量也改为让客户端重新读取用量。blob、上传会话和头像对象的删除只在确认提交后执行。已确认回滚两者都不执行。不要在 `with_transaction(..).await?` 或 `commit(txn).await?` 之后再失效：结果未知时 `?` 会先返回。可组合的步骤接收 `(txn, effects)`（`purge_files_on`、`delete_tree_on`、`update_in_scope_on`、`force_delete_on`）。测试用 Forge 的 `aster_forge_db::testing::commit_failure::fail_commit`（dev-dependency 的 `test-support` feature；仅 PostgreSQL 支持注入未知提交结果，SQLite/MySQL 不支持）注入结果未知。例外是在需要重试的发布事务**之前**暂存的候选对象：`with_transaction_effects_retrying` 对每次尝试都会执行 finish，所以它们在已确认回滚时的补偿依据最终错误上的提交结局标志。见 [#782](https://github.com/AsterCommunity/AsterDrive/issues/782)。
- 不要把通用校验 helper 偷偷改成 reader，除非已经确认所有调用方都是纯读。更推荐在 service 入口显式选择 `reader_db()` 或 `writer_db()`，让调用语义能从代码上看出来。

### Primary 特有启动

`src/runtime/startup/primary.rs` 额外准备：

- `RuntimeConfig`
- 运行时邮件发送器
- 存储变更广播通道
- `RemoteProtocolRuntime`，包括 reverse tunnel registry，并注入到 `DriverRegistry`

随后 `src/api/primary.rs` 注册主路由，并在 `src/runtime/tasks.rs` 启动 primary 周期任务。

### Follower 特有启动

`src/runtime/startup/follower.rs` 只保留 follower 需要的共享状态。

随后 `src/api/follower.rs` 仅注册：

- `/api/v1/internal/storage/*`
- `/health*`

`spawn_follower_background_tasks(state)` 只启动 follower-safe 的通用指标后台任务和 reverse tunnel follower worker；它不会启动 primary 的业务清理任务，也不运行租约调度组里的计划维护。follower 同样挂载 `BACKGROUND_TASKS_COMPONENT` 和 `account_flows`，但不挂载 `task_consumers`、`task_scheduler` 或 `mail_outbox`。

## 后台任务

`src/runtime/assembly.rs` 组装 Drive 的后台运行时组件：

- `background_tasks`（`BACKGROUND_TASKS_COMPONENT`）：每个角色（包括 follower）都运行的进程维护（指标采样、运行时配置 reload 和存储变更订阅），不运行计划维护任务。
- `task_consumers`：任务消费角色（`all`、`worker`）上每个实例的产品任务队列（`aster_forge_tasks`）consumer。
- `task_scheduler`（`TASK_SCHEDULER_COMPONENT`）：任务消费角色上的租约调度组。只有运行时租约持有者执行任务；每次运行的状态保存在 Forge 的 `aster_forge_scheduled_tasks` catalog（`statuses` 和 `events`）。
- `mail_outbox`（`aster_forge_mail::MAIL_OUTBOX_COMPONENT`）：任务消费角色上的 Forge `MailOutboxConsumer`。它发送到期的事务邮件，关机时停止领取，并在后台任务组停止之后、审计和数据库组件关闭之前把到期邮件发完。
- `account_flows`：每个角色（包括 follower）都运行的账号流程延迟邮件 worker。

租约调度组注册 Drive 自己的维护任务和各 Forge 领域的 upkeep：

- Drive 维护任务：`task-cleanup`、`upload-cleanup`、`completed-upload-cleanup`、`blob-reconcile`、`system-health-check`、`trash-cleanup`、`team-archive-cleanup`、`lock-cleanup`、`workspace-activity-cleanup`、`wopi-session-cleanup`、`admin-content-access-cleanup`
- Forge 领域 upkeep：`com.astercosm.forge.audit.upkeep`（审计日志保留期）、`com.astercosm.forge.mail.upkeep`（超过保留期的已结束邮件 outbox 行）、`com.astercosm.forge.auth.upkeep`（已结束会话与待完成登录、过期链接与验证码、空闲发送额度名额、未激活注册，以及账号清理 reconcile）、`com.astercosm.forge.auth.external.upkeep`（过期的外部登录流程）、`com.astercosm.forge.tasks.upkeep`（已结束任务、计划任务事件和 quarantine reconcile）

计划任务每次运行都从运行时配置读取间隔和保留期。共享间隔键是 `maintenance_cleanup_interval_secs`（60 秒到一天，默认一小时）；保留期键是 `audit_log_retention_days`（默认 90）、`mail_outbox_retention_days`（默认 30）和 `task_retention_days`（默认 1），0 表示永久保留。一次运行会在计划任务状态里记录 `Worked`、`Idle` 或 `Failed`；失败保留稳定的错误码，健康且空闲的运行不写事件。

用户可见任务通过任务 consumer 在产品的 Forge 任务队列上执行。队列当前注册五条产品 lane，另外挂载 Forge 的 `maintenance` lane 运行账号清理（account purge）：

- `Archive`：`archive_compress`、`archive_extract`、`archive_preview_generate`
- `Thumbnail`：`thumbnail_generate`、`image_preview_generate`、`media_metadata_extract`
- `OfflineDownload`：`offline_download`
- `StorageMigration`：`storage_policy_migration`、`storage_policy_forced_purge`
- `Fallback`：`storage_policy_temp_cleanup`、`trash_purge_all`、`folder_tree_mutation`、`blob_maintenance`

前四条业务 lane 分别有自己的运行时并发配置；Fallback 使用通用 `background_task_max_concurrency`。每个任务类型在所属 service 模块实现 Forge `TaskKind` + `TaskHandler`（lane、payload/result 类型、steps、重试预算和执行入口），`src/services/task/kinds.rs` 集中做 wire kind 解码并把 handler 对应到 kind，`src/services/task/queue.rs` 组装 lane consumer，`src/services/task/owner.rs` 维护产品 ownership side table `background_task_owners`。新增任务不要在 dispatcher、presentation 和创建路径各写一份 `kind` 分支。

同进程内各 consumer 共用 Forge `TaskWakeup`，每个 runner 在首次认领前建立独立订阅。
任务入库提交、手动重试或执行释放回队列后广播通知；claim I/O 期间的通知保留到返回后处理。
不能用共享 `Notify::notify_one()`，它可能叫醒不拥有该 task kind 的 lane，令目标 lane 继续等退避。
启动时始终主动 claim；跨进程写入仍由有界轮询发现，进程内通知不提供跨实例投递。

定向排障可使用 `RUST_LOG=info,aster_drive::services::task=trace,aster_forge_tasks=trace,aster_forge_db::transaction=trace`。
入队日志区分 `record_inserted`（事务可能尚未提交）与 `enqueue_committed` / `retry_committed`。
consumer/wakeup ID、lane、claim sequence 与 task ID/lease generation 关联调度和执行；
`quota_lock`、quota 计数、selection 及 CAS outcome 由 Drive adapter 记录，通用事务阶段和真实 caller 由 Forge 记录。
空结果会标注 `shared_quota_full` 或 `no_candidates`；CAS 竞争失败标注 `cas_miss`。
锁阶段时间是相应数据库调用的总耗时，不能冒充已单独测量的服务端锁等待；日志不包含 payload、文件名或原始错误。

dispatcher 认领任务后会为业务执行创建 Forge 的 `TaskContext`。它同时携带 processing-token lease 和 graceful-shutdown token；shutdown token 由 `AsterRuntime` 持有，并通过 runtime component 注入 HTTP server、SSE 和后台任务，所以 SIGINT / SIGTERM 到来时，几条链路会一起开始收尾。任务代码、下载轮询、压缩 / 解压的阻塞 worker 都应该通过 `TaskContext` 的 `ensure_active()`、`sleep_or_stop()` 或 `stop_requested()` 做活跃检查。服务关闭时，context 会让执行流协作退出，dispatcher 再把仍匹配当前 processing token 的任务释放回 `Retry`，不消耗重试次数。

## CLI 与离线运维入口

CLI 的入口、共享能力、命令分层和测试入口见[CLI 架构](./cli.md)。

`Cargo.toml` 里默认 feature 包含 `operations-cli`，所以默认构建出来的 `aster_drive` 既能直接启动服务，也能执行离线运维子命令。`src/cli/app.rs` 定义静态命令树，`src/cli/dispatch.rs` 会在 HTTP 服务启动前分派这些子命令：

| 子命令 | 代码入口 | 当前职责 |
| --- | --- | --- |
| `serve all/api/worker` 或无子命令 | `src/cli/app.rs` → `src/cli/dispatch.rs` → `src/main.rs` | 不依赖 `operations-cli`；选择进程职责并启动配置指定的 primary / follower 服务 |
| `doctor` | `src/cli/commands/doctor/` | 数据库、migration、运行时配置、存储策略和深度一致性审计 |
| `config` | `src/cli/commands/config/` | 离线读取、设置、导入、导出、校验 `aster_forge_system_config` |
| `database-migrate` | `src/cli/commands/database_migration/` | 跨数据库后端迁移，支持 dry-run、verify-only 和断点续传 |
| `node enroll` | `src/cli/commands/node/` | follower 用主节点签发的 enrollment token 写入本地 master binding |

这些 CLI 通常直接连接数据库，不经过 HTTP route 层。改这类能力时先看 `src/cli/**` 和对应 service，而不是去 `src/api/routes/**` 里找。

## 配置分层

### 静态配置

静态配置来自：

- `data/config.toml`
- 环境变量 `ASTER__...`

主要控制：

- 监听地址、端口、worker 数
- 节点启动模式
- 数据库连接
- WebDAV 前缀
- 缓存和日志
- follower 受管 Local 远端存储目标根目录：`server.follower.remote_storage_target_local_root`，默认 `remote-storage-targets`

首次启动会自动创建 `data/config.toml`。配置文件里的相对路径默认相对于 `data/` 解析；兼容旧值时，已经写成 `data/...` 的相对路径会避免二次拼出 `data/data/...`。根目录下的旧 `config.toml` 不再是默认读取位置。

### 运行时配置

运行时配置保存在数据库 `aster_forge_system_config`，由管理员接口热更新。

单一数据源在 `src/config/definitions.rs`，常见键包括：

- `webdav_enabled`
- `webdav_block_system_files_enabled`
- `webdav_block_system_file_patterns`
- `default_storage_quota`
- `trash_retention_days`
- `team_archive_retention_days`
- `max_versions_per_file`
- `auth_*_ttl_secs`
- `auth_email_code_login_*`
- `public_site_url`
- `cors_*`
- `mail_outbox_dispatch_interval_secs`
- `mail_outbox_retention_days`
- `background_task_dispatch_interval_secs`
- `background_task_dispatch_idle_max_interval_secs`
- `background_task_max_concurrency`
- `background_task_archive_max_concurrency`
- `background_task_thumbnail_max_concurrency`
- `background_task_storage_migration_max_concurrency`
- `share_stream_session_ttl_secs`
- `maintenance_cleanup_interval_secs`
- `blob_reconcile_interval_secs`
- `remote_node_health_test_interval_secs`
- `audit_log_retention_days`
- `task_retention_days`
- `task_retention_hours`
- `archive_extract_*`
- `archive_build_*`
- `archive_preview_*`
- `archive_extract_max_staging_bytes`
- `thumbnail_max_source_bytes`
- `thumbnail_max_dimension`
- `image_preview_max_dimension`
- `media_metadata_enabled`
- `media_metadata_max_source_bytes`
- `media_processing_registry_json`
- `wopi_*`

`aster_forge_system_config.category` 只使用 `src/config/definitions.rs` 里登记的分区常量。当前分区口径是：

- `site` / `site.preview`：站点公开入口、品牌和预览应用
- `user.registration_and_login` / `user.avatar`：注册登录和头像
- `auth`：认证 Cookie 和 token TTL
- `mail.config` / `mail.template`：发信配置和邮件模板
- `network`：CORS 等网络访问规则
- `runtime.mail` / `runtime.background_task` / `runtime.maintenance` / `runtime.limits` / `runtime.share_stream`：运行时派发、维护和限制
- `storage`：版本、回收站、团队归档和默认配额等存储保留策略
- `file_processing.archive_extract` / `file_processing.archive_preview` / `file_processing.archive_build` / `file_processing.media`：压缩包和媒体处理
- `webdav` / `audit`：WebDAV 和审计日志

新增分区时必须同步更新允许列表和前端 zh/en i18n。`ALL_CONFIGS` 的单元测试会拒绝未登记分区，也会检查二级分区是否有前端标题和描述文案。

`public_site_url` 是一个历史上保持单数 key 的列表配置。配置类型是 `string_array`，管理 API 暴露为字符串数组，数据库值保存为规范化后的 JSON 数组字符串。生成绝对 URL 时，有请求上下文的路径会优先用当前请求 scheme/Host 在列表里做精确匹配；没有请求上下文或未命中时使用第一项作为回退。这个配置也参与 Cookie 认证写操作的 same-site CSRF 来源判断，但不参与 CORS 放行。

## 改动应该落在哪一层

| 你要改的东西 | 优先落点 |
| --- | --- |
| 新增主节点 REST 接口 | `src/api/routes/**` |
| 新增 follower 内部协议能力 | `src/api/routes/internal_storage.rs`、`src/storage/remote_protocol/` |
| 权限、配额、锁、版本、分享范围、团队语义 | `src/services/**` |
| 新增查询、分页、过滤条件 | `src/db/repository/**` |
| 存储 connector descriptor、连接测试、驱动 action、上传策略和对象读写规则 | `src/storage/**` |
| WebDAV 协议行为 | `src/webdav/**` |
| 表字段、索引、默认值 | `crates/aster_drive_migration/` + `crates/aster_drive_model/src/entities/**` |
| 前端页面、状态管理、SDK 调用 | `frontend-panel/src/**` |

如果你发现复杂业务判断写在 route 层，基本就是代码气味。

## 继续阅读

- [`module-designs.md`](./module-designs.md)
- [`api/index.md`](../api/index.md)
- [`testing/index.md`](../testing/index.md)
