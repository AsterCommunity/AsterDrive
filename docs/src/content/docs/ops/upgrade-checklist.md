---
description: "AsterDrive 升级到 AsterForge 0.1.0-beta.1 版本的检查清单：每一项不处理就会拒绝启动的配置变化，以及它由升级自动迁移还是需要手动修改。"
title: "升级检查清单"
---

本版本把 AsterDrive 迁到 AsterForge 0.1.0-beta.1。旧版本接受的一些配置现在会**拒绝启动**，错误信息会指出具体的配置项。升级前请逐项检查本清单：每一行说明变化是什么、要做什么，以及由升级自动迁移还是需要手动修改。

先备份 `config.toml`、数据库和本地存储（[备份与恢复](/ops/backup/)），通用升级步骤见 [升级与版本迁移](/ops/upgrade/)。

## 开始之前

| 变化 | 什么情况下拒绝启动 | 怎么处理 | 处理方式 |
|---|---|---|---|
| 升级起点 v0.7.3 | 数据库的迁移历史早于 v0.7.3 | 先升级到 v0.7.3 并启动一次完成迁移，再升级到本版本 | 手动 |
| 停掉所有旧实例 | 不会拒绝启动，但新旧实例不能同时运行：迁移一次性搬移五张基础设施表，配置同步通道、存储事件通道和运行时租约 ID 也都改变，新旧实例既收不到彼此的通知，也不共享租约 | 停掉所有实例，再启动一个新实例完成迁移 | 手动 |
| 所有用户重新登录 | 不会拒绝启动：已保存的会话全部失效，旧版本签发的令牌被拒绝 | 通知用户和 API 客户端升级后重新登录 | 自动 |
| 用户名和邮箱地址规范化 | 两个账号的用户名或邮箱在规范化后相同（用户名转小写；邮箱 NFC 组合、ASCII 字母小写、域名经 UTS46 映射，例如 `Alice` 和 `alice`），或某个已保存的值无法再解析。升级会在改动任何数据之前检查，并按表和 id 列出所有受影响的数据行 | 逐个解决列出的冲突后重新升级。可以在旧版本的管理后台强制删除冲突中的一个账号，或在数据库中修改其中一个账号保存的值：`UPDATE users SET username = '<新值>' WHERE id = <id>`（邮箱改 `email`）。新值要选已经是规范形式、且没有被其他账号使用的值：用户名为 4 到 16 个小写 ASCII 字母、数字、`_` 或 `-`；邮箱为全小写、只含 ASCII 字符、首尾没有空格的地址。目前管理后台和 CLI 都还不能给用户改名（#847）。此后用户名不区分大小写，并以小写保存 | 手动 |

## 配置

