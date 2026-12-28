---
description: "AsterDrive config.toml 访问限流配置字段：登录、注册、WebDAV 等接口的限流规则、触发行为和豁免边界。"
title: "访问限流"
---

:::tip[这一篇覆盖 `[rate_limit]` 和 `[network_trust]`]
默认只开启 `auth` 档，其余档位默认关闭。打开后按访问来源 IP 对登录、公开访问、API、写操作分别限流。
**`network_trust.trusted_proxies` 缺省为 `["private"]`**，私网反向代理、Docker 网桥和平台转发面默认即可；预设不含 loopback（`127.0.0.1`、`::1`），宿主机代理经 loopback 连接时请显式补上。放在 CDN 后面时要把 CDN 网段和代理地址都列进去，见 [反向代理 — trusted proxies 与 CDN](/deploy/reverse-proxy/#trusted-proxies-与-cdn)。
:::

```toml
[network_trust]
trusted_proxies = ["private"]

[rate_limit]
redis_eviction = "require_no_eviction"

[rate_limit.auth]
enabled = true
seconds_per_request = 2
burst_size = 5

[rate_limit.public]
enabled = false
seconds_per_request = 1
burst_size = 30

[rate_limit.api]
enabled = false
seconds_per_request = 1
burst_size = 120

[rate_limit.write]
enabled = false
seconds_per_request = 2
burst_size = 10
```

每个档位都有自己的 `enabled` 开关。默认只有 `auth` 档开启（登录、注册、刷新令牌、分享密码校验和 WebDAV 账号认证入口都会返回 429 超过默认 `auth` 档限制），其余档位关闭。旧版本写的全局 `[rate_limit] enabled = true/false` 会在读取时一次性换算成各档开关并在启动日志记录一条 WARN，请改成新写法。

默认只开启 `auth` 档、其余三档关闭是有意取舍：`auth` 覆盖登录、注册、令牌刷新等凭据入口；`public`、`api`、`write` 是否在应用层限流取决于部署规模，严格的全局限流应放在 Ingress/LB 层（见[生产上线检查](/ops/launch-checklist/)与[负载均衡与多实例](/deploy/multi-instance/#限流在-redis-cache-下是全局计数)）。

## 什么时候建议开

- `auth` 档默认开启：拦登录入口的暴力尝试，一般保持开启
- 服务直接暴露在公网，需要限制匿名访问时开启 `public`
- 想限制已登录用户的 API 请求频率时开启 `api`
- 想控制高成本写操作的瞬时压力时开启 `write`

## 四组规则分别管什么

| 分组 | 作用 |
| --- | --- |
| `auth` | 登录、注册、刷新令牌、分享密码验证等敏感操作 |
| `public` | 公开分享页和匿名访问 |
| `api` | 已登录用户的大多数日常操作 |
| `write` | 批量操作、管理后台等高成本写操作 |

## 两个旋钮怎么理解

| 设置项 | 作用 |
| --- | --- |
| `seconds_per_request` | 平均多久允许一次请求（令牌补充速率） |
| `burst_size` | 短时间内允许的突发请求数（令牌桶上限） |

例：

```toml
[rate_limit.auth]
seconds_per_request = 2
burst_size = 5
```

同一来源 IP 在认证类访问上可以**先连续发出 5 个请求**，之后按"每 2 秒一个"补充配额。

## 触发后用户看到什么

- 服务端返回 `429 Too Many Requests`
- 响应头带 `Retry-After`
- 前端会显示"稍后再试"

## 反向代理后面怎么配

缺省 `[network_trust].trusted_proxies = ["private"]` 会展开为 RFC 1918（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）、RFC 6598 共享地址（`100.64.0.0/10`）和 RFC 4193 唯一本地地址（`fc00::/7`），所以私网反向代理、Docker 网桥和平台转发面默认即可从 `X-Forwarded-For` 取出客户端 IP。预设不含 loopback（`127.0.0.0/8`、`::1`），宿主机代理经 loopback 连接时请显式写 `["private", "127.0.0.1", "::1"]`；服务直接暴露在公网时默认即可（公网对端不在预设里），想显式表达可写 `[]`。显式 `trusted_proxies = []` 表示谁都不信，所有转发头都会被忽略。反向代理部署的完整说明见 [反向代理](/deploy/reverse-proxy/#上线前先对齐这几个值) 和 [trusted proxies 与 CDN](/deploy/reverse-proxy/#trusted-proxies-与-cdn)。

如果你的部署是：

- Nginx / Caddy 反代到 AsterDrive
- Docker 网桥
- 任何让所有请求都从同一个代理地址进入的网络拓扑

私网场景默认即可；需要补充 loopback 或收紧范围时，把代理链上**每一跳你自己控制的代理 IP / CIDR** 放进 `trusted_proxies`：

```toml
[network_trust]
trusted_proxies = ["private", "127.0.0.1", "::1"]
```

规则很简单：

- 只有连接来源 IP 命中 `trusted_proxies` 时，AsterDrive 才会读取 `X-Forwarded-For`：从右往左跳过可信地址，第一个不可信地址就是客户端 IP
- 连接来源不可信时，`X-Forwarded-For` 会被忽略，继续按实际连接 IP 限流；此时请求带着转发头会记录一条 `WARN`（每个进程每份配置一次），提示检查是否漏了代理跳
- 只认 `X-Forwarded-For`；`Forwarded`、`CF-Connecting-IP` 和 `X-Real-IP` 都不读
- `trusted_proxies` 支持单 IP、CIDR 和 `private` 关键字，例如 `127.0.0.1`、`10.0.0.0/8`、`172.16.0.0/12`；无效条目（包括前后带空白）会拒绝启动并指出第几条；`["private", "10.0.0.0/8"]` 这类与预设范围重复的写法会以 `CoveredByPreset` 拒绝启动
- 不要把不受你控制的公网段放进去，这等于相信别人帮你报真实 IP。CDN 回源场景要同时列出 CDN 公布的网段和反向代理地址，按 [反向代理 — trusted proxies 与 CDN](/deploy/reverse-proxy/#trusted-proxies-与-cdn) 配置
- 私网预设信任所有私网对端，共享内网或容器网络里的其他机器也能写 `X-Forwarded-For`；如果监听端口所在网络存在不可信对端，建议写 `[]` 或只列自己的代理地址
- 这组 `trusted_proxies` 也会影响认证会话里按客户端 IP 做的复用判断和审计记录，所以它必须和你的真实反向代理拓扑一致，不能只顾限流不顾登录安全

如果你不想在应用层处理这件事，也可以继续关掉 AsterDrive 限流，把限流交给反向代理（Nginx `limit_req`、Caddy `rate_limit`、Traefik `RateLimit` 中间件）。但不建议两边都配置得很紧，否则排障时容易混淆。

## 多实例计数边界与 Redis 要求

限流档位由 Forge 的 GCRA 限流器执行，计数范围跟随实际构造出的 cache：

- `[cache].backend = "redis"`：各档位在所有 Primary 之间共享一个桶，限额对整个部署生效。Redis 短暂不可用时 `auth` 档使用 `Refuse`（认证请求被拒绝）；`public`、`api`、`write` 档使用本地回退，每个实例各自放行，最坏情况下 N 个实例各允许一份 burst
- `[cache].backend = "memory"`：每个进程各自计数，同一客户端可能分别消耗每个实例的 burst 配额

使用 Redis 作为 cache 时，共享限流器在启动时检查 Redis，失败会拒绝启动：

| 检查 | 要求 |
| --- | --- |
| Redis 版本 | 5.0 及以上（读取 `INFO server`） |
| 驱逐策略 | 默认要求 `maxmemory 0` 或 `maxmemory-policy noeviction`；否则报错并指出实际设置 |
| `[rate_limit].redis_eviction` | `require_no_eviction`（默认）按上一条拒绝启动；`accept_eviction_risk` 允许启动并记录一条警告，但被驱逐的桶最多额外放行 `burst_size` 个请求 |

缓存是 memory 后端时 `redis_eviction` 不生效。多 Primary 的完整入口要求见[负载均衡与多实例](/deploy/multi-instance/#限流在-redis-cache-下是全局计数)。

## 几条经验

- 第一次启用保守一点，`burst_size` 不要设得太小
- 对外开放公开分享页时，重点关注 `auth` 和 `public`
- 反代后确认 `trusted_proxies` 覆盖了代理链上从 AsterDrive 看到的每一跳，CDN 回源场景见 [反向代理 — trusted proxies 与 CDN](/deploy/reverse-proxy/#trusted-proxies-与-cdn)
- 不确定时先在测试环境观察一段时间再上
