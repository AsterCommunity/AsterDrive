---
description: AsterDrive configuration overview, explaining config.toml, admin system settings, storage policies, policy groups, follower nodes, WebDAV, rate limiting, cache, configuration synchronization, and logging.
title: "Configuration Overview"
---

:::tip[This page first helps you decide "where to change it"]
AsterDrive separates configuration cleanly. Once you separate these layers, it becomes much easier to tell which issues are deployment issues, which are admin rules, and which should be written into `config.toml`.
First identify which layer you need to change, then open the corresponding page. You do not need to read this page from top to bottom.
:::

## What Layers Are There?

- **`config.toml`** - Decides how the service starts: listen address, node mode, database, logging, WebDAV prefix, network trust, and rate limiting
- **`Admin -> System Settings`** - Site-wide rules: public site URL, branding, registration/login, mail, CORS, task scheduling, share streaming playback, media processing, archive preview, trash, version history, WOPI, WebDAV switch, and audit logs
- **`Admin -> External Authentication`** - External identity providers: OIDC / Generic OAuth2 / SSO login entries, redirect URIs, account binding, and auto-create policies
- **`Admin -> Storage Policies`** - Where files are actually stored, and which upload method is used
- **`Admin -> Policy Groups`** - Which storage route different users, teams, or file sizes use
- **`Admin -> Follower Nodes`** - How the primary connects to followers and which follower-side targets remote policies can select explicitly
- **Reverse proxy / object storage configuration** - HTTPS, large uploads, WebDAV passthrough, and direct S3 / Azure Blob / COS uploads

The earlier layers are managed by AsterDrive itself. The last layer belongs to the reverse proxy, object storage, and external network environment.

```mermaid
flowchart TD
  Start["Start service"]
  Start --> Static["config.toml / ASTER__ environment variables<br/>Listen address, database, logging, WebDAV prefix, node mode"]
  Start --> Runtime["System settings in the database<br/>Site, registration, mail, share streaming playback, archive preview, trash, WOPI, audit"]
  Start --> Auth["External authentication providers<br/>OIDC / Generic OAuth2 / SSO login entries, external identity binding rules"]
  Start --> Storage["Storage policies + policy groups<br/>File placement, upload method, user/team routing"]
  Start --> Environment["External environment<br/>HTTPS, reverse proxy, object-storage CORS, WebDAV method passthrough"]
```

:::tip[Rule of thumb]
Anything the service must know before startup usually belongs in `config.toml`. Site-wide rules adjusted after the service is already available usually belong in admin system settings. File placement belongs in storage policies and policy groups. Public ingress, certificates, and upload body limits belong in the reverse proxy.
:::

## I Want to Do This. Where Should I Change It?

| What you want to do | Where to change it |
| --- | --- |
| Change listen address, port, worker count, temporary directories, or primary / follower mode | [Server](/en/reference/config/server/) |
| Change database address, connection pool, or startup retries | [Database](/en/reference/config/database/) |
| Pin the login signing secret, MFA / storage credential encryption keys, or cookie behavior | [Login and Sessions](/en/reference/config/auth/) |
| Public site URL, branding, registration, tokens, scheduling, share streaming playback, archive preview, trash, versions, quotas, WOPI, WebDAV, audit | [Runtime System Settings](/en/reference/config/runtime/) |
| Connect OIDC / Generic OAuth2 / SSO external login and manage external identity providers | [External Authentication](/en/reference/config/external-auth/) / [Login and Sessions](/en/reference/config/auth/) |
| Configure SMTP, send test mail, or edit mail templates | [Mail](/en/admin/mail/) |
| Configure link import, the built-in downloader, or aria2 offline download | [Offline Download](/en/admin/offline-download/) |
| Decide where files are stored and how uploads/downloads work | [Storage Policies](/en/admin/storage-policies/) |
| Follow a tutorial for S3 / MinIO / R2 / Azure Blob / Tencent COS / OneDrive / SFTP backends | [Storage Policy Backends](/en/admin/storage-backends/) |
| Decide which storage route different users/teams use | [Storage Policies](/en/admin/storage-policies/) |
| Connect a follower, create a remote storage target, and bind it explicitly from a policy | [Follower Nodes](/en/admin/follower-nodes/) |
| Change the WebDAV path or hard WebDAV upload limit | [WebDAV](/en/reference/config/webdav/) |
| Add rate limiting to the public entry point | [Rate Limiting](/en/reference/config/rate-limit/) |
| Change cache or log output behavior | [Cache](/en/reference/config/cache/) / [Logging](/en/reference/config/logging/) |
| Synchronize system-setting and config CLI changes across instances | [Configuration Synchronization](/en/reference/config/config-sync/) |

