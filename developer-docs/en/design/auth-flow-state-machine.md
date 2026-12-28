# Authentication Flow State-Machine Contract

This contract defines the shared lifecycle boundary for primary login, second factors, account recovery, and sessions. MFA, Passkey, external-auth, contact-verification, invitation, and session modules continue to own their typed security payloads. The shared state machine owns only identity, state, expiry, attempt budgets, single-use behavior, and concurrency rules.

## Ownership

```text
HTTP route
  -> typed auth command
  -> auth domain transition guard
  -> owning service transaction
  -> repository conditional update / cache atomic take
  -> commit
  -> cookie, redirect, mail, and audit side effects
```

- `src/services/auth/flow/` defines Drive's `AuthFlowKind`, `AuthFlowState`, commands, snapshots, and transition rules; Forge's `AccountFlows`, `ExternalFlows`, and `Sessions` own the corresponding auth stores and atomic flows.
- MFA, external-auth, local recovery, Passkey, and session services retain product guards, runtime policy checks, and side-effect ordering.
- Repositories only perform atomic conditional updates. `rows_affected == 0` or cache `take == None` is a no-result outcome that may represent conflict, replay, expiry, or cache eviction; services inspect authoritative fields and map the final state, while repositories do not choose UI behavior.
- Routes preserve the existing API envelope, cookie, and redirect contracts.

## Flow inventory

| Flow | Payload owner | Identity | Atomic advance | Terminal / cleanup |
| --- | --- | --- | --- | --- |
| Password primary | local auth service | request-local | password verification, then MFA/password-change/session result | request completion |
| MFA login | `aster_forge_auth_pending_sign_ins` | public pending sign-in id + `[__Host-]drive-pending-sign-in-<id>` cookie | lock account in transaction, consume pending sign-in, issue session | consumed/expired; Forge upkeep |
| Passkey login/registration | `auth_once_states` | database primary key (SHA-256 key) | unique insert + atomic delete CAS | consumed/expired; 300-second TTL |
| External login | `aster_forge_external_auth_login_flows` | state hash + `[__Host-]drive-external-sign-in-<suffix>` cookie | state plus browser-binding conditional consume | consumed/expired; Forge external upkeep |
| External email recovery / link | `aster_forge_external_auth_pending_flows` | pending flow token hash + browser binding | browser binding then conditional consume | consumed/expired; Forge external upkeep |
| Registration/password reset/email change | `aster_forge_auth_verification_tokens` | subject + purpose | transaction plus purpose-scoped single-use token | consumed/expired cleanup |
| Invitation | `aster_forge_auth_invitations` | invitation id | status-scoped conditional update (Forge) | accepted/expired/revoked |
| Session | `aster_forge_auth_sessions` (Drive `auth_session_extras` stores display device data) | session UUID (`sid`) | conditional refresh-JTI rotation | revoked/expired cleanup |

Identities use only database primary keys, public flow ids, or random token hashes carried in cookies. The request-local identity of a password primary is an explicit exception: it ends with the request and must not enter cross-request shared snapshots, logs, or errors. Raw tokens, provider state, browser bindings, verification codes, refresh JTIs, and their hashes never enter shared snapshots, logs, or errors.

## Transition rules

- Password primary may enter `SecondFactorPending`, `PasswordChangeRequired`, or `Authenticated`.
- Passkey and external primary flows advance through `FirstFactorPending -> Processing`, then MFA or authenticated. Local password policy does not block either factor.
- MFA advances only from `SecondFactorPending` to password-change or authenticated.
- Recovery advances through `RecoveryPending -> Processing -> Completed`.
- `Failed`, `Expired`, `Cancelled`, `Consumed`, `Completed`, and `Authenticated` are terminal.
- Revision conflicts are checked before terminal state. Except for explicit `Expire`, expiry is checked before cancel and ordinary transitions.
- Failure commands atomically increment attempts and enter `Failed` at the budget. Saturating arithmetic prevents counter wraparound.

## Policy and side effects

Protected requests query the writer for current account authorization; they can wait when the writer pool is saturated. Read-only file/folder queries still use the reader after authorization. A cached snapshot never bypasses a pending writer-side revocation decision.

`aster_forge_auth` owns JWT issuance and strict verification, refresh rotation, and bounded process coordination. Drive wraps Forge `Sessions` / `BrowserSessions` in `src/services/auth/local/session.rs`, retaining writer transactions, account policy, session extras, security audit, and error mapping. Account generations (session versions) advance atomically within the transaction; exhaustion fails and rolls back.

