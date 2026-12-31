# AsterDrive

AsterDrive 是面向小团队的 Rust 自托管文件基础设施项目。代码围绕文件、工作空间、上传、分享、存储策略、远端节点、WebDAV、WOPI、后台任务和审计组织，不引入其他产品或早期模板的领域概念。

## 开始工作

涉及代码或工程设计的任务按以下顺序建立上下文：

1. 读 [`developer-docs/zh-CN/architecture/project-contract.md`](developer-docs/zh-CN/architecture/project-contract.md)，确认产品边界和长期不变量。
2. 读 [`developer-docs/zh-CN/contributing/task-routing.md`](developer-docs/zh-CN/contributing/task-routing.md)，选择本次真正需要的代码、文档和验证入口。
3. 检查当前 branch、HEAD 和 worktree；issue、PR、review comment 或历史测试结果必须与当前 checkout 对得上。
4. 沿现有调用链阅读相邻代码和测试，模式明确后再编辑。
5. 前端任务额外读取 [`frontend-panel/AGENTS.md`](frontend-panel/AGENTS.md)。

默认工程流程见 [`developer-docs/zh-CN/contributing/engineering-workflow.md`](developer-docs/zh-CN/contributing/engineering-workflow.md)。小型只读问题不需要机械地读取所有文档，但涉及实现、架构、协议、数据或跨层行为时必须先确认契约和当前代码。

任务开始后默认持续执行到完成标准。中间进度更新只是状态通知，不是审批点；不要在侦察、实现、focused test、修复或扩大验证之间等待用户说“继续”。只有本文件“事实和冲突”及工程工作流列出的高代价歧义才暂停确认。

## 事实和冲突

- 当前用户任务和对应 issue 决定本次范围。
- 当前 branch、HEAD、代码和测试决定当前实现事实。
- 项目契约决定长期边界；架构、design 和 testing 文档提供子系统依据。
- `developer-docs/**/records/` 是草稿或历史背景，不代表当前实现。
- 当前任务、代码、契约或权威规范存在实质冲突时，继续调查并向 1547 确认，不凭感觉选一个方向。
- 能从当前 issue、代码、测试和文档确定的路径、命名、实现方式与验证入口自行决定，不把低风险工程选择交还给用户。

## 评审基线（有意设计）

以下取舍是有意设计，评审或安全扫描不要按缺陷重复报告：

- **外部登录回调不做 provider 间 `iss` 交叉校验**：统一回调只消费服务端保存且由 state 与浏览器绑定保护的登录 flow，provider 从 flow 读取；管理员配置的 provider 集是信任边界，provider 配置错配按部署问题处理。OIDC / Microsoft driver 仍校验 ID Token 的 issuer、audience 和 nonce；详见 `developer-docs/zh-CN/design/external-auth.md`。
- **限流档位默认值**：只有 `auth` 档默认开启，`public` / `api` / `write` 默认关闭是有意取舍，不是遗漏的安全控制；严格全局限流应放在 Ingress/LB。详见 `docs/src/content/docs/reference/config/rate-limit.md`。
- **配置声明的构建能力**：配置文件可以由不同 feature 集的构建共用或提前写入；未编译进当前构建的可选观测 exporter（如 metrics）按省略处理，不因其专属设置拒绝启动；日志输出、数据库驱动、TLS 等必需运行时能力缺失，以及格式错误或自相矛盾的配置，仍 fail-fast。详见 `docs/src/content/docs/reference/config/index.md`。

## 硬约束

- 仓库可能有大量未提交改动。不要回滚、覆盖或格式化掉用户的无关改动。
- 只修改任务相关文件；同文件存在交叉修改时先读完整 diff，再做兼容编辑。
- 不主动扩大 issue 范围，不把未来事项顺手实现。
- 不手动编辑生成文件。OpenAPI schema 变化后按仓库生成流程更新并审查生成 diff。
- 优先复用现有 helper、trait、registry、error mapping 和测试支持，不建立平行抽象。
- 新抽象必须消除真实复杂度或建立明确边界，不能只为少写几行代码增加间接层。
- 重构和新增代码不得增加只改名或透传调用的薄转发函数、facade 或 re-export。将实现放回其所有者入口，并同步全部调用方、测试和文档；只有承担具体策略、转换、生命周期或测试隔离职责的 adapter 才能保留。
- 需求和边界明确时直接实现最终合理形态，不把完整需求人为拆成长期共存的半成品阶段。
- 内部 API 重命名、trait 调整或 Forge 接入默认在同一变更中迁移全部调用方、测试、import 和文档。
- 只有公开 API、线上协议、滚动部署或真实产品 adapter 需要时才保留兼容层，并写明测试与删除条件。
- 不引入全局可变单例、隐藏注册表或无法隔离测试的静态产品状态。
- 需要破坏数据、修改公开协议、执行不可逆 migration 或改变产品长期边界时，先确认设计和验收标准。

