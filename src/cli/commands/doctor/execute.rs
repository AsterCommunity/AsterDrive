//! `doctor` 命令的执行编排。
//!
//! 这里把数据库连接、基础检查、运行时配置检查和深度审计串成一条执行链，
//! 最终汇总成统一的 `DoctorReport`。

use crate::cli::common::database::DatabaseAccess;
use aster_forge_db::schema::ForgeStore as _;
use sea_orm::{DatabaseConnection, DbBackend};

use crate::cli::common::database::{backend_name, pending_migrations, redact_database_url};

use super::args::effective_deep_scopes;
use super::args::{DoctorArgs, DoctorDeepScope};
use super::checks::{
    config::{doctor_mail_check, doctor_preview_apps_check, doctor_public_site_url_check},
    database::{doctor_sqlite_search_check, doctor_storage_policy_check},
    integrity::{
        doctor_blob_ref_count_check, doctor_folder_tree_check, doctor_storage_usage_check,
    },
};
use super::report::doctor_check;
use super::report::{DoctorCheck, DoctorReport, DoctorStatus};
use super::storage_scan::doctor_storage_scan_checks;

struct DoctorMigrationInspection {
    pending: Vec<String>,
}

/// Executes the full doctor flow and assembles the final report payload.
pub async fn execute_doctor_command(
    args: &DoctorArgs,
    context: &crate::cli::common::context::CliContext,
) -> DoctorReport {
    let mut effective_args = args.clone();
    if args.dry_run {
        effective_args.deep |= args.fix;
        effective_args.fix = false;
    }
    let redacted_database_url = context
        .database
        .url
        .as_url()
        .map(redact_database_url)
        .unwrap_or_else(|| "<structured database target>".into());
    // `--fix`、`--scope`、`--policy-id` 都意味着用户已经在请求深度审计；
    // 不要求再额外显式带 `--deep`，避免 CLI 使用上出现重复开关。
    let deep = args.deep || args.fix || !args.scopes.is_empty() || args.policy_id.is_some();
    let scopes = if deep {
        effective_deep_scopes(args)
    } else {
        Vec::new()
    };
    let mut backend = None;
    let mut checks = Vec::new();

    let static_config = load_static_config_check(context, &mut checks);

    let Some((db, db_backend)) = connect_doctor_database(
        context,
        &redacted_database_url,
        &mut backend,
        &mut checks,
        !effective_args.fix,
    )
    .await
    else {
        return DoctorReport::new(args, redacted_database_url, backend, deep, scopes, checks);
    };

    checks.push(doctor_database_server_check(&db, db_backend).await);

    let migration_inspection = inspect_doctor_migrations(&db, &mut checks).await;

    if db_backend == DbBackend::Sqlite {
        checks.push(
            sqlite_search_check(
                &db,
                migration_inspection
                    .as_ref()
                    .map(|inspection| inspection.pending.as_slice()),
            )
            .await,
        );
    }

    let runtime_config = load_runtime_config_checks(&db, &mut checks).await;
    if let Some(runtime_config) = runtime_config.as_ref() {
        checks.push(doctor_public_site_url_check(runtime_config));
        checks.push(doctor_mail_check(runtime_config));
        checks.push(doctor_preview_apps_check(runtime_config));
    }

    checks.push(doctor_storage_policy_check(&db).await);

    if let Some(config) = static_config.as_ref() {
        checks.push(doctor_deployment_topology_check(&db, config).await);
    }

    let (effective_policy_id, policy_filter_valid) =
        resolve_policy_filter(&db, &effective_args, deep, &mut checks).await;

    push_deep_checks(
        &db,
        &context.database,
        &effective_args,
        &scopes,
        effective_policy_id,
        policy_filter_valid,
        static_config.as_deref(),
        runtime_config.as_ref(),
        &mut checks,
    )
    .await;

    DoctorReport::new(args, redacted_database_url, backend, deep, scopes, checks)
}

