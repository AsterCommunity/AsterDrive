# 外部认证模块

外部认证把外部身份提供商的授权结果映射到 AsterDrive 本地用户。它不是独立账号系统，而是登录第一因子的一种来源；回调成功后仍会进入本地用户状态、MFA、注册开关、邮箱策略和审计流程。

通用 provider driver、descriptor、registry、OIDC / OAuth2 协议实现和规范化工具已经迁到 `aster_forge_external_auth`。AsterDrive 不再维护 `src/external_auth/*` 平行实现；产品仓库只保留 provider 持久化、登录 flow、身份绑定、本地账号解析、MFA / Cookie 收口、邮件补验和审计。

## 代码结构

| 层 | 主要文件 | 职责 |
| --- | --- | --- |
| 路由 | `src/api/routes/auth/external_auth.rs` | 匿名 provider 列表、登录发起、回调、邮箱补验、绑定页与用户解绑 |
| 管理路由 | `src/api/routes/admin/external_auth.rs` | provider kind、provider CRUD、草稿测试、已保存 provider 测试 |
| 服务聚合 | `src/services/auth/external/mod.rs` | Drive DTO、常量和产品服务导出；复用 Forge profile / provider 类型 |
| Provider 管理 | `src/services/auth/external/providers.rs` | provider 创建、更新、列表、测试、删除权限复核、driver descriptor 映射 |
| Provider 秘密 | `src/services/auth/external/provider_config.rs`、`crates/aster_drive_migration/src/provider_secrets.rs` | `client_secret` 以 `auth.mfa_secret_key` 按暴露用途和 provider id 绑定封存；只在构建 driver 配置时解密 |
| 登录流程 | `src/services/auth/external/login.rs` | 发起登录、消费回调 flow、driver 调用与结果映射 |
| 账号解析与待绑定流程 | Forge `aster_forge_auth::external::sign_in::ExternalFlows`（Drive 通过 `kernel.external()` 调用） | 身份匹配、邮箱证明判断、邮件补验/绑定意图、自动创建、账号策略（允许域名、注册开关） |
| 邮箱补验 | `src/services/auth/external/verification.rs` | 触发 Forge pending flow 的邮件补验步骤、确认后继续登录 |
| 绑定页与身份列表 | `src/services/auth/external/link_page.rs`、`links.rs` | 已登录账号读取/确认/拒绝待绑定身份，列出与解绑外部身份 |
| Driver trait / descriptor / registry | `aster_forge_external_auth` | provider 统一接口、`default_registry()`、kind descriptor 和通用 normalization |
| OIDC / Generic OAuth2 driver | `aster_forge_external_auth` | discovery、PKCE、nonce、ID Token 校验、token exchange 和 UserInfo claim 映射 |
| GitHub / QQ / Google / Microsoft driver | `aster_forge_external_auth` | 专用 endpoint、provider-specific claim / issuer 语义和测试能力 |
| Drive provider adapter | `src/services/auth/external/providers.rs` | DB model 与 Forge `ExternalAuthProviderConfig` 互转、options 兼容、secret redaction 和管理端响应 |

持久化拆分为 Drive 自有与 Forge 所有：

- Drive：`external_auth_providers`（由 `m20260517_000001_add_external_auth.rs` 创建）
- Forge：`aster_forge_external_auth_identities`、`aster_forge_external_auth_login_flows`、`aster_forge_external_auth_pending_flows`
- 升级时旧 `external_auth_identities` 被导入后删除，旧 `external_auth_login_flows` / `external_auth_email_verification_flows` 整表丢弃

临时登录 flow 的 TTL 是 600 秒；pending flow（邮箱补验/绑定）默认 900 秒、上限 3600 秒；浏览器登录 Cookie 最长 70 分钟。过期清理由 Forge 的 `com.astercosm.forge.auth.external.upkeep` 计划任务执行。

## Provider options 持久化

