//! The credential of a folder-tree task for its own operation lock.

/// Token of the lock a folder-tree task holds while it runs.
///
/// Only the task module can build one, so no request can present it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLockToken(String);

impl TaskLockToken {
    pub(super) fn new(token: &str) -> Self {
        Self(token.to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}
