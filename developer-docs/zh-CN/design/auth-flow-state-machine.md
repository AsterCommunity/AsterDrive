# 认证 flow 状态机契约

本文定义登录、第二因子、账户恢复和 session 生命周期的共享边界。认证 payload 继续由 MFA、Passkey、external auth、contact verification、invitation 和 session 各自拥有；共享状态机只统一 identity、状态、过期、尝试次数、单次消费和并发转换规则。

## 所有权

```text
HTTP route
  -> typed auth command
  -> auth domain transition guard
  -> owning service transaction
  -> repository conditional update / cache atomic take
  -> commit
  -> cookie, redirect, mail and audit side effects
```

- `src/services/auth/flow/` 定义 Drive 的 `AuthFlowKind`、`AuthFlowState`、command、snapshot 和转换规则；Forge 的 `AccountFlows`、`ExternalFlows`、`Sessions` 拥有对应的认证存储与原子流程。
- MFA、external auth、local recovery、Passkey 和 session service 仍负责产品 guard、运行时策略和副作用顺序。
- repository 只执行原子条件更新。`rows_affected == 0` 或 cache `take == None` 是无结果 outcome，可能代表 conflict、replay、expiry 或 cache eviction；service 根据权威字段映射最终状态，repository 不选择 UI 行为。
- route 保持现有 API envelope、cookie 和 redirect 契约。

## Flow inventory

| Flow | Payload owner | Identity | 原子推进 | Terminal / cleanup |
| --- | --- | --- | --- | --- |
| Password primary | local auth service | request-local | password verify 后映射到 MFA/password-change/session | request 结束 |
| MFA login | `aster_forge_auth_pending_sign_ins` | 公开 pending sign-in id + `[__Host-]drive-pending-sign-in-<id>` Cookie | 事务内锁定账号后按 pending sign-in 消费并签发 session | consumed/expired，Forge upkeep |
| Passkey login/registration | `auth_once_states` | 数据库主键（SHA-256 key） | 唯一插入 + 原子删除 CAS | consumed/expired，TTL 300 秒 |
| External login | `aster_forge_external_auth_login_flows` | state hash + `[__Host-]drive-external-sign-in-<suffix>` Cookie | state + browser binding 条件消费 | consumed/expired，Forge external upkeep |
| External email recovery / link | `aster_forge_external_auth_pending_flows` | pending flow token hash + browser binding | browser binding 校验后条件消费 | consumed/expired，Forge external upkeep |
| Registration/password reset/email change | `aster_forge_auth_verification_tokens` | subject + purpose | transaction + purpose-scoped single-use token | consumed/expired cleanup |
| Invitation | `aster_forge_auth_invitations` | invitation id | status-scoped conditional update（Forge） | accepted/expired/revoked |
| Session | `aster_forge_auth_sessions`（Drive 的 `auth_session_extras` 存展示设备信息） | session UUID (`sid`) | refresh JTI conditional rotation | revoked/expired cleanup |

Identity 只使用数据库主键、公开 flow id 或 Cookie 携带的随机 token hash。Password primary 的 request-local identity 是明确例外：它只在当前请求内存在，不进入跨请求共享 snapshot、日志或错误。原始 token、state、browser binding、verification code、JTI 和它们的 hash 不进入共享 snapshot、日志或错误。

## Transition rules

- Password primary 可以进入 `SecondFactorPending`、`PasswordChangeRequired` 或 `Authenticated`。
- Passkey/external primary 必须先从 `FirstFactorPending` 进入 `Processing`，再进入 MFA 或 authenticated；本地密码策略不阻止这两种 first factor。
- MFA 只从 `SecondFactorPending` 进入 password-change 或 authenticated。
- Recovery 必须按 `RecoveryPending -> Processing -> Completed` 推进。
- `Failed`、`Expired`、`Cancelled`、`Consumed`、`Completed` 和 `Authenticated` 是 terminal，不接受后续 command。
- revision 不匹配先返回 conflict；terminal 检查其次；除显式 `Expire` 外，过期检查早于 cancel 和正常推进。
- failure command 原子增加 attempt；达到预算时进入 `Failed`。计数使用饱和运算，不能整数回绕。

## Policy and side effects

受保护请求读取 writer 上的当前账号授权，writer 连接池繁忙时鉴权会等待。通过鉴权后的文件、目录纯读查询仍使用 reader；缓存快照不能绕过尚未完成的 writer 撤销判定。

本地会话的 JWT 签发、严格校验、refresh 轮换和有界进程内协调由 `aster_forge_auth` 提供；Drive 在 `src/services/auth/local/session.rs` 包装 Forge `Sessions` / `BrowserSessions`，保留 writer 事务、账号策略、session extras、审计和错误映射。账号 generation（session version）在事务内原子递增，达到上限时失败回滚。

