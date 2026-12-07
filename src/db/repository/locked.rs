//! Rows read through `aster_forge_db::lock::LockingSelect`.
//!
//! The locking reads return witnesses borrowing the transaction (`LockedOne`, `Locked`), which a
//! `StoreClock` reads time after. Drive repositories never read a store clock under their row
//! locks, so they hand the rows on; the lock itself lasts until the transaction ends either way.

use aster_forge_db::lock::{Locked, LockedOne};

/// The row a locking read of at most one row found, `None` when none matched.
// TODO(AF #373): use LockedOne::into_option
pub(crate) fn found_row<M>(locked: LockedOne<'_, M>) -> Option<M> {
    match locked {
        LockedOne::Found(row) => Some(row.into_row()),
        LockedOne::Absent => None,
    }
}

/// The rows a locking read of many rows found.
pub(crate) fn locked_rows<M>(locked: Vec<Locked<'_, M>>) -> Vec<M> {
    locked.into_iter().map(Locked::into_row).collect()
}
