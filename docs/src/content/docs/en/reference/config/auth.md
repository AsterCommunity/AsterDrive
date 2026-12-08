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

### `legacy_mfa_secret_key` and `legacy_storage_credential_secret_key`

Only needed once, when upgrading a deployment whose old `mfa_secret_key` or `storage_credential_secret_key` does not meet the `master_key` rules above (too short, surrounding whitespace, too few distinct characters). The legacy setting holds the old value only so startup can decrypt what it sealed and reseal it under the new key; it is never used as an active key and never generated. See [Upgrading to validated master keys](#upgrading-to-validated-master-keys).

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

A configured value must meet the same rules as `master_key`. Earlier releases trimmed this key before using it, so if the only problem is leading or trailing whitespace, remove it: the stored credentials stay readable. Any other problem is handled like `master_key`, with `legacy_storage_credential_secret_key`.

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

Earlier releases named the master key `mfa_secret_key` and accepted any value for both envelope keys. Upgrade every instance together (no rolling deployment), and back up `config.toml` first.

1. **The key name.** In `config.toml`, startup renames `mfa_secret_key` to `master_key` itself, keeping its value, and writes a backup of the previous file next to it. With environment variables, rename `ASTER__AUTH__MFA_SECRET_KEY` to `ASTER__AUTH__MASTER_KEY` yourself: startup refuses the old name and names the new one. A configuration that sets both names, or sets either envelope key to an empty or non-compliant value (in `config.toml` or the environment, whichever is in effect), refuses to start before anything is generated, so no new key is ever generated next to the one your secrets were sealed with. A key that is not a quoted string in `config.toml` is refused too: quote it. Earlier releases read a key set through the environment as a number or a boolean when it looked like one (for example all digits or `TRUE`), and sealed with that reading; startup opens what they sealed either way and reseals it under the key as configured, so such a key needs no change.
2. **If startup refuses a key** (shorter than 32 bytes, surrounding whitespace, fewer than 8 distinct characters, or non-printable characters): move the old value to its legacy setting (`legacy_mfa_secret_key` / `ASTER__AUTH__LEGACY_MFA_SECRET_KEY` for `master_key`, `legacy_storage_credential_secret_key` / `ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY` for `storage_credential_secret_key`) and set the key to a new compliant value. Generate it once (for example `openssl rand -hex 32`) and configure the same value on every instance; leaving the key out so the service generates one is only safe for a single instance, because each instance would otherwise generate its own. A storage key whose only problem is surrounding whitespace needs no legacy setting: remove the whitespace. Earlier releases trimmed the storage key before sealing, so `legacy_storage_credential_secret_key` is trimmed the same way; the MFA legacy value is used exactly as configured.
3. **Start once.** Startup reseals every stored secret under the new keys: MFA secrets, storage policy and remote storage target credentials, and the credential snapshots of storage cleanup tasks that have not succeeded (failed and canceled ones included, since they can be retried). It logs how many it resealed. Storage provider authorizations and provider uploads that were in progress before the upgrade are listed by authorization id and upload session id: start those authorizations and uploads again.
4. **Remove the legacy settings** once every instance runs the new release and startup reports that every stored secret opens with the new key. If startup listed secrets that open with neither key, keep the legacy setting until they are dealt with, then remove it. Startup names them by the id you act on:
   - MFA factors by `user_id`: an administrator resets MFA for these users, who then enroll again.
   - Storage policy credentials by `policy_id`: enter the credentials of these storage policies again.
   - Remote storage target credentials by `target_id`: enter the credentials of these remote storage targets again.
   - Storage cleanup tasks by `task_id`: such a task fails when it runs, as its credentials cannot be opened. Then remove it with the administrator task cleanup (kind `storage_policy_temp_cleanup`, status `failed`; the status is one value per call, and leaving it out also removes succeeded tasks). That cleanup removes every `storage_policy_temp_cleanup` task of that status finished before the chosen cutoff, not only the listed ones, and the temporary objects those tasks would have deleted stay at the provider.

   TOTP setups in progress whose secrets neither key opens are listed by `user_id` too, but never hold startup or the legacy setting: those users start the setup again. Storage cleanup tasks written before v0.5.0 use a snapshot format no release can run; they hold no secret to reseal, never hold startup, and are listed by `task_id` so you can remove them the same way once they have failed.

If stored secrets cannot be opened with the new key and no legacy setting is configured, startup refuses and names the affected rows. A stored value that is not a sealed secret at all (a damaged credential, or a cleanup task whose payload does not parse) is malformed: no key can open it, so startup refuses with or without a legacy setting and names those rows by the same ids, whichever kind of row it is. Repair or delete them, then start again. If the previous key is lost, set the legacy setting to any value: startup then lists the rows it cannot open and continues, and their secrets have to be entered again.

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
