# AsterDrive Architecture Overview

This document describes what is already implemented in the repository today, not an early design sketch.

If you are new to the repository, read this page first and then [`module-designs.md`](./module-designs.md).

## 60-second version for new contributors

- AsterDrive is no longer a single-mode monolith. The same codebase now supports two node modes:
  - `primary`: serves the main REST API, public sharing, WebDAV, frontend pages, runtime configuration, and background tasks
  - `follower`: exposes only health checks and the internal object storage protocol, acting as a managed storage node for a remote primary
- Metadata mainly lives in the database, while file content mainly lives in storage drivers. They are linked through `files`, `file_blobs`, `file_revision_histories`, `file_revisions`, and `upload_sessions`. `files` is the materialized current-revision projection, not a second version authority
- Personal spaces and team spaces share the same file pipeline; route and service layers switch scope through `WorkspaceStorageScope`
- The backend main path is still:
  `src/api/routes/*` -> `src/services/*` -> `src/db/repository/*` / `src/storage/*`
- Workspace crates now define explicit foundation boundaries: `aster_drive_model` owns domain types and entities, `aster_drive_migration` owns schema evolution, and `aster_drive_storage` owns storage traits, descriptors, object keys, and structured errors; the root package keeps product behavior and concrete runtime implementations
- WebDAV is not just another REST branch. It is mounted separately under `src/webdav/`
- The binary starts HTTP service by default. With the default `operations-cli` feature enabled, the same entry point also exposes operational subcommands such as `doctor`, `config`, `database-migrate`, and `node enroll`
- Frontend code lives in `frontend-panel/`, and production assets are served directly by the primary node
- Configuration is split into two layers:
  - Static config: `data/config.toml` + `ASTER__...` environment variables
  - Runtime config: database `aster_forge_system_config`, with `src/config/definitions.rs` as the single source of truth

## Where to look first

| Question | Start here | Why |
| --- | --- | --- |
| How the service starts and how primary / follower are distinguished | `src/main.rs`, `src/config/node_mode.rs`, `src/runtime/startup/` | This defines the startup mode, runtime state, and node responsibilities |
| How operational CLI commands run | `src/cli/app.rs`, `src/cli/dispatch.rs`, `src/cli/commands/**` | Subcommands under the `operations-cli` feature are dispatched before HTTP startup |
| Which routes the primary node registers | `src/api/primary.rs`, `src/api/routes/` | This decides the registration order for `/api/v1`, `/health`, `/d`, `/pv`, WebDAV, and the frontend fallback |
| What the follower exposes | `src/api/follower.rs`, `src/api/routes/internal_storage.rs` | The follower only serves the internal storage protocol and health checks |
| How remote-node binding and reverse tunnels work | `src/api/routes/remote_node_control.rs`, `src/services/remote/binding_control.rs`, `src/api/routes/remote_tunnel.rs`, `src/storage/remote_protocol/tunnel/` | The follower pulls binding desired state over an independent control plane and starts data-plane workers only for an effective reverse-tunnel transport |
| How a REST endpoint is implemented | The corresponding `src/api/routes/**` file | Route handlers parse parameters, wrap auth, and adapt responses |
| Where file, team, share, and upload rules live | `src/services/**` | Business semantics are centralized in the service layer |
| How data is queried and written | `src/db/repository/**` | Repository code encapsulates database access and cross-database compatibility details |
| How file content reaches disk, object storage, OneDrive, or remote nodes | `crates/aster_drive_storage/**`, `src/storage/**` | The crate defines traits, descriptors, and structured errors; the root module implements connectors, concrete drivers, registry, policy snapshots, and the remote protocol runtime |
| Why WebDAV is different from REST | `src/webdav/**` | This is a separate protocol entry layer |
| Why team spaces reuse personal-space semantics | `src/services/workspace/scope/`, `src/services/workspace/storage/`, `src/services/workspace/models.rs`, `src/services/workspace/storage_core/`, `src/services/files/folder/`, `src/services/files/file/` | Scope switching, upload orchestration, and the unified storage core all live here |
| How the schema evolves | `crates/aster_drive_migration/`, `crates/aster_drive_model/src/entities/**` | Migration files and entities need to be read together |

When you are chasing a specific feature, the fastest path is usually:

1. Find the entry point in `src/api/routes/**`
2. Jump to `src/services/**`
3. Then inspect `src/db/repository/**`, `crates/aster_drive_storage/**`, `src/storage/**`, or `src/webdav/**`

## Runtime modes and system boundaries

### Primary node

The primary node registers:

- REST API: `/api/v1/*`
- Remote-node binding control plane: `/api/v1/internal/remote-node-control/*`
- Remote-node reverse tunnel internal API: `/api/v1/internal/remote-tunnel/*`
- Health checks: `/health*`
- Public sharing and direct links:
  - `/api/v1/s/{token}*`
  - `/d/{token}/{filename}`
  - `/pv/{token}/{filename}`
