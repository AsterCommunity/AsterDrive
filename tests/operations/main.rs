//! Administration, audit, CLI, maintenance, mail, and task integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod admin;
mod admin_content_access;
mod archive_extract_folders;
mod audit;
mod audit_writer;
mod cli;
mod mail_attempts;
mod mail_services;
mod maintenance;
#[cfg(unix)]
mod runtime_lifecycle;
mod task_retention_clock;
mod tasks;
