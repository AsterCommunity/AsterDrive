---
description: "AsterDrive config.toml logging fields: log level, per-module filtering, console and file outputs, rotation and retention, and migrating from the old keys."
title: "Logging"
---

:::tip[This page covers `[logging]`]
First decide where logs should go: stdout, journald, or a file. Then adjust the level and per-module filtering as needed.
When troubleshooting, look at the API response `code` first. If runtime logs include a structured `error_code` field, keep it as well. See [error handling](/en/reference/errors/) for the error code reference.
:::

See the [monitoring capability matrix](/en/ops/monitoring/) for current signals, compiled capabilities and revision evidence.

Leaving `[logging]` out is equivalent to:

```toml
[logging]
level = "info"
targets = {}

[[logging.outputs]]
kind = "console"
format = "text"
```

## Decide Where Logs Should Go First

| Deployment Method | Recommended Approach |
| --- | --- |
| Docker | Use only the `console` output and let the container logging system collect it. |
| systemd | Use only the `console` output and let journald handle it. |
| Bare-metal single process | Add a `file` output with rotation. |

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `level` | `"info"` | Level for every module not listed in `targets`: `off` / `error` / `warn` / `info` / `debug` / `trace` |
| `targets` | `{}` | Per-module levels, keyed by module path (such as `aster_drive` or `aster_forge_db`) |
| `outputs` | One `console` output in `text` format | The list of log outputs, each identified by `kind` |

A `targets` key must be `crate_name` or `crate_name::module` (ASCII letters, digits and `_`; a segment cannot start with a digit). A key matches that module and every module below it; when several keys match, the longest one wins.

### `console` Output

| Field | Default | Purpose |
| --- | --- | --- |
| `kind` | — | Always `"console"` |
| `format` | `"text"` | `text` or `json` |

Writes to stdout. `text` uses colors only when stdout is a terminal; `json` writes one JSON object per line and is never colored.

### `file` Output

| Field | Default | Purpose |
| --- | --- | --- |
| `kind` | — | Always `"file"` |
| `path` | Required | Log file path; must end in a file name |
| `format` | `"text"` | `text` or `json` |
| `rotation` | `"daily"` | `never` (one file, appended to) / `hourly` / `daily` |
| `retention` | `5` | Rotated files kept: a positive integer or `"all"`; allowed only when `rotation` is not `never` |

- With rotation, the date goes between the file stem and the extension: `asterdrive.log` becomes `asterdrive.2026-12-08.log` with daily rotation and `asterdrive.2026-12-08-13.log` with hourly rotation; a name without an extension becomes `<name>.<date>`. Dates are in UTC.
- The directory is created when it does not exist.
- A relative `path` resolves against the directory that contains `data/config.toml`, the same rule as `[server].temp_dir`: `logs/asterdrive.log` lands in `data/logs/asterdrive.log`. The result must stay inside the deployment root (by default the parent of `data/`); use an absolute path to write anywhere else.

### Rules

- `outputs` must not be empty, and it holds at most one `console` and one `file` output.
- Setting `outputs` replaces the default entirely: with only a `file` output, nothing goes to stdout. List both if you want both.
- `[logging]` and every output entry refuse unknown fields, so a misspelled key fails configuration load.
- `retention = 0` is refused; it is not read as "keep everything".

## Examples

### Containers / systemd with centralized logging

```toml
[logging]
level = "info"

[[logging.outputs]]
kind = "console"
format = "json"
```

### Bare metal: console plus a daily-rotated JSON file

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

## How to Choose a Format

- **Local troubleshooting** - `text`, easier to read by eye
- **Centralized logging systems** such as Loki, ELK, or a custom collector - `json`, so fields are structured directly

## Which Takes Priority: `RUST_LOG` or the Config File?

When `RUST_LOG` is set and not blank, it **replaces `level` and `targets` as a whole**, and logging records one INFO line saying so after startup. When it is unset or blank, the config file applies.

`RUST_LOG` accepts only `level` and `target=level` directives, separated by commas:

```bash
RUST_LOG=debug
RUST_LOG=info,aster_forge_db=debug
```

- Without a bare level in the list (for example `RUST_LOG=aster_drive=debug`), only the listed modules log.
- Span and field directives and regular expressions are not supported; a target must be a module path (`aster_drive`, not `aster-drive`).

You can also override the level with an `ASTER__` environment variable:

```bash
ASTER__LOGGING__LEVEL=debug
```

`outputs` is a list; configure it in `config.toml`.

## Startup Fails Instead of Warning

AsterDrive refuses to start, naming the key to fix, when:

- `[logging]` contains an unknown or removed key
- `outputs` is empty, a `kind` appears twice, a `path` does not end in a file name, `retention` is set with `rotation = "never"`, or a `targets` key is not a module path
- `RUST_LOG` is set but invalid
- the log file cannot be created or opened (for example, the directory is not writable)

## Migrating From the Old Keys

The old `format`, `file`, `enable_rotation`, and `max_backups` keys were removed. When `config.toml` still has them, startup rewrites them into one `[[logging.outputs]]` entry as in the table below, after saving the previous file as `config.toml.bak-<timestamp>` next to it. A read-only check (such as `aster_drive doctor`) reads the file as migrated without changing it.

Startup refuses, naming the key, for what it cannot carry over: an environment variable that sets an old key (such as `ASTER__LOGGING__FORMAT` or `ASTER__LOGGING__FILE`, in any spelling), a `[logging]` section that also has `outputs`, a value of the wrong type, a `format` other than `text` or `json`, and `max_backups = 0`. Edit those by hand.

| Old | New |
| --- | --- |
| `format = "json"` | Set on each output: `format = "json"` |
| `file = ""` | Remove it; one `console` output is the default |
| `file = "/var/log/asterdrive.log"` | A `[[logging.outputs]]` entry with `kind = "file"` and `path = "/var/log/asterdrive.log"` |
| `enable_rotation = true` | `rotation = "daily"` (the default) |
| `enable_rotation = false` | `rotation = "never"`, without `retention` |
| `max_backups = 7` | `retention = 7` |

With the old keys, setting `file` wrote only to the file. To keep stdout as well, add a `console` output.

Migration example:

```toml
# Old
[logging]
level = "info"
format = "json"
file = "/var/log/asterdrive.log"
enable_rotation = true
max_backups = 7
```

```toml
# New
[logging]
level = "info"

[[logging.outputs]]
kind = "file"
path = "/var/log/asterdrive.log"
format = "json"
rotation = "daily"
retention = 7
```

:::tip[Runtime logs are not audit logs]

- **Runtime logs** (this page) - Used for troubleshooting. They record requests, errors, and internal events.
- **Audit logs** - Used for accountability. They record "who did what and when". Enable them in `Admin -> System Settings -> Audit Logs`. See [runtime system settings](/en/reference/config/runtime/audit/) for details.

:::
