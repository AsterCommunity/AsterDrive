# 认证 API

以下路径都相对于 `/api/v1`。

## 一览

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `POST` | `/auth/check` | 返回公开 setup 状态、是否已有用户、是否允许公开注册 |
| `POST` | `/auth/setup` | 初始化系统并创建首个管理员 |
| `POST` | `/auth/register` | 系统初始化后注册普通用户 |
| `POST` | `/auth/register/resend` | 重发注册激活邮件 |
| `GET` | `/auth/invitations/{token}` | 校验用户邀请并读取邮箱、过期时间 |
| `POST` | `/auth/invitations/{token}/accept` | 接受邀请并创建普通用户 |
| `POST` | `/auth/register/activate` | 用邮件链接 token 与密码激活自助注册账号 |
| `POST` | `/auth/password/reset/request` | 请求密码重置邮件 |
| `POST` | `/auth/password/reset/confirm` | 使用 token 完成密码重置 |
| `POST` | `/auth/login` | 登录并写入认证 Cookie |
| `POST` | `/auth/mfa/challenge/verify` | 完成 MFA 二次验证并写入认证 Cookie |
| `POST` | `/auth/mfa/challenge/email-code/send` | 为当前 MFA 登录 flow 发送邮箱验证码 |
| `POST` | `/auth/passkeys/login/start` | 发起 WebAuthn Passkey 登录挑战 |
| `POST` | `/auth/passkeys/login/finish` | 完成 Passkey 登录并写入认证 Cookie |
| `GET` | `/auth/external-auth/providers` | 列出匿名态可用的外部认证提供商 |
| `POST` | `/auth/external-auth/{kind}/{provider}/start` | 发起外部认证登录 |
| `GET` | `/auth/external-auth/callback` | 统一外部认证回调入口 |
| `GET` | `/auth/external-auth/{kind}/{provider}/callback` | 兼容旧版外部认证回调入口（TODO：1.0.0 删除） |
| `POST` | `/auth/external-auth/email-verification/start` | 为外部认证补验邮箱发送邮件 |
| `POST` | `/auth/external-auth/email-verification/confirm` | 完成外部认证邮箱补验并重定向前端 |
| `GET` | `/auth/external-auth/link` | 读取已登录账号待确认的外部身份绑定信息 |
| `POST` | `/auth/external-auth/link` | 把待绑定外部身份关联到当前登录账号 |
| `POST` | `/auth/external-auth/link/decline` | 拒绝待绑定外部身份 |
| `POST` | `/auth/refresh` | 使用 refresh Cookie 轮换 access/refresh token |
| `POST` | `/auth/logout` | 清除认证 Cookie |
| `POST` | `/auth/access-review/finish` | 完成密码重置触发的访问检查并续期当前会话 |
| `POST` | `/auth/reverify` | 使用密码或 TOTP 验证码确认最近登录并续期当前会话 |
| `POST` | `/auth/reverify/passkey/start` | 发起 Passkey 最近登录确认挑战 |
| `POST` | `/auth/reverify/passkey/finish` | 完成 Passkey 最近登录确认 |
| `GET` | `/auth/me` | 读取当前登录用户信息 |
| `GET` | `/auth/sessions` | 列出当前用户的活跃登录会话 |
| `DELETE` | `/auth/sessions/others` | 吊销除当前 refresh session 外的其他会话 |
| `DELETE` | `/auth/sessions/{id}` | 吊销指定登录会话 |
| `PUT` | `/auth/password` | 修改当前用户密码 |
| `GET` | `/auth/mfa` | 读取当前用户 MFA 状态 |
| `POST` | `/auth/mfa/totp/setup/start` | 发起 TOTP MFA 设置流程 |
| `POST` | `/auth/mfa/totp/setup/finish` | 校验 TOTP 并启用 MFA |
| `DELETE` | `/auth/mfa/factors/{id}` | 删除当前用户 MFA 因子 |
| `POST` | `/auth/mfa/recovery-codes/regenerate` | 重新生成 MFA 恢复码 |
| `GET` | `/auth/passkeys` | 列出当前用户已注册的 Passkey |
| `POST` | `/auth/passkeys/register/start` | 发起 Passkey 注册挑战 |
| `POST` | `/auth/passkeys/register/finish` | 完成 Passkey 注册 |
| `PATCH` | `/auth/passkeys/{id}` | 重命名 Passkey |
| `DELETE` | `/auth/passkeys/{id}` | 删除 Passkey |
| `GET` | `/auth/external-auth/links` | 列出当前用户绑定的外部认证身份 |
| `DELETE` | `/auth/external-auth/links/{id}` | 解绑外部认证身份 |
| `POST` | `/auth/email/change` | 请求变更当前登录用户邮箱 |
| `POST` | `/auth/email/change/resend` | 重发邮箱变更确认邮件 |
| `POST` | `/auth/email/change/confirm` | 用邮件链接 token 确认待处理的邮箱变更 |
| `PATCH` | `/auth/preferences` | 更新当前用户偏好设置 |
| `PATCH` | `/auth/profile` | 更新当前用户资料 |
| `POST` | `/auth/profile/avatar/upload` | 上传头像图片 |
| `PUT` | `/auth/profile/avatar/source` | 切换头像来源 |
| `GET` | `/auth/events/storage` | 订阅当前用户可见工作空间的存储变更事件 |
| `GET` | `/auth/profile/avatar/{size}` | 读取当前用户已上传头像 |

