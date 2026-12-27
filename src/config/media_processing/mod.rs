//! 媒体处理相关 runtime config。

use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_utils::setting::{Bounded, Positive, Switch};

use crate::config::definitions::{CONFIG_CATEGORY_FILE_PROCESSING_MEDIA, Product};
use crate::config::settings::{DerivativeDimensionBounds, SettingValueError, SettingValueProblem};

aster_forge_config::define_config_group! {
    /// The runtime settings of this domain.
    pub group Media: ConfigGroup<Product>;
    /// Maximum original file size eligible for thumbnail generation in bytes
    pub const THUMBNAIL_MAX_SOURCE_BYTES: Bounded<Positive> = ("thumbnail_max_source_bytes", Bounded::new::<67108864>)
        .i18n("settings_item_thumbnail_max_source_bytes_label", "settings_item_thumbnail_max_source_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Maximum original file size eligible for thumbnail generation in bytes");
    /// Maximum generated thumbnail width or height in pixels
    pub const THUMBNAIL_MAX_DIMENSION: Bounded<DerivativeDimensionBounds> = ("thumbnail_max_dimension", Bounded::new::<400>)
        .i18n("settings_item_thumbnail_max_dimension_label", "settings_item_thumbnail_max_dimension_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Maximum generated thumbnail width or height in pixels");
    /// Maximum generated image preview width or height in pixels
    pub const IMAGE_PREVIEW_MAX_DIMENSION: Bounded<DerivativeDimensionBounds> = ("image_preview_max_dimension", Bounded::new::<1600>)
        .i18n("settings_item_image_preview_max_dimension_label", "settings_item_image_preview_max_dimension_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Maximum generated image preview width or height in pixels");
    /// Enable backend blob-level media metadata extraction and cache
    pub const MEDIA_METADATA_ENABLED: Switch = ("media_metadata_enabled", || Switch::from(true))
        .i18n("settings_item_media_metadata_enabled_label", "settings_item_media_metadata_enabled_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Enable backend blob-level media metadata extraction and cache");
    /// Maximum original file size eligible for backend media metadata extraction in bytes
    pub const MEDIA_METADATA_MAX_SOURCE_BYTES: Bounded<Positive> = ("media_metadata_max_source_bytes", Bounded::new::<268435456>)
        .i18n("settings_item_media_metadata_max_source_bytes_label", "settings_item_media_metadata_max_source_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Maximum original file size eligible for backend media metadata extraction in bytes");
    /// Unified media processing registry for thumbnail and metadata processors
    pub const MEDIA_PROCESSING_REGISTRY_JSON: MediaProcessingRegistryJson = ("media_processing_registry_json", MediaProcessingRegistryJson::default_value)
        .i18n("settings_item_media_processing_registry_json_label", "settings_item_media_processing_registry_json_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Unified media processing registry for thumbnail and metadata processors");
    /// Default web frontend image preview strategy: original_first or preview_first
    pub const FRONTEND_IMAGE_PREVIEW_PREFERENCE: PublicImagePreviewPreference = ("frontend_image_preview_preference", || PublicImagePreviewPreference::OriginalFirst)
        .i18n("settings_item_frontend_image_preview_preference_label", "settings_item_frontend_image_preview_preference_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_MEDIA)
        .described("Default web frontend image preview strategy: original_first or preview_first");
}

/// Key of [`THUMBNAIL_MAX_SOURCE_BYTES`].
pub const THUMBNAIL_MAX_SOURCE_BYTES_KEY: &str = THUMBNAIL_MAX_SOURCE_BYTES.key();
/// Key of [`THUMBNAIL_MAX_DIMENSION`].
pub const THUMBNAIL_MAX_DIMENSION_KEY: &str = THUMBNAIL_MAX_DIMENSION.key();
/// Key of [`IMAGE_PREVIEW_MAX_DIMENSION`].
pub const IMAGE_PREVIEW_MAX_DIMENSION_KEY: &str = IMAGE_PREVIEW_MAX_DIMENSION.key();
/// Key of [`MEDIA_METADATA_ENABLED`].
pub const MEDIA_METADATA_ENABLED_KEY: &str = MEDIA_METADATA_ENABLED.key();
/// Key of [`MEDIA_METADATA_MAX_SOURCE_BYTES`].
pub const MEDIA_METADATA_MAX_SOURCE_BYTES_KEY: &str = MEDIA_METADATA_MAX_SOURCE_BYTES.key();
/// Key of [`MEDIA_PROCESSING_REGISTRY_JSON`].
pub const MEDIA_PROCESSING_REGISTRY_JSON_KEY: &str = MEDIA_PROCESSING_REGISTRY_JSON.key();
/// Key of [`FRONTEND_IMAGE_PREVIEW_PREFERENCE`].
pub const FRONTEND_IMAGE_PREVIEW_PREFERENCE_KEY: &str = FRONTEND_IMAGE_PREVIEW_PREFERENCE.key();

/// The unified media processing registry JSON, stored normalized pretty-printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProcessingRegistryJson(String);

impl MediaProcessingRegistryJson {
    /// The built-in media processing registry JSON.
    #[must_use]
    pub fn default_value() -> Self {
        Self(default_media_processing_registry_json())
    }

    /// The stored JSON text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for MediaProcessingRegistryJson {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        normalize_media_processing_registry_config_value(value)
            .map(Self)
            .map_err(|_| {
                SettingValueError::new(
                    MEDIA_PROCESSING_REGISTRY_JSON_KEY,
                    SettingValueProblem::InvalidFormat("is not a valid media processing registry"),
                )
            })
    }
}

