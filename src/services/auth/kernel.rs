//! Drive's shared account kernel over Forge's auth stores: the account table, sessions, the
//! password verifier with its login backoff, the MFA store and its attempt budgets, the account
//! flows with Drive's hooks, the external sign-in flows, and the browser session transport.
//!
//! Built once at startup from the migrated database's verified schema; tests build the same
//! kernel over their in-memory database. The flows' deferred mail worker is handed out once by
//! [`AccountKernel::connect`] and runs as the process's `account_flows` component.
//!
//! Drive's pre-Forge TOTP factors are imported into Forge's tables by the adoption migration
//! (`m20261227_000006_import_totp_factors`); its legacy recovery codes stay valid through
//! Forge's `LegacyRecoveryCodes` hook until 1.0.

use std::sync::{Arc, OnceLock, Weak};

use aster_forge_audit::AuditLogStore;
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::accounts::lifecycle::PasswordChangeDue;
use aster_forge_auth::browser::BrowserSessions;
use aster_forge_auth::cookies::CookiePrefix;
use aster_forge_auth::credentials::{
    AttemptBucket, CredentialVerifier, DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
    DEFAULT_LOGIN_BACKOFF_MAX_DELAY, DEFAULT_LOGIN_BACKOFF_THRESHOLD, DEFAULT_LOGIN_BACKOFF_WINDOW,
    LoginBackoff, LoginBackoffPolicy,
};
use aster_forge_auth::external::sign_in::{ExternalFlows, ExternalStores};
use aster_forge_auth::external::store::ExternalIdentityStore;
use aster_forge_auth::flows::{
    AccountFlows, DeferredMailWorker, EmailCodePolicy, FlowPolicy, FlowStores, LinkAllowances,
    MailPolicies, MailPolicy, PasswordSignIn, SecondFactors,
};
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore};
use aster_forge_auth::sessions::{SessionTokens, Sessions};
use aster_forge_auth::tokens::{
    AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtVerifier, TokenLifetime, TokenLifetimes,
};
use aster_forge_auth::verification::{
    Allowance, CodeAttempts, CodeDigits, CodePolicy, CooldownKey, CooldownPeriod, Lifetime,
    TokenKeys,
};
use aster_forge_cache::{CacheBackend, GcraFallback, GcraLimitConfig, GcraLimiter};
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, TableSpec, verify};
use aster_forge_mail::MailOutboxStore;
use aster_forge_tasks::{TaskQueue, TaskWakeup};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;
use aster_forge_validation::identity::username::UsernamePolicy;

use crate::config::{MasterKeySetting, RateLimitConfig, RuntimeConfig};
use crate::errors::{AsterError, Result};
use crate::services::auth::account_runtime::AccountRuntimeHooks;
use crate::services::auth::hooks::DriveAccountHooks;

mod schema;

/// Drive's one username policy: 4 to 16 ASCII letters, digits, `-` and `_`.
pub const USERNAME_POLICY: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;
/// The prefix of Drive's session cookies (`[__Host-]drive-access`, `-refresh`, `-csrf`).
pub const COOKIE_PREFIX: &str = "drive";
/// The login backoff's cache namespace.
const LOGIN_BACKOFF: ReverseDns = ReverseDns::new("com.astercosm.drive.login-backoff");
/// The second-factor attempt budget scopes: login and sensitive actions.
const MFA_LOGIN_BUDGET: ReverseDns = ReverseDns::new("com.astercosm.drive.mfa-login");
const MFA_SENSITIVE_BUDGET: ReverseDns = ReverseDns::new("com.astercosm.drive.mfa-sensitive");
/// Drive's token signing domain; tokens issued by earlier releases do not verify under it (their
/// sessions ended in the account import).
pub const JWT_ISSUER: &str = "aster_drive";
/// Drive's token audience.
pub const JWT_AUDIENCE: &str = "aster_drive";
/// How often a taken-address notice may be mailed per address.
const ADDRESS_TAKEN_NOTICE_PERIOD: CooldownPeriod = CooldownPeriod::secs::<3_600>();