## 约束优先级：能编译器挡就编译器挡，不能再用 clippy

规则能机械检查的，就放到能表达它的**最强一层**，不要只停留在文档或 review：

1. **编译器**：类型和所有权（让错误状态无法表示：newtype、私有构造、typestate、`#[must_use]`、sealed trait、穷尽 match）、`cfg` + `compile_error!`、`build.rs` 检查 feature 和 profile。例：Forge 的 `aster_forge_db` 在 release profile 下开启 `test-support` 时拒绝编译。
2. **clippy**：编译器表达不了的，用共享的 `disallowed-methods` 契约（由 aster-automation 管理）和 workspace 级 `deny` lint；例外只能写 `#[expect(..., reason = "...")]`。
3. **CI 守卫**：需要整个仓库或依赖图才能判断的，交给 aster-automation 仓库契约（workflow 与 Gate 漂移、按错误消息分类守卫、test-only feature 守卫）和仓库脚本。
4. **文档和 review**：只用于任何工具都查不了的规则，并且要写明"这条只靠文档"。

review 第二次发现同一类 bug 时，在同一个改动里把机械检查加到能拦住它的最高一层（或开 issue 跟踪），不要只修这一处。

## 所有权速记

AsterForge 拥有产品无关的共享机制；AsterDrive 保留文件产品语义和数据一致性。

- Forge：运行时生命周期、产品无关的数据库/缓存/配置/任务机制、通用协议模型与解析、验证和基础工具。
- Drive：认证流程、用户/团队/workspace、权限、文件/目录、分享、版本、配额、存储策略、远端节点、产品实体和 migration、事务、审计及产品集成测试。
- “多个项目可能使用”不是迁入 Forge 的充分条件。抽取前写清 `旧模块 -> Forge API -> Drive 保留职责 -> 必测行为`。

完整边界以[项目契约](developer-docs/zh-CN/architecture/project-contract.md)为准。

## 后端实现速记

默认链路：

```text
src/api/routes/*
  -> src/services/*
  -> src/services/<domain>/*
  -> src/db/repository/* / src/storage/* / src/webdav/*
```

依赖方向和分层导入由 `scripts/ci/check-layering.py` 在 CI 强制（基线为空，豁免只收缩）：`api` 不引用 `db` 或 `sea_orm`，`db` 不引用 `services` 或 `runtime`，`config` 不引用 `services`，非 API 层的错误词汇只允许 `api::api_error_code`（services 额外允许 `api::response::ApiErrorDiagnostic`），成员 crate 不依赖根包。OpenAPI 路径注解与 `/api/` actix 注册由 `scripts/ci/check-route-doc-paths.py` 双向校验，`crates/` 成员 crate 的独立 feature 构建由 `scripts/ci/check-crates-alone.py` 检查；本地可跑 `make guards` 和 `make crates-alone`。

- Route 只做 transport、guard、参数提取、调用 service 和响应映射。
- Service 编排完整 use case，不堆 SQL、wire parser、driver registry 或 UI descriptor 矩阵。
- Domain helper 承载 normalization、validation、capability、target selection 和 finalization 等可测试规则。
- Repository 只做数据访问和原子 SQL。
- Storage connector/driver 表达对象内容能力，业务层不直接分支到具体 SDK。
- WebDAV、WOPI、internal storage 等协议端点遵守各自格式，不套普通 REST envelope。
- 跨 route/service/domain/repo/storage/protocol 的改动，实施前列出每层各自职责。

更完整说明见 [`developer-docs/zh-CN/architecture/backend-service-ownership.md`](developer-docs/zh-CN/architecture/backend-service-ownership.md)。

## 数据、存储和安全

- writer database 用于事务写入、读后写、配额、token rotation、上传完成和权威状态判断；reader 只用于允许短暂滞后的纯读。
- migration、entity、repository 和业务状态一起审查；跨数据库逻辑考虑 SQLite、PostgreSQL 和 MySQL。
- 缓存是可重建投影，不是权限、锁、配额或一致性的权威来源。
- 存储能力通过 connector、driver、descriptor、capability 和 registry 表达。
- 上传完成必须保持 metadata、blob/object、version、quota、audit、task/progress 和 session cleanup 的一致性。
- token、密码、MFA secret、外部认证凭据、存储 secret 和远端节点 secret 不进入日志、错误或审计明文字段。
- fire-and-forget 操作必须记录失败，不使用静默 `let _ =` 吞错。

## Rust 排版

