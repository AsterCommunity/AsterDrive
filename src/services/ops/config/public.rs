//! 面向匿名访客的公开配置投影：品牌信息、前端开关、预览应用注册表、自定义条目，
//! 以及带短 TTL 缓存的媒体能力聚合（缩略图与媒体元数据支持）。

use crate::config::branding;
use crate::config::site_url;
use crate::config::{auth_runtime, media_processing, operations};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::preview::apps;
use moka::future::Cache;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;
use std::time::Duration;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Lifetime in seconds of the in-process public thumbnail/media-data support caches.
pub const PUBLIC_SUPPORT_CACHE_TTL_SECS: u64 = 60;
/// `Cache-Control` header value served with public config responses.
pub const PUBLIC_CONFIG_CACHE_CONTROL: &str = "public, max-age=60";
const PUBLIC_MEDIA_DATA_SUPPORT_CACHE_KEY: &str = "public_media_data_support";
const PUBLIC_THUMBNAIL_SUPPORT_CACHE_KEY: &str = "public_thumbnail_support";

static PUBLIC_THUMBNAIL_SUPPORT_CACHE: LazyLock<
    Cache<String, media_processing::PublicThumbnailSupport>,
> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(128)
        .time_to_live(Duration::from_secs(PUBLIC_SUPPORT_CACHE_TTL_SECS))
        .build()
});

static PUBLIC_MEDIA_DATA_SUPPORT_CACHE: LazyLock<
    Cache<String, media_processing::PublicMediaDataSupport>,
> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(128)
        .time_to_live(Duration::from_secs(PUBLIC_SUPPORT_CACHE_TTL_SECS))
        .build()
});

/// Public branding and login-method flags served to unauthenticated visitors.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicBranding {
    /// Public site title, falling back to the configured default when unset.
    pub title: String,
    /// Public site description, falling back to the configured default when unset.
    pub description: String,
    /// Resolved favicon URL.
    pub favicon_url: String,
    /// Wordmark image URL used by the dark theme.
    pub wordmark_dark_url: String,
    /// Wordmark image URL used by the light theme.
    pub wordmark_light_url: String,
    /// Configured public site URLs.
    pub site_urls: Vec<String>,
    /// Whether the auth policy currently allows open user registration.
    pub allow_user_registration: bool,
    /// Whether passkey login is enabled.
    pub passkey_login_enabled: bool,
    /// Whether password login is enabled.
    pub password_login_enabled: bool,
}

/// Media-related flags exposed to the frontend.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicFrontendMediaConfig {
    /// Whether image responses lead with the original file or the generated preview.
    pub image_preview_preference: media_processing::PublicImagePreviewPreference,
}

/// Download capability flags exposed to the frontend.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicFrontendDownloadConfig {
    /// Whether users may bundle their own files into an archive download.
    pub archive_download_user_enabled: bool,
    /// Whether share recipients may bundle shared files into an archive download.
    pub archive_download_share_enabled: bool,
}

/// Versioned bundle of public configuration consumed by the frontend on boot.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicFrontendConfig {
    /// Payload schema version; bump it whenever the bundle shape changes. Currently `3`.
    pub version: i32,
    /// Branding and login-method flags.
    pub branding: PublicBranding,
    /// Archive download capability flags.
    pub downloads: PublicFrontendDownloadConfig,
    /// Media-related flags.
    pub media: PublicFrontendMediaConfig,
}

/// Custom configuration entries exposed through the public config endpoint.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicCustomConfig {
    /// Custom key/value pairs visible to the requesting caller.
    pub entries: BTreeMap<String, String>,
}

/// Builds the public branding payload from the runtime config and current auth policy.
pub fn get_public_branding(state: &impl SharedRuntimeState) -> PublicBranding {
    let runtime_config = state.runtime_config();
    let auth_policy = auth_runtime::RuntimeAuthPolicy::from_runtime_config(runtime_config);
    PublicBranding {
        title: branding::title_or_default(runtime_config),
        description: branding::description_or_default(runtime_config),
        favicon_url: branding::favicon_url_or_default(runtime_config),
        wordmark_dark_url: branding::wordmark_dark_url_or_default(runtime_config),
        wordmark_light_url: branding::wordmark_light_url_or_default(runtime_config),
        site_urls: site_url::public_site_urls(runtime_config),
        allow_user_registration: auth_policy.public_registration_enabled(),
        passkey_login_enabled: auth_policy.passkey_login_enabled,
        password_login_enabled: auth_policy.password_login_enabled,
    }
}

/// Builds the versioned public frontend config bundle for the requesting caller.
pub fn get_public_frontend_config(state: &impl SharedRuntimeState) -> PublicFrontendConfig {
    PublicFrontendConfig {
        version: 3,
        branding: get_public_branding(state),
        downloads: public_frontend_download_config(state.runtime_config()),
        media: PublicFrontendMediaConfig {
            image_preview_preference: operations::frontend_image_preview_preference(
                state.runtime_config(),
            ),
        },
    }
}

