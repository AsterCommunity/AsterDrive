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
| Usernames and email addresses become canonical | Two accounts whose usernames or addresses are equal once normalized (usernames lowercased, addresses NFC with lowercase ASCII and a UTS46 domain, for example `Alice` and `alice`), or a stored value that no longer parses. The upgrade checks this before it changes anything and lists every affected row by table and id | Resolve each listed collision, then upgrade again. Either force-delete one of the two accounts on the old release (admin console), or change the stored value of one of them in the database: `UPDATE users SET username = '<new>' WHERE id = <id>` (or `email`). Pick a new value that is already canonical and unused by any other account: a username of 4 to 16 lowercase ASCII letters, digits, `_` or `-`, or an all-lowercase, ASCII-only address without surrounding spaces. Neither the admin console nor the CLI can rename a user yet (#847). Usernames are case-insensitive and stored lowercased from now on | Manual |

## Configuration

| Setting | What refuses startup | What to do | Handling |
|---|---|---|---|
| `[logging]` keys `format`, `file`, `enable_rotation`, `max_backups` | In `config.toml` they are rewritten at startup into one `[[logging.outputs]]` entry, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when an environment variable sets one of them (any spelling, such as `ASTER__LOGGING__FORMAT`), when the section also has `outputs`, for a value of the wrong type, a `format` other than `text` or `json`, or `max_backups = 0`. The error names the key | For the file: nothing, unless startup refuses; then edit the named key. For environment variables: delete them and configure the output under `[[logging.outputs]]` in `config.toml`. A read-only `config.toml` is read as migrated but not rewritten; update it before the next release. See [Logging](/en/reference/config/logging/#migrating-from-the-old-keys) | Automatic (file; a backup is written); manual for environment variables |
| `[network_trust] trusted_proxies` | An entry that is empty, has surrounding whitespace, or is not an IP address or CIDR network. The error names its position | Fix or remove the entry, see [Reverse Proxy](/en/deploy/reverse-proxy/) | Manual edit |
| Redis version and eviction | With `[cache] backend = "redis"`: Redis older than 5.0, or a `maxmemory-policy` that may evict keys. The check runs even with `[rate_limit] enabled = false` | Upgrade Redis to 5.0 or newer and use `noeviction`, or accept the risk with `[rate_limit] redis_eviction = "accept_eviction_risk"`, see [Rate Limiting](/en/reference/config/rate-limit/) | Manual edit |
| Cache configuration errors | An unknown `[cache] backend`, an invalid endpoint, or a TLS endpoint the build cannot use. These no longer fall back to the memory cache, in any deployment profile. Only an unreachable Redis falls back, and only in the `single` profile | Fix the `[cache]` section, see [Cache](/en/reference/config/cache/) | Manual edit |
| `[server.follower] managed_ingress_local_root` | The key was renamed to `remote_storage_target_local_root` (it was an accepted alias until this release). In `config.toml` it is renamed at startup, comments kept, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when both names are set, or when an environment variable sets the old name (any spelling, such as `ASTER__SERVER__FOLLOWER__MANAGED_INGRESS_LOCAL_ROOT`) | For the file: nothing, unless both names are set; then keep `remote_storage_target_local_root` and delete the old line. Rename the variable to `ASTER__SERVER__FOLLOWER__REMOTE_STORAGE_TARGET_LOCAL_ROOT`. A read-only `config.toml` is read as renamed but not rewritten | Automatic (file; a backup is written); manual for environment variables |
| `[config_sync] topic` | The key is removed: the notification channel is derived from the namespace and the Redis database number. In `config.toml` the line is deleted at startup, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when an environment variable sets it (any spelling, such as `ASTER__CONFIG_SYNC__TOPIC`) | For the file: nothing. Delete any `ASTER__CONFIG_SYNC__TOPIC` variable: Helm users drop `configSyncTopic` from their values; kustomize overlays drop the variable from the config map. A read-only `config.toml` is read without the key but not rewritten. See [Config Sync](/en/reference/config/config-sync/) | Automatic (file; a backup is written); manual for environment variables |
| `auth.mfa_secret_key` | The key was renamed to `master_key`. In `config.toml` it is renamed at startup, comments and value kept, after the previous file is saved as `config.toml.bak-<timestamp>`. Startup refuses when both names are set, or when an environment variable sets the old name (any spelling, such as `ASTER__AUTH__MFA_SECRET_KEY`) | For the file: nothing, unless both names are set; then keep `master_key` and delete the old line. Rename the variable to `ASTER__AUTH__MASTER_KEY` without changing its value. A read-only `config.toml` is read as renamed but not rewritten. The value must still meet the rules in the next row | Automatic (file; a backup is written); manual for environment variables |
| `auth.master_key`, `auth.storage_credential_secret_key` | An empty value, or one that breaks the master key rules: shorter than 32 or longer than 1024 bytes, surrounding whitespace, fewer than 8 distinct characters, a character outside printable ASCII. Also a value that is not a quoted string in `config.toml`. The error names the setting and the fix | Move the old value to its legacy setting and configure a compliant key, see [below](#validated-master-keys) | Manual edit |

## Validated master keys

Keys AsterDrive generated (64 hex characters) already follow the rules: startup renames `auth.mfa_secret_key` in `config.toml`, and an environment variable only needs the rename in the table above. If startup refuses a key you chose yourself:

1. Move its old value to the legacy setting: `auth.legacy_mfa_secret_key` (`ASTER__AUTH__LEGACY_MFA_SECRET_KEY`) for `master_key`, `auth.legacy_storage_credential_secret_key` (`ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY`) for `storage_credential_secret_key`. A storage key whose only problem is surrounding whitespace needs no legacy setting: remove the whitespace. Earlier releases read an all-digit or `true`/`false` environment value as a number or a boolean; nothing to do about that: startup tries the form they used.
2. Set the key to a compliant value, generated once (for example `openssl rand -hex 32`) and configured identically on every instance.
3. Start once. Startup reseals the stored MFA secrets and storage credentials under the new key and logs what it could not open, by the id you act on.
4. Remove the legacy setting once every instance runs this release and the log reports that every secret opens with the new key.

This release reads environment values as written. A secret that earlier releases read as a number (all digits) or a boolean, such as `auth.jwt_secret`, `auth.share_cookie_secret` or `auth.direct_link_secret`, therefore has a different value now: sessions, share cookies and direct links signed with it end, and are issued again. The envelope keys are not affected: startup reseals what they sealed.

The details, including what to do about secrets that open with neither key, are in [Authentication](/en/reference/config/auth/#upgrading-to-validated-master-keys).

## After the upgrade

- Check the startup log for the `rate limiting started` line: its `scope` field says whether limits are shared across instances (`shared`) or per instance (`process`).
- Sign in once with an administrator account and open the audit log: the lists page by cursor (previous/next) and no longer show page numbers.
- Activation, password reset and email change links mailed before the upgrade no longer work, and pending email changes are cleared: users request a new link or start the change again. A pending change no longer reserves its address; whoever confirms an address first owns it.
- An expired verification link now answers `400 auth.contact_verification_invalid`, like an unknown or used one, instead of `410 auth.contact_verification_expired`. API clients that handled `410` handle `400` instead.