- 定义顺序服务于阅读，不要求所有 `struct` 都先于所有函数。模块通常按模块文档、`use`、外部 `mod` 声明、相关常量、概念单元、独立函数和测试组织；保留有实际职责依据的分组。
- 同一概念的主要类型、固有 `impl` 和相关 trait 实现尽量相邻；关联的配置、结果和状态类型放在附近，不按类型名称或依赖关系机械排序，也不把全部类型与全部实现分成相隔很远的两堆。
- 独立函数通常将主要入口放在前面，辅助函数按调用流程或职责就近组织。`impl` 内构造和初始化方法通常在前，其余方法按职责分组；trait 实现尽量遵循 trait 的声明顺序。
- 内联 `#[cfg(test)] mod tests` 通常放文件末尾，多个测试模块保持在同一测试区域；外部测试模块声明可随其他外部 `mod` 声明分组。共享 fixture 类型、对应实现和构造 helper 放在相关测试组之前。仅服务单个函数或测试的局部类型与 helper 可以保留在函数内，通常集中放在执行语句之前，定义区与执行区之间空一行。
- 调整定义顺序时保留文档、属性、可见性和条件编译边界；`macro_rules!`、宏调用及其他依赖文本作用域的条目不机械搬动，不为排版重构业务或改变作用域。
- 相邻函数、方法、测试、类型定义及 `impl` / `trait` / 内联 `mod` 块之间留一行空行；连续的 `use`、外部 `mod` 声明和相关常量可紧凑分组。
- 文档注释、普通说明注释和属性紧贴所属条目；条目之间的空行放在这组注释或属性之前，尤其不要拆开 `#[test]` / `#[tokio::test]` 与测试函数。
- 函数体按准备、执行、断言或其他实际逻辑阶段分段；阶段内部保持紧凑，不给每条语句机械添加空行。
- 手动排版使用 `cargo +nightly fmt --all`，随后运行 `cargo +nightly fmt --all -- --check` 和 `cargo fmt --all -- --check`，确保与 stable CI 格式检查兼容。仅修改局部时缩小格式化范围，保留无关工作区改动。
- 不全局启用 `blank_lines_lower_bound = 1`：它也会给函数体内的语句添加空行。条目间距需要人工审查，不能只依赖 rustfmt 检查通过。

## 测试和验证

新增或修改行为必须有测试。验证范围跟随风险，不能用编译通过或一个 focused test 代替完整验收。

Rust 测试优先缩小 target：

```bash
cargo nextest run --profile ci --lib <filter>
cargo nextest run --profile ci --test <target> <module_or_test_filter>
```

- API/schema 改动：导出 OpenAPI，重新生成前端 API，并检查生成 diff。
- migration/repository/SQL：至少跑 SQLite；涉及跨库语义时补 PostgreSQL/MySQL。
- 上传、配额、版本、锁、引用计数、认证和公开访问：覆盖成功、失败/回滚和边界。
- connector/driver：覆盖 validation、descriptor/payload、连接测试和实际请求契约；普通请求与 presigned 行为分别证明。
- WebDAV/WOPI/internal storage：覆盖协议状态码、header、token/lock、资源边界和兼容性；规范性结论查权威文档。
- 前端 service 或关键交互：运行 focused Vitest；用户流程变化时补/跑 Playwright。
- 公共 trait、runtime state 或跨模块契约变化：先跑编译检查点，再扩大相关测试矩阵。

结束前运行 `git diff --check`，并在结果中准确列出实际运行和未运行的验证。被中断、仍在运行或来自旧 checkout 的命令不算当前通过证据。

实质性任务结束时检查是否存在可复用的工程摩擦。重复搜索、错误路由、无价值 facade、手工重复步骤或缺失 test support 能小范围验证时，直接改进对应文档、脚本或测试基础设施；一次性现象和未经证明的猜测不写入长期规则。

## Code Review Fixes

用户粘贴 Greptile、CodeRabbit、Gemini 或人工 review comments 时：

1. 对照当前代码和 revision 逐条判断真实问题或误报。
2. 只修仍成立的真实问题，保持修改最小。
3. 按相关性分批修复，每批完成后编译或测试。
4. 最终列出已修、误报、跳过原因和验证命令。

## 文档入口

- [项目契约](developer-docs/zh-CN/architecture/project-contract.md)
- [架构概览](developer-docs/zh-CN/architecture/index.md)
- [关键模块设计](developer-docs/zh-CN/architecture/module-designs.md)
- [后端服务所有权](developer-docs/zh-CN/architecture/backend-service-ownership.md)
- [工程工作流](developer-docs/zh-CN/contributing/engineering-workflow.md)
- [开发任务路由](developer-docs/zh-CN/contributing/task-routing.md)
- [测试与数据库后端](developer-docs/zh-CN/testing/index.md)
- [文档贡献指南](developer-docs/zh-CN/contributing/documentation.md)
