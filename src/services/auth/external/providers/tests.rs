use super::*;

#[test]
fn last_external_provider_is_protected() {
    assert!(ensure_external_provider_count(0).is_err());
    assert!(ensure_external_provider_count(1).is_ok());
}

#[test]
fn provider_kind_info_exposes_authoritative_create_defaults() {
    let kinds = list_provider_kinds();
    let oidc = kinds
        .iter()
        .find(|kind| kind.kind == ExternalAuthProviderKind::Oidc)
        .expect("OIDC descriptor");
    assert!(oidc.create_defaults.display_name.is_empty());
    assert!(oidc.issuer_url_supported);
    assert_eq!(
        oidc.create_defaults.options,
        ExternalAuthProviderOptions::default()
    );

    let generic_oauth2 = kinds
        .iter()
        .find(|kind| kind.kind == ExternalAuthProviderKind::GenericOAuth2)
        .expect("Generic OAuth2 descriptor");
    assert!(generic_oauth2.issuer_url_supported);
    assert!(!generic_oauth2.issuer_url_required);

    let microsoft = kinds
        .iter()
        .find(|kind| kind.kind == ExternalAuthProviderKind::Microsoft)
        .expect("Microsoft descriptor");
    assert_eq!(microsoft.create_defaults.display_name, "Microsoft");
    assert!(!microsoft.issuer_url_supported);
    assert_eq!(
        microsoft
            .create_defaults
            .options
            .microsoft
            .as_ref()
            .map(|options| options.tenant.as_str()),
        Some("common")
    );

    let qq = kinds
        .iter()
        .find(|kind| kind.kind == ExternalAuthProviderKind::Qq)
        .expect("QQ descriptor");
    assert_eq!(qq.create_defaults.display_name, "QQ");
    assert_eq!(
        qq.create_defaults.options,
        ExternalAuthProviderOptions::default()
    );
}
