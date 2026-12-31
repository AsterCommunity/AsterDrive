# 开发任务路由

这张路由表用于把常见任务快速映射到权威文档、代码入口和最低验证，减少每次从全仓库重新侦察。它给出的是起点，不替代沿调用链阅读当前实现。

开始前先读[项目契约](../architecture/project-contract.md)，执行阶段遵循[工程工作流](./engineering-workflow.md)。

## 通用入口

| 任务 | 先读 | 代码入口 | 最低验证 |
| --- | --- | --- | --- |
| 普通 REST API / DTO | [架构概览](../architecture/index.md)、[后端服务所有权](../architecture/backend-service-ownership.md) | `src/api/routes/`、`src/api/dto/`、对应 `src/services/` | focused route/service tests；schema 变化时导出 OpenAPI |
| Service 或领域规则 | [后端服务所有权](../architecture/backend-service-ownership.md)、对应 `design/` | `src/services/<domain>/`、相邻测试 | domain unit tests、相关 integration target、`cargo check` |
| Repository / SQL / migration | [测试与数据库后端](../testing/index.md) | `src/db/repository/`、`crates/aster_drive_model/`、`crates/aster_drive_migration/` | SQLite focused tests；有跨库语义时补 PostgreSQL/MySQL |
| 静态或运行时配置 | [架构概览](../architecture/index.md) | `src/config/`、runtime startup、admin config API/frontend | 默认值、normalize、读写和权限测试；必要时 OpenAPI/frontend tests |
| 运维 CLI、配置备份或凭据输入 | [运维 CLI](https://drive.docs.astercosm.com/ops/cli/)、[项目契约](../architecture/project-contract.md) | `src/cli/app.rs`、`src/cli/dispatch.rs`、`src/cli/commands/`、`src/cli/common/`、`src/config/loader.rs` | CLI 子进程、参数/ENV/配置文件优先级、只读零写入、备份往返、事务回滚和刷新通知；Unix 隐藏输入测试使用 Python 3 PTY，验证无回显和终端恢复 |
| 指标、Prometheus、OTLP 或 Grafana | [Metrics profile](../architecture/metrics-profile.md) | `crates/aster_drive_metrics/`、`src/services/ops/metrics.rs`、Forge recorder、Grafana JSON | 实际导出、生成目录、schema/query、Noop/pull/OTLP、取消/新鲜度测试 |
| AsterForge 接入或抽取 | [项目契约](../architecture/project-contract.md) | 当前 Drive adapter、对应 Forge crate/API | 先写“旧模块 -> Forge API -> Drive 保留职责 -> 必测行为”；相关 crate/Drive 编译和集成测试 |
| Code review fixes | [工程工作流](./engineering-workflow.md) | review 引用路径、当前 diff、相邻测试 | 逐条验证真伪；每批 focused compile/test |
| GitHub Actions、PR 标签、CI 评论和合并流程 | [GitHub 自动化](./github-automation.md) | `.github/workflows/`、`.github/aster-automation.json`、`scripts/github/check-actionlint.mjs`、仓库 labels / ruleset；共享引擎见 `AsterCommunity/aster-automation` | 配置验证、workflow 静态检查、`git diff --check` |
| 文档修改 | [文档贡献指南](./documentation.md) | `developer-docs/` 或 `docs/` | 开发者文档跑 `developer-docs:build`；用户文档跑 `docs:build` |
| 分层、路由文档或仓库策略守卫 | [后端服务所有权](../architecture/backend-service-ownership.md) | `scripts/ci/check-*.py`、`.github/workflows/rust.yml` | `make guards`；涉及 `crates/` 或 feature 时跑 `make crates-alone` |

## 文件、工作空间与上传

| 任务 | 先读 | 代码入口 | 最低验证 |
| --- | --- | --- | --- |
| 文件/目录 CRUD、移动、复制、删除、恢复 | [关键模块设计](../architecture/module-designs.md)、[后端服务所有权](../architecture/backend-service-ownership.md) | `src/api/routes/files/`、`src/api/routes/folders.rs`、`src/services/files/`、`src/services/workspace/` | 成功、权限、scope、锁、冲突、事务回滚和 storage side effect |
| Workspace / 资源操作授权 | [授权契约](../design/workspace-authorization.md) | `src/services/workspace/scope/`、实际 service/protocol/task publication | actor/成员/credential 撤销、root、集合/后代锁、重放和延迟发布；SQLite/PostgreSQL/MySQL；前端任务绑定 |
| 团队与 personal workspace 共用行为 | [架构概览](../architecture/index.md) | `src/services/workspace/scope/`、`storage/`、`storage_core/` | personal/team 双路径、权限和 quota 边界 |
| 上传 init/chunk/complete/cancel | [浏览器上传协调](../design/browser-upload-coordination.md)、[上传完成契约](../design/upload-finalization-contracts.md)、[关键模块设计](../architecture/module-designs.md) | `src/services/files/upload/`、workspace storage、storage drivers | 各协商模式、失败清理、重试/取消、actual size/hash、quota/version/blob 一致性 |
| 文件锁和结构性 mutation | [资源锁系统](../design/resource-lock-system.md) | `src/services/files/lock/`、workspace storage、`src/webdav/` | owner/token/namespace、父子资源、过期、并发、mutation 和缓存投影边界 |
| 分享、公开下载和预览 | API 对应页面、[项目契约](../architecture/project-contract.md) | `src/api/routes/share_public.rs`、share/preview services | 权限、密码、过期、撤销、下载计数、Range/cache header 和私有资源泄露边界 |

## 存储与远端节点

| 任务 | 先读 | 代码入口 | 最低验证 |
| --- | --- | --- | --- |
| Storage connector / descriptor / 表单字段 | [Descriptor 规范化](../design/storage-descriptor-normalization-contract.md)、[后端服务所有权](../architecture/backend-service-ownership.md) | `crates/aster_drive_storage/`、`src/storage/connectors/`、admin storage policy frontend | validation、descriptor、payload、连接测试、`make storage-docs-check`、OpenAPI 和前端 focused tests |
| Storage driver / SDK 行为 | [Provider 证据索引](../reference/storage-provider-evidence.md)、[复核与升级规则](./provider-evidence.md)、[项目契约](../architecture/project-contract.md) | `src/storage/drivers/`、connector runtime construction | 普通请求、错误映射、range、upload/download/delete；presigned 与普通请求分别证明 |
| OBS CORS 管理动作 | [OBS CORS 契约与证据](../design/huawei-obs-cors-contract.md) | `src/storage/connectors/huawei_obs.rs`、`src/storage/drivers/huawei_obs/cors.rs`、`signing.rs` | 原生签名／CNAME／User-Agent、保留配置与拒写、draft/saved/凭据保留与管理权限；云端／CDN 另验 |
| 七牛 Kodo 原生协议与升级 | [Kodo 原生契约](../design/qiniu-connector-contract.md) | `src/storage/drivers/qiniu/`、`src/storage/connectors/qiniu.rs`、native config migration | 原生签名/请求、流式边界、编号恢复/完成/取消、迁移与既有对象读取；真实 Kodo/CDN 另行验收 |
| 对象命名和 OneDrive | [对象命名与 OneDrive](../design/storage-object-naming-and-onedrive-direct-download.md) | storage object key、OneDrive driver/connector | 编码、特殊字符、直链、缓存和回退边界 |
| Google Drive connector / OAuth / resumable | [Google Drive 契约](../design/google-drive-connector-contract.md) | `src/storage/connectors/google_drive/`、`src/storage/drivers/google_drive/` | 正式 registry、OAuth 错误与 CAS、分页、会话清理、完整 provider 请求契约；真实 Google 验收单独记录 |
| 远端节点 / storage target / policy ownership | [远端存储目标归属](../design/remote-storage-target-policy-ownership.md) | `src/services/remote/`、storage policy、remote protocol | direct/reverse tunnel/auto、binding、capability、target selection 和失败映射 |
| Internal storage / reverse tunnel wire contract | [内部存储 API](../api/internal-storage.md)、[架构概览](../architecture/index.md) | `src/api/routes/internal_storage.rs`、`remote_tunnel.rs`、`src/storage/remote_protocol/` | 签名、版本兼容、path encoding、超时/取消、流式响应和 transport fallback |

预览内容与管理员集成的隔离修改先读[预览信任边界](../design/preview-content-trust.md)，同时验证安全拒绝与 embed/WOPI 正常行为。

## 协议、安全与运行时

| 任务 | 先读 | 代码入口 | 最低验证 |
| --- | --- | --- | --- |
| WebDAV | [WebDAV API](../api/webdav.md)、[合规测试](../testing/webdav-compliance-testing.md) | `src/webdav/`、相关 files/workspace service | focused unit/integration、协议边界、锁、Range/ETag；需要时 Litmus/真实客户端 |
| WOPI | [WOPI API](../api/wopi.md)、[项目契约](../architecture/project-contract.md) | WOPI route、`src/services/preview/wopi/`、files/workspace service | token、proof、lock、PUT_RELATIVE、rename、版本和错误响应 |
| 认证、MFA、外部认证和 session | [认证预算与信任边界](../design/authentication-boundaries.md)、[外部认证模块](../design/external-auth.md)、认证 API | auth routes/services、Forge `AccountKernel`/stores、`account_profile_repo`、`auth_session_extra_repo`、`auth_once_state_repo` | 正常/失败、token rotation、browser binding、跨flow预算、一次消费、防重放、限流与到期 |
| 出站 HTTP / plugin network | [出站 HTTP 契约](../design/outbound-http.md) | `crates/aster_drive_outbound/`、Forge HTTP、各 transport 调用点 | `python3 scripts/check-http-construction.py --self-test`（测试 fixture 也必须使用 factory）、UA/redirect/profile、取消/大小/DNS 边界、相关协议测试 |
| 后台任务、runtime 和 shutdown | [架构概览](../architecture/index.md) | `src/runtime/`、task services、Forge adapters | claim/lease、retry、cancellation、shutdown、幂等和多实例边界 |
| 缓存和多实例行为 | [项目契约](../architecture/project-contract.md) | `aster_forge_cache`、`src/runtime/startup/common.rs` 的缓存装配、各 `src/services/**/cache.rs`、对应 authority repository、runtime health | cache miss/fallback/invalidation、权威数据重读、并发和 readiness |

## 前端和生成契约

| 任务 | 先读 | 代码入口 | 最低验证 |
| --- | --- | --- | --- |
| 前端页面、组件或交互 | [`frontend-panel/AGENTS.md`](https://github.com/AsterCommunity/AsterDrive/blob/master/frontend-panel/AGENTS.md) | 相邻 page/component/hook/service/i18n | `bun run check`、focused Vitest；关键用户流程跑 Playwright |
| 弹窗、详情面板、退出资源释放 | [前端弹窗生命周期](../design/frontend-dialog-lifecycle.md) | `components/ui/dialog-lifecycle.tsx`、业务内容组件及相关 resource hook | 显式退出完成/快速重开/stale mutation 单测；真实动画、嵌套焦点及移动端 Playwright |
| API schema / generated client | [API 概览](../api/index.md) | Rust DTO/OpenAPI、`frontend-panel/generated/openapi.json`、generated service | OpenAPI export、`bun run generate-api`、检查生成 diff 和前端类型检查 |
| Storage policy 前端 | [Descriptor 规范化](../design/storage-descriptor-normalization-contract.md) | storage policy fields/options/actions | descriptor 驱动字段、payload、连接测试和 transition coverage；不增加 driver 白名单矩阵 |

## 扩大验证的触发条件

出现以下情况时，不停在最低验证：

- 修改公共 trait、AppState/runtime trait、共享 DTO 或 feature gate
- 修改 migration、事务、锁、配额、引用计数或上传完成
- 修改认证、公开访问、WebDAV、WOPI 或 internal storage
- 修改 connector descriptor、driver capability 或生成 API
- 修改跨数据库查询、并发、lease、retry、cancellation 或 shutdown
- focused test 不能覆盖实际用户路径

扩大范围时优先补最相关的集成 target，再考虑 workspace 级检查。最终报告实际运行和未运行的矩阵，不用一条绿色命令替代其他边界。
