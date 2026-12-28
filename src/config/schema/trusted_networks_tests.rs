//! Trusted-proxy configuration defaults and client-address resolution tests.

use actix_web::test as actix_test;

use super::{Config, NetworkTrustConfig, TrustedClientNetworks};
use aster_forge_utils::net::TrustedProxies;

fn config_for(entries: &[&str]) -> NetworkTrustConfig {
    NetworkTrustConfig {
        trusted_proxies: TrustedProxies::parse(entries).expect("trusted proxies should parse"),
    }
}

#[test]
fn from_config_accepts_plain_ips_and_cidrs() {
    let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8", "172.16.5.9"]));
    let req = actix_test::TestRequest::default()
        .peer_addr("10.1.2.3:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.7"))
        .to_http_request();
    assert_eq!(
        trusted.real_ip(&req),
        Some(std::net::IpAddr::from([203, 0, 113, 7])),
        "plain IP entries and CIDR entries both count as trusted proxies"
    );
}

#[test]
fn spoofed_chain_behind_an_untrusted_proxy_never_wins() {
    let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
    let req = actix_test::TestRequest::default()
        .peer_addr("10.0.0.5:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "6.6.6.6, 198.51.100.2"))
        .to_http_request();
    assert_eq!(
        trusted.real_ip(&req),
        Some(std::net::IpAddr::from([198, 51, 100, 2])),
        "right-to-left walk must stop at the first untrusted hop, not the forged leftmost"
    );
}

#[test]
fn malformed_forwarded_chain_fails_closed_to_the_tcp_peer() {
    let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
    let req = actix_test::TestRequest::default()
        .peer_addr("10.0.0.5:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.7, invalid, 10.0.0.9"))
        .to_http_request();

    assert_eq!(
        trusted.real_ip(&req),
        Some(std::net::IpAddr::from([10, 0, 0, 5]))
    );
}

#[test]
fn empty_config_pins_real_ip_to_the_tcp_peer() {
    let trusted = TrustedClientNetworks::from_config(&config_for(&[]));
    let req = actix_test::TestRequest::default()
        .peer_addr("198.51.100.4:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.7"))
        .to_http_request();
    assert_eq!(
        trusted.real_ip(&req),
        Some(std::net::IpAddr::from([198, 51, 100, 4])),
        "without trusted proxies the forwarded header must never win"
    );
}

#[test]
fn missing_peer_address_yields_no_ip() {
    let trusted = TrustedClientNetworks::from_config(&config_for(&["10.0.0.0/8"]));
    let req = actix_test::TestRequest::default()
        .insert_header(("X-Forwarded-For", "203.0.113.7"))
        .to_http_request();
    assert_eq!(trusted.real_ip(&req), None);
}

#[test]
fn trusted_proxies_default_to_the_private_preset() {
    let preset = TrustedProxies::parse(&["private"]).expect("the private preset should parse");
    assert_eq!(NetworkTrustConfig::default().trusted_proxies, preset);
    let empty_config: Config = toml::from_str("").expect("empty config should load");
    assert_eq!(empty_config.network_trust.trusted_proxies, preset);
    let absent_field: Config =
        toml::from_str("[network_trust]\n").expect("missing trusted_proxies should load");
    assert_eq!(absent_field.network_trust.trusted_proxies, preset);

    for trusted in [
        "100.64.0.37",
        "fd12::1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
    ] {
        assert!(
            preset.contains(trusted.parse().unwrap()),
            "{trusted} is in the private preset"
        );
    }
    for untrusted in ["127.0.0.1", "::1", "203.0.113.1", "2001:db8::1"] {
        assert!(
            !preset.contains(untrusted.parse().unwrap()),
            "{untrusted} is outside the private preset"
        );
    }
}

#[test]
fn explicit_empty_trusted_proxies_trust_nobody() {
    let config: Config = toml::from_str("[network_trust]\ntrusted_proxies = []\n")
        .expect("explicit empty trusted_proxies should load");
    for ip in ["127.0.0.1", "::1", "10.0.0.1", "100.64.0.37", "fd12::1"] {
        assert!(
            !config
                .network_trust
                .trusted_proxies
                .contains(ip.parse().unwrap()),
            "explicit [] must not trust {ip}"
        );
    }
}

#[test]
fn private_preset_refuses_entries_it_covers() {
    let error = toml::from_str::<Config>(
        "[network_trust]\ntrusted_proxies = [\"private\", \"10.0.0.0/8\"]\n",
    )
    .expect_err("a preset-covered entry must refuse configuration load");
    assert!(
        error.to_string().contains("covered by the private preset"),
        "{error}"
    );
}

#[test]
fn default_private_preset_resolves_forwarded_client_through_private_peer() {
    let trusted = TrustedClientNetworks::from_config(&NetworkTrustConfig::default());
    let private_peer = actix_test::TestRequest::default()
        .peer_addr("10.0.0.5:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.7"))
        .to_http_request();
    assert_eq!(
        trusted.real_ip(&private_peer),
        Some(std::net::IpAddr::from([203, 0, 113, 7]))
    );
    let public_peer = actix_test::TestRequest::default()
        .peer_addr("203.0.113.4:40000".parse().unwrap())
        .insert_header(("X-Forwarded-For", "198.51.100.9"))
        .to_http_request();
    assert_eq!(
        trusted.real_ip(&public_peer),
        Some(std::net::IpAddr::from([203, 0, 113, 4]))
    );
}