- WebDAV: default `/webdav`
- Frontend pages and static assets: fall back through `src/api/routes/frontend.rs`
- Development OpenAPI:
  - `/swagger-ui`
  - `/api-docs/openapi.json`

### Follower node

The follower does not serve normal user APIs, WebDAV, or frontend pages. It only registers:

- Health checks: `/health*`
- Internal object storage protocol: `/api/v1/internal/storage/*`

This internal protocol is currently used for object writes, object assembly, object listing, binding synchronization, and remote storage target control between the primary node and managed remote nodes. The current protocol is `v7` with a `v7` compatibility floor, and the primary / follower supported ranges must overlap. Since `0.4.0`, the control plane only exposes `/targets`; the legacy `/ingress-profiles` compatibility routes have been removed.

The follower periodically calls the primary's `/api/v1/internal/remote-node-control/*` for every master binding and independently converges on the transport resolved by the primary. It starts a tunnel worker for `/api/v1/internal/remote-tunnel/*` only when the binding is enabled and the primary-provided `resolved_transport` is `reverse_tunnel`. Direct and disabled bindings keep control-plane synchronization running without starting tunnel data-plane workers.

## How a request flows

### Ordinary REST requests on the primary

1. `src/main.rs` enters `run_primary_http_server()`
2. `src/api/primary.rs` registers the route modules under `/api/v1`
3. Global middleware runs from outermost to innermost: security headers → request ID → HTTP metrics → runtime CORS → compression. CORS short-circuit responses pass through the first three layers; route-level rate-limit responses still pass through CORS.
4. The corresponding handler in `src/api/routes/**` is hit
5. Protected endpoints then go through route-level JWT auth and rate limiting
6. `src/services/**` applies business rules
7. `src/db/repository/**` handles database reads and writes; binary content flows into `src/storage/**`
8. The route layer returns unified JSON, or directly returns file streams / SSE / WebDAV / Prometheus text responses

Runtime CORS uses Forge's explicit `rejection_response` to map origin and preflight method/header denials to Drive's HTTP 403 / `forbidden` envelope, without inferring rejection from response status or body size. Malformed requests remain validation errors and response-header construction failures remain internal errors. Denials omit CORS grant headers and merge the required `Vary` fields. Allowed, same-origin, no-Origin, static-exempt and inactive requests pass through; a handler's own empty 403 stays unchanged. Extension origins, credentials and hot reload remain runtime configuration policy; follower internal-storage CORS retains its separate contract.

HTTP route limits use Forge's governor-backed Actix middleware. Drive selects the configured quota tier and owns the JSON `rate_limited` response; its HTTP 429 includes `Retry-After` and `X-RateLimit-After` with the same delay. Authentication limiter counters are shared across HTTP workers, not across server processes.

Things to remember:

- `/d/...`, `/pv/...`, file downloads, thumbnails, and share downloads do not use the unified JSON wrapper
- `GET /api/v1/auth/events/storage` is SSE
- `GET /health/metrics` is Prometheus text exposition
- The frontend fallback route is registered last, so API / WebDAV routes must be registered before it

### Internal storage requests on the follower

1. `src/api/follower.rs` only registers `/api/v1/internal/storage/*`
2. `src/api/routes/internal_storage.rs` validates internal signatures or presigned access
3. `remote::master_binding` resolves primary-node bindings, while `remote::storage_target` resolves follower-side remote storage targets
4. `driver_registry` returns the actual storage driver
5. The request is handled by the local / object-storage / remote driver capability interface

If you are debugging remote-node writes, do not start in the normal `files` / `upload` routes.

Remote nodes have two transport modes:

- `direct`: the primary sends HTTP requests straight to the follower's `/api/v1/internal/storage/*`
- `reverse_tunnel`: the primary registers the internal storage request in the tunnel registry; the follower pulls the request through `/api/v1/internal/remote-tunnel/poll` / `/complete` or via the `/connect` WebSocket and returns the result

`auto` selects `direct` or `reverse_tunnel` based on whether the remote node has a non-empty `base_url`.

### WebDAV requests

WebDAV does not go through `src/api/routes/**`. Instead:

1. `crate::webdav::configure()` mounts it on the configured prefix on the primary
2. It checks the runtime `webdav_enabled` switch
3. It performs WebDAV-specific Basic Auth
4. It builds a user-scoped `AsterDavFs`
5. It uses the database lock system and version capability support
6. It enters the WebDAV handler

## Layered structure

