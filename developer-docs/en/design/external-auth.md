# External Authentication Module

This document explains the current external-authentication implementation in the repository, not a future plan.

## What this module does

External authentication lets users sign in through external identity providers such as OpenID Connect or Generic OAuth2. The module also covers account binding, email verification fallback, auto-provisioning, and admin-side provider management.

Generic provider drivers, descriptors, the registry, OIDC / OAuth2 protocol implementations, and normalization helpers now live in `aster_forge_external_auth`. AsterDrive no longer maintains a parallel `src/external_auth/*` implementation. This repository owns provider persistence, login flows, identity binding, local-account resolution, MFA / cookie completion, email verification fallback, and audit behavior.

## Code locations

| Area | Path | Notes |
| --- | --- | --- |
| Route | `src/api/routes/auth/external_auth.rs` | Anonymous provider list, login start, callback, email verification fallback, password linking, user unbinding |
| Admin route | `src/api/routes/admin/external_auth.rs` | Provider kind list, provider CRUD, draft testing, saved provider testing |
| Service | `src/services/auth/external/` | Drive provider persistence, login flow, identity binding, account provisioning, MFA completion, and audit integration |
| Entity / repo | `crates/aster_drive_model/src/entities/external_auth_*`, `src/db/repository/external_auth_*` | Persistent provider and identity storage |
| Driver trait / descriptor / registry | `aster_forge_external_auth` | Shared provider interfaces, `default_registry()`, kind descriptors, and normalization |
| OIDC / Generic OAuth2 drivers | `aster_forge_external_auth` | Discovery, PKCE, nonce, ID token validation, token exchange, and UserInfo claim mapping |
| GitHub / QQ / Google / Microsoft drivers | `aster_forge_external_auth` | Provider-specific endpoints, claim / issuer semantics, and test support |
| Drive provider adapter | `src/services/auth/external/providers.rs` | Converts DB models to Forge provider config, handles options compatibility and secret redaction, and presents admin responses |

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

The `external_auth_providers` table has an `options` JSON text column for provider-kind-specific settings. The server reads and writes it through the strongly typed `ExternalAuthProviderOptions`; invalid stored JSON falls back to an empty config and emits a warning.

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
5. The service resolves the returned identity.
6. Depending on provider settings and account state, the user is either:
   - signed in directly
   - linked to an existing local account
   - asked to complete email verification
   - asked to bind the external identity with a local password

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

If GitHub does not return a verified primary email, the driver returns `email=None` and `email_verified=false`. The login service has a GitHub-specific boundary: when the provider enables `require_email_verified` and no verified primary email is returned, login is rejected with forbidden instead of falling back to local email verification.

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
- `require_email_verified` defaults to false

Microsoft v2 multi-tenant discovery may expose a template-like issuer, while real ID tokens come from concrete tenant issuers. The Microsoft callback exchange still uses `openidconnect` for signature, audience, nonce, and expiration validation, then applies Microsoft-specific issuer validation: concrete tenant issuers must match exactly; `common` accepts organization and personal-account tenants; `organizations` rejects the Microsoft Account tenant; `consumers` only accepts the Microsoft Account tenant `9188040d-6c67-4c5b-b112-36a304b66dad`.

Microsoft App Registration should add a Web redirect URI because AsterDrive performs the authorization-code token exchange on the backend. Do not register the callback URL under a public/native client platform and then send a Client Secret, otherwise Microsoft returns `AADSTS90023`. The Client Secret must be the generated `Value` shown when creating a secret in Azure / Entra, not the `Secret ID`; `AADSTS7000215` usually means this value was copied incorrectly.

Microsoft may omit the email claim, and the email claim should not be treated as verified by default. When the identity cannot be resolved directly, the login service continues through the existing email-verification / password-binding flow.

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
- `require_email_verified` defaults to false

When QQ callbacks do not include email, the existing missing-email path applies: existing external identity bindings may still sign in, while unbound identities enter email verification / password binding. QQ should not trigger verified-email auto-linking.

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

Current provider policy applies before returning an already bound account:

- Re-read the writer's provider after external exchange. Concurrent settings changes require a fresh login rather than mixing configurations.
- Enforce current verified-email and allowed-domain requirements for existing identities too. Missing-email existing identities remain supported where the current policy permits them. Unbound identities can still use the supported local-email recovery path, with GitHub's verified-primary-email rule preserved.
- Match identity using `identity_namespace + subject`; an email change does not create a new identity.
- Verified-email automatic association to an existing account, local-email confirmation and password association produce a pending intent. If the account requires MFA, create the permanent identity only after the second factor, together with recovery consumption and session insertion.
- New-account provisioning retains registration, email and domain rules. If an account or identity appears concurrently during new-account email recovery, fail and restart rather than silently switching to an existing-account association.

When auto-provisioning a user, the system creates a random internal password. The user can still later manage the account through normal local password reset / change flows.

The GitHub `require_email_verified` missing-email rejection lives in `login.rs`, not in the generic `resolution.rs` path. If another provider has non-substitutable external email-verification semantics, add and test that boundary explicitly.

## Browser binding, MFA and upgrade

The initial login browser proof remains HttpOnly and is stored only as a hash. Recovery issues a per-flow `aster_external_recovery_<flow hash>` cookie for the same proof, scoped to `/api/v1/auth/external-auth`, `SameSite=Lax`, runtime-controlled Secure and at most 1800 seconds. A URL flow or email token never substitutes for this proof. Open confirmation links in the initiating browser. Another browser cannot link, issue a session or consume that browser's valid recovery.

Association challenges bind the recovery flow ID and browser hash to `mfa_login_flows`. Their `aster_mfa_binding_<flow hash>` cookie is limited to authentication paths and 300 seconds; both MFA email-code send and challenge verification check it. Ordinary MFA retains its existing behavior. Abandoning MFA creates no permanent association. Completion rechecks account generation/status, current provider and email/domain scope. Identity creation, recovery and factor consumption, required security audit and session insertion commit or roll back together.

Migration `m20261107_000001_bind_external_recovery` adds nullable fields only; existing accounts, identities and files are unchanged. Old unbound recovery flows require a new external login. Existing ordinary MFA flows keep NULL fields and remain supported. Upgrade all authentication writers before accepting the new security contract; mixed old/new writers do not establish it.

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
- GitHub verified-primary-email handling and `/user.email` bypass prevention
- Google fixed descriptor defaults, `sub` stability, email changes not creating new identities, and `email_verified=false` / missing / non-boolean rejection
- Microsoft fixed descriptor defaults, tenant / issuer normalization, multi-tenant issuer validation, concrete-tenant issuer exact matching, missing-email local verification flow, and default no verified-email requirement

Useful commands:

- `cargo nextest run --test auth oauth2::`
- `cargo nextest run --test auth oidc::`
- `cargo nextest run --lib external_auth::providers::github`
- `cargo nextest run --lib external_auth::providers::google`
- `cargo nextest run --lib external_auth::providers::microsoft`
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
