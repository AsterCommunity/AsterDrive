//! Forge's external sign-in kernel wired for Drive: the account hooks Drive answers for an
//! external sign-in, and the runtime objects (`AccountFlows` over Drive's hooks plus
//! `ExternalFlows`) the services call.
//!
//! Drive's local password/MFA/passkey flows still run on their own session adapter (#878); this
//! kernel is the product's part of `aster_forge_auth`'s external flows and is connected per
//! request from the writer database's migrated schema until the account kernel owns a process-wide
//! instance (TODO(#878)/account adoption: move into the shared account kernel state).

use std::sync::Arc;

use aster_drive_model::entities::external_auth_provider;
use aster_forge_audit::AuditLogCreate;
use aster_forge_audit::AuditLogStore;
use aster_forge_auth::accounts::lifecycle::{
    AccountEvent, ExpiredRegistration, Permission, ResetCredentials,
};
use aster_forge_auth::accounts::{Account, AccountStore, AdminActor, DeletedAccount};
use aster_forge_auth::credentials::{CredentialVerifier, LoginBackoff, PasswordHashRuntime};
use aster_forge_auth::external::sign_in::{
    AccountCreation, ExternalFlows, ExternalHooks, ExternalStores, ProviderPolicy,
};
use aster_forge_auth::external::store::{ExternalIdentityStore, ProviderId};
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminRequest, EmailCodePolicy, FlowAudit, FlowMail, FlowPolicy,
    FlowStores, LinkAllowances, MailFlow, MailPolicies, MailPolicy, PasswordSignIn, PurgeStep,
    SecondFactors,
};
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore};
use aster_forge_auth::verification::{
    Allowance, CodeAttempts, CodeDigits, CodePolicy, CooldownKey, CooldownPeriod, CooldownStore,
    Lifetime, TokenKeys, TokenTtl,
};
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, TableSpec, verify};
use aster_forge_db::transaction::TransactionRef;
use aster_forge_external_auth::provider::normalize as external_auth_normalize;
use aster_forge_mail::{MailOutboxCreate, MailOutboxStore};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;

use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::config::branding;
use crate::config::mail::runtime_mail_settings;
use crate::config::{MasterKeySetting, RuntimeConfig};
use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::mail::template::MailTemplatePayload;
use crate::services::ops::audit::AuditRequestInfo;
use aster_forge_auth::flows::LinkPage;

/// The app page the external mail step's link opens; the page reads `#token` and `#pending`.
const EXTERNAL_MAIL_STEP_PAGE: LinkPage = LinkPage::new("/login");

/// Drive's external account hooks: the provider row locked and deleted for the kernel, the
/// external mail step composed into Drive's outbox, and external auth events audited as Drive's
/// audit actions.
#[derive(Clone)]
pub struct DriveExternalHooks {
    runtime_config: Arc<RuntimeConfig>,
    clock: Clock,
}

impl DriveExternalHooks {
    fn provider_policy(&self, provider: &external_auth_provider::Model) -> Result<ProviderPolicy> {
        let allowed_domains =
            external_auth_normalize::parse_allowed_domains(provider.allowed_domains.as_deref())?;
        let auth_policy = RuntimeAuthPolicy::from_runtime_config(&self.runtime_config);
        let mail_configured = runtime_mail_settings(&self.runtime_config).is_configured();
        let account_creation = if provider.auto_provision_enabled || !mail_configured {
            AccountCreation::Immediate
        } else {
            AccountCreation::AfterMailConfirmation
        };
        Ok(ProviderPolicy {
            enabled: provider.enabled,
            display_name: provider.display_name.clone(),
            kind: provider.provider_kind,
            account_creation,
            registration_open: auth_policy.allow_user_registration,
            allowed_domains: (!allowed_domains.is_empty()).then_some(allowed_domains),
            // Drive's provider table predates these policy columns; until a migration adds
            // them, no domain is authoritative and no Microsoft tenant is trusted.
            authoritative_domains: Vec::new(),
            trusted_tenant: None,
        })
    }
}