## 初始化与注册

- `POST /auth/check`：返回 `setup_state`、`has_users`、`allow_user_registration`、`passkey_login_enabled` 和 `password_login_enabled`；只公开系统级状态，不会暴露特定账号是否存在。`setup_state` 取值为：
  - `needs_admin`：数据库中还没有用户，只开放首个管理员 setup
  - `needs_storage`：管理员已经存在，但默认存储策略组或管理员绑定尚未完成；已有管理员可以登录并完成存储设置
  - `ready`：管理员和默认存储路由均已准备好，普通建号流程可以继续
  这条接口当前不需要请求体。
- `POST /auth/setup`：创建首个管理员的唯一入口，仅在系统还没有任何用户时可用
- `POST /auth/register`：必须在 `setup_state = "ready"` 后使用，并且只会创建普通用户；同时要求 `auth_allow_user_registration = true`，新用户默认配额来自 `default_storage_quota`
- 开启邮箱激活时，`POST /auth/register` 无论地址可用还是已属于其他账号都返回 `201` 和 `{ "email_verified": false, "requires_activation": true }`：可用地址收到激活邮件，已占用地址的主人收到注册邮箱已被占用通知，且不会为已占用地址创建账号。关闭激活时返回新建用户的资料，已占用的用户名或地址以 `auth.identifier_exists` 拒绝。
- 如果延迟邮件队列拒绝激活邮件或注册邮箱已被占用通知（邮件 worker 未运行或队列已满），注册响应保持不变，拒绝原因会以 `mail_delivery_failed` 审计事件记录模板代码和错误；系统不会声称邮件已发送，待激活账号可在邮件队列恢复后通过 `POST /auth/register/resend` 重新发送激活邮件。
- `POST /auth/register/resend`：对“尚未完成激活”的账号重发确认邮件，请求体如下：

```json
{
  "identifier": "admin@example.com"
}
```

公开请求的重发与找回流程都会做最短响应时间填充，尽量避免把账号存在性直接暴露给外部。

本地账号邮箱策略由两个运行时配置控制：

- `auth_local_email_allowlist`：允许注册 / 绑定的精确规范化邮箱地址或精确 ASCII 域名；空数组表示不启用 allowlist 限制
- `auth_local_email_blocklist`：禁止注册 / 绑定的精确规范化邮箱地址或精确 ASCII 域名；blocklist 优先于 allowlist

这两个策略只作用于本地注册和本地账号邮箱变更。国际化域名必须按 punycode 写入。它们不是 CORS 白名单，也不是外部认证 provider 的域名限制。

系统处于 `needs_admin` 或 `needs_storage` 时，`/auth/register` 固定返回 `400` 和 `validation.system_not_initialized`，不会代替 `/auth/setup` 创建管理员，也不会在默认存储路由缺失时创建普通用户。邀请接受、外部认证自动建号和管理员创建用户同样要求系统处于 `ready`。

系统初始化完成后，如果运营方关闭了 `auth_allow_user_registration`：

- `/auth/register` 会返回 `403`
- `/auth/setup` 会继续返回“系统已经初始化”

`/auth/setup` 和 `/auth/register` 的请求体相同：

```json
{
  "username": "admin",
  "email": "admin@example.com",
  "password": "password"
}
```

### 邀请注册

邀请接口是公开 auth 端点，不依赖现有登录态：

- `GET /auth/invitations/{token}` 校验 token，成功返回邀请中的 `email` 和 `expires_at`
- `POST /auth/invitations/{token}/accept` 接收下面的账号凭据，成功返回 `201` 并创建普通用户

邀请只通过邮件发往被邀请邮箱；邮件链接把凭据放在 URL fragment（`/invite#token=…`），页面把该 token 提交给上面两个接口。

