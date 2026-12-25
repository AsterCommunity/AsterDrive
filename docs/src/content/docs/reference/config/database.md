---
description: "AsterDrive config.toml 数据库配置字段：SQLite / PostgreSQL / MySQL 连接串、连接池参数和后端选择建议。"
title: "数据库配置"
---

:::tip[这一篇覆盖 `[database]`]
连接哪个数据库、连接池多大、启动失败重试几次。第一次部署不知道选哪种？直接用 SQLite，改起来也方便。
:::

```toml
[database]
url = "sqlite://asterdrive.db?mode=rwc"
pool_size = 10
retry_count = 3
```

## 先选数据库类型

- **SQLite** —— 单机、NAS、个人或小团队，最省心
- **PostgreSQL 14 及以上** —— 你已经在跑 PG，或者想接入现有运维体系
- **MySQL 8.0.19 及以上** —— 你已经在用 MySQL，想保持统一

:::tip[第一次部署直接 SQLite]
绝大多数场景 SQLite 够用。规模增长后可通过 AsterDrive 自带的跨数据库迁移工具切换，避免被初始选择限制。
:::

## 数据库版本支持

| 后端 | 最低支持版本 | 当前验证范围 |
| --- | --- | --- |
| PostgreSQL | 14 | PostgreSQL 14.24 已通过完整全新 migration、revision ledger 升级/回滚/重跑、生产数据库 smoke 和真实服务启动；持续集成使用 PostgreSQL 16 运行完整集成测试。PostgreSQL 13.23 也能完成全新 migration，但其上游维护已于 2025-11-13 结束，因此项目支持基线从 14 开始。 |
| MySQL | 8.0.19 | MySQL 8.0.19 的完整全新 migration 已通过；更早的 MySQL 8.0 版本会被 Forge 在打开连接时拒绝：旧版本会忽略 `CHECK` 约束，或在 name-key 填充阶段中途失败。持续集成使用 MySQL 8.4 运行完整 migration 和集成测试。 |
| MariaDB | 不支持 | MariaDB 11.4.12 和 11.8.8 的完整全新 migration 都会在同一处停止：baseline 的唯一索引使用 MySQL functional key parts，MariaDB 不接受这种语法；MySQL 搜索使用 `WITH PARSER ngram` 创建全文索引，MariaDB 不提供该 parser；NAS 软件包和 Debian 12 搭载的 MariaDB 10.11 没有 Drive 依赖的 `utf8mb4_0900_bin` 排序规则。其余方言差异都需要各自独立的代码路径和 CI 后端。 |
| TiDB | 不支持 | 同样的 functional key parts 在 TiDB 上需要 `allow-expression-index`，TiDB Cloud Serverless 不提供该选项；MySQL 搜索对 InnoDB `FULLTEXT` 索引执行 `MATCH … AGAINST`，TiDB 没有实现。 |

当项目之外出现真实需求，或缺失的能力在上游落地时，再重新评估 MariaDB 和 TiDB。

打开数据库连接时，AsterDrive 会通过 Forge 检查服务器版本并在不满足条件时拒绝启动：MySQL 低于 8.0.19 会按版本过低拒绝；MariaDB 和 TiDB 会按服务器名称报为不支持，而不是当作旧版 MySQL。开启二进制日志（`log_bin`）时，`binlog_format` 必须是 `ROW` 或 `MIXED`（MySQL 默认是 `ROW`），`STATEMENT` 会在打开连接时被拒绝。`aster_drive doctor` 会报告这些检查。即使版本满足最低要求，生产升级前仍应使用数据库副本演练 migration，特别是数据量较大的部署。

## 选项一览

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `url` | `"sqlite://asterdrive.db?mode=rwc"` | 数据库连接字符串 |
| `pool_size` | `10` | 连接池大小 |
| `retry_count` | `3` | 启动阶段连接失败时的重试次数 |

## 常见写法

