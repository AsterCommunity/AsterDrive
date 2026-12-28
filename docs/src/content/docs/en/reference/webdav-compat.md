---
description: "AsterDrive WebDAV protocol compatibility reference: implemented methods and capabilities, PROPFIND / COPY / MOVE boundaries, lock and versioning boundaries, client validation scope, and the limits quick table."
title: "WebDAV Protocol Compatibility"
---

:::tip[This page is the protocol-layer authority]
For account creation, mounting, filename encoding, and same-name limits from the user side, see [Using WebDAV](/en/using/webdav/); for the global switch, path prefix, and `config.toml` static fields, see [WebDAV Configuration](/en/reference/config/webdav/); for runtime switches and system-file blocking, see [WebDAV (System Settings)](/en/reference/config/runtime/webdav/).
:::

## Implemented Protocol Features

| Category | Methods or capability | Current behavior |
| --- | --- | --- |
| Capability discovery | `OPTIONS` | Returns supported methods and DAV capability declarations |
| Downloads | `GET`, `HEAD` | Supports ETag, `Last-Modified`, conditional requests, and byte `Range`; range reads return `206` |
| Uploads | `PUT` | Creates or overwrites files while applying conditional-header, lock, quota, and storage-policy checks |
| Resource management | `MKCOL`, `DELETE`, `COPY`, `MOVE` | Creates collections, deletes, copies, and moves resources, with `Destination`, `Overwrite`, and related precondition handling |
| Properties | `PROPFIND`, `PROPPATCH` | Reads live properties and stores dead properties on concrete files or folders |
| Locks | `LOCK`, `UNLOCK` | Database-backed exclusive/shared write locks with `If` and `Lock-Token` handling |

A write that exceeds the workspace quota answers `507 Insufficient Storage` with `DAV:quota-not-exceeded` (RFC 4331 §6); other storage space or size limits answer `507` without that precondition.

`GET` streams directly from the storage driver that owns the file. WebDAV does not bypass storage policies: data may still be on local disk, S3-compatible object storage, Azure Blob, OneDrive, or a remote follower node, depending on the workspace's active storage policy.

## `PROPFIND` and Property Boundaries

- A missing `Depth` header is parsed as `infinity`.
- `Depth: infinity` on a collection returns `403 Forbidden` with `DAV:propfind-finite-depth`; the server does not perform unbounded recursive enumeration.
- `Depth: infinity` on a file is handled as a single-resource request.
- `/webdav/` is a virtual mount root, not a persisted folder row. It supports `PROPFIND`, but `PROPPATCH` on the root returns `403 Forbidden`.
- Custom dead properties are stored only on concrete files or folders. Properties in the protected `DAV:` namespace are controlled by the server; attempting to modify a protected property fails the whole `PROPPATCH` atomically: the protected property answers `403` with the `DAV:cannot-modify-protected-property` precondition, other properties in the same request answer `424 Failed Dependency`, and nothing is persisted.

Clients should use `Depth: 1` to list a directory. Do not use the WebDAV mount as an unbounded recursive workspace-enumeration API.

Regular WebDAV clients generate the correct XML automatically, so you do not need to configure the following rules manually. They matter only when you write a script or implement a protocol client:

- `prop`, `allprop`, `propname`, and `include` must belong to the `DAV:` namespace; a same-named element without that namespace is not equivalent;
- an empty request body is treated as `allprop`; once non-empty XML is sent, the body must explicitly select one of `prop`, `allprop`, or `propname`;
- `include` may appear only once and only together with `allprop`;
- after a valid selector is present, other extension elements are ignored according to WebDAV rules instead of making the whole request fail merely because the server does not recognize them; a body containing only unknown elements still has no valid selector and is rejected.

In a handwritten request, declare `xmlns="DAV:"` or use a prefix bound to `DAV:` on the relevant elements. If a regular client suddenly cannot list directories, capture the actual request body and confirm that the reverse proxy did not rewrite the XML.

## `COPY` / `MOVE` Boundaries

- `Destination` is the complete new path of the resource, not the folder to put it in. To move `/b/report.pdf` into `/a/`, send `Destination: /a/report.pdf`. With `Destination: /a/`, the file **replaces the whole `/a/` folder**, because WebDAV overwrites by default. When you write your own scripts, send `Overwrite: F` so that an existing target is refused. Finder, Windows Explorer, and rclone send the complete path.
- `Destination` must use the same origin as the current WebDAV server and remain under the current WebDAV path prefix.
- Cross-server `COPY` and `MOVE` are outside the current scope.
- `COPY` accepts `Depth: 0` or a missing / `infinity` depth and explicitly rejects `Depth: 1`.
- For a folder, `COPY Depth: 0` copies only the folder itself and its dead properties, not its children.
- Requests apply ETag conditions, `If` / `Lock-Token`, and `Overwrite` handling.

## Lock and Versioning Boundaries

AsterDrive supports persistent exclusive/shared write locks and checks relevant lock conditions before move, copy, delete, and overwrite operations. Expired locks are cleaned up, and administrators can remove abnormally retained locks from the admin console.