```json
{
  "username": "new-user",
  "password": "password"
}
```

邮箱来自 invitation 记录，客户端不提交、也不能替换。邀请是一次性状态机：`pending` 可以被接受或撤销，过期后为 `expired`，成功接受后为 `accepted`。接受邀请会创建账号、把该邮箱标记为已验证，并记录接受审计。同一 token 不能重复创建用户。

公开邀请接口对所有失效链接（未知、过期、已撤销、已接受）统一返回 `auth.invitation_invalid`；管理员撤销非 pending 邀请时返回 `auth.invitation_expired`、`auth.invitation_revoked` 或 `auth.invitation_accepted`。前端邀请页应把这两条接口当成匿名流程，不要在 `401` 后启动普通登录态的 refresh-token 轮换。

## 登录态

`POST /auth/login` 使用下面的请求体：

```json
{
  "identifier": "admin",
  "password": "password"
}
```

成功后会写入三个 Cookie，均为 `Path=/`、`SameSite=Lax`：

- `drive-access`（HttpOnly）
- `drive-refresh`（HttpOnly）
- `drive-csrf`（页面脚本可读，不安全请求通过 `X-CSRF-Token` 回传）

HTTPS 下名称带 `__Host-` 前缀（`__Host-drive-access`、`__Host-drive-refresh`、`__Host-drive-csrf`）并带 `Secure`。`POST /auth/check` 会按当前来源返回 `csrf_cookie_name`，面板据此读取准确的 Cookie 名。Cookie 认证的不安全请求需要可信来源和双提交 CSRF 令牌；`Authorization: Bearer` 请求不校验 CSRF，令牌直接放在 JSON 响应体中返回。

相关接口：

- `POST /auth/refresh`：只读取 refresh Cookie，原子轮换令牌并写回新的 access/refresh/CSRF Cookie。轮换后 10 秒宽限期内再次使用上一枚 refresh token 会返回当前令牌对；超过宽限期或使用更早的 token 只吊销当前会话（`auth.refresh_token_reuse_detected`）。响应体与登录一样带有 `status`（`authenticated`、`password_change_required` 或 `access_review_required`）。
- `POST /auth/logout`：清除认证 Cookie，并按 access Cookie 定位并吊销会话；access 已过期时由 refresh Cookie 定位
- `GET /auth/me`：既支持 Cookie，也支持 `Authorization: Bearer <jwt>`
- `GET /auth/sessions`：列出当前用户的活跃浏览器会话；按当前会话 id 标记当前会话
- `DELETE /auth/sessions/others`：吊销该账号的其他浏览器会话
- `DELETE /auth/sessions/{id}`：吊销指定会话；如果删的是当前会话，响应会同时清理认证 Cookie

未知标识符、密码错误、已禁用账号和待激活账号都返回同一个 `401 auth.credentials_failed`。服务端先校验密码（未知标识符校验 dummy hash），再判断账号状态，所以这四种拒绝都做一次 Argon2 校验、响应完全一致（校验耗时随存储哈希的参数而定，dummy hash 使用默认工作因子）；禁用或待激活账号即使密码正确也只得到同一个错误，响应不会暴露账号是否存在或处于什么状态。密码哈希的透明升级只在登录成功时执行。

`GET /auth/me` 始终返回账号基础字段，包括 `email_change_pending`（是否存在待确认的邮箱变更；待确认地址本身不会返回）、`session_status`（`authenticated`、`password_change_required` 或 `access_review_required`）、`has_password`（外部 provider 创建且尚未设置本地密码的账号为 `false`）、`reverify_method`（`password`、`passkey`、`totp`、`provider_only` 或 `unavailable`）、`recent_until` 和 `now`。`recent_until` 是当前会话仍算“最近登录”的截止时间；不再最近时为 `null`，客户端应把它与响应中的服务端时间 `now` 比较，而不是使用浏览器时钟。它还支持用 `fields` query 返回局部资料，例如 `GET /auth/me?fields=profile,preferences,quota,session`。支持的字段组是 `profile`、`preferences`、`quota`、`session`；不传或传空值时返回完整模型，传未知字段会返回 `400`。部分响应中的基础字段仍包含 `email_change_pending`、`session_status`、`has_password`、`reverify_method`、`recent_until` 和 `now`。

