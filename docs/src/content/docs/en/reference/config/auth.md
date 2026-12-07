---
description: "AsterDrive `config.toml` `[auth]` static authentication fields: the six signing and encryption secrets (including the product master key), the Argon2 concurrency limit, bootstrap_insecure_cookies, and the list of runtime auth settings maintained in the admin console."
title: "Login and Sessions"
---

:::tip[This page now holds only static fields and the settings list]
- This page: `[auth]` in `config.toml` — **static authentication startup settings** (signing secrets, the Argon2 concurrency limit, first plain-HTTP bootstrap), plus the list of runtime auth settings
- The first admin and the login-page state machine — [First Start and the First Admin](/en/start/first-admin/)
- Registration switch, MFA policy, Passkey switch, external auth onboarding — [Registration, Login and SSO](/en/admin/auth-sso/)
- Users binding MFA / Passkeys / external identities themselves — [Account and Security](/en/using/account-security/)
:::

## `[auth]` in `config.toml`

```toml
[auth]
jwt_secret = "<random secret generated on first startup>"
share_cookie_secret = "<random secret generated on first startup>"
direct_link_secret = "<random secret generated on first startup>"
master_key = "<random secret generated on first startup>"
storage_credential_secret_key = "<random secret generated on first startup>"
webdav_auth_cache_secret = "<random secret generated on first startup>"
password_hash_max_concurrency = 2
bootstrap_insecure_cookies = true
```

### `jwt_secret`

Custom values must contain at least **32 UTF-8 bytes**. Startup and read-only configuration checks validate the final value after file and environment overrides are merged. A short value reports `auth.jwt_secret`, the required length and the actual byte count without exposing or replacing the configured secret. Generate a random value with `openssl rand -hex 32` and keep it stable. This produces 64 ASCII characters; the service uses the string bytes directly without hex decoding.

When the configuration is generated for the first time, the service writes a random secret. You can think of it as the "site-wide login signing secret".

:::caution[Keep it stable in production]
Once changed:
- All current login sessions become invalid
- Everyone must log in again
:::

### `share_cookie_secret`

This is the HMAC secret for public-share password verification cookies. Changing it invalidates already verified share-password cookies, so users must enter the share password again.

### `direct_link_secret`

This is the HMAC secret for public direct links, preview links, and share streaming sessions. Changing it invalidates existing direct links and short-lived preview / streaming session tokens, so links must be regenerated.

### `master_key`

This is the product master key. It seals MFA/TOTP secrets. When the configuration is generated for the first time, the service writes a random value (64 hex characters). Earlier releases called it `mfa_secret_key`.

A configured value must be 32 to 1024 printable ASCII characters, with no leading or trailing whitespace and at least 8 distinct characters. Startup and read-only configuration checks refuse any other value and name the problem, never the key. Generate one with `openssl rand -hex 32`.

:::caution[Preserve it during backup and migration]
If users have already enabled MFA, do not casually replace it while migrating, restoring, or rebuilding `config.toml`.

Once changed, existing authenticator secrets can no longer be decrypted, and users with MFA enabled cannot complete two-step verification with their old authenticator. An administrator can only reset that user's MFA from `Admin -> Users -> User Details -> Security Actions`, then ask the user to bind an authenticator again and save new recovery codes.
:::

### `legacy_mfa_secret_key`

