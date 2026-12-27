//! Typed Settings for background work, archive processing and resource limits.

use aster_forge_tasks::{RetentionDays, UpkeepInterval};
use aster_forge_utils::setting::{Bounded, NonNegative, Positive, Switch};

use crate::config::definitions::{
    CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD, CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT,
    CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW, CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK,
    CONFIG_CATEGORY_RUNTIME_LIMITS, CONFIG_CATEGORY_RUNTIME_MAIL,
    CONFIG_CATEGORY_RUNTIME_MAINTENANCE, CONFIG_CATEGORY_RUNTIME_SHARE_STREAM,
    CONFIG_CATEGORY_STORAGE, Product,
};
use crate::config::settings::{
    AttemptsBounds, ClusterConcurrency, IdleDispatchInterval, ListLimitBounds,
    ShareStreamTtlBounds, TaskConcurrencyBounds,
};

aster_forge_config::define_config_group! {
    /// The runtime settings of this domain.
    pub group Operations: ConfigGroup<Product>;
    /// Seconds between mail outbox dispatch polls
    pub const MAIL_OUTBOX_DISPATCH_INTERVAL_SECS: Bounded<Positive> = ("mail_outbox_dispatch_interval_secs", Bounded::new::<5>)
        .i18n("settings_item_mail_outbox_dispatch_interval_secs_label", "settings_item_mail_outbox_dispatch_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_MAIL)
        .described("Seconds between mail outbox dispatch polls");
    /// Days a delivered, failed or superseded mail outbox row is kept; 0 keeps them forever; read by Forge's mail outbox upkeep on every run
    pub const MAIL_OUTBOX_RETENTION_DAYS: RetentionDays = ("mail_outbox_retention_days", RetentionDays::new::<30>)
        .i18n("settings_item_mail_outbox_retention_days_label", "settings_item_mail_outbox_retention_days_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_MAIL)
        .described("Days a delivered, failed or superseded mail outbox row is kept; 0 keeps them forever; read by Forge's mail outbox upkeep on every run");
    /// Seconds between background task dispatch polls; must stay below the 180-second task snapshot freshness window
    pub const BACKGROUND_TASK_DISPATCH_INTERVAL_SECS: Bounded<IdleDispatchInterval> = ("background_task_dispatch_interval_secs", Bounded::new::<5>)
        .i18n("settings_item_background_task_dispatch_interval_secs_label", "settings_item_background_task_dispatch_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Seconds between background task dispatch polls; must stay below the 180-second task snapshot freshness window");
    /// Maximum seconds between background task dispatch polls after idle backoff; must stay below the 180-second task snapshot freshness window
    pub const BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS: Bounded<IdleDispatchInterval> = ("background_task_dispatch_idle_max_interval_secs", Bounded::new::<60>)
        .i18n("settings_item_background_task_dispatch_idle_max_interval_secs_label", "settings_item_background_task_dispatch_idle_max_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum seconds between background task dispatch polls after idle backoff; must stay below the 180-second task snapshot freshness window");
    /// Authoritative cluster-wide fallback concurrency limit; zero means no shared limit
    pub const TASK_FALLBACK_CLUSTER_CONCURRENCY: Bounded<ClusterConcurrency> = ("task_fallback_cluster_concurrency", Bounded::new::<0>)
        .i18n("settings_item_task_fallback_cluster_concurrency_label", "settings_item_task_fallback_cluster_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Authoritative cluster-wide fallback concurrency limit; zero means no shared limit");
    /// Authoritative cluster-wide archive concurrency limit; zero means no shared limit
    pub const TASK_ARCHIVE_CLUSTER_CONCURRENCY: Bounded<ClusterConcurrency> = ("task_archive_cluster_concurrency", Bounded::new::<0>)
        .i18n("settings_item_task_archive_cluster_concurrency_label", "settings_item_task_archive_cluster_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Authoritative cluster-wide archive concurrency limit; zero means no shared limit");
    /// Authoritative cluster-wide thumbnail concurrency limit; zero means no shared limit
    pub const TASK_THUMBNAIL_CLUSTER_CONCURRENCY: Bounded<ClusterConcurrency> = ("task_thumbnail_cluster_concurrency", Bounded::new::<0>)
        .i18n("settings_item_task_thumbnail_cluster_concurrency_label", "settings_item_task_thumbnail_cluster_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Authoritative cluster-wide thumbnail concurrency limit; zero means no shared limit");
    /// Authoritative cluster-wide offline_download concurrency limit; zero means no shared limit
    pub const TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY: Bounded<ClusterConcurrency> = ("task_offline_download_cluster_concurrency", Bounded::new::<0>)
        .i18n("settings_item_task_offline_download_cluster_concurrency_label", "settings_item_task_offline_download_cluster_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Authoritative cluster-wide offline_download concurrency limit; zero means no shared limit");
    /// Authoritative cluster-wide storage_migration concurrency limit; zero means no shared limit
    pub const TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY: Bounded<ClusterConcurrency> = ("task_storage_migration_cluster_concurrency", Bounded::new::<0>)
        .i18n("settings_item_task_storage_migration_cluster_concurrency_label", "settings_item_task_storage_migration_cluster_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Authoritative cluster-wide storage_migration concurrency limit; zero means no shared limit");
    /// Maximum fallback tasks executed concurrently by each worker process
    pub const BACKGROUND_TASK_MAX_CONCURRENCY: Bounded<TaskConcurrencyBounds> = ("background_task_max_concurrency", Bounded::new::<1>)
        .i18n("settings_item_background_task_max_concurrency_label", "settings_item_background_task_max_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum fallback tasks executed concurrently by each worker process");
    /// Maximum number of archive background tasks each worker process may execute at the same time
    pub const BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY: Bounded<TaskConcurrencyBounds> = ("background_task_archive_max_concurrency", Bounded::new::<2>)
        .i18n("settings_item_background_task_archive_max_concurrency_label", "settings_item_background_task_archive_max_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum number of archive background tasks each worker process may execute at the same time");
    /// Maximum number of thumbnail background tasks each worker process may execute at the same time
    pub const BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY: Bounded<TaskConcurrencyBounds> = ("background_task_thumbnail_max_concurrency", Bounded::new::<1>)
        .i18n("settings_item_background_task_thumbnail_max_concurrency_label", "settings_item_background_task_thumbnail_max_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum number of thumbnail background tasks each worker process may execute at the same time");
    /// Maximum number of storage policy migration tasks each worker process may execute at the same time
    pub const BACKGROUND_TASK_STORAGE_MIGRATION_MAX_CONCURRENCY: Bounded<TaskConcurrencyBounds> = ("background_task_storage_migration_max_concurrency", Bounded::new::<1>)
        .i18n("settings_item_background_task_storage_migration_max_concurrency_label", "settings_item_background_task_storage_migration_max_concurrency_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum number of storage policy migration tasks each worker process may execute at the same time");
    /// Maximum number of attempts for workspace background tasks before they permanently fail
    pub const BACKGROUND_TASK_MAX_ATTEMPTS: Bounded<AttemptsBounds> = ("background_task_max_attempts", Bounded::new::<3>)
        .i18n("settings_item_background_task_max_attempts_label", "settings_item_background_task_max_attempts_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Maximum number of attempts for workspace background tasks before they permanently fail");
    /// Lifetime in seconds for shared file stream sessions
    pub const SHARE_STREAM_SESSION_TTL_SECS: Bounded<ShareStreamTtlBounds> = ("share_stream_session_ttl_secs", Bounded::new::<10800>)
        .i18n("settings_item_share_stream_session_ttl_secs_label", "settings_item_share_stream_session_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_SHARE_STREAM)
        .described("Lifetime in seconds for shared file stream sessions");
    /// Seconds between periodic maintenance cleanup runs, and the interval of every Forge domain's upkeep (60 seconds to one day)
    pub const MAINTENANCE_CLEANUP_INTERVAL_SECS: UpkeepInterval = ("maintenance_cleanup_interval_secs", UpkeepInterval::secs::<3600>)
        .i18n("settings_item_maintenance_cleanup_interval_secs_label", "settings_item_maintenance_cleanup_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_MAINTENANCE)
        .described("Seconds between periodic maintenance cleanup runs, and the interval of every Forge domain's upkeep (60 seconds to one day)");
    /// Seconds between full blob reconciliation runs
    pub const BLOB_RECONCILE_INTERVAL_SECS: Bounded<Positive> = ("blob_reconcile_interval_secs", Bounded::new::<21600>)
        .i18n("settings_item_blob_reconcile_interval_secs_label", "settings_item_blob_reconcile_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_MAINTENANCE)
        .described("Seconds between full blob reconciliation runs");
    /// Seconds between periodic system health checks for database, cache, and remote nodes
    pub const REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS: Bounded<Positive> = ("remote_node_health_test_interval_secs", Bounded::new::<300>)
        .i18n("settings_item_remote_node_health_test_interval_secs_label", "settings_item_remote_node_health_test_interval_secs_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_MAINTENANCE)
        .described("Seconds between periodic system health checks for database, cache, and remote nodes");
    /// Maximum page size accepted by team member listing endpoints
    pub const TEAM_MEMBER_LIST_MAX_LIMIT: Bounded<ListLimitBounds> = ("team_member_list_max_limit", Bounded::new::<100>)
        .i18n("settings_item_team_member_list_max_limit_label", "settings_item_team_member_list_max_limit_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_LIMITS)
        .described("Maximum page size accepted by team member listing endpoints");
    /// Maximum page size accepted by background task listing endpoints
    pub const TASK_LIST_MAX_LIMIT: Bounded<ListLimitBounds> = ("task_list_max_limit", Bounded::new::<100>)
        .i18n("settings_item_task_list_max_limit_label", "settings_item_task_list_max_limit_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_LIMITS)
        .described("Maximum page size accepted by background task listing endpoints");
    /// Maximum number of historical versions kept per file
    pub const MAX_VERSIONS_PER_FILE: Bounded<NonNegative> = ("max_versions_per_file", Bounded::new::<10>)
        .i18n("settings_item_max_versions_per_file_label", "settings_item_max_versions_per_file_desc")
        .in_category(CONFIG_CATEGORY_STORAGE)
        .described("Maximum number of historical versions kept per file");
    /// Days before soft-deleted items are permanently purged
    pub const TRASH_RETENTION_DAYS: Bounded<NonNegative> = ("trash_retention_days", Bounded::new::<7>)
        .i18n("settings_item_trash_retention_days_label", "settings_item_trash_retention_days_desc")
        .in_category(CONFIG_CATEGORY_STORAGE)
        .described("Days before soft-deleted items are permanently purged");
    /// Days before archived teams are permanently deleted
    pub const TEAM_ARCHIVE_RETENTION_DAYS: Bounded<NonNegative> = ("team_archive_retention_days", Bounded::new::<7>)
        .i18n("settings_item_team_archive_retention_days_label", "settings_item_team_archive_retention_days_desc")
        .in_category(CONFIG_CATEGORY_STORAGE)
        .described("Days before archived teams are permanently deleted");
    /// Hours before temporary background task artifacts expire; task records remain as history
    pub const TASK_RETENTION_HOURS: Bounded<NonNegative> = ("task_retention_hours", Bounded::new::<24>)
        .i18n("settings_item_task_retention_hours_label", "settings_item_task_retention_hours_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Hours before temporary background task artifacts expire; task records remain as history");
    /// Days a finished background task is kept; 0 keeps them forever; read by Forge's task queue upkeep on every run
    pub const TASK_RETENTION_DAYS: RetentionDays = ("task_retention_days", RetentionDays::new::<1>)
        .i18n("settings_item_task_retention_days_label", "settings_item_task_retention_days_desc")
        .in_category(CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK)
        .described("Days a finished background task is kept; 0 keeps them forever; read by Forge's task queue upkeep on every run");
    /// Default storage quota for new users and teams in bytes (0 = unlimited)
    pub const DEFAULT_STORAGE_QUOTA: Bounded<NonNegative> = ("default_storage_quota", Bounded::new::<0>)
        .i18n("settings_item_default_storage_quota_label", "settings_item_default_storage_quota_desc")
        .in_category(CONFIG_CATEGORY_STORAGE)
        .described("Default storage quota for new users and teams in bytes (0 = unlimited)");
    /// Maximum source archive file bytes accepted for online archive extraction
    pub const ARCHIVE_EXTRACT_MAX_SOURCE_BYTES: Bounded<Positive> = ("archive_extract_max_source_bytes", Bounded::new::<536870912>)
        .i18n("settings_item_archive_extract_max_source_bytes_label", "settings_item_archive_extract_max_source_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum source archive file bytes accepted for online archive extraction");
    /// Maximum total temporary bytes allowed for archive extract staging, including the downloaded source archive and extracted files
    pub const ARCHIVE_EXTRACT_MAX_STAGING_BYTES: Bounded<Positive> = ("archive_extract_max_staging_bytes", Bounded::new::<2147483648>)
        .i18n("settings_item_archive_extract_max_staging_bytes_label", "settings_item_archive_extract_max_staging_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum total temporary bytes allowed for archive extract staging, including the downloaded source archive and extracted files");
    /// Maximum total uncompressed file bytes accepted inside a ZIP archive before import
    pub const ARCHIVE_EXTRACT_MAX_UNCOMPRESSED_BYTES: Bounded<Positive> = ("archive_extract_max_uncompressed_bytes", Bounded::new::<1073741824>)
        .i18n("settings_item_archive_extract_max_uncompressed_bytes_label", "settings_item_archive_extract_max_uncompressed_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum total uncompressed file bytes accepted inside a ZIP archive before import");
    /// Maximum number of central-directory entries accepted in a ZIP archive
    pub const ARCHIVE_EXTRACT_MAX_ENTRIES: Bounded<Positive> = ("archive_extract_max_entries", Bounded::new::<10000>)
        .i18n("settings_item_archive_extract_max_entries_label", "settings_item_archive_extract_max_entries_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum number of central-directory entries accepted in a ZIP archive");
    /// Maximum number of file entries accepted in a ZIP archive
    pub const ARCHIVE_EXTRACT_MAX_FILES: Bounded<Positive> = ("archive_extract_max_files", Bounded::new::<10000>)
        .i18n("settings_item_archive_extract_max_files_label", "settings_item_archive_extract_max_files_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum number of file entries accepted in a ZIP archive");
    /// Maximum number of directory paths accepted in a ZIP archive
    pub const ARCHIVE_EXTRACT_MAX_DIRECTORIES: Bounded<Positive> = ("archive_extract_max_directories", Bounded::new::<2000>)
        .i18n("settings_item_archive_extract_max_directories_label", "settings_item_archive_extract_max_directories_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum number of directory paths accepted in a ZIP archive");
    /// Maximum normalized path depth accepted for ZIP archive entries
    pub const ARCHIVE_EXTRACT_MAX_DEPTH: Bounded<Positive> = ("archive_extract_max_depth", Bounded::new::<64>)
        .i18n("settings_item_archive_extract_max_depth_label", "settings_item_archive_extract_max_depth_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum normalized path depth accepted for ZIP archive entries");
    /// Maximum UTF-8 byte length accepted for a normalized ZIP archive entry path
    pub const ARCHIVE_EXTRACT_MAX_PATH_BYTES: Bounded<Positive> = ("archive_extract_max_path_bytes", Bounded::new::<4096>)
        .i18n("settings_item_archive_extract_max_path_bytes_label", "settings_item_archive_extract_max_path_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum UTF-8 byte length accepted for a normalized ZIP archive entry path");
    /// Maximum total uncompressed-to-compressed byte ratio accepted for a ZIP archive
    pub const ARCHIVE_EXTRACT_MAX_COMPRESSION_RATIO: Bounded<Positive> = ("archive_extract_max_compression_ratio", Bounded::new::<200>)
        .i18n("settings_item_archive_extract_max_compression_ratio_label", "settings_item_archive_extract_max_compression_ratio_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum total uncompressed-to-compressed byte ratio accepted for a ZIP archive");
    /// Maximum per-file uncompressed-to-compressed byte ratio accepted for ZIP archive entries
    pub const ARCHIVE_EXTRACT_MAX_ENTRY_COMPRESSION_RATIO: Bounded<Positive> = ("archive_extract_max_entry_compression_ratio", Bounded::new::<500>)
        .i18n("settings_item_archive_extract_max_entry_compression_ratio_label", "settings_item_archive_extract_max_entry_compression_ratio_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum per-file uncompressed-to-compressed byte ratio accepted for ZIP archive entries");
    /// Maximum wall-clock seconds allowed for one online archive extraction task
    pub const ARCHIVE_EXTRACT_MAX_DURATION_SECS: Bounded<Positive> = ("archive_extract_max_duration_secs", Bounded::new::<300>)
        .i18n("settings_item_archive_extract_max_duration_secs_label", "settings_item_archive_extract_max_duration_secs_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT)
        .described("Maximum wall-clock seconds allowed for one online archive extraction task");
    /// Master switch for read-only archive preview
    pub const ARCHIVE_PREVIEW_ENABLED: Switch = ("archive_preview_enabled", || Switch::from(false))
        .i18n("settings_item_archive_preview_enabled_label", "settings_item_archive_preview_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Master switch for read-only archive preview");
    /// Allow signed-in users to preview archive manifests for personal and team files
    pub const ARCHIVE_PREVIEW_USER_ENABLED: Switch = ("archive_preview_user_enabled", || Switch::from(false))
        .i18n("settings_item_archive_preview_user_enabled_label", "settings_item_archive_preview_user_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Allow signed-in users to preview archive manifests for personal and team files");
    /// Allow public share pages to preview archive manifests after share access checks
    pub const ARCHIVE_PREVIEW_SHARE_ENABLED: Switch = ("archive_preview_share_enabled", || Switch::from(false))
        .i18n("settings_item_archive_preview_share_enabled_label", "settings_item_archive_preview_share_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Allow public share pages to preview archive manifests after share access checks");
    /// Maximum source archive bytes accepted for read-only archive preview
    pub const ARCHIVE_PREVIEW_MAX_SOURCE_BYTES: Bounded<Positive> = ("archive_preview_max_source_bytes", Bounded::new::<67108864>)
        .i18n("settings_item_archive_preview_max_source_bytes_label", "settings_item_archive_preview_max_source_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Maximum source archive bytes accepted for read-only archive preview");
    /// Maximum number of archive entries accepted for archive preview
    pub const ARCHIVE_PREVIEW_MAX_ENTRIES: Bounded<Positive> = ("archive_preview_max_entries", Bounded::new::<2000>)
        .i18n("settings_item_archive_preview_max_entries_label", "settings_item_archive_preview_max_entries_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Maximum number of archive entries accepted for archive preview");
    /// Maximum serialized archive preview manifest bytes returned to clients
    pub const ARCHIVE_PREVIEW_MAX_MANIFEST_BYTES: Bounded<Positive> = ("archive_preview_max_manifest_bytes", Bounded::new::<65536>)
        .i18n("settings_item_archive_preview_max_manifest_bytes_label", "settings_item_archive_preview_max_manifest_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Maximum serialized archive preview manifest bytes returned to clients");
    /// Maximum wall-clock seconds allowed for one archive preview scan
    pub const ARCHIVE_PREVIEW_MAX_DURATION_SECS: Bounded<Positive> = ("archive_preview_max_duration_secs", Bounded::new::<30>)
        .i18n("settings_item_archive_preview_max_duration_secs_label", "settings_item_archive_preview_max_duration_secs_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW)
        .described("Maximum wall-clock seconds allowed for one archive preview scan");
    /// Allow users to create ZIP archives as new workspace files
    pub const ARCHIVE_COMPRESS_ENABLED: Switch = ("archive_compress_enabled", || Switch::from(true))
        .i18n("settings_item_archive_compress_enabled_label", "settings_item_archive_compress_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Allow users to create ZIP archives as new workspace files");
    /// Allow signed-in users to download selected personal and team files as ZIP archives
    pub const ARCHIVE_DOWNLOAD_USER_ENABLED: Switch = ("archive_download_user_enabled", || Switch::from(true))
        .i18n("settings_item_archive_download_user_enabled_label", "settings_item_archive_download_user_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Allow signed-in users to download selected personal and team files as ZIP archives");
    /// Allow public share visitors to download selected shared files as ZIP archives
    pub const ARCHIVE_DOWNLOAD_SHARE_ENABLED: Switch = ("archive_download_share_enabled", || Switch::from(true))
        .i18n("settings_item_archive_download_share_enabled_label", "settings_item_archive_download_share_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Allow public share visitors to download selected shared files as ZIP archives");
    /// Maximum expanded file and directory entries accepted for archive compression or download
    pub const ARCHIVE_BUILD_MAX_ENTRIES: Bounded<Positive> = ("archive_build_max_entries", Bounded::new::<10000>)
        .i18n("settings_item_archive_build_max_entries_label", "settings_item_archive_build_max_entries_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Maximum expanded file and directory entries accepted for archive compression or download");
    /// Maximum total source bytes accepted for archive compression or download
    pub const ARCHIVE_BUILD_MAX_TOTAL_SOURCE_BYTES: Bounded<Positive> = ("archive_build_max_total_source_bytes", Bounded::new::<2147483648>)
        .i18n("settings_item_archive_build_max_total_source_bytes_label", "settings_item_archive_build_max_total_source_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Maximum total source bytes accepted for archive compression or download");
    /// Maximum estimated or actual ZIP output bytes accepted for archive compression or download
    pub const ARCHIVE_BUILD_MAX_TEMP_BYTES: Bounded<Positive> = ("archive_build_max_temp_bytes", Bounded::new::<2147483648>)
        .i18n("settings_item_archive_build_max_temp_bytes_label", "settings_item_archive_build_max_temp_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD)
        .described("Maximum estimated or actual ZIP output bytes accepted for archive compression or download");
}

/// Key of [`MAIL_OUTBOX_DISPATCH_INTERVAL_SECS`].
pub const MAIL_OUTBOX_DISPATCH_INTERVAL_SECS_KEY: &str = MAIL_OUTBOX_DISPATCH_INTERVAL_SECS.key();
/// Key of [`MAIL_OUTBOX_RETENTION_DAYS`].
pub const MAIL_OUTBOX_RETENTION_DAYS_KEY: &str = MAIL_OUTBOX_RETENTION_DAYS.key();
/// Key of [`BACKGROUND_TASK_DISPATCH_INTERVAL_SECS`].
pub const BACKGROUND_TASK_DISPATCH_INTERVAL_SECS_KEY: &str =
    BACKGROUND_TASK_DISPATCH_INTERVAL_SECS.key();
/// Key of [`BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS`].
pub const BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS_KEY: &str =
    BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS.key();
/// Key of [`TASK_FALLBACK_CLUSTER_CONCURRENCY`].
pub const TASK_FALLBACK_CLUSTER_CONCURRENCY_KEY: &str = TASK_FALLBACK_CLUSTER_CONCURRENCY.key();
/// Key of [`TASK_ARCHIVE_CLUSTER_CONCURRENCY`].
pub const TASK_ARCHIVE_CLUSTER_CONCURRENCY_KEY: &str = TASK_ARCHIVE_CLUSTER_CONCURRENCY.key();
/// Key of [`TASK_THUMBNAIL_CLUSTER_CONCURRENCY`].
pub const TASK_THUMBNAIL_CLUSTER_CONCURRENCY_KEY: &str = TASK_THUMBNAIL_CLUSTER_CONCURRENCY.key();
/// Key of [`TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY`].
pub const TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY_KEY: &str =
    TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY.key();
/// Key of [`TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY`].
pub const TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY_KEY: &str =
    TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY.key();
/// Key of [`BACKGROUND_TASK_MAX_CONCURRENCY`].
pub const BACKGROUND_TASK_MAX_CONCURRENCY_KEY: &str = BACKGROUND_TASK_MAX_CONCURRENCY.key();
/// Key of [`BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY`].
pub const BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY_KEY: &str =
    BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY.key();
/// Key of [`BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY`].
pub const BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY_KEY: &str =
    BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY.key();
/// Key of [`BACKGROUND_TASK_STORAGE_MIGRATION_MAX_CONCURRENCY`].
pub const BACKGROUND_TASK_STORAGE_MIGRATION_MAX_CONCURRENCY_KEY: &str =
    BACKGROUND_TASK_STORAGE_MIGRATION_MAX_CONCURRENCY.key();
/// Key of [`BACKGROUND_TASK_MAX_ATTEMPTS`].
pub const BACKGROUND_TASK_MAX_ATTEMPTS_KEY: &str = BACKGROUND_TASK_MAX_ATTEMPTS.key();
/// Key of [`SHARE_STREAM_SESSION_TTL_SECS`].
pub const SHARE_STREAM_SESSION_TTL_SECS_KEY: &str = SHARE_STREAM_SESSION_TTL_SECS.key();
/// Key of [`MAINTENANCE_CLEANUP_INTERVAL_SECS`].
pub const MAINTENANCE_CLEANUP_INTERVAL_SECS_KEY: &str = MAINTENANCE_CLEANUP_INTERVAL_SECS.key();
/// Key of [`BLOB_RECONCILE_INTERVAL_SECS`].
pub const BLOB_RECONCILE_INTERVAL_SECS_KEY: &str = BLOB_RECONCILE_INTERVAL_SECS.key();
/// Key of [`REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS`].
pub const REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS_KEY: &str =
    REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS.key();
/// Key of [`TEAM_MEMBER_LIST_MAX_LIMIT`].
pub const TEAM_MEMBER_LIST_MAX_LIMIT_KEY: &str = TEAM_MEMBER_LIST_MAX_LIMIT.key();
/// Key of [`TASK_LIST_MAX_LIMIT`].
pub const TASK_LIST_MAX_LIMIT_KEY: &str = TASK_LIST_MAX_LIMIT.key();
/// Key of [`MAX_VERSIONS_PER_FILE`].
pub const MAX_VERSIONS_PER_FILE_KEY: &str = MAX_VERSIONS_PER_FILE.key();
/// Key of [`TRASH_RETENTION_DAYS`].
pub const TRASH_RETENTION_DAYS_KEY: &str = TRASH_RETENTION_DAYS.key();
/// Key of [`TEAM_ARCHIVE_RETENTION_DAYS`].
pub const TEAM_ARCHIVE_RETENTION_DAYS_KEY: &str = TEAM_ARCHIVE_RETENTION_DAYS.key();
/// Key of [`TASK_RETENTION_HOURS`].
pub const TASK_RETENTION_HOURS_KEY: &str = TASK_RETENTION_HOURS.key();
/// Key of [`TASK_RETENTION_DAYS`].
pub const TASK_RETENTION_DAYS_KEY: &str = TASK_RETENTION_DAYS.key();
/// Key of [`DEFAULT_STORAGE_QUOTA`].
pub const DEFAULT_STORAGE_QUOTA_KEY: &str = DEFAULT_STORAGE_QUOTA.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_SOURCE_BYTES`].
pub const ARCHIVE_EXTRACT_MAX_SOURCE_BYTES_KEY: &str = ARCHIVE_EXTRACT_MAX_SOURCE_BYTES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_STAGING_BYTES`].
pub const ARCHIVE_EXTRACT_MAX_STAGING_BYTES_KEY: &str = ARCHIVE_EXTRACT_MAX_STAGING_BYTES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_UNCOMPRESSED_BYTES`].
pub const ARCHIVE_EXTRACT_MAX_UNCOMPRESSED_BYTES_KEY: &str =
    ARCHIVE_EXTRACT_MAX_UNCOMPRESSED_BYTES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_ENTRIES`].
pub const ARCHIVE_EXTRACT_MAX_ENTRIES_KEY: &str = ARCHIVE_EXTRACT_MAX_ENTRIES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_FILES`].
pub const ARCHIVE_EXTRACT_MAX_FILES_KEY: &str = ARCHIVE_EXTRACT_MAX_FILES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_DIRECTORIES`].
pub const ARCHIVE_EXTRACT_MAX_DIRECTORIES_KEY: &str = ARCHIVE_EXTRACT_MAX_DIRECTORIES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_DEPTH`].
pub const ARCHIVE_EXTRACT_MAX_DEPTH_KEY: &str = ARCHIVE_EXTRACT_MAX_DEPTH.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_PATH_BYTES`].
pub const ARCHIVE_EXTRACT_MAX_PATH_BYTES_KEY: &str = ARCHIVE_EXTRACT_MAX_PATH_BYTES.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_COMPRESSION_RATIO`].
pub const ARCHIVE_EXTRACT_MAX_COMPRESSION_RATIO_KEY: &str =
    ARCHIVE_EXTRACT_MAX_COMPRESSION_RATIO.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_ENTRY_COMPRESSION_RATIO`].
pub const ARCHIVE_EXTRACT_MAX_ENTRY_COMPRESSION_RATIO_KEY: &str =
    ARCHIVE_EXTRACT_MAX_ENTRY_COMPRESSION_RATIO.key();
/// Key of [`ARCHIVE_EXTRACT_MAX_DURATION_SECS`].
pub const ARCHIVE_EXTRACT_MAX_DURATION_SECS_KEY: &str = ARCHIVE_EXTRACT_MAX_DURATION_SECS.key();
/// Key of [`ARCHIVE_PREVIEW_ENABLED`].
pub const ARCHIVE_PREVIEW_ENABLED_KEY: &str = ARCHIVE_PREVIEW_ENABLED.key();
/// Key of [`ARCHIVE_PREVIEW_USER_ENABLED`].
pub const ARCHIVE_PREVIEW_USER_ENABLED_KEY: &str = ARCHIVE_PREVIEW_USER_ENABLED.key();
/// Key of [`ARCHIVE_PREVIEW_SHARE_ENABLED`].
pub const ARCHIVE_PREVIEW_SHARE_ENABLED_KEY: &str = ARCHIVE_PREVIEW_SHARE_ENABLED.key();
/// Key of [`ARCHIVE_PREVIEW_MAX_SOURCE_BYTES`].
pub const ARCHIVE_PREVIEW_MAX_SOURCE_BYTES_KEY: &str = ARCHIVE_PREVIEW_MAX_SOURCE_BYTES.key();
/// Key of [`ARCHIVE_PREVIEW_MAX_ENTRIES`].
pub const ARCHIVE_PREVIEW_MAX_ENTRIES_KEY: &str = ARCHIVE_PREVIEW_MAX_ENTRIES.key();
/// Key of [`ARCHIVE_PREVIEW_MAX_MANIFEST_BYTES`].
pub const ARCHIVE_PREVIEW_MAX_MANIFEST_BYTES_KEY: &str = ARCHIVE_PREVIEW_MAX_MANIFEST_BYTES.key();
/// Key of [`ARCHIVE_PREVIEW_MAX_DURATION_SECS`].
pub const ARCHIVE_PREVIEW_MAX_DURATION_SECS_KEY: &str = ARCHIVE_PREVIEW_MAX_DURATION_SECS.key();
/// Key of [`ARCHIVE_COMPRESS_ENABLED`].
pub const ARCHIVE_COMPRESS_ENABLED_KEY: &str = ARCHIVE_COMPRESS_ENABLED.key();
/// Key of [`ARCHIVE_DOWNLOAD_USER_ENABLED`].
pub const ARCHIVE_DOWNLOAD_USER_ENABLED_KEY: &str = ARCHIVE_DOWNLOAD_USER_ENABLED.key();
/// Key of [`ARCHIVE_DOWNLOAD_SHARE_ENABLED`].
pub const ARCHIVE_DOWNLOAD_SHARE_ENABLED_KEY: &str = ARCHIVE_DOWNLOAD_SHARE_ENABLED.key();
/// Key of [`ARCHIVE_BUILD_MAX_ENTRIES`].
pub const ARCHIVE_BUILD_MAX_ENTRIES_KEY: &str = ARCHIVE_BUILD_MAX_ENTRIES.key();
/// Key of [`ARCHIVE_BUILD_MAX_TOTAL_SOURCE_BYTES`].
pub const ARCHIVE_BUILD_MAX_TOTAL_SOURCE_BYTES_KEY: &str =
    ARCHIVE_BUILD_MAX_TOTAL_SOURCE_BYTES.key();
/// Key of [`ARCHIVE_BUILD_MAX_TEMP_BYTES`].
pub const ARCHIVE_BUILD_MAX_TEMP_BYTES_KEY: &str = ARCHIVE_BUILD_MAX_TEMP_BYTES.key();
