---
description: "AsterDrive config.toml 日志配置字段：日志级别、按模块过滤、[[logging.outputs]] 输出、轮转保留和排障时的常用写法。"
title: "日志"
---

:::tip[这一篇覆盖 `[logging]`]
先决定日志写到哪里（stdout / journald / 文件），其他选项都是围绕这个来配的。
排障时优先看 API 响应里的 `code`；运行日志里如果有结构化 `error_code` 字段，也一起保留。错误码对照见 [错误码处理](/reference/errors/)。
:::

观测信号的当前支持状态、编译能力及版本证据统一见[监控能力矩阵](/ops/monitoring/)。

```toml
[logging]
level = "info"
# targets = { aster_forge_db = "debug", "sea_orm_migration::migrator" = "warn" }

[[logging.outputs]]
kind = "console"
format = "text"
```

## 先决定日志写到哪里

| 部署方式 | 推荐做法 |
| --- | --- |
| Docker | 不写文件，直接输出到 stdout，让容器日志系统接 |
| systemd | 不写文件，交给 journald |
| 裸机单进程 | 写入单独文件 + 开启轮转 |

## 选项一览

### `[logging]`

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `level` | `"info"` | `trace` / `debug` / `info` / `warn` / `error` |
| `targets` | `{}` | 按 Rust 模块路径覆盖级别，例如 `{ aster_forge_db = "debug" }`；匹配自身及其下级模块，最长匹配优先 |
| `outputs` | 一个 `console` 文本输出 | 输出列表，见下文；`kind` 每种最多一个 |

### `[[logging.outputs]]`

| `kind` | 字段 | 说明 |
| --- | --- | --- |
| `"console"` | `format` | `text`（默认）或 `json`；写到标准输出 |
| `"file"` | `path`、`format`、`rotation`、`retention` | 写到文件，目录不存在时自动创建 |
| `"log"` | 无其他字段 | 转发给 `log` crate 实现；只接受 `kind = "log"` |

- `format` —— `text`（默认）或 `json`。
- `rotation` —— `never`、`hourly` 或 `daily`（默认）。轮转时日期加在文件名主干和扩展名之间：`logs/aster.log` 变成 `logs/aster.2026-12-06.log`。
- `retention` —— 仅在启用轮转时可用，表示保留的轮转文件数，默认 `5`。只清理符合 `<stem>.<date>.<ext>` 的历史文件，绝不删除当前打开的日志文件；没有按字节的大小上限，磁盘容量由部署方自己管理。
- 同一个 `kind` 配置两次会拒绝启动。这个构建没有编译对应输出（`console`/`file` 需要 `fmt`，`log` 需要 `log`）也会拒绝启动。

## 格式怎么选

- **本机排障** —— `text`，肉眼好读
- **对接集中式日志系统**（Loki / ELK / 自建采集） —— `json`，字段直接结构化；记录错误对象时还会带上 `<field>.sources` 错误来源链

## `RUST_LOG` 和配置文件谁优先

设置了有效的 `RUST_LOG` 时，它会替换 `level` 和 `targets`，启动后以 INFO 记录一次实际生效的过滤条件。`RUST_LOG` 无效会拒绝启动，不再只输出警告后回退。

过滤语法只支持 `target=level`（模块路径），不支持 span、字段过滤或正则表达式：

```bash
RUST_LOG=info,aster_forge_db=debug
```

也能用 `ASTER__` 环境变量覆盖：

```bash
ASTER__LOGGING__LEVEL=debug
```

## 启动校验

以下情况都会拒绝启动，而不是静默降级：

- `[logging]` 里有未知键（旧格式的 `format`、`file`、`enable_rotation`、`max_backups` 顶层键也算未知键）
- `outputs` 为空、`targets` 的键不是模块路径、文件路径不是合法的 UTF-8 文件名、`rotation = "never"` 时设置了 `retention`
- 日志文件打不开、`RUST_LOG` 无效，或进程里已经安装过日志订阅器

## 从旧格式迁移

旧版本把 `format`、`file`、`enable_rotation`、`max_backups` 直接写在 `[logging]` 下；新版本改用 `[[logging.outputs]]`。首次启动时服务会自动把旧键改写为对应的输出，原文件保留为 `config.toml.bak-*`：

| 旧配置 | 新配置 |
| --- | --- |
| 没有 `file`，或 `file = ""` | `kind = "console"` |
| `file = "<路径>"` | `kind = "file"`、`path = "<路径>"`（旧格式只写文件） |
| `format = "text"` / `"json"`（默认 `text`） | 输出的 `format` |
| `enable_rotation = true`（默认） / `false` | `rotation = "daily"` / `"never"` |
| `max_backups = n`（`n ≥ 1`） | `retention = n`，仅启用轮转时写入；默认值 5 不变 |

无法自动转换的旧配置（同时写了 `outputs`、类型不对、`format` 不是 `text`/`json`、`max_backups = 0`）会拒绝启动并指出要手改的键。通过环境变量设置旧的 `ASTER__LOGGING__FORMAT`、`ASTER__LOGGING__FILE`、`ASTER__LOGGING__ENABLE_ROTATION`、`ASTER__LOGGING__MAX_BACKUPS` 不会自动改写，会直接拒绝启动，请改用新格式。

旧格式示例：

```toml
[logging]
level = "info"
format = "json"
file = "/var/log/asterdrive.log"
enable_rotation = true
max_backups = 7
```

等价的完整新写法：

```toml
[logging]
level = "info"

[[logging.outputs]]
kind = "file"
path = "/var/log/asterdrive.log"
format = "json"
rotation = "daily"
retention = 7
```

只想额外回显到终端时再添加一个 `kind = "console"` 输出；每种输出最多一个。

## 生产环境示例

```toml
[logging]
level = "info"
targets = { aster_forge_db = "warn" }

[[logging.outputs]]
kind = "console"
format = "json"
```

:::tip[运行日志 ≠ 审计日志]

- **运行日志**（这一页讲的）—— 用于排障，记录请求、错误、内部事件
- **审计日志** —— 用于追责，记录"谁在什么时候做了什么"，在 `管理 -> 系统设置 -> 审计日志` 里开关，详见 [系统设置](/reference/config/runtime/audit/)

:::
