//! 认证服务子模块：`validation`。

use crate::errors::{AsterError, Result};

pub(crate) fn validate_username(username: &str) -> Result<()> {
    let len = username.len();
    if len < 4 {
        return Err(AsterError::validation_error(
            "username must be at least 4 characters",
        ));
    }
    if len > 16 {
        return Err(AsterError::validation_error(
            "username must be at most 16 characters",
        ));
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(AsterError::validation_error(
            "username may only contain letters, numbers, underscores and hyphens",
        ));
    }
    Ok(())
}

pub(crate) fn validate_email(email: &str) -> Result<()> {
    aster_forge_validation::email::validate_email(email).map_err(AsterError::from)
}

pub(crate) fn validate_password(password: &str) -> Result<()> {
    if password.len() < 8 {
        return Err(AsterError::validation_error(
            "password must be at least 8 characters",
        ));
    }
    if password.len() > 128 {
        return Err(AsterError::validation_error(
            "password must be at most 128 characters",
        ));
    }
    Ok(())
}

/// The canonical form of a username: trimmed, checked against Drive's policy and
/// ASCII-lowercased, as stored (usernames are case-insensitive).
pub(crate) fn normalize_username(username: &str) -> Result<String> {
    USERNAME_POLICY
        .parse(username)
        .map(aster_forge_validation::username::Username::into_string)
        .map_err(AsterError::from)
}

/// Drive's username policy: 4 to 16 ASCII letters, digits, `_` and `-`. The canonical identities
/// migration applies the same policy.
pub(crate) const USERNAME_POLICY: aster_forge_validation::username::UsernamePolicy =
    aster_forge_validation::username::UsernamePolicy::ASCII_4_TO_16;

pub(crate) fn normalize_email(email: &str) -> Result<String> {
    aster_forge_validation::email::NormalizedEmail::parse(email)
        .map(aster_forge_validation::email::NormalizedEmail::into_string)
        .map_err(AsterError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_rejects_controls_before_trimming_without_changing_normal_addresses() {
        for value in [
            "a\nb@example.com",
            "a@example.com\r\n",
            "a\0b@example.com",
            "a\u{85}b@example.com",
        ] {
            assert!(normalize_email(value).is_err());
            assert!(validate_email(value).is_err());
        }
        assert_eq!(
            normalize_email(" Alice@Example.COM ").unwrap(),
            "alice@example.com"
        );
    }
}
