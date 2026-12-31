//! Runtime setting registry: the config groups every domain module declares, and the stored
//! key names they keep.
//!
//! Each setting is a typed `ConfigKey<T>` declared next to the code that reads it, in one
//! `define_config_group!`. The key's type is its write check and its read
//! (`KEY.read(values)`), its default and its metadata. This module lists the groups in
//! [`CONFIG_REGISTRY`], holds the category constants, and re-exports the stored key names as
//! `*_KEY` strings for the generic key-addressed paths (admin API, CLI, audit, tests).

use crate::config::{
    audit, auth_runtime, avatar, branding, cors, mail, media_processing, offline_download,
    operations, preview_apps, site_url, webdav, wopi,
};

// ── Category keys ───────────────────────────────────────────────────────────
/// `system_config` 分类：站点与品牌等全局站点设置。
pub const CONFIG_CATEGORY_SITE: &str = "site";
/// `system_config` 分类：公开预览（预览应用注册表、WOPI）。
pub const CONFIG_CATEGORY_SITE_PREVIEW: &str = "site.preview";
/// `system_config` 分类：注册、登录方式与本地邮箱策略。
pub const CONFIG_CATEGORY_USER_REGISTRATION: &str = "user.registration_and_login";
/// `system_config` 分类：用户头像。
pub const CONFIG_CATEGORY_USER_AVATAR: &str = "user.avatar";
/// `system_config` 分类：令牌 TTL、冷却时间等认证运行时参数。
pub const CONFIG_CATEGORY_AUTH: &str = "auth";
/// `system_config` 分类：SMTP 服务器与发件人配置。
pub const CONFIG_CATEGORY_MAIL_CONFIG: &str = "mail.config";
/// `system_config` 分类：事务邮件模板。
pub const CONFIG_CATEGORY_MAIL_TEMPLATE: &str = "mail.template";
/// `system_config` 分类：CORS 策略。
pub const CONFIG_CATEGORY_NETWORK: &str = "network";
/// `system_config` 分类：邮件 outbox 调度。
pub const CONFIG_CATEGORY_RUNTIME_MAIL: &str = "runtime.mail";
/// `system_config` 分类：后台任务调度与并发。
pub const CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK: &str = "runtime.background_task";
/// `system_config` 分类：维护性周期任务与限流。
pub const CONFIG_CATEGORY_RUNTIME_MAINTENANCE: &str = "runtime.maintenance";
/// `system_config` 分类：列表分页上限等运行时限流。
pub const CONFIG_CATEGORY_RUNTIME_LIMITS: &str = "runtime.limits";
/// `system_config` 分类：分享流会话。
pub const CONFIG_CATEGORY_RUNTIME_SHARE_STREAM: &str = "runtime.share_stream";
/// `system_config` 分类：存储版本、回收站、配额。
pub const CONFIG_CATEGORY_STORAGE: &str = "storage";
/// `system_config` 分类：在线解压限制。
pub const CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT: &str = "file_processing.archive_extract";
/// `system_config` 分类：压缩包预览限制。
pub const CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW: &str = "file_processing.archive_preview";
/// `system_config` 分类：打包压缩与 ZIP 下载限制。
pub const CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD: &str = "file_processing.archive_build";
/// `system_config` 分类：离线下载引擎与限制。
pub const CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD: &str =
    "file_processing.offline_download";
/// `system_config` 分类：缩略图与媒体元数据处理。
pub const CONFIG_CATEGORY_FILE_PROCESSING_MEDIA: &str = "file_processing.media";
/// `system_config` 分类：WebDAV 访问、锁与系统文件保护。
pub const CONFIG_CATEGORY_WEBDAV: &str = "webdav";
/// `system_config` 分类：审计日志开关、保留期与记录范围。
pub const CONFIG_CATEGORY_AUDIT: &str = "audit";