impl fmt::Display for MediaProcessingRegistryJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for MediaProcessingRegistryJson {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Multiline;
}

impl FromStr for types::PublicImagePreviewPreference {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim() {
            "original_first" => Ok(Self::OriginalFirst),
            "preview_first" => Ok(Self::PreviewFirst),
            _ => Err(SettingValueError::new(
                FRONTEND_IMAGE_PREVIEW_PREFERENCE_KEY,
                SettingValueProblem::InvalidFormat("must be original_first or preview_first"),
            )),
        }
    }
}

impl fmt::Display for types::PublicImagePreviewPreference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl SettingValue for types::PublicImagePreviewPreference {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

mod registry;
#[cfg(test)]
mod tests;
mod types;

pub use registry::default_processor_config_for_kind;
pub use registry::{
    builtin_audio_metadata_supports_extension, builtin_image_metadata_supports_extension,
    builtin_images_supports_extension, command_is_available, default_media_processing_registry,
    default_media_processing_registry_json, default_uses_for_kind,
    ffmpeg_command_from_registry_value, ffprobe_command_from_registry,
    ffprobe_command_from_registry_value, file_extension, media_processing_registry,
    media_processing_runtime_status, normalize_existing_media_processing_registry_config_value,
    normalize_ffmpeg_command, normalize_ffprobe_command,
    normalize_media_processing_registry_config_value, normalize_vips_command,
    parse_media_processor_kind, processor_candidates_for_file_name, processor_candidates_for_use,
    processor_config_for_kind, processor_supports_use, public_media_data_support,
    public_thumbnail_support, vips_command_from_registry_value,
};
pub use types::{
    BUILTIN_AUDIO_METADATA_EXTENSIONS, BUILTIN_AUDIO_THUMBNAIL_EXTENSIONS,
    BUILTIN_IMAGE_METADATA_EXTENSIONS, BUILTIN_IMAGES_SUPPORTED_EXTENSIONS, DEFAULT_FFMPEG_COMMAND,
    DEFAULT_FFMPEG_EXTENSIONS, DEFAULT_FFPROBE_COMMAND, DEFAULT_FFPROBE_EXTENSIONS,
    DEFAULT_VIPS_COMMAND, DEFAULT_VIPS_EXTENSIONS, MEDIA_PROCESSING_REGISTRY_VERSION,
    MEDIA_PROCESSING_RUNTIME_STATUS_VERSION, MatchedMediaProcessor, MediaProcessingMatchKind,
    MediaProcessingProcessorConfig, MediaProcessingProcessorRuntimeConfig,
    MediaProcessingProcessorRuntimeStatus, MediaProcessingRegistryConfig,
    MediaProcessingRuntimeStatus, MediaProcessingUnavailableReason, MediaProcessingUse,
    PUBLIC_MEDIA_DATA_MAX_SAFE_SOURCE_BYTES, PUBLIC_MEDIA_DATA_SUPPORT_VERSION,
    PUBLIC_THUMBNAIL_SUPPORT_VERSION, PublicExtensionSupport, PublicImagePreviewPreference,
    PublicMediaDataKindSupport, PublicMediaDataKindsSupport, PublicMediaDataSupport,
    PublicMediaDataSupportMatch, PublicThumbnailSupport,
};
