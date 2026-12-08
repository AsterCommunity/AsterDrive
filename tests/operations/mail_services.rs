use crate::common;

use std::any::Any;
use std::sync::{Arc, Mutex};

use aster_drive::config::{audit, mail, site_url};
use aster_drive::services::{mail::outbox, mail::sender};
use aster_drive_model::types::AuditAction;
use aster_forge_mail::{MailMessage, MailOutboxStatus, MailSender, RenderedMail};
use async_trait::async_trait;

/// A sender that fails every delivery: with an SMTP refusal of `reply_code`, or, without one, a
/// timeout.
struct FailingMailSender {
    attempts: Mutex<usize>,
    reply_code: Option<u16>,
}

impl FailingMailSender {
    /// Refuses every mail with `reply_code`, as a relay would.
    fn refusing(reply_code: u16) -> Arc<Self> {
        Arc::new(Self {
            attempts: Mutex::new(0),
            reply_code: Some(reply_code),
        })
    }

    /// Times out on every mail.
    fn timing_out() -> Arc<Self> {
        Arc::new(Self {
            attempts: Mutex::new(0),
            reply_code: None,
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
        match self.reply_code {
            Some(code) => Err(aster_forge_mail::MailDeliveryError::Smtp(
                aster_forge_mail::SmtpFailure::refused(code).expect("a refusal reply code"),
            )),
            None => Err(aster_forge_mail::MailDeliveryError::TimedOut {
                timeout: aster_forge_mail::MailSendTimeout::DEFAULT,
            }),
        }
    }

    fn send_timeout(&self) -> aster_forge_mail::MailSendTimeout {
        aster_forge_mail::MailSendTimeout::DEFAULT
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn apply_mail_config(state: &aster_drive::runtime::PrimaryAppState) {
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

/// Queues one registration activation mail the way Drive's flows do, in its own transaction.
async fn enqueue_activation(state: &aster_drive::runtime::PrimaryAppState) -> i64 {
    let txn = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let entry = outbox::enqueue(
        &state.forge_stores.mail_outbox,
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
    .unwrap();
    aster_forge_db::transaction::commit(txn).await.unwrap();
    entry.id
}

/// The audit entries of `state` with every queued one persisted: "no entry" must not hold merely
/// because the writer still buffers it.
async fn persisted_audit_entries(
    state: &aster_drive::runtime::PrimaryAppState,
) -> Vec<aster_forge_audit::AuditLogEntry> {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
    common::audit_entries(&state.forge_stores.audit_logs, None).await
}

async fn latest_mail_audit_entry(
    state: &aster_drive::runtime::PrimaryAppState,
    action: AuditAction,
) -> aster_forge_audit::AuditLogEntry {
    persisted_audit_entries(state)
        .await
        .into_iter()
        .filter(|entry| entry.action == AsRef::<str>::as_ref(&(action)))
        .max_by_key(|entry| entry.id)
        .expect("mail audit entry should exist")
}

async fn mail_audit_count(
    state: &aster_drive::runtime::PrimaryAppState,
    action: AuditAction,
) -> u64 {
    persisted_audit_entries(state)
        .await
        .into_iter()
        .filter(|entry| entry.action == AsRef::<str>::as_ref(&(action)))
        .count() as u64
}

#[tokio::test]
async fn test_memory_sender_records_messages_and_send_rendered_uses_runtime_from_fields() {
    let state = common::setup().await;
    apply_mail_config(&state);
    let sender = aster_forge_mail::memory_sender();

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

    let memory = aster_forge_mail::memory_sender_ref(&sender).unwrap();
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
    let state = common::setup().await;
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

    let memory = aster_forge_mail::memory_sender_ref(&state.mail_sender).unwrap();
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
    let state = common::setup().await;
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
async fn test_mail_outbox_dispatch_sends_enqueued_mail_and_audits_the_send() {
    let state = common::setup().await;
    apply_mail_config(&state);
    let outbox_id = enqueue_activation(&state).await;

    let stats = outbox::dispatch_due(&state).await.unwrap();

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        state.forge_stores.mail_outbox.count_active().await.unwrap(),
        0
    );

    let memory = aster_forge_mail::memory_sender_ref(&state.mail_sender).unwrap();
    let message = memory.last_message().unwrap();
    assert_eq!(message.to.address, "user@example.com");
    assert_eq!(message.to.display_name.as_deref(), Some("User"));
    assert!(message.text_body.contains("alice"));
    assert!(message.text_body.contains("https://drive.example.com"));

    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailSend).await;
    assert_eq!(audit_entry.user_id, 0);
    assert_eq!(audit_entry.entity_type, "mail");
    assert_eq!(audit_entry.entity_id, Some(outbox_id));
    assert_eq!(audit_entry.entity_name.as_deref(), Some("mail"));
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "user@example.com");
    assert_eq!(details["template_code"], "register_activation");
    assert_eq!(details["to_name"], "User");
    assert_eq!(details["outbox_id"], outbox_id);
    assert_eq!(details["attempt_count"], 1);
}

#[tokio::test]
async fn test_mail_outbox_transient_failure_is_retried_without_audit() {
    let state = common::setup().await;
    apply_mail_config(&state);
    enqueue_activation(&state).await;
    let failing = FailingMailSender::timing_out();
    let sender: Arc<dyn MailSender> = failing.clone();

    let stats = outbox::dispatch_due_with(
        &state.forge_stores.mail_outbox,
        &state.audit_writer,
        &state.runtime_config,
        &sender,
    )
    .await
    .unwrap();

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(failing.attempts(), 1);
    assert_eq!(
        state.forge_stores.mail_outbox.count_active().await.unwrap(),
        1
    );
    assert_eq!(
        mail_audit_count(&state, AuditAction::MailDeliveryFailed).await,
        0
    );
    assert_eq!(mail_audit_count(&state, AuditAction::MailSend).await, 0);
}

#[tokio::test]
async fn test_mail_outbox_dispatch_respects_mail_audit_action_scope() {
    let state = common::setup().await;
    apply_mail_config(&state);
    state.runtime_config.apply(common::system_config_model(
        audit::AUDIT_LOG_RECORDED_ACTIONS_KEY,
        r#"["mail_delivery_failed"]"#,
    ));
    enqueue_activation(&state).await;

    let stats = outbox::dispatch_due(&state).await.unwrap();

    assert_eq!(stats.sent, 1);
    assert_eq!(mail_audit_count(&state, AuditAction::MailSend).await, 0);
}

#[tokio::test]
async fn test_mail_outbox_permanent_failure_fails_the_mail_and_audits_it() {
    let state = common::setup().await;
    apply_mail_config(&state);
    let outbox_id = enqueue_activation(&state).await;
    let failing = FailingMailSender::refusing(550);
    let sender: Arc<dyn MailSender> = failing.clone();

    let stats = outbox::dispatch_due_with(
        &state.forge_stores.mail_outbox,
        &state.audit_writer,
        &state.runtime_config,
        &sender,
    )
    .await
    .unwrap();

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.failed, 1);
    assert_eq!(failing.attempts(), 1);
    assert_eq!(
        state.forge_stores.mail_outbox.count_active().await.unwrap(),
        0
    );

    let audit_entry = latest_mail_audit_entry(&state, AuditAction::MailDeliveryFailed).await;
    assert_eq!(audit_entry.user_id, 0);
    assert_eq!(audit_entry.entity_type, "mail");
    assert_eq!(audit_entry.entity_id, Some(outbox_id));
    let details: serde_json::Value =
        serde_json::from_str(audit_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "user@example.com");
    assert_eq!(details["template_code"], "register_activation");
    assert_eq!(details["attempt_count"], 1);
    // A fixed description of the refusal, never the server's reply text.
    assert_eq!(
        details["error"],
        "the SMTP server refused the mail permanently (reply 550)"
    );
}

/// A permanent refusal (a misconfigured relay's 550 or 553) fails the mail on its first attempt;
/// a transient refusal (4yz) and a refused login (535, fixable by the operator) are retried.
#[tokio::test]
async fn test_mail_outbox_smtp_refusals_fail_permanent_replies_at_once_and_retry_the_rest() {
    for (reply_code, permanent) in [
        (550, true),
        (553, true),
        (451, false),
        (421, false),
        (535, false),
    ] {
        let state = common::setup().await;
        apply_mail_config(&state);
        enqueue_activation(&state).await;
        let failing = FailingMailSender::refusing(reply_code);
        let sender: Arc<dyn MailSender> = failing.clone();

        let stats = outbox::dispatch_due_with(
            &state.forge_stores.mail_outbox,
            &state.audit_writer,
            &state.runtime_config,
            &sender,
        )
        .await
        .unwrap();

        assert_eq!(stats.claimed, 1, "{reply_code}");
        assert_eq!(failing.attempts(), 1, "{reply_code}");
        assert_eq!(stats.failed, usize::from(permanent), "{reply_code}");
        assert_eq!(stats.retried, usize::from(!permanent), "{reply_code}");
        assert_eq!(
            state.forge_stores.mail_outbox.count_active().await.unwrap(),
            u64::from(!permanent),
            "{reply_code}"
        );
        assert_eq!(
            mail_audit_count(
                &state.forge_stores.audit_logs,
                AuditAction::MailDeliveryFailed
            )
            .await,
            u64::from(permanent),
            "{reply_code}"
        );
    }
}

#[tokio::test]
async fn test_mail_outbox_undeliverable_rows_are_retried_without_sending() {
    // A payload Drive cannot decode, and a template code Drive no longer sends: Drive refuses to
    // render either, so the row is retried and nothing is sent.
    for (template_code, payload) in [
        (
            aster_forge_mail::MailTemplateCode::new("register_activation"),
            "{not json".to_owned(),
        ),
        (
            aster_forge_mail::MailTemplateCode::new("retired_template"),
            aster_drive::services::mail::template::MailTemplatePayload::register_activation(
                "alice",
                "token-123",
                "AsterDrive",
            )
            .to_stored()
            .unwrap()
            .as_ref()
            .to_owned(),
        ),
    ] {
        let state = common::setup().await;
        apply_mail_config(&state);
        let txn = aster_forge_db::transaction::begin(state.writer_db())
            .await
            .unwrap();
        let outcome = state
            .forge_stores
            .mail_outbox
            .create_in(
                &txn,
                aster_forge_mail::MailOutboxCreate {
                    idempotency_key: common::audit_key(),
                    template_code,
                    to_address: "user@example.com".to_string(),
                    to_name: None,
                    payload_json: aster_forge_mail::StoredMailPayload::from(payload),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            aster_forge_mail::MailOutboxCreateOutcome::Created(_)
        ));
        aster_forge_db::transaction::commit(txn).await.unwrap();

        let stats = outbox::dispatch_due(&state).await.unwrap();

        assert_eq!(stats.claimed, 1);
        assert_eq!(stats.retried, 1);
        assert_eq!(stats.sent, 0);
        assert!(
            aster_forge_mail::memory_sender_ref(&state.mail_sender)
                .unwrap()
                .messages()
                .is_empty()
        );
        assert_eq!(
            state.forge_stores.mail_outbox.count_active().await.unwrap(),
            1
        );
    }
}

#[tokio::test]
async fn test_mail_outbox_sent_and_failed_statuses_are_terminal() {
    assert!(MailOutboxStatus::Sent.is_terminal());
    assert!(MailOutboxStatus::Failed.is_terminal());
    assert!(!MailOutboxStatus::Pending.is_terminal());
    assert!(!MailOutboxStatus::Retry.is_terminal());
    assert!(!MailOutboxStatus::Processing.is_terminal());
}