/// 允许出现在 `system_config` 中的分类白名单。
///
/// 与 [`CONFIG_REGISTRY`] 中每个定义的 category 联动：任何定义使用不在此列表中的分类都视为
/// 定义错误（由测试校验）；前端设置页也按该列表约束可写的分类。
pub const SYSTEM_CONFIG_ALLOWED_CATEGORIES: &[&str] = &[
    CONFIG_CATEGORY_SITE,
    CONFIG_CATEGORY_SITE_PREVIEW,
    CONFIG_CATEGORY_USER_REGISTRATION,
    CONFIG_CATEGORY_USER_AVATAR,
    CONFIG_CATEGORY_AUTH,
    CONFIG_CATEGORY_MAIL_CONFIG,
    CONFIG_CATEGORY_MAIL_TEMPLATE,
    CONFIG_CATEGORY_NETWORK,
    CONFIG_CATEGORY_RUNTIME_MAIL,
    CONFIG_CATEGORY_RUNTIME_BACKGROUND_TASK,
    CONFIG_CATEGORY_RUNTIME_MAINTENANCE,
    CONFIG_CATEGORY_RUNTIME_LIMITS,
    CONFIG_CATEGORY_RUNTIME_SHARE_STREAM,
    CONFIG_CATEGORY_STORAGE,
    CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_EXTRACT,
    CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_PREVIEW,
    CONFIG_CATEGORY_FILE_PROCESSING_ARCHIVE_BUILD,
    CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD,
    CONFIG_CATEGORY_FILE_PROCESSING_MEDIA,
    CONFIG_CATEGORY_WEBDAV,
    CONFIG_CATEGORY_AUDIT,
];