如果用户的 `must_change_password` 标记为 `true`，且 `auth_password_login_enabled` 仍然启用，成功完成登录后不会直接获得普通应用访问权限，而是返回：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "status": "password_change_required",
    "expires_in": 900
  }
}
```

登录响应、刷新响应与改密响应的 `status` 字段也使用同一组值；密码重置创建受限访问检查会话时，登录响应返回 `status: "access_review_required"`（见下文“联系方式验证与密码重置”）。

密码登录启用期间，密码登录、MFA 验证完成、Passkey 登录完成和外部认证登录完成都可能返回这个状态。响应仍会写入认证 Cookie，但 access token 只允许走强制改密流程。在 `PUT /auth/password` 成功之前，仅允许访问：

- `GET /auth/me`
- `PUT /auth/password`
- `POST /auth/logout`

其他已认证接口会返回 `403` 和 `auth.password_change_required`。用户仍处于 `must_change_password` 状态或 token 带改密 scope 时，`POST /auth/refresh` 也会被拒绝。`PUT /auth/password` 对已有本地密码的账号仍要求 `current_password`（没有本地密码的账号不传当前密码即可设置首个密码），成功后清除 `must_change_password`、轮换会话，并写入正常认证 Cookie。

如果用户启用了 TOTP，或者邮箱验证码 MFA 策略对该已验证邮箱用户可用，`POST /auth/login` 不会立即写入认证 Cookie，而是返回：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "status": "mfa_required",
    "flow_token": "mfa_xxx",
    "expires_in": 300,
    "methods": ["totp", "recovery_code", "email_code"]
  }
}
```

`flow_token` 是公开的 pending sign-in id；响应还会写入 `<prefix>-pending-sign-in-<flow_token>`（HTTPS 下带 `__Host-`）HttpOnly Cookie（5 分钟），`verify` 与 `email-code/send` 必须由同一浏览器携带这个 Cookie，服务端从 Cookie 找到并原子消费待完成登录。请求体里的 `flow_token` 字段仅为兼容保留，当前不用于查找 flow。

`methods` 是当前账号实际可用的验证方式，不是固定列表：

- `totp`：用户已启用 TOTP factor
- `recovery_code`：用户已启用 TOTP，且还有未使用的恢复码
- `email_code`：用户邮箱已验证，`auth_email_code_login_enabled = true`，且 SMTP 发信配置可用；已启用 TOTP 的账号只有在 `auth_email_code_login_allow_totp_fallback = true` 时才提供，否则只提供 `totp` 与 `recovery_code`

随后前端调用 `POST /auth/mfa/challenge/verify`（带上 pending sign-in Cookie）：

```json
{
  "flow_token": "mfa_xxx",
  "method": "totp",
  "code": "123456"
}
```

`method` 当前支持：

- `totp`
- `recovery_code`
- `email_code`

使用 `email_code` 前必须先调用 `POST /auth/mfa/challenge/email-code/send`：

```json
{
  "flow_token": "mfa_xxx"
}
```

（`flow_token` 同样可省略，实际以 pending sign-in Cookie 为准。）成功后服务端会给用户已验证邮箱发送 8 位数字验证码，并返回：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "expires_in": 300,
    "resend_after": 60
  }
}
```

邮箱验证码的最长有效期来自 `auth_email_code_login_ttl_secs`，但实际不会超过当前 MFA flow 剩余时间；重发冷却来自 `auth_email_code_login_resend_cooldown_secs`。`auth_email_code_login_allow_totp_fallback = false` 时，已启用 TOTP 的账号发送验证码返回 `401 auth.mfa_email_code_required`，邮箱验证码校验也会被拒绝。如果还没请求验证码就用 `method = "email_code"` 验证，会返回 `auth.mfa_email_code_required` 子码；验证码过期会返回 `auth.mfa_email_code_expired` 子码。

验证成功后响应形状和普通登录成功一样：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "status": "authenticated",
    "expires_in": 900
  }
}
```

同时会写入 `drive-access`、`drive-refresh` 和 CSRF Cookie。pending sign-in 默认 5 分钟过期；MFA 尝试使用账号级 GCRA 预算（`com.astercosm.drive.mfa-login`，阈值取自 `[rate_limit].auth`，默认 `seconds_per_request = 2`、`burst_size = 5`），每次验证（包括成功）消耗一次，不按 flow 重置，超限返回 `429` 和 `Retry-After`。过期、被消费、Cookie 缺失或不匹配后都必须重新完成第一因子登录。

### 最近登录确认

以下操作要求当前会话处于 Forge 的 10 分钟最近登录窗口内：请求邮箱变更（`POST /auth/email/change`）、注册 Passkey（`POST /auth/passkeys/register/finish`）以及完成外部账号关联（`POST /auth/external-auth/link`）。窗口过期或客户端不确定时，这些接口返回 `403 auth.recent_sign_in_required`；用户确认身份后，用同一会话重试原操作即可。

