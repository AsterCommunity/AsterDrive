---
description: AsterDrive 单实例 Docker 部署场景页，覆盖镜像用户与目录权限、试跑、长期 config.toml 管理、Compose 示例、aria2 链接导入、上线验收和升级维护入口。
title: "单实例 Docker 部署"
---

:::tip[适用场景]
NAS、单机、小团队，或者已经在用容器编排的单实例部署。10 分钟能跑起来。
**正式上线时**前面一定要接反向代理处理 HTTPS——`3000` 端口不要直接对公网开。
:::

:::note[不适用场景]

- 需要多个 Primary 共享数据面 → [负载均衡与多实例](/deploy/multi-instance/)
- 用 Kubernetes 编排 → [Kubernetes 部署](/deploy/kubernetes/)
- 想把这台跑成远程存储节点 → [Docker 部署从节点](/deploy/follower-node/)

:::

## 前置条件

- Docker 或兼容容器运行时
- 一块可以长期保留的数据目录（bind mount 推荐，备份和迁移更直观）
- 正式上线时：一个已解析的域名和反向代理（见 [反向代理](/deploy/reverse-proxy/)）

官方镜像默认以 **非 root 用户** 运行（UID/GID 固定为 `10001:10001`，用户名 `aster`），并内置了基于 `/health/ready` 的 `HEALTHCHECK`。

### 选择完整镜像或 slim 镜像

默认标签仍然发布完整镜像，内置 `vips`、`ffmpeg` 和 `ffprobe`，适合需要 HEIC / AVIF / PDF 封面、视频缩略图或视频元数据的实例。Slim 镜像不包含这些外部媒体命令，下载、存储和软件物料清单更小；常见图片与音频的内置处理器、存储提供商原生处理能力，以及数据库、存储、WebDAV、WOPI 和远程节点等其他产品能力不受影响。

| 版本通道 | 默认功能 | 启用 metrics |
| --- | --- | --- |
| 正式版本 | `vX.Y.Z` / `latest` / `stable` | `vX.Y.Z-metrics` / `latest-metrics` / `stable-metrics` |
| Slim | `vX.Y.Z-slim` / `latest-slim` / `stable-slim` | `vX.Y.Z-metrics-slim` / `latest-metrics-slim` / `stable-metrics-slim` |
| 预发布 | `edge` / `edge-slim` | `edge-metrics` / `edge-metrics-slim` |

这些标签按发布通道滚动更新：

- 正式版本发布时，`latest`、`stable` 和对应的 `edge`（包括 metrics、slim 变体）指向同一组多架构 manifest。
- alpha、beta 或 rc 发布时，只移动 `edge`；`latest` 和 `stable` 继续指向上一正式版本。
- 下一次正式版本发布后，`edge` 从最近的预发布版本切回该正式版本。版本号标签始终保留对应发布版本，不会被滚动标签覆盖。

上述规则同时适用于 GHCR 和 Docker Hub。想跟随最新正式版本使用 `latest` 或 `stable`；想在正式版本之间试用最新构建使用 `edge`。

新建 slim 实例时，`vips_cli`、`ffmpeg_cli` 和 `ffprobe_cli` 默认关闭。从完整镜像切换已有实例之前，先到 `管理 -> 系统设置 -> 文件处理 -> 媒体处理` 检查这三个处理器；已有数据库会保留原配置，管理端会分别显示“已配置”“运行时可用”和“有效启用”状态。Slim 容器会将缺失命令报告为不可用，也不会在公开缩略图能力接口中继续声明对应格式。已经生成的缩略图或图片预览缓存仍可读取，只有新派生内容生成会受影响；如果实例需要其中任一能力，继续使用完整镜像。

如果你把宿主机目录直接 bind mount 到 `/data`，**一定要先把目录创建好并把属主改成 `10001:10001`**，否则容器启动时生成 `config.toml`、SQLite 文件或临时目录都会直接报权限错误：

```bash
mkdir -p ./data
sudo chown -R 10001:10001 ./data
```

