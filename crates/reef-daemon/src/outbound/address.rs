//! The outbound guard's address check (R3.40, ADR 0119): a push endpoint's
//! host must resolve to public unicast addresses only. Loopback, private,
//! carrier-grade NAT (which Tailscale uses), link-local (which cloud
//! metadata services use), unique-local, multicast, documentation,
//! benchmarking, mapped and NAT64 forms are all refused, and so is an
//! answer that mixes a public address with any of them (S-417, S-418).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether every address a name resolved to is public unicast. Any other
/// answer refuses the whole name, whatever the others are.
pub(crate) fn all_public(addrs: &[IpAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|ip| is_public(*ip))
}

/// Whether `ip` is a public unicast address.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || in_v4(octets, [0, 0, 0, 0], 8)          // "this network"
        || in_v4(octets, [100, 64, 0, 0], 10)      // carrier-grade NAT
        || in_v4(octets, [192, 0, 0, 0], 24)       // IETF protocol assignments
        || in_v4(octets, [192, 88, 99, 0], 24)     // 6to4 relay anycast
        || in_v4(octets, [198, 18, 0, 0], 15)      // benchmarking
        || in_v4(octets, [240, 0, 0, 0], 4)) // reserved
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return public_v4(mapped);
    }
    if let Some(inner) = nat64(ip) {
        return public_v4(inner);
    }
    let segments = ip.segments();
    // IPv4-compatible (deprecated) and 6to4 both carry an IPv4 address.
    if segments[..6].iter().all(|segment| *segment == 0)
        && let Some(inner) = v4_of(&ip.octets()[12..16])
    {
        return public_v4(inner);
    }
    if segments[0] == 0x2002
        && let Some(inner) = v4_of(&ip.octets()[2..6])
    {
        return public_v4(inner);
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || (segments[0] == 0x2001 && segments[1] == 0x0db8))
}

/// The IPv4 address a `64:ff9b::/96` NAT64 address carries.
fn nat64(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    (segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0]).then(|| v4_of(&ip.octets()[12..16]))?
}

fn v4_of(bytes: &[u8]) -> Option<Ipv4Addr> {
    let bytes: [u8; 4] = bytes.try_into().ok()?;
    Some(Ipv4Addr::from(bytes))
}

fn in_v4(octets: [u8; 4], base: [u8; 4], bits: u32) -> bool {
    let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
    (u32::from_be_bytes(octets) & mask) == (u32::from_be_bytes(base) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str) -> bool {
        is_public(text.parse().unwrap())
    }

    #[test]
    fn the_refused_classes() {
        for refused in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::127.0.0.1",
            "2002:7f00:1::1",
            "::127.0.0.1",
        ] {
            assert!(!public(refused), "{refused} is not public");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "172.15.0.1",
            "192.169.0.1",
            "100.63.255.254",
            "169.253.0.1",
            "198.17.255.254",
            "2606:4700:4700::1111",
            "64:ff9b::8.8.8.8",
            "::ffff:8.8.8.8",
        ] {
            assert!(public(allowed), "{allowed} is public");
        }
    }

    #[test]
    fn one_private_answer_refuses_the_name() {
        assert!(!all_public(&[
            "8.8.8.8".parse().unwrap(),
            "10.0.0.1".parse().unwrap()
        ]));
        assert!(all_public(&["8.8.8.8".parse().unwrap()]));
        assert!(!all_public(&[]), "no answer is not a public answer");
    }
}