- `POST /auth/reverify`：请求体为 `{ "password": "..." }` 或 `{ "code": "123456" }`，二者必须且只能提供一个。未启用 TOTP 的账号用密码确认；启用 TOTP 的账号必须用 TOTP 验证码（只给密码返回 `401 auth.mfa_factor_required`）。邮箱验证码和恢复码不能用于此确认。确认成功不写 Cookie、不轮换 token，只刷新当前会话的最近登录时间；错误凭据返回 `401 auth.credentials_failed`，会话已结束返回 `401 auth.sign_in_again`，尝试过多返回 `429`。
- `POST /auth/reverify/passkey/start` 与 `POST /auth/reverify/passkey/finish`：用当前账号已注册的 Passkey（要求用户验证）确认，挑战与断言校验与 Passkey 登录共用。账号的 Passkey 若出现签名计数器回退或停滞，会记录 `user_passkey_counter_regression` 审计并返回 `401 auth.credentials_failed`。
- `reverify_method` 为 `provider_only` 时没有可用的就地因子，需要重新通过关联的外部提供商登录；为 `unavailable` 时只能重新登录。`auth.sign_in_again` 表示会话已结束或不再能完成该确认，客户端应退出当前会话并回到登录页。
- 成功确认会写入 `user_reverify` 审计记录（详情包含 `method`，Passkey 还包含 `passkey_id`）。

## Passkey 登录与管理

Passkey 使用 WebAuthn 两段式流程。所有 challenge 响应和 credential 请求体都保持 WebAuthn 原始 JSON 结构，由浏览器的 `navigator.credentials.*` 直接消费或回传。

登录流程：

- `POST /auth/passkeys/login/start`：显式登录发送 `{}`，自动填充界面发送 `{ "conditional": true }`。两者均使用可发现凭证。
- `POST /auth/passkeys/login/finish`：请求体是 `{ "flow_id": "...", "credential": { ... } }`；账号由验证通过的 Passkey 决定。成功后和密码登录一样写入 `drive-access`、`drive-refresh` 和 CSRF Cookie。断言验证失败若由签名计数器回退或停滞引起，服务端记录 `user_passkey_counter_regression` 审计（包含已存 `sign_count`、`passkey_id` 和名称，不含凭据材料），对外仍返回通用的 `401 auth.credentials_failed`。

注册和管理流程需要已登录：

- `GET /auth/passkeys`：返回当前用户的 Passkey 列表
- `POST /auth/passkeys/register/start`：请求体可传 `{ "name": "MacBook Touch ID" }`
- `POST /auth/passkeys/register/finish`：请求体是 `{ "flow_id": "...", "credential": { ... }, "name": "MacBook Touch ID" }`。完成注册要求当前会话处于最近登录窗口内，过期返回 `403 auth.recent_sign_in_required`；可先通过 `/auth/reverify` 或 `/auth/reverify/passkey/finish` 确认当前用户。
- `PATCH /auth/passkeys/{id}`：请求体是 `{ "name": "New name" }`
- `DELETE /auth/passkeys/{id}`：删除当前用户自己的 Passkey

当前 Passkey 记录保存在 `passkeys` 表，credential 以强类型包装后的 JSON 存储。服务端要求可发现凭证；不支持的 credential 会返回带 `passkey.*` 子码的校验错误。

`auth_passkey_login_enabled = false` 会关闭匿名 Passkey 登录，并让当前前端启动配置隐藏 Passkey 登录入口，但不会删除已经注册的凭证。已登录用户仍可管理自己保存的 Passkey。

`auth_password_login_enabled = false` 会在用户查询前拒绝本地密码第一因子登录，并关闭公开注册、激活重发、基于密码的邀请接受和密码重置。首次 setup、管理员设密和已登录改密仍然可用；账号、密码哈希和已有会话不会因此删除。密码第一因子的 MFA flow 在完成时会重新检查策略，`must_change_password` 也只在密码登录启用时生效。

## MFA 管理

MFA 自助管理接口都需要已登录。当前持久化因子只支持 TOTP；登录挑战允许用 TOTP、一次性恢复码或邮箱验证码完成。邮箱验证码不是持久化 factor，只在登录 flow 中按需发送并记录到 Forge verification token 存储 `aster_forge_auth_verification_tokens`。

