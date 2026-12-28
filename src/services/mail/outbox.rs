//! The mail outbox: the product's side of Forge's outbox dispatcher.
//!
//! Forge's account flows queue their mail through the outbox store inside the transaction;
//! direct callers compose a [`MailOutboxCreate`] and pass the transaction's
//! [`MailOutboxWake`], which notifies the dispatcher at the commit boundary. Forge's
//! [`MailOutboxConsumer`] claims due rows and hands each to [`OutboxMailHandler`], which
//! renders the template, sends it, and records the sent and failed audits.

use std::sync::Arc;
use std::time::Duration;

use aster_forge_audit::AuditWriter;
use aster_forge_db::transaction::InTransaction;
use aster_forge_mail::{
    MailOutboxConsumer, MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxDelivery,
    MailOutboxDispatchConfig, MailOutboxDispatchConfigError, MailOutboxDispatchContext,
    MailOutboxEntry, MailOutboxHandler, MailOutboxRetryPolicy, MailOutboxRetryPolicyError,
    MailOutboxStore, MailOutboxStoreError, MailOutboxWake, MailSender,
};

use super::audit as mail_audit;
use super::{sender, template};
use crate::config::RuntimeConfig;
use crate::config::mail;
use crate::errors::{AsterError, Result};
use crate::runtime::MailRuntimeState;
use crate::services::ops::audit::AuditAction;

const MAIL_OUTBOX_BATCH_SIZE: u64 = 20;
const MAIL_OUTBOX_MAX_ATTEMPTS: i32 = 6;
const MAIL_OUTBOX_DRAIN_MAX_ROUNDS: usize = 32;

/// The outbox's dispatch rules: 20 rows a pass, 32 passes at most when draining at shutdown,
/// and 6 attempts before a mail fails for good.
pub const MAIL_OUTBOX_DISPATCH_CONFIG: MailOutboxDispatchConfig = {
    let retry = match MailOutboxRetryPolicy::new(
        MAIL_OUTBOX_MAX_ATTEMPTS,
        aster_forge_mail::DEFAULT_ERROR_MAX_LEN,
    ) {
        Ok(policy) => policy,
        Err(MailOutboxRetryPolicyError::NoAttempts) => {
            panic!("MAIL_OUTBOX_MAX_ATTEMPTS must allow at least one delivery attempt")
        }
        Err(MailOutboxRetryPolicyError::NoErrorLength) => {
            panic!("DEFAULT_ERROR_MAX_LEN must retain delivery errors")
        }
    };
    match MailOutboxDispatchConfig::new(MAIL_OUTBOX_BATCH_SIZE, MAIL_OUTBOX_DRAIN_MAX_ROUNDS, retry)
    {
        Ok(config) => config,
        Err(MailOutboxDispatchConfigError::ZeroBatchSize) => {
            panic!("MAIL_OUTBOX_BATCH_SIZE must be positive")
        }
        Err(MailOutboxDispatchConfigError::ZeroDrainRounds) => {
            panic!("MAIL_OUTBOX_DRAIN_MAX_ROUNDS must be positive")
        }
        Err(MailOutboxDispatchConfigError::MarkSentRetriesTooLong { .. }) => {
            panic!("mail outbox retry delays exceed the takeover budget")
        }
    }
};

/// The product's mail outbox dispatcher.
pub type MailOutbox = MailOutboxConsumer<OutboxMailHandler>;

/// The product's mail outbox dispatcher over `store`, delivering through `handler`.
pub fn mail_outbox(store: MailOutboxStore, handler: OutboxMailHandler) -> MailOutbox {
    MailOutboxConsumer::new(store, MAIL_OUTBOX_DISPATCH_CONFIG, handler)
}

/// Persists one mail into the outbox queue for later dispatch, once per idempotency key.
///
/// Validates the recipient address first and runs inside the caller's transaction without
/// sending anything itself. `wake` is the transaction's [`MailOutboxWake`]: the commit
/// boundary notifies the dispatcher only when the transaction may have committed.
pub async fn enqueue<S: MailRuntimeState>(
    state: &S,
    txn: &impl InTransaction,
    request: MailOutboxCreate,
    wake: &mut MailOutboxWake,
) -> Result<MailOutboxCreateOutcome> {
    crate::services::auth::local::validate_email(&request.to_address)?;
    state
        .mail_outbox_store()
        .create_in(txn, request, wake)
        .await
        .map_err(map_outbox_store_error)
}

fn map_outbox_store_error(error: MailOutboxStoreError) -> AsterError {
    match error {
        MailOutboxStoreError::InvalidEntry { field, problem } => {
            AsterError::validation_error(format!("{field} {problem}"))
        }
        MailOutboxStoreError::InvalidIdempotencyKey(_) => {
            AsterError::internal_error("mail outbox idempotency key is invalid")
        }
        MailOutboxStoreError::IdempotencyConflict => {
            AsterError::internal_error("mail outbox idempotency key belongs to another request")
        }
        MailOutboxStoreError::Clock(_)
        | MailOutboxStoreError::AfterInsert(_)
        | MailOutboxStoreError::Database(_) => {
            AsterError::database_operation(format!("mail outbox store failed: {error}"))
        }
    }
}