/// Drive's account flows with its hooks.
pub type Flows = AccountFlows<DriveAccountHooks>;
/// Forge's external sign-in flows over [`Flows`].
pub type External = ExternalFlows<DriveAccountHooks>;
/// The flows' one deferred mail worker.
pub type FlowWorker = DeferredMailWorker<DriveAccountHooks>;

/// The account kernel's stores and handles, cheap to clone.
#[derive(Clone)]
pub struct AccountKernel {
    accounts: AccountStore,
    sessions: Sessions,
    credentials: CredentialVerifier<UsernamePolicy>,
    webdav_credentials: CredentialVerifier<crate::webdav::auth::WebdavAccounts>,
    mfa: MfaStore,
    mfa_login_budget: SecondFactorBudgetHandle,
    mfa_sensitive_budget: SecondFactorBudgetHandle,
    flows: Flows,
    external: External,
    external_stores: ExternalStores,
    identities: ExternalIdentityStore,
    cookie_prefix: CookiePrefix,
    verifier: JwtVerifier,
    /// The hooks' live runtime handles; replaceable by the product once its
    /// full state is assembled (tests build the kernel before the state).
    hooks_runtime: Arc<parking_lot::RwLock<Arc<AccountRuntimeHooks>>>,
}

/// The second-factor budget handle (Forge's type is public; aliased to keep imports local).
type SecondFactorBudgetHandle = aster_forge_auth::mfa::SecondFactorBudget;

impl std::fmt::Debug for AccountKernel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountKernel")
            .field("flows", &self.flows)
            .field("external", &self.external)
            .finish_non_exhaustive()
    }
}

/// What [`AccountKernel::connect`] reads besides the database.
pub struct AccountKernelInputs<'a> {
    /// The writer database the migration schema was verified on.
    pub db: &'a sea_orm::DatabaseConnection,
    /// The process's live runtime configuration.
    pub runtime_config: Arc<RuntimeConfig>,
    /// The static startup configuration (JWT key, master key, rate limits).
    pub config: &'a crate::config::Config,
    /// The process's cache backend (login backoff and attempt budgets).
    pub cache: Arc<dyn CacheBackend>,
    /// Forge's audit log store, connected from the same verified migration set.
    pub audit_store: &'a AuditLogStore,
    /// The mail outbox dispatcher's wakeup.
    pub mail_wakeup: TaskWakeup,
    /// The product task queue (account purge tasks).
    pub tasks: TaskQueue,
    /// The process's runtime id (mail outbox rows).
    pub runtime_id: RuntimeId,
    /// The process's clock, shared with every Forge store.
    pub clock: Clock,
    /// The process's time source, the clock's.
    pub time_source: Arc<dyn TimeSource>,
    /// The process's one GCRA limiter, when already built by the caller; `None` builds one here.
    pub rate_limiter: Option<&'a GcraLimiter>,
    /// Drive's runtime handles for the account hooks (administrator guard and purge effects).
    pub hooks_runtime: AccountRuntimeHooks,
}