```text
┌─────────────────────────────────────────────┐
│ Entry layer                                 │
│  - React frontend / public sharing pages    │
│  - REST API (primary)                       │
│  - Internal Storage API (follower)          │
│  - WebDAV                                   │
├─────────────────────────────────────────────┤
│ Application layer                           │
│  - Routes, DTOs, unified responses, error codes
│  - Middleware for JWT / Admin / Rate Limit / CORS
├─────────────────────────────────────────────┤
│ Business layer                              │
│  - auth / profile / team / file / folder    │
│  - upload / batch / share / trash / task    │
│  - policy / config / audit / webdav / wopi  │
│  - workspace scope / storage core           │
├─────────────────────────────────────────────┤
│ Infrastructure layer                        │
│  - SeaORM + migration                       │
│  - StorageConnector descriptor / action     │
│  - StorageDriver(Local/S3/SFTP/Azure)       │
│  - StorageDriver(Tencent COS/OneDrive)      │
│  - StorageDriver(Remote)                    │
│  - CacheBackend(Memory / Redis)             │
├─────────────────────────────────────────────┤
│ Data layer                                  │
│  - users / teams / team_members             │
│  - folders / files / file_blobs / versions  │
│  - shares / upload_sessions / aster_forge_tasks │
│  - webdav_accounts / aster_forge_system_config / locks │
└─────────────────────────────────────────────┘
```

The practical rule of thumb in this repository remains:

- route layer handles HTTP / protocol adaptation
- service layer handles business semantics
- repo layer handles database reads and writes
- storage layer handles object content

## Key modules

| Module | Current responsibility |
| --- | --- |
| `src/main.rs` | Process and CLI entry; performs common bootstrap, selects the node mode, and hands prepared state to runtime assembly |
| `src/runtime/assembly.rs` | Assembles the full Forge component graph for primary / follower; uses Forge factories directly without rename-forwarding layers |
| `src/runtime/components.rs` | Builds the primary / follower HTTP and mail outbox components and Drive's component adapters |
| `src/runtime/startup/common.rs` | Connects the database, runs migrations, prepares default policies and runtime config, loads policy snapshot / driver registry / cache |
| `src/runtime/startup/primary.rs` | Builds the primary runtime: `RuntimeConfig`, mail sender, SSE broadcaster, and remote protocol runtime |
| `src/runtime/startup/follower.rs` | Builds the follower runtime: keeps only the shared state needed by the follower |
| `src/runtime/tasks.rs` | Declares Drive's primary/follower worker and periodic task bodies; Forge owns lifecycle, lease, scheduled claim, and shutdown |
| `crates/aster_drive_metrics/` | Drive product metrics trait, `NoopMetrics`, and the `aster_forge_metrics` adapter; the root package does not expose the old metrics path |
| `src/api/primary.rs` | Primary route registration |
| `src/api/follower.rs` | Follower route registration |
| `src/api/routes/auth/mod.rs` | Authentication, sessions, preferences, avatars, SSE |
| `src/api/routes/files/` | File read/write, uploads, thumbnails, versions, WOPI startup |
| `src/api/routes/folders.rs` | Folder endpoints and the team-space aggregation entry; team `files` routes are mounted here |
| `src/api/routes/tags.rs` | Personal and team workspace tag libraries, entity tag bindings, and batch tag operations |
| `src/api/routes/admin/` | Admin backend endpoints, including policies, remote nodes, users, teams, share audit, background tasks, storage migration, file / blob observability, config, locks, and audit |
| `src/api/routes/share_public.rs` | Public sharing API, `/d` direct links, and `/pv` preview links |
| `src/api/routes/internal_storage.rs` | Follower internal object storage protocol |
| `src/api/routes/remote_tunnel.rs` | Primary-side remote-node reverse tunnel internal entry |
| `src/services/` | Central business rule layer |
| AsterForge `aster_forge_http` | Product-neutral bounded reqwest response-body reading; Drive callers own product error-code and context mapping |
| `crates/aster_drive_storage/` | Storage traits, capability extensions, connector descriptors, object keys, and structured errors; the root package does not expose legacy compatibility paths |
| `src/storage/connectors/` | Storage connectors: descriptors, fields, actions, connection tests, upload workflows, and credential requirements |
| `src/storage/drivers/` | Local, S3-compatible, SFTP, Azure Blob, Tencent COS, OneDrive, and remote drivers |
| `src/storage/remote_protocol/tunnel/` | Reverse tunnel transport runtime, auth, registry, and streaming responses |
| `src/webdav/` | WebDAV product adapters, auth, lock persistence, and filesystem integration |
| `frontend-panel/` | React 19 + Vite frontend; build artifacts are served by the backend |

## Startup flow

### Common startup steps

The rough order in `src/main.rs` is currently:

1. Install the panic hook
2. Parse root commands in `src/cli/app.rs` and dispatch commands and instance paths in `src/cli/dispatch.rs`; `serve all/api/worker` is always available, while `operations-cli` gates operational subcommands that execute and exit
3. Initialize static config (reads only `config.toml` and `ASTER__*` environment variables; it does not load `.env`)
4. Initialize logging
5. Clean runtime temp directories
6. Choose `primary` or `follower` according to `config.server.start_mode`
7. Hand prepared primary / follower state to `src/runtime/assembly.rs`, which uses `aster_forge_runtime::AsterRuntime` to assemble the HTTP, background task, mail outbox, audit, and database components; the startup audit runs as a required startup phase

