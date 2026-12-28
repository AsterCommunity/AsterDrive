---
description: AsterDrive 配置总览，帮助区分 config.toml、后台系统设置、存储策略、策略组、远程节点、WebDAV、限流、缓存、配置同步和日志。
title: "配置总览"
---

:::tip[这一篇先帮你分清“在哪改”]
AsterDrive 的配置分得很清楚。先把这些层分开，后续就能更容易判断哪些属于部署问题、哪些属于后台规则、哪些应写入 `config.toml`。
先看自己要改哪一层，再翻对应页面就行，本页不用从头读到尾。
:::

## 一共有哪几层

- **`config.toml`** —— 决定服务怎么启动：监听地址、节点模式、数据库、日志、WebDAV 前缀、网络信任、限流
- **`管理 -> 系统设置`** —— 全站规则：公开站点地址、品牌、注册登录、邮件、跨域、任务调度、分享流播放、媒体处理、压缩包预览、回收站、版本历史、WOPI、WebDAV 开关、审计日志
- **`管理 -> 外部认证`** —— 外部身份提供商：OIDC / 通用 OAuth2 / SSO 登录入口、重定向 URI、账号绑定和自动创建策略
- **`管理 -> 存储策略`** —— 文件真正存到哪里、用哪种上传方式
- **`管理 -> 策略组`** —— 不同用户、团队、文件大小走哪条存储路线
- **`管理 -> 远程节点`** —— 主控怎么接 follower，以及 remote 策略可显式选择哪些 follower 侧存储目标
- **反向代理 / 对象存储自己的配置** —— HTTPS、大文件上传、WebDAV 透传、S3 / Azure Blob / COS 直传

前面几层是 AsterDrive 自己管的；最后一层属于反向代理、对象存储和外部网络环境。

```mermaid
flowchart TD
  Start["启动服务"]
  Start --> Static["config.toml / ASTER__ 环境变量<br/>监听地址、数据库、日志、WebDAV 前缀、节点模式"]
  Start --> Runtime["数据库里的系统设置<br/>站点、注册、邮件、分享流播放、压缩包预览、回收站、WOPI、审计"]
  Start --> Auth["外部认证提供商<br/>OIDC / 通用 OAuth2 / SSO 登录入口、外部身份和本地账号绑定规则"]
  Start --> Storage["存储策略 + 策略组<br/>文件落点、上传方式、用户/团队分流"]
  Start --> Environment["外部环境<br/>HTTPS、反向代理、对象存储 CORS、WebDAV 方法透传"]
```

:::tip[判断规则]
服务启动前就必须知道的东西，通常在 `config.toml`。服务已经能打开后才调整的全站规则，通常在后台系统设置。文件写到哪里，去存储策略和策略组。公网入口、证书和上传体积限制，去反向代理。
:::

## 我想做这件事，去哪改

| 你想做什么 | 去哪里改 |
| --- | --- |
| 改监听地址、端口、线程数、临时目录、primary / follower 模式 | [服务器](/reference/config/server/) |
| 改数据库地址、连接池、启动重试 | [数据库](/reference/config/database/) |
| 固定登录签名密钥、MFA / 存储凭据加密密钥与 Cookie 行为 | [登录与会话](/reference/config/auth/) |
| 公开站点地址、品牌、注册、Token、调度、分享流播放、压缩包预览、回收站、版本、配额、WOPI、WebDAV、审计 | [系统设置](/reference/config/runtime/) |
| 接 OIDC / 通用 OAuth2 / SSO 外部登录，管理外部身份提供商 | [外部认证](/reference/config/external-auth/) / [登录与会话](/reference/config/auth/) |
| 配 SMTP、发测试邮件、改邮件模版 | [邮件](/admin/mail/) |
| 配链接导入、内置下载器或 aria2 离线下载 | [离线下载](/admin/offline-download/) |
| 文件存哪里、上传/下载怎么走 | [存储策略](/admin/storage-policies/) |
| 按教程接新的存储策略后端 | [存储策略后端](/admin/storage-backends/) |
| 不同用户/团队走哪条存储路线 | [存储策略](/admin/storage-policies/) |
| 接远程 follower，创建远程存储目标并由策略显式绑定 | [远程节点](/admin/follower-nodes/) |
| 改 WebDAV 路径或 WebDAV 上传硬上限 | [WebDAV](/reference/config/webdav/) |
| 给公网入口加访问限流 | [访问限流](/reference/config/rate-limit/) |
| 改缓存或日志输出方式 | [缓存](/reference/config/cache/) / [日志](/reference/config/logging/) |
| 多实例间同步后台系统设置和 config CLI 修改 | [配置同步](/reference/config/config-sync/) |

## `config.toml` 在哪、怎么写

