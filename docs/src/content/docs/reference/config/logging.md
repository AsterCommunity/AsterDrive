---
description: "AsterDrive config.toml 日志配置字段：日志级别、按模块过滤、控制台与文件输出、轮转与保留，以及旧版配置迁移。"
title: "日志"
---

:::tip[这一篇覆盖 `[logging]`]
先决定日志写到哪里（stdout / journald / 文件），再按需要调整级别和按模块过滤。
排障时优先看 API 响应里的 `code`；运行日志里如果有结构化 `error_code` 字段，也一起保留。错误码对照见 [错误码处理](/reference/errors/)。
:::

观测信号的当前支持状态、编译能力及版本证据统一见[监控能力矩阵](/ops/monitoring/)。

不写 `[logging]` 时等价于：

```toml
[logging]
level = "info"
targets = {}

[[logging.outputs]]
kind = "console"
format = "text"
```

## 先决定日志写到哪里

| 部署方式 | 推荐做法 |
| --- | --- |
| Docker | 只用 `console` 输出，让容器日志系统接 |
| systemd | 只用 `console` 输出，交给 journald |
| 裸机单进程 | 加一个 `file` 输出，开启轮转 |

## 选项一览

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `level` | `"info"` | 未在 `targets` 里列出的模块使用的级别：`off` / `error` / `warn` / `info` / `debug` / `trace` |
| `targets` | `{}` | 按模块单独设置级别，键是模块路径（如 `aster_drive`、`aster_forge_db`） |
| `outputs` | 一个 `text` 格式的 `console` 输出 | 日志输出列表，每项用 `kind` 区分 |

`targets` 的键必须是 `crate_name` 或 `crate_name::module` 形式（ASCII 字母、数字和 `_`，段首不能是数字）。一个键匹配该模块及其所有子模块，多个键都匹配时取最长的那个。

### `console` 输出

| 字段 | 默认值 | 作用 |
| --- | --- | --- |
| `kind` | — | 固定为 `"console"` |
| `format` | `"text"` | `text` 或 `json` |

输出到 stdout。`text` 只在 stdout 是终端时带颜色；`json` 每行一个 JSON 对象，从不带颜色。

### `file` 输出

| 字段 | 默认值 | 作用 |
| --- | --- | --- |
| `kind` | — | 固定为 `"file"` |
| `path` | 必填 | 日志文件路径，必须以文件名结尾 |
| `format` | `"text"` | `text` 或 `json` |
| `rotation` | `"daily"` | `never`（单个文件持续追加）/ `hourly` / `daily` |
| `retention` | `5` | 保留的轮转文件数：正整数或 `"all"`；仅在 `rotation` 不是 `never` 时可写 |

- 轮转时日期插在文件名和扩展名之间：`asterdrive.log` 按天轮转写成 `asterdrive.2026-12-08.log`，按小时轮转写成 `asterdrive.2026-12-08-13.log`；没有扩展名时追加为 `<name>.<date>`。日期按 UTC 计算
- 所在目录不存在时自动创建
- 相对 `path` 按 `data/config.toml` 所在目录解析，和 `[server].temp_dir` 规则相同：`logs/asterdrive.log` 落到 `data/logs/asterdrive.log`。解析结果不能跳出部署根目录（默认是 `data/` 的上一级），要写到其他位置请用绝对路径

### 规则

- `outputs` 不能为空；`console` 和 `file` 各最多一个
- 写了 `outputs` 就完全替换默认值：只写 `file` 输出时不再输出到 stdout，两个都要就两个都写
- `[logging]` 和每个输出项都拒绝未知字段，拼错的键会让配置加载失败
- `retention = 0` 会被拒绝，不会被当成"全部保留"

## 示例

### 容器 / systemd，对接集中式日志

```toml
[logging]
level = "info"

[[logging.outputs]]
kind = "console"
format = "json"
```

### 裸机：控制台 + 按天轮转的 JSON 文件

