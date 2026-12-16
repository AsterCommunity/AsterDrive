use super::is_public_destination;
use std::net::IpAddr;

fn assert_table(table: &[(&str, &str)], expected: bool) {
    for (address, range) in table {
        let ip: IpAddr = address.parse().unwrap();
        assert_eq!(
            is_public_destination(ip),
            expected,
            "{address} ({range}) should be {}",
            if expected { "allowed" } else { "blocked" }
        );
    }
}

#[test]
fn ipv4_special_purpose_blocks_are_rejected() {
    assert_table(
        &[
            ("0.0.0.0", "0.0.0.0/8 this network"),
            ("0.255.255.255", "0.0.0.0/8 this network"),
            ("10.0.0.1", "10.0.0.0/8 private"),
            ("10.255.255.255", "10.0.0.0/8 private"),
            ("100.64.0.1", "100.64.0.0/10 shared address space"),
            ("100.127.255.255", "100.64.0.0/10 shared address space"),
            ("127.0.0.1", "127.0.0.0/8 loopback"),
            ("127.255.255.255", "127.0.0.0/8 loopback"),
            ("169.254.0.1", "169.254.0.0/16 link local"),
            ("169.254.169.254", "169.254.0.0/16 link local"),
            ("172.16.0.1", "172.16.0.0/12 private"),
            ("172.31.255.255", "172.16.0.0/12 private"),
            ("192.0.0.1", "192.0.0.0/24 IETF protocol assignments"),
            ("192.0.0.255", "192.0.0.0/24 IETF protocol assignments"),
            ("192.0.2.1", "192.0.2.0/24 documentation"),
            ("192.88.99.1", "192.88.99.0/24 6to4 relay anycast"),
            ("192.168.1.1", "192.168.0.0/16 private"),
            ("198.18.0.1", "198.18.0.0/15 benchmarking"),
            ("198.19.255.255", "198.18.0.0/15 benchmarking"),
            ("198.51.100.1", "198.51.100.0/24 documentation"),
            ("203.0.113.1", "203.0.113.0/24 documentation"),
            ("224.0.0.1", "224.0.0.0/4 multicast"),
            ("239.255.255.255", "224.0.0.0/4 multicast"),
            ("240.0.0.1", "240.0.0.0/4 reserved"),
            ("255.255.255.255", "limited broadcast"),
        ],
        false,
    );
}

#[test]
fn ipv4_global_unicast_next_to_special_blocks_is_allowed() {
    assert_table(
        &[
            ("1.1.1.1", "global"),
            ("8.8.8.8", "global"),
            ("9.255.255.255", "below 10.0.0.0/8"),
            ("11.0.0.0", "above 10.0.0.0/8"),
            ("100.63.255.255", "below 100.64.0.0/10"),
            ("100.128.0.0", "above 100.64.0.0/10"),
            ("172.15.255.255", "below 172.16.0.0/12"),
            ("172.32.0.0", "above 172.16.0.0/12"),
            ("192.0.1.1", "between 192.0.0.0/24 and 192.0.2.0/24"),
            ("192.0.3.1", "above 192.0.2.0/24"),
            ("192.88.98.1", "below 192.88.99.0/24"),
            ("192.88.100.1", "above 192.88.99.0/24"),
            ("198.17.255.255", "below 198.18.0.0/15"),
            ("198.20.0.0", "above 198.18.0.0/15"),
            ("223.255.255.255", "below 224.0.0.0/4"),
        ],
        true,
    );
}