impl AccountKernel {
    /// Connects every Forge auth store from a verified schema and builds the account flows and
    /// their worker.
    ///
    /// # Errors
    ///
    /// A configuration error naming what refused to start: an invalid key, prefix, policy or
    /// schema gap, or a store's connect error.
    pub async fn connect(inputs: AccountKernelInputs<'_>) -> Result<(Arc<Self>, FlowWorker)> {
        let AccountKernelInputs {
            db,
            runtime_config,
            config,
            cache,
            audit_store,
            mail_wakeup,
            tasks,
            runtime_id,
            clock,
            time_source,
            rate_limiter,
            hooks_runtime,
        } = inputs;
        let ready = verify_auth_schema(db, clock.clone()).await?;
        let master_key = config
            .auth
            .envelope_master_key(MasterKeySetting::Master)
            .clone();
        let domain = JwtDomain::new(JWT_ISSUER, JWT_AUDIENCE).map_err(|error| {
            AsterError::config_error(format!("token domain is invalid: {error}"))
        })?;
        let key = JwtKey::hmac(config.auth.jwt_secret.as_bytes()).map_err(|error| {
            AsterError::config_error(format!("auth.jwt_secret cannot sign tokens: {error}"))
        })?;
        let verifier = JwtVerifier::new(
            key,
            domain,
            JwtLeeway::secs::<0>(),
            Arc::clone(&time_source),
        );
        let token_verifier = verifier.clone();
        let tokens = SessionTokens::new(verifier).map_err(|error| {
            AsterError::config_error(format!("auth.jwt_secret is too small: {error}"))
        })?;
        let sessions = Sessions::connect(&ready, tokens).await.map_err(|error| {
            AsterError::config_error(format!("the session store refused to start: {error}"))
        })?;
        let accounts = AccountStore::connect(&ready, ()).map_err(|error| {
            AsterError::config_error(format!("the account store refused to start: {error}"))
        })?;
        let identities = ExternalIdentityStore::connect(&ready, ()).map_err(|error| {
            AsterError::config_error(format!(
                "the external identity store refused to start: {error}"
            ))
        })?;
        let mfa = MfaStore::connect(&ready, MfaSecretKeys::new(master_key.clone()))
            .map_err(|error| {
                AsterError::config_error(format!("the MFA store refused to start: {error}"))
            })?
            .with_legacy_recovery_codes(
                crate::services::auth::mfa::legacy_recovery::DriveLegacyRecoveryCodes::new(
                    Arc::clone(&runtime_config),
                    clock.clone(),
                ),
            );
        let limiter = match rate_limiter {
            Some(limiter) => limiter.clone(),
            None => GcraLimiter::new(
                Arc::clone(&cache),
                config.rate_limit.redis_eviction,
                Arc::clone(&time_source),
            )
            .await
            .map_err(|error| {
                AsterError::config_error(format!("the shared rate limiter cannot start: {error}"))
            })?,
        };
        let backoff = login_backoff(&config.rate_limit, &cache, &limiter, &time_source)?;
        let credentials = CredentialVerifier::new(
            runtime_config.password_hash_runtime().clone(),
            backoff.clone(),
            USERNAME_POLICY,
        )
        .await
        .map_err(|error| {
            AsterError::config_error(format!("the password verifier refused to start: {error}"))
        })?;
        let webdav_credentials = CredentialVerifier::new(
            runtime_config.password_hash_runtime().clone(),
            backoff,
            crate::webdav::auth::WebdavAccounts,
        )
        .await
        .map_err(|error| {
            AsterError::config_error(format!(
                "the WebDAV credential verifier refused to start: {error}"
            ))
        })?;
        let second_factor_limit = second_factor_limit(&config.rate_limit)?;
        let mfa_login_budget = SecondFactorBudgetHandle::new(
            limiter.clone(),
            second_factor_limit,
            MFA_LOGIN_BUDGET,
            GcraFallback::Local,
        );
        let mfa_sensitive_budget = SecondFactorBudgetHandle::new(
            limiter,
            second_factor_limit,
            MFA_SENSITIVE_BUDGET,
            GcraFallback::Local,
        );
        let flow_stores = FlowStores::connect(
            &ready,
            TokenKeys::derive(&master_key),
            CooldownKey::derive(&master_key),
            runtime_id,
            audit_store,
            SecondFactors::Mfa(mfa.clone()),
        )
        .map_err(|error| {
            AsterError::config_error(format!("the account flows refused to start: {error}"))
        })?;
        let kernel_slot: Arc<OnceLock<Weak<Self>>> = Arc::new(OnceLock::new());
        let hooks_runtime = Arc::new(parking_lot::RwLock::new(Arc::new(hooks_runtime)));
        let hooks = DriveAccountHooks::new(Arc::clone(&hooks_runtime), Arc::clone(&kernel_slot));
        let policy = flow_policy(&runtime_config)?;
        let (flows, worker) = AccountFlows::new(
            flow_stores,
            credentials.clone(),
            hooks,
            policy,
            mail_wakeup,
            tasks,
        );
        let external_stores = ExternalStores::connect(&ready).map_err(|error| {
            AsterError::config_error(format!("the external sign-in refused to start: {error}"))
        })?;
        let external = ExternalFlows::new(external_stores.clone(), flows.clone());
        let cookie_prefix = CookiePrefix::new(COOKIE_PREFIX).map_err(|error| {
            AsterError::config_error(format!("the cookie prefix is invalid: {error}"))
        })?;
        let kernel = Arc::new(Self {
            accounts,
            sessions,
            credentials,
            webdav_credentials,
            mfa,
            mfa_login_budget,
            mfa_sensitive_budget,
            flows,
            external,
            external_stores,
            identities,
            cookie_prefix,
            verifier: token_verifier,
            hooks_runtime,
        });
        kernel_slot.set(Arc::downgrade(&kernel)).map_err(|_| {
            AsterError::internal_error("account kernel weak self was already installed")
        })?;
        Ok((kernel, worker))
    }

