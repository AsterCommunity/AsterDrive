use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
const KEY: &str = "qiniu-online-upgrade-master-key-32bytes";

fn keys(key: &str) -> crate::services::legacy_envelopes::EnvelopeKeys {
    crate::services::legacy_envelopes::EnvelopeKeys::new(
        &crate::config::AuthConfig {
            storage_credential_secret_key: key.to_owned(),
            ..crate::config::AuthConfig::default()
        },
        crate::config::auth_secrets::MasterKeySetting::StorageCredential,
        crate::services::storage_policy::credential::crypto::STORAGE_CREDENTIAL_CONTEXT,
    )
    .expect("qiniu upgrade test keys are valid")
}

struct Resolver {
    calls: AtomicUsize,
    fail: Option<usize>,
}

#[async_trait::async_trait]
impl NativeUpgradeResolver for Resolver {
    async fn resolve(
        &self,
        old: &LegacyConfig,
        credentials: QiniuStaticCredentials,
    ) -> aster_drive_storage::Result<NativeLocation> {
        assert_eq!(credentials.access_key, "AK");
        assert_eq!(credentials.secret_key, "secret-SK");
        assert_eq!(old.base_path, "existing/prefix");
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail == Some(call) {
            return Err(aster_drive_storage::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Transient,
                "injected provider outage",
            ));
        }
        Ok(NativeLocation {
            bucket: format!("native-{}", old.bucket),
            download_origin: "https://provider-source.example.test".into(),
        })
    }
}

fn resolver(fail: Option<usize>) -> Resolver {
    Resolver {
        calls: AtomicUsize::new(0),
        fail,
    }
}

fn old(bucket: &str) -> Value {
    json!({"format_version":1,"connector_id":CONNECTOR,"schema_version":1,"values":{"endpoint":"https://s3.cn-east-1.qiniucs.com","bucket":bucket,"s3_region":"cn-east-1","base_path":"existing/prefix","object_storage_upload_strategy":"presigned","object_storage_download_strategy":"relay_stream"}})
}