首次启动时，如果当前工作目录里没有 `data/config.toml`，AsterDrive 会自动生成一份默认配置（含随机的 `jwt_secret`、`share_cookie_secret`、`direct_link_secret`、`mfa_secret_key`、`storage_credential_secret_key` 和 `webdav_auth_cache_secret`）。

:::tip[只写要覆盖的项]
不需要把整份默认配置全抄出来，`config.toml` 里只写你要改的项即可，其他保留默认。
:::

配置优先级：

```text
ASTER__ 环境变量  >  config.toml  >  内置默认值
```

环境变量用双下划线 `__` 表示层级：

```bash
ASTER__SERVER__PORT=8080
ASTER__DATABASE__URL="postgres://user:pass@localhost/asterdrive"
ASTER__WEBDAV__PREFIX=/dav
```

AsterDrive 只读取 `config.toml` 和 `ASTER__*` 环境变量，不会加载 `.env` 文件。原来放在 `.env` 里的条目请移入 `config.toml`，或写进服务实际运行的环境（systemd 的 `Environment=`、Docker 的 `environment:`）。设置废弃键（例如旧的 `[logging]` 顶层键、`[config_sync].topic`）的环境变量会被拒绝启动，而不是被忽略。

## 配置文件与构建能力

同一份 `config.toml` 可以由不同 feature 集的构建共用，也可能在升级前提前写入尚未启用的配置段。对当前构建没有编译进来的可选观测能力，运行时会把它当作省略处理：例如未编译进二进制的 Prometheus / OTLP exporter 会被跳过，其专属设置不参与运行校验，也不会因此拒绝启动；部署文档需要写明当前构建的 feature 面与限制（见[监控](/ops/monitoring/)与[升级说明](/ops/upgrade/)）。这不等于静默接受一切：格式错误、自相矛盾的配置，以及缺少必需运行时能力（未编译的日志输出、数据库驱动或 TLS 后端）仍会明确报错并拒绝启动。

## 常见环境变量分几类

| 类型 | 示例 | 什么时候用 |
| --- | --- | --- |
| 启动配置覆盖 | `ASTER__DEPLOYMENT__PROFILE`、`ASTER__SERVER__HOST`、`ASTER__DATABASE__URL`、`ASTER__SERVER__START_MODE` | 服务启动前就要确定的配置；优先级高于 `config.toml` |
| 从节点自动接入 | `ASTER_BOOTSTRAP_REMOTE_MASTER_URL`、`ASTER_BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN` | Docker follower 首次启动时自动 enroll；成功后建议移除 |
| 媒体处理默认值 | `ASTER_BOOTSTRAP_ENABLE_VIPS_CLI`、`ASTER_BOOTSTRAP_ENABLE_FFMPEG_CLI`、`ASTER_BOOTSTRAP_ENABLE_FFPROBE_CLI` | 只在媒体处理系统设置还不存在时，用来决定初始默认处理器 |
| 运维 CLI 参数 | `ASTER_CLI_DATABASE_URL`、`ASTER_CLI_OUTPUT_FORMAT` | 脚本里不想每次写长参数时使用，见 [运维 CLI](/ops/cli/) |

:::tip[判断一个 ENV 要不要长期保留]
像 `ASTER__SERVER__START_MODE`、`ASTER__DATABASE__URL` 这类是长期运行配置，可以保留。

像 enrollment token 这类一次性 bootstrap 输入，成功后就可以删掉，避免下次排查时误以为它还会继续生效。
:::

## `config.toml` 里有哪些分区

| 分区 | 作用 |
| --- | --- |
| [deployment](/reference/config/deployment/) | 单实例或多 primary 集群部署声明，以及共享依赖检查 |
| [server](/reference/config/server/) | 监听地址、端口、线程数、临时目录、节点模式、follower 接收根目录 |
| [database](/reference/config/database/) | 数据库连接、连接池、启动重试 |
| [auth](/reference/config/auth/) | 登录签名密钥、MFA / 存储凭据加密密钥与 Cookie 安全规则 |
| [cache](/reference/config/cache/) | 内存缓存 / Redis |
| [config_sync](/reference/config/config-sync/) | 多实例运行时配置 reload 通知，默认关闭 |
| [logging](/reference/config/logging/) | 日志级别、格式、输出文件、轮转 |
| [webdav](/reference/config/webdav/) | WebDAV 路径前缀、上传体积硬上限 |
| `[network_trust]` | 受信任的反向代理地址，影响真实客户端 IP 判定 |
| [rate_limit](/reference/config/rate-limit/) | 登录、公开分享、一般访问和高成本写操作的限流规则 |
| `[frontend]` | 自定义前端覆盖 `index.html` 的 `Content-Security-Policy` 覆盖；默认空 = 内置基线 |

## 后台系统设置当前的分组

`管理 -> 系统设置` 现在按这些名字显示：

- 站点配置
- 用户管理
- 认证与 Cookie
- 邮件投递
- 网络访问
- 运行时
- 存储与保留
- 文件处理
- WebDAV
- 审计日志
- 自定义配置
- 其他

