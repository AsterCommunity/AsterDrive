---
description: "AsterDrive upgrade and version migration: pre-upgrade backup, Docker and systemd upgrade steps, MySQL large-table notes, post-upgrade validation, browser cache handling, and rollback."
title: "Upgrade and Version Migration"
---

This page covers the AsterDrive version upgrade flow: what to back up before upgrading, how to upgrade binary and Docker deployments, how to verify after upgrade, and how to roll back if something goes wrong.
Find the section matching your deployment method.

:::caution[Back up before upgrading]
Stable releases aim to keep upgrade paths clear, but upgrades may still include database migrations, configuration item migrations, or image dependency changes. Before upgrading, fully back up `config.toml`, the database, and local storage directories. See [Backup and Restore](./backup/).
:::

## Do These Before Upgrading

No matter which deployment method you use, do these first:

1. **Read the corresponding version section in the [changelog](https://github.com/AsterCommunity/AsterDrive/blob/master/CHANGELOG.md)**, especially `Changed` / `Removed` / `Deprecated`.
2. **Take a full backup once**. At minimum, include `data/config.toml`, the database, and all local storage directories. Preserve both the login signing key and the encryption keys in `config.toml`. See [Backup and Restore](./backup/).
3. **Confirm the database account has DDL permissions**. Startup automatically runs migrations. If the account lacks `CREATE` / `ALTER`, startup fails.
4. **Confirm the database server meets the minimum version**. Run `SELECT VERSION()`: MySQL needs 8.0.19 or later; MariaDB and TiDB are not supported. With binary logging enabled, `binlog_format` must be `ROW` or `MIXED`. A MySQL server below 8.0.19 is refused when the new version opens the connection, so upgrade the database server first.
5. **Estimate the downtime window**. Small deployments take tens of seconds. If the database already has a lot of data, read the MySQL section below.

When upgrading to the AsterForge runtime release, work through [Upgrading to the AsterForge runtime](/en/ops/upgrade-forge/) in addition to the general checklist above (stopping instances, configuration migration, master keys, Redis, and sign-in changes).

If you manage production, run the full upgrade flow in a test environment before upgrading production.

## v0.6.3 Security Upgrade Notes

`v0.6.3` is an early security release for **CVE-2026-111943**, which fixes TLS certificate-chain trust. Before upgrading, back up configuration, database, and local storage. Startup runs one migration adding a Blob cleanup observation timestamp and indexes; PostgreSQL builds the indexes concurrently and backfills historical pending records in batches.

Plan for users and API clients to sign in again after upgrading: local session JWTs now use a strict token format, and previously issued tokens are incompatible. Upgrade all Primary instances in one maintenance window to avoid mixing old and new token formats. A custom `auth.jwt_secret` must contain at least 32 bytes.

If the binary includes the `metrics` feature and the deployment needs `/health/metrics`, confirm `[observability.prometheus]` has `enabled = true` in `config.toml`; Prometheus and OTLP exporters are disabled by default. Exporters enabled in configuration but absent from the binary are skipped, including validation of their specific settings, without causing startup failure.

After upgrading, follow the validation checklist in this guide and specifically confirm sign-in, Prometheus scraping, and migration completion in the application logs.


## Name keys and compared columns upgrade (#857)

This release gives file and folder names one uniqueness rule across databases: `name` keeps the spelling the user entered and becomes byte-exact on MySQL, while a new 16-byte `name_key` (folded for Unicode normalization and case) replaces `name` in the live-name unique indexes of `files` and `folders`. The upgrade also moves compared token, key, public id and hash columns and the `entity_properties` identity columns onto `utf8mb4_0900_bin`. **Stop every instance during the upgrade** so an old instance cannot write rows without `name_key`.

The upgrade runs a preflight before changing any schema. If live rows in the same root or folder of one workspace share a folded name (ignoring case and Unicode form), the upgrade is refused without changing anything and the report lists every conflicting group's table, scope, row ids and stored names. Rename the listed rows and start again; nothing is renamed automatically, and rows in the trash do not take part in the check.

On MySQL, the `name` collation change and the `entity_properties` index rebuild can rebuild tables. Reserve a maintenance window for large `files` tables and rehearse with the production row count on a staging copy. For 1,000,000 `files` rows the migration computes and writes one 16-byte key per row and then rebuilds the unique index; measured on a local in-memory SQLite database the migration step took about 10 seconds (excluding table creation). MySQL adds the column collation and index rebuild time, so use the rehearsal timing to size the downtime rather than upgrading during peak traffic.

## Docker Upgrade

The most common and simplest scenario.

```bash
# Pull the latest image
docker pull ghcr.io/astercommunity/asterdrive:latest

# Restart the container
docker compose down
docker compose up -d

# Watch startup logs and confirm migration finishes
docker compose logs -f asterdrive
```

Startup logs show migration phase output. Seeing a message such as `application started` is enough.

If you use `docker run` instead of compose, keep mounted volumes unchanged (`asterdrive-data` volume + `config.toml` mount point).

After upgrading, validate according to [Check These Items Immediately After Startup](./first-check/#check-these-items-immediately-after-startup).

## systemd / Binary Upgrade

```bash
# 1. Stop service
sudo systemctl stop asterdrive

# 2. Back up current binary in case rollback is needed
sudo cp /usr/local/bin/aster_drive /usr/local/bin/aster_drive.bak

# 3. Replace binary
sudo install -m 755 ./aster_drive /usr/local/bin/aster_drive

# 4. Start
sudo systemctl start asterdrive

# 5. Watch logs
sudo journalctl -u asterdrive -f
```

Migrations run automatically at startup. Seeing the service listen on the port normally is enough.

Schema migrations run automatically at startup; the migration-phase error in startup logs is the detailed error. Run `aster_drive doctor` to inspect database and migration status. `database-migrate` is a cross-database-backend data migration command that requires explicit `--source-database-url` and `--target-database-url` and does not run in-place schema upgrades; see [Operations CLI](./cli/).

## MySQL Large Table ALTER Notes

:::caution[Large deployments need a maintenance window]
Some version migrations execute `ALTER TABLE` on multiple tables. The database chooses a DDL algorithm according to its version and table shape, and some operations may still rebuild a table or hold a metadata lock for a long time. AsterDrive supports MySQL 8.0.19 and later, while continuous integration uses MySQL 8.4; rehearse upgrades against your actual data volume when using another supported MySQL release.

Run `SELECT VERSION()` on MySQL before upgrading: a server below 8.0.19 is refused at startup by the new version, so upgrade MySQL first. With binary logging enabled (`log_bin`), `binlog_format` must be `ROW` or `MIXED`; `STATEMENT` is refused too. See the [database version support table](/en/reference/config/database/#database-version-support) for the full boundary.
:::

For large MySQL deployments:

1. **Reserve a maintenance window**. Stop the service, run migration, confirm completion, then start the service.
2. **Or use online schema change tools** such as `gh-ost` or `pt-online-schema-change` to run ALTER first, then start the new version service.

PostgreSQL and SQLite are not affected by this limitation.

If future versions include similar migrations, they will be clearly marked in the [changelog](https://github.com/AsterCommunity/AsterDrive/blob/master/CHANGELOG.md).

## Post-Upgrade Validation

After upgrading, run through this checklist:

1. `/health` returns 200.
2. `/health/ready` returns 200 with `data.status` set to `ready` (this checks the DB, default policy, and lightweight driver prerequisites; it does not prove remote object-storage read/write availability).
3. The admin panel opens normally.
4. Use a real account to log in, upload a file, download, share, and restore one trash item.
5. Run `aster_drive doctor` once.

If WebDAV / WOPI is enabled, also validate:

- WebDAV client can mount, read, and write.
- WOPI client can open Office files.

These validations are not ceremony; they are **your own confidence check** that the upgrade did not break any edge feature.

## Browser Pages and Frontend Assets

AsterDrive's browser page, public sharing page, and server are served by **the same program**. A normal upgrade means upgrading the same image or the same binary; pages and server update together, and you do not need to deploy static assets separately. The reverse proxy also only needs to proxy the whole site to AsterDrive.

If you did not use the official image or binary directly, and instead built or replaced page assets yourself, make sure page assets and server come from the same version during upgrade: stop the service, replace the new server and new page assets in one operation, then start it and refresh the browser cache for acceptance. Mixing page assets and server from different versions produces a half-updated state where "the page is still old but the service is already new":

- The page opens, but buttons fail.
- New-version feature entries do not appear on the page.
- Some dialogs open, but submission fails.
- WOPI or external preview entries display incorrectly, or behave inconsistently with the backend version.

If the page looks wrong after an upgrade, check in order:

1. Confirm the service has upgraded to the expected version.
2. Force-refresh the browser page.
3. For Docker deployments, confirm the container is using the latest image.
4. If you replaced page assets yourself, confirm the page and server come from the same version.

## What If Upgrade Fails

Separate by failure phase:

### Migration Phase Fails

Read the specific error in logs. Common causes:

- Database account lacks DDL permissions -> grant permissions and start again.
- A previous upgrade was interrupted and the migration table state is inconsistent -> back up the current state before contacting developers. This is important.

If you urgently need to restore service, you can roll back to the old version only if **no DDL from the migration actually succeeded**. If migration partially executed, the old version may fail to start because the schema no longer matches. You must restore from backup.

### Some Features "Disappeared" After Startup

They usually did not disappear; their location or name changed. First read the corresponding version section in the [changelog](https://github.com/AsterCommunity/AsterDrive/blob/master/CHANGELOG.md). If the changelog does not mention it, open an issue.

### Behavior Is Abnormal After Startup but There Is No Error

Handle it according to [Troubleshooting](./troubleshooting/).

## Rollback

:::danger[Cross-major-version rollback has data risk]
If the new version has already successfully run migrations and changed the schema, rolling back to an old version usually fails to start because the old binary does not recognize the new schema. Worse, it may start but silently truncate data.

**The safe rollback method is restoring from backup**, not simply replacing the binary with the old one.
:::

Rollback steps:

1. Stop the service.
2. Restore `config.toml`, database, and local storage directories from backup to the point before upgrade.
3. Replace the binary with the old version.
4. Start.
5. Run `aster_drive doctor` to confirm state.

See [Backup and Restore](./backup/#restore-sequence).

## Upgrading from Old Versions

The formal upgrade path for the current version is based on migration history from `v0.1.0` and later. That means the database `seaql_migrations` table should contain the current baseline migration record:

```text
m20260512_000001_baseline_schema
```

If you upgrade from `v0.1.0` or later, follow the Docker / systemd steps above. The service automatically applies subsequent migrations during startup.

Early alpha / beta / rc prerelease builds used migration history that has since been rearranged. The current version no longer includes those rebase compatibility branches, and it will not automatically rewrite old migration records into the current baseline. Instances still on early prerelease history need to first upgrade to an intermediate version that can complete the rebase at that time and confirm migration completion, then continue upgrading; or restore from a backup that already completed the current baseline.

Do not manually modify `seaql_migrations`, and do not empty business tables to bypass migration errors. If migration metadata and real business table structure do not match, directly starting the new version may create harder-to-recover data problems.

:::tip[Unsure which migration range your database is in?]
Back up the current state first, then use the current version's `aster_drive doctor --database-url ...` to inspect the `Database migrations` check item. It lists unknown migration records or pending current migrations.
:::
