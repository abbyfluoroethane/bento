//! How a user `/24` divides into runner slots (MULTI-NODE 7.1).
//!
//! Slot ownership is deployment-wide: the runner owning slot 1 owns slot 1
//! of every user, so address-to-runner is arithmetic (MULTI-NODE 7.2, 7.3).
//! Guests never learn about slots; they keep the `/24` and `.1` gateway
//! and the owning runner answers ARP for remote addresses (MULTI-NODE 8.1).

use std::net::Ipv4Addr;
use std::ops::RangeInclusive;

use crate::subnet::{masked, require_slash_24};
use bento_types::SlotNumber;

use crate::{Error, Ipv4Prefix, Result};

/// The narrowest and widest slot prefix supported (MULTI-NODE 17).
pub const MIN_SLOT_BITS: u8 = 24;
pub const MAX_SLOT_BITS: u8 = 27;

/// Lowest and highest host octets a `/24` can assign; `.1` is the gateway.
const FIRST_HOST: u32 = 2;
const LAST_HOST: u32 = 254;

/// The deployment-wide slot division. `/24` is a single slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slots {
    bits: u8,
}

impl Slots {
    pub fn new(bits: u8) -> Result<Self> {
        if (MIN_SLOT_BITS..=MAX_SLOT_BITS).contains(&bits) {
            Ok(Self { bits })
        } else {
            Err(Error::SlotPrefix(bits))
        }
    }

    pub fn bits(self) -> u8 {
        self.bits
    }

    /// Slots per user `/24`: 1, 2, 4, or 8.
    pub fn count(self) -> u32 {
        1 << (self.bits - MIN_SLOT_BITS)
    }

    /// Addresses per slot, boundaries included.
    fn width(self) -> u32 {
        1 << (32 - self.bits)
    }

    /// The routed prefix of one slot, e.g. `10.100.1.128/25` for slot 1 at
    /// `/25`.
    pub fn prefix(self, subnet: Ipv4Prefix, slot: SlotNumber) -> Result<Ipv4Prefix> {
        require_slash_24(subnet)?;
        self.check(slot)?;
        let base = u32::from(masked(subnet).addr);
        Ok(Ipv4Prefix {
            addr: Ipv4Addr::from(base + slot.get() * self.width()),
            bits: self.bits,
        })
    }

    /// The slot whose prefix holds an address. An address allocated before
    /// subdivision keeps its value and joins this slot (MULTI-NODE 7.1).
    pub fn slot_of(self, subnet: Ipv4Prefix, address: Ipv4Addr) -> Result<SlotNumber> {
        require_slash_24(subnet)?;
        if !subnet.contains(address) {
            return Err(Error::AddressOutsideSubnet { address, subnet });
        }
        Ok(SlotNumber((u32::from(address) & 0xff) / self.width()))
    }

    /// The host octets a new allocation may use in a slot.
    ///
    /// Excluded: the `/24` network, the `.1` gateway, the `/24` broadcast,
    /// and the first and last address of every subprefix (MULTI-NODE 7.1).
    /// Existing addresses are grandfathered; this bounds new ones only.
    pub fn assignable(self, slot: SlotNumber) -> Result<RangeInclusive<u8>> {
        self.check(slot)?;
        let first = slot.get() * self.width();
        let last = first + self.width() - 1;
        let low = (first + 1).max(FIRST_HOST);
        let high = (last - 1).min(LAST_HOST);
        // Both bounds are at most 254.
        Ok(low as u8..=high as u8)
    }

    /// How many addresses a slot can assign to new instances.
    pub fn capacity(self, slot: SlotNumber) -> Result<u32> {
        let hosts = self.assignable(slot)?;
        Ok(u32::from(*hosts.end()) + 1 - u32::from(*hosts.start()))
    }

