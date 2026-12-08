//! The AsterForge stores over Forge-owned tables, built once from the verified migrations.
//!
//! Forge owns `aster_forge_system_config`, `aster_forge_audit_logs`, `aster_forge_mail_outbox`,
//! `aster_forge_scheduled_tasks`, `aster_forge_runtime_leases`,
//! `aster_forge_auth_verification_tokens` and `aster_forge_auth_verification_cooldowns`; Drive
//! reaches them only through these stores. [`ForgeStores::connect`] is the one constructor: it takes the `ForgeReady` proof
//! that `aster_drive_migration::run` returns, so a store never exists over an unmigrated database.

use std::sync::Arc;

use aster_forge_auth::verification::{
    CodeHashKey, CooldownKey, CooldownStore, VerificationTokenStore,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db::ForgeReady;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::ForgeStore;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::TimeSource;

use crate::config::definitions::{CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS};
use crate::errors::{AsterError, Result};

/// The Forge stores of one process, sharing the verified writer pool. Clones share the pool.
#[derive(Clone)]
pub struct ForgeStores {
    /// Runtime system configuration.
    pub system_config: aster_forge_config::SystemConfigStore,
    /// Audit log rows; best-effort writes go through the `AuditWriter` built on it.
    pub audit_logs: aster_forge_audit::AuditLogStore,
    /// The mail outbox, claiming rows as this process's runtime id.
    pub mail_outbox: aster_forge_mail::MailOutboxStore,
    /// The scheduled task catalog.
    pub scheduled_tasks: aster_forge_tasks::ScheduledTaskDbStore,
    /// Runtime leases (singleton leaders and fenced owners).
    pub runtime_leases: aster_forge_runtime::RuntimeLeaseDbStore,
    /// One-time verification links: register activation, password reset and email change.
    pub verification_tokens: aster_forge_auth::verification::VerificationTokenStore,
    /// How often a verification mail is sent per purpose and subject (account or address).
    pub verification_cooldowns: aster_forge_auth::verification::CooldownStore,
    /// The clock every store reads after its locks: the one clock of the process, also handed to
    /// the Forge runtimes and read by Drive (`now(&held)` after a lock, `now_unlocked` otherwise).
    pub clock: Clock,
    /// The process's one time source, behind `clock`: for Forge APIs that take a source rather
    /// than a [`Clock`] (JWT signing and verification, login backoff, the rate limiter).
    pub time_source: Arc<dyn TimeSource>,
    /// This process's runtime id: the mail outbox claimant and the lease and schedule owner.
    pub instance: RuntimeId,
}

impl ForgeStores {
    /// Builds every store from the migrations' proof, reading `time_source`: the system clock in
    /// production, a `ManualClock` in tests that assert time behaviour. `master_key`
    /// (`auth.master_key`) keys the verification code hashes and the cooldown digests.
    ///
    /// # Errors
    ///
    /// Fails when `ready` does not cover a store's tables (a migration set was not extended).
    pub fn connect(
        ready: ForgeReady,
        instance: RuntimeId,
        master_key: &MasterKey,
        time_source: Arc<dyn TimeSource>,
    ) -> Result<Self> {
        let clock = Clock::new(time_source.clone());
        let ready = ready.with_clock(clock.clone());
        Ok(Self {
            system_config: aster_forge_config::SystemConfigStore::connect_with(
                &ready,
                aster_forge_config::SystemConfigStoreConfig::new(
                    &CONFIG_REGISTRY,
                    DEPRECATED_SYSTEM_CONFIG_KEYS,
                ),
            )
            .map_err(store_not_ready)?,
            audit_logs: aster_forge_audit::AuditLogStore::connect(&ready)
                .map_err(store_not_ready)?,
            mail_outbox: aster_forge_mail::MailOutboxStore::connect_with(&ready, instance.clone())
                .map_err(store_not_ready)?,
            scheduled_tasks: aster_forge_tasks::ScheduledTaskDbStore::connect(&ready)
                .map_err(store_not_ready)?,
            runtime_leases: aster_forge_runtime::RuntimeLeaseDbStore::connect(&ready)
                .map_err(store_not_ready)?,
            verification_tokens: VerificationTokenStore::connect_with(
                &ready,
                CodeHashKey::derive(master_key),
            )
            .map_err(store_not_ready)?,
            verification_cooldowns: CooldownStore::connect_with(
                &ready,
                CooldownKey::derive(master_key),
            )
            .map_err(store_not_ready)?,
            clock,
            time_source,
            instance,
        })
    }
}

fn store_not_ready(error: aster_forge_db::schema::StoreNotReady) -> AsterError {
    AsterError::database_operation(error.to_string())
}
