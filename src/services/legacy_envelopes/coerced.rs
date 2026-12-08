//! The value earlier releases read for a key set through the environment.
//!
//! Releases before this one read environment overrides with config-rs 0.15's
//! `Environment::try_parsing(true)`: a value that parsed as a boolean (lowercased first), else an
//! `i64`, else an `f64`, was stored as that number and turned back into text when the key was
//! read (`Value::into_string`, the number's `Display`). A key such as `007123` was therefore used
//! as `7123`, a 20-digit key through the lossy `f64`, and `TRUE` as `true`; secrets those releases
//! sealed are sealed with that text. This release reads environment values as written, so the
//! reseal tries this form too.
//!
//! TODO(1.0): coerced forms of environment keys for the startup reseal; remove with the legacy
//! envelope reseal.

/// The text config-rs's `try_parsing` made of `value`, when it differs from `value`.
pub(super) fn coerced_form(value: &str) -> Option<String> {
    // The order and the parsers of config-rs 0.15.27, `Environment::collect` (src/env.rs).
    let coerced = if let Ok(parsed) = value.to_lowercase().parse::<bool>() {
        parsed.to_string()
    } else if let Ok(parsed) = value.parse::<i64>() {
        parsed.to_string()
    } else if let Ok(parsed) = value.parse::<f64>() {
        parsed.to_string()
    } else {
        return None;
    };
    (coerced != value).then_some(coerced)
}

#[cfg(test)]
mod tests {
    use super::coerced_form;

    #[test]
    fn coercion_follows_config_rs_order_and_display() {
        assert_eq!(coerced_form("TRUE").as_deref(), Some("true"));
        assert_eq!(coerced_form("true"), None);
        assert_eq!(coerced_form("007123").as_deref(), Some("7123"));
        assert_eq!(coerced_form("7123"), None);
        // Past i64's 19 digits the value goes through f64 and loses digits.
        assert_eq!(
            coerced_form("12345678901234567890123").as_deref(),
            Some("12345678901234568000000")
        );
        assert_eq!(coerced_form("1e3").as_deref(), Some("1000"));
        assert_eq!(coerced_form("not-a-number"), None);
        assert_eq!(coerced_form("0123456789abcdef"), None);
    }
}