    fn check(self, slot: SlotNumber) -> Result<()> {
        if slot.get() < self.count() {
            Ok(())
        } else {
            Err(Error::NoSuchSlot {
                slot,
                bits: self.bits,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(cidr: &str) -> Ipv4Prefix {
        cidr.parse().unwrap()
    }

    #[test]
    fn new_accepts_only_24_to_27() {
        for bits in [0, 8, 16, 23, 28, 32] {
            assert!(Slots::new(bits).is_err(), "/{bits}");
        }
        for bits in 24..=27 {
            assert!(Slots::new(bits).is_ok(), "/{bits}");
        }
    }

    #[test]
    fn count_doubles_with_each_bit() {
        for (bits, want) in [(24, 1), (25, 2), (26, 4), (27, 8)] {
            assert_eq!(Slots::new(bits).unwrap().count(), want, "/{bits}");
        }
    }

    #[test]
    fn prefixes_match_the_spec_table() {
        let slots = Slots::new(26).unwrap();
        let subnet = prefix("10.100.7.0/24");
        let want = [
            "10.100.7.0/26",
            "10.100.7.64/26",
            "10.100.7.128/26",
            "10.100.7.192/26",
        ];
        for (slot, want) in (0..).map(SlotNumber).zip(want) {
            assert_eq!(slots.prefix(subnet, slot).unwrap().to_string(), want);
        }
        assert!(matches!(
            slots.prefix(subnet, SlotNumber(4)),
            Err(Error::NoSuchSlot {
                slot: SlotNumber(4),
                bits: 26
            })
        ));
    }

    #[test]
    fn a_slash_24_is_one_slot_covering_the_subnet() {
        let slots = Slots::new(24).unwrap();
        assert_eq!(
            slots
                .prefix(prefix("10.100.1.0/24"), SlotNumber(0))
                .unwrap()
                .to_string(),
            "10.100.1.0/24"
        );
        assert_eq!(slots.assignable(SlotNumber(0)).unwrap(), 2..=254);
        assert_eq!(slots.capacity(SlotNumber(0)).unwrap(), 253);
    }

    #[test]
    fn capacities_meet_the_spec_minimums() {
        for (bits, minimum) in [(24u8, 253u32), (25, 125), (26, 61), (27, 29)] {
            let slots = Slots::new(bits).unwrap();
            for slot in (0..slots.count()).map(SlotNumber) {
                let capacity = slots.capacity(slot).unwrap();
                assert!(capacity >= minimum, "/{bits} slot {slot} holds {capacity}");
            }
        }
    }

    #[test]
    fn assignable_excludes_every_boundary_at_25() {
        let slots = Slots::new(25).unwrap();
        assert_eq!(slots.assignable(SlotNumber(0)).unwrap(), 2..=126);
        assert_eq!(slots.assignable(SlotNumber(1)).unwrap(), 129..=254);
    }

    #[test]
    fn slot_of_finds_the_slot_holding_an_address() {
        let subnet = prefix("10.100.1.0/24");
        let cases = [
            (24u8, 5u8, 0u32),
            (24, 200, 0),
            (25, 127, 0),
            (25, 128, 1),
            (26, 63, 0),
            (26, 64, 1),
            (26, 191, 2),
            (26, 192, 3),
            (27, 31, 0),
            (27, 32, 1),
            (27, 224, 7),
        ];
        for (bits, host, want) in cases {
            let address = Ipv4Addr::new(10, 100, 1, host);
            let got = Slots::new(bits).unwrap().slot_of(subnet, address).unwrap();
            assert_eq!(got, SlotNumber(want), "/{bits} {address}");
        }
    }

    #[test]
    fn slot_of_grandfathers_a_boundary_address() {
        // MULTI-NODE 7.1: .63, .64, .127, .128 keep their value and join
        // one slot, though a new allocation would never pick them.
        let subnet = prefix("10.100.1.0/24");
        let slots = Slots::new(26).unwrap();
        for (host, want) in [(63u8, 0u32), (64, 1), (127, 1), (128, 2)] {
            let slot = slots
                .slot_of(subnet, Ipv4Addr::new(10, 100, 1, host))
                .unwrap();
            assert_eq!(slot, SlotNumber(want), ".{host}");
            assert!(!slots.assignable(slot).unwrap().contains(&host), ".{host}");
        }
    }

    #[test]
    fn slot_of_rejects_an_address_outside_the_subnet() {
        let slots = Slots::new(25).unwrap();
        let result = slots.slot_of(prefix("10.100.1.0/24"), Ipv4Addr::new(10, 100, 2, 5));
        assert!(matches!(result, Err(Error::AddressOutsideSubnet { .. })));
    }

    #[test]
    fn every_host_is_assignable_or_a_reserved_boundary() {
        for bits in MIN_SLOT_BITS..=MAX_SLOT_BITS {
            let slots = Slots::new(bits).unwrap();
            let subnet = prefix("10.100.1.0/24");
            let width = slots.width();
            for host in 0..=255u32 {
                let address = Ipv4Addr::new(10, 100, 1, host as u8);
                let slot = slots.slot_of(subnet, address).unwrap();
                let assignable = slots.assignable(slot).unwrap().contains(&(host as u8));
                let boundary = host % width == 0 || host % width == width - 1;
                let reserved = host == 0 || host == 1 || host == 255;
                assert_eq!(assignable, !(boundary || reserved), "/{bits} .{host}");
            }
        }
    }
}
