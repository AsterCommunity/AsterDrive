//! Per-request receive bounds. Quota is a writer-side snapshot, not a reservation;
//! finalization still performs the authoritative transactional quota check.

use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};

pub(super) struct ReceiveLimits {
    max_size: u64,
    quota_remaining: Option<u64>,
}

impl ReceiveLimits {
    pub(super) fn new(
        payload_limit: u64,
        policy_limit: i64,
        storage_used: i64,
        storage_quota: i64,
    ) -> Result<Self, DavBackendError> {
        let policy_limit = u64::try_from(policy_limit)
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
        if storage_used < 0 || storage_quota < 0 {
            return Err(DavBackendError::new(DavBackendErrorKind::Internal));
        }
        let quota_remaining = if storage_quota > 0 {
            Some(
                u64::try_from(storage_quota.saturating_sub(storage_used).max(0))
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?,
            )
        } else {
            None
        };
        Ok(Self {
            max_size: payload_limit.min(policy_limit),
            quota_remaining,
        })
    }

    pub(super) fn validate(
        &self,
        size: u64,
        declared_size: Option<i64>,
    ) -> Result<(), DavBackendError> {
        if let Some(declared) = declared_size
            && size
                > u64::try_from(declared)
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
        {
            return Err(DavBackendError::new(DavBackendErrorKind::InvalidInput));
        }
        if size > self.max_size {
            return Err(DavBackendError::new(DavBackendErrorKind::PayloadTooLarge));
        }
        if self
            .quota_remaining
            .is_some_and(|remaining| size > remaining)
        {
            return Err(DavBackendError::new(DavBackendErrorKind::QuotaExceeded));
        }
        Ok(())
    }

    pub(super) fn next_size(
        &self,
        written: u64,
        chunk_len: usize,
        declared_size: Option<i64>,
    ) -> Result<u64, DavBackendError> {
        let chunk_len = u64::try_from(chunk_len)
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::PayloadTooLarge))?;
        let size = written
            .checked_add(chunk_len)
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::PayloadTooLarge))?;
        self.validate(size, declared_size)?;
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_kind(result: Result<u64, DavBackendError>) -> DavBackendErrorKind {
        result.expect_err("expected an error").kind
    }

    #[test]
    fn exact_limit_and_empty_chunks_are_allowed_but_overflow_is_not() {
        let limits = ReceiveLimits::new(8, 16, 2, 10).unwrap();
        assert_eq!(limits.next_size(0, 8, None), Ok(8));
        assert_eq!(limits.next_size(8, 0, None), Ok(8));
        assert_eq!(
            err_kind(limits.next_size(8, 1, None)),
            DavBackendErrorKind::PayloadTooLarge
        );
        assert_eq!(
            err_kind(limits.next_size(u64::MAX, 1, None)),
            DavBackendErrorKind::PayloadTooLarge
        );
    }

    #[test]
    fn quota_policy_and_declared_length_have_distinct_errors() {
        let limits = ReceiveLimits::new(32, 16, 2, 10).unwrap();
        assert_eq!(
            err_kind(limits.next_size(8, 1, None)),
            DavBackendErrorKind::QuotaExceeded
        );
        assert_eq!(
            err_kind(limits.next_size(16, 1, None)),
            DavBackendErrorKind::PayloadTooLarge
        );
        assert_eq!(
            err_kind(limits.next_size(8, 1, Some(8))),
            DavBackendErrorKind::InvalidInput
        );
    }

    #[test]
    fn unlimited_quota_still_has_global_and_signed_size_bounds() {
        let limits = ReceiveLimits::new(8, i64::MAX, 0, 0).unwrap();
        assert_eq!(limits.validate(8, None), Ok(()));
        assert_eq!(
            limits.validate(9, None).expect_err("over limit").kind,
            DavBackendErrorKind::PayloadTooLarge
        );
        let limits = ReceiveLimits::new(u64::MAX, i64::MAX, 0, 0).unwrap();
        assert_eq!(
            limits
                .validate(u64::MAX, None)
                .expect_err("over limit")
                .kind,
            DavBackendErrorKind::PayloadTooLarge
        );
    }

    #[test]
    fn exhausted_quota_and_zero_payload_limit_only_allow_empty_content() {
        for used in [8, 9] {
            let limits = ReceiveLimits::new(32, 32, used, 8).unwrap();
            assert_eq!(limits.validate(0, None), Ok(()));
            assert_eq!(
                limits.validate(1, None).expect_err("over quota").kind,
                DavBackendErrorKind::QuotaExceeded
            );
        }
        let limits = ReceiveLimits::new(0, 32, 0, 0).unwrap();
        assert_eq!(limits.validate(0, None), Ok(()));
        assert_eq!(
            limits.validate(1, None).expect_err("over limit").kind,
            DavBackendErrorKind::PayloadTooLarge
        );
        assert!(ReceiveLimits::new(8, 8, -1, 0).is_err());
        assert!(ReceiveLimits::new(8, 8, 0, -1).is_err());
    }
}
