//! The WebDAV lock port of Drive's lock store, called directly and over HTTP.
//!
//! - `acquisition`: LOCK through the port: timeouts, expiry, scopes, lock-null resources.
//! - `discovery`: which locks a path meets, and which lock refuses a change.
//! - `removal`: UNLOCK and refresh, through Forge's lifecycle functions and over HTTP.

use aster_forge_webdav::{
    DavLockAcquireRequest, DavLockScope, DavMutationCredentials, DavPath, DavPrincipal,
    DavPrincipalId, DavTreeDepth, DavXmlFragment,
};
use std::time::Duration;

mod acquisition;
mod discovery;
mod removal;

pub(super) fn write_temp_fixture(name: &str, contents: &str) -> String {
    let dir = format!("/tmp/asterdrive-webdav-lock-test-{}", uuid::Uuid::new_v4());
    std::fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/{name}");
    std::fs::write(&path, contents).unwrap();
    path
}

/// Credentials of `user_id` that submit no token, as Drive names its WebDAV principals: by user,
/// whichever account the request came through.
pub(super) fn principal(user_id: i64) -> DavMutationCredentials {
    DavMutationCredentials::without_tokens(DavPrincipal::Authenticated(
        DavPrincipalId::new(user_id.to_string()).unwrap(),
    ))
}

/// A LOCK of `path` by `user_id` for 60 seconds.
pub(super) fn acquire<'a>(
    path: &'a DavPath,
    user_id: i64,
    scope: DavLockScope,
    depth: DavTreeDepth,
    owner: Option<&'a DavXmlFragment>,
) -> DavLockAcquireRequest<'a> {
    DavLockAcquireRequest::new(
        path,
        owner,
        Some(Duration::from_secs(60)),
        scope,
        depth,
        principal(user_id),
    )
    .expect("an authenticated principal may lock")
}
