//! One-time online V1 -> V2 conversion, before listeners or credential reload.
//! Network discovery finishes before one atomic database compare-and-swap commit.
use crate::storage::drivers::qiniu::{
    QiniuStaticCredentials,
    upgrade::{LegacyConfig, NativeLocation, NativeUpgradeResolver, OfficialResolver},
};
use crate::{
    config::Config,
    errors::{AsterError, Result},
};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, ExprTrait,
    sea_query::{Alias, Expr, Order, Query},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
const CONNECTOR: &str = "asterdrive.storage.qiniu";

struct Change {
    table: &'static str,
    column: &'static str,
    id: i64,
    original: String,
    updated: String,
    credential: Credential,
}

struct Credential {
    table: &'static str,
    id_column: &'static str,
    id: i64,
    ciphertext: String,
}

#[derive(Deserialize)]
struct Credentials {
    qiniu_access_key: String,
    qiniu_secret_key: String,
}

pub(crate) async fn convert(db: &DatabaseConnection, config: &Config) -> Result<()> {
    // Runs before the reseal of legacy envelopes, so it also opens credentials the legacy
    // storage key sealed. TODO(v1.0.0): open with the current key only.
    let keys = crate::services::legacy_envelopes::EnvelopeKeys::new(
        &config.auth,
        crate::config::auth_secrets::MasterKeySetting::StorageCredential,
        crate::services::storage_policy::credential::crypto::STORAGE_CREDENTIAL_CONTEXT,
    )?;
    convert_with(db, &keys, &OfficialResolver).await
}

