---
description: "AsterDrive config.toml rate-limit fields: the auth, public, API, and write tiers, shared counting on Redis, behavior during a Redis outage, and trusted proxies."
title: "Rate Limiting"
---

:::tip[This page covers `[rate_limit]` and `[network_trust]`]
Disabled by default. After enabling it, AsterDrive rate-limits authentication, public access, APIs, and write operations by source IP.
**It can be used behind a reverse proxy, but you must configure `network_trust.trusted_proxies`**. Without it, the application only sees the proxy IP and can easily treat all users as the same source.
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

## When to Enable It

- The service is exposed directly to the public internet
- You want to slow brute-force attempts on login entry points
- You want to slow frequent probing of public share pages
- You want to control burst pressure from high-cost write operations

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `enabled` | `false` | Master switch; when off, none of the four tiers is enforced |
| `redis_eviction` | `"require_no_eviction"` | How to treat a Redis that may evict keys when `[cache]` uses Redis; see [Redis Requirements](#redis-requirements) |
| `auth` / `public` / `api` / `write` | See the example above | The four tiers, each with `seconds_per_request` and `burst_size` |

## What the Four Tiers Cover

| Tier | Purpose | While Redis is unavailable |
| --- | --- | --- |
| `auth` | Sensitive operations such as login, registration, token refresh, and share password verification | Refuses requests (`429`) |
| `public` | Public share pages and anonymous access | Falls back to each instance's local counter |
| `api` | Most daily operations by logged-in users | Falls back to each instance's local counter |
| `write` | High-cost write operations such as batch operations and admin-console actions | Falls back to each instance's local counter |

## How to Understand the Two Knobs

| Setting | Purpose |
| --- | --- |
| `seconds_per_request` | Seconds between allowance refills; must be greater than `0` |
| `burst_size` | Number of burst requests allowed in a short time (the bucket capacity); must be greater than `0` |

A value of `0` fails configuration load.

Example:

```toml
[rate_limit.auth]
seconds_per_request = 2
burst_size = 5
```

The same source IP can **send 5 authentication-related requests in a row first**, then its allowance refills at "one request every 2 seconds". Limits use the GCRA algorithm: over any interval of `t` seconds, at most `burst_size + t / seconds_per_request` requests are admitted, with no burst at fixed window boundaries.

## Login Failure Backoff

With rate limiting enabled, every local password check also has a failure backoff: web login, the password change, linking an external identity by password, and WebDAV Basic Auth. It is keyed by the identifier together with the client source (an IPv4 address, or an IPv6 /64), resolved through `trusted_proxies` like the tiers:

- From the 3rd failure within 15 minutes, that identifier is refused from that source for 2 s, doubling up to 60 s; a successful check resets it.
- Unknown identifiers back off exactly like wrong passwords, and refused attempts do not extend the backoff.
- The same identifier from another source is not held, so a third party cannot lock the owner out; spraying one identifier from many sources is bounded by the `auth` tier per source.
- A username and an email address are separate identifiers, and WebDAV account names have their own, so none of them share a backoff.

A refused attempt answers `429` with the error code `rate_limited`, the same for known and unknown identifiers (WebDAV: `401` with `Retry-After`, which clients understand). The counts live in `[cache]`: shared across instances on Redis.

A request without a client address (no peer address, for example on a Unix socket listener) is counted under `127.0.0.1`, as the tiers do: all such requests share one source. Put such a listener behind a proxy that connects over TCP, or list it in `trusted_proxies` and forward the client address.

## What Users See After It Triggers

- The server returns `429 Too Many Requests` with the error code `rate_limited`
- The response includes `Retry-After` and `X-RateLimit-After` headers with the same value in seconds
- The frontend shows "Try again later"

## Where Counts Are Kept

All four tiers count on the cache configured in `[cache]`:

| Cache | Counting scope |
| --- | --- |
| `backend = "memory"` | Each instance counts on its own |
| `backend = "redis"` | Every instance shares one count, so a client has one allowance across the cluster; time comes from the Redis server clock |
| `backend = "redis"`, but a `single` deployment could not reach Redis at startup and fell back to the memory cache | Each instance counts on its own until the next startup that reaches Redis |

The `rate limiting started` startup log line carries `scope` and `backend` fields that show which one is in effect. A `cluster` deployment that cannot reach Redis at startup refuses to start instead of falling back; see [Cache](/en/reference/config/cache/#what-happens-if-redis-is-unreachable).

### While Redis Is Unavailable at Run Time

For an instance that started on Redis, while Redis is temporarily unavailable:

- `auth` refuses requests with `429` and a `Retry-After` of one `seconds_per_request` period. It guards credentials; counting per instance would multiply the guessing budget by the number of instances.
- `public`, `api`, and `write` keep serving with each instance's local counter. With `N` instances, one client may get up to `N × burst_size` at once.

Shared counting resumes automatically when Redis recovers; no restart is needed.

## Redis Requirements

Whenever `[cache].backend = "redis"`, Primary startup checks the following, **whether or not `enabled` is on**:

- **Version**: Redis 5.0 or later; otherwise startup is refused.
- **Eviction**: rate-limit counts are accurate only while Redis keeps each key until it expires. With `maxmemory` set and a `maxmemory-policy` other than `noeviction`, an evicted count starts again with a full allowance, admitting up to one extra `burst_size`.

`redis_eviction` decides how the second check is treated:

| Value | Behavior |
| --- | --- |
| `require_no_eviction` (default) | Starts only with `maxmemory 0` or `maxmemory-policy noeviction`; if either value cannot be read, startup is refused as well |
| `accept_eviction_risk` | Starts anyway and logs one warning; for a Redis that also serves as a general cache with eviction |

The check runs only at startup. Put `noeviction` in Redis's own configuration so a Redis restart does not change it back.

## Metrics

When metrics export is enabled (see [monitoring](/en/ops/monitoring/)), rate limiting and the cache export these counters (Prometheus names in parentheses):

| Metric | Labels | Meaning |
| --- | --- | --- |
| `aster.http.rate_limit.decisions` (`aster_http_rate_limit_decisions_total`) | `tier`, `outcome` (`admitted` / `limited` / `refused`), `source` (`process` / `shared` / `local_fallback`) | The rate-limit decision for each request |
| `aster.cache.gcra.events` (`aster_cache_gcra_events_total`) | `event` (`redis_unavailable` / `fallback_used` / `capacity_exhausted`), `source` | Rate-limit counting hit an unavailable Redis, used the local fallback, or found the local counter table full |
| `aster.cache.redis.circuit.transitions` (`aster_cache_redis_circuit_transitions_total`) | `state`, `reason` | Redis circuit-breaker state changes |
| `aster.cache.redis.command.failures` (`aster_cache_redis_command_failures_total`) | `operation` | Failed Redis commands |
| `aster.cache.startup.fallbacks` (`aster_cache_startup_fallbacks_total`) | — | Redis was unavailable at startup and the memory cache was used |

The `tier` label values are `com.astercosm.drive.rate-limit.auth`, `...public`, `...api`, and `...write`.

## How to Configure It Behind a Reverse Proxy

The default `[network_trust].trusted_proxies = []` is the safest configuration. AsterDrive ignores `X-Forwarded-For` and rate-limits by the actual connection source IP, which prevents forged XFF from bypassing limits. Behind a reverse proxy, however, the server usually sees only the proxy address. See [reverse proxy](/en/deploy/reverse-proxy/#align-these-values-before-launch) for the full reverse proxy deployment notes.

If your deployment uses:

- Nginx / Caddy reverse proxy to AsterDrive
- Docker bridge networking
- Any topology where all requests enter through the same proxy address

Then put the proxy IPs / CIDRs **that you control** into `trusted_proxies`:

```toml
[network_trust]
trusted_proxies = ["127.0.0.1", "172.16.0.0/12"]

[rate_limit]
enabled = true
```

The rules:

- AsterDrive reads `X-Forwarded-For` only when the connection source IP matches `trusted_proxies`
- It walks the header from right to left, skipping every address inside `trusted_proxies`; the first untrusted address is the client IP. Anything further left was written by the client and is never used. If the chain contains an entry that cannot be parsed, the actual connection IP is used.
- When the connection source is not trusted, `X-Forwarded-For` is ignored and the actual connection IP is still used for rate limiting
- Each `trusted_proxies` entry must be a single IP or a CIDR, such as `127.0.0.1`, `10.0.0.0/8`, `172.16.0.0/12`, or `::1`. **An invalid entry (a hostname, an empty string, surrounding spaces, an out-of-range prefix length) fails configuration load**; it is not skipped.
- Do not add public network ranges you do not control. That is equivalent to trusting someone else to report the real IP for you.
- This `trusted_proxies` list also affects client-IP reuse checks in authentication sessions, so it must match your actual reverse proxy topology. Do not configure it only for rate limiting while ignoring login safety.

If you do not want to handle this at the application layer, you can keep AsterDrive rate limiting disabled and delegate it to the reverse proxy, such as Nginx `limit_req`, Caddy `rate_limit`, or Traefik `RateLimit` middleware. Avoid configuring both sides too tightly, or troubleshooting becomes confusing.

## Multi-Instance Counting Boundary

- When `[cache]` uses Redis, the `auth`, `public`, `api`, and `write` tiers share one count across all Primaries.
- While Redis is unavailable at run time, `public`, `api`, and `write` count per instance, so one client may get up to `N × burst_size` at once; `auth` refuses.
- WebDAV Basic Auth source-IP limiting uses the `[rate_limit.auth]` values in its own buckets (`com.astercosm.drive.rate-limit.webdav-auth`), so WebDAV clients and web login do not drain each other. It counts like `auth`: shared on Redis, refusing while Redis is unavailable. Only a password check counts; a WebDAV request with an already verified credential does not.

When you need a strict global quota that must not loosen during a Redis outage, enforce it at the Ingress, API gateway, or load-balancer layer. Application limits can remain as a second layer of protection. See [Load Balancing and Multi-Instance Deployments](/en/deploy/multi-instance/#rate-limit-scope-across-instances) for the complete entry contract.

## Practical Notes

- Start conservatively when enabling it for the first time. Do not set `burst_size` too low.
- When exposing public share pages, pay extra attention to `auth` and `public`.
- Behind a reverse proxy, first confirm that `trusted_proxies` covers the hop that proxies to AsterDrive. It is not necessarily the public ingress IP.
- In multi-instance deployments, run Redis with `noeviction` rather than relying on `accept_eviction_risk`.
- If unsure, observe it in a test environment for a while before enabling it in production.