    /// Replaces the hooks' runtime handles with ones captured from the
    /// assembled primary state.
    pub(crate) fn install_hooks_runtime(&self, runtime: AccountRuntimeHooks) {
        *self.hooks_runtime.write() = Arc::new(runtime);
    }

    /// The account table.
    #[must_use]
    pub const fn accounts(&self) -> &AccountStore {
        &self.accounts
    }

    /// The sessions.
    #[must_use]
    pub const fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// The password verifier with its login backoff.
    #[must_use]
    pub const fn credentials(&self) -> &CredentialVerifier<UsernamePolicy> {
        &self.credentials
    }

    /// The WebDAV credential verifier (exact account names, its own product admission).
    #[must_use]
    pub const fn webdav_credentials(
        &self,
    ) -> &CredentialVerifier<crate::webdav::auth::WebdavAccounts> {
        &self.webdav_credentials
    }

    /// The MFA store.
    #[must_use]
    pub const fn mfa(&self) -> &MfaStore {
        &self.mfa
    }

    /// The second-factor attempt budget (login and confirmations).
    #[must_use]
    pub const fn mfa_login_budget(&self) -> &SecondFactorBudgetHandle {
        &self.mfa_login_budget
    }

    /// The second-factor attempt budget for sensitive actions.
    #[must_use]
    pub const fn mfa_sensitive_budget(&self) -> &SecondFactorBudgetHandle {
        &self.mfa_sensitive_budget
    }

    /// The account flows with Drive's hooks.
    #[must_use]
    pub const fn flows(&self) -> &Flows {
        &self.flows
    }

    /// The external sign-in flows.
    #[must_use]
    pub const fn external(&self) -> &External {
        &self.external
    }

    /// The external sign-in's stores, for expired-flow upkeep.
    #[must_use]
    pub const fn external_stores(&self) -> &ExternalStores {
        &self.external_stores
    }

    /// The linked external identity store.
    #[must_use]
    pub const fn identities(&self) -> &ExternalIdentityStore {
        &self.identities
    }

    /// The browser session transport over [`Self::sessions`], built per request with the current
    /// public origins.
    #[must_use]
    pub fn browser(&self, runtime_config: &RuntimeConfig) -> BrowserSessions {
        BrowserSessions::new(
            self.sessions.clone(),
            crate::config::site_url::public_site_origins(runtime_config),
            self.cookie_prefix,
        )
    }

    /// The verified claims of an access token, or `None` when it does not verify.
    #[must_use]
    pub fn access_token_claims(
        &self,
        token: &str,
    ) -> Option<aster_forge_auth::tokens::TokenClaims> {
        self.verifier
            .verify(token, AuthTokenType::Access)
            .ok()
            .map(|verified| verified.into_claims())
    }

