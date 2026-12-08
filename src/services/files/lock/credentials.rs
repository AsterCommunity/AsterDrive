//! What a mutation presents to get past locks, and the one decision about it.

use std::time::SystemTime;

use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::{EntityType, LockOrigin};
use aster_forge_webdav::{
    DavLockFacts, DavLockRefusal, DavMutationCredentials, DavPath, DavPrincipal, DavPrincipalId,
};

use crate::errors::LockRefusalKind;
use chrono::{DateTime, Utc};

use super::hierarchy::RootedLock;
use crate::services::task::folder_tree::TaskLockToken;

/// One node of a workspace's tree. Files and folders have separate id sequences, so the id alone
/// does not name a node.
pub(crate) type LockNode = (EntityType, i64);

/// Caller-supplied credentials for mutating a possibly locked resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LockMutationCredentials {
    /// No credentials; the mutation must hit no lock.
    #[default]
    None,
    /// The authenticated user of a product request; gets past the `Product` locks they hold.
    HolderUser(i64),
    /// The credentials of a WebDAV request; Forge decides which locks they satisfy.
    WebDav(DavMutationCredentials),
    /// The token of the WOPI lock whose value the request presented in `X-WOPI-Lock`. Co-editors
    /// share one lock, so the holder is not compared.
    Wopi {
        /// Token of the matched lock.
        token: String,
    },
    /// A folder-tree task and its own lock.
    Task(TaskLockToken),
}

impl LockMutationCredentials {
    /// Returns the lock that forbids changing `target`, or `None`.
    ///
    /// `locks` are the locks of this one target: those that protect it or, if `deep`, anything
    /// below it. Two targets never share a call. `now` is read after the lock rows were locked.
    pub(crate) fn blocking_lock<'l>(
        &self,
        target: &[LockNode],
        deep: bool,
        locks: &'l [RootedLock],
        now: DateTime<Utc>,
    ) -> Option<BlockingLock<'l>> {
        let webdav = match self {
            Self::WebDav(credentials) => credentials,
            Self::None | Self::HolderUser(_) | Self::Wopi { .. } | Self::Task(_) => {
                return locks
                    .iter()
                    .find(|rooted| rooted.is_active(now) && !self.satisfies(&rooted.lock))
                    .map(|rooted| BlockingLock {
                        rooted,
                        refusal: LockRefusalKind::TokenNotSubmitted,
                    });
            }
        };
        let creators = locks
            .iter()
            .map(|rooted| webdav_creator(&rooted.lock))
            .collect::<Vec<_>>();
        let facts = locks
            .iter()
            .zip(&creators)
            .map(|(rooted, creator)| DavLockFacts {
                root: &rooted.root,
                deep: rooted.lock.deep(),
                shared: rooted.lock.shared(),
                token: &rooted.lock.token,
                creator: creator.as_ref(),
                timeout_at: rooted.lock.timeout_at.map(SystemTime::from),
            })
            .collect::<Vec<_>>();
        webdav
            .blocking_lock(target, deep, &facts, SystemTime::from(now))
            .map(|blocking| BlockingLock {
                rooted: &locks[blocking.index()],
                // Forge names the refusal with the lock root it is given; only its kind is kept
                // here, and the WebDAV layer names the root as the request's mount shows it.
                refusal: match blocking.refusal(DavPath::root()) {
                    DavLockRefusal::TokenNotSubmitted { .. } => LockRefusalKind::TokenNotSubmitted,
                    DavLockRefusal::NotUsable { .. } => LockRefusalKind::NotUsable,
                },
            })
    }

    /// Whether these product credentials get past `lock`. WebDAV credentials are never decided
    /// here: shared locks need the whole set.
    fn satisfies(&self, lock: &resource_lock::Model) -> bool {
        match self {
            Self::None | Self::WebDav(_) => false,
            Self::HolderUser(user_id) => {
                lock.origin == LockOrigin::Product && lock.holder_user_id == Some(*user_id)
            }
            Self::Wopi { token } => lock.origin == LockOrigin::Wopi && lock.token == *token,
            Self::Task(token) => lock.origin == LockOrigin::Product && lock.token == token.as_str(),
        }
    }
}

/// The lock that forbids a mutation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockingLock<'l> {
    /// The lock and its place in the tree.
    pub(crate) rooted: &'l RootedLock,
    /// Why the lock refused.
    pub(crate) refusal: LockRefusalKind,
}

/// The WebDAV identity of a Drive user. It is the user and not the WebDAV account, so all accounts
/// of one user are one principal.
pub(crate) fn webdav_principal(user_id: i64) -> DavPrincipal {
    DavPrincipalId::new(user_id.to_string())
        .map_or(DavPrincipal::Anonymous, DavPrincipal::Authenticated)
}

/// The principal that created `lock` through WebDAV. WOPI and product locks have none, and neither
/// has a WebDAV lock whose holder is gone, so no WebDAV request can use them.
pub(crate) fn webdav_creator(lock: &resource_lock::Model) -> Option<DavPrincipalId> {
    match lock.origin {
        LockOrigin::WebDav => lock
            .holder_user_id
            .and_then(|user_id| DavPrincipalId::new(user_id.to_string())),
        LockOrigin::Wopi | LockOrigin::Product => None,
    }
}
