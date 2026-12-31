# External Authentication Module

This document explains the current external-authentication implementation in the repository, not a future plan.

## What this module does

External authentication lets users sign in through external identity providers such as OpenID Connect or Generic OAuth2. The module also covers account binding, email verification fallback, auto-provisioning, and admin-side provider management.

Generic provider drivers, descriptors, the registry, OIDC / OAuth2 protocol implementations, and normalization helpers now live in `aster_forge_external_auth`. AsterDrive no longer maintains a parallel `src/external_auth/*` implementation. This repository owns provider persistence, login flows, identity binding, local-account resolution, MFA / cookie completion, email verification fallback, and audit behavior.

## Code locations

| Area | Path | Notes |
| --- | --- | --- |
| Route | `src/api/routes/auth/external_auth.rs` | Anonymous provider list, login start, callback, email verification fallback, link page, and user unbinding |
| Admin route | `src/api/routes/admin/external_auth.rs` | Provider kind list, provider CRUD, draft testing, saved provider testing |
| Service | `src/services/auth/external/` | Drive provider persistence, login start/callback, verification, link page, and audit integration |
| Account resolution and pending flows | Forge `aster_forge_auth::external::sign_in::ExternalFlows` (called through `kernel.external()`) | Identity matching, email evidence, mail verification, link intent, provisioning, and account policy (allowed domains, registration switch) |
| Entity / repo | `crates/aster_drive_model/src/entities/external_auth_provider.rs`, `src/db/repository/external_auth_provider_repo.rs` | Drive-owned provider rows; identities and flows live in Forge tables |
| Driver trait / descriptor / registry | `aster_forge_external_auth` | Shared provider interfaces, `default_registry()`, kind descriptors, and normalization |
| OIDC / Generic OAuth2 drivers | `aster_forge_external_auth` | Discovery, PKCE, nonce, ID token validation, token exchange, and UserInfo claim mapping |
| GitHub / QQ / Google / Microsoft drivers | `aster_forge_external_auth` | Provider-specific endpoints, claim / issuer semantics, and test support |
| Drive provider adapter | `src/services/auth/external/providers.rs` | Provider CRUD, connection tests, deletion role recheck, and admin projections |
| Provider secret sealing | `src/services/auth/external/provider_config.rs`, `crates/aster_drive_migration/src/provider_secrets.rs` | Seals `client_secret` with `auth.mfa_secret_key` bound to its purpose and provider id; opens it only when building a driver configuration |

Drive owns `external_auth_providers`. Forge owns `aster_forge_external_auth_identities`, `aster_forge_external_auth_login_flows`, and `aster_forge_external_auth_pending_flows`. The upgrade imports and drops the legacy `external_auth_identities` table and discards the legacy `external_auth_login_flows` / `external_auth_email_verification_flows` tables. Login flow TTL is 600 seconds; pending (email verification / link) flow TTL defaults to 900 seconds with a 3600-second cap; the browser sign-in cookie lives at most 70 minutes. Expiry cleanup runs through Forge's `com.astercosm.forge.auth.external.upkeep` scheduled task.

## Supported provider kinds

Current supported provider kinds are:

- `oidc`
- `generic_oauth2`
- `github`
- `qq`
- `google`
- `microsoft`

All provider kinds are configured by admins and shown on the login page only after being enabled.

The admin provider-kind endpoint reads descriptors from Forge `default_registry()` through `src/services/auth/external/providers.rs`. Adding a reusable provider kind starts in AsterForge; AsterDrive then adds persistence and product UI integration. Drive-specific account policy must remain in the product service instead of leaking into the generic driver.

| kind | protocol | default scopes | endpoint source |
| --- | --- | --- | --- |
| `oidc` | `oidc` | `openid email profile` | `issuer_url` discovery |
| `generic_oauth2` | `oauth2` | `openid email profile` | Admin-configured authorization / token / userinfo URLs |
| `github` | `oauth2` | `read:user user:email` | Fixed GitHub authorization / token / user / user-emails URLs |
| `qq` | `oauth2` | `get_user_info` | Fixed QQ authorization / token / openid / get_user_info URLs |
| `google` | `oidc` | `openid profile email` | Fixed Google Accounts issuer / discovery |
| `microsoft` | `oidc` | `openid profile email` | Microsoft tenant-derived issuer / discovery |

## Provider Options Persistence

The `external_auth_providers` table has an `options` JSON text column for provider-kind-specific settings. The server reads and writes it through the strongly typed `ExternalAuthProviderOptions`; stored JSON that is corrupted or structurally invalid fails fast, so sign-in with that provider fails until an administrator re-saves valid options.

