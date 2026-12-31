use super::{
    ExternalAuthEmailVerificationPayload, ExternalAuthSignInMethodAddedPayload, MailTemplate,
    MailTemplatePayload, render, template_variable_groups, validate_template_registry,
};
use crate::config::RuntimeConfig;
use crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE;
use aster_forge_config::system::SystemConfigEntry;

fn config_model(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_string(),
        value: value.to_string(),
        value_type: aster_forge_config::system::ConfigValueType::Multiline,
        requires_restart: false,
        is_sensitive: false,
        source: aster_forge_config::system::ConfigSource::System,
        visibility: aster_forge_config::system::ConfigVisibility::Private,
        namespace: String::new(),
        category: CONFIG_CATEGORY_MAIL_TEMPLATE.to_string(),
        description: "test".to_string(),
        updated_at: crate::test_support::test_now(),
        updated_by: None,
    }
}

#[test]
fn template_registry_is_valid_and_complete() {
    validate_template_registry().unwrap();

    let codes = template_variable_groups()
        .unwrap()
        .into_iter()
        .map(|group| group.template_code)
        .collect::<Vec<_>>();

    assert_eq!(
        codes,
        MailTemplate::ALL
            .into_iter()
            .map(|template| template.code().as_str().to_string())
            .collect::<Vec<_>>()
    );
}

