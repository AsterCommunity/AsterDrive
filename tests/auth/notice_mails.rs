//! Taken-address and address-in-use notice mails on Forge's account flows.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::time::Duration;

use crate::common;

use actix_web::test;
use aster_drive::config::branding::DEFAULT_BRANDING_TITLE;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::mail::template::MailTemplate;
use aster_drive_model::types::AuditAction;
use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogSortKey};
use aster_forge_mail::MailOutboxEntry;
use serde_json::{Value, json};

async fn fixture() -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender) {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    aster_drive::services::auth::local::create_user_by_admin(
        &state,
        "alice",
        "alice@example.com",
        "password123",
        false,
    )
    .await
    .unwrap();
    (state, mailbox)
}

async fn wait_for_outbox(state: &PrimaryAppState, template: MailTemplate) -> MailOutboxEntry {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(entry) = state
            .mail_outbox_store()
            .find_latest(&[template.code()])
            .await
            .expect("outbox lookup should succeed")
        {
            return entry;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "outbox row {} was not queued",
            template.code().as_str()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn register_request(username: &str, email: &str) -> actix_http::Request {
    test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({
            "username": username,
            "email": email,
            "password": "password123"
        }))
        .to_request()
}

async fn audit_actions_for(state: &PrimaryAppState, action: AuditAction) -> Vec<Value> {
    let page = state
        .audit_store()
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                action: Some(action.as_str()),
                ..AuditLogFilter::default()
            },
            order: AuditLogOrder {
                key: AuditLogSortKey::Id,
                direction: SortOrder::Asc,
            },
            limit: PageLimit::new(100, 100),
            cursor: None,
        })
        .await
        .expect("audit query should succeed");
    page.items
        .into_iter()
        .map(|entry| {
            serde_json::json!({
                "action": entry.action,
                "user_id": entry.user_id,
                "entity_type": entry.entity_type,
                "entity_id": entry.entity_id,
                "entity_name": entry.entity_name,
                "details": entry.details,
            })
        })
        .collect()
}

#[actix_web::test]
async fn registration_with_taken_address_answers_like_free_and_mails_owner_notice() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    let free = test::call_service(&app, register_request("fresh", "fresh@example.com")).await;
    assert_eq!(free.status(), 201);
    let free_body: Value = test::read_body_json(free).await;
    assert_eq!(free_body["code"], "success");
    assert_eq!(free_body["data"]["email_verified"], false);
    assert_eq!(free_body["data"]["requires_activation"], true);

    let taken = test::call_service(&app, register_request("prober", "alice@example.com")).await;
    assert_eq!(taken.status(), 201);
    let taken_body: Value = test::read_body_json(taken).await;
    assert_eq!(
        taken_body, free_body,
        "a taken address answers like a free one"
    );

    let outbox = wait_for_outbox(&state, MailTemplate::AddressTaken).await;
    assert_eq!(outbox.to_address, "alice@example.com");
    assert_eq!(outbox.template_code, MailTemplate::AddressTaken.code());
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    assert_eq!(payload["username"], "alice");
    assert_eq!(payload["site_name"], DEFAULT_BRANDING_TITLE);
    assert!(
        !outbox.payload_json.as_ref().contains("prober"),
        "the notice names the owner, never the requester"
    );

    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;

    let messages = mailbox.messages();
    let notice = messages
        .iter()
        .find(|message| message.to.address == "alice@example.com")
        .expect("the address owner should receive the taken-address notice");
    assert_eq!(
        notice.subject,
        format!("Someone tried to sign up with your {DEFAULT_BRANDING_TITLE} email address")
    );
    assert!(notice.text_body.contains("Hello alice,"));
    assert!(
        notice
            .text_body
            .contains(&format!("create an account on {DEFAULT_BRANDING_TITLE}"))
    );
    assert!(!notice.text_body.contains("prober"));
    assert!(!notice.text_body.contains("#token="));
    assert!(!notice.html_body.contains("http://"));
    assert!(!notice.html_body.contains("https://"));

    let prober = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "prober",
    )
    .await
    .unwrap();
    assert!(
        prober.is_none(),
        "no account is created for a taken address"
    );

    aster_drive::services::ops::audit::flush(&state)
        .await
        .expect("audit entries should flush");
    let entries = audit_actions_for(&state, AuditAction::UserAddressTakenNoticed).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["entity_type"], "user");
    assert_eq!(entries[0]["entity_name"], "alice");
    let details: Value = serde_json::from_str(
        entries[0]["details"]
            .as_str()
            .expect("details should be stored as JSON"),
    )
    .expect("details should parse");
    assert_eq!(details["event"], "address_taken_noticed");
}

#[actix_web::test]
async fn registration_with_taken_address_is_refused_without_mail_when_activation_is_off() {
    let (state, mailbox) = fixture().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::auth_runtime::AUTH_REGISTER_ACTIVATION_ENABLED_KEY,
        "false",
    ));
    let app = create_test_app!(state.clone());

    let resp = test::call_service(&app, register_request("prober", "alice@example.com")).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.identifier_exists");

    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert!(mailbox.messages().is_empty());
}

