//! File, folder, upload, metadata, and workspace integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod archive_preview;
mod authorization_contract;
mod batch;
mod clock_decisions;
mod decision_time;
mod directory_upload;
mod edit;
mod files;
mod folder_depth;
mod folders;
mod media_metadata;
mod pagination;
mod properties;
mod search;
mod services;
mod tags;
mod team_write_authorization;
mod thumbnail;
mod trash;
mod trash_coordination;
mod upload;
mod write_admission;

mod activities;

mod activity_contract;

mod activity_performance;