async fn convert_with(
    db: &DatabaseConnection,
    keys: &crate::services::legacy_envelopes::EnvelopeKeys,
    resolver: &dyn NativeUpgradeResolver,
) -> Result<()> {
    if !aster_drive_migration::qiniu_online_upgrade_schema_ready(db).await? {
        return Ok(());
    }
    let mut changes = Vec::new();
    let mut locations =
        BTreeMap::<(String, String, String, String, String, String), NativeLocation>::new();
    for (table, column, filter_column, filter) in [
        (
            "storage_policies",
            "storage_config",
            "connector_id",
            CONNECTOR,
        ),
        (
            "remote_storage_targets",
            "connector_config",
            "connector_id",
            CONNECTOR,
        ),
        (
            "background_tasks",
            "payload_json",
            "kind",
            "storage_policy_temp_cleanup",
        ),
    ] {
        let mut cursor = i64::MIN;
        loop {
            let rows = db
                .query_all(
                    &Query::select()
                        .columns([Alias::new("id"), Alias::new(column)])
                        .from(Alias::new(table))
                        .and_where(Expr::col(Alias::new(filter_column)).eq(filter))
                        .and_where(Expr::col(Alias::new("id")).gt(cursor))
                        .order_by(Alias::new("id"), Order::Asc)
                        .limit(200)
                        .to_owned(),
                )
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                let id: i64 = row.try_get_by_index(0)?;
                cursor = id;
                let original: String = row.try_get_by_index(1)?;
                let mut value: Value = serde_json::from_str(&original)
                    .map_err(|_| failure(table, id, "invalid configuration envelope"))?;
                let (mut envelope, policy_id, snapshot) = match table {
                    "storage_policies" => (
                        value
                            .get("connector")
                            .cloned()
                            .ok_or_else(|| failure(table, id, "missing connector envelope"))?,
                        id,
                        None,
                    ),
                    "remote_storage_targets" => (value.clone(), id, None),
                    "background_tasks" => {
                        if value
                            .pointer("/policy/connector_id")
                            .and_then(Value::as_str)
                            != Some(CONNECTOR)
                        {
                            continue;
                        }
                        let status = read_string(db, table, "status", "id", id)
                            .await?
                            .ok_or_else(|| failure(table, id, "task disappeared"))?;
                        // A canceled task can be retried, so it is converted like a failed one.
                        if status == "succeeded" {
                            continue;
                        }
                        let raw = value
                            .pointer("/policy/storage_config")
                            .and_then(Value::as_str)
                            .ok_or_else(|| failure(table, id, "missing cleanup configuration"))?;
                        let policy: Value = serde_json::from_str(raw)
                            .map_err(|_| failure(table, id, "invalid cleanup configuration"))?;
                        (
                            policy
                                .get("connector")
                                .cloned()
                                .ok_or_else(|| failure(table, id, "missing cleanup connector"))?,
                            value
                                .pointer("/policy/id")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| failure(table, id, "missing cleanup policy id"))?,
                            value
                                .pointer("/driver_snapshot/payload/ciphertext")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        )
                    }
                    _ => return Err(failure(table, id, "unknown upgrade owner")),
                };
                if envelope.get("connector_id").and_then(Value::as_str) != Some(CONNECTOR)
                    || envelope.get("format_version").and_then(Value::as_u64) != Some(1)
                {
                    return Err(failure(table, id, "invalid connector identity"));
                }
                match envelope.get("schema_version").and_then(Value::as_u64) {
                    Some(2) => continue,
                    Some(1) => {}
                    _ => return Err(failure(table, id, "unknown connector version")),
                }
                if table == "background_tasks"
                    && value
                        .get("multipart_uploads")
                        .and_then(Value::as_array)
                        .is_some_and(|v| !v.is_empty())
                {
                    return Err(failure(
                        table,
                        id,
                        "finish or cancel legacy S3 multipart cleanup before upgrading",
                    ));
                }
                let old: LegacyConfig = serde_json::from_value(
                    envelope
                        .get("values")
                        .cloned()
                        .ok_or_else(|| failure(table, id, "missing legacy values"))?,
                )
                .map_err(|_| failure(table, id, "invalid legacy fields"))?;
                if table == "storage_policies" {
                    let active = db
                        .query_one(
                            &Query::select()
                                .column(Alias::new("id"))
                                .from(Alias::new("upload_sessions"))
                                .and_where(Expr::col(Alias::new("policy_id")).eq(id))
                                .and_where(Expr::col(Alias::new("status")).is_in([
                                    "uploading",
                                    "assembling",
                                    "presigned",
                                ]))
                                .limit(1)
                                .to_owned(),
                        )
                        .await?;
                    if active.is_some() {
                        return Err(failure(
                            table,
                            id,
                            "finish or cancel old Kodo uploads before upgrading",
                        ));
                    }
                }
                let credential = match snapshot {
                    Some(ciphertext) => Credential {
                        table: "background_tasks",
                        id_column: "id",
                        id,
                        ciphertext,
                    },
                    None => {
                        let (credential_table, id_column) = match table {
                            "storage_policies" => {
                                ("storage_policy_connector_credentials", "policy_id")
                            }
                            "remote_storage_targets" => {
                                ("remote_storage_target_credentials", "target_id")
                            }
                            "background_tasks" => {
                                return Err(failure(
                                    table,
                                    id,
                                    "missing cleanup credential snapshot",
                                ));
                            }
                            _ => return Err(failure(table, id, "unknown upgrade owner")),
                        };
                        let row = db
                            .query_one(
                                &Query::select()
                                    .columns([
                                        Alias::new("ciphertext"),
                                        Alias::new("connector_id"),
                                        Alias::new("schema_version"),
                                    ])
                                    .from(Alias::new(credential_table))
                                    .and_where(Expr::col(Alias::new(id_column)).eq(id))
                                    .to_owned(),
                            )
                            .await?
                            .ok_or_else(|| failure(table, id, "missing encrypted credentials"))?;
                        if row.try_get_by_index::<String>(1)? != CONNECTOR
                            || row.try_get_by_index::<i32>(2)? != 1
                        {
                            return Err(failure(table, id, "credential identity mismatch"));
                        }
                        Credential {
                            table: credential_table,
                            id_column,
                            id,
                            ciphertext: row.try_get_by_index(0)?,
                        }
                    }
                };
                let plaintext =
                    crate::services::storage_policy::credential::crypto::open_connector_credential(
                        keys,
                        policy_id,
                        CONNECTOR,
                        1,
                        &credential.ciphertext,
                    )
                    .ok_or_else(|| failure(table, id, "cannot decrypt stored credentials"))?;
                let credentials: Credentials = serde_json::from_str(&plaintext)
                    .map_err(|_| failure(table, id, "invalid stored credentials"))?;
                let cache_key = (
                    credentials.qiniu_access_key.clone(),
                    old.bucket.clone(),
                    old.s3_region.clone(),
                    old.base_path.clone(),
                    aster_forge_crypto::sha256_hex(credentials.qiniu_secret_key.as_bytes()),
                    old.endpoint.clone(),
                );
                let location = match locations.get(&cache_key) {
                    Some(value) => value.clone(),
                    None => {
                        let value = tokio::time::timeout(
                            std::time::Duration::from_secs(300),
                            resolver.resolve(
                                &old,
                                QiniuStaticCredentials {
                                    access_key: credentials.qiniu_access_key,
                                    secret_key: credentials.qiniu_secret_key,
                                },
                            ),
                        )
                        .await
                        .map_err(|_| failure(table, id, "online identity verification timed out"))?
                        .map_err(|error| {
                            failure(
                                table,
                                id,
                                &format!(
                                    "online identity verification failed ({})",
                                    error.kind().as_str()
                                ),
                            )
                        })?;
                        locations.insert(cache_key, value.clone());
                        value
                    }
                };
                envelope["schema_version"] = json!(2);
                envelope["values"] = json!({"bucket":location.bucket,"base_path":old.base_path,"download_origin":location.download_origin,"download_delivery":"origin","download_base_url":null,"download_auth_validity_seconds":180,
                    "provider_resumable_upload_strategy":match old.object_storage_upload_strategy {aster_drive_model::types::ObjectStorageUploadStrategy::Presigned=>"frontend_direct",aster_drive_model::types::ObjectStorageUploadStrategy::RelayStream=>"server_relay"},
                    "object_storage_download_strategy":old.object_storage_download_strategy});
                match table {
                    "storage_policies" => value["connector"] = envelope,
                    "remote_storage_targets" => value = envelope,
                    "background_tasks" => {
                        let mut policy: Value = serde_json::from_str(
                            value
                                .pointer("/policy/storage_config")
                                .and_then(Value::as_str)
                                .ok_or_else(|| failure(table, id, "invalid cleanup policy"))?,
                        )
                        .map_err(|_| failure(table, id, "invalid cleanup policy"))?;
                        policy["connector"] = envelope;
                        value["policy"]["storage_config"] = json!(policy.to_string());
                    }
                    _ => return Err(failure(table, id, "unknown upgrade owner")),
                }
                changes.push(Change {
                    table,
                    column,
                    id,
                    original,
                    updated: value.to_string(),
                    credential,
                });
            }
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let tx = aster_forge_db::transaction::begin(db).await?;
    for change in changes {
        if change.credential.table != "background_tasks" {
            let current = read_string(
                &tx,
                change.credential.table,
                "ciphertext",
                change.credential.id_column,
                change.credential.id,
            )
            .await?;
            if current.as_deref() != Some(change.credential.ciphertext.as_str()) {
                return Err(failure(
                    change.table,
                    change.id,
                    "credentials changed during online verification; retry upgrade",
                ));
            }
            let identity = tx
                .query_one(
                    &Query::select()
                        .columns([Alias::new("connector_id"), Alias::new("schema_version")])
                        .from(Alias::new(change.credential.table))
                        .and_where(
                            Expr::col(Alias::new(change.credential.id_column))
                                .eq(change.credential.id),
                        )
                        .to_owned(),
                )
                .await?
                .ok_or_else(|| {
                    failure(
                        change.table,
                        change.id,
                        "credentials disappeared during verification",
                    )
                })?;
            if identity.try_get_by_index::<String>(0)? != CONNECTOR
                || identity.try_get_by_index::<i32>(1)? != 1
            {
                return Err(failure(
                    change.table,
                    change.id,
                    "credential identity changed during verification",
                ));
            }
        }
        let updated = tx
            .execute(
                &Query::update()
                    .table(Alias::new(change.table))
                    .value(Alias::new(change.column), change.updated)
                    .and_where(Expr::col(Alias::new("id")).eq(change.id))
                    .and_where(Expr::col(Alias::new(change.column)).eq(change.original))
                    .and_where(
                        Expr::col(Alias::new(if change.table == "background_tasks" {
                            "kind"
                        } else {
                            "connector_id"
                        }))
                        .eq(if change.table == "background_tasks" {
                            "storage_policy_temp_cleanup"
                        } else {
                            CONNECTOR
                        }),
                    )
                    .to_owned(),
            )
            .await?;
        if updated.rows_affected() != 1 {
            return Err(failure(
                change.table,
                change.id,
                "configuration changed during online verification; retry upgrade",
            ));
        }
    }
    aster_forge_db::transaction::commit(tx).await?;
    Ok(())
}

async fn read_string<C: ConnectionTrait>(
    db: &C,
    table: &str,
    column: &str,
    id_column: &str,
    id: i64,
) -> Result<Option<String>> {
    db.query_one(
        &Query::select()
            .column(Alias::new(column))
            .from(Alias::new(table))
            .and_where(Expr::col(Alias::new(id_column)).eq(id))
            .to_owned(),
    )
    .await?
    .map(|row| row.try_get_by_index(0).map_err(Into::into))
    .transpose()
}

fn failure(table: &str, id: i64, reason: &str) -> AsterError {
    AsterError::database_operation(format!(
        "native Kodo upgrade: {table} row {id}: {reason}; original configuration retained, no values logged"
    ))
}

#[cfg(test)]
mod tests;
