use super::*;
use crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY;
use aster_forge_db::DatabaseConfig;

async fn setup_db() -> (DatabaseConnection, SystemConfigStore) {
    let handles = crate::db::connection::open(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("config repo test DB should connect");
    let stores = crate::db::connection::migrate(
        handles.writer(),
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_crypto::MasterKey::generate(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("config repo migrations should succeed");
    (handles.writer().clone(), stores.system_config)
}

async fn media_processing_registry_config(
    store: &SystemConfigStore,
) -> media_processing::MediaProcessingRegistryConfig {
    let stored = store
        .find(MEDIA_PROCESSING_REGISTRY_JSON_KEY)
        .await
        .expect("media processing config lookup should succeed")
        .expect("media processing config should exist");
    serde_json::from_str(&stored.value)
        .expect("stored media processing config should be valid JSON")
}

#[tokio::test]
async fn ensure_defaults_keeps_media_processing_registry_default_when_bootstrap_env_disabled() {
    let (db, store) = setup_db().await;

    ensure_defaults_with_env(&db, &store, &|_| None)
        .await
        .expect("ensure_defaults should succeed");

    let stored = store
        .find(MEDIA_PROCESSING_REGISTRY_JSON_KEY)
        .await
        .expect("media processing config lookup should succeed")
        .expect("media processing config should exist");

    assert_eq!(
        stored.value,
        media_processing::default_media_processing_registry_json()
    );
}

#[tokio::test]
async fn ensure_defaults_uses_http_compatible_auth_cookie_default() {
    let (db, store) = setup_db().await;

    ensure_defaults_with_env(&db, &store, &|_| None)
        .await
        .expect("ensure_defaults should succeed");

    let stored = store
        .find(crate::config::auth_runtime::AUTH_COOKIE_SECURE_KEY)
        .await
        .expect("auth cookie config lookup should succeed")
        .expect("auth cookie config should exist");
    assert_eq!(stored.value, "false");
}

#[tokio::test]
async fn ensure_defaults_bootstraps_cli_processors_without_losing_default_bindings() {
    let (db, store) = setup_db().await;

    ensure_defaults_with_env(&db, &store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("1".to_string()),
        _ => None,
    })
    .await
    .expect("ensure_defaults should succeed");

    let config = media_processing_registry_config(&store).await;
    let vips = media_processing::processor_config_for_kind(&config, MediaProcessorKind::VipsCli)
        .expect("vips config should exist");
    let ffmpeg =
        media_processing::processor_config_for_kind(&config, MediaProcessorKind::FfmpegCli)
            .expect("ffmpeg config should exist");
    let ffprobe =
        media_processing::processor_config_for_kind(&config, MediaProcessorKind::FfprobeCli)
            .expect("ffprobe config should exist");

    assert!(vips.enabled);
    assert_eq!(
        vips.extensions,
        media_processing::default_processor_config_for_kind(MediaProcessorKind::VipsCli).extensions
    );
    assert_eq!(
        vips.config.command.as_deref(),
        Some(media_processing::DEFAULT_VIPS_COMMAND)
    );

    assert!(ffmpeg.enabled);
    assert_eq!(
        ffmpeg.extensions,
        media_processing::default_processor_config_for_kind(MediaProcessorKind::FfmpegCli)
            .extensions
    );
    assert_eq!(
        ffmpeg.config.command.as_deref(),
        Some(media_processing::DEFAULT_FFMPEG_COMMAND)
    );

    assert!(ffprobe.enabled);
    assert_eq!(
        ffprobe.extensions,
        media_processing::default_processor_config_for_kind(MediaProcessorKind::FfprobeCli)
            .extensions
    );
    assert_eq!(
        ffprobe.config.command.as_deref(),
        Some(media_processing::DEFAULT_FFPROBE_COMMAND)
    );
}

#[tokio::test]
async fn ensure_defaults_ignores_invalid_bootstrap_media_processor_flags() {
    let (db, store) = setup_db().await;

    ensure_defaults_with_env(&db, &store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV => Some("definitely".to_string()),
        _ => None,
    })
    .await
    .expect("ensure_defaults should succeed");

    let config = media_processing_registry_config(&store).await;
    let vips = media_processing::processor_config_for_kind(&config, MediaProcessorKind::VipsCli)
        .expect("vips config should exist");

    assert!(!vips.enabled);
}

#[tokio::test]
async fn ensure_defaults_does_not_override_existing_media_processing_registry() {
    let (db, store) = setup_db().await;
    let existing = r#"{
  "version": 1,
  "processors": [
{
  "kind": "vips_cli",
  "enabled": false,
  "extensions": [
    "heic"
  ],
  "config": {
    "command": "vips"
  }
},
{
  "kind": "ffmpeg_cli",
  "enabled": true,
  "extensions": [
    "mp4"
  ],
  "config": {
    "command": "ffmpeg"
  }
},
{
  "kind": "images",
  "enabled": true
}
  ]
}"#;

    store
        .ensure_system_value_if_missing(MEDIA_PROCESSING_REGISTRY_JSON_KEY, existing)
        .await
        .expect("initial media processing config insert should succeed");

    ensure_defaults_with_env(&db, &store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("1".to_string()),
        _ => None,
    })
    .await
    .expect("ensure_defaults should succeed");

    let config = media_processing_registry_config(&store).await;
    let vips = media_processing::processor_config_for_kind(&config, MediaProcessorKind::VipsCli)
        .expect("vips config should exist");
    let ffmpeg =
        media_processing::processor_config_for_kind(&config, MediaProcessorKind::FfmpegCli)
            .expect("ffmpeg config should exist");
    let images = media_processing::processor_config_for_kind(&config, MediaProcessorKind::Images)
        .expect("images config should exist");

    assert_eq!(
        config.version,
        media_processing::MEDIA_PROCESSING_REGISTRY_VERSION
    );
    assert!(!vips.enabled);
    assert_eq!(vips.extensions, vec!["heic".to_string()]);
    assert_eq!(
        vips.config.command.as_deref(),
        Some(media_processing::DEFAULT_VIPS_COMMAND)
    );
    assert!(ffmpeg.enabled);
    assert_eq!(ffmpeg.extensions, vec!["mp4".to_string()]);
    assert_eq!(
        ffmpeg.config.command.as_deref(),
        Some(media_processing::DEFAULT_FFMPEG_COMMAND)
    );
    assert!(images.enabled);
}

