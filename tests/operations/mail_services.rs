#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use std::sync::{Arc, Mutex};

use aster_drive::config::{audit, mail, site_url};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::mail::outbox;
use aster_drive::services::mail::sender;
use aster_drive::services::mail::template::{MailTemplate, MailTemplatePayload};
use aster_drive::services::ops::audit as ops_audit;
use aster_drive_model::types::AuditAction;
use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{
    AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogSortKey,
};
use aster_forge_db::transaction;
use aster_forge_mail::{
    DispatchStats, MailDeliveryError, MailMessage, MailOutboxCreate, MailOutboxStatus,
    MailOutboxWake, MailSendTimeout, MailSender, MailSupersede, RenderedMail, SmtpFailure,
    StoredMailPayload,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sea_orm::ConnectionTrait;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};

/// A sender that fails every delivery with one chosen typed failure.
struct FailingMailSender {
    attempts: Mutex<usize>,
    failure: MailDeliveryError,
}

impl FailingMailSender {
    fn transient() -> Arc<Self> {
        Self::failing(MailDeliveryError::Smtp(
            SmtpFailure::refused(450).expect("a 4yz reply"),
        ))
    }

    fn permanent() -> Arc<Self> {
        Self::failing(MailDeliveryError::Smtp(
            SmtpFailure::refused(550).expect("a 5yz reply"),
        ))
    }

    fn failing(failure: MailDeliveryError) -> Arc<Self> {
        Arc::new(Self {
            attempts: Mutex::new(0),
            failure,
        })
    }

    fn attempts(&self) -> usize {
        *self.attempts.lock().expect("attempt counter lock")
    }
}

#[async_trait]
impl MailSender for FailingMailSender {
    async fn send(&self, _message: MailMessage) -> aster_forge_mail::MailSendResult<()> {
        *self.attempts.lock().expect("attempt counter lock") += 1;
        Err(self.failure.clone())
    }

    fn send_timeout(&self) -> MailSendTimeout {
        MailSendTimeout::DEFAULT
    }
}

fn apply_mail_config(state: &PrimaryAppState) {
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_NAME_KEY,
        "Aster Test",
    ));
    state.runtime_config.apply(common::system_config_model(
        site_url::PUBLIC_SITE_URL_KEY,
        r#"["https://drive.example.com"]"#,
    ));
}

fn activation_payload() -> StoredMailPayload {
    MailTemplatePayload::register_activation("alice", "token-123", "AsterDrive")
        .to_stored()
        .expect("activation template payload should serialize")
}

fn mail_outbox_request(payload: StoredMailPayload) -> MailOutboxCreate {
    MailOutboxCreate {
        idempotency_key: format!("mail-test-{}", uuid::Uuid::new_v4()),
        template_code: MailTemplate::RegisterActivation.code(),
        to_address: "user@example.com".to_string(),
        to_name: Some("User".to_string()),
        payload_json: payload,
        supersede: MailSupersede::Never,
    }
}

/// Enqueues a row through the product's enqueue helper (address validation included).
async fn enqueue_product_mail(state: &PrimaryAppState, payload: StoredMailPayload) -> i64 {
    let wake = MailOutboxWake::new(state.mail_outbox().wakeup().clone());
    transaction::with_transaction_effects(state.writer_db(), wake, async |txn, wake| {
        outbox::enqueue(state, txn, mail_outbox_request(payload), wake).await
    })
    .await
    .expect("product mail enqueue should commit")
    .into_entry()
    .id
}

/// Enqueues a row straight through the Forge store, bypassing product validation.
async fn store_outbox_row(state: &PrimaryAppState, request: MailOutboxCreate) -> i64 {
    let wake = MailOutboxWake::new(state.mail_outbox().wakeup().clone());
    transaction::with_transaction_effects(state.writer_db(), wake, async |txn, wake| {
        state
            .mail_outbox_store()
            .create_in(txn, request, wake)
            .await
            .map_err(|error| aster_drive::errors::AsterError::database_operation(error.to_string()))
            .map(|outcome| outcome.into_entry().id)
    })
    .await
    .expect("outbox store create should commit")
}

