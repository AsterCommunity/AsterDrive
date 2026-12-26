//! Bounded streaming export from the same activity facts used by resource/team views.
use super::{
    activity::{self, ActivityListQuery},
    scope::WorkspaceStorageScope,
};
use crate::{
    db::repository::workspace_activity_repo::{self, ActivityQuery},
    errors::{AsterError, Result},
    runtime::PrimaryAppState,
};
use aster_forge_utils::csv::{CsvCell, write_record};
use bytes::Bytes;
use futures::Stream;
use std::pin::Pin;

/// Byte stream of the activity CSV body; the first chunk carries the header row.
pub type ActivityCsvStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Bounded activity CSV export: total row count plus the streaming body.
pub struct ActivityCsvExport {
    /// Number of data rows the stream will emit, checked against the export row limit up front.
    pub total: u64,
    /// CSV body chunks, starting with the header row.
    pub stream: ActivityCsvStream,
}

fn chunk(rows: Vec<Vec<CsvCell<'static>>>) -> Bytes {
    let mut out = Vec::new();
    for row in rows {
        write_record(&mut out, row);
    }
    Bytes::from(out)
}

pub(crate) async fn prepare(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
) -> Result<ActivityCsvExport> {
    activity::list_activities(
        state,
        scope,
        None,
        &ActivityListQuery {
            before_id: None,
            limit: Some(1),
        },
    )
    .await?;
    let team_id = scope
        .team_id()
        .ok_or_else(|| AsterError::auth_forbidden("team scope required"))?;
    prepare_authorized_team(state, team_id).await
}

pub(crate) async fn prepare_admin(
    state: &PrimaryAppState,
    team_id: i64,
) -> Result<ActivityCsvExport> {
    activity::list_admin_team(
        state,
        team_id,
        &ActivityListQuery {
            before_id: None,
            limit: Some(1),
        },
    )
    .await?;
    prepare_authorized_team(state, team_id).await
}

async fn prepare_authorized_team(
    state: &PrimaryAppState,
    team_id: i64,
) -> Result<ActivityCsvExport> {
    let snapshot = workspace_activity_repo::export_snapshot(
        state.writer_db(),
        team_id,
        crate::services::ops::audit::AUDIT_CSV_EXPORT_MAX_ROWS,
    )
    .await?;
    let total = snapshot.map_or(0, |(_, count)| count);
    if total > crate::services::ops::audit::AUDIT_CSV_EXPORT_MAX_ROWS {
        return Err(AsterError::validation_error(
            "activity export exceeds row limit",
        ));
    }
    let state = state.clone();
    let header: Vec<CsvCell<'static>> = [
        "event_id",
        "operation_id",
        "created_at",
        "entity_type",
        "entity_id",
        "entity_name",
        "actor_user_id",
        "actor_name",
        "action",
        "source",
        "details",
    ]
    .into_iter()
    .map(|name| CsvCell::Text(name.into()))
    .collect();
    let stream = Box::pin(async_stream::try_stream! {
        yield chunk(vec![header]);
        let mut sent=0u64;
        if let Some((max_id,_))=snapshot {
            let mut before_id=None;
            loop {
                let records=workspace_activity_repo::list(state.writer_db(),ActivityQuery{team_id:Some(team_id),owner_user_id:None,entity:None,before_id,at_most_id:Some(max_id),limit:200}).await?;
                if records.is_empty() { break; }
                before_id=records.last().map(|r|r.id);
                sent=sent.checked_add(u64::try_from(records.len()).map_err(|_|AsterError::internal_error("activity export count overflow"))?).ok_or_else(||AsterError::internal_error("activity export count overflow"))?;
                yield chunk(records.into_iter().map(|r|vec![
                    CsvCell::Text(r.event_id.into()),
                    CsvCell::Text(r.operation_id.into()),
                    CsvCell::Text(r.created_at.to_rfc3339().into()),
                    CsvCell::Text(r.entity_type.into()),
                    CsvCell::Integer(r.entity_id),
                    CsvCell::Text(r.entity_name.into()),
                    CsvCell::from(r.actor_user_id),
                    CsvCell::Text(r.actor_name.into()),
                    CsvCell::Text(r.action.into()),
                    CsvCell::Text(r.source.into()),
                    CsvCell::Text(r.details.into()),
                ]).collect())?;
            }
        }
        if sent!=total { Err(AsterError::internal_error("activity export incomplete; retention changed its snapshot"))?; }
    });
    Ok(ActivityCsvExport { total, stream })
}