fn load_static_config_check(
    context: &crate::cli::common::context::CliContext,
    checks: &mut Vec<DoctorCheck>,
) -> Option<std::sync::Arc<crate::config::Config>> {
    let config = std::sync::Arc::new(context.config.clone());
    let issues =
        crate::config::deployment::static_issues(config.as_ref(), context.database.url.as_url());
    if issues.is_empty() {
        checks.push(doctor_check(
            "static_config",
            "Static configuration",
            DoctorStatus::Ok,
            format!(
                "deployment profile '{}' has valid static dependencies",
                config.deployment.profile.as_str()
            ),
            Vec::new(),
            None,
        ));
    } else {
        checks.push(doctor_check(
            "static_config",
            "Static configuration",
            DoctorStatus::Fail,
            "deployment profile has invalid static dependencies",
            issues,
            Some("Use shared PostgreSQL/MySQL, Redis cache, and Redis config sync for cluster deployments.".to_string()),
        ));
    }

    Some(config)
}

async fn doctor_deployment_topology_check(
    db: &DatabaseConnection,
    config: &crate::config::Config,
) -> DoctorCheck {
    let connectors = match crate::storage::connectors::builtin_storage_connector_registry() {
        Ok(connectors) => connectors,
        Err(error) => {
            return doctor_check(
                "deployment_topology",
                "Deployment topology",
                DoctorStatus::Fail,
                "storage connector registry initialization failed",
                vec![error.to_string()],
                None,
            );
        }
    };
    match crate::services::ops::deployment::inspect_primary_topology(&connectors, db, config).await
    {
        Ok(report) if report.has_issues() => doctor_check(
            "deployment_topology",
            "Deployment topology",
            DoctorStatus::Fail,
            format!(
                "deployment profile '{}' has incompatible primary topology",
                config.deployment.profile.as_str()
            ),
            report.issue_messages(),
            Some(
                "Use direct remote transport and shared object storage for cluster primaries."
                    .to_string(),
            ),
        ),
        Ok(_) => doctor_check(
            "deployment_topology",
            "Deployment topology",
            DoctorStatus::Ok,
            format!(
                "deployment profile '{}' has no known topology conflicts",
                config.deployment.profile.as_str()
            ),
            Vec::new(),
            None,
        ),
        Err(error) => doctor_check(
            "deployment_topology",
            "Deployment topology",
            DoctorStatus::Fail,
            "failed to inspect deployment topology",
            vec![error.message().to_string()],
            Some("Check database access and rerun doctor.".to_string()),
        ),
    }
}

async fn connect_doctor_database(
    context: &crate::cli::common::context::CliContext,
    redacted_database_url: &str,
    backend: &mut Option<String>,
    checks: &mut Vec<DoctorCheck>,
    read_only: bool,
) -> Option<(DatabaseConnection, DbBackend)> {
    match crate::cli::common::database::connect_existing_database(
        &context.database,
        if read_only {
            DatabaseAccess::ReadOnly
        } else {
            DatabaseAccess::ReadWrite
        },
    )
    .await
    {
        Ok(db) => {
            let db_backend = db.get_database_backend();
            let db_backend_name = backend_name(db_backend).to_string();
            *backend = Some(db_backend_name.clone());
            checks.push(doctor_check(
                "database_connection",
                "Database connection",
                DoctorStatus::Ok,
                format!("connected to {db_backend_name}"),
                vec![format!("database_url={redacted_database_url}")],
                None,
            ));
            Some((db, db_backend))
        }
        Err(err) => {
            checks.push(doctor_check(
                "database_connection",
                "Database connection",
                DoctorStatus::Fail,
                "database connection failed",
                vec![err.message().to_string()],
                Some(
                    "Check --database-url, database availability, and access permissions."
                        .to_string(),
                ),
            ));
            None
        }
    }
}

