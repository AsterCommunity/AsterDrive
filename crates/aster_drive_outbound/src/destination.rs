//! The one policy for which addresses a server-side fetch may connect to.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns whether `ip` is an ordinary public unicast destination.
///
/// IPv4 rejects every block of the IANA IPv4 Special-Purpose Address Registry that is not
/// globally reachable, plus multicast and 240.0.0.0/4. IPv6 is an allowlist: only global unicast
/// (2000::/3) passes, minus the special-purpose blocks inside it (2001::/23, 2001:db8::/32,
/// 2002::/16, 3fff::/20). Prefixes that embed or tunnel to an IPv4 address are rejected, except
/// IPv4-mapped addresses and the NAT64 prefixes 64:ff9b::/96 (RFC 6052) and 64:ff9b:1::/48
/// (RFC 8215), which are judged by the IPv4 address they carry: IPv6-only hosts behind DNS64
/// reach IPv4-only servers through them.
///
/// A network-specific NAT64 prefix inside 2000::/3 looks like any global address, so a host
/// that routes one to a translator must keep that translator away from private networks.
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
        [0x0064, 0xff9b, 0x0001, ..] => is_public_local_use_nat64(ip.octets()),
        [first, second, ..] => {
            first & 0xe000 == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (second < 0x0200 || second == 0x0db8))
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

/// 64:ff9b:1::/48 is split by the operator into a NAT64 prefix of length 48, 56, 64 or 96, and
/// RFC 6052 section 2.2 places the IPv4 address differently for each: bits 64..71 stay zero and
/// the suffix after the address is zero. The length isn't visible in the address, so every
/// layout the address fits must carry a public IPv4 address. An address that fits the /48 or /56
/// layout has zero low 32 bits, which the /96 reading already rejects.
fn is_public_local_use_nat64(octets: [u8; 16]) -> bool {
    let [_, _, _, _, _, _, _, _, u, o9, o10, o11, o12, o13, o14, o15] = octets;
    let fits_prefix_64 = u == 0 && [o13, o14, o15] == [0; 3];
    is_public_ipv4(Ipv4Addr::new(o12, o13, o14, o15))
        && (!fits_prefix_64 || is_public_ipv4(Ipv4Addr::new(o9, o10, o11, o12)))
}

#[cfg(test)]
mod tests;
