//! Storage driver, policy, migration, and remote-node integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod azure_blob;
mod azure_cors;
mod google_drive;
mod local_driver_security;
mod obs_cors;
mod policies;
mod qiniu;
mod qiniu_cors;
mod remote_enrollment;
mod remote_storage;
mod remote_tunnel_owner_fencing;
mod s3;
mod sftp;
mod storage_migration;
mod storage_multipart;
