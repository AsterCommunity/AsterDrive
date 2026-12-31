---
description: "AsterDrive `config.toml` 的 `[auth]` 静态认证字段：六个签名与加密密钥、Argon2 并发上限，以及后台运行时认证设置清单。"
title: "登录与会话"
---

:::tip[这一页只剩静态字段与设置清单]
- 本页：`config.toml` 里的 `[auth]` —— **启动时的静态认证配置**（签名密钥、Argon2 并发上限），以及后台运行时认证设置清单
- 第一个管理员和登录页状态机 —— [首次启动与第一个管理员](/start/first-admin/)
- 注册开关、MFA 策略、Passkey 开关、外部认证接入 —— [注册、登录与 SSO](/admin/auth-sso/)
- 用户自己绑定 MFA / Passkey / 外部身份 —— [账号与安全](/using/account-security/)
:::

## `config.toml` 里的 `[auth]`

```toml
[auth]
# jwt_secret、share_cookie_secret、direct_link_secret、mfa_secret_key、
# storage_credential_secret_key 和 webdav_auth_cache_secret 首次启动时生成并写回
password_hash_max_concurrency = 2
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

### `mfa_secret_key`

这是 MFA/TOTP 密钥和外部认证 provider client secret 的服务端加密密钥（不同用途使用各自的派生上下文）。首次生成配置时，服务会自动写入一段随机值。

:::caution[备份和迁移时必须保留]
如果你已经有用户启用了 MFA，不要在迁移、恢复或重建 `config.toml` 时随手换掉它。

一旦修改，已有认证器密钥无法解密，启用了 MFA 的用户会无法通过原来的认证器完成二次验证。管理员只能到 `管理 -> 用户 -> 用户详情 -> 安全操作` 里重置对应用户的 MFA，让用户重新绑定认证器并保存新的恢复码。已保存的外部认证 provider client secret 同样无法打开，相关登录和连接测试会返回指向该密钥的配置错误，需要恢复原密钥或由管理员重新填写 Secret。

这个密钥按 Forge 主密钥规则校验：**32 到 1024 个可打印 ASCII 字符，首尾不能有空白，至少 8 个不同字符**。不满足规则的密钥会拒绝启动并指出问题，不会自动修剪。首次启动生成的 64 位十六进制密钥满足要求。
:::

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

和 MFA 密钥一样，它按 Forge 主密钥规则校验：**32 到 1024 个可打印 ASCII 字符，首尾不能有空白，至少 8 个不同字符**，不满足会拒绝启动。旧版本加密时会先去掉密钥首尾空白：如果配置里带过空白，把空白删掉即可保持已有凭据可解密；首尾空白本身会拒绝启动。
:::

### `webdav_auth_cache_secret`

这是 WebDAV 认证缓存 key 的专用 HMAC 密钥，用来避免 Redis key 列表把有效密码暴露成可直接离线枚举的 SHA-256 目标。所有共享同一 Redis cache 的 Primary 必须使用相同值。

修改后，已有 WebDAV 认证缓存会全部 miss 并在认证成功后重新写入；旧 key 最多保留原有的 60 秒 TTL。它与 JWT、分享 Cookie、直链、MFA 和存储凭据密钥相互独立。

### `password_hash_max_concurrency`

这是每个 AsterDrive 进程同时执行的 Argon2 密码哈希或验证任务上限，默认是 `2`。Argon2 使用 blocking 线程池执行，不会占住 Actix 异步 worker；超过上限的认证任务会异步等待。

当前默认密码策略每个任务使用约 `64 MiB` 工作内存，因此默认上限对应每个进程最多约 `128 MiB` 的并发 Argon2 工作内存。多 Primary 部署时，这个限制按进程分别计算。小内存实例可以降到 `1`；提高之前要同时核对实例内存、登录并发和 WebDAV/MFA 认证流量。值必须大于 `0`，修改后需要重启。

服务会继续验证旧版较低参数的密码 hash，并在用户成功登录、WebDAV 凭据成功验证或分享密码成功验证后渐进升级；这个过程不会修改明文密码。

### Cookie 的 `Secure` 属性

登录、会话、密码重置和外部登录 Cookie 的 `Secure` 与 `__Host-` 前缀由 Forge 按请求来源（或匹配请求 Host 的公开站点地址）自动决定；公开分享密码验证 Cookie 的 `Secure` 使用同一规则。没有单独的 Cookie 安全开关：HTTPS 请求使用 Secure Cookie，纯 HTTP 请求不带 `Secure`。

反向代理部署时请正确传递公网协议，并把 `公开站点地址` 填成实际使用的外部来源；纯 HTTP 内网部署请保持请求协议为 `http`（或把 `公开站点地址` 配成 `http://...`）。旧的 `auth.bootstrap_insecure_cookies` 与运行时设置 `auth_cookie_secure` 已移除，旧配置文件中的该键会在启动时清理，设置对应环境变量会拒绝启动。整体流程见 [首次启动与第一个管理员](/start/first-admin/)。