/// The MailOutbox serialization of the runtime handler over an explicit sender:
/// the product's runtime config, audit writer and outbox store, as startup builds them.
fn mail_outbox_with(state: &PrimaryAppState, sender: Arc<dyn MailSender>) -> outbox::MailOutbox {
    outbox::mail_outbox(
        state.mail_outbox_store().clone(),
        outbox::OutboxMailHandler::new(outbox::OutboxMailHandlerParts {
            runtime_config: state.runtime_config.clone(),
            mail_sender: sender,
            audit_writer: state.audit_writer.clone(),
        }),
    )
}

async fn dispatch_outbox(state: &PrimaryAppState) -> DispatchStats {
    state
        .mail_outbox()
        .dispatch_pass()
        .await
        .expect("mail outbox dispatch pass should succeed")
}

async fn outbox_row(state: &PrimaryAppState, id: i64) -> aster_forge_mail::MailOutboxEntry {
    state
        .mail_outbox_store()
        .find(id)
        .await
        .expect("mail outbox lookup should succeed")
        .expect("mail outbox row should exist")
}

/// Moves a row to Processing with an explicit claim window, as a dispatcher
/// which never finished its pass leaves it.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk query update (`sea_orm::sea_query::Query::update`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn mark_outbox_processing(
    state: &PrimaryAppState,
    row_id: i64,
    started_at: DateTime<Utc>,
    claim_stale_at: DateTime<Utc>,
) {
    let query = Query::update()
        .table(Alias::new("aster_forge_mail_outbox"))
        .value(Alias::new("status"), "processing")
        .value(Alias::new("processing_started_at"), started_at)
        .value(Alias::new("claim_stale_at"), claim_stale_at)
        .and_where(Expr::col(Alias::new("id")).eq(row_id))
        .to_owned();
    state
        .writer_db()
        .execute(&query)
        .await
        .expect("outbox processing fixture update should succeed");
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk query update (`sea_orm::sea_query::Query::update`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn set_outbox_attempt_count(state: &PrimaryAppState, row_id: i64, attempt_count: i32) {
    let query = Query::update()
        .table(Alias::new("aster_forge_mail_outbox"))
        .value(Alias::new("attempt_count"), attempt_count)
        .and_where(Expr::col(Alias::new("id")).eq(row_id))
        .to_owned();
    state
        .writer_db()
        .execute(&query)
        .await
        .expect("outbox attempt count fixture update should succeed");
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk query update (`sea_orm::sea_query::Query::update`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn make_outbox_due(state: &PrimaryAppState, row_id: i64) {
    let due = Utc::now() - Duration::seconds(1);
    let query = Query::update()
        .table(Alias::new("aster_forge_mail_outbox"))
        .value(Alias::new("next_attempt_at"), due)
        .and_where(Expr::col(Alias::new("id")).eq(row_id))
        .to_owned();
    state
        .writer_db()
        .execute(&query)
        .await
        .expect("outbox due fixture update should succeed");
}

async fn mail_audit_entries(state: &PrimaryAppState, action: AuditAction) -> Vec<AuditLogEntry> {
    ops_audit::flush(state).await.unwrap();
    let action_name = action.as_str();
    state
        .audit_store()
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                action: Some(action_name),
                ..Default::default()
            },
            order: AuditLogOrder {
                key: AuditLogSortKey::Id,
                direction: SortOrder::Desc,
            },
            limit: PageLimit::new(10, 200),
            cursor: None,
        })
        .await
        .expect("mail audit lookup should succeed")
        .items
}

async fn latest_mail_audit_entry(state: &PrimaryAppState, action: AuditAction) -> AuditLogEntry {
    mail_audit_entries(state, action)
        .await
        .into_iter()
        .next()
        .expect("mail audit entry should exist")
}

async fn mail_audit_count(state: &PrimaryAppState, action: AuditAction) -> u64 {
    ops_audit::flush(state).await.unwrap();
    let action_name = action.as_str();
    state
        .audit_store()
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                action: Some(action_name),
                ..Default::default()
            },
            order: AuditLogOrder {
                key: AuditLogSortKey::Id,
                direction: SortOrder::Desc,
            },
            limit: PageLimit::new(10, 200),
            cursor: None,
        })
        .await
        .expect("mail audit count should succeed")
        .total
}