`GET /auth/mfa` 返回当前用户 MFA 状态：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "enabled": true,
    "factors": [
      {
        "id": 7,
        "method": "totp",
        "name": "Authenticator app",
        "enabled_at": "2026-05-24T12:00:00Z",
        "last_used_at": null
      }
    ],
    "recovery_codes_remaining": 10
  }
}
```

启用 TOTP 是两段式流程：

- `POST /auth/mfa/totp/setup/start`：返回 `flow_token`、`expires_in`、Base32 `secret` 和 `otpauth_uri`
- `POST /auth/mfa/totp/setup/finish`：请求体是 `{ "flow_token": "...", "code": "123456" }`（可选 `name` 当前不改变固定名称）

每个账号只有一个 TOTP factor：`factor.id` 等于账号 id，`factor.name` 固定为 `Authenticator app`。完成设置成功后返回新 factor 和一组恢复码：

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "factor": {
      "id": 7,
      "method": "totp",
      "name": "Authenticator app",
      "enabled_at": "2026-05-24T12:00:00Z",
      "last_used_at": null
    },
    "recovery_codes": ["ABCD-EFGH-IJKL"]
  }
}
```

删除因子和重新生成恢复码都属于敏感操作，必须带一个当前有效的 TOTP 验证码：

```json
{
  "code": "123456"
}
```

`code` 只接受 TOTP 验证码，不接受恢复码。删除 TOTP factor 会删除该账号的 Forge TOTP factor、恢复码和旧版恢复码；重新生成恢复码会替换旧恢复码，旧码立即失效。

## 外部认证

外部认证当前支持的 provider kind 是 `oidc`、`generic_oauth2`、`github`、`qq`、`google` 和 `microsoft`，管理端通过 `/admin/external-auth/*` 配置。匿名登录页先调用 `GET /auth/external-auth/providers` 读取启用中的 provider：

```json
{
  "code": "success",
  "msg": "",
  "data": [
    {
      "key": "corp",
      "kind": "oidc",
      "display_name": "Corp SSO",
      "icon_url": "/static/external-auth/corp.svg"
    }
  ]
}
```

登录流程：

- `POST /auth/external-auth/{kind}/{provider}/start`：请求体可传 `{ "return_path": "/files" }`，返回 `authorization_url`
- 浏览器跳到 `authorization_url` 后，外部 provider 回调 login flow 开始时保存的 `redirect_uri`。统一 URI 为 `/auth/external-auth/callback`，兼容 URI 为 `/auth/external-auth/{kind}/{provider}/callback`；兼容 URI 计划在 1.0.0 删除。
- 如果账号未启用 MFA，回调成功时服务端写入认证 Cookie，并 `302` 到 `return_path`
- 如果账号需要 MFA（已启用 TOTP，或邮箱验证码 MFA 策略对该账号可用），回调会先创建 MFA 登录 flow，并重定向到登录页携带 MFA challenge 信息；前端继续调用 `POST /auth/mfa/challenge/verify` 完成二次验证

`oidc` driver 使用 discovery、PKCE、nonce 和 ID Token 校验；`generic_oauth2` driver 使用手动 endpoint、PKCE、token exchange 和 UserInfo claim 映射。`github`、`qq`、`google` 和 `microsoft` 是专用 provider kind，端点和默认 claim 语义由后端固定，不应在请求里传手动 OAuth endpoint；Microsoft 租户配置放在 `options.microsoft.tenant`。更完整的模块说明见 [外部认证模块](../design/external-auth.md)。

如果 provider 返回的身份缺少可用邮箱，而当前策略需要邮箱确认，回调会重定向到登录页并带上 `external_auth=email_required` 和 `pending`。随后前端使用：

- `POST /auth/external-auth/email-verification/start`：请求体 `{ "pending": "...", "email": "alice@example.com" }`
- `POST /auth/external-auth/email-verification/confirm`：请求体 `{ "pending": "...", "token": "..." }`；新建账号时写 Cookie 并重定向，已有账号时重定向到绑定页

AsterDrive 不会按邮箱自动绑定已有账号；provider 报出的邮箱被本地账号占用时，必须先登录该账号，再通过绑定页接口手工确认：

- `GET /auth/external-auth/link?pending=...`：读取待绑定身份信息
- `POST /auth/external-auth/link`：请求体 `{ "pending": "..." }`，绑定到当前账号
- `POST /auth/external-auth/link/decline`：请求体 `{ "pending": "..." }`，拒绝绑定

登录后用户可管理自己的外部身份绑定：

- `GET /auth/external-auth/links`
- `DELETE /auth/external-auth/links/{id}`

外部认证临时 login flow 和 email verification flow 由 Forge 的 `com.astercosm.forge.auth.external.upkeep` 计划任务清理。

## Cookie 写操作的 CSRF 来源判断

