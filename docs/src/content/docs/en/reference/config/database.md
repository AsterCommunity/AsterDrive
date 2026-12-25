---
description: "AsterDrive config.toml database fields: SQLite / PostgreSQL / MySQL connection strings, pool parameters, and backend selection guidance."
title: "Database Configuration"
---

:::tip[This page covers `[database]`]
Which database to connect to, how large the connection pool should be, and how many startup retries to attempt. Not sure which one to choose for a first deployment? Use SQLite. It is easy to change later.
:::

```toml
[database]
url = "sqlite://asterdrive.db?mode=rwc"
pool_size = 10
retry_count = 3
```

## Choose a Database Type First

- **SQLite** - Best for single-node, NAS, personal, or small-team deployments. It has the least operational overhead.
- **PostgreSQL 14 or later** - Use it if you already run PostgreSQL or want to integrate with an existing operations stack.
- **MySQL 8.0.19 or later** - Use it if you already use MySQL and want to keep the stack consistent.

:::tip[Use SQLite for the first deployment]
SQLite is enough for most scenarios. When the deployment grows, you can switch with AsterDrive's built-in cross-database migration tool instead of being locked into the initial choice.
:::

## Database Version Support

| Backend | Minimum Supported Version | Current Validation Coverage |
| --- | --- | --- |
| PostgreSQL | 14 | PostgreSQL 14.24 passes a complete fresh migration, revision-ledger upgrade/rollback/reapply coverage, the production-database smoke suite, and real server startup. Continuous integration runs the complete integration suite on PostgreSQL 16. PostgreSQL 13.23 also completes a fresh migration, but upstream support ended on November 13, 2025, so the project support baseline starts at 14. |
| MySQL | 8.0.19 | A complete fresh migration passes on MySQL 8.0.19; older MySQL 8.0 releases are refused by Forge when the connection opens: they ignore `CHECK` constraints or fail partway through the name-key fill. Continuous integration runs the complete migration and integration suites on MySQL 8.4. |
| MariaDB | Not supported | A complete fresh migration on MariaDB 11.4.12 and 11.8.8 stops at the same place: the baseline's unique indexes use MySQL functional key parts, which MariaDB does not accept in that syntax, and MySQL search creates its full-text index `WITH PARSER ngram`, which MariaDB does not provide; MariaDB 10.11 (shipped by NAS packages and Debian 12) has no `utf8mb4_0900_bin` collation, which Drive relies on. The remaining dialect differences would each need their own code path and a CI backend. |
| TiDB | Not supported | The same functional key parts need `allow-expression-index` on TiDB, which TiDB Cloud Serverless does not offer, and MySQL search runs `MATCH … AGAINST` against an InnoDB `FULLTEXT` index, which TiDB does not implement. |

MariaDB and TiDB are revisited when there is real demand from users outside the project, or when the missing features land upstream.

When it opens the database connection, AsterDrive checks the server through Forge and refuses to start when it does not qualify: MySQL older than 8.0.19 is refused as too old, and MariaDB and TiDB are refused by name as unsupported rather than treated as old MySQL. With binary logging enabled (`log_bin`), `binlog_format` must be `ROW` or `MIXED` (MySQL defaults to `ROW`); `STATEMENT` is refused when the connection opens. `aster_drive doctor` reports these checks. Even when a release meets the minimum version, rehearse production upgrades on a database copy, especially for large deployments.

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `url` | `"sqlite://asterdrive.db?mode=rwc"` | Database connection string |
| `pool_size` | `10` | Connection pool size |
| `retry_count` | `3` | Number of retries when the database connection fails during startup |

## Common Examples

### SQLite

```toml
url = "sqlite://asterdrive.db?mode=rwc"
```

A more common Docker example:

```toml
url = "sqlite:///data/asterdrive.db?mode=rwc"
```

### PostgreSQL

Use PostgreSQL 14 or later; see the version-support table above for the minimum version and current validation coverage.

```toml
url = "postgres://user:password@localhost:5432/asterdrive"
```

When a username or password contains reserved characters such as `@`, `:`, `/`, `?`, or `#`, prefer structured raw credentials. Forge injects and encodes them safely:

```toml
url = { base_url = "postgres://localhost:5432/asterdrive", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

### MySQL

Use MySQL 8.0.19 or later. AsterDrive migrations execute the required generated-column, index, and constraint DDL directly; when the connection opens, Forge rejects servers below 8.0.19, MariaDB, TiDB, and `binlog_format=STATEMENT` while binary logging is on. Run `SELECT VERSION()` on the database before upgrading. See the version-support table above for the minimum version and current validation coverage.

```toml
url = "mysql://user:password@localhost:3306/asterdrive"
```

MySQL supports the same structured form:

```toml
url = { base_url = "mysql://localhost:3306/asterdrive", username = "RAW_USERNAME", password = "RAW_PASSWORD" }
```

In structured mode, `username` and `password` are raw values and must not be percent-encoded in advance; `base_url` must not contain userinfo. AsterDrive does not write these two fields into serialized configuration, Debug output, health details, or doctor output. Restrict access to `data/config.toml`; on Kubernetes, prefer mounting the complete configuration from a Secret instead of placing credentials in command arguments or ordinary logs.

Nested environment variables are also supported:

```bash
ASTER__DATABASE__URL__BASE_URL=postgres://database.internal:5432/asterdrive
ASTER__DATABASE__URL__USERNAME=RAW_USERNAME
ASTER__DATABASE__URL__PASSWORD=RAW_PASSWORD
```

## What Happens During Startup

On every startup, AsterDrive will:

1. Open the database connection
2. Apply migrations automatically to update the schema
3. Continue starting the service

**So daily upgrades do not require you to run migration commands manually.**

## Do Not Change `url` Directly When Switching Database Backends

:::caution[Upgrading within the same database type is OK. Switching across database types is not.]
- Normal upgrades within the same database type - restart directly, and the schema will be completed automatically
- Switching from SQLite to PostgreSQL/MySQL - **do not just change `url` and restart**

Startup migrations only "update the target database schema"; they do not move business data from the old database. For this scenario, first use the `database-migrate` command in the [operations CLI](/en/ops/cli/) to migrate the data, then switch the production instance.
:::

## SQLite Path Semantics

When SQLite uses a relative path, it is resolved relative to the directory containing `data/config.toml`.

| Deployment Method | Default Location |
| --- | --- |
| Run locally | `./data/asterdrive.db` |
| systemd | `WorkingDirectory/data/asterdrive.db` |
| Docker (`sqlite:///data/asterdrive.db?mode=rwc`) | `/data` inside the container |

For long-running deployments, write the SQLite path as a fixed directory or mount it on a persistent volume to avoid surprises from working directory changes.

## How to Tune `pool_size` and `retry_count`

- Single-node or small-team deployment: keep the defaults
- External database starts slowly, such as when orchestration starts the DB later than AsterDrive: increase `retry_count`
- High concurrency and the database itself allows more connections: then consider increasing `pool_size`

## Environment Variables

```bash
ASTER__DATABASE__URL="sqlite:///data/asterdrive.db?mode=rwc"
ASTER__DATABASE__POOL_SIZE=10
ASTER__DATABASE__RETRY_COUNT=3
```
