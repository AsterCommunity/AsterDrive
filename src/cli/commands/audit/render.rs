use crate::cli::common::output::{
    OutputFormat, ResolvedOutputFormat, render_error_json, render_success_envelope,
};
use crate::errors::AsterError;

use super::execute::AuditReconcileReport;

pub(in crate::cli) fn render_success(
    format: OutputFormat,
    report: &AuditReconcileReport,
) -> String {
    match format.resolve() {
        ResolvedOutputFormat::Json => render_success_envelope(report, false),
        ResolvedOutputFormat::PrettyJson => render_success_envelope(report, true),
        ResolvedOutputFormat::Human => render_human(report),
    }
}

pub(in crate::cli) fn render_error(format: OutputFormat, error: &AsterError) -> String {
    match format.resolve() {
        ResolvedOutputFormat::Json => render_error_json(error, false),
        ResolvedOutputFormat::PrettyJson => render_error_json(error, true),
        ResolvedOutputFormat::Human => error.to_string(),
    }
}

fn render_human(report: &AuditReconcileReport) -> String {
    let mut out = format!(
        "Recovery file: {}\nRecovered records: {}\nAlready present: {}\nMissing: {}\n",
        report.file, report.total, report.existing, report.missing
    );
    if report.applied {
        out.push_str(&format!(
            "Imported: {}\nSkipped: {}\nThe recovery file was left in place.\n",
            report.imported, report.skipped
        ));
    } else {
        out.push_str(
            "No records were imported; rerun with --apply to import the missing records.\n",
        );
    }
    for entry in &report.entries {
        out.push_str(&format!(
            "  #{} {} {} entity={}:{} at {}\n",
            entry.index,
            entry.status,
            entry.action,
            entry.entity_type,
            entry
                .entity_id
                .map_or_else(|| "-".to_string(), |id| id.to_string()),
            entry.created_at
        ));
    }
    out
}
