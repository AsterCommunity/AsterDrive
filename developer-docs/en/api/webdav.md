# WebDAV API and Protocol Capabilities

WebDAV-related content has three parts: accounts, mount entry, and protocol capabilities.

The product adapter lives under `src/webdav/**`: `mod.rs` handles Actix mounting, runtime switches, audit context, and method dispatch; `auth.rs` handles WebDAV-specific Basic Auth; `handlers/` adapts properties, transfers, resource mutations, and locks; and `backend/` implements path resolution, filesystem access, downloads/writes, directory pagination, and lock persistence. AsterForge's `aster_forge_webdav` owns paths, header/body parsing, preconditions, capability advertisement, response grammar, and backend ports.

## Account API

The following paths are relative to `/api/v1` and require authentication.

### Personal accounts

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/webdav-accounts` | List the current user's WebDAV accounts |
| `POST` | `/webdav-accounts` | Create a WebDAV account |
| `PATCH` | `/webdav-accounts/{id}` | Update an account's access scope (`root_folder_id`), `access_mode`, and/or `is_active` |
| `DELETE` | `/webdav-accounts/{id}` | Delete a WebDAV account |
| `GET` | `/webdav-accounts/settings` | Read the active mount prefix and client endpoint |
| `POST` | `/webdav-accounts/test` | Test a set of WebDAV credentials |

### Team accounts

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/teams/{team_id}/webdav-accounts` | List team WebDAV accounts |
| `POST` | `/teams/{team_id}/webdav-accounts` | Create a team WebDAV account |
| `PATCH` | `/teams/{team_id}/webdav-accounts/{account_id}` | Update a team WebDAV account's access scope, `access_mode`, and/or `is_active` |
| `DELETE` | `/teams/{team_id}/webdav-accounts/{account_id}` | Delete a team WebDAV account |

Common details:

- if `password` is empty when creating an account, the server generates a random password
- plaintext password is returned only once at creation time
- for personal accounts, `root_folder_id = null` means the account can access the whole user space; for team accounts, it means the account can access the whole team space
- when `root_folder_id` is provided on creation or `PATCH`, the server verifies that the folder is not trashed and belongs to the personal or team workspace for that account (cross-workspace folders are rejected)
- `PATCH` updates only the fields supplied and requires at least one of `root_folder_id`, `access_mode` or `is_active`. Omit `root_folder_id` to keep the current scope, send `null` for the whole workspace, or send a folder ID to restrict access to that folder. Omit `access_mode` to keep the current mode; omit `is_active` to keep the current enabled state (`false` disables the account immediately). The response includes the read-only `username` and never includes a password or password hash. Neither credential can be changed through this endpoint.
- If the root folder is permanently deleted, the account retains its `root_folder_id` and the list returns `null` for `root_folder_path`. Access stays restricted until you use `PATCH` to select another folder or explicitly clear the restriction.
- changes to `root_folder_id`, `access_mode` or `is_active` take effect immediately on the WebDAV protocol surface: the password-verification cache is kept, but the cached-credential path reloads the account row and re-runs workspace authorization on every request. Changes emit `webdav_account_update` / `team_webdav_account_update` audit events recording old and new folder IDs, resolved paths, access modes and enabled states
- `access_mode` at creation accepts `read_write` (default) or `read_only`; use `PATCH` with `{"access_mode": "read_only"}` to switch it at any time
- for `read_only` accounts, `PUT` / `MKCOL` / `DELETE` / `COPY` / `MOVE` / `PROPPATCH` / `LOCK` / `UNLOCK` always return `403` with no side effects; `PROPFIND` / `GET` / `HEAD` / `OPTIONS` keep working; the read-only policy does not additionally forbid `REPORT`, but its response depends on the report type and resource capabilities (supported reports execute their query, unknown reports answer `422`, and known but unavailable reports answer `409`). Effective permission is always the intersection of the owner's live product permissions and the account access mode; mode changes take effect immediately and stale auth caches never preserve old permissions
- `/settings` returns:
  - `prefix`: the active server mount prefix
  - `endpoint`: a client-usable URL; if `public_site_url` is configured, this is absolute, otherwise it is relative. With multiple public origins, the server matches the current request origin exactly and falls back to the first configured origin when no match is found.
- `/test` validates credentials without requiring a real client mount
- `GET /webdav-accounts` uses cursor pagination: `limit` (default `50`, max `100`) and `after_id`; the response carries `items` / `total` / `limit` / `next_cursor` (the cursor is `{ "id": <id> }` or `null`)
- `GET /teams/{team_id}/webdav-accounts` uses the same `limit` and `after_id` cursor pagination
- team members can create team WebDAV accounts; ordinary members can list, edit, and delete only accounts they created, while team `owner` / `admin` users can list and manage all WebDAV accounts in the team
- team WebDAV accounts must be managed through `/teams/{team_id}/webdav-accounts/*`; the personal `/webdav-accounts/{id}` endpoints reject team accounts

