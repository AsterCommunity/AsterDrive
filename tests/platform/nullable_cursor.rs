//! 集成测试：nullable keyset ordering and cursor paging through repository lists.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use aster_drive::db::repository::managed_follower_repo;
use aster_drive_model::entities::managed_follower;
use aster_drive_model::types::RemoteNodeTransportMode;
use aster_forge_api::{CursorPage, PageLimit, SortOrder};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveModelTrait, Set};

fn probe_minutes(minutes: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + Duration::minutes(minutes)
}

async fn seed_nullable_followers(state: &aster_drive::runtime::PrimaryAppState) {
    for (id, probe) in [
        (1_i64, Some(probe_minutes(3))),
        (2_i64, None),
        (3_i64, Some(probe_minutes(1))),
        (4_i64, None),
        (5_i64, Some(probe_minutes(2))),
    ] {
        managed_follower::ActiveModel {
            id: Set(id),
            name: Set(format!("node-{id}")),
            base_url: Set(format!("https://node-{id}.example.test")),
            access_key: Set(format!("access-{id}")),
            secret_key: Set(format!("secret-{id}")),
            is_enabled: Set(true),
            transport_mode: Set(RemoteNodeTransportMode::Direct),
            last_capabilities: Set("{}".to_string()),
            last_probe_error: Set(String::new()),
            last_probe_at: Set(probe),
            tunnel_runtime_error: Set(String::new()),
            binding_revision: Set(1),
            binding_applied_revision: Set(0),
            tunnel_last_handshake_at: Set(None),
            created_at: Set(DateTime::UNIX_EPOCH),
            updated_at: Set(DateTime::UNIX_EPOCH),
        }
        .insert(state.writer_db())
        .await
        .expect("nullable follower fixture row should insert");
    }
}

async fn walk_last_probe_pages(
    state: &aster_drive::runtime::PrimaryAppState,
    sort_order: SortOrder,
) -> (Vec<i64>, Vec<u64>) {
    let limit = PageLimit::new(2, 10);
    let mut after: Option<(String, i64)> = None;
    let mut ids = Vec::new();
    let mut totals = Vec::new();
    loop {
        let page: CursorPage<managed_follower::Model, aster_forge_api::StringIdCursor> =
            managed_follower_repo::find_paginated_cursor(
                state.writer_db(),
                limit,
                after.clone(),
                aster_drive::api::pagination::AdminRemoteNodeSortBy::LastProbeAt,
                sort_order,
            )
            .await
            .expect("nullable follower page should load");
        totals.push(page.total);
        ids.extend(page.items.iter().map(|node| node.id));
        let Some(cursor) = page.next_cursor else {
            break;
        };
        after = Some((cursor.value, cursor.id));
    }
    (ids, totals)
}

#[actix_web::test]
async fn nullable_repository_sorts_place_nulls_last_and_page_through_them() {
    let state = common::setup().await;
    seed_nullable_followers(&state).await;

    let (asc_ids, asc_totals) = walk_last_probe_pages(&state, SortOrder::Asc).await;
    assert_eq!(asc_ids, vec![3, 5, 1, 2, 4]);
    assert_eq!(asc_totals, vec![5, 5, 5]);

    let (desc_ids, desc_totals) = walk_last_probe_pages(&state, SortOrder::Desc).await;
    assert_eq!(desc_ids, vec![1, 5, 3, 4, 2]);
    assert_eq!(desc_totals, vec![5, 5, 5]);
}
