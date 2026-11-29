use std::fmt;

use sha2::{Digest, Sha256};

/// A MAC address in the locally administered unicast range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddr([u8; 6]);

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// Derives the MAC of an instance from its UUID (SPEC 5, 6.2). Bento
/// assigns it, libvirt never does. It is stable across restarts and
/// redefines, which keeps the guest interface name stable.
pub fn mac(instance_uuid: &str) -> MacAddr {
    let digest = Sha256::digest(format!("bento-mac:{instance_uuid}").as_bytes());
    let mut bytes: [u8; 6] = digest[..6].try_into().expect("SHA-256 yields 32 bytes");
    bytes[0] = bytes[0] & !0x01 | 0x02; // unicast, locally administered
    MacAddr(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "8f9c3a1e-2b4d-4e6f-8a9b-0c1d2e3f4a5b";

    #[test]
    fn is_lowercase_hex_unicast_and_locally_administered() {
        for identity in [
            UUID,
            "00000000-0000-0000-0000-000000000000",
            "another-identity",
        ] {
            let text = mac(identity).to_string();
            let octets: Vec<_> = text.split(':').collect();
            assert_eq!(octets.len(), 6, "{text}");
            assert!(
                octets.iter().all(|o| o.len() == 2
                    && o.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                "{text}"
            );
            let first = u8::from_str_radix(octets[0], 16).unwrap();
            assert_eq!(first & 0x01, 0, "multicast bit set in {text}");
            assert_ne!(first & 0x02, 0, "local bit clear in {text}");
        }
    }

    #[test]
    fn is_deterministic_per_uuid() {
        assert_eq!(mac(UUID), mac(UUID));
        assert_ne!(mac(UUID), mac("a different uuid"));
    }

    #[test]
    fn derivation_is_pinned() {
        // A change silently renames the interface of every existing guest.
        assert_eq!(mac(UUID).to_string(), "ba:c9:e6:f9:7c:2b");
    }
}