/// What the dispatcher needs from the runtime: the SMTP settings and templates, the sender,
/// and the audit writer for the sent and failed records. It holds these parts, not the whole
/// state, because the state holds the dispatcher.
#[derive(Clone)]
pub struct OutboxMailHandler {
    runtime_config: Arc<RuntimeConfig>,
    mail_sender: Arc<dyn MailSender>,
    audit_writer: Arc<AuditWriter>,
}

/// The runtime parts an [`OutboxMailHandler`] is built from.
pub struct OutboxMailHandlerParts {
    /// Runtime settings: mail templates and SMTP settings are read per delivery.
    pub runtime_config: Arc<RuntimeConfig>,
    /// Sender every delivery goes through.
    pub mail_sender: Arc<dyn MailSender>,
    /// Audit writer recording sent and failed mails.
    pub audit_writer: Arc<AuditWriter>,
}

impl OutboxMailHandler {
    /// The handler over `parts`.
    #[must_use]
    pub fn new(parts: OutboxMailHandlerParts) -> Self {
        Self {
            runtime_config: parts.runtime_config,
            mail_sender: parts.mail_sender,
            audit_writer: parts.audit_writer,
        }
    }

    fn audit_input<'a>(
        context: &'a MailOutboxDispatchContext,
        attempt_count: i32,
        subject: Option<&'a str>,
        error: Option<&'a str>,
    ) -> mail_audit::MailAuditInput<'a> {
        mail_audit::MailAuditInput {
            actor_user_id: 0,
            ip_address: None,
            user_agent: None,
            to_address: &context.to_address,
            to_name: context.to_name.as_deref(),
            template_code: &context.template_code,
            subject,
            outbox_id: Some(context.id),
            attempt_count: Some(attempt_count),
            error,
            correlation_id: Some(context.idempotency_key.as_str()),
        }
    }
}

impl MailOutboxHandler for OutboxMailHandler {
    type Error = AsterError;

    fn sender(&self) -> Arc<dyn MailSender> {
        Arc::clone(&self.mail_sender)
    }

    async fn deliver(
        &self,
        delivery: MailOutboxDelivery<MailOutboxEntry>,
    ) -> std::result::Result<(), AsterError> {
        let row = delivery.row();
        let rendered = template::render(
            &self.runtime_config,
            row.template_code.clone(),
            &row.payload_json,
        )?;
        tracing::debug!(
            mail_outbox_id = row.id,
            template_code = %row.template_code,
            "delivering one mail outbox row"
        );
        let settings = mail::runtime_mail_settings(&self.runtime_config);
        delivery
            .send(&settings, rendered)
            .await
            .map_err(sender::map_mail_delivery_error)
    }

    /// Paused while the SMTP settings cannot deliver, so queued mail waits for them instead of
    /// spending its attempts; the dispatcher asks again on every claim and idle wait.
    fn concurrency(&self) -> usize {
        if mail::runtime_mail_settings(&self.runtime_config).is_ready_for_delivery() {
            aster_forge_mail::DEFAULT_MAIL_OUTBOX_CONCURRENCY
        } else {
            0
        }
    }

    /// The operator's `mail_outbox_dispatch_interval_secs`: how long the dispatcher waits
    /// before looking for due mail when nothing woke it.
    fn poll_interval(&self) -> Duration {
        Duration::from_secs(
            crate::config::operations::mail_outbox_dispatch_interval_secs(&self.runtime_config),
        )
    }

    /// No idle backoff beyond the operator's interval: mail queued by another process waits at
    /// most that interval.
    fn idle_max_interval(&self) -> Duration {
        self.poll_interval()
    }

    async fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) {
        mail_audit::log_mail(
            &self.audit_writer,
            &self.runtime_config,
            AuditAction::MailSend,
            Self::audit_input(&context, attempt_count, Some(&subject), None),
        )
        .await;
    }

    async fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) {
        mail_audit::log_mail(
            &self.audit_writer,
            &self.runtime_config,
            AuditAction::MailDeliveryFailed,
            Self::audit_input(&context, attempt_count, None, Some(&error_message)),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::map_outbox_store_error;
    use crate::errors::AsterError;
    use aster_forge_mail::MailOutboxStoreError;
    use aster_forge_utils::idempotency_key::IdempotencyKeyError;

    #[test]
    fn invalid_idempotency_key_is_an_internal_error() {
        let error = map_outbox_store_error(MailOutboxStoreError::InvalidIdempotencyKey(
            IdempotencyKeyError::Empty,
        ));
        assert!(matches!(error, AsterError::InternalError(_)));
        assert_eq!(error.code(), "E004");
    }
}
