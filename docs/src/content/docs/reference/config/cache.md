---
description: "AsterDrive config.toml 缓存配置字段：缓存后端类型、Redis 连接、键前缀与多实例共享缓存的注意事项。"
title: "缓存"
---

:::tip[这一篇覆盖 `[cache]`]
单机部署保持默认（内存缓存）就够了。只有多实例部署、希望共享缓存时才考虑 Redis。
不确定要不要引入 Redis？多数单机部署不需要引入 Redis。
:::

```toml
[cache]
backend = "memory"
endpoint = ""
default_ttl = 3600
```

## 大多数部署直接保持默认

单机、NAS、小团队部署，内存缓存够用。**只有这两种情况才值得上 Redis**：

- 多实例部署
- 多个应用实例之间需要共享缓存

## 选项一览

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `backend` | `"memory"` | `memory` 或 `redis` |
| `endpoint` | `""` | Redis 连接地址，仅 `backend = "redis"` 时使用 |
| `default_ttl` | `3600` | 默认 TTL，单位秒 |

## Redis 认证

现有完整 URL 字符串继续兼容：

```toml
endpoint = "redis://encoded-user:encoded-password@cache.internal:6379/0"
```

用户名或密码含保留字符时，推荐直接传原始凭据：

```toml
endpoint = { base_url = "redis://cache.internal:6379/0", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

无 ACL 用户名、只有密码的 Redis 使用 `username = ""`。原始凭据不要预编码，`base_url` 不能包含 userinfo；AsterDrive 和 Forge 的 Debug/配置序列化不会输出 username/password。生产环境应限制配置文件权限，Kubernetes 建议通过 Secret 挂载完整配置。

对应的结构化环境变量：

```bash
ASTER__CACHE__ENDPOINT__BASE_URL=redis://cache.internal:6379/0
ASTER__CACHE__ENDPOINT__USERNAME=
ASTER__CACHE__ENDPOINT__PASSWORD=RAW_PASSWORD
```

## Redis TLS

用 `rediss://` 连接需要 TLS 的 Redis：

```toml
endpoint = "rediss://cache.internal:6380/0"
```

TLS 使用 rustls，加密实现为 aws-lc-rs，和数据库、SMTP、出站 HTTP 相同。构建里没有 Redis TLS 后端时，`rediss://` 端点在启动时报错，而不是改用明文；AsterDrive 的构建固定带 TLS。

## 限流对 Redis 的要求

`backend = "redis"` 时，Primary 启动会检查 Redis 能否承载[访问限流](/reference/config/rate-limit/)的共享计数，**不论 `[rate_limit].enabled` 是否开启**：

- Redis 版本低于 5.0：拒绝启动
- Redis 可能淘汰 key（设置了 `maxmemory` 且 `maxmemory-policy` 不是 `noeviction`）：默认拒绝启动；把 Redis 设为 `noeviction`（或 `maxmemory 0`），或设置 `[rate_limit] redis_eviction = "accept_eviction_risk"` 接受风险

细节见[访问限流](/reference/config/rate-limit/#redis-的要求)。

## Redis 连不上会怎样

把 `backend` 设成 `redis` 但启动时 Redis 连不上时，行为取决于 [`[deployment].profile`](/reference/config/deployment/)：

- `cluster`：直接返回连接错误并终止启动，避免多个实例悄悄各用各的进程内缓存；编排器可在 Redis 恢复后重试启动
- `single`：改用进程内 memory 缓存继续启动，记录日志并计入 `aster.cache.startup.fallbacks` 指标。此时限流也按单实例计数，直到下次以 Redis 成功启动

如果 Redis backend 已经成功建立，运行期短暂断线会进入受控 fallback/circuit 状态：`/health` 继续表示进程存活，`/health/ready` 返回失败；连接恢复后 backend 会重新变为 ready。

## 对应环境变量

```bash
ASTER__CACHE__BACKEND=memory
ASTER__CACHE__ENDPOINT=redis://127.0.0.1:6379/0
ASTER__CACHE__DEFAULT_TTL=3600
```
