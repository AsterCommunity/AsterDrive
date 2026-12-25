---
description: "AsterDrive config.toml logging fields: log level, per-module filters, [[logging.outputs]] sinks, rotation retention, and common troubleshooting setups."
title: "Logging"
---

:::tip[This page covers `[logging]`]
Decide first where logs go (stdout / journald / file); the other options revolve around that.
When troubleshooting, check the API `code` first; keep structured `error_code` fields in runtime logs as well. See [Error Code Handling](/en/reference/errors/) for the error-code table.
:::

See the [monitoring capability matrix](/en/ops/monitoring/) for current observability support, compiled capabilities, and version evidence.

```toml
[logging]
level = "info"
# targets = { aster_forge_db = "debug", "sea_orm_migration::migrator" = "warn" }

[[logging.outputs]]
kind = "console"
format = "text"
```

## Decide Where Logs Go First

| Deployment | Recommended |
| --- | --- |
| Docker | Do not write files; print to stdout and let the container log system collect it |
| systemd | Do not write files; hand logs to journald |
| Bare-metal single process | Write to a dedicated file and enable rotation |

## Options

### `[logging]`

| Option | Default | Purpose |
| --- | --- | --- |
| `level` | `"info"` | `trace` / `debug` / `info` / `warn` / `error` |
| `targets` | `{}` | Per-module level overrides by Rust module path, e.g. `{ aster_forge_db = "debug" }`; a target matches itself and its children, longest match wins |
| `outputs` | one `console` text output | Output list, see below; at most one output per `kind` |

### `[[logging.outputs]]`

| `kind` | Fields | Meaning |
| --- | --- | --- |
| `"console"` | `format` | `text` (default) or `json`; writes to standard output |
| `"file"` | `path`, `format`, `rotation`, `retention` | Writes to a file and creates missing directories |
| `"log"` | no other fields | Forwards to a `log` crate implementation; only `kind = "log"` is accepted |

- `format` - `text` (default) or `json`.
- `rotation` - `never`, `hourly`, or `daily` (default). With rotation, the date goes between the file name stem and extension: `logs/aster.log` becomes `logs/aster.2026-12-06.log`.
- `retention` - only with rotation; number of rotated files kept, default `5`. Only files named `<stem>.<date>.<ext>` with a valid rotation date are pruned; the currently open log file is never deleted. There is no byte-size cap; disk limits belong to the deployment.
- Two outputs of the same `kind` refuse the startup. An output whose cargo feature is not compiled into the build (`fmt` for `console`/`file`, `log` for `log`) also refuses startup.

## Which Format to Choose

- **Local troubleshooting** - `text`, easy to read
- **Centralized log systems** (Loki / ELK / self-hosted collectors) - `json`, fields are structured; an error logged as an error object also carries the `<field>.sources` source chain

## Which Wins: `RUST_LOG` or the Config File?

A valid `RUST_LOG` replaces `level` and `targets`; after startup the effective filter is reported once at INFO. An invalid `RUST_LOG` refuses the startup instead of warning and falling back.

The filter syntax accepts only `target=level` (module paths): no span or field directives, and no regular expressions:

```bash
RUST_LOG=info,aster_forge_db=debug
```

You can also override through `ASTER__` environment variables:

```bash
ASTER__LOGGING__LEVEL=debug
```

## Startup Validation

These refuse the startup instead of degrading silently:

- unknown keys in `[logging]` (the old top-level `format`, `file`, `enable_rotation`, and `max_backups` keys count as unknown)
- empty `outputs`, a `targets` key that is not a module path, a file path whose file name is not valid UTF-8, or `retention` set with `rotation = "never"`
- an unopenable log file, an invalid `RUST_LOG`, or a logging subscriber already installed in the process

## Migrating From the Old Shape

Earlier releases wrote `format`, `file`, `enable_rotation`, and `max_backups` directly under `[logging]`; the new configuration uses `[[logging.outputs]]`. On the first start the service rewrites the old keys into the matching output and keeps the previous file as `config.toml.bak-*`:

| Old | New |
| --- | --- |
| no `file`, or `file = ""` | `kind = "console"` |
| `file = "<path>"` | `kind = "file"`, `path = "<path>"` (the old shape wrote only to the file) |
| `format = "text"` / `"json"` (default `text`) | the output's `format` |
| `enable_rotation = true` (default) / `false` | `rotation = "daily"` / `"never"` |
| `max_backups = n` (`n ≥ 1`) | `retention = n`, written only with rotation; the default 5 is unchanged |

Old configurations that cannot be converted automatically (an `outputs` key already present, a value of the wrong type, a `format` other than `text`/`json`, `max_backups = 0`) refuse startup and name the key to fix by hand. The old environment variables `ASTER__LOGGING__FORMAT`, `ASTER__LOGGING__FILE`, `ASTER__LOGGING__ENABLE_ROTATION`, and `ASTER__LOGGING__MAX_BACKUPS` are not rewritten and refuse startup; use the new shape.

Old shape example:

```toml
[logging]
level = "info"
format = "json"
file = "/var/log/asterdrive.log"
enable_rotation = true
max_backups = 7
```

Equivalent complete new form:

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

Add a `kind = "console"` output only when you also want a copy on the terminal; at most one output of each kind.

## Production Example

```toml
[logging]
level = "info"
targets = { aster_forge_db = "warn" }

[[logging.outputs]]
kind = "console"
format = "json"
```

:::tip[Runtime Logs Are Not Audit Logs]

- **Runtime logs** (this page) - for troubleshooting: requests, errors, internal events
- **Audit logs** - for accountability: who did what and when, toggled under `Admin -> System Settings -> Audit Logs`; see [System Settings](/en/reference/config/runtime/audit/)

:::
