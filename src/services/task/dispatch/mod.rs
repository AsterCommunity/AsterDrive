//! Background task drivers for tests and out-of-band draining.
//!
//! The runtime mounts Forge's queue consumers; these entry points run the same
//! consumers synchronously for tests, maintenance scripts, and artifact cleanup.

pub mod maintenance;

#[cfg(test)]
mod tests;

pub use maintenance::cleanup_expired;
#[cfg(any(test, feature = "test-support"))]
pub use maintenance::{dispatch_due, drain};
