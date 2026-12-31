# Authentication

All paths below are relative to `/api/v1`.

## Endpoints

| Method | Path | Description |
| --- | --- | --- |
| `POST` | `/auth/check` | Return public setup state, whether users exist, and whether public registration is allowed |
| `POST` | `/auth/setup` | Initialize the system and create the first admin |
| `POST` | `/auth/register` | Register an ordinary user after system initialization |
| `POST` | `/auth/register/resend` | Resend registration activation email |
| `GET` | `/auth/invitations/{token}` | Validate invitation and read email / expiry |
| `POST` | `/auth/invitations/{token}/accept` | Accept invitation and create an ordinary user |
| `POST` | `/auth/register/activate` | Activate a self-registered account with its mailed link token and password |
| `POST` | `/auth/password/reset/request` | Request password reset email |
| `POST` | `/auth/password/reset/confirm` | Complete password reset with token |
| `POST` | `/auth/login` | Log in and write auth cookies |
| `POST` | `/auth/mfa/challenge/verify` | Complete MFA challenge and write auth cookies |
| `POST` | `/auth/mfa/challenge/email-code/send` | Send email code for the active MFA login flow |
| `POST` | `/auth/passkeys/login/start` | Start WebAuthn passkey login challenge |
| `POST` | `/auth/passkeys/login/finish` | Finish passkey login and write auth cookies |
| `GET` | `/auth/external-auth/providers` | List anonymous-visible external auth providers |
| `POST` | `/auth/external-auth/{kind}/{provider}/start` | Start external-auth login |
| `GET` | `/auth/external-auth/callback` | Unified external-auth callback |
| `GET` | `/auth/external-auth/{kind}/{provider}/callback` | Legacy external-auth callback (TODO: remove in 1.0.0) |
| `POST` | `/auth/external-auth/email-verification/start` | Send email verification for external-auth fallback |
| `POST` | `/auth/external-auth/email-verification/confirm` | Finish external-auth email verification and redirect |
| `GET` | `/auth/external-auth/link` | Read pending external-link details for the signed-in account |
| `POST` | `/auth/external-auth/link` | Link a pending external identity to the signed-in account |
| `POST` | `/auth/external-auth/link/decline` | Decline a pending external identity link |
| `POST` | `/auth/refresh` | Rotate access / refresh token using refresh cookie |
| `POST` | `/auth/logout` | Clear auth cookies |
| `POST` | `/auth/access-review/finish` | Finish the access review opened by a password reset and renew the session |
| `POST` | `/auth/reverify` | Confirm a recent sign-in with the password or a TOTP code and renew the current session |
| `POST` | `/auth/reverify/passkey/start` | Start a passkey recent-sign-in confirmation challenge |
| `POST` | `/auth/reverify/passkey/finish` | Finish a passkey recent-sign-in confirmation |
| `GET` | `/auth/me` | Read current user info |
| `GET` | `/auth/sessions` | List current user's active login sessions |
| `DELETE` | `/auth/sessions/others` | Revoke all sessions except the current refresh session |
| `DELETE` | `/auth/sessions/{id}` | Revoke one login session |
| `PUT` | `/auth/password` | Change current user's password |
| `GET` | `/auth/mfa` | Read current user's MFA state |
| `POST` | `/auth/mfa/totp/setup/start` | Start TOTP MFA setup |
| `POST` | `/auth/mfa/totp/setup/finish` | Verify TOTP and enable MFA |
| `DELETE` | `/auth/mfa/factors/{id}` | Delete current user's MFA factor |
| `POST` | `/auth/mfa/recovery-codes/regenerate` | Regenerate MFA recovery codes |
| `GET` | `/auth/passkeys` | List current user's registered passkeys |
| `POST` | `/auth/passkeys/register/start` | Start passkey registration challenge |
| `POST` | `/auth/passkeys/register/finish` | Finish passkey registration |
| `PATCH` | `/auth/passkeys/{id}` | Rename passkey |
| `DELETE` | `/auth/passkeys/{id}` | Delete passkey |
| `GET` | `/auth/external-auth/links` | List current user's linked external identities |
| `DELETE` | `/auth/external-auth/links/{id}` | Unlink external identity |
| `POST` | `/auth/email/change` | Request email change |
| `POST` | `/auth/email/change/resend` | Resend email-change confirmation |
| `POST` | `/auth/email/change/confirm` | Confirm a pending email change with its mailed link token |
| `PATCH` | `/auth/preferences` | Update current user's preferences |
| `PATCH` | `/auth/profile` | Update current user's profile |
| `POST` | `/auth/profile/avatar/upload` | Upload avatar image |
| `PUT` | `/auth/profile/avatar/source` | Switch avatar source |
| `GET` | `/auth/events/storage` | Subscribe to storage-change events for visible workspaces |
| `GET` | `/auth/profile/avatar/{size}` | Read current user's uploaded avatar |

