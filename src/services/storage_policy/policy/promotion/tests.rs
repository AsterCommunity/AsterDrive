use crate::test_support::test_now;
use async_trait::async_trait;
use tokio::io::AsyncRead;

use super::*;
use aster_drive_storage::{
    BlobMetadata, StorageConnectorPromotionRequirement, StorageDriver, StorageErrorKind,
    storage_driver_error,
};

struct PromotionMetadataDriver {
    size: Option<u64>,
    delay: Option<Duration>,
}

#[async_trait]
impl StorageDriver for PromotionMetadataDriver {
    async fn put(&self, _path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
        Err(unexpected_driver_call("put"))
    }

    async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
        Err(unexpected_driver_call("get"))
    }

    async fn get_stream(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
        Err(unexpected_driver_call("get_stream"))
    }

    async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
        Err(unexpected_driver_call("delete"))
    }

    async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
        Err(unexpected_driver_call("exists"))
    }

    async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        self.size
            .map(|size| BlobMetadata {
                size,
                content_type: None,
            })
            .ok_or_else(|| {
                storage_driver_error(StorageErrorKind::Transient, "metadata unavailable")
            })
    }
}

fn unexpected_driver_call(operation: &str) -> aster_drive_storage::StorageError {
    storage_driver_error(
        StorageErrorKind::Unsupported,
        format!("unexpected {operation}"),
    )
}

fn promotion_blob(size: i64) -> aster_drive_model::entities::file_blob::Model {
    let now = test_now();
    aster_drive_model::entities::file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        id: 7,
        hash: "hash".to_string(),
        size,
        policy_id: 3,
        storage_path: Some("objects/sample".to_string()),
        backing: aster_drive_model::types::file_blob::FileBlobBacking::Stored,
        thumbnail_path: None,
        thumbnail_processor: None,
        thumbnail_version: None,
        ref_count: 1,
        created_at: now,
        updated_at: now,
    }
}

fn promotion_with_requirements(
    requirements: Vec<StorageConnectorPromotionRequirement>,
) -> StorageConnectorPromotionDescriptor {
    StorageConnectorPromotionDescriptor {
        promotion_id: StorageConnectorPromotionId::declared("test_promotion"),
        source_connector_id: ConnectorId::new("com.example.source"),
        description_key: "description".to_string(),
        confirmation_key: "confirmation".to_string(),
        requirements,
        config_mappings: Vec::new(),
        credential_mappings: Vec::new(),
    }
}

#[tokio::test]
async fn sample_verifies_metadata_and_size() {
    let blob = promotion_blob(12);
    verify_promotion_blob_sample(
        &PromotionMetadataDriver {
            size: Some(12),
            delay: None,
        },
        std::slice::from_ref(&blob),
    )
    .await
    .expect("matching metadata should pass");

    let error = verify_promotion_blob_sample(
        &PromotionMetadataDriver {
            size: Some(11),
            delay: None,
        },
        std::slice::from_ref(&blob),
    )
    .await
    .expect_err("size mismatch must block promotion");
    assert!(error.message().contains("size mismatch"));

    let error = verify_promotion_blob_sample(
        &PromotionMetadataDriver {
            size: None,
            delay: None,
        },
        &[blob],
    )
    .await
    .expect_err("metadata failure must block promotion");
    assert!(error.message().contains("verify existing object"));
    assert!(error.message().contains("blob id 7"));

    let mut missing_path = promotion_blob(12);
    missing_path.storage_path = None;
    let error = verify_promotion_blob_sample(
        &PromotionMetadataDriver {
            size: Some(12),
            delay: None,
        },
        &[missing_path],
    )
    .await
    .expect_err("stored blob without path must fail");
    assert!(
        error
            .message()
            .contains("stored blob 7 has no storage path")
    );
}

#[tokio::test]
async fn sample_verification_has_a_total_timeout() {
    let error = verify_promotion_blob_sample_with_timeout(
        &PromotionMetadataDriver {
            size: Some(12),
            delay: Some(Duration::from_millis(20)),
        },
        &[promotion_blob(12)],
        Duration::from_millis(1),
    )
    .await
    .expect_err("slow metadata must hit the total sample timeout");
    assert!(error.message().contains("timed out"));
}

