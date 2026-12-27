---
description: "AsterDrive reverse proxy deployment: values to align before launch, Caddy / Nginx / Traefik examples, CSP and security headers, WebDAV and WOPI proxy requirements, and launch acceptance."
title: "Reverse Proxy (Required in Production)"
---

AsterDrive does not include a TLS terminator.  
If you plan to expose the site to the public internet, enable WebDAV, or connect an external Office / WOPI service, you **must** put a reverse proxy in front to handle:

- HTTPS certificates
- HTTPS-related security response headers, while preserving the browser page baseline `Content-Security-Policy` returned by AsterDrive
- HTTP to HTTPS redirects
- large file upload body limits
- SSE long-connection timeout and buffering
- WebDAV method / request header passthrough
- frontend static asset cache headers

Do not expose `:3000` directly to the public internet.  
That is only suitable for temporary local or intranet bootstrap. For production launch, bind AsterDrive to an internal address, then expose `443` externally through Caddy / Nginx / Traefik.

The examples on this page proxy to one Primary. Before distributing one public entry across multiple Primaries, follow [Load Balancing and Multi-Instance Deployments](/en/deploy/multi-instance/) for the shared database, Redis, storage, static secrets, readiness, and graceful-drain contract. Do not hide single-instance state behind sticky sessions first.

## Align These Values Before Launch

