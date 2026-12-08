---
description: "AsterDrive `config.toml` 的 `[auth]` 静态认证字段：六个签名与加密密钥、Argon2 并发上限、bootstrap_insecure_cookies，以及后台运行时认证设置清单。"
title: "登录与会话"
---

:::tip[这一页只剩静态字段与设置清单]
- 本页：`config.toml` 里的 `[auth]` —— **启动时的静态认证配置**（签名密钥、Argon2 并发上限、首次纯 HTTP 引导），以及后台运行时认证设置清单
- 第一个管理员和登录页状态机 —— [首次启动与第一个管理员](/start/first-admin/)
- 注册开关、MFA 策略、Passkey 开关、外部认证接入 —— [注册、登录与 SSO](/admin/auth-sso/)
- 用户自己绑定 MFA / Passkey / 外部身份 —— [账号与安全](/using/account-security/)
:::

## `config.toml` 里的 `[auth]`

```toml
[auth]
jwt_secret = "<首次生成的一串随机密钥>"
share_cookie_secret = "<首次生成的一串随机密钥>"
direct_link_secret = "<首次生成的一串随机密钥>"
master_key = "<首次生成的一串随机密钥>"
storage_credential_secret_key = "<首次生成的一串随机密钥>"
webdav_auth_cache_secret = "<首次生成的一串随机密钥>"
password_hash_max_concurrency = 2
bootstrap_insecure_cookies = true
```

### `jwt_secret`

首次自动生成配置时，服务会写入一段随机密钥。可以理解成"全站登录签名密钥"。

自定义值必须至少包含 **32 个 UTF-8 字节**。配置文件与环境变量合并后，启动和只读配置检查都会校验最终值；过短会明确报告 `auth.jwt_secret`、所需字节数和实际字节数，不会输出密钥内容或自动替换显式值。使用 `openssl rand -hex 32` 生成随机值并固定保存；这里得到的是 64 个 ASCII 字符，服务直接使用字符串字节，不做十六进制解码。

:::caution[正式环境固定它，避免来回改动]
一旦修改：
- 当前所有登录会话失效
- 所有人都要重新登录
:::

### `share_cookie_secret`

这是公开分享密码验证 Cookie 的 HMAC 密钥。修改后，已通过密码验证的分享访问 Cookie 会失效，用户需要重新输入分享密码。

### `direct_link_secret`

这是公共直链、预览链接和分享流式播放会话的 HMAC 密钥。修改后，已生成的直链和短期预览 / 流式会话 token 会失效，需要重新生成。

### `master_key`

这是产品主密钥，用来加密 MFA/TOTP 密钥。首次生成配置时，服务会自动写入一段随机值（64 个十六进制字符）。早期版本叫 `mfa_secret_key`。

自定义值必须是 32 到 1024 个可打印 ASCII 字符，首尾不能有空白，且至少包含 8 个不同字符。启动和只读配置检查会拒绝其他值，错误信息只说明问题所在，不会输出密钥本身。可以用 `openssl rand -hex 32` 生成。

:::caution[备份和迁移时必须保留]
如果你已经有用户启用了 MFA，不要在迁移、恢复或重建 `config.toml` 时随手换掉它。

一旦修改，已有认证器密钥无法解密，启用了 MFA 的用户会无法通过原来的认证器完成二次验证。管理员只能到 `管理 -> 用户 -> 用户详情 -> 安全操作` 里重置对应用户的 MFA，让用户重新绑定认证器并保存新的恢复码。
:::

### `legacy_mfa_secret_key` 和 `legacy_storage_credential_secret_key`

