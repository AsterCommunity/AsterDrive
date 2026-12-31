---
description: "AsterDrive registration, login and SSO administration: public registration switch, email allow/blocklists, email-code MFA policy, Passkey switch, external auth onboarding order, account binding policies, and pre-launch validation."
title: "Registration, Login and SSO"
---

:::tip[What this page covers]
The login system from the administrator's perspective: who may register, MFA and Passkey policy, and how to connect external identity providers.
For how users bind MFA / Passkeys / external identities themselves, see [Account and Security](/en/using/account-security/); for the static secret fields in `config.toml`, see [Login and Sessions](/en/reference/config/auth/).
:::

## Public Registration Switch

```text
Admin -> System Settings -> User Management -> Allow Public Registration
```

After turning it off:

- External visitors can no longer create accounts from the login page
- The first-admin initialization flow still exists
- Users created manually by an administrator in the console still work

### Local Account Email Allowlist / Blocklist

If the site should only allow company email registration, or block disposable email providers, configure:

```text
Admin -> System Settings -> User Management -> Registration and Login -> Local Account Email Allowlist
Admin -> System Settings -> User Management -> Registration and Login -> Local Account Email Blocklist
```

These two lists only apply to **local accounts**: the email entered during public registration, and the local email a user re-binds under `Settings -> Security`. They do not restrict external identities returned by third-party SSO; email domain restrictions for external auth are configured per provider under `Admin -> External Auth`.

Entries can be full emails or exact domains:

```text
alice@example.com
example.com
@example.com
```

`example.com` and `@example.com` are equivalent, matching only `user@example.com`, not `user@sub.example.com`. Internationalized domains must be written in punycode form.

Rule order:

- Blocklist wins over allowlist
- An empty allowlist means no allowlist restriction
- An empty blocklist means no extra blocking
- With both lists empty, any valid email can be used for local registration and local email re-binding

## Email-Code MFA Policy

Administrators can enable email-code MFA in the console:

```text
Admin -> System Settings -> Auth and Cookies -> Require Email-Code MFA
```

Once enabled, users with a verified email can complete second-factor verification with an 8-digit email code after passing password or external identity. This feature depends on a fully working mail delivery configuration; the SMTP host and sender address must not be empty, and the SMTP username and password must be filled in together or left empty together.

Default rules:

- Email codes are valid for `10` minutes by default, but never longer than the remaining time of the current MFA login flow
- The same user cannot resend within `60` seconds by default
- With `Require Email-Code MFA` enabled and complete mail delivery, verified-email users without TOTP use email codes as their second factor after password or external identity verification
- Users with TOTP enabled are offered only TOTP and recovery codes by default; email codes are offered and accepted only when `Allow TOTP Email Fallback` is also enabled

:::caution[Email codes rely on mailbox security]
Email codes depend on the security of the user's mailbox. Before enabling them, confirm every user who can sign in controls their own mailbox.
:::