Only needed once, when upgrading a deployment whose old `mfa_secret_key` does not meet the `master_key` rules above (too short, surrounding whitespace, too few distinct characters). It is never generated. See [Upgrading to validated master keys](#upgrading-to-validated-master-keys).

### `storage_credential_secret_key`

This is the server-side encryption master key for storage connector credentials. The service writes a random value when configuration is first generated; a derived key encrypts static secrets, authorization-application secrets, and OAuth tokens with AES-256-GCM. API responses and audit logs do not echo plaintext credentials.

:::tip[Credentials covered by this key]
It protects connector-owned, versioned payloads in `storage_policy_connector_credentials.ciphertext`: static secrets for S3, Alibaba Cloud OSS, Azure Blob, Tencent COS, and SFTP, plus Microsoft Graph Client Secrets, access tokens, and refresh tokens for OneDrive.

The Local and Remote Node connectors declare `credential_mode = none` and create no payload in this connector-credential table. Internal-protocol credentials between nodes belong to the separate remote-node management boundary.
:::

:::caution[Preserve it during backup and migration]
As long as any storage policy has saved connector credentials, do not replace this key while migrating, restoring, or rebuilding `config.toml`.

Once changed or lost, saved static secrets and OAuth credentials can no longer be decrypted. Static-credential backends need their secrets entered again; old OneDrive refresh tokens cannot be recovered, so an administrator must re-run authorization for each affected policy from `Admin -> Storage Policies -> target OneDrive policy -> Authorize`.

Back up the entire `[auth]` section together with this key before upgrading or moving hosts.
:::

A configured value must meet the same rules as `master_key`. Earlier releases trimmed this key before using it, so if yours has leading or trailing whitespace, remove it: the stored credentials stay readable.

### `webdav_auth_cache_secret`

This is the dedicated HMAC secret for WebDAV authentication cache keys. It prevents a leaked Redis key list from exposing a directly testable SHA-256 target for valid passwords. Every Primary sharing the same Redis cache must use the same value.

Changing it makes all existing WebDAV authentication cache entries miss and repopulate after successful authentication; old keys remain only for their existing 60-second TTL. It is independent from the JWT, share-cookie, direct-link, MFA, and storage-credential secrets.

### `password_hash_max_concurrency`

This is the maximum number of Argon2 password hashing or verification tasks that each AsterDrive process runs at the same time. The default is `2`. Argon2 runs on the blocking thread pool instead of an Actix async worker; authentication work above the limit waits asynchronously.

The current default password policy uses about `64 MiB` of working memory per task, so the default limit permits about `128 MiB` of concurrent Argon2 working memory per process. In a multi-Primary deployment, each process enforces its own limit. Small-memory instances can reduce it to `1`; before increasing it, account for instance memory, concurrent logins, and WebDAV/MFA authentication traffic. The value must be greater than `0`, and changing it requires a restart.

The service continues to verify password hashes created with the previous lower work factor. After a successful user login, WebDAV credential check, or share-password verification, it progressively upgrades the stored hash without changing the plaintext password.

### `bootstrap_insecure_cookies`

- **Default `true`** - a new database first stores `auth_cookie_secure = false` so HTTP first login works; setup promotes it to `true` before automatic login when the administrator is created from an HTTPS origin
- **Explicit `false`** - require the first database initialization to store `auth_cookie_secure = true`

It **only affects the default value written when `auth_cookie_secure` is initialized for the first time**; it is not a persistent override. If the runtime setting already exists, changing this value does not rewrite it. Setup only promotes `false` to `true` for HTTPS first initialization and never downgrades an explicit secure policy because of an HTTP request. See [First Start and the First Admin](/en/start/first-admin/) for the full flow.

## Common Examples

### Local or Intranet HTTP Trial Run

The default configuration already supports the first login over HTTP; no extra override is required. Writing `bootstrap_insecure_cookies = true` explicitly is equivalent to the default, not a required setting.

### Production HTTPS Deployment

```toml
[auth]
jwt_secret = "replace-with-a-random-secret-of-at-least-32-bytes"
share_cookie_secret = "replace-with-share-cookie-secret"
direct_link_secret = "replace-with-direct-link-secret"
master_key = "replace-with-64-hex-characters-from-openssl-rand-hex-32"
storage_credential_secret_key = "replace-with-storage-credential-secret"
webdav_auth_cache_secret = "replace-with-webdav-auth-cache-secret"
bootstrap_insecure_cookies = false
```

Environment variable overrides:

```bash
ASTER__AUTH__JWT_SECRET="replace-with-your-own-secret"
ASTER__AUTH__SHARE_COOKIE_SECRET="replace-with-share-cookie-secret"
ASTER__AUTH__DIRECT_LINK_SECRET="replace-with-direct-link-secret"
ASTER__AUTH__MASTER_KEY="replace-with-64-hex-characters-from-openssl-rand-hex-32"
ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY="replace-with-storage-credential-secret"
ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET="replace-with-webdav-auth-cache-secret"
ASTER__AUTH__BOOTSTRAP_INSECURE_COOKIES=false
```

## Upgrading to validated master keys

Earlier releases named the master key `mfa_secret_key` and accepted any value for it. Upgrade every instance together (no rolling deployment), and back up `config.toml` first.

1. **Rename the key.** In `config.toml`, rename `mfa_secret_key` to `master_key` without changing its value; with environment variables, rename `ASTER__AUTH__MFA_SECRET_KEY` to `ASTER__AUTH__MASTER_KEY`. A configuration that still uses the old name refuses to start (before anything is generated or written), so no new key is ever generated next to the one your MFA secrets were sealed with.
2. **If startup refuses the value** (shorter than 32 bytes, surrounding whitespace, fewer than 8 distinct characters, or non-printable characters): move the old value to `legacy_mfa_secret_key` (`ASTER__AUTH__LEGACY_MFA_SECRET_KEY`) and set `master_key` to a new compliant key, or remove `master_key` from `config.toml` so the service generates one. On startup the service reseals every MFA secret under the new key and logs how many it resealed. Secrets that neither key opens are listed by id; those users enroll MFA again after an administrator resets it.
3. **Remove `legacy_mfa_secret_key`** once every instance runs the new release. A restart after that is a no-op.

If MFA secrets cannot be opened with `master_key` and no `legacy_mfa_secret_key` is set, startup refuses and names the affected factor ids. If the previous key is lost, set `legacy_mfa_secret_key` to any value: startup then lists those factors and continues, and their users enroll MFA again.

`storage_credential_secret_key` keeps its name. If startup refuses it because of surrounding whitespace, remove the whitespace; nothing is resealed.

## The Settings You Actually Change Day to Day Are in the Admin Console

The following settings are not in `config.toml`; they are all maintained in the admin console:

- `auth_cookie_secure` - Whether cookies are sent only over HTTPS
- `auth_access_token_ttl_secs` - Access token TTL
- `auth_refresh_token_ttl_secs` - Refresh token TTL
- `auth_register_activation_ttl_secs` - Registration activation link TTL
- `auth_contact_change_ttl_secs` - Email address change link TTL
- `auth_password_reset_ttl_secs` - Password reset link TTL
- `auth_contact_verification_resend_cooldown_secs` - Verification email resend cooldown
- `auth_password_reset_request_cooldown_secs` - Password reset request cooldown
- `auth_email_code_login_enabled` - Whether email-code MFA is enabled
- `auth_email_code_login_allow_totp_fallback` - Whether users with TOTP enabled may use email codes as a fallback
- `auth_email_code_login_ttl_secs` - Email login code TTL
- `auth_email_code_login_resend_cooldown_secs` - Email login code resend cooldown
- `auth_password_login_enabled` - Whether local username/password sign-in is allowed as a first factor
- `auth_passkey_login_enabled` - Whether users may sign in with registered Passkeys
- `auth_allow_user_registration` - Public registration switch
- `auth_register_activation_enabled` - Whether newly registered users must complete email activation first
- `auth_local_email_allowlist` - Email addresses or exact domains allowed for local registration and local email changes
- `auth_local_email_blocklist` - Email addresses or exact domains blocked for local registration and local email changes
- External authentication email verification, login email code, and related mail templates - maintained in the `Mail Delivery` group

See [runtime system settings](/en/reference/config/runtime/) for field details, and [Registration, Login and SSO](/en/admin/auth-sso/) for the scenarios these switches are used in.