Currently only Microsoft uses provider options:

```json
{
  "microsoft": {
    "tenant": "organizations"
  }
}
```

Important details:

- Microsoft provider create, update, and draft-test requests should pass the tenant as `options.microsoft.tenant`
- `tenant` accepts `common`, `organizations`, `consumers`, or a concrete tenant UUID; empty input normalizes to `common`
- admin provider details return normalized `options`
- legacy Microsoft rows that only stored `issuer_url` are backfilled by migration when the tenant can be inferred
- non-Microsoft providers reject `options.microsoft`
- dedicated provider fixed endpoints should not be overridden through `issuer_url`, `authorization_url`, `token_url`, or `userinfo_url`

## High-level flow

1. An admin creates a provider in `Admin -> External Auth`.
2. The login page reads the enabled public summary and shows the corresponding entry.
3. The user starts the external login flow.
4. The provider redirects back to the callback endpoint.
5. The service resolves the returned identity through Forge `ExternalFlows`.
6. Depending on provider-only evidence and account state, the user is either:
   - signed in directly (or through local MFA policy)
   - asked to sign in to an existing local account and confirm linking on the link page (no automatic email binding)
   - asked to complete email verification (when the provider does not prove the email)
   - provisioned immediately or after mail verification according to `auto_provision_enabled`

## Important provider behaviors

### OIDC

- Uses discovery
- Uses PKCE and nonce validation
- Verifies the ID token

### Generic OAuth2

- Uses manually configured authorization, token, and userinfo endpoints
- Uses PKCE and token exchange
- Maps claims from the UserInfo response

Default UserInfo claim mapping:

| Field | Default claim | Notes |
| --- | --- | --- |
| `subject` | `sub`, falling back to `id` | Required |
| `email` | `email` | Must pass local email validation when present |
| `email_verified` | `email_verified` | Missing means `false` |
| `display_name` | `name` | Sanitized and truncated |
| `preferred_username` | `preferred_username` | Sanitized and truncated |

Custom claims support top-level keys, dotted paths, and JSON Pointers, such as `email`, `user.email`, or `/user/email`.

### GitHub

`github` is a dedicated provider kind. Its wire value is `github`; do not let Rust enum casing leak as `git_hub`.

It follows the same pattern as storage drivers such as S3-compatible / Tencent COS: reuse generic OAuth2 capabilities, then wrap them with provider-specific defaults and semantics.

Fixed behavior:

- protocol is `oauth2`
- authorization URL is `https://github.com/login/oauth/authorize`
- token URL is `https://github.com/login/oauth/access_token`
- userinfo URL is `https://api.github.com/user`
- user emails URL is derived from the userinfo URL as `/user/emails`
- default scopes are `read:user user:email`
- subject is read from `/user.id`
- username is read from `/user.login`
- display name is read from `/user.name`
- `/user.email` is not trusted
- email is accepted only from `/user/emails` where `primary=true` and `verified=true`

If GitHub does not return a verified primary email, the driver returns `email=None` and `email_verified=false`; Forge sends the unproven email to the mail verification flow and never uses local email verification to bypass GitHub's verification semantics for direct sign-in.

The admin UI also has GitHub-specific behavior:

- create / edit panels show fixed endpoint guidance instead of editable endpoint fields
- rules panels show fixed claims instead of editable claim mapping
- the default icon is `/static/external-auth/github-logo.svg`
- the login entry, admin provider list, and `settings/security` linked-identity list prefer the configured icon and fall back to the provider-kind default icon

### Google

`google` is a dedicated provider kind. Its wire value is `google`.

It follows the same dedicated-wrapper pattern as GitHub, but reuses the generic OIDC driver instead of the OAuth2 driver.

Fixed behavior:

- protocol is `oidc`
- issuer defaults to `https://accounts.google.com`
- discovery is fixed to `https://accounts.google.com/.well-known/openid-configuration`
- default scopes are `openid profile email`
- subject is fixed to the ID token `sub`
- display name is fixed to the ID token `name`
- email is fixed to the ID token `email`
- email verification is fixed to the ID token `email_verified`
- avatar URL claim is preset to the ID token `picture`
- manual authorization / token / userinfo endpoints are not supported

The Google provider still allows tests to pass a loopback issuer so integration tests can use the local mock OIDC server; the production admin UI does not expose the issuer input. External identities must be linked by the stable `sub`, not by email. Google API / Google Drive authorization is a later resource-access capability and should not be mixed into the login provider's default scopes.

The admin UI also has Google-specific behavior:

- create / edit panels show fixed issuer and discovery guidance instead of editable issuer / endpoint fields
- rules panels show fixed claims instead of editable claim mapping
- the default icon is `/static/external-auth/google-logo.svg`
- the login entry, admin provider list, and `settings/security` linked-identity list prefer the configured icon and fall back to the provider-kind default icon

### Microsoft

`microsoft` is a dedicated provider kind. Its wire value is `microsoft`.

It signs users in through OIDC and reuses the generic OIDC driver for authorization start, discovery, PKCE, nonce, and ID token validation. The dedicated layer adds Microsoft identity platform tenant / issuer semantics.

Fixed behavior:

- protocol is `oidc`
- default tenant is `common`
- tenant may be a concrete tenant ID, `common`, `organizations`, or `consumers`
- issuer is normalized to `https://login.microsoftonline.com/{tenant}/v2.0`
- discovery is fixed to `https://login.microsoftonline.com/{tenant}/v2.0/.well-known/openid-configuration`; do not use URL join in a way that falls back to v1 metadata
- default scopes are `openid profile email`
- subject is fixed to the ID token `sub`
- display name is fixed to the ID token `name`
- email is fixed to the ID token `email`
- it does not declare `email_verified` and does not treat `email` as a GitHub-style verified primary email
- manual authorization / token / userinfo endpoints are not supported

Microsoft v2 multi-tenant discovery may expose a template-like issuer, while real ID tokens come from concrete tenant issuers. The Microsoft callback exchange still uses `openidconnect` for signature, audience, nonce, and expiration validation, then applies Microsoft-specific issuer validation: concrete tenant issuers must match exactly; `common` accepts organization and personal-account tenants; `organizations` rejects the Microsoft Account tenant; `consumers` only accepts the Microsoft Account tenant `9188040d-6c67-4c5b-b112-36a304b66dad`.

Microsoft App Registration should add a Web redirect URI because AsterDrive performs the authorization-code token exchange on the backend. Do not register the callback URL under a public/native client platform and then send a Client Secret, otherwise Microsoft returns `AADSTS90023`. The Client Secret must be the generated `Value` shown when creating a secret in Azure / Entra, not the `Secret ID`; `AADSTS7000215` usually means this value was copied incorrectly.

Microsoft may omit the email claim, and the email claim should not be treated as verified by default. When the identity cannot be resolved directly, the login service continues through the email-verification / signed-in linking flow.

The admin UI also has Microsoft-specific behavior:

- create / edit panels show tenant input plus derived issuer / discovery guidance instead of editable issuer / endpoint fields
- rules panels show fixed claims instead of editable claim mapping
- the default icon is `/static/external-auth/microsoft-logo.svg`
- the login entry, admin provider list, and `settings/security` linked-identity list prefer the configured icon and fall back to the provider-kind default icon

### QQ

`qq` is the dedicated QQ Connect OAuth2 provider kind. Its wire value is `qq`. It cannot reuse Generic OAuth2's "POST token -> Bearer UserInfo -> read subject/email directly" model because QQ first requires an access token, then `/oauth2.0/me` for `openid`, and then `get_user_info` with `access_token`, `oauth_consumer_key`, and `openid`.

Fixed behavior:

- protocol is `oauth2`
- authorization URL is fixed to `https://graph.qq.com/oauth2.0/authorize`
- token URL is fixed to `https://graph.qq.com/oauth2.0/token`
- openid URL is fixed to `https://graph.qq.com/oauth2.0/me`
- userinfo URL is fixed to `https://graph.qq.com/user/get_user_info`
- default scope is `get_user_info`
- token exchange uses GET per QQ documentation and explicitly sends `fmt=json`
- openid requests explicitly send `fmt=json` to avoid QQ's default JSONP response
- subject is fixed to `openid`
- identity namespace is `qq:{client_id}` to avoid mixing openid values from different QQ App IDs
- display name is read from `get_user_info.nickname`
- email is not returned and `email_verified` is not declared

When QQ callbacks do not include email, the existing missing-email path applies: existing external identity bindings may still sign in, while unbound identities enter email verification / signed-in linking. QQ does not trigger verified-email auto-linking.

The admin UI also has QQ-specific behavior:

- create / edit panels show fixed authorization, token, OpenID, and get_user_info endpoints instead of editable endpoint fields
- rules panels show fixed claims instead of editable claim mapping
- the default icon is `/static/external-auth/qq-logo.svg`
- the login entry, admin provider list, and `settings/security` linked-identity list prefer the configured icon and fall back to the provider-kind default icon

## Provider App Registration Entry Points

Deployment-facing documentation should tell admins where to create each application / Client ID:

- OIDC / Generic OAuth2: the IdP admin console Applications / Clients page, for example Logto, Authentik, Keycloak, or Zitadel.
- Logto example: Logto Cloud Console <https://cloud.logto.io/>; self-hosted deployments use `https://<logto-host>/console`.
- GitHub: personal account <https://github.com/settings/developers>; organizations use `https://github.com/organizations/{org}/settings/applications`.
- QQ: QQ Connect management center <https://connect.qq.com/manage.html>, create a website application, then register the AsterDrive callback URL.
- Google: Google Cloud Console Credentials <https://console.cloud.google.com/apis/credentials>; create an OAuth client ID, choose Web application, open the OAuth client ID, and add the AsterDrive callback under Authorized redirect URIs.
- Microsoft: Microsoft Entra admin center <https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade> or Azure portal <https://portal.azure.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade>; open the app, go to Authentication, choose Add a platform -> Web, paste the AsterDrive callback into Redirect URIs, then create a client secret under Certificates & secrets and copy its generated `Value`.

New providers use `/api/v1/auth/external-auth/callback` by default. Existing providers remain in legacy mode after upgrade; administrators should register both URIs with the upstream provider before explicitly switching modes. The callback always exchanges the exact `redirect_uri` snapshotted when the login flow started; only the legacy route performs an additional URL kind/key consistency check. Legacy compatibility is migration-only and scheduled for removal in 1.0.0.

## Account provisioning and binding

Account resolution and pending flows are implemented by Forge `aster_forge_auth::external::sign_in::ExternalFlows`; Drive's `hooks.rs` supplies the provider policy (enabled state, allowed domains, registration switch, mail availability, and the account-creation timing selected by `auto_provision_enabled`):

- Re-read the writer's provider after external exchange. Concurrent settings changes require a fresh login rather than mixing configurations.
- Allowed email domains apply to both new identities and linked identities.
- Match identity using `identity_namespace + subject`; an email change does not create a new identity.
- When a new identity's email is not proven by the provider (missing, unverified, or a provider without verification semantics such as QQ / Microsoft), Forge always creates a mail verification pending flow; it is refused without mail or with registration closed.
- When the provider-reported email already belongs to a local account, Forge always returns `SignInToLink`: the user signs in to that account and confirms the link on the link page. There is no automatic email association and no password-link endpoint.
- When no local account uses the email and the provider proves it, `auto_provision_enabled = true` creates the account immediately while `false` creates it after mail verification; both retain registration, email and domain rules. When mail delivery is not configured, `false` acts as immediate (the confirmation mail could never be sent); Forge still refuses an address the provider does not vouch for with `mail.not_configured` before storing a pending flow.
- MFA, when required, completes before the session is issued. If another request creates the target account or identity concurrently, the pending flow fails and restarts rather than silently switching to an unauthenticated association.

The provider table no longer stores `require_email_verified` or `auto_link_verified_email_enabled` (`m20261229_000001_external_auth_provider_policy` drops both columns and adds `authoritative_domains` and `trusted_tenant`): Forge's sign-in kernel judges vouching from profile claims and authoritative domains, and never links an identity to an existing account by address. Drive's `hooks.rs` feeds both columns into `ProviderPolicy`: a provider-verified address in an authoritative domain counts as authoritative (a created account starts proven); `trusted_tenant` must be the UUID of the single tenant the Microsoft provider is configured with, is validated with Forge `microsoft::trusted_tenant` on save, and is treated as `None` with a warning at run time if it no longer fits (fail closed). Without authoritative domains or a trusted tenant only a verified claim reported by the provider proves an address (Microsoft and QQ never count); every other address enters the mail verification step. When auto-provisioning a user, Forge creates the account without a local password: the external provider remains its sign-in method, and Drive leaves it passwordless by default (`FlowPolicy::with_external_password_change(PasswordChangeDue::Waived)`). From `Settings -> Security` the user may set a first local password without a current one (the recent sign-in proves the request); `auth_external_first_password_required` (default `false`) is the optional administrator switch that makes newly created external accounts owe a first password at their first sign-in (`PasswordChangeDue::Required`). `GET /auth/me` reports `has_password` so the settings page renders the first-password form instead of asking for a current value.

## Browser binding, MFA and upgrade

External sign-in binds the browser with one `[__Host-]drive-external-sign-in-<suffix>` HttpOnly cookie per sign-in (`SameSite=Lax`, `Path=/`, `__Host-` and `Secure` over HTTPS, at most 70 minutes); the database stores only the matching hash. A URL state, pending token, or email confirmation token never substitutes for this proof. Open confirmation links in the initiating browser; another browser cannot link, issue a session, or consume that browser's valid flow.

