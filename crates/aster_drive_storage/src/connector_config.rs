//! Plugin-safe connector identity and persisted configuration envelope.
//!
//! Core services treat `values` as opaque after generic schema validation. A
//! connector owns deserialization into its private typed config, semantic
//! validation, schema upgrades, and runtime-driver construction.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use aster_forge_utils::reverse_dns::{ReverseDns, ReverseDnsError};

/// Envelope layout version for persisted connector configuration payloads.
///
/// Decoders reject any envelope whose `format_version` differs from this
/// value instead of guessing at an unknown layout.
pub const CONNECTOR_CONFIG_FORMAT_VERSION: u32 = 1;

/// Scalar value accepted by connector config and action field contracts.
///
/// Complex values must be decomposed into named descriptor fields so the
/// admin UI and backend validator share an inspectable schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum StorageConnectorFieldValue {
    /// A `true`/`false` switch.
    Boolean(bool),
    /// A signed 64-bit integer (counts, limits, sizes).
    Integer(i64),
    /// Free-form text, typically a path, bucket, or identifier.
    String(String),
}

/// Declare every connector field once while keeping persistence channels
/// structurally separate.
///
/// Only `config` fields become members of the serde config struct. Static and
/// application credentials contribute descriptor fields but can never be
/// serialized into the connector config envelope.
#[macro_export]
macro_rules! storage_connector_schema {
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            config {
                $(
                    $(#[$field_meta:meta])*
                    $field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr
                ),* $(,)?
            }
            credentials none
        }
    ) => {
        $crate::storage_connector_schema_impl! {
            $(#[$struct_meta])*
            $visibility struct $name {
                config {
                    $(
                        $(#[$field_meta])*
                        $field_visibility $field: $field_type => $descriptor
                    ),*
                }
                credential_mode = $crate::StorageConnectorCredentialMode::None;
                credentials {}
            }
        }
    };
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            config {
                $(
                    $(#[$field_meta:meta])*
                    $field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr
                ),* $(,)?
            }
            credentials static $credential_name:ident {
                $(
                    $(#[$credential_field_meta:meta])*
                    $credential_field_visibility:vis $credential_field:ident: $credential_field_type:ty => $credential_descriptor:expr
                ),* $(,)?
            }
        }
    ) => {
        $crate::storage_connector_schema_impl! {
            $(#[$struct_meta])*
            $visibility struct $name {
                config {
                    $(
                        $(#[$field_meta])*
                        $field_visibility $field: $field_type => $descriptor
                    ),*
                }
                credential_mode = $crate::StorageConnectorCredentialMode::StaticSecret;
                credentials $credential_name {
                    $(
                        $(#[$credential_field_meta])*
                        $credential_field_visibility $credential_field: $credential_field_type => $credential_descriptor
                    ),*
                }
            }
        }
    };
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            config {
                $(
                    $(#[$field_meta:meta])*
                    $field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr
                ),* $(,)?
            }
            credentials authorization_application $credential_name:ident {
                $(
                    $(#[$credential_field_meta:meta])*
                    $credential_field_visibility:vis $credential_field:ident: $credential_field_type:ty => $credential_descriptor:expr
                ),* $(,)?
            }
        }
    ) => {
        $crate::storage_connector_schema_impl! {
            $(#[$struct_meta])*
            $visibility struct $name {
                config {
                    $(
                        $(#[$field_meta])*
                        $field_visibility $field: $field_type => $descriptor
                    ),*
                }
                credential_mode = $crate::StorageConnectorCredentialMode::OauthDelegated;
                credentials $credential_name {
                    $(
                        $(#[$credential_field_meta])*
                        $credential_field_visibility $credential_field: $credential_field_type => $credential_descriptor
                    ),*
                }
            }
        }
    };
}

/// Declare a typed connector action input and its descriptor fields together.
///
/// Action values are ephemeral and every declared field must use
/// [`crate::StorageConnectorFieldScope::ActionInput`]. Keeping the serde struct and
/// descriptor declarations in one macro prevents plugin UI metadata from
/// drifting away from the connector's actual decoder.
#[macro_export]
macro_rules! storage_connector_action_schema {
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            $($field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr),* $(,)?
        }
    ) => {
        $(#[$struct_meta])*
        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct $name {
            $(
                $field_visibility $field: $field_type,
            )*
        }

        impl $crate::StorageConnectorActionSchema for $name {
            fn action_fields() -> Vec<$crate::StorageConnectorFieldDescriptor> {
                vec![
                    $(
                        {
                            let descriptor: $crate::StorageConnectorFieldDescriptor = $descriptor;
                            assert_eq!(
                                descriptor.name,
                                stringify!($field),
                                "connector action descriptor field name must match its serde field"
                            );
                            assert_eq!(
                                descriptor.scope,
                                $crate::StorageConnectorFieldScope::ActionInput,
                                "connector action fields must use the action_input scope"
                            );
                            descriptor
                        }
                    ),*
                ]
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! storage_connector_schema_impl {
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            config {
                $(
                    $(#[$field_meta:meta])*
                    $field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr
                ),* $(,)?
            }
            credential_mode = $credential_mode:expr;
            credentials {
                $(
                    $credential_field:ident => $credential_descriptor:expr
                ),* $(,)?
            }
        }
    ) => {
        $(#[$struct_meta])*
        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct $name {
            $(
                $(#[$field_meta])*
                $field_visibility $field: $field_type,
            )*
        }

        impl $crate::StorageConnectorConfigSchema for $name {
            fn connector_config_fields() -> Vec<$crate::StorageConnectorFieldDescriptor> {
                vec![
                    $(
                        {
                            let descriptor: $crate::StorageConnectorFieldDescriptor = $descriptor;
                            assert_eq!(
                                descriptor.name,
                                stringify!($field),
                                "connector config descriptor field name must match its serde field"
                            );
                            descriptor
                        }
                    ),*
                ]
            }

            fn credential_mode() -> $crate::StorageConnectorCredentialMode {
                $credential_mode
            }

            fn credential_fields() -> Vec<$crate::StorageConnectorFieldDescriptor> {
                vec![
                    $(
                        {
                            let descriptor: $crate::StorageConnectorFieldDescriptor = $credential_descriptor;
                            assert_eq!(
                                descriptor.name,
                                stringify!($credential_field),
                                "credential descriptor name must match its declared field"
                            );
                            descriptor
                        }
                    ),*
                ]
            }
        }
    };
    (
        $(#[$struct_meta:meta])*
        $visibility:vis struct $name:ident {
            config {
                $(
                    $(#[$field_meta:meta])*
                    $field_visibility:vis $field:ident: $field_type:ty => $descriptor:expr
                ),* $(,)?
            }
            credential_mode = $credential_mode:expr;
            credentials $credential_name:ident {
                $(
                    $(#[$credential_field_meta:meta])*
                    $credential_field_visibility:vis $credential_field:ident: $credential_field_type:ty => $credential_descriptor:expr
                ),* $(,)?
            }
        }
    ) => {
        $(#[$struct_meta])*
        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct $name {
            $(
                $(#[$field_meta])*
                $field_visibility $field: $field_type,
            )*
        }

        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct $credential_name {
            $(
                $(#[$credential_field_meta])*
                $credential_field_visibility $credential_field: $credential_field_type,
            )*
        }

        impl $crate::StorageConnectorConfigSchema for $name {
            fn connector_config_fields() -> Vec<$crate::StorageConnectorFieldDescriptor> {
                vec![
                    $(
                        {
                            let descriptor: $crate::StorageConnectorFieldDescriptor = $descriptor;
                            assert_eq!(
                                descriptor.name,
                                stringify!($field),
                                "connector config descriptor field name must match its serde field"
                            );
                            descriptor
                        }
                    ),*
                ]
            }

            fn credential_mode() -> $crate::StorageConnectorCredentialMode {
                $credential_mode
            }

            fn credential_fields() -> Vec<$crate::StorageConnectorFieldDescriptor> {
                vec![
                    $(
                        {
                            let descriptor: $crate::StorageConnectorFieldDescriptor = $credential_descriptor;
                            assert_eq!(
                                descriptor.name,
                                stringify!($credential_field),
                                "credential descriptor field name must match its serde field"
                            );
                            descriptor
                        }
                    ),*
                ]
            }
        }
    };
}

/// Stable connector/plugin identifier.
///
/// Built-in connectors use reverse-DNS identifiers such as
/// `asterdrive.storage.local`; dynamically loaded plugins use their own reverse-DNS
/// namespace. The value is validated by Forge's [`ReverseDns`]: a literal is checked at
/// compile time and a runtime value is parsed once at the boundary, so an unvalidated id
/// cannot exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(ToSchema),
    schema(value_type = String)
)]
pub struct ConnectorId(ReverseDns);

impl ConnectorId {
    /// A literal connector id, validated at compile time in a `const` item.
    ///
    /// # Panics
    ///
    /// When `value` is not a reverse-DNS identifier; in a `const` item that is a compile error.
    #[must_use]
    pub const fn new(value: &'static str) -> Self {
        Self(ReverseDns::new(value))
    }

    /// Validates a runtime connector id (a plugin registration or a stored value).
    ///
    /// # Errors
    ///
    /// [`ReverseDnsError`] naming the rule the value broke; it never repeats the value.
    pub fn parse(value: &str) -> Result<Self, ReverseDnsError> {
        ReverseDns::parse(value).map(Self)
    }

    /// Returns the identifier text.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl<'de> Deserialize<'de> for ConnectorId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value)
            .map_err(|error| serde::de::Error::custom(format!("invalid connector id: {error}")))
    }
}

impl fmt::Display for ConnectorId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Persisted configuration for exactly one connector.
///
/// A storage policy currently has one active connector, so a map of historical
/// namespaces would only create ambiguous ownership. If the connector is
/// temporarily unavailable, this entire envelope is preserved byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(ToSchema),
    schema(bound = "")
)]
pub struct ConnectorConfigEnvelope<T = BTreeMap<String, serde_json::Value>> {
    /// Envelope layout version; decoders expect [`CONNECTOR_CONFIG_FORMAT_VERSION`].
    pub format_version: u32,
    /// Connector that owns and can decode `values`.
    pub connector_id: ConnectorId,
    /// Connector-owned schema version that interprets `values`.
    pub schema_version: u32,
    /// Connector-owned configuration payload, opaque to AsterDrive core.
    #[cfg_attr(
        all(debug_assertions, feature = "openapi"),
        schema(value_type = BTreeMap<String, StorageConnectorFieldValue>)
    )]
    pub values: T,
}

impl<T> ConnectorConfigEnvelope<T> {
    /// Builds an envelope stamped with the current [`CONNECTOR_CONFIG_FORMAT_VERSION`].
    pub fn new(connector_id: ConnectorId, schema_version: u32, values: T) -> Self {
        Self {
            format_version: CONNECTOR_CONFIG_FORMAT_VERSION,
            connector_id,
            schema_version,
            values,
        }
    }
}

/// Failure modes of the connector config codec.
#[derive(Debug)]
pub enum ConnectorConfigCodecError {
    /// The payload is not valid JSON or does not fit the typed schema.
    InvalidJson(serde_json::Error),
    /// Envelope layout version differs from [`CONNECTOR_CONFIG_FORMAT_VERSION`].
    FormatVersionMismatch {
        /// Layout version this build was compiled with.
        expected: u32,
        /// Layout version stored in the payload.
        actual: u32,
    },
    /// The envelope was persisted by a different connector than expected.
    ConnectorIdMismatch {
        /// Identifier the caller expected.
        expected: String,
        /// Identifier stored in the payload.
        actual: String,
    },
    /// The stored connector schema version differs from the expected value.
    SchemaVersionMismatch {
        /// Schema version the caller expects.
        expected: u32,
        /// Schema version stored in the payload.
        actual: u32,
    },
}

impl fmt::Display for ConnectorConfigCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(error) => write!(formatter, "invalid connector config JSON: {error}"),
            Self::FormatVersionMismatch { expected, actual } => write!(
                formatter,
                "connector config format version mismatch: expected {expected}, got {actual}"
            ),
            Self::ConnectorIdMismatch { expected, actual } => write!(
                formatter,
                "connector config id mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::SchemaVersionMismatch { expected, actual } => write!(
                formatter,
                "connector config schema version mismatch: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for ConnectorConfigCodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidJson(error) => Some(error),
            Self::FormatVersionMismatch { .. }
            | Self::ConnectorIdMismatch { .. }
            | Self::SchemaVersionMismatch { .. } => None,
        }
    }
}

/// Serializes connector-owned values into the versioned persistence envelope.
///
/// Version and identifier fields are stamped automatically; the identifier is
/// not re-validated here, so callers should pass one that already passed
/// [`ConnectorId::validate`]. Returns
/// [`ConnectorConfigCodecError::InvalidJson`] when the values cannot be
/// represented as JSON.
pub fn encode_connector_config<T: Serialize>(
    connector_id: ConnectorId,
    schema_version: u32,
    values: T,
) -> Result<String, ConnectorConfigCodecError> {
    serde_json::to_string(&ConnectorConfigEnvelope::new(
        connector_id,
        schema_version,
        values,
    ))
    .map_err(ConnectorConfigCodecError::InvalidJson)
}

/// Decodes a persisted envelope back into typed connector values.
///
/// All three ownership markers must match — envelope format version, connector
/// identifier, and connector schema version — otherwise a mismatch error is
/// returned, so a payload written by another connector or schema is never
/// silently interpreted by this one. JSON or schema failures map to
/// [`ConnectorConfigCodecError::InvalidJson`].
pub fn decode_connector_config<'a, T: Deserialize<'a>>(
    raw: &'a str,
    expected_connector_id: &ConnectorId,
    expected_schema_version: u32,
) -> Result<T, ConnectorConfigCodecError> {
    let envelope: ConnectorConfigEnvelope<T> =
        serde_json::from_str(raw).map_err(ConnectorConfigCodecError::InvalidJson)?;
    if envelope.format_version != CONNECTOR_CONFIG_FORMAT_VERSION {
        return Err(ConnectorConfigCodecError::FormatVersionMismatch {
            expected: CONNECTOR_CONFIG_FORMAT_VERSION,
            actual: envelope.format_version,
        });
    }
    if &envelope.connector_id != expected_connector_id {
        return Err(ConnectorConfigCodecError::ConnectorIdMismatch {
            expected: expected_connector_id.as_str().to_string(),
            actual: envelope.connector_id.as_str().to_string(),
        });
    }
    if envelope.schema_version != expected_schema_version {
        return Err(ConnectorConfigCodecError::SchemaVersionMismatch {
            expected: expected_schema_version,
            actual: envelope.schema_version,
        });
    }
    Ok(envelope.values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_id_accepts_builtin_and_plugin_namespaces() {
        for value in [
            "asterdrive.storage.local",
            "asterdrive.storage.s3",
            "com.example.archive_storage",
            "io.example.storage-v2",
        ] {
            let parsed = ConnectorId::parse(value).unwrap();
            assert_eq!(parsed.as_str(), value);
        }
    }

    #[test]
    fn connector_id_rejects_ambiguous_or_nonportable_values() {
        for value in [
            "S3",
            ".example.storage",
            "example.storage.",
            "example..storage",
            "example/storage",
            "存储.plugin",
            "single",
        ] {
            assert!(ConnectorId::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn connector_id_deserialization_rejects_malformed_stored_values() {
        let error = serde_json::from_str::<ConnectorId>(r#""INVALID ID""#).unwrap_err();
        assert!(
            error.to_string().contains("invalid connector id"),
            "{error}"
        );
    }

    #[test]
    fn connector_config_envelope_round_trips_unknown_values() {
        let envelope = ConnectorConfigEnvelope::new(
            ConnectorId::new("com.example.storage"),
            17,
            BTreeMap::from([(
                "opaque".to_string(),
                serde_json::json!({"nested": [1, true, "value"]}),
            )]),
        );

        let json = serde_json::to_string(&envelope).unwrap();
        let parsed: ConnectorConfigEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, envelope);
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TypedConfig {
        base_path: String,
    }

    #[test]
    fn typed_codec_round_trips_and_rejects_contract_mismatches() {
        let connector_id = ConnectorId::new("com.example.storage");
        let raw = encode_connector_config(
            connector_id.clone(),
            4,
            TypedConfig {
                base_path: "archive".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            decode_connector_config::<TypedConfig>(&raw, &connector_id, 4).unwrap(),
            TypedConfig {
                base_path: "archive".to_string()
            }
        );
        assert!(matches!(
            decode_connector_config::<TypedConfig>(&raw, &ConnectorId::new("com.example.other"), 4),
            Err(ConnectorConfigCodecError::ConnectorIdMismatch { .. })
        ));
        assert!(matches!(
            decode_connector_config::<TypedConfig>(&raw, &connector_id, 5),
            Err(ConnectorConfigCodecError::SchemaVersionMismatch { .. })
        ));
    }

    /// A stored envelope whose connector id breaks the reverse-DNS rules fails decoding with the
    /// rule that broke, never silently falling back.
    #[test]
    fn stored_envelope_with_malformed_connector_id_fails_actionably() {
        let raw =
            r#"{"format_version":1,"connector_id":"INVALID ID","schema_version":1,"values":{}}"#;
        let error = decode_connector_config::<TypedConfig>(
            raw,
            &ConnectorId::new("com.example.storage"),
            1,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("invalid connector id"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("must start with a lowercase ASCII letter"),
            "{error}"
        );
    }
}
