---
description: "AsterDrive 反向代理部署：上线前必须对齐的取值、Caddy / Nginx / Traefik 配置示例、CSP 与安全响应头、WebDAV 与 WOPI 代理要求和上线验收。"
title: "反向代理（生产环境必需）"
---

AsterDrive 不内置 TLS 终端。  
只要你准备把站点暴露到公网、开放 WebDAV，或者接外部 Office / WOPI 服务，前面就**必须**有一层反向代理来负责：

- HTTPS 证书
- HTTPS 相关安全响应头，并保留 AsterDrive 返回的页面基线 `Content-Security-Policy`
- HTTP 到 HTTPS 重定向
- 大文件上传体积限制
- SSE 长连接超时和缓冲
- WebDAV 方法 / 请求头透传
- 前端静态资源缓存头

不要把 `:3000` 直接裸露到公网。  
这只适合本机或内网临时引导；正式上线请把 AsterDrive 绑定到内网地址，然后让 Caddy / Nginx / Traefik 对外暴露 `443`。

本页示例默认代理到一个 Primary。需要让同一个入口分发到多个 Primary 时，先按[负载均衡与多实例](/deploy/multi-instance/)准备共享数据库、Redis、存储、静态密钥、readiness 和 graceful drain，再把 upstream 扩为多实例；不要先靠 sticky session 把单机状态藏在负载均衡器后面。

## 上线前先对齐这几个值