#[test]
fn ipv6_outside_ordinary_global_unicast_is_rejected() {
    assert_table(
        &[
            ("::", "::/128 unspecified"),
            ("::1", "::1/128 loopback"),
            ("::a00:1", "::/96 IPv4-compatible"),
            ("::808:808", "::/96 IPv4-compatible"),
            ("::ffff:10.0.0.1", "::ffff:0:0/96 IPv4-mapped private"),
            ("::ffff:127.0.0.1", "::ffff:0:0/96 IPv4-mapped loopback"),
            (
                "::ffff:169.254.169.254",
                "::ffff:0:0/96 IPv4-mapped link local",
            ),
            ("64:ff9b::a00:1", "64:ff9b::/96 NAT64 to private"),
            ("64:ff9b::7f00:1", "64:ff9b::/96 NAT64 to loopback"),
            ("64:ff9b::a9fe:a9fe", "64:ff9b::/96 NAT64 to link local"),
            ("64:ff9b::c0a8:101", "64:ff9b::/96 NAT64 to private"),
            ("64:ff9b:1::a00:1", "64:ff9b:1::/96 NAT64 to private"),
            ("64:ff9b:1:abcd::7f00:1", "local-use /96 NAT64 to loopback"),
            ("64:ff9b:1:ffff::1", "local-use /96 NAT64 to 0.0.0.0/8"),
            ("64:ff9b:1:0:a:0:800:0", "local-use /64 NAT64 to 10.0.0.8"),
            ("64:ff9b:1:a00:0:100::", "local-use /48 NAT64 to 10.0.0.1"),
            ("64:ff9b:1:a:0:1:0:0", "local-use /56 NAT64 to 10.0.0.1"),
            ("100::1", "100::/64 discard-only"),
            ("100:0:0:1::1", "100:0:0:1::/64 dummy prefix"),
            ("2001::1", "2001::/32 Teredo"),
            ("2001:0:4136:e378:8000:63bf:3fff:fdd2", "2001::/32 Teredo"),
            ("2001:1::1", "2001:1::1/128 port control protocol anycast"),
            ("2001:2::1", "2001:2::/48 benchmarking"),
            ("2001:3::1", "2001:3::/32 AMT"),
            ("2001:10::1", "2001:10::/28 deprecated ORCHID"),
            ("2001:20::1", "2001:20::/28 ORCHIDv2"),
            ("2001:30::1", "2001:30::/28 drone remote ID"),
            ("2001:1ff:ffff::1", "2001::/23 IETF protocol assignments"),
            ("2001:db8::1", "2001:db8::/32 documentation"),
            ("2001:db8:ffff::1", "2001:db8::/32 documentation"),
            ("2002::1", "2002::/16 6to4"),
            ("2002:a00:1::1", "2002::/16 6to4 for a private IPv4"),
            ("2002:808:808::1", "2002::/16 6to4 for a global IPv4"),
            ("3fff::1", "3fff::/20 documentation"),
            ("3fff:fff:ffff::1", "3fff::/20 documentation"),
            ("5f00::1", "5f00::/16 segment routing SIDs"),
            ("fc00::1", "fc00::/7 unique local"),
            ("fd12:3456::1", "fc00::/7 unique local"),
            ("fe80::1", "fe80::/10 link local"),
            ("febf::1", "fe80::/10 link local"),
            ("fec0::1", "fec0::/10 deprecated site local"),
            ("ff02::1", "ff00::/8 multicast"),
            ("ff0e::1", "ff00::/8 multicast"),
            ("1fff:ffff::1", "below 2000::/3"),
            ("4000::1", "above 2000::/3"),
        ],
        false,
    );
}

#[test]
fn ipv6_ordinary_global_unicast_is_allowed() {
    assert_table(
        &[
            ("2606:4700::1111", "global"),
            ("2400:cb00::1", "global"),
            ("2001:4860:4860::8888", "global"),
            ("2001:200::1", "first address after 2001::/23"),
            ("2001:db7:ffff::1", "below 2001:db8::/32"),
            ("2001:db9::1", "above 2001:db8::/32"),
            ("2003::1", "above 2002::/16"),
            ("2620:4f:8000::1", "AS112 direct delegation"),
            ("3fff:1000::1", "above 3fff::/20"),
            ("::ffff:1.1.1.1", "IPv4-mapped global"),
            ("64:ff9b::101:101", "NAT64 well-known prefix to global IPv4"),
            ("64:ff9b::808:808", "NAT64 well-known prefix to global IPv4"),
            ("64:ff9b:1::808:808", "local-use /96 NAT64 to global IPv4"),
            (
                "64:ff9b:1:abcd::101:101",
                "local-use /96 NAT64 to global IPv4",
            ),
            ("64:ff9b:1:0:8:808:800:0", "local-use /64 NAT64 to 8.8.8.8"),
        ],
        true,
    );
}