`external_auth_providers` 表当前有 `options` JSON 文本列，用于保存 provider kind 专用配置。服务端用强类型 `ExternalAuthProviderOptions` 读写这个 JSON；已保存的 JSON 损坏或结构非法时解析失败（fail-fast），该 provider 的登录会失败，直到管理员重新保存正确的 options。

当前只有 Microsoft 使用 provider options：

```json
{
  "microsoft": {
    "tenant": "organizations"
  }
}
```

注意点：

- Microsoft provider 创建、更新和草稿测试时，租户应通过 `options.microsoft.tenant` 传入
- `tenant` 支持 `common`、`organizations`、`consumers` 或具体 tenant UUID；空值会规范化为 `common`
- 管理端读取 provider 详情时会返回规范化后的 `options`
- Microsoft 旧数据如果只存了 `issuer_url`，迁移会尽量反推出 tenant 并回填到 `options`
- 非 Microsoft provider 带 `options.microsoft` 会被服务端拒绝
- 专用 provider 的固定 endpoint 不应通过 `issuer_url`、`authorization_url`、`token_url` 或 `userinfo_url` 覆盖

测试也遵守固定 endpoint 契约。Drive 的登录与连接测试 service 显式接收 Forge registry，HTTP adapter 从当前 App 的 `web::Data<ExternalAuthProviderRegistry>` 获取依赖，未注册时使用 Forge 默认 registry。测试 App 可注入独立 registry，让 driver 返回规范化 profile 或交换失败；不修改全局 registry，也不复制供应商协议实现。供应商 endpoint、issuer、原始 claim 与响应解析由 Forge 测试，Drive 验证身份绑定、邮箱策略、浏览器绑定及 session。Google 草稿连接测试同样拒绝自定义 issuer，拒绝发生在调用 driver 之前。

## Provider descriptor

每个 Forge driver 通过 `ExternalAuthProviderDescriptor` 暴露能力。Drive 的 `src/services/auth/external/providers.rs` 从 `default_registry()` 读取 descriptor，再由管理端 `GET /admin/external-auth/provider-kinds` 返回给前端。前端据此决定字段是否必填、是否显示手动 endpoint、默认 scope 和 claim 区域。

当前内置 kind：

| kind | protocol | 默认 scope | endpoint 来源 |
| --- | --- | --- | --- |
| `oidc` | `oidc` | `openid email profile` | `issuer_url` discovery |
| `generic_oauth2` | `oauth2` | `openid email profile` | 管理员手动填写 authorization / token / userinfo URL |
| `github` | `oauth2` | `read:user user:email` | GitHub 固定 authorization / token / user / user emails URL |
| `qq` | `oauth2` | `get_user_info` | QQ 固定 authorization / token / openid / get_user_info URL |
| `google` | `oidc` | `openid profile email` | Google Accounts 固定 issuer / discovery |
| `microsoft` | `oidc` | `openid profile email` | Microsoft tenant 派生 issuer / discovery |

新增通用 provider kind 时，应先在 AsterForge 实现 driver 和 descriptor，再升级 AsterDrive 依赖并补产品持久化 / UI 适配；不要在 Drive 前端写死能力。仅属于 AsterDrive 账号策略的规则应留在 `src/services/auth/external/`，不要反塞进通用 driver。

## 登录流程

