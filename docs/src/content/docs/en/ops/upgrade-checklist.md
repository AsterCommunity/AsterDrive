---
description: "AsterDrive upgrade checklist for the AsterForge 0.1.0-beta.1 release: every configuration change that refuses startup until it is handled, and whether the upgrade migrates it or you edit it."
title: "Upgrade Checklist"
---

This release moves AsterDrive onto AsterForge 0.1.0-beta.1. Several settings that older releases accepted now **refuse startup** with an error that names the setting. Go through this list before you upgrade: each row says what changed, what to do, and whether the upgrade migrates it for you or you edit it by hand.

Back up `config.toml`, the database and local storage first ([Backup and Restore](/en/ops/backup/)), and follow the general steps in [Upgrade and Version Migration](/en/ops/upgrade/).

## Before you start

| Change | What refuses startup | What to do | Handling |
|---|---|---|---|
| Upgrade floor v0.7.3 | A database whose migration history is older than v0.7.3 | Upgrade to v0.7.3 first and start it once so its migrations run, then upgrade to this release | Manual |
| Stop every old instance | Nothing refuses, but old and new instances must not run together: the migration moves five infrastructure tables in one cutover, and the config-sync channel, the storage event channel and the runtime lease ids change, so old and new instances neither hear each other nor share leases | Stop all instances, then start one new instance to migrate | Manual |
| Everyone signs in again | Nothing refuses: every stored session is revoked and tokens from older releases are rejected | Tell users and API clients to sign in again after the upgrade | Automatic |

## Configuration

| Setting | What refuses startup | What to do | Handling |
|---|---|---|---|
| `[logging]` keys `format`, `file`, `enable_rotation`, `max_backups` | In `config.toml` they are rewritten at startup into one `[[logging.outputs]]` entry, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when an environment variable sets one of them (any spelling, such as `ASTER__LOGGING__FORMAT`), when the section also has `outputs`, for a value of the wrong type, a `format` other than `text` or `json`, or `max_backups = 0`. The error names the key | For the file: nothing, unless startup refuses; then edit the named key. For environment variables: delete them and configure the output under `[[logging.outputs]]` in `config.toml`. A read-only `config.toml` is read as migrated but not rewritten; update it before the next release. See [Logging](/en/reference/config/logging/#migrating-from-the-old-keys) | Automatic (file; a backup is written); manual for environment variables |
| `[network_trust] trusted_proxies` | An entry that is empty, has surrounding whitespace, or is not an IP address or CIDR network. The error names its position | Fix or remove the entry, see [Reverse Proxy](/en/deploy/reverse-proxy/) | Manual edit |
| Redis version and eviction | With `[cache] backend = "redis"`: Redis older than 5.0, or a `maxmemory-policy` that may evict keys. The check runs even with `[rate_limit] enabled = false` | Upgrade Redis to 5.0 or newer and use `noeviction`, or accept the risk with `[rate_limit] redis_eviction = "accept_eviction_risk"`, see [Rate Limiting](/en/reference/config/rate-limit/) | Manual edit |
| Cache configuration errors | An unknown `[cache] backend`, an invalid endpoint, or a TLS endpoint the build cannot use. These no longer fall back to the memory cache, in any deployment profile. Only an unreachable Redis falls back, and only in the `single` profile | Fix the `[cache]` section, see [Cache](/en/reference/config/cache/) | Manual edit |
| `[server.follower] managed_ingress_local_root` | The key was renamed to `remote_storage_target_local_root` (it was an accepted alias until this release). In `config.toml` it is renamed at startup, comments kept, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when both names are set, or when an environment variable sets the old name (any spelling, such as `ASTER__SERVER__FOLLOWER__MANAGED_INGRESS_LOCAL_ROOT`) | For the file: nothing, unless both names are set; then keep `remote_storage_target_local_root` and delete the old line. Rename the variable to `ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT`. A read-only `config.toml` is read as renamed but not rewritten | Automatic (file; a backup is written); manual for environment variables |
| `[config_sync] topic` | The key is removed: the notification channel is derived from the namespace and the Redis database number. In `config.toml` the line is deleted at startup, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when an environment variable sets it (any spelling, such as `ASTER__CONFIG_SYNC__TOPIC`) | For the file: nothing. Delete any `ASTER__CONFIG_SYNC__TOPIC` variable: Helm users drop `configSyncTopic` from their values; kustomize overlays drop the variable from the config map. A read-only `config.toml` is read without the key but not rewritten. See [Config Sync](/en/reference/config/config-sync/) | Automatic (file; a backup is written); manual for environment variables |
| `[auth] password_hash_max_concurrency` | A value outside `1` to `64`, in `config.toml` or in `ASTER__AUTH__PASSWORD_HASH_MAX_CONCURRENCY`. CLI commands that load the configuration refuse it too. The error names the key and the range | Set a value from `1` to `64`, see [Authentication](/en/reference/config/auth/) | Manual edit |
| System settings `auth_access_token_ttl_secs` and `auth_refresh_token_ttl_secs` | A stored value that is not a whole number from `1` to `31536000` seconds (365 days). Zero, negative and non-numeric values used to fall back to the default and now refuse startup too. Only primary instances check it. The error names every affected setting and the command that fixes it | Check before upgrading: `./aster_drive config get auth_access_token_ttl_secs` and `./aster_drive config get auth_refresh_token_ttl_secs`. Fix a value with `./aster_drive config set auth_refresh_token_ttl_secs 604800`, likewise for the other setting. This also works after a refused start, with the new binary | Manual, with the CLI |

<!-- auth-credentials: the auth.mfa_secret_key → auth.master_key row and its section are added with the auth credentials change. -->

## After the upgrade

- Check the startup log for the `rate limiting started` line: its `scope` field says whether limits are shared across instances (`shared`) or per instance (`process`).
- Sign in once with an administrator account and open the audit log: the lists page by cursor (previous/next) and no longer show page numbers.