#[test]
fn render_register_activation_builds_link_and_escapes_html() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::register_activation("A&B", "token-123", "Drive & Files");
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::RegisterActivation.code(),
        &stored,
    )
    .unwrap();

    assert!(rendered.text_body.contains("token=token-123"));
    assert!(rendered.html_body.starts_with("<!doctype html>"));
    assert!(rendered.html_body.contains("A&amp;B"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(rendered.subject.contains("Drive & Files"));
}

#[test]
fn render_second_factor_removed_escapes_html() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::second_factor_removed("A&B", "Drive & Files");
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::SecondFactorRemoved.code(),
        &stored,
    )
    .unwrap();

    assert!(rendered.subject.contains("Drive & Files"));
    assert!(rendered.html_body.contains("A&amp;B"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(!rendered.html_body.contains("{{username}}"));
    assert!(rendered.text_body.contains("A&B"));
}

#[test]
fn render_external_auth_email_verification_builds_link_and_escapes_html() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::external_auth_email_verification(
        "oidc+user@example.com",
        "token-123",
        "Acme <SSO>",
        "ext<user>&1",
        "Drive & Files",
        "30 minutes",
    );
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::ExternalAuthEmailVerification.code(),
        &stored,
    )
    .unwrap();

    assert!(
        rendered
            .text_body
            .contains("/api/v1/auth/external-auth/email-verification/confirm?token=token-123",)
    );
    assert!(rendered.html_body.contains("oidc+user@example.com"));
    assert!(rendered.html_body.contains("Acme &lt;SSO&gt;"));
    assert!(rendered.html_body.contains("ext&lt;user&gt;&amp;1"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(rendered.html_body.contains("30 minutes"));
    assert!(rendered.subject.contains("Drive & Files"));
    assert!(rendered.text_body.contains("Acme <SSO>"));
    assert!(rendered.text_body.contains("ext<user>&1"));
}

#[test]
fn render_external_auth_sign_in_method_added_carries_external_account() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::external_auth_sign_in_method_added(
        "Alice",
        "Acme <SSO>",
        "ext<user>&1",
        "Drive & Files",
    );
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::ExternalAuthSignInMethodAdded.code(),
        &stored,
    )
    .unwrap();

    assert!(rendered.html_body.contains("Hello Alice"));
    assert!(rendered.html_body.contains("Acme &lt;SSO&gt;"));
    assert!(rendered.html_body.contains("ext&lt;user&gt;&amp;1"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(rendered.text_body.contains("ext<user>&1"));
    assert!(!rendered.html_body.contains("{{external_account}}"));
}

#[test]
fn external_auth_payloads_without_external_account_decode_to_empty_context() {
    let verification: ExternalAuthEmailVerificationPayload = serde_json::from_str(
        r#"{"email":"a@example.com","token":"t","provider_name":"SSO","site_name":"Drive"}"#,
    )
    .expect("legacy verification payload should decode");
    assert!(verification.external_account.is_empty());

    let added: ExternalAuthSignInMethodAddedPayload =
        serde_json::from_str(r#"{"username":"alice","provider_name":"SSO","site_name":"Drive"}"#)
            .expect("legacy sign-in method payload should decode");
    assert!(added.external_account.is_empty());
}

#[test]
fn external_auth_email_verification_variables_exclude_username() {
    let groups = template_variable_groups().unwrap();
    let group = groups
        .iter()
        .find(|group| group.template_code == "external_auth_email_verification")
        .expect("external auth email verification variable group should exist");
    let tokens = group
        .variables
        .iter()
        .map(|variable| variable.token.as_str())
        .collect::<Vec<_>>();

    assert_eq!(
        tokens,
        vec![
            "{{email}}",
            "{{verification_url}}",
            "{{provider_name}}",
            "{{external_account}}",
            "{{site_name}}",
            "{{expires_in}}",
        ]
    );
    assert!(!tokens.contains(&"{{username}}"));
}

#[test]
fn external_auth_sign_in_method_added_variables_include_external_account() {
    let groups = template_variable_groups().unwrap();
    let group = groups
        .iter()
        .find(|group| group.template_code == "external_auth_sign_in_method_added")
        .expect("new sign-in method variable group should exist");
    let tokens = group
        .variables
        .iter()
        .map(|variable| variable.token.as_str())
        .collect::<Vec<_>>();

    assert_eq!(
        tokens,
        vec![
            "{{username}}",
            "{{provider_name}}",
            "{{external_account}}",
            "{{site_name}}",
        ]
    );
}

#[test]
fn render_login_email_code_sets_default_html_lang() {
    let runtime_config = RuntimeConfig::new();
    let payload =
        MailTemplatePayload::login_email_code("Alice", "12345678", "Drive & Files", "5 minutes");
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::LoginEmailCode.code(),
        &stored,
    )
    .unwrap();

    assert!(rendered.html_body.contains("<html lang=\"en\">"));
    assert!(rendered.html_body.contains("12345678"));
}

#[test]
fn all_mail_template_variable_groups_include_site_name() {
    for group in template_variable_groups().unwrap() {
        assert!(
            group
                .variables
                .iter()
                .any(|variable| variable.token == "{{site_name}}"),
            "{} should expose site_name",
            group.template_code
        );
    }
}

#[test]
fn stored_mail_payload_round_trips_with_template_code() {
    let payload = MailTemplatePayload::contact_change_notice(
        "Alice",
        "old@example.com",
        "new@example.com",
        "AsterDrive",
    );
    let stored = payload.to_stored().unwrap();

    let decoded =
        MailTemplatePayload::from_stored(MailTemplate::ContactChangeNotice, &stored).unwrap();

    assert_eq!(decoded, payload);
}

#[test]
fn html_to_text_generates_multiline_fallback() {
    let html =
        "<p>Hello &amp; welcome</p><p><a href=\"https://example.com\">https://example.com</a></p>";

    assert_eq!(
        aster_forge_mail::html_to_text(html),
        "Hello & welcome\nhttps://example.com"
    );
}

#[test]
fn html_to_text_ignores_head_content() {
    let html = "<!doctype html><html><head><title>Ignore me</title><style>.note { color: red; }</style></head><body><p>Hello</p></body></html>";

    assert_eq!(aster_forge_mail::html_to_text(html), "Hello");
}

#[test]
fn render_address_taken_escapes_html_and_carries_no_link() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::address_taken("A&B", "Drive & Files");
    let stored = payload.to_stored().unwrap();
    let rendered = render(&runtime_config, MailTemplate::AddressTaken.code(), &stored).unwrap();

    assert!(rendered.subject.contains("Drive & Files"));
    assert!(rendered.html_body.contains("A&amp;B"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(!rendered.html_body.contains("{{username}}"));
    assert!(!rendered.html_body.contains("http://"));
    assert!(!rendered.html_body.contains("https://"));
    assert!(rendered.text_body.contains("A&B"));
}

#[test]
fn render_email_address_in_use_escapes_html_and_names_no_account() {
    let runtime_config = RuntimeConfig::new();
    let payload = MailTemplatePayload::email_address_in_use("Drive & Files");
    let stored = payload.to_stored().unwrap();
    let rendered = render(
        &runtime_config,
        MailTemplate::EmailAddressInUse.code(),
        &stored,
    )
    .unwrap();

    assert!(rendered.subject.contains("Drive & Files"));
    assert!(rendered.html_body.contains("Drive &amp; Files"));
    assert!(!rendered.html_body.contains("{{site_name}}"));
    assert!(!rendered.html_body.contains("{{username}}"));
    assert!(!rendered.html_body.contains("http://"));
    assert!(!rendered.html_body.contains("https://"));
    assert!(rendered.text_body.contains("Drive & Files"));
}

#[test]
fn notice_payloads_round_trip_with_template_codes() {
    let taken = MailTemplatePayload::address_taken("Alice", "AsterDrive");
    let stored = taken.to_stored().unwrap();
    assert_eq!(
        MailTemplatePayload::from_stored(MailTemplate::AddressTaken, &stored).unwrap(),
        taken
    );
    let in_use = MailTemplatePayload::email_address_in_use("AsterDrive");
    let stored = in_use.to_stored().unwrap();
    assert_eq!(
        MailTemplatePayload::from_stored(MailTemplate::EmailAddressInUse, &stored).unwrap(),
        in_use
    );
}

#[test]
fn render_keeps_existing_full_html_documents() {
    let runtime_config = RuntimeConfig::new();
    runtime_config.apply(config_model(
        crate::config::mail::MAIL_TEMPLATE_PASSWORD_RESET_HTML_KEY,
        "<!doctype html><html><body><p>Hello {{username}}</p></body></html>",
    ));

    let payload = MailTemplatePayload::password_reset("Alice", "token-123", "AsterDrive");
    let stored = payload.to_stored().unwrap();
    let rendered = render(&runtime_config, MailTemplate::PasswordReset.code(), &stored).unwrap();

    assert_eq!(rendered.html_body.matches("<html").count(), 1);
    assert!(rendered.html_body.contains("<p>Hello Alice</p>"));
}
