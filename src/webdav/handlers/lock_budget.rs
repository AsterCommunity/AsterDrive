//! A bound on the lock metadata one PROPFIND page copies.
//!
//! A deep lock covers every member of a page, and `lockdiscovery` repeats it for each, owner XML
//! included. The page's copies are counted before they are made, so a wide page under a lock with
//! a large owner fails instead of exhausting memory.
//!
//! What the client sees depends on where the budget runs out, as it did before locks were read
//! once per request: for the request's own resource the response is a 507 before any header is
//! sent; for a page of members the 207 has started, and its body ends with a stream error, so the
//! client sees a truncated multistatus.

use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavLock, DavXmlElement, DavXmlNode,
};

/// The most lock metadata one page may copy.
pub(super) const PAGE_LOCK_METADATA_BUDGET: usize = 16 * 1024 * 1024;

/// Takes `bytes` from `remaining`, or fails with 507 when the budget is spent.
pub(super) fn reserve(remaining: &mut usize, bytes: usize) -> Result<(), DavBackendError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::InsufficientStorage))?;
    Ok(())
}

/// The heap a copy of `lock` takes, owner XML included.
pub(super) fn lock_cost(lock: &DavLock) -> usize {
    std::mem::size_of::<DavLock>()
        .saturating_add(lock.token.capacity())
        .saturating_add(lock.path.as_bytes().len())
        .saturating_add(lock.owner.as_deref().map_or(0, xml_cost))
}

fn xml_cost(element: &DavXmlElement) -> usize {
    let mut cost = std::mem::size_of::<DavXmlElement>()
        .saturating_add(element.name.capacity())
        .saturating_add(element.prefix.as_ref().map_or(0, String::capacity))
        .saturating_add(element.namespace.as_ref().map_or(0, String::capacity))
        .saturating_add(
            element
                .children
                .capacity()
                .saturating_mul(std::mem::size_of::<DavXmlNode>()),
        );
    // BTreeMap nodes carry pointers and unused entry slots in addition to their strings.
    for (key, value) in element.namespaces.iter().chain(&element.attributes) {
        cost = cost
            .saturating_add(key.capacity())
            .saturating_add(value.capacity())
            .saturating_add(128);
    }
    for child in &element.children {
        cost = cost.saturating_add(match child {
            DavXmlNode::Element(child) => xml_cost(child),
            DavXmlNode::Text(text) | DavXmlNode::CData(text) | DavXmlNode::Comment(text) => {
                text.capacity()
            }
            DavXmlNode::ProcessingInstruction(name, value) => name
                .capacity()
                .saturating_add(value.as_ref().map_or(0, String::capacity)),
        });
    }
    cost
}