fn hook_error(error: impl std::fmt::Display) -> AsterError {
    AsterError::internal_error(format!("external auth hook failed: {error}"))
}

/// The compat shape for `AccountHooks::flow_audit`: Drive's `AuditLogCreate` is an alias of
/// Forge's type, and the external flow's audit context is the request metadata.
impl AccountHooks for DriveExternalHooks {
    type Error = AsterError;
    type Profile = ();
    type Context = AuditRequestInfo;
    type PurgeEffects = ();

    async fn lock_profile_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<Option<()>> {
        // Only external flows run on this hook set; their deliveries do not read a profile.
        Ok(Some(()))
    }

    async fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> Result<bool> {
        Ok(true)
    }

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        _profile: Option<&()>,
        _context: &AuditRequestInfo,
    ) -> Result<MailOutboxCreate> {
        match mail {
            FlowMail::ExternalMailStep(step) => {
                let link = step.url(EXTERNAL_MAIL_STEP_PAGE);
                let now = self
                    .clock
                    .now_unlocked(WaitBound::NoLock)
                    .map_err(hook_error)?;
                let expires_in = format_duration(step.expires_at(), now);
                let site_name = branding::title_or_default(&self.runtime_config);
                let payload = MailTemplatePayload::external_auth_email_verification(
                    step.to(),
                    &link,
                    step.provider(),
                    &site_name,
                    &expires_in,
                );
                payload
                    .outbox_create(
                        mail.idempotency_key().to_string(),
                        step.to(),
                        None,
                        mail.supersede(),
                    )
                    .map_err(hook_error)
            }
            FlowMail::SignInMethodAdded(_notice) => Err(AsterError::internal_error(
                "external sign-in method notice has no Drive mail template yet",
            )),
            FlowMail::Link(_)
            | FlowMail::AddressTaken(_)
            | FlowMail::PasswordChanged(_)
            | FlowMail::EmailChanged(_)
            | FlowMail::AddressInUse(_)
            | FlowMail::EmailCode(_)
            | FlowMail::SecondFactorRemoved(_)
            | FlowMail::Invitation(_) => Err(AsterError::internal_error(
                "local account flows do not run on the external auth hook set",
            )),
        }
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &AuditRequestInfo,
    ) -> Result<Option<AuditLogCreate>> {
        let action = match audit.event() {
            AccountEvent::CreatedThroughProvider | AccountEvent::IdentityLinked => {
                aster_drive_model::types::AuditAction::UserExternalAuthLink
            }
            AccountEvent::ProvenThroughProvider => {
                aster_drive_model::types::AuditAction::UserExternalAuthLogin
            }
            AccountEvent::IdentityUnlinked => {
                aster_drive_model::types::AuditAction::UserExternalAuthUnlink
            }
            _ => {
                return Err(AsterError::internal_error(
                    "local account flow audit event reached the external auth hook set",
                ));
            }
        };
        let mut details = serde_json::Map::new();
        details.insert(
            "event".to_string(),
            serde_json::Value::String(audit.event().as_str().to_string()),
        );
        if let Some(identity) = audit.identity() {
            details.insert(
                "provider".to_string(),
                serde_json::Value::from(identity.provider().get()),
            );
            details.insert(
                "issuer".to_string(),
                serde_json::Value::String(identity.namespace().to_string()),
            );
            details.insert(
                "subject".to_string(),
                serde_json::Value::String(identity.subject().to_string()),
            );
        }
        if audit.is_repeat() {
            details.insert("repeat".to_string(), serde_json::Value::Bool(true));
        }
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            user_id: audit.account().id().map_or(0, |id| id.get()),
            action: action.as_str().to_string(),
            entity_type: crate::services::ops::audit::AuditEntityType::ExternalAuthIdentity
                .as_str()
                .to_string(),
            entity_id: None,
            entity_name: audit
                .identity()
                .map(|identity| identity.provider().get().to_string()),
            details: Some(serde_json::Value::Object(details).to_string()),
            ip_address: context.ip_address.clone(),
            user_agent: context.user_agent.clone(),
        }))
    }

    async fn remove_unactivated_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<ExpiredRegistration> {
        Ok(ExpiredRegistration::Keep)
    }

    async fn remove_credentials_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<()> {
        Ok(())
    }

    async fn account_deleted_in(&self, _txn: TransactionRef<'_>, _account: &Account) -> Result<()> {
        Ok(())
    }

    fn purge_effects(&self) {}

    async fn purge_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &DeletedAccount,
        _effects: &mut (),
    ) -> Result<PurgeStep> {
        Ok(PurgeStep::Done)
    }

    async fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> Result<bool> {
        Ok(true)
    }

    async fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _credentials: ResetCredentials,
    ) -> Result<()> {
        Ok(())
    }

    async fn email_code_factor_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn account_created_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        _display_name: Option<&str>,
        _context: &AuditRequestInfo,
    ) -> Result<()> {
        tracing::debug!(
            account_id = account.id().get(),
            "external provider created a Forge account; the Drive profile row is written by the account adoption"
        );
        Ok(())
    }

    async fn may_administer_in(
        &self,
        _txn: TransactionRef<'_>,
        _actor: AdminActor,
        _request: AdminRequest<'_>,
    ) -> Result<Permission> {
        Ok(Permission::Refused)
    }

    fn is_retryable(&self, error: &AsterError) -> bool {
        matches!(
            error.database_error_kind(),
            Some(
                aster_forge_db::DatabaseErrorKind::Deadlock
                    | aster_forge_db::DatabaseErrorKind::SerializationFailure
                    | aster_forge_db::DatabaseErrorKind::LockTimeout
            )
        )
    }
}