## Where Is `config.toml`, and How Should I Write It?

On first startup, if the current working directory does not contain `data/config.toml`, AsterDrive automatically generates a default configuration file, including random `jwt_secret`, `share_cookie_secret`, `direct_link_secret`, `mfa_secret_key`, `storage_credential_secret_key`, and `webdav_auth_cache_secret` values.

:::tip[Write only the items you want to override]
You do not need to copy the full default configuration. Put only the items you want to change in `config.toml`; the rest keep their defaults.
:::

Configuration precedence:

```text
ASTER__ environment variables  >  config.toml  >  built-in defaults
```

Environment variables use double underscores `__` to represent nesting:

```bash
ASTER__SERVER__PORT=8080
ASTER__DATABASE__URL="postgres://user:pass@localhost/asterdrive"
ASTER__WEBDAV__PREFIX=/dav
```

AsterDrive reads only `config.toml` and `ASTER__*` environment variables; it does not load `.env` files. Move entries that were in `.env` into `config.toml` or into the service's real environment (systemd `Environment=`, Docker `environment:`). Environment variables that set removed keys (such as the old top-level `[logging]` keys or `[config_sync].topic`) refuse the startup instead of being ignored.

## Config Files and Build Capabilities

The same `config.toml` may be shared by builds with different feature sets or contain sections written ahead of an upgrade. For optional observability capabilities not compiled into the running build, the runtime treats the declaration as omitted: for example, Prometheus / OTLP exporters absent from the binary are skipped, their exporter-specific settings do not participate in runtime validation, and they do not cause startup to be refused; deployment docs state the feature surface and limits of the build (see [Monitoring](/en/ops/monitoring/) and [Upgrade Notes](/en/ops/upgrade/)). This is not blanket acceptance: malformed or contradictory configuration, and missing required runtime capabilities (uncompiled logging outputs, database drivers, or TLS backends), still fail fast with an explicit error and refuse startup.

## Common Environment Variable Categories

| Type | Example | When to use |
| --- | --- | --- |
| Startup configuration overrides | `ASTER__DEPLOYMENT__PROFILE`, `ASTER__SERVER__HOST`, `ASTER__DATABASE__URL`, `ASTER__SERVER__START_MODE` | Configuration that must be decided before the service starts; higher priority than `config.toml` |
| Follower node auto-enrollment | `ASTER_BOOTSTRAP_REMOTE_MASTER_URL`, `ASTER_BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN` | Automatically enroll a Docker follower on first startup; remove after success |
| Media processing defaults | `ASTER_BOOTSTRAP_ENABLE_VIPS_CLI`, `ASTER_BOOTSTRAP_ENABLE_FFMPEG_CLI`, `ASTER_BOOTSTRAP_ENABLE_FFPROBE_CLI` | Used only when media-processing system settings do not yet exist, to decide initial default processors |
| Operations CLI arguments | `ASTER_CLI_DATABASE_URL`, `ASTER_CLI_OUTPUT_FORMAT` | Use in scripts to avoid writing long arguments every time. See [operations CLI](/en/ops/cli/) |

:::tip[Should an ENV stay long term?]
Variables such as `ASTER__SERVER__START_MODE` and `ASTER__DATABASE__URL` are long-running configuration and can stay.

One-time bootstrap inputs such as enrollment tokens can be removed after success, so later troubleshooting does not mistakenly assume they still take effect.
:::

## Sections in `config.toml`

| Section | Purpose |
| --- | --- |
| [deployment](/en/reference/config/deployment/) | Single-instance or multi-primary cluster declaration and shared-dependency checks |
| [server](/en/reference/config/server/) | Listen address, port, worker count, temporary directories, node mode, follower local target root |
| [database](/en/reference/config/database/) | Database connection, connection pool, startup retries |
| [auth](/en/reference/config/auth/) | Login signing secret, MFA / storage credential encryption keys, cookie security rules |
| [cache](/en/reference/config/cache/) | Memory cache / Redis |
| [config_sync](/en/reference/config/config-sync/) | Multi-instance runtime configuration reload notifications, disabled by default |
| [logging](/en/reference/config/logging/) | Log level, format, output file, rotation |
| [webdav](/en/reference/config/webdav/) | WebDAV path prefix and hard upload size limit |
| `[network_trust]` | Trusted reverse proxy addresses, affecting real client IP detection |
| [rate_limit](/en/reference/config/rate-limit/) | Rate limiting rules for login, public shares, general access, and high-cost writes |
| `[frontend]` | `Content-Security-Policy` override for a custom frontend's `index.html`; empty keeps the built-in baseline |