#[tokio::test]
async fn metadata_test_driver_rejects_unexpected_operations() {
    let driver = PromotionMetadataDriver {
        size: Some(1),
        delay: None,
    };
    assert!(driver.put("path", b"data").await.is_err());
    assert!(driver.get("path").await.is_err());
    assert!(driver.get_stream("path").await.is_err());
    assert!(driver.delete("path").await.is_err());
    assert!(driver.exists("path").await.is_err());
    assert!(unexpected_driver_call("probe").message().contains("probe"));
}

#[test]
fn matchers_cover_prefix_suffix_url_case_negation_and_all_requirements() {
    let values = BTreeMap::from([
        ("provider".to_string(), serde_json::json!("Alibaba-OSS")),
        ("bucket".to_string(), serde_json::json!("archive-prod")),
        (
            "endpoint".to_string(),
            serde_json::json!("HTTPS://archive.oss-cn-hangzhou.aliyuncs.com"),
        ),
        ("region".to_string(), serde_json::json!("cn-hangzhou")),
    ]);
    let promotion = promotion_with_requirements(vec![
        requirement(
            "provider",
            StorageConnectorPromotionValueMatcher::StringEquals {
                value: "alibaba-oss".to_string(),
                case_sensitive: false,
            },
            false,
        ),
        requirement(
            "bucket",
            StorageConnectorPromotionValueMatcher::StringSuffix {
                suffix: "-PROD".to_string(),
                case_sensitive: false,
            },
            false,
        ),
        requirement(
            "endpoint",
            StorageConnectorPromotionValueMatcher::StringPrefix {
                prefix: "https://".to_string(),
                case_sensitive: false,
            },
            false,
        ),
        requirement(
            "endpoint",
            StorageConnectorPromotionValueMatcher::UrlHostSuffix {
                suffix: ".aliyuncs.com".to_string(),
            },
            false,
        ),
        requirement(
            "region",
            StorageConnectorPromotionValueMatcher::StringEquals {
                value: "auto".to_string(),
                case_sensitive: false,
            },
            true,
        ),
    ]);
    assert!(promotion_requirements_match(&promotion, &values));

    let case_sensitive = promotion_with_requirements(vec![requirement(
        "provider",
        StorageConnectorPromotionValueMatcher::StringEquals {
            value: "alibaba-oss".to_string(),
            case_sensitive: true,
        },
        false,
    )]);
    assert!(!promotion_requirements_match(&case_sensitive, &values));

    let missing = promotion_with_requirements(vec![requirement(
        "missing",
        StorageConnectorPromotionValueMatcher::StringEquals {
            value: "value".to_string(),
            case_sensitive: false,
        },
        false,
    )]);
    assert!(!promotion_requirements_match(&missing, &values));

    let mut automatic_region = values.clone();
    automatic_region.insert("region".to_string(), serde_json::json!("AUTO"));
    assert!(!promotion_requirements_match(&promotion, &automatic_region));

    for endpoint in [
        "not a url",
        "https://evilaliyuncs.com",
        "http://archive.oss-cn-hangzhou.aliyuncs.com",
    ] {
        let mut invalid = values.clone();
        invalid.insert("endpoint".to_string(), serde_json::json!(endpoint));
        assert!(!promotion_requirements_match(&promotion, &invalid));
    }

    assert!(promotion_url_host_suffix_matches(
        "archive.aliyuncs.com",
        "aliyuncs.com"
    ));
    assert!(promotion_url_host_suffix_matches(
        "aliyuncs.com",
        "aliyuncs.com"
    ));
    assert!(!promotion_url_host_suffix_matches(
        "evilaliyuncs.com",
        "aliyuncs.com"
    ));
    assert!(!promotion_url_host_suffix_matches(
        "aliyuncs.com",
        ".aliyuncs.com"
    ));
    assert!(promotion_url_host_suffix_matches(
        "oss-cn-hangzhou-internal.aliyuncs.com",
        "-internal.aliyuncs.com"
    ));
}

