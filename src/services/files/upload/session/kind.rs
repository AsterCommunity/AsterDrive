//! Upload session data-plane validation.

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{Result, upload_assembly_error_with_code};
use aster_drive_model::entities::upload_session;
use aster_drive_model::types::{
    UploadChunkOrdering, UploadScheduling, UploadSessionKind, UploadTransport,
};

pub(crate) fn resolve_upload_session_kind(
    session: &upload_session::Model,
) -> Result<UploadSessionKind> {
    validate_persisted_kind(session)
}

pub(crate) fn validate_persisted_kind(
    session: &upload_session::Model,
) -> Result<UploadSessionKind> {
    let kind = session.session_kind;
    // Completed sessions replay their committed result; resumable objects have
    // transferred ownership to the permanent blob and no longer have a temp key.
    if session.status == aster_drive_model::types::UploadSessionStatus::Completed
        && matches!(
            kind,
            UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable
        )
        && session.object_temp_key.is_none()
    {
        return Ok(kind);
    }
    let has_multipart_id = session.object_multipart_id.is_some();
    let expects_multipart_id = matches!(
        kind,
        UploadSessionKind::ProviderRelayMultipart
            | UploadSessionKind::ProviderPresignedMultipart
            | UploadSessionKind::RemoteRelayMultipart
            | UploadSessionKind::RemotePresignedMultipart
    );
    if expects_multipart_id != has_multipart_id {
        return Err(corrupted(format!(
            "session kind {} does not match multipart fields",
            kind.as_str()
        )));
    }
    let expects_temp_key = matches!(
        kind,
        UploadSessionKind::ProviderRelayMultipart
            | UploadSessionKind::ProviderPresignedSingle
            | UploadSessionKind::ProviderPresignedMultipart
            | UploadSessionKind::RemoteRelayMultipart
            | UploadSessionKind::RemotePresignedSingle
            | UploadSessionKind::RemotePresignedMultipart
            | UploadSessionKind::ProviderDirectResumable
            | UploadSessionKind::ProviderRelayResumable
    );
    if expects_temp_key != session.object_temp_key.is_some() {
        return Err(corrupted(format!(
            "session kind {} does not match temporary object fields",
            kind.as_str()
        )));
    }
    let expects_provider_session = matches!(
        kind,
        UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable
    );
    if expects_provider_session != session.provider_session_ciphertext.is_some() {
        return Err(corrupted(format!(
            "session kind {} does not match provider session metadata",
            kind.as_str()
        )));
    }
    Ok(kind)
}

fn corrupted(message: impl Into<String>) -> crate::errors::AsterError {
    upload_assembly_error_with_code(ApiErrorCode::UploadSessionCorrupted, message)
}

pub(crate) fn mode_for_kind(kind: UploadSessionKind) -> UploadTransport {
    match kind {
        UploadSessionKind::Stream => UploadTransport::Stream,
        UploadSessionKind::ProviderPresignedSingle | UploadSessionKind::RemotePresignedSingle => {
            UploadTransport::Presigned
        }
        UploadSessionKind::ProviderPresignedMultipart
        | UploadSessionKind::RemotePresignedMultipart => UploadTransport::PresignedMultipart,
        UploadSessionKind::ProviderDirectResumable => UploadTransport::ProviderResumable,
        UploadSessionKind::OffsetStaging
        | UploadSessionKind::StreamStaging
        | UploadSessionKind::ProviderRelayMultipart
        | UploadSessionKind::RemoteRelayMultipart
        | UploadSessionKind::ProviderRelayResumable => UploadTransport::Chunked,
    }
}

pub(crate) fn scheduling_for_kind(kind: UploadSessionKind) -> Option<UploadScheduling> {
    match kind {
        UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable => {
            Some(UploadScheduling {
                chunk_ordering: UploadChunkOrdering::Sequential,
                max_chunk_concurrency: 1,
            })
        }
        UploadSessionKind::OffsetStaging
        | UploadSessionKind::StreamStaging
        | UploadSessionKind::ProviderRelayMultipart
        | UploadSessionKind::ProviderPresignedMultipart
        | UploadSessionKind::RemoteRelayMultipart
        | UploadSessionKind::RemotePresignedMultipart => Some(UploadScheduling {
            chunk_ordering: UploadChunkOrdering::Unordered,
            max_chunk_concurrency: 16,
        }),
        UploadSessionKind::ProviderPresignedSingle | UploadSessionKind::RemotePresignedSingle => {
            None
        }
        UploadSessionKind::Stream => None,
    }
}

