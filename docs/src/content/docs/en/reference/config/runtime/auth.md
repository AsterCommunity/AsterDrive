---
description: "The Authentication and Cookies group of System Settings: token and link lifetimes, cooldowns, email-code MFA, and other authentication settings."
title: "Authentication and Cookies"
---

Entry point: `Admin -> System Settings -> Authentication and Cookies`. For other groups and when changes take effect, see [System Settings](/en/reference/config/runtime/).

This group decides browser login behavior and session safety. Cookie `Secure` attributes are not a system setting: login/session cookies and share password verification cookies follow the request origin (HTTPS/HTTP, or the public site origin matching the request host) automatically, with no switch.

- **`Access Token TTL`, `Refresh Token TTL`** - Control how long login state is maintained.
- **`Registration Activation Link TTL`**
- **`Email Address Change Link TTL`**
- **`Password Reset Link TTL`**
- **`User Invitation Link TTL`** (`auth_user_invitation_ttl_secs`) - admin-created user invitation link lifetime, default 72 hours
- **`Verification Email Resend Cooldown`**
- **`Password Reset Request Cooldown`**
- **`Require Email Code MFA`** - Requires working mail delivery. Verified-email users without TOTP complete second-factor verification with an 8-digit email code after password or external identity login; users with TOTP enabled see and can use email codes only when `Allow TOTP Email Fallback` is also enabled.
- **`Allow TOTP Email Fallback`** - Controls whether accounts with TOTP enabled may use email codes as an additional second factor; when off, TOTP accounts are offered only TOTP and recovery codes.
- **`Email Login Code TTL`** - Default is `10` minutes; actual validity never exceeds the remaining lifetime of the current MFA login flow.
- **`Email Login Code Resend Cooldown`** - Default is `60` seconds.

For normal deployments, you usually only need to confirm link TTLs and sign-in methods match your site policy.

:::caution[Email codes depend on mail security]
Email-code MFA is useful only when SMTP delivery is reliable and user email addresses are verified. Before enabling it, send a test mail under `Mail Delivery` and confirm the `Login Email Code` template matches your site's wording.
:::

## Admin Content Access

`admin_workspace_content_access_enabled` defaults to `false`. When enabled, administrators must still provide an access reason and establish a short-lived context limited to one personal or team space before browsing directories or initializing current/historical version downloads. Access and download initialization use mandatory audit, unaffected by the regular audit switch.

Disabling the switch rejects subsequent Drive content requests and new download initialization; storage presigned URLs already delivered by init continue to work until their signature expires. See [Users and Teams](/en/admin/users-teams/#read-only-access-to-user-or-team-files) for entry points and boundaries.