- Set `Admin -> System Settings -> Site Configuration -> Public Site URL` to a real `https://` origin. Add multiple public domains one by one, for example `https://drive.example.com`.
- Login/session cookies derive `Secure` / `__Host-`, and share password verification cookies derive `Secure`, from the request origin (HTTPS/HTTP) and the public site URL; there is no separate switch.
- The proxy must pass the public protocol correctly (the connection protocol, or `X-Forwarded-Proto` from a trusted proxy) and `Public Site URL` must hold the real `https://` origin; setup from an HTTPS origin bootstraps that origin automatically.
- The home page response headers should include the browser page baseline `Content-Security-Policy` returned by AsterDrive. The proxy must not remove it or overwrite it with an incompatible policy.
- Do not rewrite the site's own baseline CSP into a site-wide `sandbox`.
- The proxy must not block WebDAV methods such as `PROPFIND`, `MOVE`, `COPY`, `LOCK`, and `UNLOCK`.
- The proxy must not overwrite `ETag` / `Cache-Control` returned by thumbnail endpoints.
- The proxy must preserve the real `Host` and correctly pass the public protocol. AsterDrive uses the request Host to perform exact matching against the `Public Site URL` list, then generates sharing, WebDAV, and WOPI URLs for the corresponding domain.
- `network_trust.trusted_proxies` defaults to `["private"]`, covering private-network reverse proxies, Docker bridges and platform forwarding planes; the preset does not include loopback (`127.0.0.0/8`, `::1`), so add it explicitly as `["private", "127.0.0.1", "::1"]` when a host proxy connects over loopback. AsterDrive reads `X-Forwarded-For` only when the connection source matches `trusted_proxies`, walking right to left past trusted addresses; the first untrusted address is the client. Otherwise it ignores forwarded headers and uses the actual connection source. Behind a CDN such as Cloudflare, fill the complete chain as shown in [trusted proxies and CDNs](#trusted-proxies-and-cdns) instead of listing only the last hop.
- Only `X-Forwarded-For` is read. `Forwarded`, `CF-Connecting-IP`, and `X-Real-IP` are ignored and must not be treated as user identity credentials.
- This address list also decides the client IP used by rate limits, audit entries, and session context. See [trusted proxies and CDNs](#trusted-proxies-and-cdns) below and [Rate Limiting](/en/reference/config/rate-limit/).

This page assumes:

- AsterDrive listens on `127.0.0.1:3000`.
- The WebDAV prefix uses the default `/webdav`.
- The domain is `drive.example.com`.

If you changed the listen address, domain, or WebDAV prefix, update the corresponding values in the examples below.

### Multiple Domain Entries

One instance can have multiple public entries, for example:

```text
https://drive.example.com
https://panel.example.com
https://intranet-drive.example.net
```

In the admin panel, still only change `Public Site URL`, with each origin on its own line. The system only accepts exact HTTP(S) origins. Do not include paths, do not write `*`, and do not enter domains you do not control. The first line is the default fallback origin.

When a request enters through `panel.example.com`, and that line is already in the list, the system generates WebDAV, sharing, and WOPI URLs in the form `https://panel.example.com/...`. Unmatched Hosts are not trusted directly; the system falls back to the first line to avoid arbitrary Host header pollution in external links.

## Key Path Quick Reference

| Purpose | Path |
| --- | --- |
| Frontend page / admin panel / sharing page | `/` |
| API | `/api/v1/` |
| SSE storage change stream | `/api/v1/auth/events/storage` |
| WOPI callbacks | `/api/v1/wopi/` |
| WebDAV | `/webdav/` |
| Frontend build assets | `/assets/` |
| Embedded static assets | `/static/` |
| PDF.js assets | `/pdfjs/` |

## Caddy

Caddy is the simplest option and handles HTTPS plus HTTP to HTTPS redirects out of the box.

```txt
drive.example.com {
    encode zstd gzip

    @frontend_assets path /assets/*
    header @frontend_assets Cache-Control "public, max-age=31536000, immutable"

    @embedded_static path /static/* /pdfjs/*
    header @embedded_static Cache-Control "public, max-age=86400"

    reverse_proxy 127.0.0.1:3000 {
        # SSE must flush quickly; do not let the proxy buffer events.
        flush_interval -1
    }
}
```

This configuration already provides:

- automatic HTTPS
- automatic HTTP to HTTPS redirect
- preservation of the baseline CSP returned by AsterDrive for browser pages
- immediate SSE flushing
- whole-site passthrough for WebDAV / WOPI / normal APIs

Notes:

- Caddy does not impose a very small request body limit by default like Nginx often does. If you add your own `request_body` limit, remember to raise it accordingly.
- Thumbnail endpoints return `ETag` and `must-revalidate` themselves. Do not rewrite them here into aggressive cache headers.

## Nginx

With Nginx, you handle HTTPS, redirects, upload size, and SSE yourself.

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 80;
    server_name drive.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl http2;
    server_name drive.example.com;

    ssl_certificate     /etc/letsencrypt/live/drive.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/drive.example.com/privkey.pem;

    # Do not let the proxy truncate large file uploads.
    client_max_body_size 0;

    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $connection_upgrade;
    proxy_request_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
    send_timeout 3600s;

    # Archive downloads are long responses without a known Content-Length.
    # If ModSecurity-nginx is loaded, uncomment the next line. Do not add it otherwise.
    location ~ ^/api/v1/(batch|teams/[^/]+/batch|s/[^/]+)/archive-download/[^/]+$ {
        # modsecurity off;
        proxy_pass http://127.0.0.1:3000;
        proxy_buffering off;
        proxy_cache off;
        add_header X-Accel-Buffering no always;
    }

    location = /api/v1/auth/events/storage {
        proxy_pass http://127.0.0.1:3000;
        proxy_buffering off;
        proxy_cache off;
        add_header X-Accel-Buffering no always;
    }

    location ^~ /assets/ {
        proxy_pass http://127.0.0.1:3000;
        expires 1y;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location ^~ /static/ {
        proxy_pass http://127.0.0.1:3000;
        expires 1d;
        add_header Cache-Control "public, max-age=86400" always;
    }

    location ^~ /pdfjs/ {
        proxy_pass http://127.0.0.1:3000;
        expires 1d;
        add_header Cache-Control "public, max-age=86400" always;
    }

    location / {
        proxy_pass http://127.0.0.1:3000;
    }
}
```

The easiest things to miss in this config are:

- `client_max_body_size 0`
- `proxy_request_buffering off`
- disabling `proxy_buffering` specifically for SSE
- preserving `X-Forwarded-Proto` as `https`, and appending to `X-Forwarded-For` with `$proxy_add_x_forwarded_for` instead of overwriting it
- `X-Real-IP` is only a helper header; AsterDrive does not read it
- `X-Forwarded-For` is only read by the application when the request source matches `trusted_proxies`, walking right to left past trusted proxies
- if another CDN, L4 load balancer, or cloud gateway sits in front of the reverse proxy, list every hop from the server's point of view in `trusted_proxies`; see [trusted proxies and CDNs](#trusted-proxies-and-cdns) for the full setup
- without `trusted_proxies`, AsterDrive uses the actual connection source directly and does not trust client IPs from forwarded headers

### ModSecurity-nginx and large streaming downloads

ModSecurity-nginx v1.0.4 still sets `filter_need_in_memory` and feeds every response chunk through its response body filter even when `SecResponseBodyAccess Off` is configured. Upstream tracks this behavior in [Issue #206](https://github.com/owasp-modsecurity/ModSecurity-nginx/issues/206); the still-unmerged [PR #395](https://github.com/owasp-modsecurity/ModSecurity-nginx/pull/395) adds a `modsecurity_response_body off` directive.

As a result, large ZIP streams without a `Content-Length` are copied unnecessarily inside the WAF path, and affected builds can terminate the connection near 512 MiB. `SecResponseBodyAccess Off` alone does not bypass the connector's response filter. With v1.0.4, use `modsecurity off` only in the archive-stream location shown above. Because the expression requires a ticket after `/archive-download/`, the `POST .../archive-download` request that creates the ticket remains protected by the WAF.

For diagnosis, first download the same ticket directly from AsterDrive on port `3000`, then use the public hostname. If the direct ZIP is complete, the public route stops at a repeatable byte boundary, and the AsterDrive log contains `write archive stream chunk: broken pipe`, the downstream proxy/WAF closed the connection; storage reads and ZIP construction are not the source.

If you create a separate `location` for `/webdav/`, do not add `limit_except` to restrict methods. Otherwise clients such as Finder, Windows, and rclone may not work correctly with WebDAV.

## Traefik

Traefik is better suited to Docker / Compose scenarios.  
It has two parts:

- Traefik's static configuration: entrypoints, HTTPS, and timeouts
- AsterDrive container labels: Host routing and forwarding port

### `traefik.yml`

```yaml
entryPoints:
  web:
    address: ":80"
    http:
      redirections:
        entryPoint:
          to: websecure
          scheme: https
  websecure:
    address: ":443"
    transport:
      respondingTimeouts:
        readTimeout: 0s
        writeTimeout: 0s
        idleTimeout: 3600s

providers:
  docker:
    exposedByDefault: false

certificatesResolvers:
  letsencrypt:
    acme:
      email: ops@example.com
      storage: /letsencrypt/acme.json
      httpChallenge:
        entryPoint: web
```

Settings such as `readTimeout: 0s` are important.  
Otherwise, large uploads and SSE can time out at the proxy layer first.

### `docker-compose.yml` Labels

```yaml
services:
  asterdrive:
    image: ghcr.io/astercommunity/asterdrive:latest
    labels:
      - traefik.enable=true

      - traefik.http.routers.asterdrive.rule=Host(`drive.example.com`)
      - traefik.http.routers.asterdrive.entrypoints=websecure
      - traefik.http.routers.asterdrive.tls=true
      - traefik.http.routers.asterdrive.tls.certresolver=letsencrypt
      - traefik.http.routers.asterdrive.service=asterdrive

      - traefik.http.routers.asterdrive-assets.rule=Host(`drive.example.com`) && (PathPrefix(`/assets/`) || PathPrefix(`/static/`) || PathPrefix(`/pdfjs/`))
      - traefik.http.routers.asterdrive-assets.entrypoints=websecure
      - traefik.http.routers.asterdrive-assets.tls=true
      - traefik.http.routers.asterdrive-assets.tls.certresolver=letsencrypt
      - traefik.http.routers.asterdrive-assets.priority=100
      - traefik.http.routers.asterdrive-assets.middlewares=asterdrive-static-cache
      - traefik.http.routers.asterdrive-assets.service=asterdrive

      - traefik.http.middlewares.asterdrive-static-cache.headers.customresponseheaders.Cache-Control=public, max-age=86400

      - traefik.http.services.asterdrive.loadbalancer.server.port=3000
```

Traefik fills common `X-Forwarded-*` headers by default.  
What you need to watch:

- `web` must redirect to `websecure`
- `websecure` timeouts must not be too short
- do not use a headers middleware to overwrite the page CSP returned by AsterDrive
- do not wrap WebDAV or thumbnail routes in another middleware that overwrites response headers

If you want `/assets/` to use more aggressive `immutable` caching, split out a separate router. Avoid applying strong caching to all `/api/v1/*`, because that may cache dynamic API responses and cause problems.

## CSP / Security Response Headers

AsterDrive now automatically returns a browser page baseline `Content-Security-Policy` for frontend HTML.
The reverse proxy should **preserve it**, not casually overwrite it with a narrower policy. If a security scanner still reports "no CSP", first check whether the proxy removed the upstream response header, or whether the scan only hit static asset / API paths.

### Separate the Two CSP Types First

Production now has two different policy layers that must be kept distinct:

- **Site page baseline CSP**: used for HTML pages such as `/`, admin panel, and sharing pages. It mainly restricts script, style, image, iframe, worker, and other resource loading sources.
- **Dangerous file inline sandbox CSP**: used for raw inline responses of files with script capability. The backend currently adds `Content-Security-Policy: sandbox` only to responses such as `text/html`, `application/xhtml+xml`, and `image/svg+xml`.

`sandbox` itself is a **Document directive**. It is suitable for restricting document contexts, not a general solution for "turn every file into `sandbox`".  
If you rewrite the site's own baseline CSP into a site-wide `sandbox`, normal HTML such as the login page, admin panel, and sharing pages will also enter a sandbox. Scripts, forms, storage, and same-origin capabilities become unavailable, breaking core site functionality.

Deployment should follow these principles:

- The reverse proxy preserves the **baseline CSP** returned by AsterDrive for site pages.
- Do not rewrite the whole site's `Content-Security-Policy` to `sandbox`.
- Do not remove the upstream `Content-Security-Policy` returned for dangerous inline files at the proxy layer.
- If both proxy layer and application layer return CSP, browsers enforce **both** policies. This is allowed, but the effective result is the stricter combination.

The current page baseline policy is:

```text
default-src 'self';
base-uri 'self';
object-src 'none';
frame-ancestors 'self';
script-src 'self';
style-src 'self' 'unsafe-inline';
img-src 'self' data: blob: http: https:;
font-src 'self' data:;
connect-src 'self' http: https: ws: wss: blob:;
media-src 'self' blob:;
worker-src 'self' blob:;
frame-src 'self' http: https:;
manifest-src 'self';
```

This policy is based on current frontend behavior. Confirm impact before changing it:

- `script-src 'self'` allows only same-origin external scripts; custom frontends must not use inline scripts (set `[frontend] csp` explicitly if a custom policy is needed).
- `style-src 'unsafe-inline'` must remain for now; the frontend uses runtime inline styles and dynamic `<style>`, and removing it may break styling.
- `img-src 'self' data: blob: http: https:` and `media-src 'self' blob:` must remain; thumbnails, image / video preview, avatar cropping, and external-link icons use these sources.
- `connect-src 'self' http: https: ws: wss: blob:` must remain; presigned upload / download, remote followers, and realtime push use these.
- `worker-src 'self' blob:` must remain; PDF preview uses workers, and some build styles use blob workers.
- `frame-src 'self' http: https:` must remain; external preview applications and WOPI entries may use cross-origin iframes.

If you must overwrite CSP at the gateway layer, start by copying the policy above, then tighten it according to your real deployment. Do not directly apply a generic template that only allows `connect-src 'self'`; presigned upload, external preview, or follower nodes can easily be blocked by that.

When tightening further, first run `Content-Security-Policy-Report-Only` through a real acceptance pass, then switch to enforcement mode.  
At minimum, test login, upload, PDF preview, text preview, sharing page, avatar, and external preview application / WOPI once.

## Do Not Miss These When Proxying WebDAV

If the proxy is whole-site passthrough, WebDAV is usually fine.  
Problems usually come from manually added restrictions:

- restricting `PROPFIND`, `LOCK`, or `UNLOCK`
- removing headers such as `Authorization` or `Destination`
- changing `/webdav/` to another prefix without updating client addresses too

If you change `[webdav].prefix = "/dav"`, update both the proxy layer and client addresses to `/dav/`.

## Extra Requirements for WOPI / Office Callbacks

If you integrate OnlyOffice, Collabora, or another WOPI service, confirm two more things:

- `public_site_url` must include a real HTTPS origin that the WOPI host can connect back to. If there are multiple entries, add them one by one to `Public Site URL`.
- The external Office service must be able to access `https://your-domain/api/v1/wopi/...`.

The most common symptoms are:

- opener buttons are visible, but loading fails after clicking
- the Office page opens, but cannot read the file
- the file opens, but cannot save back to AsterDrive

## Preserve Revalidation Semantics for Thumbnail Cache

AsterDrive thumbnail endpoints already return:

- `ETag`
- `Cache-Control: public/private, max-age=0, must-revalidate`

So the proxy layer should:

- preserve these response headers
- allow the browser to use `If-None-Match` for 304 revalidation

Do not:

- rewrite thumbnails to `immutable`
- remove `ETag`
- force CDN caching for hours without revalidation

## trusted proxies and CDNs

AsterDrive uses the client IP for rate limits, audit entries, and session origin checks. `network_trust.trusted_proxies` defaults to `["private"]`, expanding to RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), RFC 6598 shared address space (`100.64.0.0/10`) and RFC 4193 unique local addresses (`fc00::/7`), so a reverse proxy on a private network, a Docker bridge gateway or a platform forwarding plane resolves the client from `X-Forwarded-For` by default. The preset does not include loopback (`127.0.0.0/8`, `::1`); a host proxy connecting over loopback needs `["private", "127.0.0.1", "::1"]`. When the service faces the internet directly, public peers are outside the preset, so behavior is unchanged: keep the default or write `[]` to be explicit. Behind a CDN, list the CDN ranges and proxy addresses in `trusted_proxies` just as before.

:::tip[Shared LAN or container networks]
The private preset trusts every private peer, so other machines on the same network can write `X-Forwarded-For`; that shares rate-limit buckets and records inaccurate audit IPs. This is rare in ordinary NAT or LAN setups; when untrusted peers can reach the listening port, prefer `[]` or list only your own proxy addresses. Entries that duplicate what the preset covers, such as `["private", "10.0.0.0/8"]`, are refused at startup by Forge's `CoveredByPreset`; use one form or the other.
:::

:::caution[When the proxy is not in trusted_proxies]
Every client is seen as the proxy's exit address (one or a few of them) and shares one rate-limit bucket, and audit entries record the proxy's address for everyone. An admin page that loads several lists at once may also hit the rate limit quickly.
:::

### How the client address is chosen

| Case | Result |
| --- | --- |
| The peer is not in `trusted_proxies` | The peer is the client; all forwarding headers are ignored |
| The peer is trusted | `X-Forwarded-For` is read from right to left, skipping trusted addresses; the first untrusted address is the client |
| The peer is trusted, but `X-Forwarded-For` is missing, empty or malformed, or every address in it is trusted | The peer address is used |

- Only `X-Forwarded-For` is read. `Forwarded`, `CF-Connecting-IP`, and `X-Real-IP` are not.
- `X-Forwarded-Proto` and `X-Forwarded-Host` are likewise honored only from a trusted peer, using their last value; they decide which site a request comes from.
- An entry is a single address (`192.0.2.10`) or a network (`10.0.0.0/8`, `2001:db8::/32`). Any entry that is not a valid address, including one with surrounding whitespace, refuses the startup and names the entry's position.
- An IPv4-mapped address that a dual-stack listener reports, such as `::ffff:172.17.0.1`, is compared as IPv4, so an IPv4 entry matches it.

Each proxy hop appends the peer address it saw to the end of `X-Forwarded-For`. Every hop in the chain therefore has to be trusted for the client address to make it through.

### The forwarding-header warning in the log

When the peer is not in `trusted_proxies` but the request carries `X-Forwarded-For`, `Forwarded`, `X-Forwarded-Proto`, or `X-Forwarded-Host`, the service logs one `WARN`: the headers are ignored, both the client address and request origin resolve to the peer address, and the line names which headers were present and the peer's class (loopback, private, or public, never the address); it also points at the `private` keyword for a proxy on a private network. Each process logs it once per `trusted_proxies` list, not once per request.

When you see this warning, check for a missing proxy hop: if the peer really is your own proxy, gateway, or CDN, add its address or network to `trusted_proxies` (`private` covers private peers; write `127.0.0.1` / `::1` for loopback); if the peer is an ordinary client, it should not send these headers and ignoring them is correct.

### What to list, by deployment

| Deployment | Peer the service sees | `trusted_proxies` |
| --- | --- | --- |
| Directly on the internet, no proxy | The client (public) | Keep the default (`["private"]` excludes public peers), or write `[]` to be explicit |
| Reverse proxy and service both on the host, talking over loopback | `127.0.0.1` or `::1` | `["private", "127.0.0.1", "::1"]` (the preset excludes loopback), or just `["127.0.0.1", "::1"]` |
| Service in a Docker container, reverse proxy on the host | The Docker network's gateway, such as `172.17.0.1` | Keep the default, or list the gateway address |
| Reverse proxy also in a container, on the same Docker network as the service | The proxy container's address (changes when it is recreated) | Keep the default, or list the network's subnet |
| Shared LAN, VPC, or cluster network where untrusted peers can reach the listening port | Private addresses | Prefer `[]` or only your own proxy addresses |
| Cloudflare forwards to a reverse proxy, which forwards to the service | The reverse proxy | The reverse proxy's address plus all Cloudflare ranges (the default excludes public CDN ranges) |
| Cloudflare forwards to the service directly | A Cloudflare node | All Cloudflare ranges |

`127.0.0.1` fits only the loopback case. When the service runs on a Docker bridge network, a proxy on the host connects through the gateway, and the container sees the gateway address, not `127.0.0.1`.

### Docker gateway and subnet

With `docker compose` the network is usually named `<project>_default`. Find the network the service is on, then its gateway and subnet:

```bash
docker inspect <container> --format '{{range $name, $net := .NetworkSettings.Networks}}{{$name}} {{$net.Gateway}}{{"\n"}}{{end}}'
docker network inspect <network> --format '{{range .IPAM.Config}}{{.Gateway}} {{.Subnet}}{{"\n"}}{{end}}'
```

The default `private` preset already covers Docker gateways; to be explicit or narrower, list the gateway address, for example:

```toml
[network_trust]
trusted_proxies = ["172.18.0.1"]
```

Trusting a whole subnet lets every other container on that network write `X-Forwarded-For`. Keep only your own services on it.

### Cloudflare in front of a reverse proxy

The chain is "client → Cloudflare → reverse proxy → AsterDrive". Cloudflare writes the client's address into `X-Forwarded-For`, and the reverse proxy appends the Cloudflare node's address. Reading from the right, both the reverse proxy and the Cloudflare node must be trusted to reach the client's address.

Cloudflare's official lists are authoritative:

- <https://www.cloudflare.com/ips-v4>
- <https://www.cloudflare.com/ips-v6>
- Overview: <https://www.cloudflare.com/ips/>

This command prints the configuration with the reverse proxy's address first (here the service runs in Docker and the gateway is `172.18.0.1`):

```bash
{
  echo '[network_trust]'
  echo 'trusted_proxies = ['
  echo '  "172.18.0.1",'
  for list in ips-v4 ips-v6; do
    curl -fsS "https://www.cloudflare.com/$list"
    echo
  done | sed '/^$/d; s/.*/  "&",/'
  echo ']'
}
```

Cloudflare changes its ranges occasionally; sync with the official lists regularly. Clients arriving through a missing range share one bucket.

Nginx example:

```nginx
location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

- Set `X-Forwarded-For` with `$proxy_add_x_forwarded_for`, which appends to the existing chain. Do not use `$remote_addr`: it overwrites the client address Cloudflare wrote, and every client becomes a Cloudflare node.
- `X-Forwarded-Proto` carries the protocol of the Cloudflare-to-Nginx leg. Use Cloudflare's Full (strict) SSL mode so that leg is HTTPS too and the service sees an `https` origin.

### Check

After configuring, sign in to the site from two devices on different networks, then look up the IPs of both sign-ins in the admin audit log. If both show the proxy's or Cloudflare's address, a hop in the chain is still missing from the list; if each shows its own public address, the configuration is correct.

## Minimum Post-Launch Acceptance

1. The browser can log in normally through `https://your-domain/`.
2. The home page response headers include the browser page baseline `Content-Security-Policy` returned by AsterDrive, and the proxy has not removed it or overwritten it with an incompatible policy.
3. Every line in `Admin -> System Settings -> Public Site URL` is a real `https://` origin. If there are multiple public domains, log in through each one and confirm WebDAV addresses and sharing links use the current domain.
4. Upload a large file and confirm it is not truncated by the proxy.
5. Open two browser tabs and confirm file changes refresh through SSE.
6. If WebDAV is enabled, connect once with a real client.
7. If WOPI is enabled, open and save a real Office file once.