JWTs require `sub/sid/session_version/token_type/restriction/iat/exp/iss/aud`; only refresh credentials carry a required JTI. Existing JWT formats are rejected, so deployment requires users to sign in again. Cookie names, CSRF, and API envelopes stay unchanged. Individual session revocation immediately blocks access and refresh. Each access authorization checks the signed subject/sid against the writer for a live, unexpired session. Account generation and disabled-state checks read the writer, bypassing cached authorization.

Rotation CAS, reuse revocation, and required audit commit together; failed commits release no replacement credentials. Stale classification never grants another refresh, and UA/IP matching is not device authentication. The store rechecks the credential deadline after acquiring database locks. JWT, WOPI, storage-event SSE and administrator checks all read current writer state. The old auth snapshot cache and its invalidation API have been removed; old cache keys cannot restore authorization. User-session issuance uses one explicit connection-aware API, including restricted MFA completion in the flow transaction. HTTP shutdown closes refresh coordination before draining requests and lets started transactions finish.

- Every cross-request advance rereads runtime auth policy. A UI snapshot captured at flow creation is not authorization evidence.
- Password-first MFA rechecks password-login policy during exchange; external-first MFA is unaffected by that switch.
- The session row is persisted in a transaction before the route emits cookies. Transaction failure emits no session cookie.
- Mail outbox, audit, and cache invalidation have an explicit pre-commit or post-commit position. Failures are not silently discarded.
- Frontend `AuthUiFlow` is the single frontend/UI projection of backend state. The URL adapter restores only an expiring flow reference and bounds TTL, methods, and local return paths.
- A generation-aware coordinator combines auth check and provider loading. An older generation, unmounted promise, or slower response never updates the active page.

## Concurrent MFA budgets and logout races

MFA verification follows Forge's fixed lock order (account → flow → mfa → cooldown → token → identity) to lock the account and pending sign-in before reading consumption state and expiry. PostgreSQL/MySQL use a locking read; SQLite acquires writer admission with a same-value update before transactional snapshot reads. The clock is refreshed after waiting. Every verification first spends one attempt from an account-level GCRA budget (`com.astercosm.drive.mfa-login` / `com.astercosm.drive.mfa-sensitive`, thresholds from `[rate_limit].auth`, default 1 per 2 seconds, burst 5); successful verification also spends an attempt and there is no per-flow reset. An exhausted budget returns 429 with `Retry-After` without touching factors or recovery codes. Expensive recovery/email hash preparation can precede the transaction but grants no admission. Factor consumption, flow consumption and session creation commit or roll back together. There is no fixed per-flow wrong-attempt limit.

Logout revokes the strictly verified subject/sid, including a refresh credential superseded by rotation. It affects one session and preserves other devices. The revocation update and rotation CAS fence the same row, so neither database ordering leaves usable rotated credentials. Writer failure returns an error instead of reporting successful logout.

The browser immediately clears local state and publishes a credential-free lifecycle marker, blocks new refresh work, waits for an existing refresh response, then sends logout. Refresh and logout share Web Locks; older browsers retain the heartbeat lease fallback, with server revocation remaining authoritative when a lease expires. A peer refresh success never substitutes for the logout request. Cross-tab lifecycle markers fence old callbacks, and a new local login waits for pending logout cookie clearing.

External association follows the [external-auth contract](./external-auth.md): recovery and pending-association MFA retain browser proofs, and permanent identity changes commit only after full authentication.

## Test matrix

- Domain: every allowed transition, cross-context rejection, terminal replay, revision conflict, attempt boundaries, saturation, and expiry/cancel ordering.
- Repository/integration: single conditional consume, concurrent loser, no session on failure, runtime policy changes, and expired cleanup.
- Passkey once-state: `auth_once_states` unique key, single-consume CAS, TTL, and registration/login kind isolation.
- Frontend: one top-level flow, URL recovery precedence, partial provider failure, stale generations, hostile return paths, TTL limits, unknown/duplicate methods, and query cleanup.

## Schema boundary

The typed tables already retain their security payload and authoritative lifecycle through `consumed_at`, `expires_at`, attempt counts, or status. Shared snapshots derive from those fields instead of creating a second `state` column. A typed table gains a revision only when a real multi-request CAS cannot be represented by its existing conditional fields. There is no universal auth JSON table.
