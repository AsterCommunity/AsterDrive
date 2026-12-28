# Trash

The following paths are relative to `/api/v1` and require authentication.

## Overview

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/trash` | List trash contents |
| `POST` | `/trash/{entity_type}/{id}/restore` | Restore a file or folder |
| `DELETE` | `/trash/{entity_type}/{id}` | Permanently delete a file or folder |
| `DELETE` | `/trash` | Empty the current user's trash |

`entity_type` can only be `file` or `folder`.

`GET /trash` supports these pagination parameters:

- `folder_limit`: default `200`, max `1000`
- `folder_after_expires_at` / `folder_after_id`: folder cursor
- `file_limit`: default `100`, max `1000`
- `file_after_expires_at` / `file_after_id`: file cursor

The response includes:

- `folders`
- `files`
- `folders_total`
- `files_total`
- `next_folder_cursor`
- `next_file_cursor`

Both folders and files use `(expires_at, id)` cursor pagination; offset is no longer supported. Each cursor is `{ "expires_at": "...", "id": ... }`, and a non-null cursor's two fields can be passed back as the matching `*_after_expires_at` / `*_after_id` pair. Each trash item also includes `expires_at`, which is the automatic cleanup time computed from the current `trash_retention_days`.

## Restore and purge rules

- `GET /trash` returns the current user's trashed folders and files
- if the original parent folder no longer exists, restored items go back to the root
- restoring a folder also restores its deleted descendants
- `DELETE /trash/{entity_type}/{id}` performs permanent deletion
- `DELETE /trash` creates a `trash_purge_all` background task and returns `TaskInfo`

Permanent deletion updates blob reference counts, thumbnails, versions, and quota usage for files. Folders are removed recursively.

Implementation detail:

- the database-side deletion and blob `ref_count` decrement happen first
- physical storage and thumbnail cleanup happen after the transaction
- `file_blobs` metadata is removed only after the object is confirmed deleted
- if storage deletion fails temporarily, the blob metadata is kept and later retried by background maintenance

## Automatic cleanup

In addition to manual purge or permanent deletion, the system also removes expired items according to `trash_retention_days`. The periodic maintenance interval comes from `maintenance_cleanup_interval_secs` and includes jitter so multiple maintenance tasks do not all hit the database and storage at once.