fn public_frontend_download_config(
    runtime_config: &crate::config::RuntimeConfig,
) -> PublicFrontendDownloadConfig {
    PublicFrontendDownloadConfig {
        archive_download_user_enabled: operations::archive_download_user_enabled(runtime_config),
        archive_download_share_enabled: operations::archive_download_share_enabled(runtime_config),
    }
}

/// Returns the public preview app registry, keeping the default entries when unset.
pub fn get_public_preview_apps(state: &impl SharedRuntimeState) -> apps::PublicPreviewAppsConfig {
    apps::get_public_preview_apps(state)
}

/// Returns custom config entries visible to the caller; pass
/// `include_authenticated = true` to also include entries reserved for
/// authenticated users.
pub async fn get_public_custom_config(
    state: &impl SharedRuntimeState,
    include_authenticated: bool,
) -> Result<PublicCustomConfig> {
    let audience = if include_authenticated {
        aster_forge_config::ConfigAudience::Authenticated
    } else {
        aster_forge_config::ConfigAudience::Public
    };
    let entries = state
        .forge_stores()
        .system_config
        .list_visible_custom(audience)
        .await?
        .into_iter()
        .map(|config| (config.key, config.value))
        .collect();
    Ok(PublicCustomConfig { entries })
}

/// Returns the aggregated public media metadata support, memoized in a
/// short-TTL cache keyed by the config and policy snapshot state.
pub async fn get_public_media_data_support(
    state: &impl SharedRuntimeState,
) -> Result<media_processing::PublicMediaDataSupport> {
    let cache_key = public_media_data_support_cache_key(state);
    if let Some(cached) = PUBLIC_MEDIA_DATA_SUPPORT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }

    let support = build_public_media_data_support(state)?;
    PUBLIC_MEDIA_DATA_SUPPORT_CACHE
        .insert(cache_key, support.clone())
        .await;
    Ok(support)
}

pub(crate) fn invalidate_public_media_data_support_cache() {
    PUBLIC_MEDIA_DATA_SUPPORT_CACHE.invalidate_all();
}

/// Returns the aggregated public thumbnail support, memoized in a short-TTL
/// cache keyed by the config and policy snapshot state.
pub async fn get_public_thumbnail_support(
    state: &impl SharedRuntimeState,
) -> Result<media_processing::PublicThumbnailSupport> {
    let cache_key = public_thumbnail_support_cache_key(state);
    if let Some(cached) = PUBLIC_THUMBNAIL_SUPPORT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }

    let support = build_public_thumbnail_support(state)?;
    PUBLIC_THUMBNAIL_SUPPORT_CACHE
        .insert(cache_key, support.clone())
        .await;
    Ok(support)
}

pub(crate) fn invalidate_public_thumbnail_support_cache() {
    PUBLIC_THUMBNAIL_SUPPORT_CACHE.invalidate_all();
}

fn build_public_thumbnail_support(
    state: &impl SharedRuntimeState,
) -> Result<media_processing::PublicThumbnailSupport> {
    let mut support = media_processing::public_thumbnail_support(state.runtime_config());
    let mut image_thumbnail_extensions = support
        .image_thumbnail
        .extensions
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();

    for policy in state.policy_snapshot().all_policies() {
        let behavior = crate::storage::connectors::resolve_policy_behavior(
            state.driver_registry().connectors(),
            &policy,
        )?;
        if !behavior.uses_storage_native_thumbnail()
            || behavior.storage_native_thumbnail_extensions.is_empty()
        {
            continue;
        }

        // Public capability aggregation must stay descriptor-based: this endpoint
        // may scan every policy, and constructing drivers would warm remote clients.
        if crate::storage::connectors::storage_policy_supports_native_thumbnail(
            state.driver_registry().connectors(),
            &policy,
        )? {
            image_thumbnail_extensions.extend(behavior.storage_native_thumbnail_extensions);
        }
    }

    support.image_thumbnail.enabled = !image_thumbnail_extensions.is_empty();
    support.image_thumbnail.extensions = image_thumbnail_extensions.into_iter().collect();
    support.image_preview = support.image_thumbnail.clone();
    Ok(support)
}

fn build_public_media_data_support(
    state: &impl SharedRuntimeState,
) -> Result<media_processing::PublicMediaDataSupport> {
    let mut support = media_processing::public_media_data_support(state.runtime_config());
    if !support.enabled {
        return Ok(support);
    }

    let mut storage_native_extensions = BTreeSet::new();
    for policy in state.policy_snapshot().all_policies() {
        let behavior = crate::storage::connectors::resolve_policy_behavior(
            state.driver_registry().connectors(),
            &policy,
        )?;
        if !behavior.uses_storage_native_media_metadata()
            || behavior.storage_native_media_metadata_extensions.is_empty()
        {
            continue;
        }

        // Same boundary as thumbnails: descriptor capabilities are the source of
        // truth for static support without instantiating policy drivers.
        if crate::storage::connectors::storage_policy_supports_native_media_metadata(
            state.driver_registry().connectors(),
            &policy,
        )? {
            storage_native_extensions.extend(behavior.storage_native_media_metadata_extensions);
        }
    }

    if storage_native_extensions.is_empty() {
        return Ok(support);
    }

    // Public support is a capability union: an extension listed here means at
    // least one enabled policy can resolve it, not that every policy can.
    merge_storage_native_media_metadata_support(
        &mut support.kinds.audio,
        &storage_native_extensions,
    );
    merge_storage_native_media_metadata_support(
        &mut support.kinds.video,
        &storage_native_extensions,
    );
    Ok(support)
}

