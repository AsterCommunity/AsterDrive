---
description: "AsterDrive 故障排查：按症状定位服务启动、登录、上传下载、WebDAV、存储策略和后台任务问题的方法。"
title: "故障排查"
---

这一篇覆盖部署后最常见的几类异常：服务起不来、上传下载失败、分享访问异常、WebDAV 连不上、Office / WOPI 加载白屏、后台任务不跑、升级后异常。  
按你看到的现象往下找对应章节即可，不必通读。

如果你的现象不在本篇范围内（比如功能性 bug、数据问题），先跑一次 `aster_drive doctor`，再看 [还是没解决](#还是没解决)。

排查前先做两件事：

1. 看一眼 `/health` 和 `/health/ready` 的返回，能直接告诉你是 DB 不通还是存储后端没起来
2. 看一眼最近的日志；API 响应里的顶层 `code` 是公开错误码，比对 [错误码处理](/reference/errors/) 比看英文报错快

## 服务起不来

### 启动直接退出，没有日志

通常是配置加载阶段就报错了，日志还没初始化。

按这个顺序看：

1. 当前工作目录是不是你以为的目录；`data/config.toml` 是按工作目录算的
2. `data/config.toml` 有没有写权限；首次启动需要写入
3. 环境变量 `ASTER__` 前缀里有没有打错的 key（拼写错了不会被忽略，会让加载失败）
4. 数据库 URL 是否能解析；SQLite 路径错了也算这一类
5. 配置文件所在挂载点是否保留 Unix 权限：FAT / SMB 等忽略 `chmod` 的挂载会让服务以 `ConfigFileError::NotPrivate` 拒绝启动，既不支持 rename 也不支持硬链接的挂载会报 `CreateUnsupported`，见[配置文件放在什么文件系统上](/reference/config/#配置文件放在什么文件系统上)

### `/health` 200 但 `/health/ready` 503

`/health` 只看进程活着。primary 的 `/health/ready` 检查数据库、缓存、日志输出 sink、初始化状态及默认存储驱动的轻量就绪条件，不等同于完整对象读写验收。

follower 没有启用的 master binding 时返回 `200 + needs_binding`，表示等待配置；全部禁用也按主动下线处理。有启用 binding 后，每个 binding 都必须在配置的有效窗口内成功拉取 master 控制面，否则返回 503。默认是 90 秒；所有已配置 binding（包括仍需轮询状态变化的禁用项）超过控制面每轮 8 个请求的并发上限时，有效窗口会覆盖排队批次（例如 9 个 binding 需要 120 秒）。`server.follower.master_readiness_timeout_secs` 必须大于 60 秒，重启生效。进程重启后需要重新建立成功通信记录。direct 和 reverse tunnel 使用同一判断。

按 503 返回里的 `code` 区分：

- `database.error`：DB 连不上；先看连接字符串、网络、用户名密码
- `config.error` 且消息为 `Log output sink degraded`：日志输出队列丢行或写入失败（例如磁盘满、管道关闭）。检查日志文件路径、挂载和磁盘空间；进程仍会运行，但日志已不完整，就绪探针会持续失败
- `storage.*` 相关错误码：primary 通常表示默认存储策略起不来；如果是 S3，看 endpoint、credentials、bucket 是否存在；如果是 local，看路径权限。follower 的 `storage.transient` 也可能表示启用 binding 的 master 控制面通信过期，先检查 binding 配置和 follower 控制面日志

### 改完配置不生效

分两种：

- `data/config.toml` 改完要重启进程才生效
- `管理 -> 系统设置` 里大多数运行时配置不需要重启；页面标了“需要重启”的项，按页面提示重启
- 访问限流不在系统设置里，它是 `config.toml` 的 `[rate_limit]`，改完要重启

如果你改了运行时配置发现不动，先看一下后台对应那一项的描述里有没有"重启后生效"字样。

## 上传失败

### 直传小文件失败，分块大文件成功

直传走 `web::Bytes` 一次性收完整 body，body 上限受 actix 默认限制和反向代理同时影响。

按这个顺序看：

1. 反向代理（nginx / caddy / traefik）的 `client_max_body_size` 或等价配置
2. WAF / CDN 是否拦了
3. 网络中间设备是否有自己的 body 上限

大文件走 chunked 上传，每个 chunk 默认 5 MiB，所以你不容易在 chunk 上踩 body limit。

### 分块上传走到一半卡住

先看是哪一阶段卡：

- 卡在某个 chunk：通常是网络断了；前端会自己重试，看浏览器开发者工具里那个请求的状态
- 全部 chunk 上传完但 complete 不返回：服务端在合并和算 SHA256，文件大就慢；不要立即重试 complete，会触发去重路径但浪费一次合并

### 提示 `upload.session_expired`

大多数可恢复上传会话是 24 小时；S3 / 远程节点的单次 Presigned 直传短会话通常是 1 小时。以前端恢复列表或服务端返回的 `expires_at` 为准。

如果你打算上传超大文件且预计会跨天，建议在前端上传前确认一下网速。会话过期后没有自动续期，必须重新发起。

### 提示 `upload.chunk_failed`

最常见的是磁盘满了。

按这个顺序看：

1. `data/.uploads` 所在分区可用空间
2. 该用户配额是否已经用完
3. 默认策略 / 用户绑定的策略组是否被禁用

### 提示 `upload.assembling`

后端正在合并 chunk，不是错误。等几秒重试 complete 就行；如果反复出现且持续 1 分钟以上，看一下 `data/.uploads` 临时目录有没有异常。

## 下载与预览

### 下载到一半断流

下载走流式 + Range 支持，断了重连即可续传。

如果反复在同一位置断：

- 反向代理的 `proxy_read_timeout` 或等价配置；大文件下载需要长 read timeout
- 客户端到服务的链路是否有 idle timeout（CDN、Cloudflare Tunnel 之类）

### 预览打不开 / Office 文件无法打开

按预览类型分：

- 图片 / 视频 / 代码：浏览器原生预览，看浏览器控制台是否有 CSP / MIME 报错
- Office 文件：取决于你接的预览方式
  - 如果走外部预览器，先在 `管理 -> 系统设置 -> 站点配置 -> 预览应用` 里看绑定是否正确
  - 如果走 WOPI（Collabora / OnlyOffice），需要确认 WOPI 服务能反向访问到 AsterDrive 的公开站点来源（Origin）
- 压缩包预览：先看 `管理 -> 系统设置 -> 文件处理 -> 压缩包预览` 的总开关和用户/分享侧开关，再看 `管理 -> 任务` 里 `压缩包预览生成` 是否失败

WOPI 接入细节见 [文件编辑](/using/preview-editing/)。

## 分享访问

### 分享链接 404

可能性按概率排序：

1. token 拼错或被截断（特别是从微信 / 企业 IM 复制时）
2. 分享已过期（超过 `expires_at`）
3. 分享已删除
4. 分享次数已达 `max_downloads` 上限

### 分享要密码但密码对了还是失败

先分清是"还没验证"还是"验证失败"：

- `share.password_required`：当前请求没有有效的分享密码验证 cookie，通常是还没验证、cookie 丢了或验证已过期
- `auth.failed`：提交密码时密码不对
- `share.expired` / `share.not_found`：是上一节的情况，不是密码问题

服务端有 1 小时密码验证缓存，改完密码后**对方在 1 小时内仍然可能用旧密码访问**。这是有意设计，不是 bug。

### 分享页音频 / 视频播放一段时间后 404 或过期

分享页音频和视频使用短时效流播放 session，默认 `3` 小时有效。它不是分享链接本身的过期时间。

如果用户长时间播放音乐或视频后失效：

- 刷新分享页会重新创建播放 session
- 管理员可以在 `管理 -> 系统设置 -> 运行时 -> 分享流播放会话有效期` 调整
- 可配置范围是 `5` 分钟到 `24` 小时

如果刚打开就失败，先确认分享链接本身没有过期、没有达到下载次数上限，并且密码验证 Cookie 仍然有效。

## WebDAV

### 客户端连不上

按这个顺序看：

1. 系统设置里 WebDAV 总开关是不是关的；关了会直接返回 503
2. 反向代理是否放行 WebDAV 方法（`PROPFIND` / `MKCOL` / `MOVE` / `COPY` / `LOCK` / `UNLOCK`）；nginx 默认只放行 GET/POST/HEAD
3. 反向代理是否放行 `Depth` / `Destination` / `Overwrite` / `If` 等请求头
4. URL 是否包含正确的 `/webdav` 前缀

反代配置示例见 [反向代理部署](/deploy/reverse-proxy/)。

### 能连上但所有操作都 401

WebDAV 走自己的账号系统，**不是普通登录账号**。在要连接的工作空间里创建专用账号：个人文件用个人空间的 `WebDAV` 页面，团队文件用团队空间或 `设置 -> 团队 -> 团队详情 -> WebDAV`。

普通登录的 JWT 也可以用 Bearer 鉴权，但大多数 WebDAV 客户端不支持自定义 header，所以用专用账号最省事。

### 能列目录但写入失败

看错误码：

- `resource.locked`：文件或文件夹被 WebDAV LOCK 占住；通常是另一个客户端没释放，或上一次客户端崩溃没 UNLOCK，等锁过期或在管理后台手动解锁
- `precondition_failed`：客户端发了 `If-Match` / `If-None-Match` 但条件不满足；多见于多端同时改同一个文件
- 配额相关：用户配额已满

如果是在移动、复制或删除文件夹时失败，也可能是文件夹树里的某个子文件或子文件夹存在冲突锁。AsterDrive 会递归检查这些锁，避免客户端绕过锁直接改掉下面的内容。先关闭其他 WebDAV 客户端或在线编辑器，再等锁过期；确认是异常残留时，到 `管理 -> 锁` 清理。

### 日志里持续出现 `PROPFIND /webdav/._.` 404

这是 macOS Finder（WebDAVFS）在探测 AppleDouble 元数据伴生文件，不是服务端故障。`._` 前缀的名字（包括挂载根对应的 `._.`）在 AsterDrive 中不存在，`404` 是协议上正确的响应；部分 macOS 版本会按固定间隔（例如每秒一次）反复发送同一探测请求，表现为日志刷屏。

单次探测只花一次认证加一次元数据查询，服务端不需要处理，也不要通过创建这类文件来消除 404（系统文件拦截会拒绝写入这些名字）。不想看到的话，卸载不用的 WebDAV 卷或关闭对应的 Finder 窗口即可。协议层说明见 [WebDAV 协议兼容](/reference/webdav-compat/)。

## Office / WOPI

### Collabora / OnlyOffice 加载白屏

最常见的是 **WOPI 服务无法回连 AsterDrive**。

WOPI 协议要求预览服务从 AsterDrive 拉文件内容，所以预览服务那一侧必须能访问到你配置的公开站点来源（Origin）。生成 WOPI 地址时，AsterDrive 会先按当前请求 Origin（scheme + host[:port]）精确匹配；命中用该来源，未命中时回退第一项。确保这个最终选中的来源能被 WOPI 服务访问：

- 预览服务和 AsterDrive 都在 Docker 里：用 Docker network，公开站点来源用对方能解析的域名
- 预览服务在外网：公开站点来源必须是公网可达的 HTTPS
- 预览服务在内网：公开站点来源用内网域名 + 内网证书

### 提示 token 失败 / 401

WOPI access_token 是短期的；如果客户端打开很久后才操作，token 可能过期。刷新页面会重新申请。

如果是重复出现：

- 检查 AsterDrive 时钟是否正确；WOPI proof-key 校验有 ±20 分钟时间窗
- 检查 WOPI 服务自己的时钟

### 保存或移动时提示文件被锁

WOPI 编辑会在文件上保留锁，AsterDrive 也允许协议语义里的多把共享锁。只要还有有效锁，冲突的覆盖、移动或删除会被拒绝。先确认文件是否仍在 Office 编辑器、WebDAV 客户端或其他浏览器标签页里打开；如果客户端已经异常退出，管理员可以在 `管理 -> 锁` 里清理过期锁或强制解锁异常残留。

## 后台任务

### 邮件发不出去

先去 `管理 -> 系统设置 -> 邮件投递` 发一封测试邮件，再看服务端日志里 mail outbox / SMTP 相关报错。

按现象分：

- 全部失败：SMTP 配置有问题；用 `管理 -> 系统设置 -> 邮件投递` 里的"发送测试邮件"先验证连通性
- 部分失败：可能是收件人地址被对方域阻止；看具体投递日志
- 状态像是一直不动：先确认服务进程还在跑；再看服务端日志、`/health/metrics` 里的邮件派发状态和系统健康状态（Forge 计划任务 `com.astercosm.forge.mail.upkeep`），而不是在 `管理 -> 任务` 里找 `Mail outbox dispatch`（它不再是后台任务记录）

### 缩略图一直没出来

缩略图是 worker 异步生成的；上传后通常几秒到几十秒出来。

如果一直没有：

1. 文件类型是否在支持列表里（图片大部分支持，视频部分支持）
2. 文件大小是否超过缩略图生成上限
3. `管理 -> 任务` 里最近有没有持续失败的缩略图任务记录

### 回收站项目过期没清

清理任务每小时跑一次，**不是即时**。如果你确认设置是 30 天，刚到 30 天的不会立刻消失。

如果一天后还在：

- `管理 -> 系统设置 -> 存储与保留` 里的回收站保留天数是否真改了
- 看服务端日志或系统健康状态里 `trash-cleanup` 计划任务的运行结果（它不在 `管理 -> 任务` 的后台任务记录里）

## 升级后异常

### 升级后启动报数据库相关错误

通常是数据库迁移没跑完。

二进制和 Docker 镜像都会在启动时自动跑 migration，但如果数据库账号没有 DDL 权限，会失败。

按这个顺序看：

1. 数据库账号是否有 `CREATE` / `ALTER` 权限
2. 启动日志里 migration 阶段的具体报错
3. 启动日志里 migration 阶段的具体报错就是最详细的错误；可以先跑 `aster_drive doctor` 检查数据库与 migration 状态。`database-migrate` 是跨数据库后端的数据迁移命令（必须显式指定源库和目标库 URL），不会执行同库 schema 升级

### 升级后某些功能"消失"了

不是消失，是位置改了。先看 [更新日志](https://github.com/AsterCommunity/AsterDrive/blob/master/CHANGELOG.md) 对应版本段。

如果是从早期预发布构建升级，建议先看 [升级与版本迁移](./upgrade/) 里的早期构建说明；升级前仍然建议完整备份，详见 [备份与恢复](./backup/)。

## 还是没解决

按这个顺序提交问题：

1. 跑一次 `aster_drive doctor`，把输出贴上
2. 把 `/health/ready` 的完整 JSON 贴上
3. 把现象出现前后的日志（最少前后各 50 行）贴上
4. 在 [GitHub Issues](https://github.com/AsterCommunity/AsterDrive/issues) 开 issue

不要删 `/health/ready` JSON 里的 `code` 字段；如果日志里还有结构化 `error_code` 字段，也一起保留。这些都是定位问题最快的线索。
