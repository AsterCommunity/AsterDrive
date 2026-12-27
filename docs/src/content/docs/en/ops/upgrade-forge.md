---
description: "Upgrading to the AsterForge runtime release: pre-upgrade checklist, configuration and key changes, account and session changes, admin changes, and post-upgrade steps."
title: "Upgrading to the AsterForge Runtime"
---

This release moves accounts, sessions, second factors, invitations, external sign-in, mail delivery, audit, runtime configuration, background tasks, and scheduled tasks onto AsterForge's shared tables and runtime, and moves internal identifiers to the `com.astercosm.drive` namespace. The first start migrates the database in place. Read this page before you upgrade.

> **AsterForge dependency.** This release depends on AsterForge through a git commit and switches back to crates.io once AsterForge 0.1.0-beta.1 is published. That changes nothing in the steps below. Upgrade production instances only with a published release; builds from the development branch are for testing.

## Before you upgrade

1. **Stop every instance.** Rolling upgrades are not supported: the migrations cannot be rolled back, shared tables are imported in place, and the Redis channels for configuration sync and storage events, the scheduled-task namespace, and lease identifiers all change with the product namespace, so old and new instances cannot run together. Plan a maintenance window.
2. **Back up the database, object storage, and `config.toml`.** The upgrade changes many tables and drops or reshapes several legacy ones; a rollback means restoring the pre-upgrade backup.
3. **Confirm your starting point.** This release upgrades in place from v0.7.4 (the last pre-adoption release). If you are on an older release, upgrade to v0.7.4 first and confirm the service works, then perform this upgrade. The database account still needs DDL permissions.
4. **Check the MySQL version and binary log format.** Run `SELECT VERSION()` on MySQL: 8.0.19 or later is required; MariaDB and TiDB are refused by name as unsupported. With binary logging enabled (`log_bin`), `binlog_format` must be `ROW` or `MIXED`; `STATEMENT` is refused when the connection opens. `aster_drive doctor` reports these checks. See [Database Configuration](/en/reference/config/database/).
5. **Check Redis and rate-limit requirements.** With Redis as the cache, the limiter checks the Redis version (5.0 or later) and the eviction policy at startup: by default it requires `maxmemory 0` or `maxmemory-policy noeviction` and refuses startup naming the actual setting; to keep using a Redis that may evict keys you must explicitly set `[rate_limit].redis_eviction = "accept_eviction_risk"`, in which case an evicted rate-limit bucket may admit up to `burst_size` extra requests. An unreachable `[config_sync]` Redis still reconnects with bounded backoff and does not block startup.
6. **Remove `.env`.** `.env` is no longer loaded. Move entries that were in `.env` into `config.toml` or the service's real environment (systemd `Environment=`, Docker `environment:`); `ASTER__*` environment variables keep working.
7. **Check `[logging]` against the new shape.** `[logging]` now has `level`, `targets`, and `[[logging.outputs]]` (`kind = "console"` / `"file"` / `"log"`); the old top-level `format`, `file`, `enable_rotation`, and `max_backups` keys are no longer accepted. The first start rewrites the old keys into the matching output and keeps the previous file as `config.toml.bak-*`; the old `ASTER__LOGGING__*` environment variables refuse startup. See [Logging Configuration](/en/reference/config/logging/#migrating-from-the-old-shape) for the old-to-new table. Example:

   ```toml
   # Old
   [logging]
   level = "info"
   format = "json"
   file = "/var/log/asterdrive.log"
   enable_rotation = true
   max_backups = 7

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

   In addition: an unopenable log file, an invalid `RUST_LOG`, or an already-installed subscriber now refuses startup (previously a warning); `RUST_LOG` accepts only `target=level`, without span or field directives or regular expressions.
8. **Remove `[config_sync].topic` and `ASTER__CONFIG_SYNC__TOPIC`.** The reload channel is derived from the product namespace and the Redis database number in `config_sync.endpoint` (reload is `com.astercosm.drive.config_reload`, Storage SSE is `com.astercosm.drive.storage_events`, and the Redis channel is `com:astercosm:drive:<name>:db<N>`). An old `topic` in the file is removed at startup with `config.toml.bak-*` kept; setting it through the environment refuses startup. Two deployments sharing one Redis must now use different database numbers. See [Configuration Synchronization](/en/reference/config/config-sync/#how-the-channels-are-derived).
9. **Check `network_trust.trusted_proxies`.** An invalid entry, including one with surrounding whitespace, now refuses startup and names the entry's position instead of being skipped with a warning. Behind a reverse proxy or CDN, list the whole chain from AsterDrive's point of view; when an untrusted peer sends forwarding headers, each process logs one `WARN` pointing at a missing proxy hop. See [Reverse Proxy - trusted proxies and CDNs](/en/deploy/reverse-proxy/#trusted-proxies-and-cdns).
10. **Check the master key and storage-credential key.** `auth.mfa_secret_key` and `auth.storage_credential_secret_key` now follow Forge's master-key rule: **32 to 1024 printable ASCII characters, no surrounding whitespace, at least 8 distinct characters**. A key outside the rule refuses startup naming the problem and is never trimmed automatically.
    - Storage-credential key: the previous release trimmed the key before encrypting, so if the configured value has surrounding whitespace, removing the whitespace keeps existing storage credentials readable.
    - MFA key: the previous release neither trimmed nor length-checked it. Legacy MFA envelopes sealed with a padded or short key cannot be opened by the new sealer; keep the old key for the documented migration step, or users affected must re-enroll MFA. If legacy MFA envelopes exist and no usable old key is available, startup refuses and reports how many envelopes need attention (never the key).
    - The first start generates missing keys and writes them back to `config.toml` (`0600`, never writing back values from environment variables). Every instance sharing the database must use the same keys. Losing the master key makes stored MFA secrets and storage credentials unreadable: users re-enroll MFA and administrators re-enter storage credentials. Back up `config.toml` together with the database after upgrading.
11. **Check the secrets for sample values.** If `auth.jwt_secret`, `auth.share_cookie_secret`, `auth.direct_link_secret`, `auth.mfa_secret_key`, `auth.storage_credential_secret_key`, `auth.webdav_auth_cache_secret` or `deployment.internal_proxy_secret` (including values set by the matching `ASTER__*` environment variables) still has a value published in the example file, guides or deployment manifests, startup refuses and names the key and its variable. Remove the value (or unset the variable) and the first start generates a random value and writes it to `config.toml`; with several instances, give every instance the same values. Use the documented change path before replacing the MFA or storage-credential keys that seal stored data.
12. **Check stored runtime settings.** Runtime settings are typed `ConfigKey` declarations; a stored value that does not parse, is outside its type's range, or exceeds 65,535 bytes refuses startup and names the key (earlier releases used the default or kept the old value). Run `aster_drive doctor` before upgrading and fix the reported keys first. Settings without a Forge counterpart are removed or converted to the new form.
13. **Check legacy account data.** Before migrating accounts, the preflight checks the `users` table and lists every row it cannot import, refusing the upgrade without changing anything: a username that does not parse or collides after canonicalization (when two names differ only in case, the lower id keeps the name and the other is refused), an address that does not parse or collides after canonicalization, a status other than `active`/`disabled`, or a `session_version` below 1 or at its maximum. Fix the reported rows and start again. Password hashes are copied as they are; old hashes are upgraded at the next sign-in.

## What changes for users

- **Everyone signs in again.** Sessions are managed by Forge, and the account import advances the session version, so every browser session and bearer token issued before the upgrade stops working. Cookie names become the prefixed `<prefix>-access`, `<prefix>-refresh`, and `<prefix>-csrf` (with `__Host-` over HTTPS), and the refresh cookie is set on `Path=/`; old cookies are no longer read. The panel and API clients sign in again.
- **Existing emailed links and verifications are void.** Unused activation, password reset, and email-change tokens are deleted during the upgrade, and the legacy external sign-in flow tables are dropped in full (including unfinished external sign-in email verifications); a pending email change is cleared. Affected users simply request them again. Consumed tokens stay.
- **Unaccepted invitations are voided on upgrade.** Pending invitations are deleted, and the legacy `user_invitations` history table is dropped by the upgrade migration (accepted, revoked, and expired legacy rows are not kept), so administrators re-send them.
- **Invitations are mailed only.** The invitation link goes to the invited address and nowhere else; the admin panel no longer shows a link to copy. Accepting an invitation creates the account with its address proven. The default lifetime is seven days, with at most one invitation mail a minute and five a day per address. Inviting is refused while mail delivery or the public site URL is not configured.
- **Mailed links need the public site URL.** Activation, reset, email-change, invitation, and external sign-in email links point at the configured public site URL with the secret in the URL fragment (`#token=…`); the page reads the fragment and submits it with `POST`. Without the public site URL these flows return the configuration error `config.public_site_url_required`.
- **Activation takes the password.** The activation link opens a page that asks for the account's password and signs in.
- **Registration hides taken addresses.** With activation on, registering with an address that already has an account answers "check your mail" like any other registration; the owner of the address gets a notice instead of an activation link. With activation off, a taken name or address is answered as such.
- **New passwords have character and length rules.** A new or reset password must be 8 to 128 printable ASCII characters; non-ASCII characters and over-long passwords are refused. Stored passwords still sign in.
- **A password reset signs you in to review your access.** If the address was never confirmed, the reset also removes the account's passkeys, linked sign-ins, and credentials that allow access without a sign-in; the reset page says so before the new password is set. Finishing the review ends every other session of the account while this session continues.
- **Confirming an email change needs a signed-in session.** The link opens a page that asks you to sign in (if you are not) and to confirm; when an administrator moves the account's address, a pending change and its link are voided.
- **The devices list shows live sessions only.** Signed-out and expired sessions no longer appear.
- **Sign-in refusals are one answer.** A wrong password, an unknown account, a disabled account, and one awaiting activation all answer "invalid credentials".
- **Without mail delivery, mail-only actions are not offered.** While no SMTP host, from address, and public site URL are configured, the sign-in page has no "forgot password" link, the reset page says a reset by mail is unavailable (ask an administrator for a temporary password), and account settings hide the email change.
- **Accounts registered after this release that never activate within the window are removed.** Imported accounts awaiting activation stay until activated, reset, or opened by an administrator.

## What changes for administrators

- **Settings that only work through mail need mail delivery and the public site URL.** Turning on registration activation or email sign-in codes is refused until mail delivery and the public site URL are configured; clearing either while such a switch is on is refused too, and the error names the setting to change first.
- **The first account is no longer special.** Administrators manage each other; only the last active administrator cannot be disabled, demoted, or deleted.
- **Administrator account changes are one batch.** Status, address proof, password, mandatory password change, sessions, MFA reset, and the other account fields go through Forge's administration flow in one submission: all apply or none do, with one audit per change. An administrator can waive a due password change.
- **Deleting a user is two steps.** The account's sessions, passkeys, and linked sign-ins end at once and its name is free; a background task (account purge, task kind `com.astercosm.forge.auth.account_purge`) then removes the account's files, shares, WebDAV accounts, and other data in batches. The force-delete request returns before the purge finishes and no longer reports per-category counts up front; the purge logs what each batch removed.
- **External sign-in:** accounts are never linked automatically by email address (a taken address answers "sign in and link"); provider callbacks use one callback URL under the public site URL and external sign-in temporary cookies are managed by Forge; a provider whose stored options are corrupt fails sign-in until an administrator saves its options again; provider client secrets are stored encrypted under the updated key rules.
- **Permanent mail failures are not retried.** A mail the SMTP server refuses permanently (a 5xx reply other than an authentication failure), or one with an unparsable recipient, fails on its first attempt instead of retrying until the budget runs out.
- **Background tasks run on Forge's task queue.** Existing `background_tasks` rows are imported with their ids, statuses, retries, steps, results, and timestamps; task kind wire names and lanes stay the same. The non-dispatchable historical `system_runtime` rows are not imported; scheduled-run results are shown through Forge's scheduled-task status instead. The personal, team, and admin task list, retry, and cancel routes keep working.
- **Cleanups move to Forge scheduled tasks.** Cleanup of audit logs, the mail outbox, account flows (ended sessions, pending sign-ins, expired links and codes, allowance slots, unactivated registrations, purge reconcile), external sign-in temporary flows, and the task queue is scheduled by Forge, runs once per interval cluster-wide, and reports `Worked` / `Idle` / `Failed`. New or adjusted interval and retention settings appear in admin system settings: `maintenance_cleanup_interval_secs` (60 seconds to one day, default 3600), `audit_log_retention_days` (default 90), `mail_outbox_retention_days` (default 30), and `task_retention_days` (default 1); 0 keeps rows forever. Finished mail outbox rows are now removed according to retention.
- **Cleanup tasks and runtime leases use a new namespace.** The scheduled-task namespace and runtime leases move to reverse-DNS identifiers under `com.astercosm.drive`; storage leases, configuration sync, and storage event channels change with it, so old instances must be stopped and upgraded together.
- **List endpoints use cursor pagination.** The folder side of folder and trash listings, shares, tags, teams, configuration, WebDAV accounts, invitations, remote nodes, and the admin lists for users, teams, members, policies, shares, tasks, locks, audit logs, files, and blobs all use cursor (keyset) pagination: cursor and limit instead of offset, with `total` preserved and `next_cursor` returned. Admin tables page with previous/next buttons. OpenAPI and the generated TypeScript SDK are updated; custom clients sending old offset parameters must migrate. The audit log list's `after_value` cursor now carries Forge's cursor JSON (still an opaque string); audit cursors returned by an older version are refused, so clients must restart from the first page.
- **Audit export format changes.** Audit CSV export uses CRLF line endings (RFC 4180); formula neutralization covers every text cell and, besides `= + - @`, tab, and CR, also LF, full-width `＝＋－＠`, and these characters after leading whitespace; row total and the id bound are read in one snapshot.
- **Log field changes.** Request spans record the matched `route` (or `"unmatched"`) instead of the raw `path`; other `path` fields become `temp_path`, `temp_dir`, or `config_file`; `task.name` becomes `task`; JSON logs add `<field>.sources` when an error object is logged. Log queries and dashboards that depend on these fields need updating.
- **Database errors no longer show driver text** in responses.
- **Runtime settings validation is stricter.** An invalid stored setting refuses startup and names the key; runtime settings accept only values produced by the registry. Storage credential decryption and read errors are handled as structured errors.
- **Custom builds and operations scripts.** Database drivers are selected at compile time through the `sqlite` / `postgres` / `mysql` features of `aster_forge_db_migration`; a database URL naming an uncompiled backend refuses config load (`DbError::BackendNotCompiled`); SQLite older than 3.35 is refused; a configuration that requires TLS in a build without a TLS backend is refused (`TlsNotCompiled`). Write transactions now run at READ COMMITTED, so MySQL no longer relies on REPEATABLE READ snapshots or gap locks.

## After you upgrade

- Sign in again as an administrator and check `Admin -> System Settings` and `Admin -> Users`, especially accounts, policy-group bindings, and cleanup retention settings.
- Re-send the invitations that were not accepted yet (they were voided).
- Tell users to sign in again, and ask anyone who needs activation, a password reset, or an email change to start it again.
- Back up `config.toml` (now holding the new keys) together with the database.
- Set `public_site_url` if it is empty: mailed flows return the configuration error until it is set.
- Run `aster_drive doctor` and confirm the database, configuration, and storage checks pass; on MySQL, confirm the version and `binlog_format` checks pass.
- Update custom API clients for cursor pagination and the new session cookies.