只在升级时用一次：旧的 `mfa_secret_key` 或 `storage_credential_secret_key` 不满足上面 `master_key` 的规则（太短、首尾有空白、不同字符太少）时才需要。legacy 配置项只保存旧值，供启动时解开用它加密的数据并用新密钥重新加密；它永远不会作为当前密钥使用，服务也不会自动生成它。见[升级到经过校验的主密钥](#升级到经过校验的主密钥)。

### `storage_credential_secret_key`

这是 storage connector 凭据的服务端加密主密钥。首次生成配置时，服务会自动写入一段随机值；派生出的密钥使用 AES-256-GCM 加密静态密钥、授权应用 secret 和 OAuth token，API 与审计不会回显明文。

:::tip[覆盖哪些凭据]
它保护 `storage_policy_connector_credentials.ciphertext` 中 connector 自己管理的版本化 payload，包括 S3、阿里云 OSS、Azure Blob、腾讯云 COS、SFTP 的静态密钥，以及 OneDrive 的 Microsoft Graph Client Secret、access token 和 refresh token。

本机和远程节点 connector 的 `credential_mode` 是 `none`，不会在这张 connector credential 表里创建 payload。远程节点之间的内部协议凭据属于节点管理边界，不要和存储策略 connector 凭据混为一谈。
:::

:::caution[备份和迁移时必须保留]
只要有任意存储策略保存过 connector 凭据，就不要在迁移、恢复或重建 `config.toml` 时换掉它。

一旦修改或丢失，已加密落库的静态密钥和 OAuth 凭据都无法解密。静态凭据后端需要重新填写密钥；OneDrive 的旧 refresh token 无从恢复，需要逐条回到 `管理 -> 存储策略 -> 目标 OneDrive 策略 -> 授权` 重新走授权流程。

升级或换机前，把整个 `[auth]` 段连同这把密钥一起备份。
:::

自定义值的规则与 `master_key` 相同。早期版本使用前会先裁掉首尾空白，所以如果唯一的问题是首尾带空白，直接删掉即可，已保存的凭据仍然可以解密。其他问题按 `master_key` 的方式处理，使用 `legacy_storage_credential_secret_key`。

### `webdav_auth_cache_secret`

这是 WebDAV 认证缓存 key 的专用 HMAC 密钥，用来避免 Redis key 列表把有效密码暴露成可直接离线枚举的 SHA-256 目标。所有共享同一 Redis cache 的 Primary 必须使用相同值。

修改后，已有 WebDAV 认证缓存会全部 miss 并在认证成功后重新写入；旧 key 最多保留原有的 60 秒 TTL。它与 JWT、分享 Cookie、直链、MFA 和存储凭据密钥相互独立。

### `password_hash_max_concurrency`

这是每个 AsterDrive 进程同时执行的 Argon2 密码哈希或验证任务上限，默认是 `2`。Argon2 使用 blocking 线程池执行，不会占住 Actix 异步 worker；超过上限的认证任务会异步等待。

当前默认密码策略每个任务使用约 `64 MiB` 工作内存，因此默认上限对应每个进程最多约 `128 MiB` 的并发 Argon2 工作内存。多 Primary 部署时，这个限制按进程分别计算。小内存实例可以降到 `1`；提高之前要同时核对实例内存、登录并发和 WebDAV/MFA 认证流量。值必须大于 `0`，修改后需要重启。

服务会继续验证旧版较低参数的密码 hash，并在用户成功登录、WebDAV 凭据成功验证或分享密码成功验证后渐进升级；这个过程不会修改明文密码。

### `bootstrap_insecure_cookies`

- **默认 `true`** —— 新数据库先写入 `auth_cookie_secure = false`，允许 HTTP 首次登录；如果管理员从 HTTPS 来源创建，setup 会在自动登录前将其提升为 `true`
- **显式 `false`** —— 要求数据库第一次初始化时就写入 `auth_cookie_secure = true`

它**只影响第一次初始化** `auth_cookie_secure` 时写入的默认值，不是长期覆盖项。如果数据库里已经有这个运行时设置，再改这里不会回写旧值；setup 也只会在 HTTPS 首次初始化时从 `false` 提升为 `true`，不会因为 HTTP 请求把显式安全策略降级。整体流程见 [首次启动与第一个管理员](/start/first-admin/)。

## 常见写法

### 本地或内网 HTTP 试跑

默认配置已经适合 HTTP 首次登录，无需额外覆盖。`bootstrap_insecure_cookies = true` 只是默认值的显式写法，不是必需配置。

### 正式 HTTPS 部署

```toml
[auth]
jwt_secret = "replace-with-a-random-secret-of-at-least-32-bytes"
share_cookie_secret = "replace-with-share-cookie-secret"
direct_link_secret = "replace-with-direct-link-secret"
master_key = "replace-with-64-hex-characters-from-openssl-rand-hex-32"
storage_credential_secret_key = "replace-with-storage-credential-secret"
webdav_auth_cache_secret = "replace-with-webdav-auth-cache-secret"
bootstrap_insecure_cookies = false
```

环境变量覆盖：

```bash
ASTER__AUTH__JWT_SECRET="replace-with-your-own-secret"
ASTER__AUTH__SHARE_COOKIE_SECRET="replace-with-share-cookie-secret"
ASTER__AUTH__DIRECT_LINK_SECRET="replace-with-direct-link-secret"
ASTER__AUTH__MASTER_KEY="replace-with-64-hex-characters-from-openssl-rand-hex-32"
ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY="replace-with-storage-credential-secret"
ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET="replace-with-webdav-auth-cache-secret"
ASTER__AUTH__BOOTSTRAP_INSECURE_COOKIES=false
```

## 升级到经过校验的主密钥

早期版本把主密钥叫 `mfa_secret_key`，而且两个加密密钥都不校验取值。所有实例需要一起升级（不支持滚动部署），升级前先备份 `config.toml`。

1. **密钥名称。** `config.toml` 里的 `mfa_secret_key` 会在启动时自动改名为 `master_key`，值保持不变，并在旁边写一份原文件的备份。用环境变量的话，需要自己把 `ASTER__AUTH__MFA_SECRET_KEY` 改名为 `ASTER__AUTH__MASTER_KEY`：启动时会拒绝旧名字，并给出新名字。两个名字同时设置，或者任一加密密钥（以实际生效的 `config.toml` 或环境变量为准）被设为空值或不合规的值时，服务会在生成任何东西之前拒绝启动，所以不会在已加密数据所用的旧密钥旁边再生成一把新密钥。`config.toml` 里不是带引号字符串的密钥也会被拒绝，加上引号即可。早期版本会把看起来像数字或布尔值的环境变量密钥（例如全是数字或 `TRUE`）读成数字或布尔值，并用读出来的值加密；启动时两种读法加密的数据都能解开，并用按原样配置的密钥重新加密，所以这样的密钥不需要改动。
2. **如果启动时拒绝某个密钥**（短于 32 字节、首尾有空白、不同字符少于 8 个或含不可打印字符）：把旧值移到对应的 legacy 配置项（`master_key` 对应 `legacy_mfa_secret_key` / `ASTER__AUTH__LEGACY_MFA_SECRET_KEY`，`storage_credential_secret_key` 对应 `legacy_storage_credential_secret_key` / `ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY`），再把该密钥设为一个符合规则的新值。新密钥只生成一次（例如 `openssl rand -hex 32`），并在所有实例上配置同一个值；不配置、让服务自动生成只适用于单实例，否则每个实例会各自生成一把不同的密钥。存储凭据密钥如果唯一的问题是首尾空白，不需要 legacy 配置项，删掉空白即可。早期版本加密存储凭据前会先裁掉密钥的首尾空白，所以 `legacy_storage_credential_secret_key` 也会按同样方式裁剪；MFA 的 legacy 值按原样使用。
3. **启动一次。** 启动时会用新密钥重新加密所有已保存的密钥：MFA 密钥、存储策略和远程存储目标的凭据，以及所有未成功的存储清理任务里的凭据快照（包括失败和已取消的任务，因为它们还可以重试），并在日志里记录处理了多少个。升级前正在进行的存储服务商授权和服务商上传会按授权 id 和上传会话 id 列出，需要重新发起这些授权和上传。
4. **所有实例都运行新版本、并且启动日志确认所有已保存的密钥都能用新密钥解开之后，删掉 legacy 配置项。** 如果启动时列出了两把密钥都解不开的数据，先保留 legacy 配置项，处理完再删。启动日志按需要处理的对象 id 列出它们：
   - MFA 因子按 `user_id` 列出：管理员为这些用户重置 MFA，用户再重新绑定。
   - 存储策略凭据按 `policy_id` 列出：为这些存储策略重新填写凭据。
   - 远程存储目标凭据按 `target_id` 列出：为这些远程存储目标重新填写凭据。
   - 存储清理任务按 `task_id` 列出：这类任务运行时会因为凭据解不开而失败。之后用管理员任务清理（kind 为 `storage_policy_temp_cleanup`，status 为 `failed`；每次调用只能指定一个 status，不指定时还会删除已成功的任务）删除。这个清理会删除所选截止时间之前结束的、该状态的所有 `storage_policy_temp_cleanup` 任务，而不只是列出的那些；这些任务本来要清理的临时对象会留在存储服务商那里。

   两把密钥都解不开的正在进行的 TOTP 绑定也按 `user_id` 列出，但它们既不会阻止启动，也不需要保留 legacy 配置项：这些用户重新开始绑定即可。v0.5.0 之前写入的存储清理任务使用的快照格式已没有任何版本能执行；它们不含需要重新加密的密钥，不会阻止启动，会按 `task_id` 列出，等它们失败后用同样的方式删除。

如果有已保存的密钥无法用新密钥解开，又没有设置 legacy 配置项，服务会拒绝启动并列出受影响的数据行。如果某个保存的值根本不是加密后的密钥（例如凭据已损坏，或清理任务的 payload 无法解析），它就是格式错误的数据：任何密钥都解不开，所以无论是否设置了 legacy 配置项、无论是哪类数据行，服务都会拒绝启动，并用同样的 id 列出这些数据行。修复或删除它们之后再启动。旧密钥已经丢失时，可以把 legacy 配置项设为任意值：启动时会列出解不开的数据并继续运行，这些密钥需要重新填写。

## 日常真正常改的是后台这些

下面这些不在 `config.toml` 里，全在后台维护：

- `auth_cookie_secure` —— Cookie 是否仅 HTTPS 发送
- `auth_access_token_ttl_secs` —— 访问令牌有效期
- `auth_refresh_token_ttl_secs` —— 刷新令牌有效期
- `auth_register_activation_ttl_secs` —— 注册激活链接有效期
- `auth_contact_change_ttl_secs` —— 邮箱改绑链接有效期
- `auth_password_reset_ttl_secs` —— 密码重置链接有效期
- `auth_contact_verification_resend_cooldown_secs` —— 验证邮件重发冷却
- `auth_password_reset_request_cooldown_secs` —— 密码重置请求冷却
- `auth_email_code_login_enabled` —— 是否启用邮箱验证码 MFA
- `auth_email_code_login_allow_totp_fallback` —— 是否允许已启用 TOTP 的用户用邮箱验证码兜底
- `auth_email_code_login_ttl_secs` —— 邮箱登录验证码有效期
- `auth_email_code_login_resend_cooldown_secs` —— 邮箱登录验证码重发冷却
- `auth_password_login_enabled` —— 是否允许本地用户名 / 密码作为第一登录因子
- `auth_passkey_login_enabled` —— 是否允许用户用已登记的 Passkey 登录
- `auth_allow_user_registration` —— 公开注册开关
- `auth_register_activation_enabled` —— 新注册用户是否必须先完成邮箱激活
- `auth_local_email_allowlist` —— 本地注册和本地邮箱改绑允许使用的邮箱或精确域名
- `auth_local_email_blocklist` —— 本地注册和本地邮箱改绑禁止使用的邮箱或精确域名
- 外部认证邮箱验证、登录邮箱验证码等邮件模版 —— 在 `邮件投递` 分组里维护

具体说明见 [系统设置](/reference/config/runtime/)；这些开关的使用场景见 [注册、登录与 SSO](/admin/auth-sso/)。