pub(crate) const fn data_plane_label_for_kind(kind: UploadSessionKind) -> &'static str {
    match kind {
        UploadSessionKind::Stream => "streaming_direct",
        UploadSessionKind::OffsetStaging | UploadSessionKind::StreamStaging => "staged",
        UploadSessionKind::ProviderRelayMultipart | UploadSessionKind::RemoteRelayMultipart => {
            "connector_multipart"
        }
        UploadSessionKind::ProviderRelayResumable => "provider_relay",
        UploadSessionKind::ProviderPresignedSingle
        | UploadSessionKind::ProviderPresignedMultipart
        | UploadSessionKind::RemotePresignedSingle
        | UploadSessionKind::RemotePresignedMultipart
        | UploadSessionKind::ProviderDirectResumable => "client_direct",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        data_plane_label_for_kind, mode_for_kind, scheduling_for_kind, validate_persisted_kind,
    };
    use aster_drive_model::entities::upload_session;
    use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus, UploadTransport};

    /// Build an upload-session fixture with required placement bindings and the state under test.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn session(
        kind: UploadSessionKind,
        object_temp_key: Option<&str>,
        object_multipart_id: Option<&str>,
    ) -> upload_session::Model {
        let now = chrono::Utc::now();
        upload_session::Model {
            id: "kind-test".to_string(),
            user_id: 1,
            team_id: None,
            frontend_client_id: None,
            filename: "kind-test.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            total_size: 10,
            chunk_size: 5,
            total_chunks: 2,
            received_count: 0,
            folder_id: None,
            policy_id: 1,
            placement_profile_id: 1,
            placement_rule_id: None,
            placement_revision: 1,
            placement_execution_preference: "automatic".to_string(),
            status: UploadSessionStatus::Uploading,
            session_kind: kind,
            object_temp_key: object_temp_key.map(str::to_string),
            object_multipart_id: object_multipart_id.map(str::to_string),
            provider_session_ciphertext: None,
            file_id: None,
            created_at: now,
            expires_at: now + chrono::Duration::hours(1),
            updated_at: now,
        }
    }

    #[test]
    fn mode_for_kind_covers_presigned_and_chunked_data_planes() {
        assert_eq!(
            mode_for_kind(UploadSessionKind::Stream),
            UploadTransport::Stream
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::ProviderPresignedSingle),
            UploadTransport::Presigned
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::RemotePresignedSingle),
            UploadTransport::Presigned
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::ProviderPresignedMultipart),
            UploadTransport::PresignedMultipart
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::RemotePresignedMultipart),
            UploadTransport::PresignedMultipart
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::OffsetStaging),
            UploadTransport::Chunked
        );
        assert_eq!(
            mode_for_kind(UploadSessionKind::ProviderRelayResumable),
            UploadTransport::Chunked
        );
    }

    #[test]
    fn data_plane_labels_cover_every_persisted_session_kind() {
        for (kind, expected) in [
            (UploadSessionKind::Stream, "streaming_direct"),
            (UploadSessionKind::OffsetStaging, "staged"),
            (UploadSessionKind::StreamStaging, "staged"),
            (
                UploadSessionKind::ProviderRelayMultipart,
                "connector_multipart",
            ),
            (
                UploadSessionKind::RemoteRelayMultipart,
                "connector_multipart",
            ),
            (UploadSessionKind::ProviderRelayResumable, "provider_relay"),
            (UploadSessionKind::ProviderPresignedSingle, "client_direct"),
            (
                UploadSessionKind::ProviderPresignedMultipart,
                "client_direct",
            ),
            (UploadSessionKind::RemotePresignedSingle, "client_direct"),
            (UploadSessionKind::RemotePresignedMultipart, "client_direct"),
            (UploadSessionKind::ProviderDirectResumable, "client_direct"),
        ] {
            assert_eq!(data_plane_label_for_kind(kind), expected);
        }
    }

    #[test]
    fn persisted_kind_validation_rejects_incompatible_fields() {
        assert!(
            validate_persisted_kind(&session(
                UploadSessionKind::ProviderRelayMultipart,
                Some("files/temp"),
                None
            ))
            .is_err()
        );
        assert!(
            validate_persisted_kind(&session(
                UploadSessionKind::ProviderRelayMultipart,
                None,
                Some("multipart")
            ))
            .is_err()
        );
        assert!(
            validate_persisted_kind(&session(
                UploadSessionKind::ProviderPresignedSingle,
                None,
                None
            ))
            .is_err()
        );
    }

    #[test]
    fn provider_resumable_kinds_require_temp_key_and_encrypted_session_metadata() {
        for kind in [
            UploadSessionKind::ProviderDirectResumable,
            UploadSessionKind::ProviderRelayResumable,
        ] {
            let mut valid = session(kind, Some("files/temp"), None);
            valid.provider_session_ciphertext = Some("encrypted-upload-url".to_string());
            assert!(validate_persisted_kind(&valid).is_ok());
            assert!(validate_persisted_kind(&session(kind, Some("files/temp"), None)).is_err());
            let scheduling = scheduling_for_kind(kind).expect("provider upload is resumable");
            assert_eq!(scheduling.max_chunk_concurrency, 1);
        }
        assert!(
            validate_persisted_kind(&session(
                UploadSessionKind::ProviderRelayResumable,
                Some("files/temp"),
                None
            ))
            .is_err()
        );
    }
    #[test]
    fn completed_provider_session_accepts_transferred_object_ownership() {
        for kind in [
            UploadSessionKind::ProviderDirectResumable,
            UploadSessionKind::ProviderRelayResumable,
        ] {
            let mut row = session(kind, None, None);
            row.status = UploadSessionStatus::Completed;
            row.file_id = Some(17);
            assert_eq!(validate_persisted_kind(&row).unwrap(), kind);
            row.status = UploadSessionStatus::Assembling;
            assert!(validate_persisted_kind(&row).is_err());
        }
    }
}