如果你用 named volume（`docker volume create` 或 compose 里的 `volumes:` 段），Docker 会自动把卷的属主设成容器内运行用户，不需要手动 chown。

:::caution[把数据目录放在 NAS 或外接盘上]
如果 `./data` 来自 FAT / exFAT / SMB / FUSE 等挂载，而该挂载忽略 Unix 权限，服务创建或重写 `config.toml` 时会以 `ConfigFileError::NotPrivate` 拒绝启动（不再悄悄写出他人可读的密钥）；挂载点既不支持不覆盖 rename 也不支持硬链接时还会报 `CreateUnsupported`。挂载选项和错误含义见 [配置文件放在什么文件系统上](/reference/config/#配置文件放在什么文件系统上)。
:::

:::tip[如果这个容器要跑成从节点]
现在 follower 已经支持在启动时直接读取 bootstrap ENV 完成 enroll。  
如果你想用 Docker 把另一台 AsterDrive 接成远程节点，不再建议沿用旧流程手动 `docker exec` 执行 `node enroll`，直接看 [Docker 部署从节点](/deploy/follower-node/)。
:::

## 1. 先试跑一遍

如果你现在还是纯 HTTP 测试环境，可以先直接运行。下面的 `-p 3000:3000` 会监听宿主机所有接口，只能放在受信任的隔离内网；只从本机访问时请改成 `-p 127.0.0.1:3000:3000`，不要把这个 HTTP 入口直接暴露到公网。

```bash
mkdir -p ./data
sudo chown -R 10001:10001 ./data

docker run -d \
  --name asterdrive \
  -p 3000:3000 \
  -e ASTER__SERVER__HOST=0.0.0.0 \
  -e ASTER__DATABASE__URL="sqlite:///data/asterdrive.db?mode=rwc" \
  -v "$(pwd)/data:/data" \
  ghcr.io/astercommunity/asterdrive:latest
```

新安装默认只在第一次初始化时把浏览器 Cookie 的 HTTPS 要求设成关闭，因此纯 HTTP 试跑不需要额外环境变量。如果管理员直接从 HTTPS 来源创建，setup 会在自动登录前开启 Secure Cookie；如果之后才从 HTTP 切到 HTTPS，请到后台开启对应系统设置。

启动后可以用 `docker ps` 看容器状态，正常情况下会在短时间内变成 `healthy`。

## 2. 长期部署：直接编辑宿主机上的 `config.toml`

`config.toml` 现已统一生成在 `/data/config.toml`，与数据库、上传目录位于同一卷下，**不再需要**像旧文档那样将其单独以只读方式挂载到容器中。

按上述命令将 `./data` bind mount 到 `/data` 后，第一次启动时 AsterDrive 会自动生成 `./data/config.toml`，之后可直接在宿主机上编辑该文件以覆盖默认配置，例如：

```toml
[auth]
jwt_secret = "replace-with-your-own-random-secret"

[server]
temp_dir = "/data/.tmp"
upload_temp_dir = "/data/.uploads"
```

修改完成后，重启容器即可生效。`bootstrap_insecure_cookies` 是例外：它只在数据库第一次初始化前有意义，决定分享密码验证 Cookie 的 `auth_cookie_secure` 初始值；登录/会话 Cookie 按请求来源自动标记 Secure。已有实例请在后台系统设置中修改分享验证 Cookie 的安全要求。

## 3. Compose 示例

```yaml
services:
  asterdrive:
    image: ghcr.io/astercommunity/asterdrive:latest
    ports:
      - "3000:3000"
    environment:
      ASTER__SERVER__HOST: 0.0.0.0
      ASTER__DATABASE__URL: sqlite:///data/asterdrive.db?mode=rwc
    volumes:
      - ./data:/data
      - /etc/localtime:/etc/localtime:ro
    restart: unless-stopped
```

第一次执行 `docker compose up -d` 之前，请先按顶部说明执行 `mkdir -p ./data && sudo chown -R 10001:10001 ./data`，将宿主机目录准备好。否则容器内的 `aster` 用户（UID/GID `10001`）将无法写入，导致启动失败。

## 4. Compose 启用 aria2 链接导入

仓库根目录的 `docker-compose.yml` 里带了一个可选的 `aria2` profile。默认 `docker compose up -d` 不会启动它；只有显式打开 profile 时才会拉起 aria2 JSON-RPC 服务。

先准备 AsterDrive 数据目录和 aria2 配置目录。AsterDrive 和 aria2 必须把同一个宿主机 `./data` 挂到容器内同一个 `/data` 路径，因为 AsterDrive 会把 `/data/.tmp/...` 这样的任务临时文件绝对路径传给 aria2：

```bash
mkdir -p ./data ./aria2-config
sudo chown -R 10001:10001 ./data ./aria2-config
```

设置一个 RPC 密钥后启动：

```bash
export ASTERDRIVE_ARIA2_RPC_SECRET="$(openssl rand -hex 24)"
docker compose --profile aria2 up -d
```

然后到 `管理 -> 系统设置 -> 文件处理 -> 链接导入`，在“链接导入引擎注册表”里启用 `aria2`。如果希望内置下载器兜底，就同时保留 `builtin` 启用并排在 `aria2` 后面；如果只想使用 aria2，就关闭 `builtin`。然后把这些运行时配置改成：

| 配置项 | 值 |
| --- | --- |
| `offline_download_temp_dir` | `/data/.tmp/offline-download` |
| `offline_download_aria2_rpc_url` | `http://aria2:6800/jsonrpc` |
| `offline_download_aria2_rpc_secret` | 上面 `ASTERDRIVE_ARIA2_RPC_SECRET` 的值 |

如果只用 Compose 启动 aria2，而 AsterDrive 自己用 `cargo run` 跑在宿主机上，RPC 地址要改成 `http://127.0.0.1:6800/jsonrpc`。这种混合开发模式仍然要求 `offline_download_temp_dir` 是双方都能访问的同一个绝对路径，例如把宿主机的 `./data/offline-download-temp` 挂到 aria2 容器里的 `/srv/asterdrive/offline-download-temp`，并在 AsterDrive 里填写这个宿主机绝对路径。

Compose 示例让两个服务使用同一 UID/GID `10001:10001`，任务暂存目录保持私有 `0700`。宿主机混合开发时，把 aria2 的 `PUID`／`PGID` 改成运行 AsterDrive 的宿主机用户 ID。不同 UID 部署必须显式共享一个可信 GID，并预先把 `offline_download_temp_dir` 根配置为服务账号拥有、共享组可读写执行且非 world-writable 的目录，例如 `2770`。AsterDrive 不再自动开放 `0777`；ACL 可以补充共享组授权，但不能替代它。详情见[链接导入的暂存目录要求](/admin/offline-download/)。

保存后可以在“链接导入引擎注册表”里点“测试 aria2”。服务端会用当前 RPC 地址和密钥调用 `aria2.getVersion`，用于确认 AsterDrive 到 aria2 JSON-RPC 的连通性。

也可以在停机窗口里用 CLI 写入 SQLite 运行时配置：

```bash
docker compose exec asterdrive /usr/local/bin/aster_drive \
  config --database-url "sqlite:///data/asterdrive.db?mode=rwc" \
  set --key offline_download_engine_registry_json \
  --value '{"version":1,"engines":[{"kind":"aria2","enabled":true},{"kind":"builtin","enabled":true}]}'

docker compose exec asterdrive /usr/local/bin/aster_drive \
  config --database-url "sqlite:///data/asterdrive.db?mode=rwc" \
  set --key offline_download_aria2_rpc_url --value http://aria2:6800/jsonrpc

docker compose exec asterdrive /usr/local/bin/aster_drive \
  config --database-url "sqlite:///data/asterdrive.db?mode=rwc" \
  set --key offline_download_temp_dir --value /data/.tmp/offline-download

docker compose exec asterdrive /usr/local/bin/aster_drive \
  config --database-url "sqlite:///data/asterdrive.db?mode=rwc" \
  set --key offline_download_aria2_rpc_secret --value "$ASTERDRIVE_ARIA2_RPC_SECRET"
```

生产环境不要把 aria2 的 `6800` 端口发布到公网；如果不需要宿主机上的 AsterDrive 访问它，也不要发布到宿主机。aria2 实际下载时仍会自行 DNS 解析和出站连接，所以如果你在生产环境启用它，还应该用 Docker 网络、宿主机防火墙或上游网络策略限制它能访问的范围。

完整配置、安全边界和常见问题见 [离线下载](/admin/offline-download/)。

## 5. 数据持久化边界

如果你按上面的命令把 `./data` bind mount 到容器的 `/data`，目录里通常会看到：

- `config.toml`
- `asterdrive.db`
- `uploads/`
- `avatar/`（用户上传头像后）
- `.tmp/`
- `.uploads/`

其中：

- `config.toml`、`asterdrive.db`、`uploads/`，以及如果启用了上传头像的 `avatar/` 需要长期保留
- `.tmp/` 和 `.uploads/` 一般不用备份，但会影响本地磁盘占用

更完整的备份 / 恢复建议见 [备份与恢复](/ops/backup/)。

## 6. 上线验收

第一次部署最值得先确认的项：

- `auth.jwt_secret` 是否已经固定
- 纯 HTTP 首次登录是否正常；它默认使用 `bootstrap_insecure_cookies = true`，无需额外环境变量
- 如果直接从 HTTPS 初始化，Cookie 安全开关是否已自动开启；如果之后才切到 HTTPS，是否已在后台手动开启
- 首页响应头里是否能看到 AsterDrive 返回的页面基线 `Content-Security-Policy`，代理层有没有删掉或覆盖成不兼容的策略
- 如果站点对外访问，`公开站点地址` 是否已经填成真实 `https://` 来源；多个公开域名逐项添加，默认来源放在最前面
- 如果要开放注册、找回密码或邮箱改绑，测试邮件是否已经发通
- 数据库、上传目录和临时目录是否都落在 bind mount 的 `./data` 目录里，没有遗漏写到容器内层
- 默认策略组是否已经创建
- 如果启用了外部 Office / WOPI 打开方式，至少用一个真实 Office 文件试开并保存一次
- 如果启用了 aria2 链接导入，全 Docker 部署下 `offline_download_aria2_rpc_url` 是否指向 Docker 内网地址 `http://aria2:6800/jsonrpc`，`offline_download_temp_dir` 是否是双方都能访问的同一个绝对路径；宿主机 `cargo run` + Compose aria2 的开发模式下 RPC 是否指向 `http://127.0.0.1:6800/jsonrpc`；并且没有把 aria2 RPC 端口暴露到公网
- 如果以后要走 S3 / MinIO，是否已经计划好对象存储浏览器上传放行规则和密钥管理
- 如果这台实例实际要跑成 `follower`，是否已经按 [Docker 部署从节点](/deploy/follower-node/) 配好长期 `start_mode`、一次性 bootstrap ENV，并在主控节点创建远程存储目标、由 remote 策略显式绑定

正式上线前的完整清单见 [生产上线检查清单](/ops/launch-checklist/)。

## 日常维护入口

查看运行状态：

```bash
docker logs -f asterdrive
```

- 升级：见下面"升级"一节，完整版本迁移说明见 [升级与版本迁移](/ops/upgrade/)
- 备份：见 [备份与恢复](/ops/backup/)
- 监控：见 [监控与 Grafana](/ops/monitoring/)
- 排障：容器起不来、上传失败等问题按 [故障排查](/ops/troubleshooting/) 定位

## 升级

如果使用上面的 Compose 示例：

```bash
docker compose pull
docker compose up -d
```

如果是用 `docker run` 直接运行的，步骤一致——拉取新镜像、停止旧容器、用同一条命令再次启动即可（bind mount 的 `./data` 不会受影响）：

```bash
docker pull ghcr.io/astercommunity/asterdrive:latest
docker rm -f asterdrive
# 再次执行前面"先试跑一遍"里的 docker run 命令
```

升级完成后，建议重新打开浏览器页面，重新检查登录、上传、分享、策略组、WebDAV 以及当前正在使用的外部打开方式。
