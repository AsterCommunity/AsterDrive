//! AsterDrive product storage implementations and runtime adapters.
//!
//! Shared contracts, descriptors, object-key helpers, and structured errors live in the
//! `aster_drive_storage` crate. This module keeps the product-owned connectors, concrete drivers,
//! registry, policy snapshot, and remote-node runtime integration.

mod capacity;
pub mod connectors;
pub mod drivers;
pub(crate) mod io_limits;
mod metrics_driver;
pub mod policy_snapshot;
pub mod read_probe;
pub mod registry;
pub mod remote_protocol;
pub(crate) mod staging_capacity;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod transfer_metrics;
pub use connectors::{
    ExecuteDraftStorageConnectorActionInput, ExecuteSavedStorageConnectorActionInput,
    StorageConnectionInput, StorageConnectorActionOutput, StorageConnectorActionResult,
    StorageConnectorCredentialInfo, StorageConnectorCredentialInput, StoragePolicyConnectionInput,
    TestDraftStorageConnectorConnectionInput,
};
pub use policy_snapshot::PolicySnapshot;
pub use registry::DriverRegistry;

/// The process clock of a unit test that builds a registry or driver by hand: the system clock.
#[cfg(test)]
pub(crate) fn test_clock() -> aster_forge_db::clock::Clock {
    aster_forge_db::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock))
}
