---
description: "AsterDrive config.toml rate-limit fields: throttling rules for login, registration, WebDAV, and other endpoints, trigger behavior, and exemption boundaries."
title: "Rate Limiting"
---

:::tip[This page covers `[rate_limit]` and `[network_trust]`]
Only the `auth` tier is enabled by default; the other tiers are off. After enabling them, AsterDrive rate-limits login, public access, APIs, and write operations by source IP.
**`network_trust.trusted_proxies` defaults to `["private"]`**, so private-network reverse proxies, Docker bridges and platform forwarding planes work by default; the preset excludes loopback (`127.0.0.1`, `::1`), so add it explicitly when a host proxy connects over loopback. Behind a CDN, list the CDN ranges and proxy addresses; see [Reverse Proxy - trusted proxies and CDNs](/en/deploy/reverse-proxy/#trusted-proxies-and-cdns).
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

Each tier has its own `enabled` switch. By default only the `auth` tier is on (login, registration, token refresh, share-password verification, and WebDAV account authentication answer 429 past the default `auth` tier rate); the other tiers are off. The old global `[rate_limit] enabled = true/false` from earlier releases is translated once on read into the per-tier switches with one WARN in the startup log; rewrite it to the new form.

Only the `auth` tier is enabled by default; keeping `public`, `api`, and `write` off is deliberate: `auth` covers credential entry points such as login, registration and token refresh, while whether the other tiers run in-process depends on deployment scale. Strict global quotas belong at the Ingress/LB layer (see [Production Launch Checklist](/en/ops/launch-checklist/) and [Load Balancing and Multi-Instance](/en/deploy/multi-instance/#rate-limits-are-global-with-a-redis-cache)).

## When to Enable It

- The `auth` tier is on by default to slow brute-force attempts on login entry points; generally keep it on
- Enable `public` when the service is exposed directly to the public internet and anonymous access needs limiting
- Enable `api` to limit signed-in API request rates
- Enable `write` to control burst pressure from high-cost write operations

## What the Four Rule Groups Cover

| Group | Purpose |
| --- | --- |
| `auth` | Sensitive operations such as login, registration, token refresh, and share password verification |
| `public` | Public share pages and anonymous access |
| `api` | Most daily operations by logged-in users |
| `write` | High-cost write operations such as batch operations and admin-console actions |

## How to Understand the Two Knobs

| Setting | Purpose |
| --- | --- |
| `seconds_per_request` | Average time between allowed requests, meaning the token refill rate |
| `burst_size` | Number of burst requests allowed in a short time, meaning the token bucket capacity |

Example:

```toml
[rate_limit.auth]
seconds_per_request = 2
burst_size = 5
```

The same source IP can **send 5 authentication-related requests in a row first**, then its quota refills at "one request every 2 seconds".

## What Users See After It Triggers

- The server returns `429 Too Many Requests`
- The response includes a `Retry-After` header
- The frontend shows "Try again later"

## How to Configure It Behind a Reverse Proxy

The default `[network_trust].trusted_proxies = ["private"]` expands to RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), RFC 6598 shared address space (`100.64.0.0/10`) and RFC 4193 unique local addresses (`fc00::/7`), so a private-network reverse proxy, Docker bridge gateway or platform forwarding plane resolves the client IP from `X-Forwarded-For` by default. The preset excludes loopback (`127.0.0.0/8`, `::1`); a host proxy connecting over loopback needs `["private", "127.0.0.1", "::1"]`. A service facing the internet directly keeps the default (public peers are outside the preset) or may write `[]` explicitly. Explicit `trusted_proxies = []` trusts nobody and ignores every forwarding header. See [reverse proxy](/en/deploy/reverse-proxy/#align-these-values-before-launch) and [trusted proxies and CDNs](/en/deploy/reverse-proxy/#trusted-proxies-and-cdns) for the full reverse proxy deployment notes.

If your deployment uses:

- Nginx / Caddy reverse proxy to AsterDrive
- Docker bridge networking
- Any topology where all requests enter through the same proxy address

private networks work with the default; to add loopback or narrow the scope, put **every hop you control** in the proxy chain, as IPs / CIDRs, into `trusted_proxies`:

```toml
[network_trust]
trusted_proxies = ["private", "127.0.0.1", "::1"]
```

The rules are simple:

- AsterDrive reads `X-Forwarded-For` only when the connection source IP matches `trusted_proxies`, walking right to left past trusted addresses; the first untrusted address is the client IP
- When the connection source is not trusted, `X-Forwarded-For` is ignored and the actual connection IP is still used for rate limiting; a request with forwarding headers from that peer logs one `WARN` per process and configuration to flag a possibly missing proxy hop
- Only `X-Forwarded-For` is read; `Forwarded`, `CF-Connecting-IP`, and `X-Real-IP` are not
- `trusted_proxies` supports single IPs, CIDRs and the `private` keyword, such as `127.0.0.1`, `10.0.0.0/8`, and `172.16.0.0/12`; an invalid entry, including one with surrounding whitespace, refuses the startup and names the entry's position; an entry covered by the preset, such as `["private", "10.0.0.0/8"]`, is refused with `CoveredByPreset` at startup
- Do not add public network ranges you do not control. That is equivalent to trusting someone else to report the real IP for you. For a CDN origin, list both the CDN's published ranges and the reverse proxy address as shown in [Reverse Proxy - trusted proxies and CDNs](/en/deploy/reverse-proxy/#trusted-proxies-and-cdns)
- The private preset trusts every private peer, so other machines on a shared LAN or container network can write `X-Forwarded-For`; when untrusted peers can reach the listening port, prefer `[]` or list only your own proxy addresses
- This `trusted_proxies` list also affects client-IP reuse checks in authentication sessions and audit entries, so it must match your actual reverse proxy topology. Do not configure it only for rate limiting while ignoring login safety.

If you do not want to handle this at the application layer, you can keep AsterDrive rate limiting disabled and delegate it to the reverse proxy, such as Nginx `limit_req`, Caddy `rate_limit`, or Traefik `RateLimit` middleware. Avoid configuring both sides too tightly, or troubleshooting becomes confusing.

## Multi-Instance Counting and Redis Requirements

Rate-limit tiers are enforced by Forge's GCRA limiter, and where they count follows the cache actually constructed:

- `[cache].backend = "redis"`: every tier shares one bucket across all Primaries, so the limit holds once for the whole deployment. During a Redis outage `auth` uses `Refuse` (authentication requests fail); the `public`, `api`, and `write` tiers use the local fallback, so each instance admits its own burst (at worst N instances each allow one burst)
- `[cache].backend = "memory"`: each process counts on its own, and the same client may consume the burst allowance of each Primary

With Redis as the cache, the shared limiter checks Redis at startup and refuses startup on failure:

| Check | Requirement |
| --- | --- |
| Redis version | 5.0 or later (reads `INFO server`) |
| Eviction policy | By default `maxmemory 0` or `maxmemory-policy noeviction` is required; otherwise startup fails naming the actual setting |
| `[rate_limit].redis_eviction` | `require_no_eviction` (default) refuses startup per the row above; `accept_eviction_risk` starts anyway with one warning, but a bucket lost to eviction may admit up to `burst_size` extra requests |

With the memory cache `redis_eviction` has no effect. See [Load Balancing and Multi-Instance Deployments](/en/deploy/multi-instance/#rate-limits-are-global-with-a-redis-cache) for the complete entry contract.

## Practical Notes

- Start conservatively when enabling it for the first time. Do not set `burst_size` too low.
- When exposing public share pages, pay extra attention to `auth` and `public`.
- Behind a reverse proxy, confirm that `trusted_proxies` covers every hop from AsterDrive's point of view; for a CDN origin see [Reverse Proxy - trusted proxies and CDNs](/en/deploy/reverse-proxy/#trusted-proxies-and-cdns)
- If unsure, observe it in a test environment for a while before enabling it in production.
