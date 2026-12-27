//! Product error mapping for Forge's task store errors.
//!
//! `TaskStop` maps to `AsterError::TaskInterrupted` through `crate::errors`, which
//! `aster_forge_tasks::TaskStoreError`'s `Database` source uses as well.

use crate::errors::AsterError;

impl From<aster_forge_tasks::TaskStoreError> for AsterError {
    fn from(error: aster_forge_tasks::TaskStoreError) -> Self {
        use aster_forge_tasks::TaskStoreError;
        let message = error.to_string();
        match error {
            TaskStoreError::InvalidEntry { .. } | TaskStoreError::NonFinishedPurgeStatus { .. } => {
                AsterError::validation_error(message)
            }
            TaskStoreError::Clock(_)
            | TaskStoreError::AfterInsert(_)
            | TaskStoreError::CorruptRow { .. }
            | TaskStoreError::Json { .. } => AsterError::internal_error(message),
            TaskStoreError::Database(source) => {
                if source.is_retryable() {
                    AsterError::database_connection(message)
                } else {
                    AsterError::database_operation(message)
                }
            }
        }
    }
}
