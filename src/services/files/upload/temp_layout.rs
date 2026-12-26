//! The local temporary layout of upload sessions under `server.upload_temp_dir`: one directory
//! per session, `<root>/<upload_id>`, holding its staged bytes and chunk locks.

use aster_forge_utils::paths::join_path;

/// The temporary directory of one upload session.
#[must_use]
pub fn session_dir(upload_temp_root: &str, upload_id: &str) -> String {
    join_path(upload_temp_root, upload_id)
}

/// The temporary path of legacy chunk marker file `chunk_<n>` in an upload session.
#[must_use]
pub fn chunk_path(upload_temp_root: &str, upload_id: &str, chunk_number: i32) -> String {
    join_path(
        &session_dir(upload_temp_root, upload_id),
        &format!("chunk_{chunk_number}"),
    )
}

/// The assembled-file temporary path of a multipart upload session.
#[must_use]
pub fn assembled_path(upload_temp_root: &str, upload_id: &str) -> String {
    join_path(&session_dir(upload_temp_root, upload_id), "_assembled")
}