    /// Refreshes the flows' policy after a runtime configuration change; a stored value that no
    /// longer parses keeps the previous policy with a warning.
    pub fn refresh_flow_policy(&self, runtime_config: &RuntimeConfig) {
        match flow_policy(runtime_config) {
            Ok(policy) => self.flows.set_policy(policy),
            Err(error) => tracing::warn!(
                %error,
                "the account flow settings no longer parse; keeping the previous flow policy"
            ),
        }
    }
}

/// The login backoff over the shared cache, or disabled when the auth rate-limit tier is off.
fn login_backoff(
    rate_limit: &RateLimitConfig,
    cache: &Arc<dyn CacheBackend>,
    limiter: &GcraLimiter,
    time_source: &Arc<dyn TimeSource>,
) -> Result<LoginBackoff> {
    if !rate_limit.auth.enabled {
        return Ok(LoginBackoff::disabled());
    }
    let bucket = GcraLimitConfig::new(
        rate_limit.auth.seconds_per_request,
        rate_limit.auth.burst_size,
    )
    .map_err(|error| AsterError::config_error(format!("rate_limit.auth: {error}")))?;
    let policy = LoginBackoffPolicy::new(
        DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        DEFAULT_LOGIN_BACKOFF_WINDOW,
        DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        AttemptBucket {
            limit: bucket,
            fallback: GcraFallback::Local,
        },
    )
    .map_err(|error| {
        AsterError::config_error(format!("the login backoff policy is invalid: {error}"))
    })?;
    Ok(LoginBackoff::new(
        Arc::clone(cache),
        limiter.clone(),
        LOGIN_BACKOFF,
        policy,
        Arc::clone(time_source),
    ))
}

/// The GCRA limit of the second-factor attempt budgets (the configured auth tier).
fn second_factor_limit(rate_limit: &RateLimitConfig) -> Result<GcraLimitConfig> {
    GcraLimitConfig::new(
        rate_limit.auth.seconds_per_request,
        rate_limit.auth.burst_size,
    )
    .map_err(|error| AsterError::config_error(format!("rate_limit.auth: {error}")))
}

/// The token lifetimes stored now, read at each issue so a TTL change applies to the next pair.
pub fn token_lifetimes(runtime_config: &RuntimeConfig) -> Result<TokenLifetimes> {
    let policy =
        crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(runtime_config);
    let lifetime = |name: &str, secs: u64| -> Result<TokenLifetime> {
        TokenLifetime::try_from(secs)
            .map_err(|error| AsterError::config_error(format!("{name}: {error}")))
    };
    Ok(TokenLifetimes {
        access: lifetime("auth_access_token_ttl_secs", policy.access_token_ttl_secs)?,
        refresh: lifetime("auth_refresh_token_ttl_secs", policy.refresh_token_ttl_secs)?,
    })
}

/// A configured seconds value as a bounded Forge duration.
fn setting_secs<T: aster_forge_utils::setting::DurationBounds>(
    name: &str,
    secs: u64,
) -> Result<aster_forge_utils::setting::Bounded<T>> {
    aster_forge_utils::setting::Bounded::<T>::try_from(secs)
        .map_err(|error| AsterError::config_error(format!("{name}: {error}")))
}

/// A configured cooldown as a one-per-period allowance.
fn allowance(name: &str, secs: u64) -> Result<Allowance> {
    let period: CooldownPeriod = setting_secs(name, secs)?;
    Ok(Allowance::one_per(period))
}

/// The account flows' policy from Drive's live runtime settings.
///
/// # Errors
///
/// A configuration error naming the stored setting that does not parse.
pub fn flow_policy(runtime_config: &RuntimeConfig) -> Result<FlowPolicy> {
    let auth = crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(runtime_config);
    flow_policy_with_password_sign_in(runtime_config, auth.password_login_enabled)
}