1. 登录页调用 `GET /auth/external-auth/providers`，只拿启用 provider 的公开摘要。
2. 前端调用 `POST /auth/external-auth/{kind}/{provider}/start`，可传 `return_path`。
3. 服务端规范化 provider key，加载 provider，计算 callback redirect URI。
4. Driver 生成授权 URL、state、PKCE verifier；OIDC 还会生成 nonce。
5. 服务端把 state hash、浏览器绑定 hash、nonce、PKCE verifier、redirect URI 和 return path 写入 Forge 的 `aster_forge_external_auth_login_flows`，并设置 `[__Host-]drive-external-sign-in-<suffix>` HttpOnly Cookie。
6. 用户在身份提供商授权后回调 login flow 开始时快照的 `redirect_uri`。统一路由从已校验并原子消费的 flow 解析 `provider_id`；只有兼容旧 URI `/auth/external-auth/{kind}/{provider}/callback` 才额外校验 URL 中的 kind/provider。旧 URI 仅在迁移期保留，TODO：1.0.0 删除。
7. 服务端按 state hash 原子消费 flow；legacy 回调额外校验 URL 中的 kind/provider，一致后调用 driver exchange，统一回调则直接使用 flow 中的 provider 调用 driver。
8. Driver 返回 `ExternalAuthProfile`，Forge `ExternalFlows` 按 `identity_namespace + subject` 判定：已有绑定直接登录；邮箱被本地账号占用进入 `SignInToLink`（登录后绑定页）；邮箱未被 provider 证明进入 `VerificationRequired`（邮件补验）；否则按 `auto_provision_enabled` 立即创建或补验后创建。
9. 需要创建或登录时由 Drive 的 `local::complete_first_factor` 复用本地登录/MFA 策略；需要 MFA 时写入 `[__Host-]drive-pending-sign-in-<id>` Cookie 并重定向到登录页继续 challenge。
10. 不需要 MFA 时写 Cookie 并重定向。

回调错误不会直接输出 JSON，而是重定向回登录页，并记录 `external auth callback failed` warn 日志。

## OIDC driver

`oidc` 由 `aster_forge_external_auth` 的 OIDC driver 实现，底层使用 `openidconnect` crate：

- `issuer_url` 必填
- authorization endpoint、token endpoint、JWKS 从 discovery 获取
- 授权码流程使用 PKCE S256
- 生成并校验 nonce
- token response 必须包含 ID Token
- 使用 ID Token verifier 校验 claims
- `identity_namespace` 来自 ID Token issuer，必须等于 provider `issuer_url`
- subject 来自 ID Token subject
- email、email_verified、name、preferred_username 从 ID Token claims 读取

OIDC scope 保存时会自动保证 `openid` 存在。driver 发起授权请求时会跳过手动添加 `openid`，因为 `openidconnect` 的 authentication flow 会处理这个基础 scope。

## Generic OAuth2 driver

`generic_oauth2` 面向只有 OAuth2 authorization-code + UserInfo 的 provider：

- `authorization_url`、`token_url`、`userinfo_url` 必填
- `issuer_url` 可选；存在时作为 `identity_namespace`
- 未配置 `issuer_url` 时，`identity_namespace` 使用 authorization URL 的 origin
- 授权码流程使用 PKCE S256
- 回调后先换 access token，再用 Bearer token 请求 UserInfo JSON
- 不做 discovery、JWKS、ID Token 或 nonce 校验

UserInfo claim 默认：

| 字段 | 默认 claim | 备注 |
| --- | --- | --- |
| `subject` | `sub`，缺失时回退 `id` | 必填 |
| `email` | `email` | 存在时必须通过本地邮箱格式校验 |
| `email_verified` | `email_verified` | 缺失时为 `false` |
| `display_name` | `name` | 会清理控制字符并截断 |
| `preferred_username` | `preferred_username` | 会清理控制字符并截断 |

自定义 claim 支持顶层 key、点路径和 JSON Pointer，例如 `email`、`user.email`、`/user/email`。

## GitHub driver

`github` 是专用 provider kind，wire value 固定为 `github`，不要使用 Rust enum 派生出来的 `git_hub`。它采用 storage driver 中 S3-compatible / Tencent COS 类似的模式：复用通用 OAuth2 driver 的授权发起、token exchange、UserInfo 读取和 claim 映射，再覆盖 GitHub 固定配置和邮箱语义。

固定行为：