#[tokio::test]
async fn test_outbox_rows_created_outside_the_product_validation_never_leak_addresses() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    for attempt in [0_i32, 5_i32] {
        let mut request = mail_outbox_request(activation_payload());
        request.to_address = "legacy\r\nforged@example.com".to_string();
        let row_id = store_outbox_row(&state, request).await;
        if attempt > 0 {
            set_outbox_attempt_count(&state, row_id, attempt).await;
        }
        let sender: Arc<dyn MailSender> = FailingMailSender::permanent();
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let stats = logs
            .capture_future(mail_outbox_with(&state, sender).dispatch_pass())
            .await
            .expect("outbox dispatch pass should succeed");
        assert_eq!(stats.failed, 1);
        let text = logs.text();
        assert!(!text.contains("forged@example.com"), "{text}");
        assert!(!text.contains("legacy\r\nforged"), "{text}");
        let stored = outbox_row(&state, row_id).await;
        assert_eq!(stored.status, MailOutboxStatus::Failed);
        let error = stored
            .last_error
            .as_deref()
            .expect("failure should store error");
        assert_eq!(
            error,
            "the SMTP server refused the mail permanently (reply 550)"
        );
        assert!(!error.contains("forged"));
    }
}

#[tokio::test]
async fn test_outbox_rejects_invalid_idempotency_key_without_queueing() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    let mut request = mail_outbox_request(activation_payload());
    request.idempotency_key = "contains a space".to_string();
    let wake = MailOutboxWake::new(state.mail_outbox().wakeup().clone());
    let error =
        transaction::with_transaction_effects(state.writer_db(), wake, async |txn, wake| {
            outbox::enqueue(&state, txn, request, wake).await
        })
        .await
        .expect_err("a key with a space must be refused before writing");
    assert_eq!(error.code(), "E004");
    assert_eq!(
        state
            .mail_outbox_store()
            .count_active()
            .await
            .expect("active outbox count should succeed"),
        0
    );
}

#[tokio::test]
async fn test_memory_sender_records_messages_and_send_rendered_uses_runtime_from_fields() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let mailbox = aster_forge_mail::testing::MemoryMailSender::default();
    let sender = mailbox.sender();

    sender::send_rendered_with(
        &state.runtime_config,
        &sender,
        aster_forge_mail::MailRecipient {
            address: "target@example.com".to_string(),
            display_name: Some("Target User".to_string()),
        },
        RenderedMail {
            subject: "Subject".to_string(),
            text_body: "plain".to_string(),
            html_body: "<p>plain</p>".to_string(),
        },
    )
    .await
    .unwrap();

    let memory = &mailbox;
    let messages = memory.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(memory.last_message(), messages.last().cloned());
    assert_eq!(messages[0].from.address, "noreply@example.com");
    assert_eq!(messages[0].from.display_name.as_deref(), Some("Aster Test"));
    assert_eq!(messages[0].to.address, "target@example.com");
    assert_eq!(messages[0].to.display_name.as_deref(), Some("Target User"));
    assert_eq!(messages[0].subject, "Subject");
}

#[tokio::test]
async fn test_send_rendered_state_wrapper_and_test_email_include_site_context() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);

    sender::send_rendered(
        &state,
        aster_forge_mail::MailRecipient {
            address: "first@example.com".to_string(),
            display_name: None,
        },
        RenderedMail {
            subject: "Wrapped".to_string(),
            text_body: "wrapped body".to_string(),
            html_body: "<p>wrapped body</p>".to_string(),
        },
    )
    .await
    .unwrap();
    sender::send_test_email(&state, "ops@example.com", Some("tester"))
        .await
        .unwrap();

    let memory = &mailbox;
    let messages = memory.messages();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].subject, "Wrapped");
    assert_eq!(messages[1].to.address, "ops@example.com");
    assert_eq!(messages[1].subject, "AsterDrive SMTP test");
    assert!(messages[1].text_body.contains("Triggered by: tester"));
    assert!(messages[1].text_body.contains("https://drive.example.com"));
    assert!(
        messages[1]
            .html_body
            .contains("<strong>Triggered by:</strong> tester")
    );
}

#[tokio::test]
async fn test_runtime_sender_rejects_missing_and_partial_smtp_configuration_before_network_io() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    let sender = sender::runtime_sender(state.runtime_config.clone());
    let message = MailMessage {
        from: aster_forge_mail::MailRecipient {
            address: "noreply@example.com".to_string(),
            display_name: None,
        },
        to: aster_forge_mail::MailRecipient {
            address: "target@example.com".to_string(),
            display_name: None,
        },
        subject: "Subject".to_string(),
        text_body: "text".to_string(),
        html_body: "<p>text</p>".to_string(),
        idempotency_key: None,
    };

    let error = sender.send(message.clone()).await.unwrap_err();
    assert!(matches!(
        error,
        aster_forge_mail::MailDeliveryError::NotConfigured(
            aster_forge_mail::MailSettingsProblem::Missing
        )
    ));

    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_USERNAME_KEY,
        "user",
    ));
    let error = sender.send(message).await.unwrap_err();
    assert!(matches!(
        error,
        aster_forge_mail::MailDeliveryError::NotConfigured(
            aster_forge_mail::MailSettingsProblem::PartialCredentials
        )
    ));
}