async fn db() -> DatabaseConnection {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    for sql in [
        "CREATE TABLE storage_policies(id INTEGER PRIMARY KEY,connector_id TEXT,storage_config TEXT)",
        "CREATE TABLE remote_storage_targets(id INTEGER PRIMARY KEY,connector_id TEXT,connector_config TEXT)",
        "CREATE TABLE storage_policy_connector_credentials(policy_id INTEGER PRIMARY KEY,connector_id TEXT,schema_version INTEGER,ciphertext TEXT)",
        "CREATE TABLE remote_storage_target_credentials(target_id INTEGER PRIMARY KEY,connector_id TEXT,schema_version INTEGER,ciphertext TEXT)",
        "CREATE TABLE background_tasks(id INTEGER PRIMARY KEY,kind TEXT,status TEXT,payload_json TEXT)",
        "CREATE TABLE upload_sessions(id TEXT PRIMARY KEY,policy_id INTEGER,status TEXT)",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    db
}

fn encrypted(id: i64) -> String {
    crate::services::storage_policy::credential::crypto::encrypt_connector_credential(
        KEY,
        id,
        CONNECTOR,
        1,
        &json!({"qiniu_access_key":"AK","qiniu_secret_key":"secret-SK"}).to_string(),
    )
    .unwrap()
}

async fn insert(db: &DatabaseConnection, table: &str, id: i64, bucket: &str) -> String {
    let (column, credentials, id_column, value) = if table == "storage_policies" {
        (
            "storage_config",
            "storage_policy_connector_credentials",
            "policy_id",
            json!({"format_version":1,"connector":old(bucket),"behavior":{"format_version":1,"schema_version":1,"values":{"content_dedup":false}}}),
        )
    } else {
        (
            "connector_config",
            "remote_storage_target_credentials",
            "target_id",
            old(bucket),
        )
    };
    let raw = value.to_string();
    db.execute(
        &Query::insert()
            .into_table(Alias::new(table))
            .columns([
                Alias::new("id"),
                Alias::new("connector_id"),
                Alias::new(column),
            ])
            .values_panic([id.into(), CONNECTOR.into(), raw.clone().into()])
            .to_owned(),
    )
    .await
    .unwrap();
    db.execute(
        &Query::insert()
            .into_table(Alias::new(credentials))
            .columns([
                Alias::new(id_column),
                Alias::new("connector_id"),
                Alias::new("schema_version"),
                Alias::new("ciphertext"),
            ])
            .values_panic([id.into(), CONNECTOR.into(), 1.into(), encrypted(id).into()])
            .to_owned(),
    )
    .await
    .unwrap();
    raw
}

#[tokio::test]
async fn converts_policy_target_and_cleanup_atomically_with_existing_credentials() {
    let db = db().await;
    insert(&db, "storage_policies", 1, "s3-alias").await;
    insert(&db, "remote_storage_targets", 2, "remote-alias").await;
    let cipher = read_string(
        &db,
        "storage_policy_connector_credentials",
        "ciphertext",
        "policy_id",
        1,
    )
    .await
    .unwrap();
    let snapshot = json!({"policy":{"id":3,"connector_id":CONNECTOR,"storage_config":json!({"connector":old("deleted-alias")}).to_string()},"driver_snapshot":{"connector_id":CONNECTOR,"schema_version":1,"payload":{"ciphertext":encrypted(3)}},"temp_keys":["owned-object"],"multipart_uploads":[]});
    db.execute(
        &Query::insert()
            .into_table(Alias::new("background_tasks"))
            .columns([
                Alias::new("id"),
                Alias::new("kind"),
                Alias::new("status"),
                Alias::new("payload_json"),
            ])
            .values_panic([
                3.into(),
                "storage_policy_temp_cleanup".into(),
                "pending".into(),
                snapshot.to_string().into(),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
    let resolver = resolver(None);
    convert_with(&db, &keys(KEY), &resolver).await.unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 3);
    let policy: Value = serde_json::from_str(
        &read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(policy["connector"]["schema_version"], 2);
    assert_eq!(policy["connector"]["values"]["bucket"], "native-s3-alias");
    assert_eq!(
        policy["connector"]["values"]["download_origin"],
        "https://provider-source.example.test"
    );
    assert_eq!(
        policy["connector"]["values"]["base_path"],
        "existing/prefix"
    );
    assert_eq!(
        policy["connector"]["values"]["provider_resumable_upload_strategy"],
        "frontend_direct"
    );
    assert!(policy["connector"]["values"].get("endpoint").is_none());
    assert_eq!(
        cipher,
        read_string(
            &db,
            "storage_policy_connector_credentials",
            "ciphertext",
            "policy_id",
            1
        )
        .await
        .unwrap()
    );
    let target: Value = serde_json::from_str(
        &read_string(&db, "remote_storage_targets", "connector_config", "id", 2)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(target["values"]["bucket"], "native-remote-alias");
    let task: Value = serde_json::from_str(
        &read_string(&db, "background_tasks", "payload_json", "id", 3)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let config: Value =
        serde_json::from_str(task["policy"]["storage_config"].as_str().unwrap()).unwrap();
    assert_eq!(
        config["connector"]["values"]["bucket"],
        "native-deleted-alias"
    );
    assert_eq!(task["temp_keys"], snapshot["temp_keys"]);
    convert_with(&db, &keys(KEY), &resolver).await.unwrap();
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        3,
        "native rows must not access the network on later restarts"
    );
}

#[tokio::test]
async fn cleanup_without_snapshot_never_uses_colliding_remote_target_credentials() {
    for colliding_target in [true, false] {
        let db = db().await;
        let original_policy = insert(&db, "storage_policies", 1, "prepared-before-error").await;
        let native_target = if colliding_target {
            insert(&db, "remote_storage_targets", 8, "unrelated-target").await;
            let native = json!({"format_version":1,"connector_id":CONNECTOR,"schema_version":2,"values":{"bucket":"native-target","base_path":"existing/prefix","download_origin":"https://source.example.test","download_delivery":"origin","provider_resumable_upload_strategy":"server_relay","object_storage_download_strategy":"relay_stream"}}).to_string();
            db.execute(
                &Query::update()
                    .table(Alias::new("remote_storage_targets"))
                    .value(Alias::new("connector_config"), native.clone())
                    .and_where(Expr::col(Alias::new("id")).eq(8))
                    .to_owned(),
            )
            .await
            .unwrap();
            Some(native)
        } else {
            None
        };
        let original_target_credential = read_string(
            &db,
            "remote_storage_target_credentials",
            "ciphertext",
            "target_id",
            8,
        )
        .await
        .unwrap();
        let payload = json!({"policy":{"id":8,"connector_id":CONNECTOR,"storage_config":json!({"connector":old("deleted-policy-alias")}).to_string()},"temp_keys":["owned-object"],"multipart_uploads":[]}).to_string();
        db.execute(
            &Query::insert()
                .into_table(Alias::new("background_tasks"))
                .columns([
                    Alias::new("id"),
                    Alias::new("kind"),
                    Alias::new("status"),
                    Alias::new("payload_json"),
                ])
                .values_panic([
                    8.into(),
                    "storage_policy_temp_cleanup".into(),
                    "pending".into(),
                    payload.clone().into(),
                ])
                .to_owned(),
        )
        .await
        .unwrap();
        let resolver = resolver(None);
        let error = convert_with(&db, &keys(KEY), &resolver).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing cleanup credential snapshot")
        );
        assert_eq!(
            resolver.calls.load(Ordering::SeqCst),
            1,
            "only the earlier valid policy may contact the provider"
        );
        assert_eq!(
            read_string(&db, "storage_policies", "storage_config", "id", 1)
                .await
                .unwrap(),
            Some(original_policy)
        );
        assert_eq!(
            read_string(&db, "remote_storage_targets", "connector_config", "id", 8)
                .await
                .unwrap(),
            native_target
        );
        assert_eq!(
            read_string(&db, "background_tasks", "payload_json", "id", 8)
                .await
                .unwrap(),
            Some(payload)
        );
        assert_eq!(
            read_string(
                &db,
                "remote_storage_target_credentials",
                "ciphertext",
                "target_id",
                8
            )
            .await
            .unwrap(),
            original_target_credential
        );
    }
}

#[tokio::test]
async fn provider_failure_does_not_discard_any_original_configuration() {
    let db = db().await;
    let original = insert(&db, "storage_policies", 1, "first").await;
    let target = insert(&db, "remote_storage_targets", 2, "second").await;
    let error = convert_with(&db, &keys(KEY), &resolver(Some(2)))
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("secret-SK"));
    assert_eq!(
        Some(original),
        read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap()
    );
    assert_eq!(
        Some(target),
        read_string(&db, "remote_storage_targets", "connector_config", "id", 2)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn only_writable_legacy_upload_states_block_conversion() {
    for status in [
        "failed",
        "completed",
        "uploading",
        "assembling",
        "presigned",
    ] {
        let db = db().await;
        let original = insert(&db, "storage_policies", 1, "alias").await;
        db.execute(
            &Query::insert()
                .into_table(Alias::new("upload_sessions"))
                .columns([
                    Alias::new("id"),
                    Alias::new("policy_id"),
                    Alias::new("status"),
                ])
                .values_panic(["session".into(), 1.into(), status.into()])
                .to_owned(),
        )
        .await
        .unwrap();
        let resolver = resolver(None);
        let result = convert_with(&db, &keys(KEY), &resolver).await;
        match status {
            "failed" | "completed" => {
                result.unwrap();
                assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
            }
            "uploading" | "assembling" | "presigned" => {
                assert!(result.unwrap_err().to_string().contains("finish or cancel"));
                assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
                assert_eq!(
                    read_string(&db, "storage_policies", "storage_config", "id", 1)
                        .await
                        .unwrap(),
                    Some(original)
                );
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn active_upload_and_invalid_encryption_key_stop_before_network_access() {
    let db = db().await;
    let original = insert(&db, "storage_policies", 1, "first").await;
    db.execute_unprepared("INSERT INTO upload_sessions VALUES('active',1,'presigned')")
        .await
        .unwrap();
    let resolver = resolver(None);
    assert!(convert_with(&db, &keys(KEY), &resolver).await.is_err());
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    db.execute_unprepared("DELETE FROM upload_sessions")
        .await
        .unwrap();
    assert!(
        convert_with(
            &db,
            &keys("wrong encryption key but long enough"),
            &resolver
        )
        .await
        .is_err()
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        Some(original),
        read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap()
    );
}

struct ConcurrentChange {
    db: DatabaseConnection,
}

#[async_trait::async_trait]
impl NativeUpgradeResolver for ConcurrentChange {
    async fn resolve(
        &self,
        _old: &LegacyConfig,
        _credentials: QiniuStaticCredentials,
    ) -> aster_drive_storage::Result<NativeLocation> {
        self.db
            .execute_unprepared(
                "UPDATE storage_policies SET storage_config='changed-by-administrator'",
            )
            .await
            .unwrap();
        Ok(NativeLocation {
            bucket: "native".into(),
            download_origin: "https://source.example.test".into(),
        })
    }
}

#[tokio::test]
async fn concurrent_configuration_edits_are_not_overwritten() {
    let db = db().await;
    insert(&db, "storage_policies", 1, "first").await;
    assert!(
        convert_with(&db, &keys(KEY), &ConcurrentChange { db: db.clone() })
            .await
            .is_err()
    );
    assert_eq!(
        read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap()
            .as_deref(),
        Some("changed-by-administrator")
    );
}

#[tokio::test]
async fn native_multipart_cleanup_does_not_trigger_legacy_upgrade_on_restart() {
    let db = db().await;
    let mut native = old("already-native");
    native["schema_version"] = json!(2);
    let payload = json!({"policy":{"id":8,"connector_id":CONNECTOR,"storage_config":json!({"connector":native}).to_string()},"multipart_uploads":[{"temp_key":"owned","multipart_id":"native-session"}],"temp_keys":[]});
    let original = payload.to_string();
    db.execute(
        &Query::insert()
            .into_table(Alias::new("background_tasks"))
            .columns([
                Alias::new("id"),
                Alias::new("kind"),
                Alias::new("status"),
                Alias::new("payload_json"),
            ])
            .values_panic([
                8.into(),
                "storage_policy_temp_cleanup".into(),
                "pending".into(),
                original.clone().into(),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
    let resolver = resolver(None);
    convert_with(&db, &keys(KEY), &resolver).await.unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        read_string(&db, "background_tasks", "payload_json", "id", 8)
            .await
            .unwrap()
            .as_deref(),
        Some(original.as_str())
    );
}

#[tokio::test]
async fn legacy_s3_multipart_cleanup_blocks_conversion_before_network_access() {
    let db = db().await;
    let payload = json!({"policy":{"id":8,"connector_id":CONNECTOR,"storage_config":json!({"connector":old("s3-alias")}).to_string()},"multipart_uploads":[{"temp_key":"owned","multipart_id":"legacy-s3-session"}],"temp_keys":[]});
    let original = payload.to_string();
    db.execute(
        &Query::insert()
            .into_table(Alias::new("background_tasks"))
            .columns([
                Alias::new("id"),
                Alias::new("kind"),
                Alias::new("status"),
                Alias::new("payload_json"),
            ])
            .values_panic([
                8.into(),
                "storage_policy_temp_cleanup".into(),
                "pending".into(),
                original.clone().into(),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
    let resolver = resolver(None);
    let error = convert_with(&db, &keys(KEY), &resolver).await.unwrap_err();
    assert!(error.to_string().contains("legacy S3 multipart cleanup"));
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        read_string(&db, "background_tasks", "payload_json", "id", 8)
            .await
            .unwrap()
            .as_deref(),
        Some(original.as_str())
    );
}

struct CredentialMutation {
    db: DatabaseConnection,
    identity: bool,
}

#[async_trait::async_trait]
impl NativeUpgradeResolver for CredentialMutation {
    async fn resolve(
        &self,
        _: &LegacyConfig,
        _: QiniuStaticCredentials,
    ) -> aster_drive_storage::Result<NativeLocation> {
        let (column, value) = match self.identity {
            true => ("connector_id", "other-provider"),
            false => ("ciphertext", "rotated-by-admin"),
        };
        self.db
            .execute(
                &Query::update()
                    .table(Alias::new("storage_policy_connector_credentials"))
                    .value(Alias::new(column), value)
                    .and_where(Expr::col(Alias::new("policy_id")).eq(1))
                    .to_owned(),
            )
            .await
            .unwrap();
        Ok(NativeLocation {
            bucket: "native".into(),
            download_origin: "https://source.test".into(),
        })
    }
}

#[tokio::test]
async fn online_upgrade_never_overwrites_concurrent_credential_rotation_or_identity_changes() {
    for identity in [false, true] {
        let db = db().await;
        let original = insert(&db, "storage_policies", 1, "alias").await;
        let error = convert_with(
            &db,
            &keys(KEY),
            &CredentialMutation {
                db: db.clone(),
                identity,
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains(match identity {
            true => "credential identity changed",
            false => "credentials changed",
        }));
        assert_eq!(
            read_string(&db, "storage_policies", "storage_config", "id", 1)
                .await
                .unwrap(),
            Some(original)
        );
        assert_eq!(
            read_string(
                &db,
                "storage_policy_connector_credentials",
                if identity {
                    "connector_id"
                } else {
                    "ciphertext"
                },
                "policy_id",
                1
            )
            .await
            .unwrap()
            .as_deref(),
            Some(if identity {
                "other-provider"
            } else {
                "rotated-by-admin"
            })
        );
    }
}

#[tokio::test]
async fn upgrade_rejects_corrupt_cleanup_envelopes_and_credentials_before_provider_access() {
    for payload in [
        json!({"policy":{"id":8,"connector_id":CONNECTOR}}),
        json!({"policy":{"id":8,"connector_id":CONNECTOR,"storage_config":"not-json"}}),
        json!({"policy":{"id":8,"connector_id":CONNECTOR,"storage_config":"{}"}}),
    ] {
        let db = db().await;
        db.execute(
            &Query::insert()
                .into_table(Alias::new("background_tasks"))
                .columns([
                    Alias::new("id"),
                    Alias::new("kind"),
                    Alias::new("status"),
                    Alias::new("payload_json"),
                ])
                .values_panic([
                    8.into(),
                    "storage_policy_temp_cleanup".into(),
                    "pending".into(),
                    payload.to_string().into(),
                ])
                .to_owned(),
        )
        .await
        .unwrap();
        let resolver = resolver(None);
        assert!(convert_with(&db, &keys(KEY), &resolver).await.is_err());
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    }
    let db = db().await;
    let original = insert(&db, "storage_policies", 1, "alias").await;
    db.execute_unprepared("UPDATE storage_policy_connector_credentials SET connector_id='other'")
        .await
        .unwrap();
    let resolver = resolver(None);
    assert!(
        convert_with(&db, &keys(KEY), &resolver)
            .await
            .unwrap_err()
            .to_string()
            .contains("credential identity mismatch")
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap(),
        Some(original)
    );
}

#[tokio::test]
async fn conversion_opens_a_credential_only_the_legacy_key_opens() {
    // The conversion runs before the startup reseal, so a credential sealed by an earlier
    // release (raw, trimmed key bytes) is still under the legacy key here.
    const LEGACY: &str = "  short legacy key ";
    let db = db().await;
    insert(&db, "storage_policies", 1, "s3-alias").await;
    let aad = crate::services::storage_policy::credential::crypto::connector_credential_aad(
        1, CONNECTOR, 1,
    );
    let legacy_envelope = json!({
        "format_version": 1,
        "connector_id": CONNECTOR,
        "schema_version": 1,
        "ciphertext": aster_forge_crypto::encrypt_secret(
            LEGACY.trim().as_bytes(),
            crate::services::storage_policy::credential::crypto::STORAGE_CREDENTIAL_CONTEXT
                .as_str()
                .as_bytes(),
            aad.as_bytes(),
            json!({"qiniu_access_key":"AK","qiniu_secret_key":"secret-SK"})
                .to_string()
                .as_bytes(),
        )
        .unwrap(),
    })
    .to_string();
    db.execute_unprepared(&format!(
        "UPDATE storage_policy_connector_credentials SET ciphertext = '{legacy_envelope}' \
         WHERE policy_id = 1"
    ))
    .await
    .unwrap();

    let without_legacy = resolver(None);
    assert!(
        convert_with(&db, &keys(KEY), &without_legacy)
            .await
            .is_err(),
        "without the legacy key the credential cannot be opened"
    );
    assert_eq!(without_legacy.calls.load(Ordering::SeqCst), 0);

    let legacy_keys = crate::services::legacy_envelopes::EnvelopeKeys::new(
        &crate::config::AuthConfig {
            storage_credential_secret_key: KEY.to_owned(),
            legacy_storage_credential_secret_key: Some(LEGACY.to_owned()),
            ..crate::config::AuthConfig::default()
        },
        crate::config::auth_secrets::MasterKeySetting::StorageCredential,
        crate::services::storage_policy::credential::crypto::STORAGE_CREDENTIAL_CONTEXT,
    )
    .expect("qiniu upgrade test keys are valid");
    let resolver = resolver(None);
    convert_with(&db, &legacy_keys, &resolver).await.unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    let policy: Value = serde_json::from_str(
        &read_string(&db, "storage_policies", "storage_config", "id", 1)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(policy["connector"]["values"]["bucket"], "native-s3-alias");
}

#[tokio::test]
async fn canceled_cleanup_tasks_are_converted_as_they_can_be_retried() {
    let db = db().await;
    for (id, status) in [(3_i64, "canceled"), (4, "succeeded")] {
        let snapshot = json!({"policy":{"id":id,"connector_id":CONNECTOR,"storage_config":json!({"connector":old("deleted-alias")}).to_string()},"driver_snapshot":{"connector_id":CONNECTOR,"schema_version":1,"payload":{"ciphertext":encrypted(id)}},"temp_keys":["owned-object"],"multipart_uploads":[]});
        db.execute(
            &Query::insert()
                .into_table(Alias::new("background_tasks"))
                .columns([
                    Alias::new("id"),
                    Alias::new("kind"),
                    Alias::new("status"),
                    Alias::new("payload_json"),
                ])
                .values_panic([
                    id.into(),
                    "storage_policy_temp_cleanup".into(),
                    status.into(),
                    snapshot.to_string().into(),
                ])
                .to_owned(),
        )
        .await
        .unwrap();
    }
    let resolver = resolver(None);
    convert_with(&db, &keys(KEY), &resolver).await.unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    for (id, bucket) in [(3, "native-deleted-alias"), (4, "deleted-alias")] {
        let task: Value = serde_json::from_str(
            &read_string(&db, "background_tasks", "payload_json", "id", id)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let config: Value =
            serde_json::from_str(task["policy"]["storage_config"].as_str().unwrap()).unwrap();
        assert_eq!(config["connector"]["values"]["bucket"], bucket, "task {id}");
    }
}