- protocol 是 `oauth2`
- authorization URL 固定为 `https://github.com/login/oauth/authorize`
- token URL 固定为 `https://github.com/login/oauth/access_token`
- userinfo URL 固定为 `https://api.github.com/user`
- user emails URL 从 userinfo URL 派生为 `/user/emails`
- 默认 scope 是 `read:user user:email`
- subject 从 `/user.id` 读取
- username 从 `/user.login` 读取
- display name 从 `/user.name` 读取
- 不信任 `/user.email`
- 只接受 `/user/emails` 中 `primary=true` 且 `verified=true` 的邮箱

如果 GitHub 没有返回已验证主邮箱，driver 返回的 `email=None`、`email_verified=false`；Forge 将未受证明的邮箱固定送入邮件补验流程，不会用本地邮箱替代 GitHub 的验证语义直接登录。

前端后台对 GitHub 做了特异性 UI：

- 创建 / 编辑时展示固定端点说明，不展示可编辑 endpoint 字段
- 规则面板展示固定 claim，不展示可编辑 claim mapping
- 默认图标使用 `/static/external-auth/github-logo.svg`
- 登录入口、后台列表和 `settings/security` 外部身份列表都会优先显示后台配置的 icon，失败后回退到 provider kind 默认 icon

## Google driver

`google` 是专用 provider kind，wire value 固定为 `google`。它采用和 GitHub provider 类似的“专用封装 + 通用 driver”模式，但底层复用的是 OIDC driver，而不是 OAuth2 driver。

固定行为：

- protocol 是 `oidc`
- issuer 默认固定为 `https://accounts.google.com`
- discovery 固定来自 `https://accounts.google.com/.well-known/openid-configuration`
- 默认 scope 是 `openid profile email`
- subject 固定使用 ID Token `sub`
- display name 固定使用 ID Token `name`
- email 固定使用 ID Token `email`
- email verified 固定使用 ID Token `email_verified`
- avatar URL claim 预设为 ID Token `picture`
- authorization / token / userinfo 手动 endpoint 不支持

Google 专用 provider 固定使用正式 issuer，连接测试也不接受 loopback issuer 覆盖；集成测试通过 App 独立的 registry 注入规范化 profile。外部身份绑定必须依赖稳定的 `sub`，不要把 email 作为主键。Google API / Google Drive 授权属于独立的资源访问能力，不混进登录 provider 默认 scope。

前端后台对 Google 做了特异性 UI：

- 创建 / 编辑时展示固定 issuer 和 discovery，不展示可编辑 issuer / endpoint 字段
- 规则面板展示固定 claim，不展示可编辑 claim mapping
- 默认图标使用 `/static/external-auth/google-logo.svg`
- 登录入口、后台列表和 `settings/security` 外部身份列表都会优先显示后台配置的 icon，失败后回退到 provider kind 默认 icon

## Microsoft driver

`microsoft` 是专用 provider kind，wire value 固定为 `microsoft`。它按 OIDC 登录实现，底层复用通用 OIDC driver 的授权发起、discovery、PKCE、nonce 和 ID Token 校验，但为 Microsoft identity platform 补充 tenant / issuer 语义。

固定行为：

- protocol 是 `oidc`
- 默认 tenant 是 `common`
- tenant 可填具体 tenant ID、`common`、`organizations` 或 `consumers`
- issuer 规范化为 `https://login.microsoftonline.com/{tenant}/v2.0`
- discovery 固定为 `https://login.microsoftonline.com/{tenant}/v2.0/.well-known/openid-configuration`，不要用 URL join 误退到 v1 metadata
- 默认 scope 是 `openid profile email`
- subject 固定使用 ID Token `sub`
- display name 固定使用 ID Token `name`
- email 固定使用 ID Token `email`
- 不声明 `email_verified`，也不把 `email` 当 GitHub 式已验证主邮箱
- authorization / token / userinfo 手动 endpoint 不支持