impl ExternalHooks for DriveExternalHooks {
    async fn lock_provider_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<Option<ProviderPolicy>> {
        let row = external_auth_provider_repo::lock_shared_by_id(&txn, provider.get()).await?;
        row.as_ref()
            .map(|row| self.provider_policy(row))
            .transpose()
    }

    async fn delete_provider_row_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<bool> {
        external_auth_provider_repo::delete_in_txn(&txn, provider.get()).await
    }
}

/// Drive's account flows over its external hooks.
pub type DriveAccountFlows = AccountFlows<DriveExternalHooks>;
/// Forge's external sign-in flows over Drive's account flows.
pub type DriveExternalFlows = ExternalFlows<DriveExternalHooks>;

/// The external sign-in objects for one operation: Forge's flows, the identity store for reads,
/// and the external stores for upkeep.
#[derive(Clone)]
pub struct ExternalAuthKernel {
    flows: DriveExternalFlows,
    external_stores: ExternalStores,
    identities: ExternalIdentityStore,
}

impl std::fmt::Debug for ExternalAuthKernel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalAuthKernel")
            .field("flows", &self.flows)
            .field("external_stores", &self.external_stores)
            .field("identities", &self.identities)
            .finish()
    }
}

/// The password verifier `AccountFlows::new` requires; external flows never check a password,
/// so one process-wide verifier (whose dummy hash is computed once) is enough until Drive's
/// account kernel owns the product's one account flows.
static CREDENTIAL_VERIFIER: tokio::sync::OnceCell<CredentialVerifier<UsernamePolicy>> =
    tokio::sync::OnceCell::const_new();

async fn credential_verifier() -> Result<CredentialVerifier<UsernamePolicy>> {
    let verifier = CREDENTIAL_VERIFIER
        .get_or_try_init(|| async {
            CredentialVerifier::new(
                PasswordHashRuntime::default(),
                LoginBackoff::disabled(),
                UsernamePolicy::ASCII_4_TO_16,
            )
            .await
            .map_err(hook_error)
        })
        .await?;
    Ok(verifier.clone())
}