## Initialization and registration

- `POST /auth/check` returns `setup_state`, `has_users`, `allow_user_registration`, `passkey_login_enabled`, and `password_login_enabled`. It exposes system-level state only and does not reveal whether a specific account exists. `setup_state` is one of:
  - `needs_admin`: the database has no users and only first-administrator setup is open
  - `needs_storage`: an administrator exists, but the default storage policy group or administrator assignment is incomplete; existing administrators may sign in and finish storage setup
  - `ready`: administrator setup and the default storage route are complete, so ordinary account-creation flows may continue
- `POST /auth/setup` is the only endpoint that can create the first admin and is available only before any user exists
- `POST /auth/register` requires `setup_state = "ready"` and never grants the admin role; it also requires `auth_allow_user_registration = true`, and the default quota comes from `default_storage_quota`
- With activation on, `POST /auth/register` answers `201` with `{ "email_verified": false, "requires_activation": true }` whether the address is free or already belongs to another account: the free address receives the activation mail, the taken address's owner receives a taken-address notice instead, and no account is created for the taken address. With activation off, it returns the created user's profile and refuses a taken username or address with `auth.identifier_exists`.
- If the deferred mail queue refuses the activation mail or the taken-address notice (the mail worker is not running or the queue is full), the registration response stays the same and the refusal is recorded in the audit log as `mail_delivery_failed` with the template code and error; nothing is sent or claimed as sent, and a pending activation account remains reachable through `POST /auth/register/resend` once mail queueing works again.
- `POST /auth/register/resend` resends activation mail for accounts that have not completed activation
- mailed account links carry their one-time token in the URL fragment (`#token=...`); `POST /auth/register/activate` takes `{ "token": "...", "password": "..." }` and signs the activated account in

Resend request:

```json
{
  "identifier": "admin@example.com"
}
```

Public resend and password-recovery flows apply minimum response-time padding to avoid directly exposing account existence.

Local-account email policy is controlled by two runtime config keys:

- `auth_local_email_allowlist`: allowed exact normalized email addresses or exact ASCII domains; an empty list means no allowlist restriction
- `auth_local_email_blocklist`: blocked exact normalized email addresses or exact ASCII domains; blocklist wins over allowlist

The policy applies to local registration and local email changes only. Internationalized domains must be stored in punycode form. These keys are not a CORS allowlist and do not configure external-auth provider domain restrictions.

`/auth/setup` and `/auth/register` use the same body:

```json
{
  "username": "admin",
  "email": "admin@example.com",
  "password": "password"
}
```

While the system is in `needs_admin` or `needs_storage`, `/auth/register` returns `400` with `validation.system_not_initialized`, regardless of the public-registration setting. It neither replaces `/auth/setup` nor creates ordinary users before the default storage route exists. Invitation acceptance, external-auth auto-provisioning, and administrator-created users also require `ready`. Once ready, disabling public registration makes `/auth/register` return `403`, while `/auth/setup` reports that the system is already initialized.

### Invitation registration