Microsoft 多租户入口的 v2 discovery issuer 可能包含 tenant 模板，而真实 ID Token issuer 会落到具体 tenant。Microsoft driver 的 callback exchange 会复用 `openidconnect` 做签名、audience、nonce、过期时间等校验，同时对 issuer 做 Microsoft 专用校验：具体 tenant 要求 issuer 精确匹配；`common` 接受组织和个人账号租户；`organizations` 不接受 Microsoft Account 固定租户；`consumers` 只接受 Microsoft Account 固定租户 `9188040d-6c67-4c5b-b112-36a304b66dad`。

Microsoft App Registration 侧应添加 Web redirect URI，因为 AsterDrive 后端执行 authorization code token exchange。不能把 callback URL 配到 Public client/native 平台后再发送 Client Secret，否则会触发 `AADSTS90023`。Client Secret 必须保存 Azure / Entra 创建 secret 时显示的 `Value`，不是 `Secret ID`；`AADSTS7000215` 通常就是填错了这个值。

Microsoft 的邮箱 claim 可能缺失，且不应默认视为已验证邮箱。无法直接解析本地账号时，登录服务继续走邮箱补验 / 登录后绑定流程。

前端后台对 Microsoft 做了特异性 UI：

- 创建 / 编辑时展示 tenant 输入和派生 issuer / discovery，不展示可编辑 issuer / endpoint 字段
- 规则面板展示固定 claim，不展示可编辑 claim mapping
- 默认图标使用 `/static/external-auth/microsoft-logo.svg`
- 登录入口、后台列表和 `settings/security` 外部身份列表都会优先显示后台配置的 icon，失败后回退到 provider kind 默认 icon

## QQ driver

`qq` 是 QQ 互联 OAuth2 专用 provider kind，wire value 固定为 `qq`。它不能复用 Generic OAuth2 的“POST token -> Bearer UserInfo -> 直接读 subject/email”模型，因为 QQ 需要先拿 access token，再请求 `/oauth2.0/me` 获取 `openid`，最后用 `access_token`、`oauth_consumer_key` 和 `openid` 请求 `get_user_info`。

固定行为：

- protocol 是 `oauth2`
- authorization URL 固定为 `https://graph.qq.com/oauth2.0/authorize`
- token URL 固定为 `https://graph.qq.com/oauth2.0/token`
- openid URL 固定为 `https://graph.qq.com/oauth2.0/me`
- userinfo URL 固定为 `https://graph.qq.com/user/get_user_info`
- 默认 scope 是 `get_user_info`
- token exchange 按 QQ 文档使用 GET，并显式带 `fmt=json`
- openid 请求显式带 `fmt=json`，避免 QQ 默认 JSONP
- subject 固定使用 `openid`
- identity namespace 使用 `qq:{client_id}`，避免不同 QQ App ID 的 openid 混用
- display name 使用 `get_user_info.nickname`
- 不返回 email，也不声明 `email_verified`

QQ 回调缺邮箱时走现有缺邮箱分支：先尝试已有外部身份绑定；未绑定时进入邮件补验 / 登录后绑定流程。QQ provider 不应触发按已验证邮箱自动关联。

前端后台对 QQ 做了特异性 UI：

- 创建 / 编辑时展示固定授权、Token、OpenID 和 get_user_info endpoint，不展示可编辑 endpoint 字段
- 规则面板展示固定 claim，不展示可编辑 claim mapping
- 默认图标使用 `/static/external-auth/qq-logo.svg`
- 登录入口、后台列表和 `settings/security` 外部身份列表都会优先显示后台配置的 icon，失败后回退到 provider kind 默认 icon

## Provider 应用申请入口

面向部署者的配置文档需要说明每类 provider 在哪里申请应用 / Client ID：

