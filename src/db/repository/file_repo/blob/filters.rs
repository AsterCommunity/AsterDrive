//! Repository-owned filters for admin blob classification queries.

/// Health class the admin blob listing filters on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobHealthFilter {
    /// Recorded reference count matches the live reference count and is nonzero.
    Healthy,
    /// The blob has no live references.
    Orphan,
    /// Recorded reference count differs from the live reference count.
    RefCountMismatch,
    /// The blob is claimed by a pending cleanup run (recorded ref count sentinel).
    CleanupClaimed,
}

/// Hash classification the admin blob listing filters on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobHashKindFilter {
    /// 64-character hexadecimal SHA-256 content digest.
    ContentSha256,
    /// Any other connector-defined identifier that is not a SHA-256 digest.
    Opaque,
}
