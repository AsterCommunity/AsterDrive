//! The AsterForge stores over Forge-owned tables, built once from the verified migrations.
//!
//! Forge owns `aster_forge_system_config`, `aster_forge_audit_logs`, `aster_forge_mail_outbox`,
//! `aster_forge_scheduled_tasks` and `aster_forge_runtime_leases`; Drive reaches them only through
//! these stores. [`ForgeStores::connect`] is the one constructor: it takes the step that migrates or
//! checks the database and returns Forge's `ForgeReady` proof, so a store never exists over an
//! unmigrated database. It also builds the one [`Clock`] and hands it to that step, so the stores,
//! [`ForgeStores::clock`] and [`ForgeStores::time_source`] read one source.

use aster_forge_db::ForgeReady;
use std::sync::Arc;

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
    /// Builds every store over the database `ready` migrates or checks with the clock it is given.
    /// `time_source` is the system clock in production and a `ManualClock` in tests that assert
    /// time behaviour.
    ///
    /// # Errors
    ///
    /// The error of `ready`, or a store whose tables its proof does not cover (a migration set was
    /// not extended).
    pub async fn connect(
        instance: RuntimeId,
        time_source: Arc<dyn TimeSource>,
        ready: impl AsyncFnOnce(Clock) -> Result<ForgeReady>,
    ) -> Result<Self> {
        let clock = Clock::new(time_source.clone());
        let ready = ready(clock.clone()).await?;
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
            clock,
            time_source,
            instance,
        })
    }
}

fn store_not_ready(error: aster_forge_db::schema::StoreNotReady) -> AsterError {
    AsterError::database_operation(error.to_string())
}
