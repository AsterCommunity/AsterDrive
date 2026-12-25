use clap::{Args, Subcommand};
use std::path::PathBuf;

use crate::cli::common::output::OutputFormat;

#[derive(Debug, Clone, Subcommand)]
pub enum AuditCommand {
    /// Compare an audit recovery file with the audit log and import missing entries
    Reconcile(AuditReconcileArgs),
}

#[derive(Debug, Clone, Args)]
pub struct AuditReconcileArgs {
    /// Recovery file written under data/audit-recovery
    #[arg(index = 1, value_name = "FILE")]
    pub file: PathBuf,
    /// Import the missing records; without it the command only reports them
    #[arg(long, default_value_t = false)]
    pub apply: bool,
    #[arg(long, env = "ASTER_CLI_DATABASE_URL")]
    pub database_url: Option<String>,
    #[arg(long, env = "ASTER_CLI_OUTPUT_FORMAT", default_value = "auto")]
    pub output_format: OutputFormat,
}
