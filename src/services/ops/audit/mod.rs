//! 审计日志记录、查询和展示服务。

mod context;
mod cursor;
mod details;
mod export;
mod filters;
mod manager;
mod models;
mod presentation;
mod query;
#[cfg(test)]
mod tests;

pub use aster_drive_model::types::{AuditAction, AuditEntityType};
pub use context::{AuditContext, AuditRequestInfo};
pub use cursor::AuditLogPageQuery;
pub use details::{
    AdminBlobMaintenanceAuditDetails, AdminCreateUserDetails, AdminForceDeleteUserDetails,
    AdminTaskCleanupAuditDetails, AdminUpdateUserDetails, ArchiveSelectionAuditDetails,
    AuthSessionAuditDetails, BatchDeleteDetails, BatchTransferDetails, ConfigActionDetails,
    ConfigUpdateDetails, ExternalAuthUnlinkAuditDetails, FileAccessTokenAuditDetails,
    FileVersionAuditDetails, FolderPolicyAuditDetails, FollowerBindingAuditDetails,
    FollowerObjectAuditDetails, FollowerStorageTargetAuditDetails, InvitationAuditDetails,
    LockAuditDetails, LockCleanupAuditDetails, MailAuditDetails, MfaChallengeAuditDetails,
    MfaEmailCodeAuditDetails, PolicyGroupAuditDetails, PolicyGroupMigrationDetails,
    PropertyAuditDetails, RemoteEnrollmentAuditDetails, RemoteNodeAuditDetails,
    RemoteNodeConnectionAuditDetails, RemoteNodeEnrollmentTokenAuditDetails,
    RemoteNodeParamTestAuditDetails, RemoteStorageTargetAuditDetails,
    RemoteStorageTargetDeleteAuditDetails, ShareBatchDeleteDetails, ShareCreateAuditDetails,
    ShareDeleteAuditDetails, ShareUpdateDetails, StoragePolicyActionAuditDetails,
    StoragePolicyAuditDetails, StoragePolicyPromotionAuditDetails, TagAssignmentAuditDetails,
    TagAuditDetails, TaskCancelAuditDetails, TaskRetryAuditDetails, TeamAuditDetails,
    TeamCleanupAuditDetails, TeamMemberAddAuditDetails, TeamMemberRemoveAuditDetails,
    TeamMemberUpdateAuditDetails, TrashPurgeAllAuditDetails, UploadCancelAuditDetails,
    UserAvatarSourceAuditDetails, UserAvatarUploadAuditDetails, UserLoginAuditDetails,
    UserMfaManageAuditDetails, UserPreferencesAuditDetails, UserProfileAuditDetails,
    UserWopiInfoAuditDetails, WorkspaceTransferCopyDetails, WorkspaceTransferMoveDetails,
    WorkspaceTransferScopeDetails, details,
};
pub use export::{
    AUDIT_CSV_EXPORT_MAX_ROWS, AuditExportKind, PreparedAuditCsvExport, prepare_csv_export,
};
pub use filters::{AuditLogFilterQuery, AuditLogFilters};
pub(crate) use manager::record_prechecked;
pub use manager::{
    AuditLogInput, flush, log, log_required, log_with_details, log_with_transaction,
    log_with_writer_and_config, record_in, should_record, should_record_with_config,
};
pub use models::{AuditLogEntry, AuditPresentation, AuditPresentationMessage, TeamAuditEntryInfo};
pub use presentation::{sanitize_details, sanitize_entity_name};
pub use query::{cleanup_expired, query, query_team_entries};

pub(crate) use export::neutralize_csv_formula;
