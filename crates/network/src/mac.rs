use bento_types::{InstanceId, MacAddr};
use sha2::{Digest, Sha256};

/// Derives the MAC of an instance from its UUID (SPEC 6.1, 9.2). Bento
/// assigns it, libvirt never does. It is stable across restarts and
/// redefines, which keeps the guest interface name stable.
pub fn mac(instance: InstanceId) -> MacAddr {
    let digest = Sha256::digest(format!("bento-mac:{instance}").as_bytes());
    let mut bytes: [u8; 6] = digest[..6].try_into().expect("SHA-256 yields 32 bytes");
    bytes[0] = bytes[0] & !0x01 | 0x02; // unicast, locally administered
    MacAddr::from_octets(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid() -> InstanceId {
        "8f9c3a1e-2b4d-4e6f-8a9b-0c1d2e3f4a5b".parse().unwrap()
    }

    #[test]
    fn is_lowercase_hex_unicast_and_locally_administered() {
        for identity in [uuid(), InstanceId::from_u128(0), InstanceId::from_u128(7)] {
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
        assert_eq!(mac(uuid()), mac(uuid()));
        assert_ne!(mac(uuid()), mac(InstanceId::from_u128(1)));
    }

    #[test]
    fn derivation_is_pinned() {
        // A change silently renames the interface of every existing guest.
        assert_eq!(mac(uuid()).to_string(), "ba:c9:e6:f9:7c:2b");
    }
}