#[tokio::test]
async fn test_mail_outbox_dispatch_sends_due_message_and_clears_payload() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 0);
    let stored = outbox_row(&state, row_id).await;
    assert_eq!(stored.status, MailOutboxStatus::Sent);
    assert_eq!(
        stored.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    assert!(stored.sent_at.is_some());

    let memory = &mailbox;
    let message = memory.last_message().unwrap();
    assert_eq!(message.to.address, "user@example.com");
    assert_eq!(message.to.display_name.as_deref(), Some("User"));
    assert!(message.text_body.contains("alice"));
    assert!(message.text_body.contains("https://drive.example.com"));

    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailSend).await;
    assert_eq!(audit_entry.user_id, 0);
    assert_eq!(audit_entry.entity_type, "mail");
    assert_eq!(audit_entry.entity_id, Some(row_id));
    assert_eq!(audit_entry.entity_name.as_deref(), Some("mail"));
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "user@example.com");
    assert_eq!(details["template_code"], "register_activation");
    assert_eq!(details["to_name"], "User");
    assert_eq!(details["outbox_id"], row_id);
    assert_eq!(details["attempt_count"], 1);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_mail_outbox_dispatch_skips_future_retry_rows() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    let failing: Arc<dyn MailSender> = FailingMailSender::transient();
    let first = mail_outbox_with(&state, failing)
        .dispatch_pass()
        .await
        .unwrap();
    assert_eq!(first.retried, 1);
    let stored = outbox_row(&state, row_id).await;
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert!(stored.next_attempt_at > Utc::now());

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.claimed, 0);
    assert_eq!(stats.sent, 0);
    assert!(mailbox.messages().is_empty());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_mail_outbox_dispatch_retries_failed_delivery_with_safe_error_text() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    let failing = FailingMailSender::transient();
    let sender: Arc<dyn MailSender> = failing.clone();

    let stats = mail_outbox_with(&state, sender)
        .dispatch_pass()
        .await
        .unwrap();

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(failing.attempts(), 1);
    let stored = outbox_row(&state, row_id).await;
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(stored.attempt_count, 1);
    assert!(stored.next_attempt_at > Utc::now());
    assert_eq!(
        stored.last_error.as_deref(),
        Some("the SMTP server refused the mail temporarily (reply 450)")
    );
    assert_eq!(
        mail_audit_count(&state, AuditAction::MailDeliveryFailed).await,
        0
    );
    assert_eq!(mail_audit_count(&state, AuditAction::MailSend).await, 0);
}

#[tokio::test]
async fn test_mail_outbox_dispatch_success_after_retries_records_current_attempt() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    for attempt in 1..=2 {
        let failing: Arc<dyn MailSender> = FailingMailSender::transient();
        let stats = mail_outbox_with(&state, failing)
            .dispatch_pass()
            .await
            .unwrap();
        assert_eq!(stats.retried, 1, "attempt {attempt}");
        assert_eq!(outbox_row(&state, row_id).await.attempt_count, attempt);
        make_outbox_due(&state, row_id).await;
    }

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.sent, 1);
    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailSend).await;
    assert_eq!(audit_entry.entity_id, Some(row_id));
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["attempt_count"], 3);
}

#[tokio::test]
async fn test_mail_outbox_dispatch_respects_mail_audit_action_scope() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    state.runtime_config.apply(common::system_config_model(
        audit::AUDIT_LOG_RECORDED_ACTIONS_KEY,
        r#"["mail_delivery_failed"]"#,
    ));
    enqueue_product_mail(&state, activation_payload()).await;

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.sent, 1);
    assert_eq!(mail_audit_count(&state, AuditAction::MailSend).await, 0);
}