使用 Cookie 鉴权执行不安全方法时，服务端同时检查双提交 CSRF token 和请求来源：

- `same-origin` 请求允许继续做 CSRF token 校验
- `same-site` 请求必须带可信 `Origin` 或 `Referer`
- 可信来源必须精确匹配当前请求来源，或命中 `public_site_url` 列表中的某个 HTTP(S) origin
- `cross-site`、非法 `Sec-Fetch-Site`、不可信 `Origin` / `Referer`、以及缺少可信来源的 `same-site` 请求都会被拒绝

这里的 `public_site_url` 是运行时配置里的公开站点来源列表，不是 CORS 白名单。它的作用是声明哪些同站公开入口属于本实例，避免把浏览器层面的 `same-site` 直接等同于可信。

## 当前用户资料、密码与偏好

- `PUT /auth/password`：修改当前用户密码，请求体如下：

```json
{
  "current_password": "old-password",
  "new_password": "new-password",
  "code": "123456"
}
```

`current_password` 只能对没有本地密码的账号省略或传 `null`（外部 provider 创建的账号）：此时由当前实时会话证明请求且要求登录时间较近，否则返回 `401 auth.token_invalid`。已有本地密码的账号省略当前密码会返回 `400 auth.current_password_required`；当前密码错误会返回 `401 auth.credentials_failed`。外部账号默认保持无本地密码；`auth_external_first_password_required`（默认 `false`）开启后才要求新外部账号在首次登录时设置本地密码。设置后 `GET /auth/me` 的 `has_password` 变为 `true`。新密码仍然走和注册相同的长度校验。`code` 是 TOTP 第二因子验证码：账号已启用 TOTP 时必须提供（缺少时返回 `401 auth.mfa_factor_required`，错误时返回 `401 auth.mfa_code_invalid`），邮箱验证码和恢复码不能用于改密确认；未启用 TOTP 的账号省略 `code`。
- `GET /auth/me`：基础字段包含 `has_password`；返回的 `preferences` 除了内置界面偏好外，还可能包含 `preferences.custom`，用于自定义前端读写自己的用户级 KV 配置
- `PATCH /auth/preferences`：只会合并请求体里非 `null` 的内置字段，并返回完整的最新偏好对象；当前偏好里也包含 `storage_event_stream_enabled`
  还支持两个和自定义前端有关的字段：
  - `custom`：把任意 JSON 值按 key 合并写入当前用户的自定义偏好
  - `remove_custom_keys`：显式删除一组自定义偏好 key
  自定义 key 不能和内置字段重名（例如 `theme_mode`、`language`）
- `PATCH /auth/profile`：当前只支持修改 `display_name`

`PATCH /auth/preferences` 的一个自定义 KV 示例：

```json
{
  "language": "zh",
  "custom": {
    "my-frontend.sidebar": { "collapsed": true },
    "my-frontend.accent": "sunset"
  },
  "remove_custom_keys": ["my-frontend.legacy"]
}
```

## 联系方式验证与密码重置

- `POST /auth/register/activate`：请求体是 `{ "token": "...", "password": "..." }`，用邮件链接 fragment 中的 token 和注册密码激活账号并登录
- `POST /auth/email/change/confirm`：请求体是 `{ "token": "..." }`，在已登录会话中确认待处理的邮箱变更；响应 `data` 为 `changed`、`proven` 或 `choose_another`
- `POST /auth/email/change`：请求体是 `{ "new_email": "new@example.com" }`，会为当前登录用户写入待确认邮箱并发送确认邮件。该操作要求最近登录窗口，过期返回 `403 auth.recent_sign_in_required`
- `POST /auth/email/change/resend`：对当前登录用户尚未完成的邮箱变更请求重发确认邮件；会话已结束或不再允许时返回 `401 auth.sign_in_again`
- 存在待确认邮箱变更时，`/auth/me`、用户列表和管理员用户详情返回 `email_change_pending: true`，但不返回待确认地址本身；原 `pending_email` 字段已移除。

邮箱地址只有在归属确认后才属于账号。规范化后的已确认邮箱上的唯一索引是唯一裁决者：注册、管理员创建、邀请接受、外部登录自动建号和邮箱变更确认都写入已确认地址，并发冲突时只有一个账号获得所有权（失败的注册返回通用的 `400 auth.identifier_exists`）。地址按同一种规范化形式比较，大小写和首尾空白变体视为同一地址。

