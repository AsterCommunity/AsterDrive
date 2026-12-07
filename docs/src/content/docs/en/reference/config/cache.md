---
description: "AsterDrive config.toml cache fields: cache backend type, Redis connection, key prefix, and notes for sharing a cache across multiple instances."
title: "Cache"
---

:::tip[This page covers `[cache]`]
A single-node deployment can keep the default memory cache. Only consider Redis for multi-instance deployments that need shared cache state.
Not sure whether to introduce Redis? Most single-node deployments do not need it.
:::

```toml
[cache]
backend = "memory"
endpoint = ""
default_ttl = 3600
```

## Keep the Default for Most Deployments

For single-node, NAS, personal, or small-team deployments, the memory cache is enough. **Redis is worth adding only in these two cases**:

- Multi-instance deployments
- Multiple application instances need to share cache data

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `backend` | `"memory"` | `memory` or `redis` |
| `endpoint` | `""` | Redis connection URL, used only when `backend = "redis"` |
| `default_ttl` | `3600` | Default TTL in seconds |

## Redis Authentication

Existing complete URL strings remain compatible:

```toml
endpoint = "redis://encoded-user:encoded-password@cache.internal:6379/0"
```

When the username or password contains reserved characters, prefer raw structured credentials:

```toml
endpoint = { base_url = "redis://cache.internal:6379/0", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

For Redis deployments with a password but no ACL username, use `username = ""`. Do not pre-encode raw credentials, and do not include userinfo in `base_url`; AsterDrive and Forge omit username/password from Debug and configuration serialization. Restrict production configuration permissions, and on Kubernetes prefer mounting the complete configuration from a Secret.

Equivalent structured environment variables:

```bash
ASTER__CACHE__ENDPOINT__BASE_URL=redis://cache.internal:6379/0
ASTER__CACHE__ENDPOINT__USERNAME=
ASTER__CACHE__ENDPOINT__PASSWORD=RAW_PASSWORD
```

## Redis TLS

Use `rediss://` to connect to a Redis that requires TLS:

```toml
endpoint = "rediss://cache.internal:6380/0"
```

TLS uses rustls with the aws-lc-rs crypto provider, the same as the database, SMTP, and outbound HTTP. In a build without a Redis TLS backend, a `rediss://` endpoint fails at startup instead of falling back to plaintext; AsterDrive builds always include TLS.

## What Rate Limiting Requires From Redis

With `backend = "redis"`, Primary startup checks that Redis can hold the shared counters of [rate limiting](/en/reference/config/rate-limit/), **whether or not `[rate_limit].enabled` is on**:

- Redis older than 5.0: startup is refused
- A Redis that may evict keys (`maxmemory` set and `maxmemory-policy` other than `noeviction`): startup is refused by default; set Redis to `noeviction` (or `maxmemory 0`), or accept the risk with `[rate_limit] redis_eviction = "accept_eviction_risk"`

See [rate limiting](/en/reference/config/rate-limit/#redis-requirements) for details.

## What Happens If Redis Is Unreachable

If `backend` is set to `redis` but Redis is unreachable during startup, the behavior depends on [`[deployment].profile`](/en/reference/config/deployment/):

- `cluster`: the connection error is returned and startup stops, so instances never silently use separate process-local caches; the orchestrator can retry after Redis recovers.
- `single`: startup continues on the in-process memory cache, logged and counted in the `aster.cache.startup.fallbacks` metric. Rate limits are then counted per instance until the next startup that reaches Redis.

After a Redis backend has been established successfully, a temporary runtime outage enters a controlled fallback/circuit state: `/health` still reports process liveness while `/health/ready` fails. The backend returns to ready after the connection recovers.

## Environment Variables

```bash
ASTER__CACHE__BACKEND=memory
ASTER__CACHE__ENDPOINT=redis://127.0.0.1:6379/0
ASTER__CACHE__DEFAULT_TTL=3600
```