fn merge_storage_native_media_metadata_support(
    kind_support: &mut media_processing::PublicMediaDataKindSupport,
    storage_native_extensions: &BTreeSet<String>,
) {
    if kind_support.enabled
        && kind_support.match_kind == media_processing::PublicMediaDataSupportMatch::Any
    {
        return;
    }

    let mut extensions = kind_support
        .extensions
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    extensions.extend(storage_native_extensions.iter().cloned());
    kind_support.enabled = !extensions.is_empty();
    kind_support.match_kind = media_processing::PublicMediaDataSupportMatch::Extensions;
    kind_support.extensions = extensions.into_iter().collect();
}

fn public_media_data_support_cache_key(state: &impl SharedRuntimeState) -> String {
    let mut hasher = DefaultHasher::new();
    state
        .runtime_config()
        .get(media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY)
        .hash(&mut hasher);
    state
        .runtime_config()
        .get(operations::MEDIA_METADATA_ENABLED_KEY)
        .hash(&mut hasher);
    state
        .runtime_config()
        .get(operations::MEDIA_METADATA_MAX_SOURCE_BYTES_KEY)
        .hash(&mut hasher);
    hash_policy_snapshot_for_public_support(state, &mut hasher);

    format!(
        "{PUBLIC_MEDIA_DATA_SUPPORT_CACHE_KEY}:{:x}",
        hasher.finish()
    )
}

fn public_thumbnail_support_cache_key(state: &impl SharedRuntimeState) -> String {
    let mut hasher = DefaultHasher::new();
    state
        .runtime_config()
        .get(media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY)
        .hash(&mut hasher);
    hash_policy_snapshot_for_public_support(state, &mut hasher);

    format!("{PUBLIC_THUMBNAIL_SUPPORT_CACHE_KEY}:{:x}", hasher.finish())
}

fn hash_policy_snapshot_for_public_support(
    state: &impl SharedRuntimeState,
    hasher: &mut DefaultHasher,
) {
    let mut policies = state.policy_snapshot().all_policies();
    policies.sort_by_key(|policy| policy.id);
    for policy in policies {
        policy.id.hash(hasher);
        policy.connector_id.hash(hasher);
        policy.storage_config.as_ref().hash(hasher);
        policy.updated_at.hash(hasher);
    }
}

#[cfg(test)]
mod tests {
    use super::public_frontend_download_config;
    use crate::config::RuntimeConfig;
    use crate::config::definitions::{
        ALL_CONFIGS, ARCHIVE_DOWNLOAD_SHARE_ENABLED_KEY, ARCHIVE_DOWNLOAD_USER_ENABLED_KEY,
        CONFIG_CATEGORY_RUNTIME_MAINTENANCE,
    };
    use aster_forge_config::SystemConfigEntry;
    use aster_forge_utils::time::{Clock as _, SystemClock};
    use chrono::Utc;

    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        let category = ALL_CONFIGS
            .iter()
            .find(|definition| definition.key == key)
            .map(|definition| definition.category)
            .unwrap_or(CONFIG_CATEGORY_RUNTIME_MAINTENANCE);

        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: aster_forge_config::ConfigValueType::Boolean,
            requires_restart: false,
            is_sensitive: false,
            source: aster_forge_config::ConfigSource::System,
            visibility: aster_forge_config::ConfigVisibility::Private,
            namespace: String::new(),
            category: category.to_string(),
            description: "test".to_string(),
            updated_at: SystemClock.now(),
            updated_by: None,
        }
    }

    #[test]
    fn public_frontend_download_config_defaults_to_both_archive_capabilities() {
        let downloads = public_frontend_download_config(&RuntimeConfig::new());

        assert!(downloads.archive_download_user_enabled);
        assert!(downloads.archive_download_share_enabled);
    }

    #[test]
    fn public_frontend_download_config_maps_every_user_and_share_flag_combination() {
        for (user_enabled, share_enabled) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let runtime_config = RuntimeConfig::new();
            runtime_config.apply(config_model(
                ARCHIVE_DOWNLOAD_USER_ENABLED_KEY,
                if user_enabled { "true" } else { "false" },
            ));
            runtime_config.apply(config_model(
                ARCHIVE_DOWNLOAD_SHARE_ENABLED_KEY,
                if share_enabled { "true" } else { "false" },
            ));

            let downloads = public_frontend_download_config(&runtime_config);
            assert_eq!(downloads.archive_download_user_enabled, user_enabled);
            assert_eq!(downloads.archive_download_share_enabled, share_enabled);
        }
    }
}
