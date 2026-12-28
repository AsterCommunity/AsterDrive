---
description: AsterDrive 单实例 systemd 部署场景页，覆盖运行目录、可执行文件、config.toml、service 文件、首次验收、常用环境变量和 HTTPS 反向代理衔接。
title: "单实例 systemd 部署"
---

:::tip[适用场景]
云主机、物理机、长期稳定运行的 Linux 服务器。
systemd 只负责拉起进程，HTTPS / 域名 / WebDAV 透传全部交给前面的反向代理——请勿让 `aster_drive` 直接暴露到公网。
:::

:::note[不适用场景]

- 已经有容器环境、想要更快的交付方式 → [单实例 Docker 部署](/deploy/docker/)
- 需要多个 Primary 或 Kubernetes 编排 → [负载均衡与多实例](/deploy/multi-instance/)

:::

## 前置条件

- 一台长期运行的 Linux 主机和 sudo 权限
- 从 release 获取的 `aster_drive` 可执行文件
- 正式上线时：一个已解析的域名和反向代理（见 [反向代理](/deploy/reverse-proxy/)）

这类部署最重要的是先定好工作目录，再决定配置文件、数据库、上传目录和临时目录放在哪里。

## 1. 准备运行目录

```bash
sudo useradd -r -s /usr/sbin/nologin asterdrive
sudo mkdir -p /var/lib/asterdrive
sudo chown -R asterdrive:asterdrive /var/lib/asterdrive
```

## 2. 放置可执行文件

把 `aster_drive` 可执行文件放到固定路径，例如：

```bash
sudo install -m 0755 ./aster_drive /usr/local/bin/aster_drive
```

## 3. 准备配置文件

把 `config.toml` 放进 `data/` 目录：

```bash
sudo mkdir -p /var/lib/asterdrive/data
sudo cp config.toml /var/lib/asterdrive/data/config.toml
sudo chown -R asterdrive:asterdrive /var/lib/asterdrive/data
```

使用默认相对路径时，工作目录下通常会出现：

- `data/config.toml`
- `data/asterdrive.db`
- `data/.tmp`
- `data/.uploads`

如果你在管理端创建本地策略并把路径设为 `data/uploads`，该目录会在首次写入时出现；首次启动本身不会创建默认本地策略。

长期部署时，建议数据库路径、本地存储路径和临时目录都尽量使用绝对路径。

如果你准备长期运行，不要只考虑“怎么启动”，还要同时规划备份和恢复。
SQLite、本地存储目录、头像目录和你自定义的本地 `local` 存储根目录，都应该纳入同一套备份策略。见 [备份与恢复](/ops/backup/)。

## 4. 写入 Service 文件

创建 `/etc/systemd/system/asterdrive.service`：

```ini
[Unit]
Description=AsterDrive
After=network.target

[Service]
Type=simple
User=asterdrive
Group=asterdrive
WorkingDirectory=/var/lib/asterdrive
ExecStart=/usr/local/bin/aster_drive
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

内网 HTTP 测试环境默认就能完成首次登录，不需要额外的 Cookie 开关。登录/会话 Cookie 与分享密码验证 Cookie 的 `Secure` 由请求来源（或匹配请求 Host 的公开站点地址）自动决定：纯 HTTP 下不带 `Secure`，HTTPS 下带 `Secure`。

## 5. 启动服务

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now asterdrive
sudo systemctl status asterdrive
```

## 6. 查看日志

```bash
journalctl -u asterdrive -f
```

## 7. 上线验收

- `/health` 返回 200
- 完成管理员和存储初始化后，`/health/ready` 返回 200，且 `data.status` 是 `ready`
- 首页响应头里已经带上 AsterDrive 返回的页面基线 `Content-Security-Policy`
- 首次启动日志里已完成数据库更新和默认策略初始化
- 管理后台里能看到默认策略组
- 浏览器可以正常登录
- 如果启用了 WebDAV，实际挂载路径与 `[webdav].prefix` 一致
- 如果启用了外部 Office / WOPI 打开方式，至少用一个真实 Office 文件试开并保存一次
- 如果把数据库、上传目录或临时目录放到其他磁盘，确认路径和权限没有写错

正式上线前的完整清单见 [生产上线检查清单](/ops/launch-checklist/)。

## 8. 常见环境变量写法

### 把数据库放到其他位置

```ini
Environment=ASTER__DATABASE__URL=sqlite:///srv/asterdrive/asterdrive.db?mode=rwc
```

### 监听所有网卡

```ini
Environment=ASTER__SERVER__HOST=0.0.0.0
```

### 固定登录签名密钥

首次启动会自动生成 `auth.jwt_secret` 等 `[auth]` 下的 6 个密钥并写回 `data/config.toml`，通常无需在 unit 里设置。需要显式指定时，先用 `openssl rand -hex 32` 生成一个随机值，再通过 `[auth].jwt_secret` 或 `ASTER__AUTH__JWT_SECRET` 配置；示例值和文档占位符会被启动拒绝。

### 把这台服务跑成从节点

```ini
Environment=ASTER__SERVER__START_MODE=follower
Environment=ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT=/srv/asterdrive/remote-storage-targets
```

如果还想让从节点启动时自动完成一次性 enroll，可以临时加上：

```ini
Environment=ASTER_BOOTSTRAP_REMOTE_MASTER_URL=https://drive.example.com
Environment=ASTER_BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN=enr_replace_me
```

确认接入成功后，建议删掉这两个 `ASTER_BOOTSTRAP_REMOTE_*`，只保留长期运行需要的 `ASTER__...` 覆盖项。完整流程见 [远程节点](/admin/follower-nodes/)。

## 9. HTTPS 与域名

systemd 只负责把服务拉起来。
如果你要提供 HTTPS、域名、WebDAV 客户端访问，或者外部 Office / WOPI 打开方式，还需要在前面加一层反向代理。代理层负责 TLS、HSTS、上传限制和长连接透传，同时保留 AsterDrive 返回的页面 CSP，见 [反向代理部署](/deploy/reverse-proxy/)。

## 日常维护入口

- 备份：见 [备份与恢复](/ops/backup/)
- 升级：替换可执行文件后 `systemctl restart asterdrive`，完整版本迁移说明见 [升级与版本迁移](/ops/upgrade/)
- 监控：见 [监控与 Grafana](/ops/monitoring/)
- 排障：服务起不来、端口不通等问题按 [故障排查](/ops/troubleshooting/) 定位
