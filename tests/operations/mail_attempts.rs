//! Drive's mail outbox attempt budget: a mail that keeps failing transiently is retried until
//! its sixth attempt, which fails it and records the failure.

use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

use std::any::Any;
use std::sync::Arc;

use aster_drive::config::{mail, site_url};
use aster_drive::services::mail::outbox;
use aster_drive_model::types::AuditAction;
use aster_forge_mail::{MailMessage, MailOutboxStatus, MailSender};

/// Every delivery times out: a transient failure the outbox retries.
struct TimingOutSender;

#[async_trait::async_trait]
impl MailSender for TimingOutSender {
    async fn send(&self, _message: MailMessage) -> aster_forge_mail::MailSendResult<()> {
        Err(aster_forge_mail::MailDeliveryError::TimedOut {
            timeout: aster_forge_mail::MailSendTimeout::DEFAULT,
        })
    }

    fn send_timeout(&self) -> aster_forge_mail::MailSendTimeout {
        aster_forge_mail::MailSendTimeout::DEFAULT
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[tokio::test]
async fn test_mail_outbox_fails_a_mail_on_its_sixth_transient_failure() {
    let state = common::setup().await;
    for (key, value) in [
        (mail::MAIL_FROM_ADDRESS_KEY, "noreply@example.com"),
        (mail::MAIL_FROM_NAME_KEY, "Aster Test"),
        (
            site_url::PUBLIC_SITE_URL_KEY,
            r#"["https://drive.example.com"]"#,
        ),
    ] {
        state
            .runtime_config
            .apply(common::system_config_model(key, value));
    }
    // The outbox store on a clock the test moves past each retry delay.
    let clock = aster_forge_utils::time::ManualClock::new(SystemClock.now());
    let ready = aster_forge_db::schema::SchemaPreflight::new(state.writer_db())
        .require::<aster_forge_mail::MailOutboxStore>()
        .run()
        .await
        .expect("the mail outbox schema should be migrated")
        .with_clock(aster_forge_db::clock::Clock::new(Arc::new(clock.clone())));
    let store = {
        use aster_forge_db::schema::ForgeStore as _;
        aster_forge_mail::MailOutboxStore::connect_with(
            &ready,
            aster_forge_utils::id::RuntimeId::generate(),
        )
        .expect("the mail outbox store should connect")
    };
    let txn = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let outbox_id = outbox::enqueue(
        &store,
        &txn,
        "user@example.com",
        Some("User"),
        aster_drive::services::mail::template::MailTemplatePayload::register_activation(
            "alice",
            "token-123",
            "AsterDrive",
        ),
    )
    .await
    .unwrap()
    .id;
    aster_forge_db::transaction::commit(txn).await.unwrap();
    let sender: Arc<dyn MailSender> = Arc::new(TimingOutSender);
    // The writer buffers: flush it, or "no entry" would hold for an entry still queued.
    let failures = || async {
        aster_drive::services::ops::audit::flush(&state)
            .await
            .unwrap();
        common::audit_entries(
            &state.forge_stores.audit_logs,
            Some(AuditAction::MailDeliveryFailed),
        )
        .await
    };

    for attempt in 1..=6 {
        clock.advance(chrono::TimeDelta::days(1));
        let stats =
            outbox::dispatch_due_with(&store, &state.audit_writer, &state.runtime_config, &sender)
                .await
                .unwrap();
        assert_eq!(stats.claimed, 1, "attempt {attempt} should claim the mail");
        let entry = store.find(outbox_id).await.unwrap().unwrap();
        assert_eq!(entry.attempt_count, attempt);
        if attempt < 6 {
            assert_eq!(entry.status, MailOutboxStatus::Retry, "attempt {attempt}");
            assert!(
                failures().await.is_empty(),
                "attempt {attempt} must not audit"
            );
        } else {
            assert_eq!(entry.status, MailOutboxStatus::Failed);
            assert_eq!(stats.failed, 1);
        }
    }

    let audited = failures().await;
    assert_eq!(audited.len(), 1);
    let details: serde_json::Value =
        serde_json::from_str(audited[0].details.as_deref().unwrap()).unwrap();
    assert_eq!(details["attempt_count"], 6);
    assert_eq!(audited[0].entity_id, Some(outbox_id));
}