:::tip[上线前容易忽略的几项]
- 对外上线前，先填 `公开站点地址`；多个公开域名逐项添加，默认来源放在最前面
- 准备开放注册、找回密码或邮箱改绑前，先把邮件发通
- 准备开放外部认证前，先填对 `公开站点地址`，再到 `管理 -> 外部认证` 复制重定向 URI；详细步骤见 [外部认证](/reference/config/external-auth/)
- Cookie 的 `Secure` 与 `__Host-` 属性由请求来源和 `公开站点地址` 自动决定；正式通过 HTTPS 上线前确认反向代理传递外部协议，并已填写实际使用的 `公开站点地址`
- 容量紧张时，缩短回收站、历史版本、任务产物保留时间
- 缩略图不符合预期时，检查 `文件处理 -> 媒体处理`
- 需要压缩包清单预览时，检查 `文件处理 -> 压缩包预览`
- 需要 OnlyOffice 一类在线预览时，去 `站点配置 -> 预览应用` 调整
- 接远程节点时，enroll 成功后还要创建远程存储目标，并在 remote 策略里显式选择
:::

详情见 [系统设置](/reference/config/runtime/) 和 [邮件](/admin/mail/)。

如果后台暂时进不去，或者你想在停机窗口里离线检查、校验或批量写入系统设置，走 [运维 CLI](/ops/cli/)。

## 存储策略和策略组不在 `config.toml` 里

它们在后台页面维护，分别决定：

- **存储策略** —— 文件真正存到哪里、单文件大小上限、分片大小、上传方式
- **策略组** —— 用户或团队上传时命中哪条存储策略

详情见 [存储策略](/admin/storage-policies/)。

## 路径要分清是相对谁

如果你写相对路径，记住配置文件路径和存储策略路径的语义不一样：

- `data/config.toml` 的位置 —— **相对当前工作目录**
- `[database]` 和 `[server]` 里的相对路径 —— **相对 `data/config.toml` 所在目录**（也就是 `./data/`）
- 管理端手动创建的本地存储策略 `base_path` —— **相对当前工作目录**；长期部署更推荐直接填写绝对路径，例如 Docker 中的 `/data/uploads`

也就是说，自动生成的 `[server].temp_dir = ".tmp"` 会在运行时落到 `data/.tmp`；存储策略不属于 `config.toml`，它的相对路径不会再按 `data/config.toml` 的目录拼接。首次启动也不会自动创建本地存储策略。

不同部署方式默认落点：

- 本地直接运行：项目目录下的 `data/`
- systemd：`WorkingDirectory/data/`
- Docker 官方镜像：容器里的 `/data`

:::caution[长期部署写绝对路径]
数据库路径、本地存储路径、临时目录最好都写绝对路径，避免后续受工作目录变化影响。
:::

## 配置文件放在什么文件系统上

`data/config.toml` 可以放在常规磁盘、Docker 卷、NAS 挂载或 USB 盘上，但服务创建或重写的配置文件（首次生成的配置、临时文件、锁文件和备份文件）必须最终是仅属主可读写的 `0600`。文件里会保存登录签名密钥和加密密钥。

- **FAT / vfat**：默认挂载会报告 `0755` 并忽略 `chmod`，请用 `fmask=0077,umask=0077` 挂载。
- **exFAT**：同样忽略 Unix 权限；需要保留权限时换用支持 Unix 权限的文件系统，或把含密钥的配置放到本地磁盘后只把数据目录放在共享盘上。
- **SMB / CIFS**：使用 `file_mode=0600,dir_mode=0700`，并保证服务用户对该挂载有写权限；如果挂载仍报告别的模式，启动会被拒绝。
- **NFS / FUSE**：首次创建缺失的 `config.toml` 时，服务先用不覆盖已有文件的 rename 发布；不支持时退回到硬链接。两者都不支持的挂载会在启动时报 `CreateUnsupported`。

启动拒绝时看报错里的两个错误类型：

| 错误 | 含义 | 处理 |
| --- | --- | --- |
| `ConfigFileError::NotPrivate` | 服务创建或重写的文件没有落在 `0600`（挂载忽略了 `chmod`），为避免写出他人可读的密钥而拒绝启动 | 按上面的挂载选项重新挂载，或把配置移到保留 Unix 权限的文件系统 |
| `ConfigFileError::CreateUnsupported` | 缺少 `config.toml`，而挂载既不支持不覆盖发布也不支持硬链接 | 事先在挂载点创建好配置文件，或换用其他文件系统 |

已存在且只需读取的配置文件权限过宽时，服务会尝试收紧权限；收紧失败只记录启动警告，不会拒绝启动。但只要这次启动需要重写文件（生成密钥、迁移旧配置键），权限检查就会按上表拒绝启动。