A collection lock created with `Depth: infinity` covers descendant resources. When a client operates on a descendant and submits the same lock token in the `If` header according to WebDAV rules, AsterDrive validates it against the locked collection's own href instead of treating the valid parent lock token as unauthorized.

AsterDrive supports a restricted subset of RFC 3253 core versioning, with version content kept in the product's canonical revision ledger:

- **Capability declaration**: file resources advertise the `version-control` extension. An uncontrolled file is `versionable`; after `VERSION-CONTROL` activates it, it is `checked-in` with the `checkout-checkin` auto-version policy. Version resources also advertise `version-control`. The mount root and collections do not advertise `version-control`.
- **Version resources**: activated versions live under `/webdav/.asterdrive-deltav/versions/<uuid>` (following the actual WebDAV prefix) and are read-only and immutable. `PUT`, `MOVE`, and `DELETE` on a version resource return the versioning precondition error (`cannot-modify-version`, `cannot-rename-version`, `no-version-delete`); `PROPPATCH` and `LOCK` are not in its allowed methods and answer `405`.
- **Allowed methods**: a `versionable` file allows `OPTIONS`, `GET`, `PUT`, `DELETE`, `COPY`, `MOVE`, `PROPFIND`, `PROPPATCH`, `LOCK`, `UNLOCK`, and `VERSION-CONTROL`; a `checked-in` file additionally allows `REPORT`; a version resource allows `OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `MOVE`, `COPY`, `PROPFIND`, and `REPORT`.
- **Reports**: `REPORT` supports `version-tree` and `expand-property`, exposing a file's versions, version properties, `checked-in`, and `predecessor-set` / `successor-set` links.
- **Out of scope**: RFC 3253 methods such as `CHECKOUT`, `CHECKIN`, `UNCHECKOUT`, `MKWORKSPACE`, `UPDATE`, `LABEL`, `MERGE`, `BASELINE-CONTROL`, and `MKACTIVITY`, along with workspace, baseline, and mutable working-resource workflows.

## How to Read Client Compatibility Claims

The repository uses three layers of WebDAV checks:

1. Rust protocol regression tests;
2. a pinned Litmus 0.18 Phase 0 baseline;
3. real-client workflows for rclone, curl, and cadaver.

Regression coverage also includes common Finder-style `PUT` shapes, special filenames, ranges, conditional requests, locks, and property operations. This means compatibility behavior has repeatable checks; it does not mean every operating system, client, and version combination has been fully certified.

## macOS Client AppleDouble Probe Requests

macOS Finder / WebDAVFS probes `._`-prefixed AppleDouble metadata sidecars (which store Mac-specific metadata such as resource forks and Finder tags) after mounting, including the `._.` entry that corresponds to the mount root — for example `PROPFIND /webdav/._.` in access logs. These names do not exist in AsterDrive, so the server answers with an empty `404` body. That is the protocol-correct response: the resource genuinely does not exist.

Some macOS WebDAVFS versions keep re-sending the same probe at a fixed interval (for example once per second) when the metadata probe keeps failing, which shows up as repeated log lines. This is client behavior, not a server fault; each probe costs one authentication plus one metadata lookup, and no server-side action is needed. Do not "fix" the 404 by creating such files: system-file blocking already rejects writes to names like `._*` and `.DS_Store`, see [WebDAV (System Settings)](/en/reference/config/runtime/webdav/).

To reduce this log noise, unmount WebDAV volumes you are not using or close the corresponding Finder window.

## Limits at a Glance

| Scenario | Current result | Recommendation |
| --- | --- | --- |
| Filename contains `#` | Supported; the URI must contain `%23` | Use a normal WebDAV client; do not hand-write a raw fragment |
| Same-name file/folder siblings | Allowed by the product model; ambiguous in WebDAV, with folder precedence | Avoid these pairs in WebDAV-synchronized directories |
| Collection `PROPFIND Depth: infinity` | `403` with `DAV:propfind-finite-depth` | Use `Depth: 1` for directory listings |
| Mount-root `PROPPATCH` | `403` | Store custom properties only on concrete files/folders |
| Modifying a protected `DAV:` property | `403` + `DAV:cannot-modify-protected-property` | Write only custom dead properties |
| Exceeding the workspace quota | `507` + `DAV:quota-not-exceeded` | Empty the trash or raise the quota; other storage limits answer `507` without that condition |
| Cross-server `COPY` / `MOVE` | Destination is rejected | Download/upload or use client-side synchronization |
| Recursive collection locks | A `Depth: infinity` lock covers descendants, and descendant operations may submit the parent collection lock token | Confirm that the client keeps sending the lock token in the `If` header |
| RFC 3253 DeltaV | Files advertise `version-control` and support `VERSION-CONTROL` and `REPORT` (`version-tree`, `expand-property`); version resources are immutable and undeletable; checkout/checkin, workspace, and baseline are unsupported | Read version trees from WebDAV clients; keep other version management in the AsterDrive web UI/API |
| macOS `._*` AppleDouble probes (e.g. `PROPFIND /webdav/._.`) | `404` (resource does not exist; expected) | Client behavior; safe to ignore; never create these system files |
