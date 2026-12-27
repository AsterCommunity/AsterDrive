//! WebDAV integration, compatibility, and conformance tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod account_scope_update;
mod accounts;
mod client_e2e;
mod deltav;
mod file;
mod folder_move;
mod litmus_compliance;
mod lock_system;
mod path_resolver;
mod property_names;
mod rfc_deviations;
mod protocol;
mod unconditional_put;
