//! CLI audit reconcile integration contracts.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::*;

fn recovery_file(directory: &aster_forge_utils::raii::TempDirGuard) -> std::path::PathBuf {
    let path = directory.path().join("recovery.json");
    let payload = serde_json::json!({
        "version": 2,
        "requires_database_reconciliation": true,
        "queued": 1,
        "direct_pending": 0,
        "batch_failure_records": 0,
        "batch_failure_class": null,
        "direct_failure_class": null,
        "records": [{
            "idempotency_key": "cli-audit-reconcile-key",
            "user_id": 7,
            "action": "file_download",
            "entity_type": "file",
            "entity_id": 42,
            "entity_name": "report.txt",
            "details": null,
            "ip_address": null,
            "user_agent": null,
            "created_at": "2026-08-20T12:00:00.000000Z"
        }]
    });
    std::fs::write(&path, payload.to_string()).unwrap();
    path
}

#[tokio::test]
async fn test_root_binary_audit_reconcile_reports_and_applies_recovery_files() {
    let database_url = setup_database_url().await;
    let directory = aster_forge_utils::raii::TempDirGuard::new(
        std::env::temp_dir().join(format!("aster-audit-reconcile-{}", uuid::Uuid::new_v4())),
        "CLI audit reconcile fixture",
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let file = recovery_file(&directory);
    let file = file.to_str().unwrap();

    let output = run_aster_drive(&[
        "audit",
        "reconcile",
        file,
        "--database-url",
        &database_url,
        "--output-format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "audit reconcile stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("report should be json");
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["total"], 1);
    assert_eq!(report["data"]["existing"], 0);
    assert_eq!(report["data"]["missing"], 1);
    assert_eq!(report["data"]["applied"], false);
    assert_eq!(report["data"]["entries"][0]["status"], "missing");

    let output = run_aster_drive(&[
        "audit",
        "reconcile",
        file,
        "--apply",
        "--database-url",
        &database_url,
        "--output-format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "audit reconcile apply stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("report should be json");
    assert_eq!(report["data"]["missing"], 1);
    assert_eq!(report["data"]["imported"], 1);
    assert_eq!(report["data"]["entries"][0]["status"], "imported");

    let output = run_aster_drive(&[
        "audit",
        "reconcile",
        file,
        "--database-url",
        &database_url,
        "--output-format",
        "json",
    ]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).expect("report should be json");
    assert_eq!(report["data"]["existing"], 1);
    assert_eq!(report["data"]["missing"], 0);
    assert_eq!(report["data"]["entries"][0]["status"], "existing");
}

#[test]
fn test_root_binary_audit_reconcile_help_is_available() {
    let output = run_aster_drive(&["audit", "reconcile", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("help stdout should be utf-8");
    assert!(stdout.contains("Compare an audit recovery file with the audit log"));
    assert!(stdout.contains("--apply"));
    assert!(stdout.contains("--database-url"));
    assert!(stdout.contains("--output-format"));
}