/// The account flows' policy with the password sign-in switch overridden (setup keeps the
/// initial administrator creation available while public password sign-in is off).
pub(crate) fn flow_policy_with_password_sign_in(
    runtime_config: &RuntimeConfig,
    password_login_enabled: bool,
) -> Result<FlowPolicy> {
    let contact =
        crate::config::auth_runtime::RuntimeContactVerificationPolicy::from_runtime_config(
            runtime_config,
        );
    let email_codes_policy =
        crate::config::auth_runtime::RuntimeEmailCodeLoginPolicy::from_runtime_config(
            runtime_config,
        );
    let mail = |ttl_key: &str,
                ttl_secs: u64,
                cooldown_key: &str,
                cooldown_secs: u64|
     -> Result<MailPolicy> {
        let lifetime = Lifetime::new(setting_secs::<
            aster_forge_auth::verification::TokenTtlBounds,
        >(ttl_key, ttl_secs)?);
        let links = allowance(cooldown_key, cooldown_secs)?;
        Ok(MailPolicy::new(
            lifetime,
            LinkAllowances::new(links.clone(), links),
        ))
    };
    let activation_allowance = allowance(
        "auth_contact_verification_resend_cooldown_secs",
        contact.resend_cooldown_secs,
    )?;
    let address_taken_notice_allowance = Allowance::one_per(ADDRESS_TAKEN_NOTICE_PERIOD);
    let registration_window = setting_secs::<aster_forge_auth::flows::RegistrationWindowBounds>(
        "auth_register_activation_ttl_secs",
        contact.register_activation_ttl_secs,
    )?;
    let invitation_lifetime = setting_secs::<aster_forge_auth::verification::TokenTtlBounds>(
        "auth_user_invitation_ttl_secs",
        crate::config::auth_runtime::user_invitation_ttl_secs(runtime_config),
    )?;
    let code_policy = CodePolicy::new(
        CodeDigits::new::<8>(),
        CodeAttempts::new::<5>(),
        Lifetime::new(setting_secs::<
            aster_forge_auth::verification::TokenTtlBounds,
        >(
            "auth_email_code_login_ttl_secs",
            email_codes_policy.ttl_secs,
        )?),
    );
    let email_code_allowance = allowance(
        "auth_email_code_login_resend_cooldown_secs",
        email_codes_policy.resend_cooldown_secs,
    )?;
    let email_codes = EmailCodePolicy::new(code_policy, email_code_allowance);
    let password_sign_in = if password_login_enabled {
        PasswordSignIn::Enabled
    } else {
        PasswordSignIn::Disabled
    };
    let external_first_required =
        crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(runtime_config)
            .external_first_password_required;
    Ok(FlowPolicy::new(
        USERNAME_POLICY,
        password_sign_in,
        MailPolicies {
            password_reset: mail(
                "auth_password_reset_ttl_secs",
                contact.password_reset_ttl_secs,
                "auth_password_reset_request_cooldown_secs",
                contact.password_reset_request_cooldown_secs,
            )?,
            activation: LinkAllowances::new(activation_allowance.clone(), activation_allowance),
            email_change: mail(
                "auth_contact_change_ttl_secs",
                contact.contact_change_ttl_secs,
                "auth_contact_verification_resend_cooldown_secs",
                contact.resend_cooldown_secs,
            )?,
        },
        email_codes,
        address_taken_notice_allowance,
        crate::config::site_url::public_site_origins(runtime_config),
    )
    .with_registration_window(registration_window)
    .with_invitation_lifetime(invitation_lifetime)
    .with_external_password_change(if external_first_required {
        PasswordChangeDue::Required
    } else {
        PasswordChangeDue::Waived
    }))
}