- OIDC / Generic OAuth2：对应 IdP 管理后台的 Applications / Clients 页面，例如 Logto、Authentik、Keycloak、Zitadel。
- Logto 示例：Logto Cloud Console <https://cloud.logto.io/>；自托管为 `https://<logto-host>/console`。
- GitHub：个人账号 <https://github.com/settings/developers>；组织为 `https://github.com/organizations/{org}/settings/applications`。
- QQ：QQ 互联管理中心 <https://connect.qq.com/manage.html>，创建网站应用后登记 AsterDrive callback URL。
- Google：Google Cloud Console Credentials <https://console.cloud.google.com/apis/credentials>，创建 OAuth client ID -> 选择 Web 应用 -> 在 Authorized redirect URIs 中添加 AsterDrive callback URL；创建后复制 client secret 的 `Value`。
- Microsoft：Microsoft Entra admin center <https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade> 或 Azure portal <https://portal.azure.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade>，App registrations 创建应用 -> Authentication -> Add a platform -> Web -> 在 Redirect URI 填入 AsterDrive callback URL；在 Certificates & secrets 创建 client secret 后复制 `Value`。

新 provider 默认使用 `/api/v1/auth/external-auth/callback`。升级已有 provider 时保持 legacy 模式；管理员应先在第三方控制台同时登记统一 URI 和旧 URI，再显式切换模式。旧 URI 兼容计划在 1.0.0 删除。

## Token exchange 约束

Generic OAuth2 的 token exchange 只能请求一次。authorization code 是一次性凭据，不能先试 `client_secret_basic` 失败后再用同一个 code 试 `client_secret_post`。

当前行为：

- 有 `client_secret`：只使用 `client_secret_post`
- 无 `client_secret`：只按 public client 发送 `client_id`
- 失败时返回这一次请求的错误，不做 fallback retry

如果要支持 `client_secret_basic`，应新增 provider 级显式配置，例如 `client_auth_method`，并在创建 / 更新 / 前端表单 / OpenAPI / 测试中一起落地。不要恢复“探测式重试”。

## URL、scope 和 secret 规范化

规范化在 `src/services/auth/external/normalize.rs`：

- provider key 只允许小写字母、数字、短横线，长度 2-64
- provider endpoint 必须是 HTTPS，localhost / loopback HTTP 例外
- URL 不允许 fragment
- icon URL 可以是根相对路径或 HTTPS URL，localhost HTTP 例外
- Client Secret 创建时空字符串视为未配置；更新时 `***REDACTED***` 表示保留旧值
- scope 去重、去空项，单个 scope 最长 128 字节且不能有控制字符
- OIDC scope 会自动补 `openid`

Generic OAuth2 默认 scope 也是 `openid email profile`，但不会在更新时额外强制补 `openid`；它使用 driver descriptor 的默认值处理空 scope。

## 账号解析策略

账号解析与待处理流程由 Forge `aster_forge_auth::external::sign_in::ExternalFlows` 执行；Drive 的 `hooks.rs` 提供 provider 策略（启用状态、允许域名、注册开关、邮件可用性、`auto_provision_enabled` 对应的账号创建时机）：

1. provider 交换返回后重读 writer 配置。交换期间配置发生变化时要求重新登录，不能混用两份配置。
2. 允许的邮箱域名同时约束新身份和已有绑定的登录；不在允许列表中的邮箱被拒绝。
3. 按 `identity_namespace + subject` 匹配已有绑定，身份本身不随邮箱变化重新创建；已有绑定登录前仍执行当前策略。
4. 新身份的邮箱未被 provider 证明（缺失、未验证或 provider 不提供验证语义，例如 QQ / Microsoft）时固定生成邮件补验 pending flow；没有可用邮件或注册关闭时拒绝。
5. provider 报出的邮箱已被本地账号占用时固定生成 `SignInToLink` pending flow，用户必须先登录该本地账号再在绑定页手动确认；不会按邮箱自动关联，也没有密码绑定接口。
6. 没有占用且邮箱已受证明时，`auto_provision_enabled = true` 立即创建本地账号，`false` 在邮件补验后创建；创建仍遵循注册开关、邮箱和域名规则。邮件投递未配置时，`false` 按立即创建处理（补验邮件永远发不出去）；未受证明的地址仍由 Forge 以 `mail.not_configured` 拒绝，不创建 pending flow。
7. 需要 MFA 时先完成第二因子再签发 session。若事务执行期间目标用户或 identity 已由另一请求创建，当前补验流程失败并要求重新登录，不转为未经完整认证的已有账号关联。