/// The stored key names, re-exported from the domain modules that declare their typed keys.
pub use crate::config::audit::{
    AUDIT_LOG_ENABLED_KEY, AUDIT_LOG_RECORDED_ACTIONS_KEY, AUDIT_LOG_RETENTION_DAYS_KEY,
    WORKSPACE_ACTIVITY_RETENTION_DAYS_KEY,
};
pub use crate::config::auth_runtime::{
    ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED_KEY, AUTH_ACCESS_TOKEN_TTL_SECS_KEY,
    AUTH_ALLOW_USER_REGISTRATION_KEY, AUTH_CONTACT_CHANGE_TTL_SECS_KEY,
    AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS_KEY,
    AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
    AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS_KEY, AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY,
    AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY, AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
    AUTH_LOCAL_EMAIL_BLOCKLIST_KEY, AUTH_PASSKEY_LOGIN_ENABLED_KEY,
    AUTH_PASSWORD_LOGIN_ENABLED_KEY, AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS_KEY,
    AUTH_PASSWORD_RESET_TTL_SECS_KEY, AUTH_REFRESH_TOKEN_TTL_SECS_KEY,
    AUTH_REGISTER_ACTIVATION_ENABLED_KEY, AUTH_REGISTER_ACTIVATION_TTL_SECS_KEY,
    AUTH_USER_INVITATION_TTL_SECS_KEY,
};
pub use crate::config::avatar::{
    AVATAR_DIR_KEY, AVATAR_MAX_UPLOAD_SIZE_BYTES_KEY, GRAVATAR_BASE_URL_KEY,
};
pub use crate::config::branding::{
    BRANDING_DESCRIPTION_KEY, BRANDING_FAVICON_URL_KEY, BRANDING_TITLE_KEY,
    BRANDING_WORDMARK_DARK_URL_KEY, BRANDING_WORDMARK_LIGHT_URL_KEY,
};
pub use crate::config::cors::{
    CORS_ALLOW_CREDENTIALS_KEY, CORS_ALLOWED_ORIGINS_KEY, CORS_ENABLED_KEY, CORS_MAX_AGE_SECS_KEY,
};
pub use crate::config::mail::{
    MAIL_FROM_ADDRESS_KEY, MAIL_FROM_NAME_KEY, MAIL_SECURITY_KEY, MAIL_SMTP_HOST_KEY,
    MAIL_SMTP_PASSWORD_KEY, MAIL_SMTP_PORT_KEY, MAIL_SMTP_USERNAME_KEY,
    MAIL_TEMPLATE_ADDRESS_TAKEN_HTML_KEY, MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML_KEY, MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT_KEY,
    MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML_KEY, MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT_KEY,
    MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML_KEY, MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT_KEY,
    MAIL_TEMPLATE_PASSWORD_RESET_HTML_KEY, MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML_KEY,
    MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT_KEY, MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT_KEY,
    MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML_KEY, MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT_KEY,
    MAIL_TEMPLATE_USER_INVITATION_HTML_KEY, MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY,
};
pub use crate::config::media_processing::{
    FRONTEND_IMAGE_PREVIEW_PREFERENCE_KEY, IMAGE_PREVIEW_MAX_DIMENSION_KEY,
    MEDIA_METADATA_ENABLED_KEY, MEDIA_METADATA_MAX_SOURCE_BYTES_KEY,
    MEDIA_PROCESSING_REGISTRY_JSON_KEY, THUMBNAIL_MAX_DIMENSION_KEY,
    THUMBNAIL_MAX_SOURCE_BYTES_KEY,
};
pub use crate::config::offline_download::{
    OFFLINE_DOWNLOAD_ARIA2_LOWEST_SPEED_LIMIT_BYTES_PER_SEC_KEY,
    OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER_KEY,
    OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY, OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY,
    OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY, OFFLINE_DOWNLOAD_ARIA2_SPLIT_KEY,
    OFFLINE_DOWNLOAD_ENGINE_KEY, OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY,
    OFFLINE_DOWNLOAD_MAX_CONCURRENCY_KEY, OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES_KEY,
    OFFLINE_DOWNLOAD_MAX_MB_PER_SEC_KEY, OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS_KEY,
    OFFLINE_DOWNLOAD_TEMP_DIR_KEY,
};
pub use crate::config::operations::{
    ARCHIVE_BUILD_MAX_ENTRIES_KEY, ARCHIVE_BUILD_MAX_TEMP_BYTES_KEY,
    ARCHIVE_BUILD_MAX_TOTAL_SOURCE_BYTES_KEY, ARCHIVE_COMPRESS_ENABLED_KEY,
    ARCHIVE_DOWNLOAD_SHARE_ENABLED_KEY, ARCHIVE_DOWNLOAD_USER_ENABLED_KEY,
    ARCHIVE_EXTRACT_MAX_COMPRESSION_RATIO_KEY, ARCHIVE_EXTRACT_MAX_DEPTH_KEY,
    ARCHIVE_EXTRACT_MAX_DIRECTORIES_KEY, ARCHIVE_EXTRACT_MAX_DURATION_SECS_KEY,
    ARCHIVE_EXTRACT_MAX_ENTRIES_KEY, ARCHIVE_EXTRACT_MAX_ENTRY_COMPRESSION_RATIO_KEY,
    ARCHIVE_EXTRACT_MAX_FILES_KEY, ARCHIVE_EXTRACT_MAX_PATH_BYTES_KEY,
    ARCHIVE_EXTRACT_MAX_SOURCE_BYTES_KEY, ARCHIVE_EXTRACT_MAX_STAGING_BYTES_KEY,
    ARCHIVE_EXTRACT_MAX_UNCOMPRESSED_BYTES_KEY, ARCHIVE_PREVIEW_ENABLED_KEY,
    ARCHIVE_PREVIEW_MAX_DURATION_SECS_KEY, ARCHIVE_PREVIEW_MAX_ENTRIES_KEY,
    ARCHIVE_PREVIEW_MAX_MANIFEST_BYTES_KEY, ARCHIVE_PREVIEW_MAX_SOURCE_BYTES_KEY,
    ARCHIVE_PREVIEW_SHARE_ENABLED_KEY, ARCHIVE_PREVIEW_USER_ENABLED_KEY,
    BACKGROUND_TASK_ARCHIVE_MAX_CONCURRENCY_KEY,
    BACKGROUND_TASK_DISPATCH_IDLE_MAX_INTERVAL_SECS_KEY,
    BACKGROUND_TASK_DISPATCH_INTERVAL_SECS_KEY, BACKGROUND_TASK_MAX_CONCURRENCY_KEY,
    BACKGROUND_TASK_STORAGE_MIGRATION_MAX_CONCURRENCY_KEY,
    BACKGROUND_TASK_THUMBNAIL_MAX_CONCURRENCY_KEY, BLOB_RECONCILE_INTERVAL_SECS_KEY,
    DEFAULT_STORAGE_QUOTA_KEY, MAIL_OUTBOX_DISPATCH_INTERVAL_SECS_KEY,
    MAIL_OUTBOX_RETENTION_DAYS_KEY, MAINTENANCE_CLEANUP_INTERVAL_SECS_KEY,
    MAX_VERSIONS_PER_FILE_KEY, REMOTE_NODE_HEALTH_TEST_INTERVAL_SECS_KEY,
    SHARE_STREAM_SESSION_TTL_SECS_KEY, TASK_ARCHIVE_CLUSTER_CONCURRENCY_KEY,
    TASK_FALLBACK_CLUSTER_CONCURRENCY_KEY, TASK_LIST_MAX_LIMIT_KEY,
    TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY_KEY, TASK_RETENTION_DAYS_KEY,
    TASK_RETENTION_HOURS_KEY, TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY_KEY,
    TASK_THUMBNAIL_CLUSTER_CONCURRENCY_KEY, TEAM_ARCHIVE_RETENTION_DAYS_KEY,
    TEAM_MEMBER_LIST_MAX_LIMIT_KEY, TRASH_RETENTION_DAYS_KEY,
};
pub use crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY;
pub use crate::config::site_url::PUBLIC_SITE_URL_KEY;
pub use crate::config::webdav::{
    DEFAULT_WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS, DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER,
    DEFAULT_WEBDAV_SYSTEM_FILE_PATTERNS, WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS_KEY,
    WEBDAV_BLOCK_SYSTEM_FILES_ENABLED_KEY, WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS_KEY,
    WEBDAV_ENABLED_KEY, WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY,
};
pub use crate::config::wopi::{
    WOPI_ACCESS_TOKEN_TTL_SECS_KEY, WOPI_DISCOVERY_CACHE_TTL_SECS_KEY, WOPI_LOCK_TTL_SECS_KEY,
};

