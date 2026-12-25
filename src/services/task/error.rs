//! Product error mapping for Forge's task queue errors and stop reasons.

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, precondition_failed_with_code};
use aster_forge_tasks::TaskStop;

impl From<TaskStop> for AsterError {
    fn from(stop: TaskStop) -> Self {
        let message = stop.to_string();
        match stop {
            TaskStop::LeaseLost | TaskStop::Unconfirmed => {
                precondition_failed_with_code(ApiErrorCode::TaskLeaseLost, message)
            }
            TaskStop::RenewalTimedOut => {
                precondition_failed_with_code(ApiErrorCode::TaskLeaseRenewalTimedOut, message)
            }
            TaskStop::CancellationRequested => {
                precondition_failed_with_code(ApiErrorCode::TaskCancellationRequested, message)
            }
            TaskStop::Shutdown => {
                precondition_failed_with_code(ApiErrorCode::TaskWorkerShutdownRequested, message)
            }
            TaskStop::InvalidState => AsterError::internal_error(message),
        }
    }
}

impl From<aster_forge_tasks::TaskStoreError> for AsterError {
    fn from(error: aster_forge_tasks::TaskStoreError) -> Self {
        use aster_forge_tasks::TaskStoreError;
        let message = error.to_string();
        match error {
            TaskStoreError::InvalidEntry { .. } => AsterError::validation_error(message),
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
