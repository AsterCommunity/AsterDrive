//! WebDAV integration, compatibility, and conformance tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod accounts;
mod client_e2e;
mod deltav;
mod download_representation;
mod file;
mod litmus_compliance;
#[macro_use]
mod lock_support;
mod lock_discovery;
mod lock_principals;
mod lock_system;
mod path_resolver;
mod protocol;