#[tokio::test]
async fn ensure_defaults_preserves_media_processor_config_across_full_slim_switches() {
    let (full_db, full_store) = setup_db().await;
    ensure_defaults_with_env(&full_db, &full_store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("true".to_string()),
        _ => None,
    })
    .await
    .expect("fresh full-image defaults should succeed");

    ensure_defaults_with_env(&full_db, &full_store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("false".to_string()),
        _ => None,
    })
    .await
    .expect("full-to-slim default sync should succeed");
    let full_to_slim = media_processing_registry_config(&full_store).await;
    for kind in [
        MediaProcessorKind::VipsCli,
        MediaProcessorKind::FfmpegCli,
        MediaProcessorKind::FfprobeCli,
    ] {
        assert!(
            media_processing::processor_config_for_kind(&full_to_slim, kind)
                .expect("external processor should remain configured")
                .enabled,
            "full-to-slim must preserve enabled state for {}",
            kind.as_str()
        );
    }

    let (slim_db, slim_store) = setup_db().await;
    ensure_defaults_with_env(&slim_db, &slim_store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("false".to_string()),
        _ => None,
    })
    .await
    .expect("fresh slim-image defaults should succeed");

    ensure_defaults_with_env(&slim_db, &slim_store, &|name| match name {
        BOOTSTRAP_ENABLE_VIPS_CLI_ENV
        | BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV
        | BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV => Some("true".to_string()),
        _ => None,
    })
    .await
    .expect("slim-to-full default sync should succeed");
    let slim_to_full = media_processing_registry_config(&slim_store).await;
    for kind in [
        MediaProcessorKind::VipsCli,
        MediaProcessorKind::FfmpegCli,
        MediaProcessorKind::FfprobeCli,
    ] {
        assert!(
            !media_processing::processor_config_for_kind(&slim_to_full, kind)
                .expect("external processor should remain configured")
                .enabled,
            "slim-to-full must preserve disabled state for {}",
            kind.as_str()
        );
    }
}