待确认的邮箱变更不会预留目标地址：发起变更时，无论目标地址空闲还是属于其他账号，响应都相同；空闲地址收到验证链接，已属于其他账号的地址则向该地址发送通知而不是链接。待确认地址永远不会用于登录、密码重置或邮箱验证码登录。确认时如果目标地址已被其他账号确认，当前账号邮箱保持不变，响应为 `choose_another`。

- `POST /auth/password/reset/request`：请求体是 `{ "email": "alice@example.com" }`，如果地址有效会发密码重置邮件；对外仍返回“请求已接受”的统一成功响应
- `POST /auth/password/reset/confirm`：请求体如下：

```json
{
  "token": "reset-token",
  "new_password": "new-password"
}
```

密码重置成功后不需要当前登录态：接口校验 token、写入新密码并直接登录，返回和登录相同的响应（或按策略进入 MFA）。新会话可能带访问检查限制：登录响应的 `status` 为 `access_review_required`，`GET /auth/me` 的 `session_status` 同样为 `access_review_required`；受限会话只能访问 `GET /auth/me`、`POST /auth/logout` 和 `POST /auth/access-review/finish`，其他接口返回 `403 auth.access_review_pending`。外部认证回调命中这类受限会话时会直接重定向到 `/reset-password?review=required`；内置面板在收到该状态时也会进入这个页面。完成 `POST /auth/access-review/finish` 会结束该账号其他会话并为当前会话签发新凭据。如果重置前邮箱从未确认，账号的通行密钥、关联登录和需要认证的凭据也会被移除。

## 头像

头像相关接口都需要登录：

- `POST /auth/profile/avatar/upload`：`multipart/form-data` 上传图片，同步生成头像并返回
  `AvatarUploadResult { profile, applied }`
- `PUT /auth/profile/avatar/source`：只能在 `none` 和 `gravatar` 之间切换；`upload` 来源必须通过上传接口设置
- `GET /auth/profile/avatar/{size}`：只读取“已上传头像”的 WebP 资源，当前支持 `512` 和 `1024`

内置前端会先让用户裁剪图片，并把结果归一化为最大 `1024 × 1024` 的 WebP；这只是上传体验优化，
不是服务端的资源保护边界。服务端仍按图片实际内容检测格式，并执行以下限制：

- multipart 内容按 chunk 写入 staging，不在内存中聚合完整源文件
- 源文件默认最多 `10 MiB`；运行时配置可调，但产品硬上限是 `16 MiB`
- 宽和高都不能超过 `1024` 像素
- 解码器 allocation 上限为 `32 MiB`
- 同一进程最多并行渲染 2 个头像；每次按顺序生成 `1024` 和 `512` WebP，避免同时保留两套未压缩 resize buffer

上传成功返回 `200 OK`。`applied = true` 表示本次候选头像已写入资料；如果处理期间另一个头像上传或来源切换已经推进了 `avatar_version`，本次响应会返回
`applied = false` 以及数据库中的当前 `profile`，不会覆盖较新的头像状态。头像上传不创建后台任务。

头像发布失败或候选被并发更新覆盖时，原头像继续可读，当前请求的 staging 内容会被清理。也就是说：

- 如果你要把头像来源切到上传图，应该调用 `/auth/profile/avatar/upload`
- 如果当前来源是 `gravatar` 或 `none`，应优先使用 `/auth/me` 或资料更新接口返回的 `profile.avatar.url_*`

公开分享页和管理员接口会复用同一套头像资源，但读取路径不同。

## 实时存储事件

`GET /auth/events/storage` 是登录后可用的 SSE 接口，返回 `text/event-stream`，不是普通 JSON：

- 只会推送当前用户可见的个人空间和团队空间事件
- 空闲时每 15 秒发一次 `: keep-alive`
- 如果订阅端落后太多，服务端会发一个 `sync.required` 事件，提示前端整页重新同步
- 前端当前会用 `EventSource(..., { withCredentials: true })` 走 Cookie 鉴权
- 用户可通过偏好 `storage_event_stream_enabled = false` 关闭这条事件流

## 限流

`/auth` 不再按单个接口分别硬编码限流，但当前实现有两档：

- 登录、注册、重置密码、Passkey 登录、外部认证、MFA challenge 校验 / 邮箱验证码发送、refresh / logout 等未登录或登录流程接口走 `[rate_limit].auth`
- `/auth/me`、会话管理、密码修改、MFA 自助管理、Passkey 管理、资料 / 偏好 / 头像 / SSE 等已登录账号接口走 `[rate_limit].api`

`[rate_limit].auth` 默认配置：

- `seconds_per_request = 2`
- `burst_size = 5`

如果全局 `rate_limit.enabled = false`，则不会启用这层限流。