#[actix_web::test]
async fn email_change_to_taken_address_mails_owner_without_naming_accounts() {
    let (state, mailbox) = fixture().await;
    aster_drive::services::auth::local::create_user_by_admin(
        &state,
        "bobby",
        "bobby@example.com",
        "password123",
        false,
    )
    .await
    .unwrap();
    let app = create_test_app!(state.clone());
    let (access, _) = login_user!(app, "bobby", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(json!({ "new_email": "alice@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "success");

    let outbox = wait_for_outbox(&state, MailTemplate::EmailAddressInUse).await;
    assert_eq!(outbox.to_address, "alice@example.com");
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    assert_eq!(payload, json!({ "site_name": DEFAULT_BRANDING_TITLE }));

    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    let messages = mailbox.messages();
    assert_eq!(messages.len(), 1, "only the target address is mailed");
    let notice = &messages[0];
    assert_eq!(notice.to.address, "alice@example.com");
    assert_eq!(
        notice.subject,
        format!("Someone tried to use your {DEFAULT_BRANDING_TITLE} email address")
    );
    assert!(notice.text_body.contains("Hello,"));
    assert!(notice.text_body.contains(&format!(
        "email address of a {DEFAULT_BRANDING_TITLE} account"
    )));
    assert!(!notice.text_body.contains("bobby"));
    assert!(!notice.text_body.contains("bobby@example.com"));
    assert!(!notice.text_body.contains("alice"));
    assert!(!notice.text_body.contains("alice@example.com"));
    assert!(!notice.html_body.contains("http://"));
    assert!(!notice.html_body.contains("https://"));

    // The requester's address is unchanged: the taken address was only notified.
    let me = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request(),
    )
    .await;
    let me_body: Value = test::read_body_json(me).await;
    assert_eq!(me_body["data"]["email"], "bobby@example.com");
}

#[actix_web::test]
async fn flow_mail_recipient_name_uses_profile_display_name() {
    let (state, _mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let (access, _) = login_user!(app, "alice", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::patch()
            .uri("/api/v1/auth/profile")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(json!({ "display_name": "Alice Display" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "alice@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let outbox = wait_for_outbox(&state, MailTemplate::PasswordReset).await;
    assert_eq!(outbox.to_name.as_deref(), Some("Alice Display"));
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    assert_eq!(payload["username"], "alice");
}

#[actix_web::test]
async fn registration_activation_mail_queue_refusal_is_audited() {
    let (mut state, mailbox) = fixture().await;
    common::auth_kernel::reconnect_without_mail_worker(&mut state).await;
    let app = create_test_app!(state.clone());

    let resp = test::call_service(&app, register_request("fresh", "fresh@example.com")).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["requires_activation"], true);
    assert_eq!(body["data"]["email_verified"], false);

    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert!(
        mailbox.messages().is_empty(),
        "the refused queue call sends nothing"
    );

    aster_drive::services::ops::audit::flush(&state)
        .await
        .expect("audit entries should flush");
    let entries = audit_actions_for(&state, AuditAction::MailDeliveryFailed).await;
    assert_eq!(entries.len(), 1);
    let account_id = entries[0]["user_id"]
        .as_i64()
        .expect("the audit names the created account");
    assert!(account_id > 0);
    let account = state
        .account_store()
        .find_in(
            state.writer_db(),
            aster_forge_auth::AccountId::new(account_id),
        )
        .await
        .expect("account lookup should succeed")
        .expect("registration committed an awaiting-activation account");
    assert_eq!(account.email(), "fresh@example.com");
    assert!(matches!(
        account.standing(),
        aster_forge_auth::accounts::EmailStanding::AwaitingActivation
    ));
    assert_eq!(entries[0]["entity_type"], "mail");
    let details: Value = serde_json::from_str(
        entries[0]["details"]
            .as_str()
            .expect("details should be stored as JSON"),
    )
    .expect("details should parse");
    assert_eq!(details["template_code"], "register_activation");
    assert_eq!(details["to_address"], "fresh@example.com");
    assert!(
        details["error"]
            .as_str()
            .is_some_and(|message| message.contains("worker")),
        "details should name the refusal: {details}"
    );
}

#[actix_web::test]
async fn registration_taken_address_notice_queue_refusal_is_audited() {
    let (mut state, mailbox) = fixture().await;
    common::auth_kernel::reconnect_without_mail_worker(&mut state).await;
    let app = create_test_app!(state.clone());

    let resp = test::call_service(&app, register_request("prober", "alice@example.com")).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["requires_activation"], true);

    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert!(
        mailbox.messages().is_empty(),
        "the refused notice sends nothing"
    );

    aster_drive::services::ops::audit::flush(&state)
        .await
        .expect("audit entries should flush");
    let entries = audit_actions_for(&state, AuditAction::MailDeliveryFailed).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["user_id"], 0);
    assert_eq!(entries[0]["entity_type"], "mail");
    let details: Value = serde_json::from_str(
        entries[0]["details"]
            .as_str()
            .expect("details should be stored as JSON"),
    )
    .expect("details should parse");
    assert_eq!(details["template_code"], "address_taken");
    assert_eq!(details["to_address"], "alice@example.com");
    assert!(
        details["error"]
            .as_str()
            .is_some_and(|message| message.contains("worker")),
        "details should name the refusal: {details}"
    );
}