provider 表不再保存 `require_email_verified` 或 `auto_link_verified_email_enabled`（`m20261229_000001_external_auth_provider_policy` 删除这两列并新增 `authoritative_domains` 与 `trusted_tenant`）：Forge 的登录内核按邮箱声明与权威域名判断担保程度、从不按邮箱自动关联已有账号。Drive 的 `hooks.rs` 把这两列填入 `ProviderPolicy`：权威域名内 provider 已核实的地址算作权威（新建账号直接处于已证明状态）；`trusted_tenant` 只能是 Microsoft provider 配置的单一租户 UUID，保存时经 Forge `microsoft::trusted_tenant` 校验，运行时若已不匹配则记录警告并按 `None` 处理（fail closed）。未配置权威域名/受信任租户时只有 provider 返回的已核实声明能证明邮箱（Microsoft / QQ 除外），其余地址进入邮件补验。自动创建用户时，Forge 创建的账号不设本地密码：外部 provider 继续是其登录方式，Drive 默认不强制其设置本地密码（`FlowPolicy::with_external_password_change(PasswordChangeDue::Waived)`）。用户可在 `设置 -> 安全` 中不填当前密码直接设置首个本地密码（由近期登录证明）；`auth_external_first_password_required`（默认 `false`）是可选的运维开关，开启后新创建的外部账号在首次登录时需设置本地密码（`PasswordChangeDue::Required`）。`GET /auth/me` 返回 `has_password`，设置页据此在无本地密码时渲染首次设密表单而不是要求输入当前密码。

## 浏览器绑定、MFA 与升级

外部登录的 browser binding 由每次登录一个的 `[__Host-]drive-external-sign-in-<suffix>` HttpOnly Cookie（`SameSite=Lax`、`Path=/`、HTTPS 下带 `__Host-` 和 `Secure`，最长 70 分钟）承载，只在数据库保存对应的 hash。URL 中的 state、pending token 或邮箱确认 token 不替代浏览器证明；邮箱链接应在发起外部登录的浏览器中打开，在其他浏览器打开不会创建关联、签发 session 或消费原浏览器的有效流程。

需要 MFA 时，pending sign-in 使用 `[__Host-]drive-pending-sign-in-<id>` HttpOnly Cookie（5 分钟），与普通本地登录共用 Forge pending sign-in 和第二因子预算/锁顺序。放弃 MFA 不改变身份关联；最终关联再次检查账号 generation、状态、provider 和允许邮箱域名，绑定、flow 消费、因子消费、必要审计及 session 写入共同提交或回滚。

升级会丢弃旧的外部登录与邮箱补验 flow 表；升级前未完成的外部登录、邮箱补验和绑定流程都需要用户重新发起。旧的 `aster_external_recovery_*` / `aster_mfa_binding_*` Cookie 不再被读取。全部认证 writer 应完成升级后再验收新契约，不能用新旧版本混跑宣称边界已经生效。

## Provider 客户端密钥存储

`external_auth_providers.sealed_client_secret` 保存 provider 的 `client_secret` 密文；旧明文列 `client_secret` 已由 `m20261231_000001_seal_external_auth_client_secrets` 移除。封存使用 Forge `SecretSealer`，`SecretContext` 为 `com.astercosm.drive.external-auth/client-secret/v1`，AAD 为 `external_auth_providers:{provider_id}`，主密钥是 `auth.mfa_secret_key`；创建先插入行再按 id 写入密文，更新按 keep / clear / replace 修改密文，读取详情只返回 `client_secret: "***REDACTED***"`（已配置时）和 `client_secret_configured`，明文只在构建 driver 配置时打开一次。