JWT 使用必需的 `sub/sid/session_version/token_type/restriction/iat/exp/iss/aud`，refresh 必需 JTI，access 不携带 JTI。旧格式不兼容，部署后用户需要重新登录；Cookie 名称、CSRF 和 API envelope 不变。单会话撤销立即阻止 access 与 refresh；每次 access 鉴权按已验签的 subject/sid 从 writer 检查 session 未撤销且未过期；账号级 generation 和禁用检查读取 writer，不接受缓存中的旧授权。

refresh 的 CAS、reuse 撤销及必要安全审计同事务提交，提交失败不返回新凭据。stale 只改变拒绝分类，绝不再次签发；UA/IP 不是设备身份。取得数据库锁后重新检查凭据截止时间，锁等待不延长有效期。JWT、WOPI、存储事件 SSE 和管理员检查均读取 writer 当前状态。旧授权快照缓存及其失效 API 已删除，遗留缓存键不能恢复授权。用户会话签发统一使用显式连接参数，包括在 MFA flow 事务内完成受限会话写入。HTTP 组件先关闭刷新协调器，再排空请求；已进入事务的请求允许完成。

- 每次跨请求推进都重新读取 runtime auth policy。创建 flow 时的 UI snapshot 不是授权依据。
- 密码 first factor 在 MFA 交换时重新检查 password login policy；external first factor 不受该开关影响。
- session row 必须先在 transaction 中持久化，再由 route 设置 cookie。事务失败不产生 session cookie。
- mail outbox、audit 和 cache invalidation 必须明确在 commit 前或后执行。失败不能用静默 fire-and-forget 吞掉。
- 前端 `AuthUiFlow` 是后端状态的单一 frontend/UI projection；URL adapter 只恢复有过期时间的 flow reference，限制 TTL、method 和本地 return path。
- auth check 与 provider list 由带 generation 的 coordinator 合并。旧 generation、卸载后的 promise 或较慢响应不更新当前页面。

## MFA 并发预算与登出竞争

MFA 验证先按 Forge 固定锁顺序（account → flow → mfa → cooldown → token → identity）取得账号与 pending sign-in 锁，再读取当前消费状态和截止时间；PostgreSQL/MySQL 使用锁定读取，SQLite 在任何事务快照查询前执行同值更新取得写入资格。锁等待后重新取时间。每次验证在进入 store 前先消耗一次账号级 GCRA 预算（登录与敏感操作分别使用 `com.astercosm.drive.mfa-login` / `com.astercosm.drive.mfa-sensitive`，阈值取自 `[rate_limit].auth`，默认每 2 秒 1 次、burst 5），成功验证同样消耗，不按 flow 重置；预算不足返回 429 和 `Retry-After`，不触碰因子或恢复码。恢复码/邮箱码的昂贵校验准备可在事务外完成，但它不是准入依据；因子消费、flow 消费和 session 创建仍一起提交或回滚。没有每 flow 的固定错误次数上限。

登出使用严格验签后的 subject/sid 撤销单个 session，允许 cookie 已经轮换；它不按旧 JTI 丢失目标，也不改变其他设备的会话。撤销更新与 refresh CAS 都在同一 session 行上保留条件，因此任一提交顺序都不会留下可用的轮换凭据。writer 撤销失败返回错误，不宣称登出成功。

前端登出先同步清理本地状态并发布不含账号或凭据的生命周期标记，停止新 refresh，等已发送 refresh 完整返回后再发送 logout。refresh/logout 共用 Web Locks；旧客户端保留 heartbeat lease，但 fallback 的租约过期不替代服务端撤销。logout 不能把其他标签页 refresh 的成功当成自己的完成。跨标签页标记同时使旧回调失效；新本地登录等待尚未完成的 logout，避免后者清除新会话 cookie。

外部身份关联遵循[外部认证契约](./external-auth.md)：恢复和待关联 MFA 都保留浏览器证明，永久身份变更只在完整认证后提交。

## Test matrix

- Domain：全部允许转换、非法跨 context、terminal replay、revision conflict、attempt 边界、整数饱和、过期/cancel 优先级。
- Repository/integration：条件消费单次成功、并发 loser、失败不发 session、策略热更新、过期 cleanup。
- Passkey once-state：`auth_once_states` 唯一 key、单次消费 CAS、TTL、registration/login kind 隔离。
- Frontend：唯一顶层 flow、URL 恢复优先于 bootstrap、provider 部分失败、stale generation、恶意 return path、TTL 上限、未知/重复 method、query cleanup。

## Schema boundary

当前 typed 表已经保存各自需要的安全 payload，并通过 `consumed_at`、`expires_at`、attempt 或 status 提供权威生命周期。共享 snapshot 从这些字段派生，不复制一套 `state` 列形成双重事实源。只有某个 flow 确实需要跨请求多阶段 CAS，且现有条件字段不能表达 revision 时，才为该 typed 表增加 revision；不建立万能 auth JSON 表。
