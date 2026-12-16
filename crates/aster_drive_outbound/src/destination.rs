//! The one policy for which addresses a server-side fetch may connect to.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns whether `ip` is an ordinary public unicast destination.
///
/// IPv4 rejects every block of the IANA IPv4 Special-Purpose Address Registry that is not
/// globally reachable, plus multicast and 240.0.0.0/4. IPv6 is an allowlist: only global unicast
/// (2000::/3) passes, minus the special-purpose blocks inside it (2001::/23, 2001:db8::/32,
/// 2002::/16, 3fff::/20). Prefixes that embed or tunnel to an IPv4 address are rejected, except
/// IPv4-mapped addresses and the NAT64 well-known prefix 64:ff9b::/96, which are judged by the
/// IPv4 address they carry: IPv6-only hosts behind DNS64 reach IPv4-only servers through it, and
/// RFC 6052 fixes where the IPv4 address sits.
///
/// The local-use prefix 64:ff9b:1::/48 (RFC 8215) is rejected. The operator picks a prefix length
/// inside it, RFC 6052 section 2.2 places the IPv4 address differently for each length, and
/// translators ignore the suffix bits, so the address alone doesn't say which IPv4 address a
/// translator would reach. A network-specific NAT64 prefix inside 2000::/3 can't be recognised by
/// its address at all, so a host that routes one to a translator must keep that translator away
/// from private networks.
#[must_use]
pub fn is_public_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && b & 0xc0 == 0x40)
        || (a == 198 && b & 0xfe == 18)
        || [a, b, c] == [192, 0, 0]
        || [a, b, c] == [192, 88, 99])
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    match ip.segments() {
        [0x0064, 0xff9b, 0, 0, 0, 0, high, low] => {
            is_public_ipv4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
        }
        [first, second, ..] => {
            first & 0xe000 == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (second < 0x0200 || second == 0x0db8))
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

#[cfg(test)]
mod tests;
