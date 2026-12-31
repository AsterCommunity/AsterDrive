---
description: "AsterDrive `config.toml` `[auth]` static authentication fields: the six signing and encryption secrets, the Argon2 concurrency limit, and the list of runtime auth settings maintained in the admin console."
title: "Login and Sessions"
---

:::tip[This page now holds only static fields and the settings list]
- This page: `[auth]` in `config.toml` — **static authentication startup settings** (signing secrets, the Argon2 concurrency limit), plus the list of runtime auth settings
- The first admin and the login-page state machine — [First Start and the First Admin](/en/start/first-admin/)
- Registration switch, MFA policy, Passkey switch, external auth onboarding — [Registration, Login and SSO](/en/admin/auth-sso/)
- Users binding MFA / Passkeys / external identities themselves — [Account and Security](/en/using/account-security/)
:::

## `[auth]` in `config.toml`

```toml
[auth]
# jwt_secret, share_cookie_secret, direct_link_secret, mfa_secret_key,
# storage_credential_secret_key and webdav_auth_cache_secret are generated on first start
password_hash_max_concurrency = 2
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

### `mfa_secret_key`

This is the server-side encryption key for MFA/TOTP secrets and external-auth provider client secrets (each purpose derives its own context). When the configuration is generated for the first time, the service automatically writes a random value.

:::caution[Preserve it during backup and migration]
If users have already enabled MFA, do not casually replace it while migrating, restoring, or rebuilding `config.toml`.

Once changed, existing authenticator secrets can no longer be decrypted, and users with MFA enabled cannot complete two-step verification with their old authenticator. An administrator can only reset that user's MFA from `Admin -> Users -> User Details -> Security Actions`, then ask the user to bind an authenticator again and save new recovery codes. Stored external-auth provider client secrets also fail to open: sign-in and connection tests return a configuration error naming this key until the key is restored or an administrator saves the secret again.

This key follows Forge's master-key rule: **32 to 1024 printable ASCII characters, no surrounding whitespace, at least 8 distinct characters**. A key outside the rule refuses startup naming the problem and is never trimmed automatically. The 64-character hex key generated on first start satisfies it.
:::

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

Like the MFA key, it follows Forge's master-key rule: **32 to 1024 printable ASCII characters, no surrounding whitespace, at least 8 distinct characters**; a key outside the rule refuses startup. Earlier releases trimmed the key before encrypting: if your configured key had surrounding whitespace, remove the whitespace to keep existing credentials readable; surrounding whitespace itself refuses startup.
:::

### `webdav_auth_cache_secret`

This is the dedicated HMAC secret for WebDAV authentication cache keys. It prevents a leaked Redis key list from exposing a directly testable SHA-256 target for valid passwords. Every Primary sharing the same Redis cache must use the same value.

Changing it makes all existing WebDAV authentication cache entries miss and repopulate after successful authentication; old keys remain only for their existing 60-second TTL. It is independent from the JWT, share-cookie, direct-link, MFA, and storage-credential secrets.

### `password_hash_max_concurrency`

This is the maximum number of Argon2 password hashing or verification tasks that each AsterDrive process runs at the same time. The default is `2`. Argon2 runs on the blocking thread pool instead of an Actix async worker; authentication work above the limit waits asynchronously.

The current default password policy uses about `64 MiB` of working memory per task, so the default limit permits about `128 MiB` of concurrent Argon2 working memory per process. In a multi-Primary deployment, each process enforces its own limit. Small-memory instances can reduce it to `1`; before increasing it, account for instance memory, concurrent logins, and WebDAV/MFA authentication traffic. The value must be greater than `0`, and changing it requires a restart.

The service continues to verify password hashes created with the previous lower work factor. After a successful user login, WebDAV credential check, or share-password verification, it progressively upgrades the stored hash without changing the plaintext password.

### Cookie `Secure` Attribute

Login, session, password-reset, and external sign-in cookies derive `Secure` and the `__Host-` prefix from the request origin (or the public site origin matching the request host) through Forge; public-share password verification cookies follow the same rule. There is no separate cookie security switch: HTTPS requests use Secure cookies and plain-HTTP requests omit `Secure`.

With a reverse proxy, pass the public protocol correctly and set `Public Site URL` to the real external origin; for a plain-HTTP intranet deployment, keep the request scheme `http` (or configure `Public Site URL` as `http://...`). The old `auth.bootstrap_insecure_cookies` setting and the `auth_cookie_secure` runtime setting are removed: the old config-file key is cleaned on startup, and setting its environment variable refuses startup. See [First Start and the First Admin](/en/start/first-admin/) for the full flow.

## Common Examples

### Local or Intranet HTTP Trial Run

The default configuration already supports the first login over HTTP; no extra override is required. Cookie `Secure` attributes follow the request origin and public site address.

### Production HTTPS Deployment

The first start generates these six keys randomly and writes them back to `config.toml` (0600); every Primary sharing the database needs the same values. Every field may be omitted and generated by the service; to set them yourself or override them with `ASTER__AUTH__*` environment variables, run `openssl rand -hex 32` once per key:

```bash
for key in jwt_secret share_cookie_secret direct_link_secret mfa_secret_key storage_credential_secret_key webdav_auth_cache_secret; do
  printf '%s = "%s"\n' "$key" "$(openssl rand -hex 32)"
done
```

Sample values that appeared in `config.example.toml` or earlier guides are refused at startup; the error names the setting and its environment variable and never echoes the value. The variable name comes from the key, for example `jwt_secret` is `ASTER__AUTH__JWT_SECRET`.

## The Settings You Actually Change Day to Day Are in the Admin Console

The following settings are not in `config.toml`; they are all maintained in the admin console:

- `auth_access_token_ttl_secs` - Access token TTL
- `auth_refresh_token_ttl_secs` - Refresh token TTL
- `auth_register_activation_ttl_secs` - Registration activation link TTL
- `auth_contact_change_ttl_secs` - Email address change link TTL
- `auth_password_reset_ttl_secs` - Password reset link TTL
- `auth_user_invitation_ttl_secs` - admin-created user invitation link lifetime (default 72 hours)
- `auth_contact_verification_resend_cooldown_secs` - Verification email resend cooldown
- `auth_password_reset_request_cooldown_secs` - Password reset request cooldown
- `auth_email_code_login_enabled` - Whether email-code MFA is enabled
- `auth_email_code_login_allow_totp_fallback` - lets accounts with TOTP enabled use email codes as an additional second factor; when off, TOTP accounts are offered only TOTP and recovery codes, and sending or verifying an email code is refused
- `auth_email_code_login_ttl_secs` - Email login code TTL
- `auth_email_code_login_resend_cooldown_secs` - Email login code resend cooldown
- `auth_password_login_enabled` - Whether local username/password sign-in is allowed as a first factor
- `auth_passkey_login_enabled` - Whether users may sign in with registered Passkeys
- `auth_allow_user_registration` - Public registration switch
- `auth_register_activation_enabled` - Whether newly registered users must complete email activation first
- `auth_external_first_password_required` - Whether an account created by an external sign-in provider must set a local password at its first sign-in; default `false`, so external accounts may stay passwordless and users can set a first local password later under `Settings -> Security`
- `auth_local_email_allowlist` - Email addresses or exact domains allowed for local registration and local email changes
- `auth_local_email_blocklist` - Email addresses or exact domains blocked for local registration and local email changes
- External authentication email verification, login email code, and related mail templates - maintained in the `Mail Delivery` group

See [runtime system settings](/en/reference/config/runtime/) for field details, and [Registration, Login and SSO](/en/admin/auth-sso/) for the scenarios these switches are used in.
