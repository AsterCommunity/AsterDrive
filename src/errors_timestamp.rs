//! Converts Forge clock refusals into Drive internal errors.

use aster_forge_utils::time::TimestampProblem;

use crate::errors::AsterError;

impl From<TimestampProblem> for AsterError {
    fn from(value: TimestampProblem) -> Self {
        Self::internal_error(format!("the clock reading is refused: {value}"))
    }
}