Pending MFA sign-in uses the `[__Host-]drive-pending-sign-in-<id>` HttpOnly cookie (5 minutes) and shares Forge pending sign-in storage, second-factor budgets, and lock order with ordinary local login. Abandoning MFA creates no permanent association. Completion rechecks account generation/status, current provider and allowed email domains; identity creation, flow/factor consumption, required security audit and session insertion commit or roll back together.

The upgrade discards the legacy external login and email verification flow tables; unfinished external sign-ins, mail verification, and linking flows must restart. Old `aster_external_recovery_*` / `aster_mfa_binding_*` cookies are no longer read. Upgrade all authentication writers before accepting the new security contract; mixed old/new writers do not establish it.

## Provider client secret storage

`external_auth_providers.sealed_client_secret` holds the provider's sealed `client_secret`; the old plaintext `client_secret` column is removed by `m20261231_000001_seal_external_auth_client_secrets`. Sealing uses Forge `SecretSealer` with the `SecretContext` `com.astercosm.drive.external-auth/client-secret/v1`, AAD `external_auth_providers:{provider_id}`, and the `auth.mfa_secret_key` master key. Create inserts the row and then writes the envelope bound to its id; update keeps, clears or replaces the envelope; admin reads return only `client_secret: "***REDACTED***"` when configured and `client_secret_configured`. Plaintext is opened only while building a driver configuration.

The migration seals every non-empty plaintext value under the migration lock and then drops the plaintext column. Without `auth.mfa_secret_key` it refuses and leaves the plaintext column in place for a retry; rows that already carry an envelope are not sealed again; the migration is irreversible (`down` refuses). After a master-key change or loss, opening an envelope fails with a configuration error naming `auth.mfa_secret_key` and the provider id, never the envelope; restore the key or have an administrator save the secret again.

Deleting a provider locks the caller's live session, re-reads the live account role in the same transaction, and only proceeds when the caller is still an administrator before running Forge's deletion (including the last-enabled-provider guard). The administrator snapshot taken by the route guard at request time is not enough to authorize deletion.

## API entry points

- Admin provider API: [`../api/admin.md#external-authentication-providers`](../api/admin.md)
- Login-side external-auth API: [`../api/auth.md#external-authentication`](../api/auth.md)
- Deployment-facing configuration guide: [External Authentication](https://drive.docs.astercosm.com/en/reference/config/external-auth/)

## Testing

Key tests cover:

- provider CRUD
- callback and identity resolution
- verified-email linking
- auto-provisioning policy checks
- email verification fallback
- password binding
- unlinking external identities
- GitHub verified-primary-email handling, mail-verification fallback for missing primary email, and `/user.email` bypass prevention
- Google fixed descriptor defaults, `sub` stability, email changes not creating new identities, and `email_verified=false` / missing / non-boolean rejection
- Microsoft fixed descriptor defaults, tenant / issuer normalization, multi-tenant issuer validation, concrete-tenant issuer exact matching, missing-email local verification flow, and default no verified-email requirement

Useful commands:

- `cargo nextest run --test auth oauth2::`
- `cargo nextest run --test auth oidc::`
- `cargo nextest run --test auth provider_boundary::`
- `cargo nextest run --lib services::auth::external::providers`
- `cargo clippy --lib --tests -- -D warnings`

Frontend provider-kind, form, summary, and stale-request tests live under:

- `frontend-panel/src/pages/admin/AdminExternalAuthPage.test.tsx`
- `frontend-panel/src/components/admin/admin-external-auth-page/*.test.tsx`

## Security boundaries

- The unified external-login callback (`/api/v1/auth/external-auth/callback`) does not check the RFC 9207 `iss` callback parameter or infer the answering provider from the callback itself. It accepts only a server-side login flow created for the login and atomically consumed with its state hash and browser binding; the provider is read from that flow. The legacy callback kept for the migration window additionally requires the URL kind/provider to match the flow.
- Providers can be configured by administrators only, so a callback answered by another configured provider is treated as a deployment configuration problem rather than cross-checked per request with RFC 9207 `iss`. Re-evaluate this boundary if non-administrators ever become able to add providers.
- This is separate from the provider's own token validation: the OIDC / Microsoft drivers still verify the ID token issuer, audience, nonce and other claims during code exchange; generic OAuth2 consumes only an access token + UserInfo (see Known limitations).

## Known limitations

- Generic OAuth2 currently has no explicit client-auth-method setting; it supports public clients and `client_secret_post`.
- Generic OAuth2 does not validate ID tokens because it consumes only access token + UserInfo.
- `groups_claim` and `avatar_url_claim` exist in the provider configuration model, but the login resolver currently persists identity, email, display name, and username snapshots only.