Invitation endpoints are public auth routes and do not require an existing login:

- `GET /auth/invitations/{token}` validates the token and returns its `email` and `expires_at`
- `POST /auth/invitations/{token}/accept` accepts account credentials and creates an ordinary user with `201`

The invitation is mailed to the invited address only; the mail link carries the secret in the URL fragment (`/invite#token=…`), and the page submits that token to the two endpoints above.

```json
{
  "username": "new-user",
  "password": "password"
}
```

Email comes from the invitation record and is neither supplied nor replaceable by the client. Invitations form a one-time state machine: `pending` may be accepted or revoked, expiry produces `expired`, and successful use produces `accepted`. Accepting creates the account with its address proven and records the acceptance in the audit log. A token cannot create another account after acceptance.

Public invitation endpoints answer every dead link (unknown, expired, revoked or accepted) with `auth.invitation_invalid`; administrator revocation of a non-pending invitation answers `auth.invitation_expired`, `auth.invitation_revoked` or `auth.invitation_accepted`. Frontend invitation pages should treat the flow as anonymous and should not start ordinary refresh-token handling after a `401`.

## Login state

`POST /auth/login` body:

```json
{
  "identifier": "admin",
  "password": "password"
}
```

Successful login writes three cookies, all with `Path=/` and `SameSite=Lax`:

- `drive-access` (HttpOnly)
- `drive-refresh` (HttpOnly)
- `drive-csrf` (readable by page script; sent back as `X-CSRF-Token` on unsafe requests)

Over HTTPS the names carry the `__Host-` prefix (`__Host-drive-access`, `__Host-drive-refresh`, `__Host-drive-csrf`) and `Secure`. `POST /auth/check` returns `csrf_cookie_name` for the current origin so the panel reads the exact cookie name. Unsafe requests authenticated by cookie need a trusted source and the double-submit CSRF token; `Authorization: Bearer` requests skip CSRF and receive tokens in the JSON body.

Related endpoints:

- `POST /auth/refresh`: reads only the refresh cookie, atomically rotates the pair, and issues new access/refresh/CSRF cookies. Reusing the immediately previous refresh token within the 10-second grace window returns the current pair; reusing it after the window, or presenting any earlier token, revokes that session only (`auth.refresh_token_reuse_detected`). Like login, the body carries `status` (`authenticated`, `password_change_required`, or `access_review_required`).
- `POST /auth/logout`: clears auth cookies and revokes the session named by the access cookie, or by the refresh cookie when the access token is expired.
- `GET /auth/me`: supports cookies and `Authorization: Bearer <jwt>`
- `GET /auth/sessions`: lists active browser sessions; the caller's session is marked from its session id
- `DELETE /auth/sessions/others`: revokes every other browser session of the account
- `DELETE /auth/sessions/{id}`: revokes one session and clears cookies when the current session is removed