## 常见写法

### 本地或内网 HTTP 试跑

默认配置已经适合 HTTP 首次登录，无需额外覆盖；Cookie 的 `Secure` 属性按请求来源和公开站点地址自动决定。

### 正式 HTTPS 部署

首次启动会在 `config.toml` 中随机生成这 6 个密钥并写回（0600）；共享同一数据库的所有 Primary 必须使用同一组值。每个字段都可以省略，由服务生成；需要自行指定或通过 `ASTER__AUTH__*` 环境变量覆盖时，为每个键运行一次 `openssl rand -hex 32` 生成独立的值：

```bash
for key in jwt_secret share_cookie_secret direct_link_secret mfa_secret_key storage_credential_secret_key webdav_auth_cache_secret; do
  printf '%s = "%s"\n' "$key" "$(openssl rand -hex 32)"
done
```

`config.example.toml` 和历史文档中出现过的示例值会被启动拒绝，错误会指出对应的键和环境变量名，不回显值。环境变量名由键名派生，例如 `jwt_secret` 对应 `ASTER__AUTH__JWT_SECRET`。

## 日常真正常改的是后台这些

下面这些不在 `config.toml` 里，全在后台维护：

- `auth_access_token_ttl_secs` —— 访问令牌有效期
- `auth_refresh_token_ttl_secs` —— 刷新令牌有效期
- `auth_register_activation_ttl_secs` —— 注册激活链接有效期
- `auth_contact_change_ttl_secs` —— 邮箱改绑链接有效期
- `auth_password_reset_ttl_secs` —— 密码重置链接有效期
- `auth_user_invitation_ttl_secs` —— 管理员创建的用户邀请链接有效期（默认 72 小时）
- `auth_contact_verification_resend_cooldown_secs` —— 验证邮件重发冷却
- `auth_password_reset_request_cooldown_secs` —— 密码重置请求冷却
- `auth_email_code_login_enabled` —— 是否启用邮箱验证码 MFA
- `auth_email_code_login_allow_totp_fallback` —— 允许已启用 TOTP 的账号把邮箱验证码作为额外的第二因子；关闭时 TOTP 账号只提供 TOTP/恢复码，发送或校验邮箱验证码都会被拒绝
- `auth_email_code_login_ttl_secs` —— 邮箱登录验证码有效期
- `auth_email_code_login_resend_cooldown_secs` —— 邮箱登录验证码重发冷却
- `auth_password_login_enabled` —— 是否允许本地用户名 / 密码作为第一登录因子
- `auth_passkey_login_enabled` —— 是否允许用户用已登记的 Passkey 登录
- `auth_allow_user_registration` —— 公开注册开关
- `auth_register_activation_enabled` —— 新注册用户是否必须先完成邮箱激活
- `auth_external_first_password_required` —— 外部登录创建的新账号是否必须在首次登录时设置本地密码；默认 `false`，外部账号可以保持无密码，用户也可稍后在 `设置 -> 安全` 中设置首个本地密码
- `auth_local_email_allowlist` —— 本地注册和本地邮箱改绑允许使用的邮箱或精确域名
- `auth_local_email_blocklist` —— 本地注册和本地邮箱改绑禁止使用的邮箱或精确域名
- 外部认证邮箱验证、登录邮箱验证码等邮件模版 —— 在 `邮件投递` 分组里维护

具体说明见 [系统设置](/reference/config/runtime/)；这些开关的使用场景见 [注册、登录与 SSO](/admin/auth-sso/)。