When a user loses both the authenticator and all recovery codes, an administrator resets MFA under `Admin -> Users -> User Detail -> Security Actions -> Reset MFA`; see [Users and Teams](/en/admin/users-teams/#resetting-mfa).

## Passkey Switch

Administrators can temporarily disable the Passkey login entry:

```text
Admin -> System Settings -> User Management -> Registration and Login -> Allow Passkey Login
```

After disabling, users can no longer sign in with registered Passkeys, but existing Passkeys are not deleted. Re-enabling restores them.

Production deployments must first set `Admin -> System Settings -> Site -> Public Site URL` correctly and use HTTPS; local `localhost` / `127.0.0.1` debugging is the exception. Browsers usually expose full Passkey capability only in secure contexts.

## Password Login Switch

Administrators can disable local username/password sign-in while keeping external identity providers and Passkey sign-in available:

```text
Admin -> System Settings -> User Management -> Registration & Login -> Allow password sign-in
```

When disabled, the login page hides all public local-password entry points, and the backend rejects password login, public registration, activation resend, password invitation acceptance, and password reset. Initial setup, administrator password assignment, and authenticated password changes remain available; existing accounts, password hashes, and sessions are not deleted. The backend rejects saving a configuration that disables both password and Passkey login unless at least one external provider is enabled, and protects that last provider from being disabled or deleted.

## External Auth Onboarding Order

The admin entry is `Admin -> External Auth`. Six provider types are currently supported:

| Type | Best for |
| --- | --- |
| `oidc` / OpenID Connect | Standard OIDC identity providers; the preferred choice |
| `generic_oauth2` / Generic OAuth2 | Providers with only an OAuth2 authorization-code + UserInfo interface, or requiring manually entered endpoints |
| `github` | GitHub OAuth App sign-in |
| `qq` | QQ Connect website sign-in |
| `google` | Google OIDC sign-in |
| `microsoft` | Microsoft Entra ID / Microsoft Account OIDC sign-in |

Recommended onboarding order:

1. Set `Admin -> System Settings -> Site -> Public Site URL` to the real external access address
2. Confirm the reverse proxy already handles HTTPS, Host, real client IPs, and large request bodies
3. Create the application on the identity provider side and prepare the Client ID (plus Client Secret for a confidential client)
4. Create the provider under `Admin -> External Auth`, then copy the current callback URI returned by AsterDrive
5. Register both the unified and legacy URIs on the identity provider side; switch the provider mode only after the unified URI is confirmed
6. Decide the account binding policies (next section)
7. Run the full path once with a real account: login, binding, MFA, and email verification

:::caution[Set the public site URL first]
External auth redirect URIs depend on `Public Site URL`. New providers use `/api/v1/auth/external-auth/callback` by default. When upgrading an existing provider, register both the unified URI and its currently displayed legacy URI with the identity provider, then explicitly switch the callback mode on the provider detail page. Legacy compatibility will be removed in 1.0.0. If you change the public site URL, update both registered URIs.
:::

## Account Binding Policies

AsterDrive does not treat email as the sole identity source. External identities match existing bindings first by `identity_namespace + subject`.

Current effective sign-in policy:

| Policy | Default | Description |
| --- | --- | --- |
| Auto-create local users | Off | On: create the local account immediately once the provider proves the email; Off: verify the email by mail first, then create. Both still honor the public registration switch and allowed email domains; without mail delivery Off acts as immediate for a vouched address |

The actual flow is decided by Forge:

- A linked external identity matches `identity_namespace + subject` directly; configured allowed email domains also reject sign-in for linked identities
- For a new identity whose email is not proven by the provider (missing, unverified, or a provider without verification semantics), the mail verification flow is always used; it is refused when mail or public registration is unavailable
- When the provider-reported email already belongs to a local account, the user must sign in to that account and confirm linking manually; there is no automatic email binding
- When the provider proves the email and no local account uses it, `Auto-create local users` decides immediate creation or creation after mail verification; without mail delivery a vouched address is created immediately even when the switch is off, while an unvouched address fails with `mail.not_configured`

QQ returns no email, Microsoft does not treat `email` as a verified primary email, and GitHub primary-email verification details live in [External Authentication](/en/reference/config/external-auth/).

Accounts auto-created by an external provider have no local password. AsterDrive leaves them passwordless by default, so the external provider is the way to sign in; the user can optionally set a first local password under `Settings -> Security` without entering a current password. The `Require first password for external accounts` switch under `Admin -> System Settings -> User Management -> Registration & Login` (default off) makes newly created external accounts set a local password at their first sign-in; accounts created earlier stay passwordless unless an administrator requires a password change.

If an external identity cannot sign in directly, the user either signs in and binds an existing account, or continues through email verification. The link page is under `Settings -> Security -> External Identities`; email verification depends on the external-login verification mail template under `Admin -> System Settings -> Mail Delivery`; see [Mail Delivery](/en/admin/mail/).

Deleting a provider deletes its external identity bindings, but does not delete existing local users; the service rechecks the caller's live administrator role inside the transaction that locks the session. Provider Client Secrets are stored encrypted with `auth.mfa_secret_key`; preserve that key in backups. Users view and unbind their own external identities under `Settings -> Security -> External Identities`.

## Pre-launch Validation

- The test button on save only checks provider endpoint configuration and discovery / endpoint reachability; it does not complete a real authorization-code login for you
- Before going live, run once with a real account: login, account creation, linking an existing account, MFA second factor, email verification
- Per-provider field descriptions, default scopes, claim mapping, and common errors (including the Microsoft `AADSTS` family) are in [External Authentication](/en/reference/config/external-auth/)

## Features That Depend on Mail

These features do not work without mail:

- Activation mail after public registration
- Password reset on the login page
- Email re-bind confirmation mail under `Settings -> Security`
- Email verification when external auth cannot match a local account directly
- Email-code MFA
- Admin-created user invitations (invitations are sent by mail only)

:::caution[Set up mail before opening registration]
Do it in the wrong order and new accounts get created but never receive activation mail — stuck at "waiting for activation". For the configuration order, see [Mail Delivery](/en/admin/mail/).
:::