## Current Admin System Settings Groups

`Admin -> System Settings` currently displays these groups:

- Site Configuration
- User Management
- Authentication and Cookies
- Mail Delivery
- Network Access
- Runtime
- Storage and Retention
- File Processing
- WebDAV
- Audit Logs
- Custom Configuration
- Other

:::tip[Easy-to-miss items before going online]
- Before exposing the site publicly, set `Public Site URL`; add multiple public domains one by one and put the default origin first
- Before enabling registration, password recovery, or email address changes, verify that mail can be sent
- Before enabling external authentication, set `Public Site URL` correctly, then copy the redirect URI from `Admin -> External Authentication`; see [External Authentication](/en/reference/config/external-auth/) for details
- Cookie `Secure` and `__Host-` attributes follow the request origin and `Public Site URL` automatically; before production HTTPS launch, confirm the reverse proxy passes the public protocol and `Public Site URL` is set to the real external origin
- When capacity is tight, shorten retention for trash, historical versions, and task artifacts
- If thumbnails do not behave as expected, check `File Processing -> Media Processing`
- If you need archive manifest preview, check `File Processing -> Archive Preview`
- If you need online preview such as OnlyOffice, adjust `Site Configuration -> Preview Apps`
- After follower enrollment succeeds, create a remote storage target and select it explicitly in the remote policy
:::

See [runtime system settings](/en/reference/config/runtime/) and [mail](/en/admin/mail/) for details.

If the admin console is temporarily unavailable, or you want to inspect, validate, or batch-write system settings offline during a maintenance window, use the [operations CLI](/en/ops/cli/).

## Storage Policies and Policy Groups Are Not in `config.toml`

They are maintained in admin pages and decide:

- **Storage policy** - Where files are actually stored, single-file size limit, chunk size, and upload method
- **Policy group** - Which storage policy a user or team hits when uploading

See [storage policies](/en/admin/storage-policies/) for details.

## Know What Relative Paths Are Relative To

If you write relative paths, remember that config-file paths and storage-policy paths use different semantics:

- Location of `data/config.toml` - **relative to the current working directory**
- Relative paths in `[database]` and `[server]` - **relative to the directory containing `data/config.toml`**, meaning `./data/`
- A local storage policy `base_path` created manually in the admin panel - **relative to the current working directory**. For long-running deployments, prefer an absolute path such as `/data/uploads` in Docker

In other words, the generated `[server].temp_dir = ".tmp"` resolves to `data/.tmp` at runtime. Storage policies do not live in `config.toml`, so their relative paths are not joined against the `data/config.toml` directory. First startup does not create a local storage policy automatically.

Default locations by deployment method:

- Run locally: `data/` under the project directory
- systemd: `WorkingDirectory/data/`
- Official Docker image: `/data` inside the container

:::caution[Use absolute paths for long-running deployments]
Database paths, local storage paths, and temporary directories should preferably be absolute paths to avoid later surprises from working directory changes.
:::

## Which Filesystems `config.toml` May Live On

`data/config.toml` may live on a regular disk, a Docker volume, a NAS mount, or a USB disk, but the configuration files the service creates or rewrites (the generated config, its temporary file, lock file, and backup files) must end up owner-only `0600`. The file holds the login signing key and encryption keys.

- **FAT / vfat**: the default mount reports `0755` and ignores `chmod`; mount it with `fmask=0077,umask=0077`.
- **exFAT**: also ignores Unix permissions; use a filesystem that keeps Unix permissions, or keep the config with its keys on local disk and put only data directories on the share.
- **SMB / CIFS**: use `file_mode=0600,dir_mode=0700` and make sure the service user can write to the mount; if the mount still reports another mode, startup is refused.
- **NFS / FUSE**: when a missing `config.toml` is created, the service publishes it with a no-replace rename and falls back to a hard link where the filesystem refuses that rename. A mount that supports neither fails startup with `CreateUnsupported`.

The two startup errors mean:

| Error | Meaning | Fix |
| --- | --- | --- |
| `ConfigFileError::NotPrivate` | A file the service created or rewrote did not end up `0600` (the mount ignores `chmod`); startup is refused instead of writing secrets readable by others | Remount with the options above, or move the config to a filesystem that keeps Unix permissions |
| `ConfigFileError::CreateUnsupported` | `config.toml` is missing and the mount supports neither a no-replace rename nor a hard link | Create the config file on the mount beforehand, or use another filesystem |

When an existing config file is only read and its permissions are too open, the service tries to tighten them; a failure there is a startup warning, not a refused startup. As soon as a start needs to rewrite the file (generating secrets or migrating old config keys), the permission check above refuses startup instead.
