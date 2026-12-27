//! 预览应用注册表的 runtime config 键、类型与默认值。
//!
//! 键与种子默认值归 config 所有；预览应用的解析、校验和运行时回退由
//! `services::preview::apps` 承担。默认 JSON 必须与内置应用集保持一致，
//! 由 services 侧的对齐测试锁定。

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
        crate::services::preview::apps::normalize_public_preview_apps_config_value(value)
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
/// built-in app set; pinned by a parity test in `services::preview::apps`.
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