/// 已弃用但仍需在数据库中清理的 `system_config` 键。
pub const DEPRECATED_SYSTEM_CONFIG_KEYS: &[&str] = &[
    "node_runtime_mode",
    "thumbnail_default_processor",
    "thumbnail_vips_cli_enabled",
    "thumbnail_vips_command",
    "auth_cookie_secure",
];

aster_forge_config::define_config_registry! {
    /// Every runtime system setting of AsterDrive.
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [
        site_url::Site,
        branding::Branding,
        auth_runtime::Auth,
        cors::Cors,
        webdav::Webdav,
        mail::Mail,
        audit::Audit,
        avatar::Avatar,
        wopi::Wopi,
        preview_apps::PreviewApps,
        media_processing::Media,
        offline_download::OfflineDownload,
        operations::Operations,
    ];
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::{CONFIG_REGISTRY, SYSTEM_CONFIG_ALLOWED_CATEGORIES};

    #[test]
    fn all_config_categories_are_registered() {
        CONFIG_REGISTRY
            .validate_categories(SYSTEM_CONFIG_ALLOWED_CATEGORIES)
            .expect("every config definition category must be in the allowed list");
        let allowed_categories = SYSTEM_CONFIG_ALLOWED_CATEGORIES
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut seen = BTreeSet::new();
        for category in SYSTEM_CONFIG_ALLOWED_CATEGORIES {
            assert!(
                seen.insert(*category),
                "duplicate system_config allowed category: {category}"
            );
        }
        let unknown_categories = CONFIG_REGISTRY
            .definitions()
            .map(|def| def.category())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|category| !allowed_categories.contains(category))
            .collect::<Vec<_>>();

        assert!(
            unknown_categories.is_empty(),
            "unknown system_config categories: {unknown_categories:?}"
        );
    }

    #[test]
    fn second_level_config_categories_have_frontend_i18n_text() {
        let zh_admin_common = parse_admin_common_locale(
            "zh",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/frontend-panel/src/i18n/locales/zh/admin/settings-common.json"
            )),
        );
        let en_admin_common = parse_admin_common_locale(
            "en",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/frontend-panel/src/i18n/locales/en/admin/settings-common.json"
            )),
        );
        let second_level_categories = CONFIG_REGISTRY
            .definitions()
            .filter_map(|def| subcategory_i18n_key(def.category()))
            .collect::<BTreeSet<_>>();

        let missing_keys = second_level_categories
            .iter()
            .flat_map(|base_key| [base_key.clone(), format!("{base_key}_desc")])
            .flat_map(|key| {
                let mut missing = Vec::new();
                if !zh_admin_common.contains(&key) {
                    missing.push(format!("zh:{key}"));
                }
                if !en_admin_common.contains(&key) {
                    missing.push(format!("en:{key}"));
                }
                missing
            })
            .collect::<Vec<_>>();

        assert!(
            missing_keys.is_empty(),
            "missing frontend i18n for second-level system_config categories: {missing_keys:?}"
        );
    }

    fn subcategory_i18n_key(category: &str) -> Option<String> {
        let (root, subcategory) = category.split_once('.')?;
        Some(format!(
            "settings_subcategory_{root}_{}",
            subcategory.replace('.', "_")
        ))
    }

    fn parse_admin_common_locale(lang: &str, json: &str) -> BTreeSet<String> {
        let value = serde_json::from_str::<Value>(json)
            .unwrap_or_else(|err| panic!("{lang} settings-common.json must be valid JSON: {err}"));
        value
            .as_object()
            .unwrap_or_else(|| panic!("{lang} settings-common.json must be a JSON object"))
            .keys()
            .cloned()
            .collect()
    }
}