- `管理 -> 系统设置 -> 站点配置 -> 公开站点地址` 填成真实的 `https://` 来源，多个公开域名逐项添加，例如 `https://drive.example.com`
- 登录/会话 Cookie 的 `Secure` / `__Host-` 和分享密码验证 Cookie 的 `Secure` 都由请求来源（HTTPS/HTTP）和公开站点地址自动决定，没有单独开关
- 代理必须正确传递公网协议（连接协议，或 `trusted_proxies` 来源下的 `X-Forwarded-Proto`），并把 `公开站点地址` 填成实际的 `https://` 来源；从 HTTPS 来源完成首次 setup 时会自动写入该来源
- 首页响应头里能看到 AsterDrive 返回的页面基线 `Content-Security-Policy`，代理层没有删掉或覆盖成不兼容的策略
- 不要把站点自己的基线 CSP 直接改成全站 `sandbox`
- 代理层不要拦掉 WebDAV 的 `PROPFIND`、`MOVE`、`COPY`、`LOCK`、`UNLOCK`
- 代理层不要覆盖缩略图接口返回的 `ETag` / `Cache-Control`
- 代理层必须保留真实 `Host`，并正确传递公网协议。AsterDrive 会用请求 Host 在 `公开站点地址` 列表里做精确匹配，生成对应域名的分享、WebDAV 和 WOPI URL
- 缺省 `network_trust.trusted_proxies` 是 `["private"]`，已覆盖私网反向代理、Docker 网桥和平台转发面；但预设不含 loopback（`127.0.0.0/8`、`::1`），宿主机代理经 loopback 连接时要显式写 `["private", "127.0.0.1", "::1"]`。AsterDrive 只在连接来源命中 `trusted_proxies` 时读取 `X-Forwarded-For`，从右往左跳过可信地址，第一个不可信地址就是客户端；否则忽略转发头，按实际连接来源处理。放在 CDN（例如 Cloudflare）后面时，按 [trusted proxies 与 CDN](#trusted-proxies-与-cdn) 填完整链路，不要只填最后一跳
- 只认 `X-Forwarded-For`。`Forwarded`、`CF-Connecting-IP` 和 `X-Real-IP` 都不会读取，也不能当成用户身份凭据
- 这组地址同时决定限流、审计和会话上下文里的客户端 IP。完整规则见下文 [trusted proxies 与 CDN](#trusted-proxies-与-cdn) 和 [访问限流](/reference/config/rate-limit/)

本文默认：

- AsterDrive 监听 `127.0.0.1:3000`
- WebDAV 前缀使用默认值 `/webdav`
- 域名是 `drive.example.com`

如果你改了监听地址、域名或 WebDAV 前缀，把下面配置里的对应值一起改掉。

### 多域名入口

同一个实例可以有多个公开入口，例如：

```text
https://drive.example.com
https://panel.example.com
https://intranet-drive.example.net
```

后台里仍然只改 `公开站点地址` 这一项，但每个来源单独一行。系统只接受精确 HTTP(S) 来源；不要带路径、不要写 `*`、不要填不受你控制的域名。第一行是默认回退来源。

当请求从 `panel.example.com` 进来，并且这一行已经在列表里时，系统会生成 `https://panel.example.com/...` 形式的 WebDAV、分享和 WOPI URL。未匹配到的 Host 不会被直接信任，系统会回退第一行，避免任意 Host 污染对外链接。

## 关键路径速查

| 用途 | 路径 |
| --- | --- |
| 前端页面 / 管理后台 / 分享页 | `/` |
| API | `/api/v1/` |
| SSE 存储变更流 | `/api/v1/auth/events/storage` |
| WOPI 回调 | `/api/v1/wopi/` |
| WebDAV | `/webdav/` |
| 前端构建资源 | `/assets/` |
| 内置静态资源 | `/static/` |
| PDF.js 资源 | `/pdfjs/` |

## Caddy

Caddy 最省事，开箱就能处理 HTTPS 和 HTTP 到 HTTPS 跳转。

```txt
drive.example.com {
    encode zstd gzip

    @frontend_assets path /assets/*
    header @frontend_assets Cache-Control "public, max-age=31536000, immutable"

    @embedded_static path /static/* /pdfjs/*
    header @embedded_static Cache-Control "public, max-age=86400"

    reverse_proxy 127.0.0.1:3000 {
        # SSE 需要尽快 flush，不要让代理层攒着不发
        flush_interval -1
    }
}
```

这份配置已经满足：

- 自动 HTTPS
- 自动 HTTP 到 HTTPS 跳转
- 浏览器页面保留 AsterDrive 返回的基线 CSP
- SSE 立即刷出
- WebDAV / WOPI / 普通 API 全站透传

补充说明：

- Caddy 默认不会像 Nginx 那样主动卡一个很小的请求体上限；如果你自己额外加了 `request_body` 限制，记得同步放开
- 缩略图接口本身会返回 `ETag` 和 `must-revalidate`，这里不要再额外改写成强缓存

## Nginx

Nginx 需要你自己处理 HTTPS、重定向、上传大小和 SSE。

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

    # 大文件上传不要被代理层截断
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

    # 打包下载是没有预知 Content-Length 的长响应，不要缓存或缓冲整个 ZIP。
    # 如果加载了 ModSecurity-nginx，取消下一行注释；未加载该模块时不要添加此指令。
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

这份配置里最容易漏的点就是：

- `client_max_body_size 0`
- `proxy_request_buffering off`
- SSE 专门关掉 `proxy_buffering`
- `X-Forwarded-Proto` 必须保留成 `https`，且 `X-Forwarded-For` 要用 `$proxy_add_x_forwarded_for` 在原有链后面追加，不要覆盖
- `X-Real-IP` 只是辅助头，AsterDrive 不读取
- `X-Forwarded-For` 只有在请求来源命中 `trusted_proxies` 时才会被应用读取，读取顺序是从右往左跳过可信代理
- 如果反向代理前面还有 CDN、L4 负载均衡或云厂商网关，把这条链上从 AsterDrive 看到的每一跳都列进 `trusted_proxies`，完整写法见 [trusted proxies 与 CDN](#trusted-proxies-与-cdn)
- 没有配置 `trusted_proxies` 时，AsterDrive 会直接按实际连接来源处理，不会相信转发头里的客户端 IP

### ModSecurity-nginx 与大体积流式下载

ModSecurity-nginx v1.0.4 即使配置了 `SecResponseBodyAccess Off`，connector 仍会对每个响应设置 `filter_need_in_memory` 并把响应块送进 response body filter。上游已在 [Issue #206](https://github.com/owasp-modsecurity/ModSecurity-nginx/issues/206) 跟踪该行为，并在尚未合并的 [PR #395](https://github.com/owasp-modsecurity/ModSecurity-nginx/pull/395) 中新增 `modsecurity_response_body off`。

这会让没有 `Content-Length` 的大体积 ZIP 流在 WAF 链路中被额外复制，特定构建可能在约 512 MiB 截断连接。`SecResponseBodyAccess Off` 本身不足以绕过 connector 的 response filter。当前 v1.0.4 部署应只对上面示例中的归档流 location 使用 `modsecurity off`；该正则要求 `/archive-download/` 后仍有 ticket，因此创建 ticket 的 `POST .../archive-download` 继续经过 WAF。

排障时先从服务器直连 AsterDrive 的 `3000` 端口下载同一个 ticket，再测试公开域名。若直连 ZIP 完整、公开地址在固定字节数断开，并且 AsterDrive 日志是 `write archive stream chunk: broken pipe`，故障位于下游代理/WAF，不是存储读取或 ZIP 构建。

如果你单独给 `/webdav/` 做 location，也不要加 `limit_except` 去限制方法；否则 Finder、Windows、rclone 一类客户端可能无法正常使用 WebDAV。

## Traefik

Traefik 更适合 Docker / Compose 场景。  
它分成两部分：

- Traefik 自己的静态配置：负责 entrypoint、HTTPS 和超时
- AsterDrive 容器的 labels：负责 Host 路由和转发端口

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

`readTimeout: 0s` 这一类设置很关键。  
不然大文件上传和 SSE 很容易在代理层先超时。

### `docker-compose.yml` labels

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

Traefik 默认会补上常见的 `X-Forwarded-*` 头。  
你真正要注意的是：

- `web` 要跳到 `websecure`
- `websecure` 的超时不要设得太短
- 不要用 headers middleware 把 AsterDrive 返回的页面 CSP 覆盖掉
- 不要再给 WebDAV 或缩略图路由套一层会覆盖响应头的 middleware

如果你想把 `/assets/` 做成更激进的 `immutable` 缓存，建议单独再拆一个 router；避免把所有 `/api/v1/*` 设置为强缓存，否则可能缓存动态 API 响应并引发问题。

## CSP / 安全响应头

AsterDrive 现在会给前端 HTML 自动返回一条页面基线 `Content-Security-Policy`。
反向代理要做的是**保留它**，而不是自己随手覆盖一条更窄的策略。安全扫描如果还报“无 CSP”，先看代理有没有把上游响应头删掉，或者只测到了静态资源 / API 路径。

### 先把两类 CSP 分清楚

生产环境里现在有两层不同的策略，需要明确区分：

- **站点页面基线 CSP**：给 `/`、管理后台、分享页这类 HTML 页面用，主要约束脚本、样式、图片、iframe、worker 等资源加载来源
- **危险文件 inline 沙箱 CSP**：给脚本能力文件的原始 inline 响应用，当前后端会只在 `text/html`、`application/xhtml+xml`、`image/svg+xml` 这类响应上额外挂 `Content-Security-Policy: sandbox`

`sandbox` 本身是 **Document directive**，适合约束文档上下文，不是“把所有文件都改成 `sandbox`”的通用方案。  
如果你把站点自己的基线 CSP 直接改成全站 `sandbox`，登录页、后台、分享页这些正常 HTML 也会一起进沙箱，脚本、表单、存储和同源能力都会不可用，导致站点核心功能受影响。

所以部署时要按这个原则走：

- 反向代理保留 AsterDrive 给站点页面返回的**基线 CSP**
- 不要把全站 `Content-Security-Policy` 统一改写成 `sandbox`
- 不要在代理层移除上游对危险 inline 文件返回的 `Content-Security-Policy`
- 如果代理层和应用层都返回了 CSP，浏览器会**同时执行**这些策略；这是允许的，但策略会按更严格的结果生效

当前页面基线策略长这样：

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

这条策略是按当前前端实际行为整理出来的，调整前请确认影响：

- `script-src 'self'` 只允许同源外部脚本；自定义前端不要再写内联脚本（需要时可用 `[frontend] csp` 显式覆盖策略）
- `style-src 'unsafe-inline'` 现在要保留；前端里有运行时内联样式和动态 `<style>`，强制移除可能导致样式失效
- `img-src 'self' data: blob: http: https:` 和 `media-src 'self' blob:` 要保留；缩略图、图片 / 视频预览、头像裁剪、外链图标会用到这些来源
- `connect-src 'self' http: https: ws: wss: blob:` 要保留；预签名上传 / 下载、远程 follower、实时推送都会用到
- `worker-src 'self' blob:` 要保留；PDF 预览会用 worker，某些构建方式会走 blob worker
- `frame-src 'self' http: https:` 要保留；外部预览应用和 WOPI 入口可能不是同源 iframe

如果你一定要在网关层覆盖 CSP，至少先抄上面这条，再按你的真实部署往回收。不要直接套用只允许 `connect-src 'self'` 的通用模板，预签名上传、外部预览或远程节点很容易因此被拦截。

想继续收紧时，先用 `Content-Security-Policy-Report-Only` 跑一轮真实验收，再切强制模式。  
至少测试一次登录、上传、PDF 预览、文本预览、分享页、头像、以及外部预览应用 / WOPI。

## WebDAV 代理时不要漏掉什么

只要代理层是“整站透传”，一般没事。  
出问题通常发生在你自己手动加了额外限制：

- 限制了 `PROPFIND`、`LOCK`、`UNLOCK`
- 把 `Authorization` 或 `Destination` 一类头删掉了
- 把 `/webdav/` 改成了别的前缀，但客户端地址没一起改

如果你改了 `[webdav].prefix = "/dav"`，那代理层和客户端地址也都要一起跟着改成 `/dav/`。

## WOPI / Office 回调的额外要求

如果你接的是 OnlyOffice、Collabora 或其他 WOPI 服务，再多确认两件事：

- `public_site_url` 必须包含 WOPI 宿主能回连到的真实 HTTPS 来源；如果有多个入口，把它们逐项填进 `公开站点地址`
- 外部 Office 服务必须能访问到 `https://你的域名/api/v1/wopi/...`

最常见的错误现象就是：

- 打开方式按钮能显示，但点开后加载失败
- Office 页面能打开，但读不到文件
- 能打开，却保存不回 AsterDrive

## 缩略图缓存请保留重新验证语义

AsterDrive 的缩略图接口已经返回了：

- `ETag`
- `Cache-Control: public/private, max-age=0, must-revalidate`

所以代理层应该做的是：

- 保留这些响应头
- 允许浏览器用 `If-None-Match` 走 304 重新验证

而不是：

- 把缩略图一把改成 `immutable`
- 去掉 `ETag`
- 用 CDN 强行缓存成几小时不更新

## trusted proxies 与 CDN

AsterDrive 按客户端 IP 做限流、记录审计并判断会话来源。`network_trust.trusted_proxies` 缺省为 `["private"]`，展开为 RFC 1918（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）、RFC 6598 共享地址（`100.64.0.0/10`）和 RFC 4193 唯一本地地址（`fc00::/7`），所以私网里的反向代理、Docker 网桥网关和平台转发面默认就能从 `X-Forwarded-For` 取出真实客户端地址。预设不包含 loopback（`127.0.0.0/8`、`::1`），宿主机代理经 loopback 连接时写 `["private", "127.0.0.1", "::1"]`。服务直接暴露在公网时公网对端不在预设里，行为与旧默认一致，默认即可，想显式表达可写 `[]`。放在 CDN 后面时要和反向代理一起把 CDN 公布的网段和代理地址列进 `trusted_proxies`。

:::tip[共享内网或容器网络]
私网预设信任所有私网对端，同一网络里的其他机器也能写 `X-Forwarded-For`，会让客户端共用一个限流桶、审计 IP 不准。一般 NAT 或内网场景很少见；如果监听端口所在网络里有不可信对端，建议写 `[]` 或只列自己的代理地址。`["private", "10.0.0.0/8"]` 这类与预设范围重复的写法会以 Forge 的 `CoveredByPreset` 拒绝启动，改用其中一种写法即可。
:::

:::caution[代理不在 trusted_proxies 里时]
所有客户端会被当成代理出口的那一个（或几个）地址，共用同一个限流桶，审计日志里记录的也都是代理地址。管理页面一次加载多个列表时还可能很快触发限流。
:::

### 客户端地址怎么确定

| 情况 | 结果 |
| --- | --- |
| 对端不在 `trusted_proxies` 里 | 对端就是客户端，忽略所有转发头 |
| 对端可信 | 读 `X-Forwarded-For`，从右往左跳过可信地址，第一个不可信的地址就是客户端 |
| 对端可信，但 `X-Forwarded-For` 缺失、为空或格式不对，或者整条链都是可信地址 | 退回对端地址 |

- 只认 `X-Forwarded-For`。`Forwarded`、`CF-Connecting-IP` 和 `X-Real-IP` 都不读。
- `X-Forwarded-Proto` 和 `X-Forwarded-Host` 同样只在对端可信时采信，取最后一个值，用来判断请求的来源站点。
- 条目可以是单个地址（`192.0.2.10`）或网段（`10.0.0.0/8`、`2001:db8::/32`）。任何一条不是合法地址（包括前后带空白）都会拒绝启动，并在错误里指出第几条条目无效。
- 双栈监听收到的 `::ffff:172.17.0.1` 这类 IPv4 映射地址按 IPv4 比较，填 IPv4 网段就能匹配。

每一跳代理都会把自己看到的对端地址追加到 `X-Forwarded-For` 末尾。因此代理链上每一跳都要可信，客户端地址才会穿过整条链。

### 日志里的转发头警告

当对端不在 `trusted_proxies` 里，请求却带着 `X-Forwarded-For`、`Forwarded`、`X-Forwarded-Proto` 或 `X-Forwarded-Host` 时，服务会记录一条 `WARN`，提示转发头被忽略、客户端地址和请求来源都取对端地址，并列出出现的请求头名称和对端地址类别（环回、私有或公网，不含具体地址）；警告也会提示可用 `private` 关键字覆盖私网代理。每个进程在每份 `trusted_proxies` 配置下只记录一次，不是每个请求都记。

看到这条警告时，检查是不是漏了某一跳代理：如果这个对端确实是你自己的代理、网关或 CDN，把它的地址或网段加进 `trusted_proxies`（私网对端可以直接用 `private`，loopback 写 `127.0.0.1` / `::1`）；如果对端是普通客户端，它本来就不该发送这些头，保持忽略即可。

### 按部署方式填写

| 部署方式 | 服务看到的对端 | `trusted_proxies` |
| --- | --- | --- |
| 直连公网，没有代理 | 客户端（公网） | 默认即可（`["private"]` 不含公网）；想显式表达可写 `[]` |
| 反向代理和服务都在宿主机上，经 loopback 通信 | `127.0.0.1` 或 `::1` | `["private", "127.0.0.1", "::1"]`（预设不含 loopback），或只写 `["127.0.0.1", "::1"]` |
| 服务在 Docker 容器里，反向代理在宿主机上 | Docker 网络的网关，例如 `172.17.0.1` | 默认即可，或写网关地址 |
| 反向代理也在容器里，与服务在同一 Docker 网络 | 代理容器的地址（重建后会变） | 默认即可，或写该网络的网段 |
| 共享内网、VPC 或集群网络，不可信对端可直连监听端口 | 私网地址 | 建议 `[]` 或只列自己的代理地址 |
| Cloudflare 回源到反向代理，再到服务 | 反向代理 | 反向代理的地址，加上 Cloudflare 全部网段（默认不含公网 CDN 网段） |
| Cloudflare 直接回源到服务 | Cloudflare 节点 | Cloudflare 全部网段 |

`127.0.0.1` 只适合最后一种 loopback 情况。服务在 Docker bridge 网络里时，宿主机上的代理连进来，容器看到的是网关地址，不是 `127.0.0.1`。

### Docker 网络的网关和网段

用 `docker compose` 启动时，网络名通常是 `<项目名>_default`。先确认服务所在的网络，再查它的网关和网段：

```bash
docker inspect <容器名> --format '{{range $name, $net := .NetworkSettings.Networks}}{{$name}} {{$net.Gateway}}{{"\n"}}{{end}}'
docker network inspect <网络名> --format '{{range .IPAM.Config}}{{.Gateway}} {{.Subnet}}{{"\n"}}{{end}}'
```

默认的 `private` 预设已覆盖 Docker 网关；需要显式收紧时也可以只填网关地址，例如：

```toml
[network_trust]
trusted_proxies = ["172.18.0.1"]
```

信任整个网段时，同一网络里的其他容器也能写入 `X-Forwarded-For`。这个网络里只应该有你自己的服务。

### Cloudflare + 反向代理

链路是“客户端 → Cloudflare → 反向代理 → AsterDrive”。Cloudflare 会把客户端地址写进 `X-Forwarded-For`，反向代理再把 Cloudflare 节点地址追加到末尾。从右往左看，反向代理和 Cloudflare 节点都要可信，才能取到客户端地址。

Cloudflare 的网段以官方列表为准：

- <https://www.cloudflare.com/ips-v4>
- <https://www.cloudflare.com/ips-v6>
- 汇总页：<https://www.cloudflare.com/ips/>

可以用下面的命令生成配置，把反向代理的地址放在最前面（下例中服务跑在 Docker 里，网关是 `172.18.0.1`）：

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

Cloudflare 的网段偶尔会调整，要定期和官方列表同步。漏掉的网段会让从那里回源的客户端共用一个桶。

Nginx 示例：

```nginx
location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

- `X-Forwarded-For` 要用 `$proxy_add_x_forwarded_for`，在原有链后面追加。不要写成 `$remote_addr`，那样会覆盖 Cloudflare 写入的客户端地址，所有客户端都变成 Cloudflare 节点。
- `X-Forwarded-Proto` 取的是 Cloudflare 到 Nginx 这一段的协议。Cloudflare SSL 模式用 Full (strict)，让这一段也走 HTTPS，服务才能识别出 `https` 来源。

### 验证

配好以后，用不同网络的两台设备分别登录站点，再到管理端审计日志里看这两次登录记录的 IP。两条都是代理或 Cloudflare 的地址，说明链上还有一跳没有列进去；两条是各自的公网地址，说明配置正确。

## 上线后最少验收一次

1. 浏览器能通过 `https://你的域名/` 正常登录
2. 首页响应头里已经能看到 AsterDrive 返回的页面基线 `Content-Security-Policy`，代理层没有删掉或覆盖成不兼容的策略
3. `管理 -> 系统设置 -> 公开站点地址` 里每一行都是真实 `https://` 来源；如果有多个公开域名，分别从每个域名登录一次，确认 WebDAV 地址和分享链接使用当前域名
4. 上传一个大文件，确认不会被代理层截断
5. 打开两个浏览器标签页，确认文件变更能通过 SSE 刷新出来
6. 如果启用了 WebDAV，用真实客户端连一次
7. 如果启用了 WOPI，用真实 Office 文件试开并保存一次
