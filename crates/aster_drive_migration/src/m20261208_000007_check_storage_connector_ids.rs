//! Refuse to upgrade while a stored storage connector id is not a reverse-DNS name.
//!
//! Connector ids are now `aster_forge_utils::reverse_dns::ReverseDns` values (#815): at least two
//! segments, each starting with a lowercase letter, `[a-z0-9_-]`, no trailing `-`, at most 63
//! bytes per segment and 128 in total. The previous rule accepted ids this release cannot load
//! (a single segment, a segment starting with a digit or ending with `-`). This migration changes
//! nothing; it lists every offending id with the row that holds it, so an operator fixes them on
//! the previous release instead of meeting misconfigured policies at runtime. The built-in ids
//! (`asterdrive.storage.*`) all pass, so a deployment without plugin ids is unaffected. A rerun
//! is a no-op.
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, Statement};

#[derive(DeriveMigrationName)]
pub struct Migration;

/// One table holding connector ids: the query yields the row id, the connector id column and,
/// where the table stores a connector config envelope, that envelope (whose `connector_id` must
/// parse too).
struct ConnectorIdSource {
    table: &'static str,
    row: &'static str,
    query: &'static str,
}

const SOURCES: [ConnectorIdSource; 4] = [
    ConnectorIdSource {
        table: "storage_policies",
        row: "storage policy",
        query: "SELECT id, connector_id, storage_config FROM storage_policies",
    },
    ConnectorIdSource {
        table: "storage_policy_connector_credentials",
        row: "credential of storage policy",
        query: "SELECT policy_id, connector_id, NULL FROM storage_policy_connector_credentials",
    },
    ConnectorIdSource {
        table: "remote_storage_targets",
        row: "remote storage target",
        query: "SELECT id, connector_id, connector_config FROM remote_storage_targets",
    },
    ConnectorIdSource {
        table: "remote_storage_target_credentials",
        row: "credential of remote storage target",
        query: "SELECT target_id, connector_id, NULL FROM remote_storage_target_credentials",
    },
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        let mut offenders = Vec::new();
        for source in SOURCES {
            let rows = connection
                .query_all_raw(Statement::from_string(
                    manager.get_database_backend(),
                    source.query,
                ))
                .await?;
            for row in rows {
                let id: i64 = row.try_get_by_index(0)?;
                let connector_id: Option<String> = row.try_get_by_index(1)?;
                let config: Option<String> = row.try_get_by_index(2)?;
                let mut ids = Vec::from_iter(connector_id);
                ids.extend(config.as_deref().and_then(envelope_connector_id));
                for value in ids {
                    if let Err(error) = ReverseDns::parse(&value) {
                        offenders.push(format!(
                            "{} #{id} ({}): '{value}': {error}",
                            source.row, source.table
                        ));
                    }
                }
            }
        }
        if offenders.is_empty() {
            return Ok(());
        }
        Err(DbErr::Migration(format!(
            "{} stored storage connector id(s) are not reverse-DNS names; rename them on the \
             previous release (the connector plugin must declare the new id too) before upgrading: {}",
            offenders.len(),
            offenders.join("; ")
        )))
    }

    /// Nothing to undo: the check changes no data.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

/// The connector id inside a stored config: the policy envelope keeps it under
/// `connector.connector_id`, a remote target's connector envelope at the top level. A config that
/// is not JSON or has no id is left to the connector's own decoding.
fn envelope_connector_id(config: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(config).ok()?;
    value
        .get("connector")
        .and_then(|connector| connector.get("connector_id"))
        .or_else(|| value.get("connector_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}
