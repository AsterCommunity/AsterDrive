---
description: "AsterDrive config.toml 数据库配置字段：SQLite / PostgreSQL / MySQL 连接串、连接池参数和后端选择建议。"
title: "数据库配置"
---

:::tip[这一篇覆盖 `[database]`]
连接哪个数据库、连接池多大、启动失败重试几次。第一次部署不知道选哪种？直接用 SQLite，改起来也方便。
:::

```toml
[database]
# url 可省略：省略时使用 SQLite "sqlite://asterdrive.db?mode=rwc"（相对配置目录）
url = "sqlite://asterdrive.db?mode=rwc"
pool_size = 10
retry_count = 3
```

## 先选数据库类型

- **SQLite** —— 单机、NAS、个人或小团队，最省心
- **PostgreSQL 14 及以上** —— 你已经在跑 PG，或者想接入现有运维体系
- **MySQL 8.0.13 及以上** —— 你已经在用 MySQL，想保持统一

:::tip[第一次部署直接 SQLite]
绝大多数场景 SQLite 够用。规模增长后可通过 AsterDrive 自带的跨数据库迁移工具切换，避免被初始选择限制。
:::

## 数据库版本支持

| 后端 | 最低支持版本 | 当前验证范围 |
| --- | --- | --- |
| PostgreSQL | 14 | PostgreSQL 14.24 已通过完整全新 migration、revision ledger 升级/回滚/重跑、生产数据库 smoke 和真实服务启动；持续集成使用 PostgreSQL 16 运行完整集成测试。PostgreSQL 13.23 也能完成全新 migration，但其上游维护已于 2025-11-13 结束，因此项目支持基线从 14 开始。 |
| MySQL | 8.0.13 | MySQL 8.0.13 的完整全新 migration 已通过；8.0.12 会在 baseline 使用的 functional key parts 处停止。持续集成使用 MySQL 8.4 运行完整 migration 和集成测试。 |
| MariaDB | 尚未进入支持矩阵 | MariaDB 11.4.12 和 11.8.8 的完整全新 migration 都会在同一处停止：MariaDB 不接受 baseline 使用的 MySQL functional-key-part 索引语法，因此目前没有可声明的最低版本。 |

AsterDrive 不根据数据库返回的版本字符串阻止启动；上表表达的是项目实际支持并验证过的边界，而不是运行时硬编码的版本白名单。即使版本满足最低要求，生产升级前仍应使用数据库副本演练 migration，特别是数据量较大的部署。

## 选项一览

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `url` | 未设置 = `"sqlite://asterdrive.db?mode=rwc"` | 数据库连接字符串，或 `{ base_url, username, password }` 结构化写法（见下文） |
| `pool_size` | `10` | 连接池大小，至少为 `1`；写 `0` 会让配置加载失败 |
| `retry_count` | `3` | 启动阶段连接失败时的重试次数 |

`url` 只接受 `sqlite:`、`postgres://`、`postgresql://` 和 `mysql://`。空字符串、其他 scheme（包括 `mariadb://`）在加载配置时就会被拒绝，不会进入连接重试。

## 数据库后端在构建时选定

支持哪些数据库后端由编译期决定，不是运行时开关。AsterDrive 的构建固定包含 SQLite、PostgreSQL 和 MySQL，以及数据库 TLS。底层规则是：构建里没有的后端，指向它的 `url` 在启动时直接报错并给出需要启用的 feature，而不是在每次重试时连接失败。

## TLS

到 PostgreSQL / MySQL 的 TLS 连接使用 rustls，加密实现为 aws-lc-rs；Redis、SMTP 和出站 HTTP 使用同一套实现。

在连接串里要求 TLS：

```toml
# PostgreSQL
url = "postgres://user:password@db.internal:5432/asterdrive?sslmode=require"
```

```toml
# MySQL
url = "mysql://user:password@db.internal:3306/asterdrive?ssl-mode=REQUIRED"
```

PostgreSQL 的 `require` / `verify-ca` / `verify-full`、MySQL 的 `REQUIRED` / `VERIFY_CA` / `VERIFY_IDENTITY` 视为必须 TLS；`prefer` / `PREFERRED` 允许回落到明文。构建里没有 TLS 后端时，要求 TLS 的配置会在启动时报错，而不是悄悄改用明文；AsterDrive 的构建固定带 TLS，正常不会遇到。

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

使用 MySQL 8.0.13 或更高版本。AsterDrive 的 migration 会直接执行所需的 generated column、索引和约束 DDL；最低版本和当前验证范围见上方版本支持表。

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

SQLite 的写连接固定为 1 个，用来串行化写事务；`pool_size` 对 SQLite 只影响读连接池。

## 对应环境变量

```bash
ASTER__DATABASE__URL="sqlite:///data/asterdrive.db?mode=rwc"
ASTER__DATABASE__POOL_SIZE=10
ASTER__DATABASE__RETRY_COUNT=3
```