```toml
[logging]
level = "info"
targets = { aster_forge_db = "debug" }

[[logging.outputs]]
kind = "console"
format = "text"

[[logging.outputs]]
kind = "file"
path = "/var/log/asterdrive/asterdrive.log"
format = "json"
rotation = "daily"
retention = 7
```

## 格式怎么选

- **本机排障** —— `text`，肉眼好读
- **对接集中式日志系统**（Loki / ELK / 自建采集） —— `json`，字段直接结构化

## `RUST_LOG` 和配置文件谁优先

`RUST_LOG` 设置且不为空时，它**整体替换** `level` 和 `targets`，日志启动后会输出一条 INFO 说明已被覆盖；未设置或为空时使用配置文件。

`RUST_LOG` 只支持 `level` 和 `target=level` 两种写法，用逗号分隔：

```bash
RUST_LOG=debug
RUST_LOG=info,aster_forge_db=debug
```

- 列表里没有单独的级别时（如 `RUST_LOG=aster_drive=debug`），只有列出的模块会输出日志
- 不支持 span / field 指令和正则；目标必须是模块路径（`aster_drive`，不是 `aster-drive`）

日志级别也能用 `ASTER__` 环境变量覆盖：

```bash
ASTER__LOGGING__LEVEL=debug
```

`outputs` 是列表，请写在 `config.toml` 里。

## 启动失败而不是警告

以下情况 AsterDrive 拒绝启动，并在错误里指出要改的键：

- `[logging]` 里有未知或旧版字段
- `outputs` 为空、同一种 `kind` 出现两次、`path` 不以文件名结尾、`rotation = "never"` 却写了 `retention`、`targets` 的键不是模块路径
- `RUST_LOG` 已设置但格式不合法
- 日志文件无法创建或打开（例如目录没有写权限）

## 从旧版配置迁移

旧版的 `format`、`file`、`enable_rotation`、`max_backups` 已删除。`config.toml` 中仍有这些键时，启动时会按下表把它们改写为一个 `[[logging.outputs]]` 条目，改写前把原文件保存为同目录下的 `config.toml.bak-<时间戳>`。只读检查（例如 `aster_drive doctor`）按迁移后的内容读取文件，不会修改它。

无法自动迁移的情况会拒绝启动并指出键名：有环境变量设置了旧键（例如 `ASTER__LOGGING__FORMAT`、`ASTER__LOGGING__FILE`，任何写法）；`[logging]` 同时已有 `outputs`；值类型不对；`format` 不是 `text` 或 `json`；`max_backups = 0`。这些需要手动修改。

| 旧写法 | 新写法 |
| --- | --- |
| `format = "json"` | 写到每个输出项：`format = "json"` |
| `file = ""` | 删除；默认就是一个 `console` 输出 |
| `file = "/var/log/asterdrive.log"` | `[[logging.outputs]]` 加 `kind = "file"`、`path = "/var/log/asterdrive.log"` |
| `enable_rotation = true` | `rotation = "daily"`（默认值） |
| `enable_rotation = false` | `rotation = "never"`，并且不写 `retention` |
| `max_backups = 7` | `retention = 7` |

旧版写了 `file` 时只写文件；新版要同时输出到 stdout，需要再加一个 `console` 输出。

迁移示例：

```toml
# 旧版
[logging]
level = "info"
format = "json"
file = "/var/log/asterdrive.log"
enable_rotation = true
max_backups = 7
```

```toml
# 新版
[logging]
level = "info"

[[logging.outputs]]
kind = "file"
path = "/var/log/asterdrive.log"
format = "json"
rotation = "daily"
retention = 7
```

:::tip[运行日志 ≠ 审计日志]

- **运行日志**（这一页讲的）—— 用于排障，记录请求、错误、内部事件
- **审计日志** —— 用于追责，记录"谁在什么时候做了什么"，在 `管理 -> 系统设置 -> 审计日志` 里开关，详见 [系统设置](/reference/config/runtime/audit/)

:::