Unknown identifiers, wrong passwords, disabled accounts and accounts pending activation all return the same `401 auth.credentials_failed`. The server verifies the password first (a dummy hash for unknown identifiers) and only then checks account state, so all four rejections run one Argon2 verification and look identical (its cost follows the stored hash's parameters; the dummy uses the default work factor); a disabled or unactivated account gets the same error even with the right password, and no response reveals whether an account exists or what state it is in. The transparent password-hash upgrade runs only for a login that succeeds.

`GET /auth/me` always returns base account fields: `email_change_pending` (whether an email change waits for confirmation; the pending address itself is never returned), `session_status` (`authenticated`, `password_change_required`, or `access_review_required`), `has_password` (`false` for an account first created by an external provider that has not set a local password yet), `reverify_method` (`password`, `passkey`, `totp`, `provider_only`, or `unavailable`), `recent_until`, and `now`. `recent_until` is when the session stops counting as recently signed in; it is `null` when it no longer does, and clients compare it with the response's server time `now`, not the browser clock. It also supports a `fields` query such as `GET /auth/me?fields=profile,preferences,quota,session`. Supported groups are `profile`, `preferences`, `quota`, and `session`. Missing or empty fields returns the full model; unknown fields return `400`. Partial responses keep the same base fields (`email_change_pending`, `session_status`, `has_password`, `reverify_method`, `recent_until`, and `now`).

If `must_change_password` is set for the user while `auth_password_login_enabled` is enabled, successful login completion returns `password_change_required` instead of normal app access:

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "status": "password_change_required",
    "expires_in": 900
  }
}
```

Login, refresh, and password-change responses carry the same `status` values. When a password reset creates a restricted access-review session, the login response returns `status: "access_review_required"` (see "Password reset confirmation" below).

While password login remains enabled, this can happen after password login, MFA challenge verification, passkey login finish, or external-auth login finish. The response writes auth cookies, but the access token is scoped to the forced password-change flow. Until `PUT /auth/password` succeeds, only these authenticated routes are allowed:

- `GET /auth/me`
- `PUT /auth/password`
- `POST /auth/logout`

Other authenticated routes return `403` with `auth.password_change_required`. `POST /auth/refresh` is also rejected while the user still has `must_change_password` or the token carries password-change scope. `PUT /auth/password` requires `current_password` for an account that has a local password (an account without one sets its first password with no current value), clears `must_change_password` after success, rotates sessions, and writes a normal auth cookie pair.

### Recent sign-in confirmation

The following actions require the current session to be inside Forge's ten-minute recent-sign-in window: requesting an email change (`POST /auth/email/change`), registering a passkey (`POST /auth/passkeys/register/finish`), and completing an external account link (`POST /auth/external-auth/link`). When the window is over or the client is unsure, these endpoints answer `403 auth.recent_sign_in_required`; after confirming identity, the user repeats the same operation with the same session.

- `POST /auth/reverify`: body is either `{ "password": "..." }` or `{ "code": "123456" }`, exactly one of the two. Accounts without active TOTP confirm with the password; accounts with active TOTP need a TOTP code (a password alone answers `401 auth.mfa_factor_required`). Email codes and recovery codes are not accepted. Success sets no cookie and rotates no token; it only renews the current session's recent sign-in time. Wrong credentials answer `401 auth.credentials_failed`, an ended session answers `401 auth.sign_in_again`, and too many attempts answer `429`.
- `POST /auth/reverify/passkey/start` and `POST /auth/reverify/passkey/finish`: confirm with a passkey registered on the signed-in account (user verification required), sharing challenge and assertion verification with passkey login. A signature-counter fallback or stall records a `user_passkey_counter_regression` audit entry and still answers `401 auth.credentials_failed`.
- `reverify_method = provider_only` offers no in-place factor and requires signing in again through the linked external provider; `unavailable` requires a fresh sign-in. `auth.sign_in_again` means the session ended or can no longer finish this confirmation, so the client should clear the session and return to login.
- A successful confirmation records a `user_reverify` audit entry (details include `method`, plus `passkey_id` for a passkey).

## MFA login flow

If the user has TOTP enabled, or email-code MFA is available for the verified email user, `POST /auth/login` returns `mfa_required` instead of writing cookies:

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "status": "mfa_required",
    "flow_token": "mfa_xxx",
    "expires_in": 300,
    "methods": ["totp", "recovery_code", "email_code"]
  }
}
```

`flow_token` is the public pending sign-in id; the response also sets a 5-minute HttpOnly `<prefix>-pending-sign-in-<flow_token>` cookie (with `__Host-` over HTTPS). `verify` and `email-code/send` require that cookie from the same browser; the server locates and atomically consumes the pending sign-in through it. The request-body `flow_token` field is kept for compatibility and is not used to look up the flow.

`methods` is the actual method list available for this account:

- `totp`: user has an enabled TOTP factor
- `recovery_code`: TOTP is enabled and unused recovery codes remain
- `email_code`: email is verified, `auth_email_code_login_enabled = true`, and SMTP is configured; for an account with TOTP enabled it is offered only when `auth_email_code_login_allow_totp_fallback = true`, otherwise only `totp` and `recovery_code` are offered.

