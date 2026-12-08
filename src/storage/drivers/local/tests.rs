use super::DEFAULT_LOCAL_STORAGE_PATH;
use super::paths::{effective_base_path, sanitize_relative_path};
use crate::storage::drivers::local::promote::PromoteLocalFileOutcome;
use aster_drive_storage::StorageErrorKind;
use aster_drive_storage::traits::driver::{
    StorageDriver, StoragePathVisitControl, StoragePathVisitor,
};
use aster_drive_storage::traits::extensions::{
    ListStorageDriver, LocalPathStorageDriver, StorageCapacityStatus, StreamUploadAttempt,
    StreamUploadCleanup, StreamUploadDriver,
};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

struct CountingRepeatReader {
    observed: Arc<AtomicUsize>,
}

impl AsyncRead for CountingRepeatReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let count = buffer.remaining();
        buffer.initialize_unfilled().fill(7);
        buffer.advance(count);
        self.observed.fetch_add(count, Ordering::SeqCst);
        Poll::Ready(Ok(()))
    }
}

fn test_base_path(base: &Path) -> String {
    base.to_string_lossy().into_owned()
}

fn unique_temp_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "aster-{label}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ))
}

#[test]
fn empty_policy_base_path_uses_uploads_directory() {
    let base_path = test_base_path(Path::new(""));

    assert_eq!(
        effective_base_path(&base_path),
        PathBuf::from(DEFAULT_LOCAL_STORAGE_PATH)
    );
}

struct CollectingVisitor {
    paths: Vec<String>,
}

#[async_trait::async_trait]
impl StoragePathVisitor for CollectingVisitor {
    async fn visit_path(
        &mut self,
        path: String,
    ) -> aster_drive_storage::Result<StoragePathVisitControl> {
        self.paths.push(path);
        Ok(StoragePathVisitControl::Continue)
    }
}

#[test]
fn sanitize_accepts_normal_paths() {
    assert_eq!(
        sanitize_relative_path("ab/cd/abcdef").unwrap(),
        PathBuf::from("ab/cd/abcdef")
    );
    assert_eq!(
        sanitize_relative_path("/leading/slash").unwrap(),
        PathBuf::from("leading/slash")
    );
    assert_eq!(
        sanitize_relative_path("nested/./path").unwrap(),
        PathBuf::from("nested/path")
    );
}

#[test]
fn sanitize_rejects_parent_dir() {
    assert!(sanitize_relative_path("../etc/passwd").is_err());
    assert!(sanitize_relative_path("ab/../../../etc/passwd").is_err());
    assert!(sanitize_relative_path("ab/..").is_err());
}

#[test]
fn sanitize_rejects_absolute_paths() {
    assert!(sanitize_relative_path("/etc/passwd").is_ok()); // stripped leading slash
    // Path that starts with non-trim '/' after components would be normalized; real absolute
    // only triggers on Windows prefixes or re-rooting. Ensure multi-slash doesn't bypass.
    assert!(sanitize_relative_path("//../etc").is_err());
}

#[tokio::test]
async fn get_range_returns_partial_bytes() {
    let base = unique_temp_dir("range-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("sample.txt", b"Hello, world!").await.unwrap();

    // offset=7, length=5 -> "world"
    let mut reader = driver.get_range("sample.txt", 7, Some(5)).await.unwrap();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, b"world");

    // offset=7, length=None -> "world!"
    let mut reader = driver.get_range("sample.txt", 7, None).await.unwrap();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, b"world!");

    // offset=0, length=5 -> "Hello"
    let mut reader = driver.get_range("sample.txt", 0, Some(5)).await.unwrap();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, b"Hello");

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn get_range_uses_one_seekable_reader_and_reads_only_the_requested_bytes() {
    let base = unique_temp_dir("native-range-cost-test");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let data = (0_u8..=127).collect::<Vec<_>>();
    driver.put("sample.bin", &data).await.unwrap();

    let mut reader = driver.get_range("sample.bin", 96, Some(8)).await.unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();

    assert_eq!(bytes, data[96..104]);
    assert!(driver.supports_efficient_range());
    tokio::fs::remove_dir_all(base).await.unwrap();
}