| 配置项 | 什么情况下拒绝启动 | 怎么处理 | 处理方式 |
|---|---|---|---|
| `[logging]` 的 `format`、`file`、`enable_rotation`、`max_backups` | `config.toml` 中的这些键会在启动时改写为一个 `[[logging.outputs]]` 条目，改写前原文件保存为 `config.toml.bak-<时间戳>`。以下情况拒绝启动：有环境变量设置了其中某个键（任何写法，例如 `ASTER__LOGGING__FORMAT`）；该段同时已有 `outputs`；值类型不对；`format` 不是 `text` 或 `json`；`max_backups = 0`。错误会指出键名 | 文件：无需处理，除非启动被拒绝，此时修改错误指出的键。环境变量：删除它们，在 `config.toml` 的 `[[logging.outputs]]` 中配置输出。只读的 `config.toml` 会按迁移后的内容读取，但不会被改写，请在下个版本前更新它。见 [日志](/reference/config/logging/#从旧版配置迁移) | 自动（文件，会写备份）；环境变量需手动 |
| `[network_trust] trusted_proxies` | 某个条目为空、带前后空白，或既不是 IP 地址也不是 CIDR 网段。错误会指出它的位置 | 修正或删除该条目，见 [反向代理](/deploy/reverse-proxy/) | 手动修改 |
| Redis 版本与淘汰策略 | `[cache] backend = "redis"` 时，Redis 低于 5.0，或 `maxmemory-policy` 可能淘汰键。即使 `[rate_limit] enabled = false` 也会检查 | 升级 Redis 到 5.0 以上并使用 `noeviction`，或设置 `[rate_limit] redis_eviction = "accept_eviction_risk"` 接受风险，见 [限流](/reference/config/rate-limit/) | 手动修改 |
| 缓存配置错误 | 未知的 `[cache] backend`、无效的地址，或本构建无法使用的 TLS 地址。这些错误在任何部署 profile 下都不再回退到内存缓存；只有 Redis 不可达才会回退，而且只在 `single` profile 下 | 修正 `[cache]` 段，见 [缓存](/reference/config/cache/) | 手动修改 |
| `[server.follower] managed_ingress_local_root` | 该键已改名为 `remote_storage_target_local_root`（此前作为别名接受）。`config.toml` 中的旧键会在启动时改名并保留注释，改名前原文件保存为 `config.toml.bak-<时间戳>`。新旧两个键同时设置，或有环境变量设置旧键名（任何写法，例如 `ASTER__SERVER__FOLLOWER__MANAGED_INGRESS_LOCAL_ROOT`）时拒绝启动 | 文件：无需处理，除非两个键都设置了；此时保留 `remote_storage_target_local_root`，删除旧行。环境变量改名为 `ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT`。只读的 `config.toml` 会按改名后的内容读取，但不会被改写 | 自动（文件，会写备份）；环境变量需手动 |
| `[config_sync] topic` | 该键已移除：通知通道由命名空间和 Redis 数据库编号推导。`config.toml` 中的这一行会在启动时删除，删除前原文件保存为 `config.toml.bak-<时间戳>`。有环境变量设置该键（任何写法，例如 `ASTER__CONFIG_SYNC__TOPIC`）时拒绝启动 | 文件：无需处理。删除 `ASTER__CONFIG_SYNC__TOPIC` 环境变量：Helm 用户从 values 中删除 `configSyncTopic`；kustomize overlay 从 config map 中删除该变量。只读的 `config.toml` 会按删除该键后的内容读取，但不会被改写。见 [配置同步](/reference/config/config-sync/) | 自动（文件，会写备份）；环境变量需手动 |
| `auth.mfa_secret_key` | 该键已改名为 `master_key`。`config.toml` 中的旧键会在启动时改名，保留注释和值，改名前原文件保存为 `config.toml.bak-<时间戳>`。新旧两个键同时设置，或有环境变量设置旧键名（任何写法，例如 `ASTER__AUTH__MFA_SECRET_KEY`）时拒绝启动 | 文件：无需处理，除非两个键都设置了；此时保留 `master_key`，删除旧行。环境变量改名为 `ASTER__AUTH__MASTER_KEY`，值保持不变。只读的 `config.toml` 会按改名后的内容读取，但不会被改写。新值仍须符合下一行的规则 | 自动（文件，会写备份）；环境变量需手动 |
| `auth.master_key`、`auth.storage_credential_secret_key` | 空值，或不符合主密钥规则的值：短于 32 字节或长于 1024 字节、首尾有空白、不同字符少于 8 个、含可打印 ASCII 以外的字符。`config.toml` 里不是带引号字符串的值也会被拒绝。错误信息会指出配置项和修复方法 | 把旧值移到对应的 legacy 配置项，再配置一个合规的密钥，见[下文](#经过校验的主密钥) | 手动修改 |

## 经过校验的主密钥

AsterDrive 自动生成的密钥（64 位十六进制）本身就符合规则：`config.toml` 里的 `auth.mfa_secret_key` 会在启动时自动改名，环境变量只需按上表改名。如果启动时拒绝了你自己设置的密钥：

1. 把旧值移到对应的 legacy 配置项：`master_key` 对应 `auth.legacy_mfa_secret_key`（`ASTER__AUTH__LEGACY_MFA_SECRET_KEY`），`storage_credential_secret_key` 对应 `auth.legacy_storage_credential_secret_key`（`ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY`）。存储凭据密钥如果唯一的问题是首尾空白，不需要 legacy 配置项，删掉空白即可。早期版本会把全是数字或 `true`/`false` 的环境变量值读成数字或布尔值；这无需处理，启动时会尝试它们实际使用的形式。
2. 把密钥设为合规的新值：只生成一次（例如 `openssl rand -hex 32`），并在所有实例上配置同一个值。
3. 启动一次。启动时会用新密钥重新加密已保存的 MFA 密钥和存储凭据，并按需要处理的对象 id 记录解不开的数据。
4. 所有实例都运行本版本、且启动日志确认所有密钥都能用新密钥解开之后，删掉 legacy 配置项。

本版本按原样读取环境变量的值。早期版本被读成数字（全是数字）或布尔值的密钥，例如 `auth.jwt_secret`、`auth.share_cookie_secret` 或 `auth.direct_link_secret`，现在的值会不同：用它们签名的会话、分享 Cookie 和直链会失效，之后重新签发。加密密钥不受影响：启动时会重新加密它们加密过的数据。

细节（包括两把密钥都解不开的数据怎么处理）见[认证配置](/reference/config/auth/#升级到经过校验的主密钥)。

## 升级之后

- 在启动日志中找到 `rate limiting started` 一行：`scope` 字段表示限额是跨实例共享（`shared`）还是按实例计算（`process`）。
- 用管理员账号登录一次并打开审计日志：列表改为按游标翻页（上一页/下一页），不再显示页码。
- 升级前发出的激活、密码重置和邮箱变更链接不再有效，待确认的邮箱变更也会被清除：用户需要重新申请链接或重新发起变更。待确认的变更不再占用地址，最先确认的账号获得该地址。
- 过期的验证链接现在和未知或已使用的链接一样返回 `400 auth.contact_verification_invalid`，不再返回 `410 auth.contact_verification_expired`。处理 `410` 的 API 客户端需要改为处理 `400`。
- 开启限流后，网页登录、修改密码、密码绑定和 WebDAV 的密码校验失败会按标识符和客户端来源退避（2 秒起逐次翻倍，最长 60 秒）。WebDAV 不再因为某个客户端的失败而对所有客户端封锁账号，它的按 IP 限流在使用 Redis 时多实例共享（Redis 不可用时拒绝），见[限流配置](/reference/config/rate-limit/#登录失败退避)。