Then the frontend calls (with the pending sign-in cookie):

```json
{
  "flow_token": "mfa_xxx",
  "method": "totp",
  "code": "123456"
}
```

Supported methods are `totp`, `recovery_code`, and `email_code`.

For `email_code`, call `POST /auth/mfa/challenge/email-code/send` first:

```json
{
  "flow_token": "mfa_xxx"
}
```

`flow_token` may also be omitted here; the pending sign-in cookie is authoritative. Success:

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "expires_in": 300,
    "resend_after": 60
  }
}
```

Email-code TTL is bounded by both `auth_email_code_login_ttl_secs` and the remaining MFA flow lifetime. Resend cooldown comes from `auth_email_code_login_resend_cooldown_secs`. With `auth_email_code_login_allow_totp_fallback = false`, an account with TOTP enabled receives `401 auth.mfa_email_code_required` on send and its email-code proof is rejected.

Pending sign-in expires after 5 minutes by default. MFA attempts use an account-level GCRA budget (`com.astercosm.drive.mfa-login`, thresholds from `[rate_limit].auth`: default `seconds_per_request = 2`, `burst_size = 5`); every verification (including success) costs one attempt with no per-flow reset, and exceeding it returns `429` with `Retry-After`. An expired, consumed, missing-cookie, or mismatched pending sign-in requires a fresh first-factor login.

## Passkey login and management

Passkey uses a two-step WebAuthn flow. Challenge responses and credential request bodies keep the browser-native WebAuthn JSON shape.

Login:

- `POST /auth/passkeys/login/start`: send `{}` for explicit login or `{ "conditional": true }` for conditional UI. Both use discoverable credentials.
- `POST /auth/passkeys/login/finish`: body is `{ "flow_id": "...", "credential": { ... } }`; the verified passkey determines the account. Success writes the same cookies as password login. If assertion verification fails because the signature counter fell back or stalled, the server records a `user_passkey_counter_regression` audit entry (stored `sign_count`, `passkey_id`, and name; no credential material) and still answers the generic `401 auth.credentials_failed`.

Registration and management require login:

- `GET /auth/passkeys`
- `POST /auth/passkeys/register/start`: body may include `{ "name": "MacBook Touch ID" }`
- `POST /auth/passkeys/register/finish`: body is `{ "flow_id": "...", "credential": { ... }, "name": "MacBook Touch ID" }`. Finishing registration requires the current session to be inside the recent-sign-in window; a stale session answers `403 auth.recent_sign_in_required` and can confirm first through `/auth/reverify` or `/auth/reverify/passkey/finish`.
- `PATCH /auth/passkeys/{id}` with `{ "name": "New name" }`
- `DELETE /auth/passkeys/{id}`

Passkeys are stored in the `passkeys` table. Credentials are stored as strongly typed wrapped JSON. The server requires discoverable credentials.

`auth_passkey_login_enabled = false` disables anonymous passkey sign-in and hides the login entry point from current frontend bootstrap config, but it does not delete registered credentials. Logged-in users can still manage their saved passkeys.

`auth_password_login_enabled = false` rejects local password first-factor login before account lookup and disables public registration, activation resend, password-based invitation acceptance, and password reset. Initial setup, administrator password assignment, and authenticated password changes remain available. Accounts, password hashes, and existing sessions are not deleted. A password-first MFA flow is rechecked when completed, and `must_change_password` is enforced only while password login is enabled.

## MFA management

MFA self-management requires login. Persistent factors currently support TOTP. Login challenges can use TOTP, one-time recovery code, or email code. Email code is not a persistent factor; it exists only inside the login flow and is stored in Forge verification tokens (`aster_forge_auth_verification_tokens`).

`GET /auth/mfa` returns:

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "enabled": true,
    "factors": [
      {
        "id": 7,
        "method": "totp",
        "name": "Authenticator app",
        "enabled_at": "2026-05-24T12:00:00Z",
        "last_used_at": null
      }
    ],
    "recovery_codes_remaining": 10
  }
}
```

