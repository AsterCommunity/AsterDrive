//! WebDAV integration, compatibility, and conformance tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

// Shared fixtures and the `dav!` request macro; declared first so every test module sees it.
#[macro_use]
mod lock_support;

mod accounts;
mod client_e2e;
mod deltav;
mod download_representation;
mod file;
mod litmus_compliance;
mod lock_discovery;
mod lock_principals;
mod lock_race;
mod lock_system;
mod path_resolver;
mod property_values;
mod protocol;
mod put_preconditions;
mod statement_counts;
mod transfer_safety;
mod tree_move;
mod tree_transfer;