迁移在迁移锁内逐个封存非空明文值后删除明文列；缺少 `auth.mfa_secret_key` 时拒绝迁移并保留明文列等待重试，已有密文的行不会重复封存，迁移不可回滚（`down` 拒绝）。更换或丢失主密钥后，运行时打开密文会返回配置错误并指出 `auth.mfa_secret_key` 与 provider id，不会回显密文；恢复原密钥或由管理员重新填写密钥即可。

删除 provider 时，服务在锁住调用者的 live session 后于同一事务重新读取实时账号角色，确认仍是管理员后才执行 Forge 的删除（包括最后一个可用外部登录 provider 保护）；请求开始时通过路由守卫的管理员快照不足以授权删除。

## API 文档入口

- 管理端 provider API：[管理 API：外部认证提供商](../api/admin.md#外部认证提供商)
- 登录端外部认证 API：[认证 API：外部认证](../api/auth.md#外部认证)
- 面向部署者的配置说明：[外部认证](https://drive.docs.astercosm.com/reference/config/external-auth/)

## 测试

重点测试：

- `cargo nextest run --test auth oauth2::`
- `cargo nextest run --test auth oidc::`
- `cargo nextest run --test auth provider_boundary::`
- `cargo nextest run --lib services::auth::external::providers`
- `cargo clippy --lib --tests -- -D warnings`

相关 mock 在 `tests/external_auth/oauth2/mock.rs`。前端 provider kind、默认 scope、表单和陈旧请求保护相关测试在：

- `frontend-panel/src/pages/admin/AdminExternalAuthPage.test.tsx`
- `frontend-panel/src/components/admin/admin-external-auth-page/*.test.tsx`

改 driver 行为时至少跑后端 OAuth2 / OIDC 相关测试；改管理端 UI 时跑上述前端测试和 `bun run check`。
GitHub 相关边界要覆盖 `/user/emails` 成功、无已验证主邮箱（进入邮件补验）、`/user.email` 不能绕过、非法邮箱和 emails API 失败。
Google 相关边界要覆盖 descriptor 默认值、固定 discovery / issuer、`sub` 作为稳定身份、邮箱变化不新建身份、`email_verified=false`、缺失、非布尔值不能绕过验证。
Microsoft 相关边界要覆盖 descriptor 默认值、tenant / issuer 规范化、多租户 issuer 校验、具体 tenant issuer 精确匹配，以及邮箱缺失进入本地邮箱补验流程。

## 安全边界

- 外部登录统一回调（`/api/v1/auth/external-auth/callback`）不检查 RFC 9207 的 `iss` 回调参数，也不根据回调本身推断是哪个 provider 应答。统一回调只接受服务端创建、由 state 哈希与浏览器绑定原子消费的登录 flow，provider 从该 flow 读取；仅迁移期保留的 legacy 回调额外要求 URL 中的 kind/provider 与 flow 一致。
- provider 只能由管理员配置，因此“回调由另一个已配置 provider 应答”按部署配置问题处理，不在每次回调上做跨 provider 的 `iss` 交叉校验。若未来允许非管理员添加 provider，需要重新评估这个边界。
- 这与 provider 自身的 token 校验不是同一层：OIDC / Microsoft driver 仍在 code exchange 时校验 ID Token 的 issuer、audience、nonce 等声明；generic OAuth2 只消费 access token + UserInfo（见已知限制）。

## 已知限制

- Generic OAuth2 当前没有显式 client auth method 配置，只支持 public client 和 `client_secret_post`。
- Generic OAuth2 不校验 ID Token，因为它只消费 access token + UserInfo。
- `groups_claim` 和 `avatar_url_claim` 已进入 provider 配置模型，但当前登录解析只落地身份、邮箱、显示名和用户名快照。