TOTP setup:

- `POST /auth/mfa/totp/setup/start`: returns `flow_token`, `expires_in`, Base32 `secret`, and `otpauth_uri`
- `POST /auth/mfa/totp/setup/finish`: body is `{ "flow_token": "...", "code": "123456" }` (an optional `name` is accepted but does not change the fixed name)

Each account has at most one TOTP factor: `factor.id` equals the account id and `factor.name` is fixed to `Authenticator app`. On success, the server returns the factor and recovery codes:

```json
{
  "code": "success",
  "msg": "",
  "data": {
    "factor": {
      "id": 7,
      "method": "totp",
      "name": "Authenticator app",
      "enabled_at": "2026-05-24T12:00:00Z",
      "last_used_at": null
    },
    "recovery_codes": ["ABCD-EFGH-IJKL"]
  }
}
```

Deleting the factor and regenerating recovery codes are sensitive actions and require a current TOTP code:

```json
{
  "code": "123456"
}
```

Only TOTP codes are accepted for these actions; recovery codes are not accepted. Deleting the TOTP factor removes the account's Forge TOTP factor, recovery codes, and legacy recovery codes. Regenerating recovery codes replaces the old set and invalidates it immediately.

## External authentication

Supported provider kinds are `oidc`, `generic_oauth2`, `github`, `qq`, `google`, and `microsoft`.

AsterDrive does not auto-link an existing local account by email. When a provider-reported email belongs to a local account, the user must sign in to that account and confirm the link manually through the link endpoints below.

Anonymous provider list:

- `GET /auth/external-auth/providers`

Login flow:

- `POST /auth/external-auth/{kind}/{provider}/start`
- `GET /auth/external-auth/callback` or the migration-only `GET /auth/external-auth/{kind}/{provider}/callback`; legacy compatibility is scheduled for removal in 1.0.0.

Fallback / binding flow:

- `POST /auth/external-auth/email-verification/start` (body `{ "pending": "...", "email": "..." }`)
- `POST /auth/external-auth/email-verification/confirm` (body `{ "pending": "...", "token": "..." }`; redirects to the return path or the link page)
- `GET /auth/external-auth/link?pending=...` and `POST /auth/external-auth/link` link a pending external sign-in to the signed-in account
- `POST /auth/external-auth/link/decline` declines a pending link

User self-management:

- `GET /auth/external-auth/links`
- `DELETE /auth/external-auth/links/{id}`

The `oidc` driver uses discovery, PKCE, nonce, and ID Token validation. The `generic_oauth2` driver uses manually configured endpoints, PKCE, token exchange, and UserInfo claim mapping. Dedicated `github`, `qq`, `google`, and `microsoft` providers use backend-fixed endpoints and claim semantics; callers should not send manual OAuth endpoint fields for those provider kinds. Microsoft tenant selection lives under `options.microsoft.tenant`. See [External Authentication Module](../design/external-auth.md).

## Email address ownership

An email address belongs to one account only once its ownership is confirmed. The unique index on the normalized confirmed account email is the single arbiter: registration, admin creation, invitation acceptance, external-auth provisioning and email-change confirmation all write the confirmed address, so a concurrent conflict leaves exactly one owner (a losing registration answers the generic `400 auth.identifier_exists`). Addresses compare in one normalized form, so case and surrounding-whitespace variants collide.

A pending email change does not reserve its target. Starting a change returns the same answer whether the address is free or belongs to another account; a free address receives the verification link, while another account's address receives a notice at that address instead of a link. The pending address never resolves login, password reset or email-code sign-in. When a confirmation finds the target already confirmed elsewhere, the account's email stays unchanged and the response is `choose_another`. Starting a change requires a recent sign-in (`403 auth.recent_sign_in_required` otherwise); resending or confirming a change returns `401 auth.sign_in_again` when the session ended or can no longer finish it. While a change is pending, `/auth/me`, user listings, and administrator user details return `email_change_pending: true` without exposing the pending address; the former `pending_email` field was removed.

