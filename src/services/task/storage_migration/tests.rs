use super::*;
use crate::services::task::execution::TestTaskExecution;
use crate::services::task::is_task_worker_shutdown_requested;
use aster_drive_storage::{StorageCapacityInfo, StorageCapacityStatus};
use aster_forge_tasks::TaskStop;

fn capacity(status: StorageCapacityStatus, available_bytes: Option<i64>) -> StorageCapacityInfo {
    StorageCapacityInfo {
        status,
        total_bytes: available_bytes,
        available_bytes,
        used_bytes: None,
        source: "test".to_string(),
        observed_at: crate::test_support::test_now(),
    }
}

#[test]
fn migration_capacity_check_covers_supported_boundaries() {
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(100)), 100),
        StoragePolicyMigrationCapacityCheck::Sufficient
    );
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(101)), 100),
        StoragePolicyMigrationCapacityCheck::Sufficient
    );
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(99)), 100),
        StoragePolicyMigrationCapacityCheck::Insufficient
    );
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Supported, None), 100),
        StoragePolicyMigrationCapacityCheck::Unavailable
    );
}

#[test]
fn migration_capacity_check_preserves_unsupported_and_unavailable() {
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Unsupported, None), 100),
        StoragePolicyMigrationCapacityCheck::Unsupported
    );
    assert_eq!(
        migration_capacity_check(&capacity(StorageCapacityStatus::Unavailable, None), 100),
        StoragePolicyMigrationCapacityCheck::Unavailable
    );
}

#[test]
fn storage_policy_migration_can_start_only_blocks_confirmed_insufficient_capacity() {
    assert!(storage_policy_migration_can_start(
        &StoragePolicyMigrationCapacityCheck::Sufficient
    ));
    assert!(storage_policy_migration_can_start(
        &StoragePolicyMigrationCapacityCheck::Unsupported
    ));
    assert!(storage_policy_migration_can_start(
        &StoragePolicyMigrationCapacityCheck::Unavailable
    ));
    assert!(!storage_policy_migration_can_start(
        &StoragePolicyMigrationCapacityCheck::Insufficient
    ));
}

fn native_multipart_capabilities() -> MultipartStorageCapabilities {
    MultipartStorageCapabilities {
        min_part_size: 5 * 1024 * 1024,
        max_part_size: Some(5 * 1024 * 1024 * 1024),
        max_parts: 10_000,
        max_object_size: None,
        upload_mode: MultipartUploadMode::NativeStreaming,
    }
}

#[test]
fn multipart_part_plan_keeps_heap_budget_separate_from_provider_part_size() {
    let plan = migration_multipart_part_plan(
        10_i64 * 1024 * 1024 * 1024 * 1024,
        64 * 1024 * 1024,
        native_multipart_capabilities(),
    )
    .expect("large blob plan should succeed");
    assert!(plan.part_size > MIGRATION_MULTIPART_HEAP_BUDGET);
    assert_eq!(plan.part_count, 10_000);
    assert!(plan.can_start);
}

#[test]
fn multipart_part_plan_rejects_buffered_reader_above_heap_budget() {
    let mut capabilities = native_multipart_capabilities();
    capabilities.upload_mode = MultipartUploadMode::Buffered {
        max_size: MIGRATION_MULTIPART_HEAP_BUDGET as u64,
    };
    let plan = migration_multipart_part_plan(
        10_i64 * 1024 * 1024 * 1024 * 1024,
        64 * 1024 * 1024,
        capabilities,
    )
    .expect("buffered plan should be computed");
    assert!(!plan.can_start);
}

#[test]
fn multipart_part_plan_preserves_provider_minimum_above_preferred_size() {
    let mut capabilities = native_multipart_capabilities();
    capabilities.min_part_size = 128 * 1024 * 1024;
    let plan = migration_multipart_part_plan(128 * 1024 * 1024, 5 * 1024 * 1024, capabilities)
        .expect("large provider minimum should be preserved");
    assert_eq!(plan.part_size, 128 * 1024 * 1024);
    assert!(plan.can_start);
}