Create request:

```json
{
  "username": "dav-demo",
  "password": null,
  "root_folder_id": 12,
  "access_mode": "read_write"
}
```

Update request (`PATCH /webdav-accounts/{id}` or `PATCH /teams/{team_id}/webdav-accounts/{account_id}`; set `root_folder_id` to `null` for whole-workspace access, omit any field to keep it unchanged, and send `is_active: false` to disable the account):

```json
{
  "root_folder_id": null,
  "access_mode": "read_only",
  "is_active": true
}
```

Read-only accounts fit clients that only consume content: backup pulls, mounted browsing, and monitoring/sync. Mount-style clients (Finder / Windows WebClient) that fail `LOCK` degrade to lock-free read-only access; this is expected.

## Mount URL

The default WebDAV path is:

```text
/webdav
```

Example full URL:

```text
http://localhost:3000/webdav
```

Changing `[webdav].prefix` changes the mount URL as well.

## Protocol capabilities

Common WebDAV methods are supported:

- `PROPFIND`
- `PROPPATCH`
- `MKCOL`
- `PUT`
- `GET`
- `HEAD`
- `DELETE`
- `COPY`
- `MOVE`
- `LOCK`
- `UNLOCK`
- `OPTIONS`

Limits:

- AsterDrive uses immutable `file_revision_histories` / `file_revisions` as the shared product history for REST, WebDAV writes, and WOPI writeback. Every successful create or overwrite appends a revision, and restore appends a new head without truncating history. File resources advertise the RFC 3253 core versioning `version-control` extension (an uncontrolled file is `versionable`; after `VERSION-CONTROL` activates it, it is `checked-in` with the `checkout-checkin` auto-version policy), and version resources live at `<prefix>/.asterdrive-deltav/versions/<uuid>` and are read-only and immutable. `REPORT` supports `version-tree` and `expand-property`; unknown reports answer `422`, and known but currently unavailable reports answer `409`. The mount root and collections do not advertise `version-control`; checkout/checkin, workspace, baseline, and mutable working resources are not supported. The capability declaration in `src/webdav/capability.rs` is authoritative; see the user-facing [WebDAV protocol compatibility](https://drive.docs.astercosm.com/en/reference/webdav-compat/).
- the `/webdav/` mount root is a virtual entry point, not a persisted folder entity. `PROPFIND /webdav/` may list contents and read live DAV properties, but `PROPPATCH /webdav/` explicitly returns `403 Forbidden`; custom dead properties are supported only on concrete files or folders.
- missing `Depth` on `PROPFIND` is parsed as `infinity`; when the target is a collection, the server returns `403` with `DAV:propfind-finite-depth` instead of doing unbounded recursion.
- `COPY` accepts `Depth: 0` or missing / `infinity`, and rejects `Depth: 1`; `COPY Depth: 0` copies only the collection itself and its dead properties, not children.
- `GET` supports `Range: bytes=...` and returns `206 Partial Content` for partial content; `GET` / `HEAD` support `If-None-Match` and return `304` when it matches.
- `PUT`, `DELETE`, `COPY`, and `MOVE` evaluate standard ETag preconditions and WebDAV `If` lock-token conditions.
- `MKCOL` requires an empty request body; non-empty bodies return `415 Unsupported Media Type`.
- `Destination` must stay on the current WebDAV server and under the active WebDAV prefix.
- `LOCK` supports exclusive and shared write locks; multiple shared locks may coexist, while an exclusive lock blocks other shared / exclusive locks.
- creating a `LOCK` on a missing non-collection path creates a zero-byte file and returns `201 Created`.

## Authentication and runtime switches

- Basic Auth: uses a dedicated WebDAV account and may be restricted to `root_folder_id`
- the current WebDAV mount does not accept normal `Authorization: Bearer <jwt>`; Bearer is rejected as an unsupported auth scheme
- if `webdav_enabled = false`, WebDAV requests return `503`
- if `webdav_block_system_files_enabled = true`, WebDAV writes / moves / copies are blocked according to `webdav_block_system_file_patterns`, which by default includes common client junk names such as `.DS_Store`, `._*`, `Thumbs.db`, `desktop.ini`, and `$RECYCLE.BIN`. REST folder listing does not apply this filter

When deployed behind a reverse proxy, make sure the proxy allows WebDAV methods and related headers. See [reverse proxy deployment](https://drive.docs.astercosm.com/en/deploy/reverse-proxy/).

## Conformance and client compatibility testing

For local protocol checks, the pinned Litmus baseline, known-difference management, the real-client matrix, and CI artifacts, see [WebDAV Conformance and Compatibility Testing](../testing/webdav-compliance-testing.md).