## Password reset confirmation

`POST /auth/password/reset/confirm` does not require an existing login: it validates the token, writes the new password, and signs the account in with the same response as login (or enters MFA according to policy). The new session may carry an access-review restriction: the login response has `status: "access_review_required"`, and `GET /auth/me` reports `session_status = "access_review_required"`. A restricted session may only call `GET /auth/me`, `POST /auth/logout`, and `POST /auth/access-review/finish`; other routes answer `403 auth.access_review_pending`. External-auth callbacks that land on such a session redirect to `/reset-password?review=required`, and the built-in panel enters that page when it sees the status. Calling `POST /auth/access-review/finish` ends the account's other sessions and issues fresh credentials for the current session. If the account's email was never confirmed before the reset, its passkeys, linked external sign-ins, and credentials requiring authentication are removed as well.

## Profile, preferences, avatars, and events

- `PUT /auth/password` changes the signed-in user's password with `{ "current_password": "...", "new_password": "...", "code": "123456" }`. `current_password` may be omitted (or `null`) only to set the first local password of an account that has none (an account created by an external provider): the live session proves the request and that sign-in must be recent, otherwise the answer is `401 auth.token_invalid`. An account that has a local password answers `400 auth.current_password_required` when `current_password` is omitted; a wrong current value answers `401 auth.credentials_failed`. External accounts stay passwordless by default; `auth_external_first_password_required` (default `false`) only makes newly created external accounts owe a first password at their first sign-in. Once set, `GET /auth/me` reports `has_password = true`. `code` is the TOTP second-factor code and is required when the account has TOTP enabled (`401 auth.mfa_factor_required` without it, `401 auth.mfa_code_invalid` for a wrong code); email codes and recovery codes are not accepted for a password change, and accounts without TOTP omit `code`
- `GET /auth/me` always includes base account fields: `email_change_pending`, `session_status`, `has_password`, `reverify_method`, `recent_until`, and `now`, both in the full response and in `fields` partial responses
- `PATCH /auth/preferences` updates structured user preferences (including `preferences.custom` KV entries and `remove_custom_keys` used by custom frontends; custom keys cannot reuse built-in preference names)
- `PATCH /auth/profile` updates display profile fields
- `POST /auth/profile/avatar/upload` synchronously renders an uploaded avatar and returns
  `AvatarUploadResult { profile, applied }`
- `PUT /auth/profile/avatar/source` switches between uploaded / gravatar / none where supported
- `GET /auth/profile/avatar/{size}` returns the uploaded avatar binary
- `GET /auth/events/storage` is an SSE stream for storage-change events visible to the current user

The built-in frontend crops and normalizes the selected image to a WebP no larger than
`1024 × 1024` before upload. That client-side step improves the interaction but is not a server
resource boundary. The server still detects the real image format from its contents and enforces:

- chunk-by-chunk multipart staging without collecting the full source file in memory
- a default `10 MiB` source limit and an absolute product ceiling of `16 MiB`
- maximum source dimensions of `1024 × 1024`
- a `32 MiB` decoder allocation limit
- at most two concurrent renders per process, with the `1024` and `512` WebP variants produced
  sequentially so both uncompressed resize buffers are not retained together

The upload endpoint returns `200 OK`. `applied = true` means the candidate was published. If
another avatar upload or source change advances `avatar_version` while rendering is in progress,
the response contains `applied = false` and the current database `profile`; the stale candidate
does not overwrite the newer avatar state. Avatar uploads do not create background tasks. A failed
or superseded upload keeps the previous avatar readable and cleans its request staging files.

Uploaded avatar resources returned by `GET /auth/profile/avatar/{size}` are raw WebP binary
responses and do not use the JSON wrapper.
