//! Redaction helpers behind the client-facing storage diagnostics: connector field references and
//! secrets removed from driver messages.

/// Extract a safe connector field reference from the stable validation messages
/// emitted by the storage connector descriptor and credential boundaries.
/// Field names are descriptor ids, never user-provided values.
// aster-allow(message-classification): parses the connector field out of validation messages;
// tracked in https://github.com/AsterCommunity/AsterDrive/issues/801
pub(super) fn connector_validation_field(message: &str) -> Option<(String, &'static str)> {
    let (marker, scope) =
        if message.contains("static credentials") && message.contains("missing field") {
            ("missing field `", "static_credential")
        } else if message.contains("required provider option field '") {
            ("required provider option field '", "connector_config")
        } else if message.contains("provider option field '") {
            ("provider option field '", "connector_config")
        } else {
            return None;
        };
    let start = message.find(marker)? + marker.len();
    let field = &message[start..];
    let end = if marker.ends_with('`') {
        field.find('`')?
    } else {
        field.find('\'')?
    };
    let field = field[..end].trim();
    (!field.is_empty()).then(|| (field.to_string(), scope))
}

pub(super) fn sanitize_url_token(token: &str) -> String {
    let leading_len = token
        .chars()
        .take_while(|ch| matches!(ch, '(' | '[' | '\'' | '"' | '<'))
        .map(char::len_utf8)
        .sum::<usize>();
    let trailing_len = token
        .chars()
        .rev()
        .take_while(|ch| matches!(ch, '.' | ',' | ';' | ':' | ')' | ']' | '\'' | '"' | '>'))
        .map(char::len_utf8)
        .sum::<usize>();
    let split_at = token.len().saturating_sub(trailing_len);
    let (without_trailing, trailing) = token.split_at(split_at);
    let (leading, candidate) = without_trailing.split_at(leading_len.min(without_trailing.len()));

    let Ok(mut url) = url::Url::parse(candidate) else {
        return token.to_string();
    };

    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }

    if url.query().is_some() {
        let redacted_pairs = url
            .query_pairs()
            .map(|(key, value)| {
                let value = if is_sensitive_storage_query_key(&key) {
                    "[redacted]".into()
                } else {
                    value
                };
                (key.into_owned(), value.into_owned())
            })
            .collect::<Vec<_>>();
        url.set_query(None);
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in redacted_pairs {
                query.append_pair(&key, &value);
            }
        }
    }

    format!("{leading}{url}{trailing}")
}

fn is_sensitive_storage_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "sig"
            | "signature"
            | "x-amz-signature"
            | "awsaccesskeyid"
            | "access_key"
            | "secret_key"
            | "secretaccesskey"
            | "sharedaccesssignature"
            | "accountkey"
    )
}

pub(super) fn redact_key_value_after_marker(input: &str, marker: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(index) = rest.find(marker) {
        let (before, after_before) = rest.split_at(index);
        output.push_str(before);
        output.push_str(marker);
        output.push_str("[redacted]");

        let value_start = marker.len();
        let value = &after_before[value_start..];
        let value_end = value
            .find(|ch: char| {
                matches!(
                    ch,
                    ';' | '&' | ' ' | '\n' | '\r' | '\t' | '\'' | '"' | ')' | ']' | '>'
                )
            })
            .unwrap_or(value.len());
        let (redacted_value, after_value) = value.split_at(value_end);
        let _ = redacted_value;
        rest = after_value;
    }

    output.push_str(rest);
    output
}

/// Redacts bearer credentials in an Authorization header with optional ASCII whitespace.
pub(super) fn redact_authorization_bearer(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    const HEADER: &str = "authorization:";
    let header_lower = HEADER.to_ascii_lowercase();
    let mut rest = input;

    while let Some(index) = rest.to_ascii_lowercase().find(&header_lower) {
        let (before, after_before) = rest.split_at(index);
        output.push_str(before);
        let (actual_marker, after_header) = after_before.split_at(HEADER.len());
        output.push_str(actual_marker);
        let whitespace_len = after_header
            .chars()
            .take_while(|ch| ch.is_ascii_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        let (whitespace, after_whitespace) = after_header.split_at(whitespace_len);
        if !after_whitespace.to_ascii_lowercase().starts_with("bearer") {
            rest = after_header;
            continue;
        }
        let (bearer, after_bearer) = after_whitespace.split_at("bearer".len());
        if !after_bearer
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace())
        {
            rest = after_header;
            continue;
        }
        output.push_str(whitespace);
        output.push_str(bearer);
        let bearer_whitespace_len = after_bearer
            .chars()
            .take_while(|ch| ch.is_ascii_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        let (bearer_whitespace, value) = after_bearer.split_at(bearer_whitespace_len);
        output.push_str(bearer_whitespace);
        output.push_str("[redacted]");

        let value_end = value
            .find(|ch: char| {
                matches!(
                    ch,
                    ';' | '&' | ' ' | '\n' | '\r' | '\t' | '\'' | '"' | ')' | ']' | '>'
                )
            })
            .unwrap_or(value.len());
        rest = &value[value_end..];
    }

    output.push_str(rest);
    output
}