Graceful shutdown no longer has a hand-written call order in `main.rs`. `src/runtime/assembly.rs` declares dependencies through Forge component factories; component names are `background_tasks`, `task_consumers`, `task_scheduler`, `mail_outbox`, `account_flows`, `audit`, and `database`.

For task-consuming roles (`all` / `worker`) the graph is:

```text
background_tasks
task_consumers
task_scheduler
mail_outbox    -> depends_on background_tasks, task_consumers, task_scheduler
account_flows
audit          -> depends_on mail_outbox
database       -> depends_on background_tasks, task_consumers, task_scheduler,
                  mail_outbox, account_flows, audit
```

API-only roles mount no `task_consumers`, `task_scheduler`, or `mail_outbox`; followers mount none of them either, and `audit` has no after-dependency there. `audit` is built with `aster_forge_audit::AuditComponent::new(...)`: task-consuming primary roles pass `&[MAIL_OUTBOX_COMPONENT]`, while API-only roles and followers pass `&[]`. `database` is built with `database::DatabaseRuntimeComponent::new(db_handles, dependencies)`, selecting `DB_DEPS_CONSUMING`, `DB_DEPS_API`, or `DB_DEPS_FOLLOWER` by role.

Common startup builds `Arc<AuditWriter>` and holds it explicitly in state; construction does not start background tasks. The owned bundle starts the writer before product startup audit, drains with a timeout, cancels, and joins the worker after producers / mail drain and product shutdown audit. Database dependencies continue to keep the writer's stop phase without an outer timeout.

Prometheus metrics are not initialized directly in `main.rs`. `prepare_common()` creates the product `MetricsRecorder` through `aster_drive_metrics`, after the config-sync runtime id exists:

- the static configuration explicitly enables compiled Prometheus / OTLP metric readers; both are off by default and otherwise the recorder is no-op
- `metrics` provides pull only, `otlp-metrics` push only; one typed schema records once and the two readers export independently; when disabled nothing samples, pushes, or registers an endpoint
- business code, storage-driver wrappers, and background tasks depend directly on `aster_drive_metrics::MetricsRecorder`; Forge middleware and database runtime consumers receive the `aster_forge_metrics::MetricsRecorder` exposed by `forge_recorder()`

### `prepare_common()`

`src/runtime/startup/common.rs` performs the shared preparation for all nodes:

1. Build the config-sync runtime and generate a process-stable runtime id; then create `MetricsRecorder` so database connections and later runtime state share the same recorder
2. Connect to the writer database
3. Run all migrations
4. Prepare SQLite search acceleration if the current backend supports it
5. Keep product storage setup profile-independent; startup does not create a storage policy for either profile
6. In primary mode, reconcile the default policy group only when an administrator-configured default policy exists; multiple Primaries serialize the reconciliation with a database lock
7. Write `aster_forge_system_config` defaults and remove obsolete configuration keys
8. In follower mode, optionally apply the enrollment bootstrap from environment variables
9. In primary mode, validate the deployment topology stored in the database
10. Create the reader database handles
11. Reload `PolicySnapshot`
12. Reload `DriverRegistry` according to the node mode
13. Create the configured cache backend: cluster requires `ReturnError`, single-profile keeps the local fallback path

### Database handles

