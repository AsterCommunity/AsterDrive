//! 存储驱动实现。
//!
//! 存放具体存储后端驱动，不参与 trait 定义。

pub mod alibaba_oss;
pub mod azure_blob;
pub mod google_drive;
pub mod huawei_obs;
pub mod local;
pub mod onedrive;
pub mod qiniu;
pub mod remote;
pub mod s3;
pub mod s3_compatible;
pub mod s3_config;
mod s3_vendor;
pub mod sftp;
pub mod tencent_cos;

pub(crate) mod browser_resumable;

/// The time a driver signs with, sends to its provider or reports with an observation, read from
/// the process clock the driver was built with. It leaves the database (`NoLock`): a peer checks
/// it against its own clock, or it is displayed.
pub(crate) fn driver_time(
    clock: &aster_forge_db::clock::Clock,
) -> aster_drive_storage::Result<chrono::DateTime<chrono::Utc>> {
    clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .map_err(|error| {
            aster_drive_storage::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Misconfigured,
                format!("storage driver clock: {error}"),
            )
        })
}