#[tokio::test]
async fn test_mail_outbox_dispatch_marks_final_failure_and_clears_payload() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    set_outbox_attempt_count(&state, row_id, 5).await;
    let failing = FailingMailSender::transient();
    let sender: Arc<dyn MailSender> = failing.clone();

    let stats = mail_outbox_with(&state, sender)
        .dispatch_pass()
        .await
        .unwrap();

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(failing.attempts(), 1);
    let stored = outbox_row(&state, row_id).await;
    assert_eq!(stored.status, MailOutboxStatus::Failed);
    assert_eq!(stored.attempt_count, 6);
    assert_eq!(
        stored.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    let expected_error = "the SMTP server refused the mail temporarily (reply 450)";
    assert_eq!(stored.last_error.as_deref(), Some(expected_error));

    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailDeliveryFailed).await;
    assert_eq!(audit_entry.user_id, 0);
    assert_eq!(audit_entry.entity_type, "mail");
    assert_eq!(audit_entry.entity_id, Some(row_id));
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "user@example.com");
    assert_eq!(details["template_code"], "register_activation");
    assert_eq!(details["attempt_count"], 6);
    assert_eq!(details["error"], expected_error);
}

#[tokio::test]
async fn test_mail_outbox_final_failure_audit_error_matches_stored_safe_text() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    set_outbox_attempt_count(&state, row_id, 5).await;
    let failing = FailingMailSender::transient();
    let sender: Arc<dyn MailSender> = failing;

    let stats = mail_outbox_with(&state, sender)
        .dispatch_pass()
        .await
        .unwrap();

    assert_eq!(stats.failed, 1);
    let stored = outbox_row(&state, row_id).await;
    let stored_error = stored
        .last_error
        .as_deref()
        .expect("final failure should store its error");
    assert_eq!(
        stored_error,
        "the SMTP server refused the mail temporarily (reply 450)"
    );
    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailDeliveryFailed).await;
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["error"], stored_error);
    assert!(
        details["error"].as_str().unwrap().chars().count()
            <= aster_forge_mail::DEFAULT_ERROR_MAX_LEN
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_mail_outbox_dispatch_reclaims_stale_processing_rows_and_drain_merges_stats() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let stale = enqueue_product_mail(&state, activation_payload()).await;
    let pending = enqueue_product_mail(&state, activation_payload()).await;
    let now = Utc::now();
    mark_outbox_processing(
        &state,
        stale,
        now - Duration::seconds(120),
        now - Duration::seconds(1),
    )
    .await;

    let mut stats = DispatchStats::default();
    for _ in 0..8 {
        stats.merge(dispatch_outbox(&state).await);
        if state
            .mail_outbox_store()
            .count_active()
            .await
            .expect("mail outbox active count should succeed")
            == 0
        {
            break;
        }
    }

    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.sent, 2);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        outbox_row(&state, stale).await.status,
        MailOutboxStatus::Sent
    );
    assert_eq!(
        outbox_row(&state, pending).await.status,
        MailOutboxStatus::Sent
    );
    assert_eq!(mailbox.messages().len(), 2);
    assert_eq!(
        state
            .mail_outbox_store()
            .count_active()
            .await
            .expect("mail outbox active count should succeed"),
        0
    );
}

#[tokio::test]
async fn test_mail_outbox_dispatch_invalid_payload_schedules_retry_without_sending() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id =
        enqueue_product_mail(&state, StoredMailPayload("{\"bad\":true}".to_string())).await;

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 1);
    assert!(mailbox.messages().is_empty());
    let stored = outbox_row(&state, row_id).await;
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(
        stored.last_error.as_deref(),
        Some("mail outbox delivery returned without sending the mail")
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_mail_outbox_dispatch_does_not_reclaim_fresh_processing_rows() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    apply_mail_config(&state);
    let row_id = enqueue_product_mail(&state, activation_payload()).await;
    let now = Utc::now();
    mark_outbox_processing(&state, row_id, now, now + Duration::minutes(5)).await;

    let stats = dispatch_outbox(&state).await;

    assert_eq!(stats.claimed, 0);
    assert!(mailbox.messages().is_empty());
}

#[tokio::test]
async fn test_mail_outbox_sent_and_failed_statuses_are_terminal() {
    assert!(MailOutboxStatus::Sent.is_terminal());
    assert!(MailOutboxStatus::Failed.is_terminal());
    assert!(!MailOutboxStatus::Pending.is_terminal());
    assert!(!MailOutboxStatus::Retry.is_terminal());
    assert!(!MailOutboxStatus::Processing.is_terminal());
}