/// Verifies every Forge auth table once for the process's account kernel.
async fn verify_auth_schema(db: &sea_orm::DatabaseConnection, clock: Clock) -> Result<ForgeReady> {
    let mut tables: Vec<TableSpec> = Vec::new();
    tables.extend(AccountStore::tables());
    tables.extend(MfaStore::tables());
    tables.extend(aster_forge_auth::verification::CooldownStore::tables());
    tables.extend(MailOutboxStore::tables());
    tables.extend(AuditLogStore::tables());
    tables.extend(ExternalIdentityStore::tables());
    tables.push(TableSpec::of::<schema::verification_token::Entity>());
    tables.push(TableSpec::of::<schema::login_flow::Entity>());
    tables.push(TableSpec::of::<schema::pending_flow::Entity>());
    verify(db, tables, clock).await.map_err(|error| {
        AsterError::config_error(format!("the Forge auth schema is not ready: {error}"))
    })
}

/// Maps a Forge account-flow error into Drive's error type, preserving hook and database
/// classifications.
pub fn map_flow_error(error: aster_forge_auth::flows::FlowError<AsterError>) -> AsterError {
    use aster_forge_auth::flows::FlowError as E;
    match error {
        E::Hook(error) => error,
        E::Accounts(error) => AsterError::from(error),
        E::Database(error) => AsterError::from(error),
        E::Tokens(aster_forge_auth::verification::VerificationStoreError::Database(error))
        | E::Cooldowns(aster_forge_auth::verification::CooldownStoreError::Database(error)) => {
            AsterError::from(error)
        }
        E::Outbox(
            aster_forge_mail::MailOutboxStoreError::Database(error)
            | aster_forge_mail::MailOutboxStoreError::AfterInsert(
                aster_forge_db::lock::StampError::Database(error),
            ),
        )
        | E::Audit(
            aster_forge_audit::AuditLogStoreError::Database(error)
            | aster_forge_audit::AuditLogStoreError::AfterInsert(
                aster_forge_db::lock::StampError::Database(error),
            ),
        ) => AsterError::from(error),
        E::NoPublicOrigin => crate::errors::validation_error_with_code(
            crate::api::api_error_code::ApiErrorCode::ConfigPublicSiteUrlRequired,
            "cannot build an account link; configure public_site_url",
        ),
        E::Disabled => crate::errors::auth_forbidden_with_code(
            crate::api::api_error_code::ApiErrorCode::AuthPasswordLoginDisabled,
            "password login is disabled by administrator policy",
        ),
        E::Mfa(error) => AsterError::database_operation(format!("MFA store failed: {error}")),
        E::InvitationEndedMeanwhile => crate::errors::validation_error_with_code(
            crate::api::api_error_code::ApiErrorCode::AuthInvitationInvalid,
            "invitation token is invalid",
        ),
        other @ E::Tokens(_)
        | other @ E::Cooldowns(_)
        | other @ E::Outbox(_)
        | other @ E::Audit(_)
        | other @ E::Tasks(_)
        | other @ E::DeliveryKey(_)
        | other @ E::KeyTaken
        | other @ E::PasswordWork(_)
        | other @ E::ConflictingChanges
        | other @ E::AddressTakenMeanwhile
        | other @ E::LifecycleMismatch => {
            AsterError::database_operation(format!("account flow failed: {other}"))
        }
    }
}

/// Maps a Forge external flow error (which wraps account flow errors) into Drive's error type.
pub fn map_external_flow_error(
    error: aster_forge_auth::external::sign_in::ExternalFlowError<AsterError>,
) -> AsterError {
    use aster_forge_auth::external::sign_in::ExternalFlowError as E;
    match error {
        E::Hook(error) => error,
        E::Driver(error) => AsterError::from(error),
        E::Database(error) => AsterError::from(error),
        E::Accounts(error) => AsterError::from(error),
        E::Store(aster_forge_auth::external::store::ExternalAuthStoreError::Database(error))
        | E::Tokens(aster_forge_auth::verification::VerificationStoreError::Database(error))
        | E::Cooldowns(aster_forge_auth::verification::CooldownStoreError::Database(error)) => {
            AsterError::from(error)
        }
        E::Flow(error) => map_flow_error(error),
        other @ E::Store(_) | other @ E::Tokens(_) | other @ E::Cooldowns(_) => {
            AsterError::database_operation(format!("external auth flow failed: {other}"))
        }
    }
}
