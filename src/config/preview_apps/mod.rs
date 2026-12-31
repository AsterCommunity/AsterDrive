//! 预览应用注册表的 runtime config 键、类型、校验与默认值。
//!
//! 键、JSON schema、校验和默认值归 config 所有；运行时读取、回退和启用项过滤由
//! 运行时读取与回退由 `services::preview::apps` 承担。默认 JSON 必须与内置应用集保持一致，
//! 由本模块的对齐测试锁定。

use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};

use crate::config::definitions::{CONFIG_CATEGORY_SITE_PREVIEW, Product};
use crate::config::settings::{SettingValueError, SettingValueProblem};

aster_forge_config::define_config_group! {
    /// The runtime settings of this domain.
    pub group PreviewApps: ConfigGroup<Product>;
    /// Public preview app registry used by the web frontend, including extension bindings
    pub const PREVIEW_APPS_CONFIG: PreviewAppsJson = ("frontend_preview_apps_json", PreviewAppsJson::default_value)
        .i18n("settings_item_frontend_preview_apps_json_label", "settings_item_frontend_preview_apps_json_desc")
        .in_category(CONFIG_CATEGORY_SITE_PREVIEW)
        .described("Public preview app registry used by the web frontend, including extension bindings");
}

/// Key of [`PREVIEW_APPS_CONFIG`].
pub const PREVIEW_APPS_CONFIG_KEY: &str = PREVIEW_APPS_CONFIG.key();

/// The public preview app registry JSON, stored normalized pretty-printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewAppsJson(String);

impl PreviewAppsJson {
    /// The built-in preview app registry JSON.
    #[must_use]
    pub fn default_value() -> Self {
        Self(DEFAULT_PUBLIC_PREVIEW_APPS_JSON.to_string())
    }

    /// The stored JSON text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for PreviewAppsJson {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        normalize_public_preview_apps_config_value(value)
            .map(Self)
            .map_err(|_| {
                SettingValueError::new(
                    PREVIEW_APPS_CONFIG_KEY,
                    SettingValueProblem::InvalidFormat("is not a valid preview app registry"),
                )
            })
    }
}

impl fmt::Display for PreviewAppsJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for PreviewAppsJson {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Multiline;
}

/// Pretty JSON document seeded into the runtime config when the preview app
/// registry is missing. Must stay byte-identical to the serialization of the
/// built-in app set; pinned by a parity test in this module.
pub const DEFAULT_PUBLIC_PREVIEW_APPS_JSON: &str = r#"{
  "version": 2,
  "apps": [
    {
      "key": "builtin.image",
      "provider": "builtin",
      "icon": "/static/preview-apps/image.svg",
      "enabled": true,
      "labels": {
        "en": "Image preview",
        "zh": "图片预览"
      }
    },
    {
      "key": "builtin.video",
      "provider": "builtin",
      "icon": "/static/preview-apps/video.svg",
      "enabled": true,
      "labels": {
        "en": "Video preview",
        "zh": "视频预览"
      }
    },
    {
      "key": "builtin.audio",
      "provider": "builtin",
      "icon": "/static/preview-apps/audio.svg",
      "enabled": true,
      "labels": {
        "en": "Audio preview",
        "zh": "音频预览"
      }
    },
    {
      "key": "builtin.pdf",
      "provider": "builtin",
      "icon": "/static/preview-apps/pdf.svg",
      "enabled": true,
      "labels": {
        "en": "PDF preview",
        "zh": "PDF 预览"
      },
      "extensions": [
        "pdf"
      ]
    },
    {
      "key": "builtin.office_microsoft",
      "provider": "url_template",
      "icon": "/static/preview-apps/microsoft-onedrive.svg",
      "enabled": true,
      "labels": {
        "en": "Microsoft Viewer",
        "zh": "Microsoft 预览器"
      },
      "extensions": [
        "doc",
        "docx",
        "xls",
        "xlsx",
        "ppt",
        "pptx"
      ],
      "config": {
        "mode": "iframe",
        "url_template": "https://view.officeapps.live.com/op/embed.aspx?src={{file_preview_url}}",
        "allowed_origins": [
          "https://view.officeapps.live.com"
        ]
      }
    },
    {
      "key": "builtin.office_google",
      "provider": "url_template",
      "icon": "/static/preview-apps/google-drive.svg",
      "enabled": true,
      "labels": {
        "en": "Google Viewer",
        "zh": "Google 预览器"
      },
      "extensions": [
        "doc",
        "docx",
        "xls",
        "xlsx",
        "ppt",
        "pptx",
        "odt",
        "ods",
        "odp"
      ],
      "config": {
        "mode": "iframe",
        "url_template": "https://docs.google.com/gview?embedded=true&url={{file_preview_url}}",
        "allowed_origins": [
          "https://docs.google.com"
        ]
      }
    },
    {
      "key": "builtin.markdown",
      "provider": "builtin",
      "icon": "/static/preview-apps/markdown.svg",
      "enabled": true,
      "labels": {
        "en": "Markdown preview",
        "zh": "Markdown 预览"
      },
      "extensions": [
        "md",
        "markdown"
      ]
    },
    {
      "key": "builtin.table",
      "provider": "builtin",
      "icon": "/static/preview-apps/table.svg",
      "enabled": true,
      "labels": {
        "en": "Table preview",
        "zh": "表格预览"
      },
      "extensions": [
        "csv",
        "tsv"
      ],
      "config": {
        "delimiter": "auto"
      }
    },
    {
      "key": "builtin.formatted",
      "provider": "builtin",
      "icon": "/static/preview-apps/json.svg",
      "enabled": true,
      "labels": {
        "en": "Formatted view",
        "zh": "格式化视图"
      },
      "extensions": [
        "json",
        "xml"
      ]
    },
    {
      "key": "builtin.code",
      "provider": "builtin",
      "icon": "/static/preview-apps/code.svg",
      "enabled": true,
      "labels": {
        "en": "Source view",
        "zh": "源码视图"
      }
    },
    {
      "key": "builtin.try_text",
      "provider": "builtin",
      "icon": "/static/preview-apps/file.svg",
      "enabled": true,
      "labels": {
        "en": "Open as text",
        "zh": "以文本方式打开"
      }
    },
    {
      "key": "builtin.archive",
      "provider": "builtin",
      "icon": "/static/preview-apps/archive.svg",
      "enabled": true,
      "labels": {
        "en": "Archive preview",
        "zh": "压缩包预览"
      },
      "extensions": [
        "zip"
      ]
    }
  ]
}"#;