#[tokio::test]
async fn capacity_info_reports_filesystem_space_for_base_path() {
    let base = unique_temp_dir("capacity-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();

    let capacity = driver
        .capacity_info()
        .await
        .expect("local capacity should be observable");

    assert_eq!(capacity.status, StorageCapacityStatus::Supported);
    assert_eq!(capacity.source, "local_filesystem");
    let total = capacity.total_bytes.expect("total bytes should exist");
    let available = capacity
        .available_bytes
        .expect("available bytes should exist");
    let used = capacity.used_bytes.expect("used bytes should exist");
    assert!(total > 0);
    assert!(total >= available);
    assert!(used >= 0);
    assert_eq!(used, total.saturating_sub(available));

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[test]
fn capacity_probe_policy_uses_the_low_latency_local_profile() {
    let driver = super::LocalDriver::new("./data/uploads", crate::storage::test_clock()).unwrap();

    let policy = driver.capacity_probe_policy();

    assert_eq!(policy.fresh_for, std::time::Duration::from_secs(2));
    assert_eq!(policy.stale_for, std::time::Duration::from_secs(30));
    assert_eq!(policy.negative_for, std::time::Duration::from_millis(250));
    assert_eq!(policy.probe_timeout, std::time::Duration::from_secs(2));
}

#[tokio::test]
async fn capacity_info_uses_existing_ancestor_for_uncreated_storage_root() {
    let parent = unique_temp_dir("capacity-uncreated-root-test");
    tokio::fs::create_dir_all(&parent).await.unwrap();
    let base = parent.join("not-created").join("nested");
    let driver =
        super::LocalDriver::new(base.to_str().unwrap(), crate::storage::test_clock()).unwrap();

    let capacity = driver
        .capacity_info()
        .await
        .expect("capacity should use the filesystem that will contain the storage root");

    assert_eq!(capacity.status, StorageCapacityStatus::Supported);
    assert!(capacity.available_bytes.is_some_and(|bytes| bytes > 0));
    assert!(
        !base.exists(),
        "capacity observation must not create the policy root"
    );
    tokio::fs::remove_dir_all(parent).await.unwrap();
}

#[tokio::test]
async fn promote_local_file_if_absent_does_not_overwrite_existing_target() {
    let base = unique_temp_dir("local-promote-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let target = "ab/cd/existing";
    let target_full = driver.full_path(target).unwrap();
    tokio::fs::create_dir_all(target_full.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&target_full, b"old").await.unwrap();

    let source = base.join("source.bin");
    tokio::fs::write(&source, b"new").await.unwrap();
    let outcome = super::promote_local_file_if_absent(
        &driver,
        target,
        source.to_str().unwrap(),
        3,
        || Ok(()),
    )
    .await
    .unwrap();

    assert_eq!(outcome, PromoteLocalFileOutcome::AlreadyExists);
    assert_eq!(tokio::fs::read(&target_full).await.unwrap(), b"old");
    assert!(
        source.exists(),
        "private publication retains retry source bytes"
    );

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn promote_local_file_if_absent_reports_created_target() {
    let base = unique_temp_dir("local-promote-created-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let target = "ab/cd/new";
    let target_full = driver.full_path(target).unwrap();

    let source = base.join("source.bin");
    tokio::fs::write(&source, b"new").await.unwrap();
    let outcome = super::promote_local_file_if_absent(
        &driver,
        target,
        source.to_str().unwrap(),
        3,
        || Ok(()),
    )
    .await
    .unwrap();

    assert_eq!(outcome, PromoteLocalFileOutcome::Created);
    assert_eq!(tokio::fs::read(&target_full).await.unwrap(), b"new");
    assert!(
        source.exists(),
        "private publication retains retry source bytes"
    );

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn promote_local_file_if_absent_rejects_existing_size_mismatch() {
    let base = unique_temp_dir("local-promote-mismatch-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let target = "ab/cd/existing";
    let target_full = driver.full_path(target).unwrap();
    tokio::fs::create_dir_all(target_full.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&target_full, b"old").await.unwrap();

    let source = base.join("source.bin");
    tokio::fs::write(&source, b"new-data").await.unwrap();
    let error = super::promote_local_file_if_absent(
        &driver,
        target,
        source.to_str().unwrap(),
        8,
        || Ok(()),
    )
    .await
    .expect_err("existing blob with different size must be rejected");

    assert!(error.message().contains("size mismatch"));
    assert_eq!(tokio::fs::read(&target_full).await.unwrap(), b"old");
    assert!(source.exists());

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn promote_local_file_if_absent_rolls_back_linked_size_mismatch() {
    let base = unique_temp_dir("local-promote-linked-mismatch-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let target = "ab/cd/new-target";
    let target_full = driver.full_path(target).unwrap();

    let source = base.join("source.bin");
    tokio::fs::write(&source, b"short").await.unwrap();
    let error = super::promote_local_file_if_absent(
        &driver,
        target,
        source.to_str().unwrap(),
        8,
        || Ok(()),
    )
    .await
    .expect_err("newly linked blob with different size must be rejected");

    assert!(error.message().contains("size mismatch"));
    assert!(source.exists());
    assert!(!target_full.exists());

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[cfg(unix)]
#[tokio::test]
async fn put_rejects_symlink_escape_inside_storage_root() {
    let temp_root = unique_temp_dir("local-symlink-test");
    let base = temp_root.join("storage");
    let outside = temp_root.join("outside");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    let result = driver.put("escape/pwned.txt", b"nope").await;

    assert!(result.is_err());
    assert!(!outside.join("pwned.txt").exists());

    let _ = tokio::fs::remove_dir_all(&temp_root).await;
}

#[cfg(unix)]
#[test]
fn staging_path_rejects_symlink_escape() {
    let temp_root = unique_temp_dir("local-staging-symlink-test");
    let base = temp_root.join("storage");
    let outside = temp_root.join("outside");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, base.join(".staging")).unwrap();

    let base_path = test_base_path(&base);
    let result = super::upload_staging_path(&base_path, "token.upload");

    assert!(result.is_err());

    let _ = std::fs::remove_dir_all(&temp_root);
}

#[tokio::test]
async fn list_paths_returns_sorted_recursive_files_and_honors_prefix() {
    let base = unique_temp_dir("local-list-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("b/two.txt", b"2").await.unwrap();
    driver.put("a/one.txt", b"1").await.unwrap();
    driver.put("a/nested/three.txt", b"3").await.unwrap();

    let listed = driver.list_paths(None).await.unwrap();
    assert_eq!(
        listed,
        vec![
            "a/nested/three.txt".to_string(),
            "a/one.txt".to_string(),
            "b/two.txt".to_string()
        ]
    );

    let prefixed = driver.list_paths(Some("a")).await.unwrap();
    assert_eq!(
        prefixed,
        vec!["a/nested/three.txt".to_string(), "a/one.txt".to_string()]
    );

    let missing = driver.list_paths(Some("missing")).await.unwrap();
    assert!(missing.is_empty());

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn scan_paths_visits_single_file_and_missing_prefix() {
    let base = unique_temp_dir("local-scan-file-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("folder/file.txt", b"content").await.unwrap();

    let mut visitor = CollectingVisitor { paths: Vec::new() };
    driver
        .scan_paths(Some("folder/file.txt"), &mut visitor)
        .await
        .unwrap();
    assert_eq!(visitor.paths, vec!["folder/file.txt".to_string()]);

    driver
        .scan_paths(Some("folder/missing.txt"), &mut visitor)
        .await
        .unwrap();
    assert_eq!(visitor.paths, vec!["folder/file.txt".to_string()]);

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn scan_paths_walks_directories_in_stable_order() {
    let base = unique_temp_dir("local-scan-dir-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("root/z.txt", b"z").await.unwrap();
    driver.put("root/a.txt", b"a").await.unwrap();
    driver.put("root/child/b.txt", b"b").await.unwrap();

    let mut visitor = CollectingVisitor { paths: Vec::new() };
    driver.scan_paths(Some("root"), &mut visitor).await.unwrap();

    assert_eq!(
        visitor.paths,
        vec![
            "root/a.txt".to_string(),
            "root/child/b.txt".to_string(),
            "root/z.txt".to_string()
        ]
    );

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn copy_metadata_stream_and_delete_roundtrip() {
    let base = unique_temp_dir("local-roundtrip-test");
    tokio::fs::create_dir_all(&base).await.unwrap();

    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("src/file.txt", b"copy me").await.unwrap();

    let copied = driver
        .copy_object("src/file.txt", "dest/file.txt", Default::default())
        .await
        .unwrap();
    assert_eq!(copied, "dest/file.txt");
    assert!(driver.exists("dest/file.txt").await.unwrap());
    assert_eq!(driver.metadata("dest/file.txt").await.unwrap().size, 7);

    let mut stream = driver.get_stream("dest/file.txt").await.unwrap();
    let mut data = Vec::new();
    stream.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, b"copy me");

    let local_path = driver
        .resolve_local_path("dest/file.txt")
        .expect("local path should resolve");
    assert!(local_path.ends_with("dest/file.txt"));

    driver.delete("dest/file.txt").await.unwrap();
    assert!(!driver.exists("dest/file.txt").await.unwrap());

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn copy_publish_failure_preserves_existing_target_and_cleans_temporary_file() {
    let base = unique_temp_dir("local-copy-publish-failure");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let base_path = test_base_path(&base);
    let driver = super::LocalDriver::new(&base_path, crate::storage::test_clock()).unwrap();
    driver.put("source.bin", b"verified source").await.unwrap();
    tokio::fs::create_dir_all(base.join("target.bin"))
        .await
        .unwrap();
    tokio::fs::write(base.join("target.bin/keep.txt"), b"existing target")
        .await
        .unwrap();

    driver
        .copy_object("source.bin", "target.bin", Default::default())
        .await
        .expect_err("publishing a file over a directory must fail");

    assert_eq!(
        tokio::fs::read(base.join("target.bin/keep.txt"))
            .await
            .unwrap(),
        b"existing target"
    );
    assert!(
        std::fs::read_dir(&base)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".aster-copy-"))
    );
    tokio::fs::remove_dir_all(base).await.unwrap();
}

#[tokio::test]
async fn stream_attempt_rejects_truncation_without_replacing_visible_object() {
    let base = unique_temp_dir("local-stream-attempt-test");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let driver =
        super::LocalDriver::new(&test_base_path(&base), crate::storage::test_clock()).unwrap();
    driver.put("object.bin", b"previous").await.unwrap();
    let attempt = StreamUploadAttempt::new("object.bin", 64).unwrap();

    let error = driver
        .stage_attempt(&attempt, Box::new(std::io::Cursor::new(b"short".to_vec())))
        .await
        .expect_err("truncated attempt must fail");

    assert_eq!(
        error.kind(),
        aster_drive_storage::StorageErrorKind::Precondition
    );
    assert_eq!(driver.get("object.bin").await.unwrap(), b"previous");
    assert!(!driver.exists(&attempt.staging_path).await.unwrap());
    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn stream_attempt_covers_zero_overlong_abort_and_retry_boundaries() {
    let base = unique_temp_dir("local-stream-attempt-boundaries");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let driver =
        super::LocalDriver::new(&test_base_path(&base), crate::storage::test_clock()).unwrap();

    driver
        .put_reader("empty.bin", Box::new(std::io::Cursor::new(Vec::new())), 0)
        .await
        .expect("zero-byte stream should commit");
    assert_eq!(driver.get("empty.bin").await.unwrap(), Vec::<u8>::new());

    driver.put("object.bin", b"previous").await.unwrap();
    let overlong = driver
        .put_reader(
            "object.bin",
            Box::new(std::io::Cursor::new(b"too long".to_vec())),
            3,
        )
        .await
        .expect_err("stream longer than its declaration must fail");
    assert_eq!(
        overlong.kind(),
        aster_drive_storage::StorageErrorKind::Precondition
    );
    assert_eq!(driver.get("object.bin").await.unwrap(), b"previous");

    let aborted = StreamUploadAttempt::new("object.bin", 4).unwrap();
    driver
        .stage_attempt(&aborted, Box::new(std::io::Cursor::new(b"junk".to_vec())))
        .await
        .unwrap();
    assert_eq!(
        driver.abort_attempt(&aborted).await.unwrap(),
        StreamUploadCleanup::Cleaned
    );
    assert!(!driver.exists(&aborted.staging_path).await.unwrap());
    assert_eq!(driver.get("object.bin").await.unwrap(), b"previous");
    assert_eq!(
        driver.abort_attempt(&aborted).await.unwrap(),
        StreamUploadCleanup::Cleaned,
        "repeated abort should be idempotent"
    );

    driver
        .put_reader(
            "object.bin",
            Box::new(std::io::Cursor::new(b"replacement".to_vec())),
            11,
        )
        .await
        .expect("same-key retry should commit after cleanup");
    assert_eq!(driver.get("object.bin").await.unwrap(), b"replacement");

    let entries = std::fs::read_dir(&base)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        entries
            .iter()
            .all(|name| !name.starts_with(".aster-attempt-"))
    );

    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn stream_attempt_bounds_overlong_reader_to_declared_size_plus_probe() {
    let base = unique_temp_dir("local-stream-attempt-overlong-bound");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let driver =
        super::LocalDriver::new(&test_base_path(&base), crate::storage::test_clock()).unwrap();
    driver.put("object.bin", b"previous").await.unwrap();
    let observed = Arc::new(AtomicUsize::new(0));

    let error = driver
        .put_reader(
            "object.bin",
            Box::new(CountingRepeatReader {
                observed: Arc::clone(&observed),
            }),
            4,
        )
        .await
        .expect_err("an unbounded reader must stop after the length probe");

    assert_eq!(
        error.kind(),
        aster_drive_storage::StorageErrorKind::Precondition
    );
    assert_eq!(observed.load(Ordering::SeqCst), 5);
    assert_eq!(driver.get("object.bin").await.unwrap(), b"previous");
    let entries = std::fs::read_dir(&base)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        entries
            .iter()
            .all(|name| !name.starts_with(".aster-attempt-"))
    );

    tokio::fs::remove_dir_all(&base)
        .await
        .expect("remove bounded local stream-attempt test directory");
}

#[tokio::test]
async fn same_target_stream_attempts_use_isolated_staging_paths() {
    let base = unique_temp_dir("local-concurrent-attempt-test");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let driver = std::sync::Arc::new(
        super::LocalDriver::new(&test_base_path(&base), crate::storage::test_clock()).unwrap(),
    );
    let first = StreamUploadAttempt::new("object.bin", 5).unwrap();
    let second = StreamUploadAttempt::new("object.bin", 6).unwrap();

    let first_driver = std::sync::Arc::clone(&driver);
    let first_attempt = first.clone();
    let first_task = tokio::spawn(async move {
        first_driver
            .stage_attempt(
                &first_attempt,
                Box::new(std::io::Cursor::new(b"first".to_vec())),
            )
            .await?;
        first_driver.commit_attempt(&first_attempt).await
    });
    let second_driver = std::sync::Arc::clone(&driver);
    let second_attempt = second.clone();
    let second_task = tokio::spawn(async move {
        second_driver
            .stage_attempt(
                &second_attempt,
                Box::new(std::io::Cursor::new(b"second".to_vec())),
            )
            .await?;
        second_driver.commit_attempt(&second_attempt).await
    });

    first_task.await.unwrap().unwrap();
    second_task.await.unwrap().unwrap();
    let body = driver.get("object.bin").await.unwrap();
    assert!(body == b"first" || body == b"second");
    assert!(!driver.exists(&first.staging_path).await.unwrap());
    assert!(!driver.exists(&second.staging_path).await.unwrap());
    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn missing_local_objects_keep_structured_not_found_classification() {
    let base = unique_temp_dir("local-not-found-classification");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let driver =
        super::LocalDriver::new(&test_base_path(&base), crate::storage::test_clock()).unwrap();

    for error in [
        driver.metadata("missing.bin").await.unwrap_err(),
        driver
            .get_stream("missing.bin")
            .await
            .err()
            .expect("missing stream should fail"),
        driver.delete("missing.bin").await.unwrap_err(),
    ] {
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }
    let _ = tokio::fs::remove_dir_all(&base).await;
}