### SQLite

```toml
url = "sqlite://asterdrive.db?mode=rwc"
```

Docker 里更常见的写法：

```toml
url = "sqlite:///data/asterdrive.db?mode=rwc"
```

### PostgreSQL

使用 PostgreSQL 14 或更高版本；最低版本和当前验证范围见上方版本支持表。

```toml
url = "postgres://user:password@localhost:5432/asterdrive"
```

用户名或密码含 `@`、`:`、`/`、`?`、`#` 等保留字符时，推荐使用结构化原始凭据，Forge 会安全注入并编码：

```toml
url = { base_url = "postgres://localhost:5432/asterdrive", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

### MySQL

使用 MySQL 8.0.19 或更高版本。AsterDrive 的 migration 会直接执行所需的 generated column、索引和约束 DDL；Forge 在打开连接时检查服务器版本和二进制日志格式，低于 8.0.19、MariaDB、TiDB 以及开启 `log_bin` 时的 `binlog_format=STATEMENT` 都会被拒绝启动。升级前请先在数据库上执行 `SELECT VERSION()` 确认版本。最低版本和当前验证范围见上方版本支持表。

```toml
url = "mysql://user:password@localhost:3306/asterdrive"
```

MySQL 同样支持结构化写法：

```toml
url = { base_url = "mysql://localhost:3306/asterdrive", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

结构化模式中的 `username` 和 `password` 是原始值，不要预先 percent-encode；`base_url` 不能再包含 userinfo。AsterDrive 不会把这两个字段写入配置序列化、Debug、health 或 doctor 输出。请限制 `data/config.toml` 的读取权限；在 Kubernetes 中优先通过 Secret 挂载完整配置文件，避免把凭据放进命令行或普通日志。

也可以通过嵌套环境变量注入：

```bash
ASTER__DATABASE__URL__BASE_URL=postgres://database.internal:5432/asterdrive
ASTER__DATABASE__URL__USERNAME=RAW_USERNAME
ASTER__DATABASE__URL__PASSWORD=RAW_PASSWORD
```

## 启动时会自动做什么

每次启动，AsterDrive 都会：

1. 建立数据库连接
2. 自动应用迁移（更新 schema）
3. 继续启动服务

**所以日常升级不需要你手动跑迁移命令。**

## 换数据库后端，不要直接改 `url`

:::caution[同种库升级 OK，跨库切换不行]
- 同一种数据库正常升级 —— 直接重启就好，schema 会自动补齐
- 从 SQLite 换到 PostgreSQL/MySQL —— **不能只改 `url` 然后重启**

启动时的自动迁移只负责"更新目标库 schema"，不会把旧数据库的业务数据搬过去。要走这种场景，先用 [运维 CLI](/ops/cli/) 的 `database-migrate` 把数据迁过去，再切换生产实例。
:::

## SQLite 的路径语义

默认 SQLite 用相对路径时，相对 `data/config.toml` 所在目录解析。

| 部署方式 | 默认落点 |
| --- | --- |
| 本地直接运行 | `./data/asterdrive.db` |
| systemd | `WorkingDirectory/data/asterdrive.db` |
| Docker（写成 `sqlite:///data/asterdrive.db?mode=rwc`） | 容器里的 `/data` |

长期部署，把 SQLite 路径写成固定目录或挂到持久化卷里，避免受工作目录变化影响。

## `pool_size` 和 `retry_count` 怎么调

- 单机、小团队：保持默认
- 外部数据库启动较慢（容器编排里 DB 起得比 AsterDrive 慢）：把 `retry_count` 调高
- 并发高、数据库本身也允许更多连接：再考虑提 `pool_size`

## 对应环境变量

```bash
ASTER__DATABASE__URL="sqlite:///data/asterdrive.db?mode=rwc"
ASTER__DATABASE__POOL_SIZE=10
ASTER__DATABASE__RETRY_COUNT=3
```