Runtime state keeps both writer and reader handles through `DbHandles`. Their consistency contract is defined by AsterForge ([AsterCommunity/AsterForge#114](https://github.com/AsterCommunity/AsterForge/issues/114)) and does not change with deployment configuration:

- `state.db` / `state.writer_db()` is the writer. All transactions, writes, read-after-write paths, quota authority checks, login session issuance, current account authorization, refresh token rotation, upload init/chunk/complete/cancel, and repository helpers that rely on SQLite single-connection lock emulation must continue to use the writer.
- `state.writer_db()` is strongly consistent. Transactions, writes, and every read that must observe the latest commit use it: authentication, sessions, authorization, write preconditions, and reads immediately after a write.
- `state.reader_db()` may observe a state older than the latest commit. Treat it that way even though no deployment uses a replica today. Under PostgreSQL / MySQL or in-memory SQLite it is the writer pool itself; under SQLite file databases it is an independent reader pool opened after writer-side migration and bootstrap are complete, with WAL, `mode=ro`, and `PRAGMA query_only=ON`. Use it only for lists, details, search, upload progress, recoverable sessions, presign query stages, public runtime snapshots, and admin overview statistics that do not feed into authoritative write decisions.
- Choosing a handle does not protect a write. A write's preconditions (existence, ownership, status, uniqueness, quota, pending value) are read inside the write transaction after locking the row, and re-checked there. A read outside the transaction, on either handle, is only an early rejection (time-of-check/time-of-use).
- Multi-step mutations commit together: code that takes part in a larger operation accepts the caller's transaction (`*_on(txn)`) instead of opening its own.
- Side effects outside the database follow the transaction outcome. Write paths run through Forge's `aster_forge_db::transaction::with_transaction_effects` (or `with_transaction_effects_retrying`) with a collector from `services::commit_effects`: `CommitEffects` for flows that need only `SharedRuntimeState` (accounts, teams, shares, storage policies), `StorageCommitEffects` for file flows, which adds storage change events and physical cleanup. Cache invalidations, policy snapshot refreshes, reload broadcasts and storage change events run after a confirmed **or unknown** commit outcome. A confirmed commit publishes the user or team policy group it wrote; an unknown outcome re-reads the writer instead, since the value may never have committed, and turns storage change byte deltas into a quota refresh. Blob, upload-session and avatar object deletion runs only after a confirmed commit. A known rollback runs neither. Never invalidate after `with_transaction(..).await?` or `commit(txn).await?`: the `?` returns before the invalidation when the outcome is unknown. Composable steps take `(txn, effects)` (`purge_files_on`, `delete_tree_on`, `update_in_scope_on`, `force_delete_on`). Tests inject an unknown outcome with Forge's `aster_forge_db::testing::commit_failure::fail_commit` (`test-support` dev-dependency feature; PostgreSQL only — SQLite and MySQL cannot reproduce it). Candidate objects staged *before* a retried publication transaction are the exception: `with_transaction_effects_retrying` finishes every attempt, so their compensation on a known rollback follows the final error's commit-outcome flag. See [#782](https://github.com/AsterCommunity/AsterDrive/issues/782).

Drive's action filtering, lazy detail construction, and best-effort policy stay in the audit service; rejected records and direct failures record explicit security metadata without implicit fallback or automatic retry. Mandatory audits continue through Forge DB helpers in the same transaction as product updates. Queries, exports, and retention cleanup wait for the current state's bounded flush; failures and timeouts return product errors, and audit queries use the writer DB so they do not read stale data from a reader after a flush.

Runtime shutdown, startup cleanup, before-shutdown, and service-panic errors propagate to the process exit result. When unconfirmed records remain after cleanup, Drive stores an independent recovery file at `data/audit-recovery/audit-<UUID>.json` and returns failure; Unix file mode is `0600` and a new recovery directory is `0700`. The file keeps the original request, batch/direct counts, and failure classification without the raw driver error. A write failure also returns an error. A recovery record may already have committed to the database, so operators verify before replaying; the recovery directory is not part of temporary-directory cleanup.

The mail outbox boundary has also converged on Forge:

- `MailTemplateCode`, `StoredMailPayload`, `MailOutboxStatus`, dispatch stats, and retry policy use `aster_forge_mail`.
- The `aster_forge_mail_outbox` entity, enqueue, claim/retry/sent/failed state machine, and active count are owned by `aster_forge_mail::MailOutboxStore`.
- The shutdown drain component uses `aster_forge_mail::MAIL_OUTBOX_COMPONENT` / `MailOutboxConsumer`, built through `state.mail_outbox().component(...)` with `MAIL_OUTBOX_AFTER`.
- SMTP sender, message/recipient models, rendered mail, and config normalizer use `aster_forge_mail`; Drive keeps only the dynamic runtime settings provider, product template payload/rendering, test-mail copy, and send audit hook.
- Historical baselines are not edited; `m20260712_000004_align_forge_mail_outbox_contract` aligned `template_code` with the Forge schema contract, and `m20261226_000004_import_mail_outbox` imports legacy outbox rows into `aster_forge_mail_outbox`.

Runtime config shares the same Forge boundary:

- `ConfigValueType`, `ConfigSource`, `ConfigVisibility`, and `ConfigValue` use `aster_forge_config`.
- The `aster_forge_system_config` entity, generic CRUD, and default seed are owned by `aster_forge_config::system::SystemConfigStore`.
- The in-process `RuntimeConfig` snapshot uses `aster_forge_config::system::SyncRuntimeConfig`.
- Cross-instance reload notifications use `aster_forge_config::system::ConfigSyncRuntime`. Static `[config_sync]` describes only the notification backend and endpoint; the reload channel is derived from the product namespace `com.astercosm.drive` and the Redis database number in the endpoint (`com:astercosm:drive:config_reload:db<N>`), and the Storage SSE topic is derived from the same namespace (`com.astercosm.drive.storage_events`, channel `com:astercosm:drive:storage_events:db<N>`). The `topic` key is removed. `redis-pubsub` only carries reload hints; database values remain authoritative.
- Both primary and follower run the subscription worker inside Forge's `background_tasks` component and reuse `AsterRuntime`'s root shutdown token. After another runtime's notification they reload the full snapshot from the writer DB, avoiding a stale reader.
- The admin API publishes an `Api` notification after transaction commit and after updating the local snapshot / derived caches; `aster_drive config set/delete/import` publishes a `Cli` notification after the database commit. Notifications carry changed keys for observability and derived-cache invalidation, but receivers still load the authoritative full snapshot.
- The default backend is `disabled`; single-instance deployments need no Redis. Multi-instance sync uses `backend = "redis"` and a shared Redis endpoint; a group must share one Redis database number, and deployments sharing a Redis isolate by database number.
- `ConfigDefinition` registers normalizers and dependency validators directly; API / CLI writes go through `CONFIG_REGISTRY`, with no key-dispatch table or config-validation facade.
- Drive keeps concrete keys, defaults, domain normalizers, media-processing environment bootstrap, preview-registry repair, permissions, audit, and API response shapes.
- Published historical migrations are not edited; new Drive migrations align shared schema contracts with Forge table/index builders.

Shared utilities and crypto also use Forge directly, with no Drive re-export or rename-forwarding layer:

- UUID/token helpers, checked numeric conversion, loopback checks, temporary-file cleanup, RAII guards, and runtime/upload/task path builders use `aster_forge_utils`.
- Password Argon2 hash/verify, SHA-256, and hex encoding use `aster_forge_crypto`; Drive only maps `CryptoError` to internal errors.
- Static path defaults stay in `src/config/paths.rs`; relative paths and SQLite URL parsing use Forge, with Drive adapters mapping errors to config errors.
- HTTP dates, strong `If-Match` comparison, and weak `If-None-Match` comparison use `aster_forge_utils::http_validators`; WebDAV / file routes map protocol status codes.
- Resource-owner checks are Drive permission semantics in crate-private `src/ownership.rs`; `AsterDrive/<version>` outbound user-agent is product static config in `src/config/mod.rs`.
- The old `src/utils/` directory is deleted. New shared helpers should go into the right Forge crate, product domain module, or protocol layer rather than restoring a generic utils directory.
- Do not silently convert shared validation helpers to reader access unless every caller is confirmed to be read-only. Prefer choosing `reader_db()` or `writer_db()` explicitly at the service entry so the semantic choice is visible in code.

### Primary-specific startup

`src/runtime/startup/primary.rs` additionally prepares:

- `RuntimeConfig`
- runtime mail sender
- storage-change broadcast channel
- `RemoteProtocolRuntime`, including the reverse-tunnel registry, injected into `DriverRegistry`

After that, `src/api/primary.rs` registers the main routes and `src/runtime/tasks.rs` starts primary periodic tasks.

### Follower-specific startup

`src/runtime/startup/follower.rs` keeps only the shared state needed by the follower.

Then `src/api/follower.rs` registers only:

- `/api/v1/internal/storage/*`
- `/health*`

`spawn_follower_background_tasks(state)` starts only follower-safe shared metrics background work and the reverse-tunnel follower worker. It does not start primary business cleanup tasks or scheduled maintenance in the lease group. Followers still mount `BACKGROUND_TASKS_COMPONENT` and `account_flows`, but no `task_consumers`, `task_scheduler`, or `mail_outbox`.

## Background Tasks

The runtime graph in `src/runtime/assembly.rs` mounts the product's background components:

- `background_tasks` (`BACKGROUND_TASKS_COMPONENT`): process maintenance that runs on every role, including followers — metrics sampling, runtime configuration reload and storage-change subscriptions. It does not run scheduled maintenance tasks.
- `task_consumers`: per-instance consumers for the product task queue (`aster_forge_tasks`) on task-consuming roles (`all` and `worker`).
- `task_scheduler` (`TASK_SCHEDULER_COMPONENT`): the leased scheduled group on task-consuming roles. Only the runtime-lease holder runs its tasks, and each run's status is stored in Forge's `aster_forge_scheduled_tasks` catalog (`statuses` and `events`).
- `mail_outbox` (`aster_forge_mail::MAIL_OUTBOX_COMPONENT`): Forge's `MailOutboxConsumer` on task-consuming roles. It sends due transactional mail, stops claiming at shutdown, and drains due mail after the background-task groups stopped and before the audit and database components shut down.
- `account_flows`: the account flows' deferred mail worker on every role, including follower nodes.

The leased scheduled group registers Drive's own maintenance tasks and each Forge domain's upkeep:

- Drive maintenance: `task-cleanup`, `upload-cleanup`, `completed-upload-cleanup`, `blob-reconcile`, `system-health-check`, `trash-cleanup`, `team-archive-cleanup`, `lock-cleanup`, `workspace-activity-cleanup`, `wopi-session-cleanup`, `admin-content-access-cleanup`
- Forge domain upkeep: `com.astercosm.forge.audit.upkeep` (audit log retention), `com.astercosm.forge.mail.upkeep` (finished mail outbox rows past retention), `com.astercosm.forge.auth.upkeep` (ended sessions and pending sign-ins, expired links and codes, free allowance slots, unactivated registrations, account purge reconciliation), `com.astercosm.forge.auth.external.upkeep` (expired external sign-in flows), `com.astercosm.forge.tasks.upkeep` (finished tasks, scheduled task events and quarantine reconciliation)

Scheduled tasks read their interval and retention settings from the live runtime configuration on every run. The shared interval is `maintenance_cleanup_interval_secs` (60 seconds to one day, default one hour); retention settings are `audit_log_retention_days` (default 90), `mail_outbox_retention_days` (default 30) and `task_retention_days` (default 1), where 0 keeps rows forever. A run records `Worked`, `Idle` or `Failed` in the scheduled task status; a failed run keeps its stable error code, and an idle healthy run writes no event.

User-visible tasks run on the product's Forge task queue through the task consumers. The queue registers five product lanes and also mounts Forge's `maintenance` lane for account purge:

- `Archive`: `archive_compress`, `archive_extract`, `archive_preview_generate`
- `Thumbnail`: `thumbnail_generate`, `image_preview_generate`, `media_metadata_extract`
- `OfflineDownload`: `offline_download`
- `StorageMigration`: `storage_policy_migration`, `storage_policy_forced_purge`
- `Fallback`: `storage_policy_temp_cleanup`, `trash_purge_all`, `folder_tree_mutation`, `blob_maintenance`

The first four business lanes have their own runtime concurrency settings. Fallback uses the generic `background_task_max_concurrency`. Each task kind implements Forge `TaskKind` + `TaskHandler` in its owning service module (lane, payload/result types, steps, retry budget, and entry point); `src/services/task/kinds.rs` centrally decodes wire kinds and maps handlers to kinds, `src/services/task/queue.rs` assembles lane consumers, and `src/services/task/owner.rs` maintains the product ownership side table `background_task_owners`. New task kinds must not duplicate `kind` matches across the dispatcher, presentation, and creation paths.

Each lane has an independent Forge `TaskWakeup` subscription established before startup claiming. Enqueue/retry broadcasts reach all local consumers and remain unread while a claim is in flight. A shared competing `Notify::notify_one()` must not be used: it may wake a lane that cannot claim the new task. Startup claiming and bounded polling remain authoritative, including for writes from other processes.

For local diagnostics, use `RUST_LOG=info,aster_drive::services::task=trace,aster_forge_tasks=trace,aster_forge_db::transaction=trace`. Enqueue logs distinguish row insertion from committed enqueue/retry. Consumer/wakeup IDs, lane, claim sequence, task ID and lease generation correlate the lifecycle. Drive logs quota-lock calls, quota capacity, candidate selection and CAS outcomes (`shared_quota_full`, `no_candidates`, `cas_miss`); Forge adds transaction phases and real callers. Database-call duration does not claim to isolate server-side lock time. Idle polling remains at TRACE; payloads, filenames and raw errors are omitted.

After claiming a task, the dispatcher creates Forge's `TaskContext` for business execution. The context carries both the processing-token lease and the graceful-shutdown token; `AsterRuntime` owns the shutdown token and injects it through runtime components into the HTTP server, SSE, and background tasks, so SIGINT / SIGTERM starts all of them winding down together. Task code, download polling, and blocking archive compression / extraction workers should use `TaskContext`'s `ensure_active()`, `sleep_or_stop()`, or `stop_requested()` for activity checks. Progress writes, runtime state (`aster_forge_tasks.state_json`) writes, and final state writes all go through `TaskContext`. During service shutdown, the context makes execution exit cooperatively; the dispatcher then releases a still-matching processing token back to `Retry` without spending retry budget.

## CLI and Offline Operations

See [CLI architecture](./cli.md) for entry points, shared capabilities, command ownership, and validation targets.

The default features in `Cargo.toml` include `operations-cli`, so the default `aster_drive` binary can either start the service or run offline operational subcommands. `src/cli/app.rs` defines the static command tree and `src/cli/dispatch.rs` routes commands before HTTP startup:

| Subcommand | Code entry | Current responsibility |
| --- | --- | --- |
| `serve all/api/worker` or no subcommand | `src/cli/app.rs` → `src/cli/dispatch.rs` → `src/main.rs` | Available without `operations-cli`; select process responsibilities and start the configured primary / follower service |
| `doctor` | `src/cli/commands/doctor/` | Database, migration, runtime config, storage policy, and deep consistency audits |
| `config` | `src/cli/commands/config/` | Offline read, set, import, export, and validation for `aster_forge_system_config` |
| `database-migrate` | `src/cli/commands/database_migration/` | Cross-database backend migration with dry-run, verify-only, and resume support |
| `node enroll` | `src/cli/commands/node/` | Follower writes local master binding using an enrollment token issued by the primary |

These CLI commands usually connect directly to the database and do not go through HTTP route handlers. When changing them, start in `src/cli/**` and the corresponding service, not in `src/api/routes/**`.

## Configuration Layers

### Static config

Static config comes from:

- `data/config.toml`
- `ASTER__...` environment variables

It mainly controls:

- listen address, port, and worker count
- node startup mode
- database connection
- WebDAV prefix
- cache and logging
- follower remote storage target local root: `server.follower.remote_storage_target_local_root`, default `remote-storage-targets`

The first startup creates `data/config.toml` automatically. Relative paths in the config file are resolved relative to `data/` by default. For compatibility, old values already written as `data/...` avoid being expanded into `data/data/...`. The old root-level `config.toml` is no longer the default read location.

### Runtime config

Runtime config is stored in the database `aster_forge_system_config` table and hot-updated through admin APIs.

The single source of truth is `src/config/definitions.rs`. Common keys include:

- `webdav_enabled`
- `webdav_block_system_files_enabled`
- `webdav_block_system_file_patterns`
- `default_storage_quota`
- `trash_retention_days`
- `team_archive_retention_days`
- `max_versions_per_file`
- `auth_*_ttl_secs`
- `auth_email_code_login_*`
- `public_site_url`
- `cors_*`
- `mail_outbox_dispatch_interval_secs`
- `mail_outbox_retention_days`
- `background_task_dispatch_interval_secs`
- `background_task_dispatch_idle_max_interval_secs`
- `background_task_max_concurrency`
- `background_task_archive_max_concurrency`
- `background_task_thumbnail_max_concurrency`
- `background_task_storage_migration_max_concurrency`
- `share_stream_session_ttl_secs`
- `maintenance_cleanup_interval_secs`
- `blob_reconcile_interval_secs`
- `remote_node_health_test_interval_secs`
- `audit_log_retention_days`
- `task_retention_days`
- `task_retention_hours`
- `archive_extract_*`
- `archive_build_*`
- `archive_preview_*`
- `archive_extract_max_staging_bytes`
- `thumbnail_max_source_bytes`
- `thumbnail_max_dimension`
- `image_preview_max_dimension`
- `media_metadata_enabled`
- `media_metadata_max_source_bytes`
- `media_processing_registry_json`
- `wopi_*`

`aster_forge_system_config.category` only uses category constants registered in `src/config/definitions.rs`. Current categories include:

- `site` / `site.preview`: public site entry, branding, and preview apps
- `user.registration_and_login` / `user.avatar`: registration, login, and avatars
- `auth`: auth cookies and token TTLs
- `mail.config` / `mail.template`: mail sending and templates
- `network`: CORS and network-access rules
- `runtime.mail` / `runtime.background_task` / `runtime.maintenance` / `runtime.limits` / `runtime.share_stream`: runtime dispatch, maintenance, and limits
- `storage`: versioning, trash, team archive retention, and default quota
- `file_processing.archive_extract` / `file_processing.archive_preview` / `file_processing.archive_build` / `file_processing.media`: archive and media processing
- `webdav` / `audit`: WebDAV and audit logging

Adding a category requires updating the allowed list and frontend zh/en i18n. Unit tests around `ALL_CONFIGS` reject unregistered categories and verify that frontend titles and descriptions exist for second-level categories.

`public_site_url` is historically singular but stores a list. Its config type is `string_array`, the admin API exposes it as a string array, and the database stores a normalized JSON string array. When generating absolute URLs, request-aware paths first try to exactly match the current request scheme/Host against the configured list; without request context or without a match, the first item is used as fallback. This config also participates in same-site CSRF origin checks for cookie-authenticated writes, but it does not grant CORS access.

## Where Changes Should Go

| Change | Preferred layer |
| --- | --- |
| New primary REST endpoint | `src/api/routes/**` |
| New follower internal protocol capability | `src/api/routes/internal_storage.rs`, `src/storage/remote_protocol/` |
| Permissions, quota, locks, versions, share scope, team semantics | `src/services/**` |
| New query, pagination, or filter condition | `src/db/repository/**` |
| Storage connector descriptors, connection tests, driver actions, upload strategies, and object read/write rules | `src/storage/**` |
| WebDAV protocol behavior | `src/webdav/**` |
| Table fields, indexes, defaults | `crates/aster_drive_migration/` + `crates/aster_drive_model/src/entities/**` |
| Frontend page, state management, SDK call | `frontend-panel/src/**` |

Complex business logic in the route layer is usually a code smell.

## Further Reading

- [`module-designs.md`](./module-designs.md)
- [`api/index.md`](../api/index.md)
- [`testing/index.md`](../testing/index.md)