/// The MySQL server checks Forge refuses a connection for at startup: minimum version,
/// supported server, readable version and `binlog_format` under binary logging. Other
/// backends have no server check.
async fn doctor_database_server_check(db: &DatabaseConnection, backend: DbBackend) -> DoctorCheck {
    if backend != DbBackend::MySql {
        return doctor_check(
            "database_server",
            "Database server",
            DoctorStatus::Ok,
            "not applicable",
            Vec::new(),
            None,
        );
    }
    match aster_forge_db::check_server(db).await {
        Ok(()) => doctor_check(
            "database_server",
            "Database server",
            DoctorStatus::Ok,
            "MySQL version, server type and binlog_format satisfy Forge",
            Vec::new(),
            None,
        ),
        Err(error) => {
            let kind = error.kind();
            doctor_check(
                "database_server",
                "Database server",
                if kind == aster_forge_db::DbOpenErrorKind::Unreachable {
                    DoctorStatus::Warn
                } else {
                    DoctorStatus::Fail
                },
                "MySQL server does not satisfy Forge's connection checks",
                vec![error.to_string()],
                Some(
                    "Use MySQL 8.0.19 or later (MariaDB and TiDB are unsupported); with binary logging on, set binlog_format=ROW or MIXED."
                        .to_string(),
                ),
            )
        }
    }
}

async fn inspect_doctor_migrations(
    db: &DatabaseConnection,
    checks: &mut Vec<DoctorCheck>,
) -> Option<DoctorMigrationInspection> {
    let history = match aster_drive_migration::inspect_migration_history(db).await {
        Ok(history) => history,
        Err(err) => {
            checks.push(doctor_check(
                "database_migrations",
                "Database migrations",
                DoctorStatus::Fail,
                "failed to inspect migration history",
                vec![err.to_string()],
                Some(
                    "Check the seaql_migrations table and database permissions to ensure migration metadata is readable."
                        .to_string(),
                ),
            ));
            return None;
        }
    };

    if history.track == aster_drive_migration::MigrationTrack::Unknown {
        let details = if !history.unknown_applied.is_empty() {
            history.unknown_applied.clone()
        } else if history.applied.is_empty() {
            vec!["empty migration history with existing schema objects".to_string()]
        } else {
            vec!["non-prefix migration history".to_string()]
        };
        checks.push(doctor_check(
            "database_migrations",
            "Database migrations",
            DoctorStatus::Fail,
            "database contains unknown migration versions",
            details,
            Some(
                "Compare the database with the current migration baseline before running maintenance-oriented CLI commands."
                    .to_string(),
            ),
        ));
        return None;
    }

    match pending_migrations(db).await {
        Ok(pending) => {
            checks.push(if pending.is_empty() {
                doctor_check(
                    "database_migrations",
                    "Database migrations",
                    DoctorStatus::Ok,
                    "no pending migrations",
                    vec![format!("history_mode={}", history.track.label())],
                    None,
                )
            } else {
                let mut details = vec![format!("history_mode={}", history.track.label())];
                details.extend(pending.clone());
                doctor_check(
                    "database_migrations",
                    "Database migrations",
                    DoctorStatus::Warn,
                    format!("{} pending migration(s)", pending.len()),
                    details,
                    Some(
                        "Apply pending migrations before running maintenance-oriented CLI commands."
                            .to_string(),
                    ),
                )
            });
            Some(DoctorMigrationInspection { pending })
        }
        Err(err) => {
            checks.push(doctor_check(
                "database_migrations",
                "Database migrations",
                DoctorStatus::Fail,
                "failed to inspect migration history",
                vec![err.message().to_string()],
                Some(
                    "Check the seaql_migrations table and database permissions to ensure migration metadata is readable."
                        .to_string(),
                ),
            ));
            None
        }
    }
}

async fn sqlite_search_check(
    db: &DatabaseConnection,
    pending_migrations: Option<&[String]>,
) -> DoctorCheck {
    match pending_migrations {
        Some(pending) => doctor_sqlite_search_check(db, pending).await,
        None => doctor_check(
            "sqlite_search_acceleration",
            "SQLite search acceleration",
            DoctorStatus::Fail,
            "failed to verify SQLite search acceleration",
            vec!["migration status is unavailable".to_string()],
            Some(
                "Fix migration metadata access first, then rerun doctor to validate SQLite FTS5 trigram support."
                    .to_string(),
            ),
        ),
    }
}