fn requirement(
    source_field: &str,
    matcher: StorageConnectorPromotionValueMatcher,
    negate: bool,
) -> StorageConnectorPromotionRequirement {
    StorageConnectorPromotionRequirement {
        source_field: source_field.to_string(),
        matcher,
        negate,
    }
}

#[test]
fn mapping_rejects_missing_and_changed_values() {
    let mappings = vec![StorageConnectorPromotionFieldMapping {
        source_field: "bucket".to_string(),
        target_field: "container".to_string(),
        preserve_value: true,
    }];
    let source = BTreeMap::from([("bucket".to_string(), serde_json::json!("archive"))]);
    let mapped = map_promotion_config_values(&mappings, &source).unwrap();
    assert_eq!(mapped["container"], "archive");
    ensure_preserved_promotion_values(&mappings, &source, &mapped).unwrap();

    let changed = BTreeMap::from([("container".to_string(), serde_json::json!("other"))]);
    assert!(ensure_preserved_promotion_values(&mappings, &source, &changed).is_err());
    assert!(map_promotion_config_values(&mappings, &BTreeMap::new()).is_err());

    let credential_mappings = vec![StorageConnectorPromotionFieldMapping {
        source_field: "access_key".to_string(),
        target_field: "secret_id".to_string(),
        preserve_value: false,
    }];
    assert!(
        map_promotion_credential_values(&credential_mappings, &serde_json::json!("bad")).is_err()
    );
    assert!(map_promotion_credential_values(&credential_mappings, &serde_json::json!({})).is_err());
}

#[test]
fn policy_guard_detects_connector_config_and_revision_changes() {
    let expected = crate::storage::connectors::test_support::local_policy("data/uploads");
    ensure_promotion_policy_unchanged(&expected, &expected).unwrap();

    let mut changed_connector = expected.clone();
    changed_connector.connector_id = "com.example.changed".to_string();
    assert!(ensure_promotion_policy_unchanged(&expected, &changed_connector).is_err());

    let mut changed_config = expected.clone();
    changed_config.storage_config =
        aster_drive_model::types::StoredStoragePolicyConfig("{\"changed\":true}".to_string());
    assert!(ensure_promotion_policy_unchanged(&expected, &changed_config).is_err());

    let mut changed_revision = expected.clone();
    changed_revision.updated_at += chrono::Duration::seconds(1);
    assert!(ensure_promotion_policy_unchanged(&expected, &changed_revision).is_err());
    require_credential_promotion(true).unwrap();
    assert!(require_credential_promotion(false).is_err());
    assert_eq!(database_schema_version(1).unwrap(), 1);
    assert!(database_schema_version(u32::MAX).is_err());
    assert_eq!(
        promotion_credential_path(StorageConnectorCredentialMode::StaticSecret).unwrap(),
        PromotionCredentialPath::Static
    );
    assert_eq!(
        promotion_credential_path(StorageConnectorCredentialMode::None).unwrap(),
        PromotionCredentialPath::None
    );
    assert!(promotion_credential_path(StorageConnectorCredentialMode::OauthDelegated).is_err());
    assert!(promotion_credential_path(StorageConnectorCredentialMode::RemoteNode).is_err());
}

#[test]
fn policy_config_decoder_rejects_invalid_json_and_connector_mismatch() {
    let mut invalid_json = crate::storage::connectors::test_support::local_policy("data/uploads");
    invalid_json.storage_config =
        aster_drive_model::types::StoredStoragePolicyConfig("not-json".to_string());
    assert!(decode_policy_storage_config(&invalid_json).is_err());

    let mut mismatch = crate::storage::connectors::test_support::local_policy("data/uploads");
    mismatch.connector_id = "com.example.mismatch".to_string();
    let error = decode_policy_storage_config(&mismatch).expect_err("connector mismatch must fail");
    assert!(error.message().contains("does not match storage_config"));

    let error = decode_source_config_values(7, &serde_json::json!("not-an-object"))
        .expect_err("non-object connector values must fail");
    assert!(
        error
            .message()
            .contains("connector config must be an object")
    );
}
