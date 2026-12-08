# aster_drive_migration

## Migration policy

The supported migration chain starts at `m20260512_000001_baseline_schema`.

- Fresh installs run the current migration chain directly.
- Existing supported deployments must already have migration metadata from the current chain.
- Historical pre-`v0.1.0` rebase rows are no longer rewritten in place. Databases that still contain those rows must first be upgraded through a supported intermediate release or restored from a backup made after the current baseline was applied.
- Do not edit `seaql_migrations` by hand. If migration metadata and application tables disagree, fix the database from a backup or an explicitly supported upgrade path.

## Running migrations

AsterDrive runs its migrations at startup and in `aster_drive database-migrate`, through
`aster_drive_migration::run`: AsterForge's own migrations (the `aster_forge_*` tables) first,
then the pending AsterDrive ones. The Forge table imports need the Forge tables, so there is no
standalone migrator binary: sea-orm's `up`/`down`/`fresh` on `Migrator` alone would skip Forge's
step and stop at the first import.

New migrations are written by hand as `src/mYYYYMMDD_NNNNNN_<name>.rs` and registered in
`src/lib.rs`.
