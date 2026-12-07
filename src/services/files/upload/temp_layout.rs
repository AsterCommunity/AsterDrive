//! The local temporary layout of upload sessions under `server.upload_temp_dir`: one directory
//! per session, `<root>/<upload_id>`, holding its staged bytes and chunk locks.

use aster_forge_utils::paths::join_path;

/// The temporary directory of one upload session.
#[must_use]
pub fn session_dir(upload_temp_root: &str, upload_id: &str) -> String {
    join_path(upload_temp_root, upload_id)
}
