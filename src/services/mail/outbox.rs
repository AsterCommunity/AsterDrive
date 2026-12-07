//! 服务模块：`mail::outbox`。

use std::sync::Arc;

use aster_forge_audit::AuditWriter;
use aster_forge_db::transaction::InTransaction;
use aster_forge_mail::{MailOutboxCreate, MailOutboxDelivery, MailOutboxEntry, MailOutboxStore};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::Utc;

use crate::config::mail::MailTemplate;
use crate::config::{RuntimeConfig, mail};
use crate::errors::{AsterError, Result};
use crate::runtime::MailRuntimeState;
use crate::services::{
    mail::audit,
    mail::template::{self, MailTemplatePayload},
};
use aster_forge_mail::{
    DispatchStats, MailOutboxDispatchConfig, MailOutboxRetryPolicy, MailSender,
};

const MAIL_OUTBOX_BATCH_SIZE: u64 = 20;
const MAIL_OUTBOX_MAX_ATTEMPTS: i32 = 6;
const MAIL_OUTBOX_DRAIN_MAX_ROUNDS: usize = 32;
const MAIL_OUTBOX_DISPATCH_CONFIG: MailOutboxDispatchConfig = MailOutboxDispatchConfig::new(
    MAIL_OUTBOX_BATCH_SIZE,
    MAIL_OUTBOX_DRAIN_MAX_ROUNDS,
    MailOutboxRetryPolicy::new(
        MAIL_OUTBOX_MAX_ATTEMPTS,
        aster_forge_mail::DEFAULT_ERROR_MAX_LEN,
    ),
);

/// Persists one mail into the outbox queue for later dispatch, in the caller's transaction.
///
/// The payload is stored as serialized JSON with the template code and a
/// `next_attempt_at` of now, so the regular dispatch pass picks it up on its
/// next run. Validates the recipient address first; sends nothing itself.
/// Each call is one logical mail: its idempotency key is minted here, once.
pub async fn enqueue(
    store: &MailOutboxStore,
    txn: &impl InTransaction,
    to_address: &str,
    to_name: Option<&str>,
    payload: MailTemplatePayload,
) -> Result<MailOutboxEntry> {
    crate::services::auth::local::validate_email(to_address)?;
    let template = payload.template_code();
    let idempotency_key =
        IdempotencyKey::parse(&format!("{}:{}", template.as_str(), uuid::Uuid::now_v7()))?;
    // TODO(AF #394): drop once MailOutboxCreate loses `now` and `next_attempt_at`; the store stamps them.
    let now = Utc::now();
    let outcome = store
        .create_in(
            txn,
            MailOutboxCreate {
                idempotency_key,
                template_code: template.code(),
                to_address: to_address.to_string(),
                to_name: to_name.map(str::to_string),
                payload_json: payload.to_stored()?,
                next_attempt_at: now,
                now,
            },
        )
        .await?;
    Ok(outcome.into_entry())
}

/// Dispatches one batch of due outbox mail through the runtime state.
///
/// Claims up to the configured batch size of `queued` rows whose
/// `next_attempt_at` has passed (plus stale `processing` rows), delivers each
/// via the configured sender, and audits success and failure per row.
pub async fn dispatch_due(state: &impl MailRuntimeState) -> Result<DispatchStats> {
    dispatch_due_with(
        &state.forge_stores().mail_outbox,
        state.audit_writer(),
        state.runtime_config(),
        state.mail_sender(),
    )
    .await
}

/// Dispatches one batch of due outbox mail on explicit dependencies.
///
/// Same semantics as [`dispatch_due`], with the outbox store, audit writer,
/// runtime config and mail sender passed in directly so callers can drive
/// dispatch against a chosen store and sender implementation.
pub async fn dispatch_due_with(
    store: &MailOutboxStore,
    audit_writer: &AuditWriter,
    runtime_config: &Arc<RuntimeConfig>,
    mail_sender: &Arc<dyn MailSender>,
) -> Result<DispatchStats> {
    store
        .dispatch_due(
            &MAIL_OUTBOX_DISPATCH_CONFIG,
            mail_sender,
            |delivery| async move { deliver_one(runtime_config, delivery).await },
            |context, attempt_count, subject| async move {
                audit::log_send_with_writer(
                    audit_writer,
                    runtime_config,
                    audit::MailAuditInput {
                        actor_user_id: 0,
                        ip_address: None,
                        user_agent: None,
                        to_address: &context.to_address,
                        to_name: context.to_name.as_deref(),
                        template_code: context.template_code.as_str(),
                        subject: Some(&subject),
                        outbox_id: Some(context.id),
                        attempt_count: Some(attempt_count),
                        error: None,
                    },
                )
                .await;
            },
            |context, attempt_count, error_message| async move {
                audit::log_delivery_failed_with_writer(
                    audit_writer,
                    runtime_config,
                    audit::MailAuditInput {
                        actor_user_id: 0,
                        ip_address: None,
                        user_agent: None,
                        to_address: &context.to_address,
                        to_name: context.to_name.as_deref(),
                        template_code: context.template_code.as_str(),
                        subject: None,
                        outbox_id: Some(context.id),
                        attempt_count: Some(attempt_count),
                        error: Some(&error_message),
                    },
                )
                .await;
            },
        )
        .await
}

/// Dispatches due outbox mail until the queue is empty.
///
/// Repeats [`dispatch_due`] up to the configured drain round limit, merging
/// the per-round stats; intended for shutdown or maintenance paths that must
/// not leave queued mail behind.
pub async fn drain(state: &impl MailRuntimeState) -> Result<DispatchStats> {
    drain_with(
        &state.forge_stores().mail_outbox,
        state.audit_writer(),
        state.runtime_config(),
        state.mail_sender(),
    )
    .await
}

/// Drains the outbox queue on explicit dependencies.
///
/// Same semantics as [`drain`], with the outbox store, audit writer, runtime
/// config and mail sender passed in directly.
pub async fn drain_with(
    store: &MailOutboxStore,
    audit_writer: &AuditWriter,
    runtime_config: &Arc<RuntimeConfig>,
    mail_sender: &Arc<dyn MailSender>,
) -> Result<DispatchStats> {
    aster_forge_mail::drain_mail_outbox(&MAIL_OUTBOX_DISPATCH_CONFIG, || async move {
        dispatch_due_with(store, audit_writer, runtime_config, mail_sender).await
    })
    .await
}

/// Renders the claimed row and sends it through the delivery, which records the outcome for the
/// dispatcher.
async fn deliver_one(
    runtime_config: &RuntimeConfig,
    delivery: MailOutboxDelivery<MailOutboxEntry>,
) -> Result<()> {
    let row = delivery.row();
    let template = MailTemplate::from_code(&row.template_code).ok_or_else(|| {
        AsterError::internal_error(format!(
            "mail outbox row #{} has a template code Drive does not send: {}",
            row.id,
            row.template_code.as_str()
        ))
    })?;
    let rendered = template::render(runtime_config, template, &row.payload_json)?;
    delivery
        .send(&mail::runtime_mail_settings(runtime_config), rendered)
        .await?;
    Ok(())
}