#[tokio::test]
async fn ensure_defaults_migrates_legacy_cors_origin_values_to_string_arrays() {
    let (db, store) = setup_db().await;
    store.ensure_system_value_if_missing(crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
        "https://b.example.com,chrome-extension://iikmkjmpaadaobahmlepeloendndfphd,https://b.example.com",
    )
    .await
    .expect("legacy CORS config insert should succeed");

    ensure_defaults_with_env(&db, &store, &|_| None)
        .await
        .expect("ensure_defaults should migrate legacy CORS origins");

    let stored = store
        .find(crate::config::cors::CORS_ALLOWED_ORIGINS_KEY)
        .await
        .expect("CORS config lookup should succeed")
        .expect("CORS config should exist");
    assert_eq!(
        stored.value_type,
        aster_forge_config::ConfigValueType::StringArray
    );
    assert_eq!(
        stored.value,
        r#"["chrome-extension://iikmkjmpaadaobahmlepeloendndfphd","https://b.example.com"]"#
    );
}

#[tokio::test]
async fn ensure_defaults_clears_invalid_legacy_cors_origin_values() {
    let (db, store) = setup_db().await;
    store
        .ensure_system_value_if_missing(
            crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
            "ftp://backup.example.com",
        )
        .await
        .expect("invalid legacy CORS config insert should succeed");

    ensure_defaults_with_env(&db, &store, &|_| None)
        .await
        .expect("ensure_defaults should safely migrate invalid CORS origins");

    let stored = store
        .find(crate::config::cors::CORS_ALLOWED_ORIGINS_KEY)
        .await
        .expect("CORS config lookup should succeed")
        .expect("CORS config should exist");
    assert_eq!(
        stored.value_type,
        aster_forge_config::ConfigValueType::StringArray
    );
    assert_eq!(stored.value, "[]");
}

#[tokio::test]
async fn ensure_defaults_restores_missing_preview_builtins_without_overwriting_existing_apps() {
    let (db, store) = setup_db().await;
    let existing = r#"{
  "version": 2,
  "apps": [
{
  "key": "builtin.image",
  "provider": "builtin",
  "icon": "/custom/image.svg",
  "labels": {
    "en": "Custom image"
  }
},
{
  "key": "custom.viewer",
  "provider": "url_template",
  "icon": "https://viewer.example.com/icon.svg",
  "enabled": true,
  "labels": {
    "en": "Viewer"
  },
  "extensions": [
    "txt"
  ],
  "config": {
    "mode": "iframe",
    "url_template": "https://viewer.example.com/?src={{file_preview_url}}"
  }
}
  ]
}"#;

    store
        .ensure_system_value_if_missing(PREVIEW_APPS_CONFIG_KEY, existing)
        .await
        .expect("initial preview app config insert should succeed");

    ensure_defaults_with_env(&db, &store, &|_| None)
        .await
        .expect("ensure_defaults should succeed");

    let stored = store
        .find(PREVIEW_APPS_CONFIG_KEY)
        .await
        .expect("preview app config lookup should succeed")
        .expect("preview app config should exist");
    let config: apps::PublicPreviewAppsConfig =
        serde_json::from_str(&stored.value).expect("stored preview apps should parse");

    assert!(config.apps.iter().any(|app| {
        app.key == "builtin.image"
            && app.icon == "/custom/image.svg"
            && app
                .labels
                .get("en")
                .is_some_and(|label| label == "Custom image")
    }));
    assert!(config.apps.iter().any(|app| app.key == "custom.viewer"));
    assert!(config.apps.iter().any(|app| {
        app.key == "builtin.archive" && app.extensions.iter().any(|ext| ext == "zip")
    }));
    assert!(config.apps.iter().any(|app| app.key == "builtin.code"));
}