#[test]
fn multipart_part_plan_caps_buffered_driver_at_migration_heap_budget() {
    let mut capabilities = native_multipart_capabilities();
    capabilities.upload_mode = MultipartUploadMode::Buffered {
        max_size: (MIGRATION_MULTIPART_HEAP_BUDGET * 2) as u64,
    };
    let plan = migration_multipart_part_plan(
        MIGRATION_MULTIPART_HEAP_BUDGET * 10_000 + 1,
        MIGRATION_MULTIPART_HEAP_BUDGET + 1,
        capabilities,
    )
    .expect("buffered plan should be computed");
    assert!(!plan.can_start);
}

#[test]
fn multipart_dry_run_classifies_buffered_driver_limit_separately_from_heap_budget() {
    let mut capabilities = native_multipart_capabilities();
    capabilities.upload_mode = MultipartUploadMode::Buffered {
        max_size: (MIGRATION_MULTIPART_HEAP_BUDGET / 2) as u64,
    };
    let plan = multipart_plan_for_dry_run(
        MIGRATION_MULTIPART_HEAP_BUDGET / 2 + 2,
        MIGRATION_MULTIPART_HEAP_BUDGET / 2 + 1,
        capabilities,
    )
    .expect("dry-run plan should be computed")
    .expect("non-empty blob should produce a plan");
    assert_eq!(
        plan.reason,
        Some(StoragePolicyMigrationMultipartBlockReason::ProviderLimits)
    );
}

#[test]
fn multipart_part_plan_handles_provider_part_limit_and_overflow() {
    let mut capabilities = native_multipart_capabilities();
    capabilities.max_parts = 50_000;
    let plan = migration_multipart_part_plan(1_i64 << 40, 5 * 1024 * 1024, capabilities)
        .expect("provider limit plan should succeed");
    assert_eq!(plan.part_count, 50_000);

    let error = migration_multipart_part_plan(i64::MAX, i64::MAX, capabilities)
        .expect_err("part size arithmetic should reject overflow");
    assert!(error.to_string().contains("overflow"));
}

/// The flaky `..._multipart_verification_failure_...` integration test:
/// object keys are random UUIDs, and a key containing `429`, `500`, `504`
/// or `404` made the message-inferred storage error kind retryable, so the
/// migration task was retried instead of failed. The kind of a
/// verification mismatch must not depend on digits in the key.
#[tokio::test]
async fn verification_mismatch_never_auto_retries_whatever_the_object_key() {
    let root =
        std::env::temp_dir().join(format!("aster-migration-verify-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let driver = crate::storage::drivers::local::LocalDriver::new(root.to_str().unwrap()).unwrap();
    let context = TestTaskExecution::new(42);
    let expected = b"expected content";
    let expected_hash = sha256_hex(expected);
    for key in [
        "files/0000-4297-0000",
        "files/0000-0500-0000",
        "files/0000-0504-0000",
        "files/0000-0404-0000",
    ] {
        // Same size, different bytes: the hash check fails.
        driver.put(key, b"corrupt content!").await.unwrap();
        let error = verify_target_object(
            &context,
            &driver,
            key,
            &expected_hash,
            i64::try_from(expected.len()).unwrap(),
        )
        .await
        .expect_err("a corrupt target must fail verification");
        assert_eq!(
            <super::super::retry::DefaultRetryPolicy as super::super::retry::TaskRetryPolicy>::retry_class(
                &error,
            ),
            aster_forge_tasks::TaskRetryClass::Manual,
            "{key}: {error}"
        );
        // Different size: the size check fails first.
        driver.put(key, b"short").await.unwrap();
        let error = verify_target_object(&context, &driver, key, &expected_hash, 500)
            .await
            .expect_err("a truncated target must fail verification");
        assert_eq!(
            <super::super::retry::DefaultRetryPolicy as super::super::retry::TaskRetryPolicy>::retry_class(
                &error,
            ),
            aster_forge_tasks::TaskRetryClass::Manual,
            "{key}: {error}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn hashing_reader_stops_when_shutdown_is_requested() {
    let context = TestTaskExecution::stopping(42, TaskStop::Shutdown);

    let mut reader = HashingReader::new(Box::new(tokio::io::repeat(1).take(1)), context.clone());
    let mut buffer = [0_u8; 1];

    let error = reader
        .read(&mut buffer)
        .await
        .expect_err("cancelled context should stop migration stream reads");
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);

    let shutdown_error = context
        .ensure_active()
        .map_err(AsterError::from)
        .expect_err("cancelled context should remain visible as a task shutdown");
    assert!(is_task_worker_shutdown_requested(&shutdown_error));
}
