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

## 配置

| 配置项 | 什么情况下拒绝启动 | 怎么处理 | 处理方式 |
|---|---|---|---|
| `[logging]` 的 `format`、`file`、`enable_rotation`、`max_backups` | `config.toml` 中的这些键会在启动时改写为一个 `[[logging.outputs]]` 条目，改写前原文件保存为 `config.toml.bak-<时间戳>`。以下情况拒绝启动：有环境变量设置了其中某个键（任何写法，例如 `ASTER__LOGGING__FORMAT`）；该段同时已有 `outputs`；值类型不对；`format` 不是 `text` 或 `json`；`max_backups = 0`。错误会指出键名 | 文件：无需处理，除非启动被拒绝，此时修改错误指出的键。环境变量：删除它们，在 `config.toml` 的 `[[logging.outputs]]` 中配置输出。只读的 `config.toml` 会按迁移后的内容读取，但不会被改写，请在下个版本前更新它。见 [日志](/reference/config/logging/#从旧版配置迁移) | 自动（文件，会写备份）；环境变量需手动 |
| `[network_trust] trusted_proxies` | 某个条目为空、带前后空白，或既不是 IP 地址也不是 CIDR 网段。错误会指出它的位置 | 修正或删除该条目，见 [反向代理](/deploy/reverse-proxy/) | 手动修改 |
| Redis 版本与淘汰策略 | `[cache] backend = "redis"` 时，Redis 低于 5.0，或 `maxmemory-policy` 可能淘汰键。即使 `[rate_limit] enabled = false` 也会检查 | 升级 Redis 到 5.0 以上并使用 `noeviction`，或设置 `[rate_limit] redis_eviction = "accept_eviction_risk"` 接受风险，见 [限流](/reference/config/rate-limit/) | 手动修改 |
| 缓存配置错误 | 未知的 `[cache] backend`、无效的地址，或本构建无法使用的 TLS 地址。这些错误在任何部署 profile 下都不再回退到内存缓存；只有 Redis 不可达才会回退，而且只在 `single` profile 下 | 修正 `[cache]` 段，见 [缓存](/reference/config/cache/) | 手动修改 |
| `[server.follower] managed_ingress_local_root` | 该键已改名为 `remote_storage_target_local_root`（此前作为别名接受）。`config.toml` 中的旧键会在启动时改名并保留注释，改名前原文件保存为 `config.toml.bak-<时间戳>`。新旧两个键同时设置，或有环境变量设置旧键名（任何写法，例如 `ASTER__SERVER__FOLLOWER__MANAGED_INGRESS_LOCAL_ROOT`）时拒绝启动 | 文件：无需处理，除非两个键都设置了；此时保留 `remote_storage_target_local_root`，删除旧行。环境变量改名为 `ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT`。只读的 `config.toml` 会按改名后的内容读取，但不会被改写 | 自动（文件，会写备份）；环境变量需手动 |
| `[config_sync] topic` | 该键已移除：通知通道由命名空间和 Redis 数据库编号推导。`config.toml` 中的这一行会在启动时删除，删除前原文件保存为 `config.toml.bak-<时间戳>`。有环境变量设置该键（任何写法，例如 `ASTER__CONFIG_SYNC__TOPIC`）时拒绝启动 | 文件：无需处理。删除 `ASTER__CONFIG_SYNC__TOPIC` 环境变量：Helm 用户从 values 中删除 `configSyncTopic`；kustomize overlay 从 config map 中删除该变量。只读的 `config.toml` 会按删除该键后的内容读取，但不会被改写。见 [配置同步](/reference/config/config-sync/) | 自动（文件，会写备份）；环境变量需手动 |
| `[auth] password_hash_max_concurrency` | `config.toml` 或 `ASTER__AUTH__PASSWORD_HASH_MAX_CONCURRENCY` 中的值不在 `1` 到 `64` 之间。需要加载配置的 CLI 命令同样会拒绝。错误会指出键名和范围 | 改为 `1` 到 `64` 之间的值，见 [认证](/reference/config/auth/) | 手动修改 |
| 系统设置 `auth_access_token_ttl_secs` 和 `auth_refresh_token_ttl_secs` | 已保存的值不是 `1` 到 `31536000` 秒（365 天）之间的整数。零、负数和非数字的值此前会改用默认值，现在同样拒绝启动。只有主实例会检查。错误会列出每个有问题的设置和修复命令 | 升级前检查：`./aster_drive config get auth_access_token_ttl_secs` 和 `./aster_drive config get auth_refresh_token_ttl_secs`。用 `./aster_drive config set auth_refresh_token_ttl_secs 604800` 修复，另一个设置同理。启动被拒绝后也可以用新版本的程序执行 | 用 CLI 手动修改 |

<!-- auth-credentials: the auth.mfa_secret_key → auth.master_key row and its section are added with the auth credentials change. -->

## 升级之后

- 在启动日志中找到 `rate limiting started` 一行：`scope` 字段表示限额是跨实例共享（`shared`）还是按实例计算（`process`）。
- 用管理员账号登录一次并打开审计日志：列表改为按游标翻页（上一页/下一页），不再显示页码。