fn flow_policy(runtime_config: &RuntimeConfig) -> Result<FlowPolicy> {
    let allowance = || Allowance::one_per(CooldownPeriod::secs::<60>());
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance(), allowance()),
        )
    };
    Ok(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: mail(),
            activation: LinkAllowances::new(allowance(), allowance()),
            email_change: mail(),
        },
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance(),
        ),
        allowance(),
        crate::config::site_url::public_site_origins(runtime_config),
    ))
}

/// Verifies the Forge tables the external kernel connects from without running the migration
/// entry on every request. TODO(#878): share one [`ForgeReady`] from the process's account kernel.
async fn verify_external_schema(state: &PrimaryAppState) -> Result<ForgeReady> {
    let mut tables: Vec<TableSpec> = Vec::new();
    tables.extend(AccountStore::tables());
    tables.extend(MfaStore::tables());
    tables.push(TableSpec::of::<
        super::flow_tables::verification_token::Entity,
    >());
    tables.extend(CooldownStore::tables());
    tables.extend(MailOutboxStore::tables());
    tables.extend(AuditLogStore::tables());
    tables.extend(ExternalIdentityStore::tables());
    tables.push(TableSpec::of::<super::flow_tables::login_flow::Entity>());
    tables.push(TableSpec::of::<super::flow_tables::pending_flow::Entity>());
    verify(state.writer_db(), tables, state.clock().clone())
        .await
        .map_err(hook_error)
}

impl ExternalAuthKernel {
    /// Connects the external sign-in flows over `state`'s migrated database.
    ///
    /// The account hooks are Drive's external hooks; local flows stay on Drive's existing
    /// services until the account kernel adoption (#878) shares one `AccountFlows`.
    pub async fn connect(state: &PrimaryAppState) -> Result<Self> {
        let ready = verify_external_schema(state).await?;
        let master_key = state
            .config()
            .auth
            .envelope_master_key(MasterKeySetting::Master)
            .map_err(|error| AsterError::config_error(error.to_string()))?;
        let token_keys = TokenKeys::derive(&master_key);
        let cooldown_key = CooldownKey::derive(&master_key);
        let mfa = MfaStore::connect(&ready, MfaSecretKeys::new(master_key)).map_err(hook_error)?;
        let flow_stores = FlowStores::connect(
            &ready,
            token_keys,
            cooldown_key,
            state.config_sync().runtime_id().clone(),
            state.audit_store(),
            SecondFactors::Mfa(mfa),
        )
        .map_err(hook_error)?;
        let hooks = DriveExternalHooks {
            runtime_config: Arc::clone(state.runtime_config()),
            clock: state.clock().clone(),
        };
        let credentials = credential_verifier().await?;
        let policy = flow_policy(state.runtime_config())?;
        let (accounts, _worker) = AccountFlows::new(
            flow_stores,
            credentials,
            hooks,
            policy,
            state.mail_outbox().wakeup().clone(),
            state.task_queue().clone(),
        );
        let external_stores = ExternalStores::connect(&ready).map_err(hook_error)?;
        let identities = ExternalIdentityStore::connect(&ready, ()).map_err(hook_error)?;
        let flows = ExternalFlows::new(external_stores.clone(), accounts);
        Ok(Self {
            flows,
            external_stores,
            identities,
        })
    }

    /// Forge's external sign-in flows.
    pub const fn flows(&self) -> &DriveExternalFlows {
        &self.flows
    }

    /// Forge's linked-identity store (reads).
    pub const fn identities(&self) -> &ExternalIdentityStore {
        &self.identities
    }

    /// The external stores, for expired-flow upkeep.
    pub const fn external_stores(&self) -> &ExternalStores {
        &self.external_stores
    }
}

fn format_duration(
    expires_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let seconds = (expires_at - now).num_seconds().max(1);
    if seconds >= 3600 && seconds % 3600 == 0 {
        format!("{} hours", seconds / 3600)
    } else if seconds >= 60 {
        format!("{} minutes", (seconds + 59) / 60)
    } else {
        format!("{seconds} seconds")
    }
}