async fn load_runtime_config_checks(
    db: &DatabaseConnection,
    checks: &mut Vec<DoctorCheck>,
) -> Option<crate::config::RuntimeConfig> {
    let ready = match aster_forge_db::schema::SchemaPreflight::new(
        db,
        aster_drive_migration::system_clock(),
    )
    .require::<aster_forge_config::system::SystemConfigStore>()
    .run()
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            checks.push(doctor_check(
                "runtime_config",
                "Runtime configuration",
                DoctorStatus::Fail,
                "failed to verify the system_config tables",
                vec![error.to_string()],
                Some(
                    "Apply the latest migrations before loading the runtime configuration."
                        .to_string(),
                ),
            ));
            return None;
        }
    };
    let store = match aster_forge_config::system::SystemConfigStore::connect(
        &ready,
        aster_forge_config::system::SystemConfigStoreConfig::new(
            &crate::config::definitions::CONFIG_REGISTRY,
            crate::config::definitions::DEPRECATED_SYSTEM_CONFIG_KEYS,
        ),
    ) {
        Ok(store) => store,
        Err(error) => {
            checks.push(doctor_check(
                "runtime_config",
                "Runtime configuration",
                DoctorStatus::Fail,
                "failed to connect the system_config store",
                vec![error.to_string()],
                Some(
                    "Check whether the system_config tables are complete and readable.".to_string(),
                ),
            ));
            return None;
        }
    };
    let runtime_config = crate::config::RuntimeConfig::new();
    match runtime_config.reload(&store).await {
        Ok(()) => {
            checks.push(doctor_check(
                "runtime_config",
                "Runtime configuration",
                DoctorStatus::Ok,
                "runtime config snapshot loaded",
                Vec::new(),
                None,
            ));
            Some(runtime_config)
        }
        Err(err) => {
            checks.push(doctor_check(
                "runtime_config",
                "Runtime configuration",
                DoctorStatus::Fail,
                "failed to load runtime config snapshot",
                vec![err.message().to_string()],
                Some(
                    "Check whether the system_config schema and stored values are complete."
                        .to_string(),
                ),
            ));
            None
        }
    }
}