mod defaults;
mod normalize;
#[cfg(test)]
mod tests;
/// 预览应用配置类型。
pub mod types;

pub use defaults::default_public_preview_apps;
pub use normalize::normalize_public_preview_apps_config_value;
pub(crate) use normalize::{
    parse_public_preview_apps_config, public_preview_apps_config_has_missing_required_builtins,
};
pub use types::{
    PreviewAppProvider, PreviewOpenMode, PublicPreviewAppConfig, PublicPreviewAppDefinition,
    PublicPreviewAppsConfig,
};

const PREVIEW_APPS_VERSION: i32 = 2;
const BUILTIN_TABLE_PREVIEW_APP_KEY: &str = "builtin.table";
const BUILTIN_ARCHIVE_PREVIEW_APP_KEY: &str = "builtin.archive";
const DEFAULT_TABLE_PREVIEW_DELIMITER: &str = "auto";
const PREVIEW_APP_ICON_ARCHIVE: &str = "/static/preview-apps/archive.svg";
const PREVIEW_APP_ICON_AUDIO: &str = "/static/preview-apps/audio.svg";
const PREVIEW_APP_ICON_CODE: &str = "/static/preview-apps/code.svg";
const PREVIEW_APP_ICON_FILE: &str = "/static/preview-apps/file.svg";
const PREVIEW_APP_ICON_GOOGLE_DRIVE: &str = "/static/preview-apps/google-drive.svg";
const PREVIEW_APP_ICON_IMAGE: &str = "/static/preview-apps/image.svg";
const PREVIEW_APP_ICON_JSON: &str = "/static/preview-apps/json.svg";
const PREVIEW_APP_ICON_MARKDOWN: &str = "/static/preview-apps/markdown.svg";
const PREVIEW_APP_ICON_MICROSOFT_ONEDRIVE: &str = "/static/preview-apps/microsoft-onedrive.svg";
const PREVIEW_APP_ICON_PDF: &str = "/static/preview-apps/pdf.svg";
const PREVIEW_APP_ICON_TABLE: &str = "/static/preview-apps/table.svg";
const PREVIEW_APP_ICON_VIDEO: &str = "/static/preview-apps/video.svg";

const REQUIRED_BUILTIN_PREVIEW_APP_KEYS: &[&str] = &[
    "builtin.image",
    "builtin.video",
    "builtin.audio",
    "builtin.pdf",
    "builtin.markdown",
    BUILTIN_TABLE_PREVIEW_APP_KEY,
    "builtin.formatted",
    "builtin.code",
    "builtin.try_text",
    BUILTIN_ARCHIVE_PREVIEW_APP_KEY,
];

const fn default_preview_apps_version() -> i32 {
    PREVIEW_APPS_VERSION
}

const fn default_true() -> bool {
    true
}

fn is_table_preview_app_key(key: &str) -> bool {
    key.trim() == BUILTIN_TABLE_PREVIEW_APP_KEY
}

fn is_required_builtin_preview_app_key(key: &str) -> bool {
    REQUIRED_BUILTIN_PREVIEW_APP_KEYS.contains(&key)
}
