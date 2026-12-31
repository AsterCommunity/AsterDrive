//! Runtime, database, middleware, configuration, and contract integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod auth_once_state;
mod branding;
mod cache;
mod cors;
mod database_backends;
mod db_indexes;
mod errors;
mod external_auth_client_secret_migration;
mod external_auth_provider_policy_migration;
mod health;
mod middleware;
mod migrations;
mod name_key_migration;
mod nullable_cursor;
mod observability;
mod refactor_contracts;
mod remote_request_nonce;
mod remote_target_audit_migration;
mod schema_drift;
mod security_fixes;
mod totp_import_migration;
mod upload_session_repair_migration;