async fn resolve_policy_filter(
    db: &DatabaseConnection,
    args: &DoctorArgs,
    deep: bool,
    checks: &mut Vec<DoctorCheck>,
) -> (Option<i64>, bool) {
    let mut effective_policy_id = args.policy_id;
    let mut policy_filter_valid = true;

    if deep && let Some(policy_id) = args.policy_id {
        match crate::db::repository::policy_repo::find_by_id(db, policy_id).await {
            Ok(policy) => checks.push(doctor_check(
                "policy_filter",
                "Policy filter",
                DoctorStatus::Ok,
                format!("scoped to storage policy #{} ({})", policy.id, policy.name),
                Vec::new(),
                None,
            )),
            Err(err) => {
                checks.push(doctor_check(
                    "policy_filter",
                    "Policy filter",
                    DoctorStatus::Fail,
                    format!("storage policy #{} does not exist", policy_id),
                    vec![err.message().to_string()],
                    Some("Use a valid --policy-id or remove the filter.".to_string()),
                ));
                effective_policy_id = None;
                policy_filter_valid = false;
            }
        }
    }

    (effective_policy_id, policy_filter_valid)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the deep checks read the whole doctor context"
)]
async fn push_deep_checks(
    db: &DatabaseConnection,
    database: &crate::config::DatabaseConfig,
    args: &DoctorArgs,
    scopes: &[DoctorDeepScope],
    effective_policy_id: Option<i64>,
    policy_filter_valid: bool,
    config: Option<&crate::config::Config>,
    runtime_config: Option<&crate::config::RuntimeConfig>,
    checks: &mut Vec<DoctorCheck>,
) {
    if !args.deep && !args.fix && args.scopes.is_empty() && args.policy_id.is_none() {
        return;
    }

    if scopes.contains(&DoctorDeepScope::StorageUsage) {
        checks.push(match doctor_storage_usage_check(db, args.fix).await {
            Ok(check) => check,
            Err(err) => doctor_check(
                "storage_usage_consistency",
                "Storage usage counters",
                DoctorStatus::Fail,
                "failed to audit storage usage counters",
                vec![err.message().to_string()],
                Some(
                    "Check whether the account_profiles, teams, files, file_revision_histories, and file_revisions tables are complete and readable."
                        .to_string(),
                ),
            ),
        });
    }

    if scopes.contains(&DoctorDeepScope::BlobRefCounts) && policy_filter_valid {
        checks.push(match doctor_blob_ref_count_check(db, args.fix, effective_policy_id).await {
            Ok(check) => check,
            Err(err) => doctor_check(
                "blob_ref_counts",
                "Blob reference counters",
                DoctorStatus::Fail,
                "failed to audit blob reference counters",
                vec![err.message().to_string()],
                Some(
                    "Check whether the file_blobs, files, file_revision_histories, and file_revisions tables are complete and readable."
                        .to_string(),
                ),
            ),
        });
    }

    if scopes.contains(&DoctorDeepScope::StorageObjects)
        && policy_filter_valid
        && let Some(config) = config
        && let Some(runtime_config) = runtime_config
    {
        // storage object 扫描会真实触达底层驱动，和前面的纯数据库检查分开汇总，
        // 这样运维侧能一眼区分“库里坏了”还是“对象存储不可达/有漂移”。
        match doctor_storage_scan_checks(db, database, config, runtime_config, effective_policy_id).await {
            Ok(storage_checks) => checks.extend(storage_checks),
            Err(err) => checks.extend([
                doctor_check(
                    "tracked_blob_objects",
                    "Tracked blob objects",
                    DoctorStatus::Fail,
                    "failed to scan storage objects",
                    vec![err.message().to_string()],
                    Some(
                        "Check storage policy configuration, driver permissions, and object storage connectivity."
                            .to_string(),
                    ),
                ),
                doctor_check(
                    "untracked_storage_objects",
                    "Untracked storage objects",
                    DoctorStatus::Fail,
                    "failed to scan storage objects",
                    vec![err.message().to_string()],
                    Some(
                        "Check storage policy configuration, driver permissions, and object storage connectivity."
                            .to_string(),
                    ),
                ),
                doctor_check(
                    "thumbnail_objects",
                    "Thumbnail objects",
                    DoctorStatus::Fail,
                    "failed to scan storage objects",
                    vec![err.message().to_string()],
                    Some(
                        "Check storage policy configuration, driver permissions, and object storage connectivity."
                            .to_string(),
                    ),
                ),
            ]),
        }
    }

    if scopes.contains(&DoctorDeepScope::FolderTree) {
        checks.push(match doctor_folder_tree_check(db).await {
            Ok(check) => check,
            Err(err) => doctor_check(
                "folder_tree_integrity",
                "Folder tree integrity",
                DoctorStatus::Fail,
                "failed to audit folder tree",
                vec![err.message().to_string()],
                Some(
                    "Check whether the folders table is complete and whether parent_id relationships are readable."
                        .to_string(),
                ),
            ),
        });
    }

    if scopes.contains(&DoctorDeepScope::RevisionLedger) {
        checks.push(match crate::services::ops::integrity::audit_revision_ledger_with_limit(db, 256).await {
            Ok(issues) if issues.total == 0 => doctor_check(
                "revision_ledger_integrity",
                "Revision ledger integrity",
                DoctorStatus::Ok,
                "revision histories, heads, predecessors, and file projections are consistent",
                Vec::new(),
                None,
            ),
            Ok(issues) => doctor_check(
                "revision_ledger_integrity",
                "Revision ledger integrity",
                DoctorStatus::Fail,
                format!("{} revision ledger issue(s) detected; showing up to 256 samples", issues.total),
                issues.samples.into_iter().map(|issue| format!("file {:?} history #{} revision {:?}: {}", issue.file_id, issue.history_id, issue.revision_id, issue.detail)).collect(),
                Some("Repair the affected file history and current projection before serving DeltaV reads.".to_string()),
            ),
            Err(err) => doctor_check(
                "revision_ledger_integrity",
                "Revision ledger integrity",
                DoctorStatus::Fail,
                "failed to audit revision ledger",
                vec![err.message().to_string()],
                None,
            ),
        });
    }
}
