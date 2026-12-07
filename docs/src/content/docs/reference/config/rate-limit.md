---
description: "AsterDrive config.toml 访问限流配置字段：认证、公开访问、API、写操作四组规则，Redis 共享计数、故障时的行为和可信代理。"
title: "访问限流"
---

:::tip[这一篇覆盖 `[rate_limit]` 和 `[network_trust]`]
默认关闭。打开后按访问来源 IP 对认证、公开访问、API、写操作分别限流。
**反向代理后面可以用，但要配 `network_trust.trusted_proxies`**——不配的话，应用只能看到代理 IP，很容易把所有用户当成同一个来源。
:::

```toml
[network_trust]
trusted_proxies = []

[rate_limit]
enabled = false
redis_eviction = "require_no_eviction"

[rate_limit.auth]
seconds_per_request = 2
burst_size = 5

[rate_limit.public]
seconds_per_request = 1
burst_size = 30

[rate_limit.api]
seconds_per_request = 1
burst_size = 120

[rate_limit.write]
seconds_per_request = 2
burst_size = 10
```

## 什么时候建议开

- 服务直接暴露在公网
- 想拦登录入口的暴力尝试
- 想拦公开分享页被频繁探测
- 想控制高成本写操作的瞬时压力

## 选项一览

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `enabled` | `false` | 总开关；关闭时四组规则都不生效 |
| `redis_eviction` | `"require_no_eviction"` | `[cache]` 使用 Redis 时，如何对待可能淘汰 key 的 Redis，见 [Redis 的要求](#redis-的要求) |
| `auth` / `public` / `api` / `write` | 见上方示例 | 四组规则，各自有 `seconds_per_request` 和 `burst_size` |

## 四组规则分别管什么

| 分组 | 作用 | Redis 不可用时 |
| --- | --- | --- |
| `auth` | 登录、注册、刷新令牌、分享密码验证等敏感操作 | 拒绝请求（返回 `429`） |
| `public` | 公开分享页和匿名访问 | 改用每个实例自己的本地计数 |
| `api` | 已登录用户的大多数日常操作 | 改用每个实例自己的本地计数 |
| `write` | 批量操作、管理后台等高成本写操作 | 改用每个实例自己的本地计数 |

## 两个旋钮怎么理解

| 设置项 | 作用 |
| --- | --- |
| `seconds_per_request` | 每隔多少秒补充一次配额，必须大于 `0` |
| `burst_size` | 短时间内允许的突发请求数（桶容量），必须大于 `0` |

写 `0` 会让配置加载失败。

例：

```toml
[rate_limit.auth]
seconds_per_request = 2
burst_size = 5
```

同一来源 IP 在认证类访问上可以**先连续发出 5 个请求**，之后按"每 2 秒一个"补充配额。限流使用 GCRA 算法：任意长度为 `t` 秒的时间段内，最多放行 `burst_size + t / seconds_per_request` 个请求，没有固定窗口边界处的突增。

## 登录失败退避

开启限流后，每个校验本地密码的入口都有失败退避：网页登录、修改密码、用密码绑定外部身份，以及 WebDAV Basic Auth。退避按标识符加客户端来源（IPv4 地址，或 IPv6 的 /64）计数，来源和各档限流一样经 `trusted_proxies` 解析：

- 15 分钟内第 3 次失败起，该标识符从该来源的请求会被拒绝 2 秒，之后逐次翻倍，最长 60 秒；成功一次即清零。
- 未知标识符和密码错误一样计数，被拒绝的尝试不会延长退避。
- 同一标识符从其他来源登录不受影响，第三方无法把账号主人锁在外面；从大量来源对一个标识符撞库，会被每个来源上的 `auth` 档限制。
- 用户名和邮箱是两个不同的标识符，WebDAV 账号名也单独计数，彼此不共享退避。

被拒绝的尝试返回 `429`，错误码 `rate_limited`，已注册和未注册的标识符返回完全相同（WebDAV 返回带 `Retry-After` 的 `401`，客户端能识别）。计数存放在 `[cache]` 中，使用 Redis 时多实例共享。

没有客户端地址的请求（没有对端地址，例如通过 Unix socket 监听时）会和各档限流一样按 `127.0.0.1` 计数：这类请求共用一个来源。请让这样的监听位于通过 TCP 连接的代理之后，或者把它加入 `trusted_proxies` 并转发客户端地址。

## 触发后用户看到什么

- 服务端返回 `429 Too Many Requests`，错误码 `rate_limited`
- 响应头带 `Retry-After`，同时带 `X-RateLimit-After`，两者值相同（秒）
- 前端会显示"稍后再试"

## 计数存在哪里

四组规则都在 `[cache]` 配置的缓存上计数：

| 缓存 | 计数范围 |
| --- | --- |
| `backend = "memory"` | 每个实例各自计数 |
| `backend = "redis"` | 所有实例共享同一份计数，一个客户端在整个集群里只有一份配额；时间以 Redis 服务器时钟为准 |
| `backend = "redis"`，但 `single` 部署启动时 Redis 连不上、已回退到内存缓存 | 每个实例各自计数，直到下次以 Redis 成功启动 |

启动日志 `rate limiting started` 会带上 `scope` 和 `backend` 字段，可以确认当前实际用的是哪种。`cluster` 部署启动时连不上 Redis 会直接拒绝启动，不会回退，见[缓存](/reference/config/cache/#redis-连不上会怎样)。

### 运行期间 Redis 不可用

已经以 Redis 启动的实例，在 Redis 暂时不可用时：

- `auth` 拒绝请求，返回 `429`，`Retry-After` 为一个 `seconds_per_request` 周期。它保护的是凭据，如果改成每个实例各自计数，可尝试的次数会随实例数成倍增加
- `public`、`api`、`write` 改用每个实例自己的本地计数继续服务。`N` 个实例时，同一客户端最多可同时获得 `N × burst_size` 的突发配额

Redis 恢复后自动回到共享计数，无需重启。

## Redis 的要求

只要 `[cache].backend = "redis"`，Primary 启动时就会检查下面两项，**不论 `enabled` 是否开启**：

- **版本**：Redis 5.0 及以上，否则拒绝启动
- **淘汰策略**：限流计数只有在 Redis 不会提前淘汰 key 时才准确。如果设置了 `maxmemory` 且 `maxmemory-policy` 不是 `noeviction`，被淘汰的计数会以满配额重新开始，最多多放行一个 `burst_size`

`redis_eviction` 决定如何对待第二项：

| 值 | 行为 |
| --- | --- |
| `require_no_eviction`（默认） | 只有 `maxmemory 0` 或 `maxmemory-policy noeviction` 时才启动；读不到这两项也拒绝启动 |
| `accept_eviction_risk` | 照常启动，记录一条警告；适用于同时兼作普通缓存、需要淘汰的 Redis |

这项检查只在启动时执行，请把 `noeviction` 写进 Redis 自身的配置，避免重启后被改回。

## 指标

启用指标导出时（见[监控](/ops/monitoring/)），限流和缓存会导出这些计数器（括号内为 Prometheus 名称）：

| 指标 | 标签 | 含义 |
| --- | --- | --- |
| `aster.http.rate_limit.decisions`（`aster_http_rate_limit_decisions_total`） | `tier`、`outcome`（`admitted` / `limited` / `refused`）、`source`（`process` / `shared` / `local_fallback`） | 每个请求的限流决定 |
| `aster.cache.gcra.events`（`aster_cache_gcra_events_total`） | `event`（`redis_unavailable` / `fallback_used` / `capacity_exhausted`）、`source` | 限流计数遇到 Redis 不可用、改用本地计数或本地计数表已满 |
| `aster.cache.redis.circuit.transitions`（`aster_cache_redis_circuit_transitions_total`） | `state`、`reason` | Redis 熔断状态切换 |
| `aster.cache.redis.command.failures`（`aster_cache_redis_command_failures_total`） | `operation` | Redis 命令失败 |
| `aster.cache.startup.fallbacks`（`aster_cache_startup_fallbacks_total`） | — | 启动时 Redis 不可用、回退到内存缓存 |

`tier` 标签的值是 `com.astercosm.drive.rate-limit.auth`、`...public`、`...api`、`...write`。

## 反向代理后面怎么配

默认 `[network_trust].trusted_proxies = []` 是最安全的配置：AsterDrive 会忽略 `X-Forwarded-For`，直接按实际连接来源 IP 限流，避免被伪造 XFF 绕过；但在反向代理后面，服务端通常只能看到代理地址。反向代理部署的完整说明见 [反向代理](/deploy/reverse-proxy/#上线前先对齐这几个值)。

如果你的部署是：

- Nginx / Caddy 反代到 AsterDrive
- Docker 网桥
- 任何让所有请求都从同一个代理地址进入的网络拓扑

那就把你**自己控制的代理 IP / CIDR** 放进 `trusted_proxies`：

```toml
[network_trust]
trusted_proxies = ["127.0.0.1", "172.16.0.0/12"]

[rate_limit]
enabled = true
```

规则：

- 只有连接来源 IP 命中 `trusted_proxies` 时，AsterDrive 才会读取 `X-Forwarded-For`
- 读取时从右往左走：跳过所有落在 `trusted_proxies` 里的地址，第一个不受信任的地址就是客户端 IP；它左边的内容由客户端自己填写，不会被采用。链中出现无法解析的条目时，回退到实际连接 IP
- 连接来源不可信时，`X-Forwarded-For` 会被忽略，继续按实际连接 IP 限流
- `trusted_proxies` 的每一项必须是单个 IP 或 CIDR，例如 `127.0.0.1`、`10.0.0.0/8`、`172.16.0.0/12`、`::1`。**写错的条目（主机名、空字符串、带空格、前缀长度越界等）会让配置加载失败**，不会被跳过
- 不要把不受你控制的公网段放进去，这等于相信别人帮你报真实 IP
- 这组 `trusted_proxies` 也会影响认证会话里按客户端 IP 做的复用判断，所以它必须和你的真实反向代理拓扑一致，不能只顾限流不顾登录安全

如果你不想在应用层处理这件事，也可以继续关掉 AsterDrive 限流，把限流交给反向代理（Nginx `limit_req`、Caddy `rate_limit`、Traefik `RateLimit` 中间件）。但不建议两边都配置得很紧，否则排障时容易混淆。

## 多实例计数边界

- `[cache]` 使用 Redis 时，`auth`、`public`、`api`、`write` 四组规则在所有 Primary 之间共享计数
- Redis 运行期间不可用时，`public`、`api`、`write` 暂时按实例计数，同一客户端最多可获得 `N × burst_size` 的突发配额；`auth` 直接拒绝
- WebDAV Basic Auth 的来源 IP 限流使用 `[rate_limit.auth]` 的参数，但有自己的桶（`com.astercosm.drive.rate-limit.webdav-auth`），WebDAV 客户端和网页登录不会互相耗尽额度。计数方式与 `auth` 相同：Redis 上多实例共享，Redis 不可用时拒绝。只有真正校验密码的请求才计数，已验证过凭据的 WebDAV 请求不计数

需要严格全局配额、且 Redis 故障时也不能放宽时，在 Ingress、API gateway 或负载均衡层执行；应用内限流仍可作为第二层保护。多 Primary 的完整入口要求见[负载均衡与多实例](/deploy/multi-instance/#限流的跨实例边界)。

## 几条经验

- 第一次启用保守一点，`burst_size` 不要设得太小
- 对外开放公开分享页时，重点关注 `auth` 和 `public`
- 反代后先确认 `trusted_proxies` 覆盖的是代理到 AsterDrive 的那一跳，不一定是公网入口 IP
- 多实例部署时让 Redis 使用 `noeviction`，不要依赖 `accept_eviction_risk`
- 不确定时先在测试环境观察一段时间再上
