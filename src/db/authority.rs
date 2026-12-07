//! The connection an authorization check reads its authority rows on.
//!
//! A mutating check locks those rows (workspace namespace, team, actor) so a concurrent
//! revocation is ordered before or after the mutation. A row lock lasts only while a write
//! transaction holds it, and Forge's locking reads accept nothing else. A check on a pool is a
//! pre-check: it reads the same rows without locks, and the mutation's own transaction
//! authorizes again under them.

use aster_forge_db::transaction::{InTransaction, TransactionRef};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction};

// TODO(forge-gap): conditional locking on a pool or a transaction; reported to Forge.
/// A pool or a write transaction, telling which.
pub(crate) trait AuthorityConnection: ConnectionTrait + Sync {
    /// The write transaction type this connection can be.
    type Transaction: InTransaction + Sync;

    /// This connection as a write transaction; `None` for a pool, where locks would end with
    /// their statement.
    fn write_transaction(&self) -> Option<&Self::Transaction>;
}

impl AuthorityConnection for DatabaseConnection {
    type Transaction = DatabaseTransaction;

    fn write_transaction(&self) -> Option<&DatabaseTransaction> {
        None
    }
}

impl AuthorityConnection for DatabaseTransaction {
    type Transaction = Self;

    fn write_transaction(&self) -> Option<&Self> {
        Some(self)
    }
}

impl AuthorityConnection for TransactionRef<'_> {
    type Transaction = Self;

    fn write_transaction(&self) -> Option<&Self> {
        Some(self)
    }
}
