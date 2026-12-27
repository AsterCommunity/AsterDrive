//! 文件服务子模块：`common`。

use crate::errors::Result;
use crate::services::workspace::storage;
use aster_drive_model::entities::file;
use aster_forge_utils::http_validators;

const INLINE_SANDBOX_CSP: &str = "sandbox";

pub(crate) fn inline_sandbox_csp() -> &'static str {
    INLINE_SANDBOX_CSP
}

pub(crate) fn requires_inline_sandbox(mime_type: &str) -> bool {
    let normalized = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    // Generic XML can contain active XHTML/SVG namespaces too. +xml types use the same
    // document renderer; isolate all XML representations rather than trusting their labels.
    matches!(
        normalized.as_str(),
        "text/html" | "application/xml" | "text/xml"
    ) || normalized.ends_with("+xml")
}

pub(crate) fn ensure_personal_file_scope(file: &file::Model) -> Result<()> {
    storage::ensure_personal_file_scope(file)
}

pub(crate) fn if_none_match_matches_value(if_none_match: &str, etag_value: &str) -> bool {
    http_validators::if_none_match_header_matches(
        if_none_match,
        http_validators::Existence::Exists,
        Some(etag_value),
    ) == Ok(http_validators::EtagMatch::Matched)
        || if_none_match.split(',').any(|candidate| {
            candidate
                .trim()
                .trim_matches('"')
                .eq_ignore_ascii_case(etag_value)
        })
}

pub(crate) fn if_none_match_matches(if_none_match: &str, blob_hash: &str) -> bool {
    if_none_match_matches_value(if_none_match, blob_hash)
}

#[cfg(test)]
mod tests {
    use super::{if_none_match_matches_value, requires_inline_sandbox};

    #[test]
    fn dangerous_same_origin_inline_mime_types_require_sandbox() {
        assert!(requires_inline_sandbox("text/html"));
        assert!(requires_inline_sandbox("application/xhtml+xml"));
        assert!(requires_inline_sandbox("image/svg+xml"));
        assert!(requires_inline_sandbox("text/html; charset=utf-8"));
        assert!(requires_inline_sandbox("application/xml"));
        assert!(requires_inline_sandbox("text/xml; charset=UTF-8"));
        assert!(requires_inline_sandbox("application/custom+xml"));
        assert!(!requires_inline_sandbox("text/plain"));
        assert!(!requires_inline_sandbox("application/pdf"));
    }

    #[test]
    fn if_none_match_matches_value_preserves_case_insensitive_blob_hash_matching() {
        assert!(if_none_match_matches_value(
            r#""ABCDEF123456""#,
            "abcdef123456"
        ));
        assert!(if_none_match_matches_value(
            r#""other", "ABCDEF123456""#,
            "abcdef123456"
        ));
        assert!(!if_none_match_matches_value(
            r#"W/"ABCDEF123456""#,
            "abcdef123456"
        ));
    }
}
