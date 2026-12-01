use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};

use async_trait::async_trait;

use bento_types::SlotNumber;

use crate::slot::Slots;
use crate::{DynError, Error, Ipv4Prefix, Result};

/// Host `.1` of a user `/24` is the bridge address and every instance's
/// gateway (SPEC 6.2).
const GATEWAY_HOST: u32 = 1;

/// Resolvers written into guest network config. No resolver runs on the
/// user bridges, so guests use public ones.
pub const DEFAULT_DNS: [IpAddr; 2] = bento_config::defaults::DNS;

/// Carves the private range into per-user `/24` subnets (SPEC 6.2).
/// Index 0 is the first `/24` of the range, index 1 the second, and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    prefix: Ipv4Prefix,
}

impl Plan {
    /// Parses a private range such as `10.77.0.0/16`.
    pub fn new(private_range: &str) -> Result<Self> {
        let prefix = private_range.parse().map_err(Error::ParseRange)?;
        Self::from_prefix(prefix)
    }

    /// The range must be `/24` or wider.
    pub fn from_prefix(prefix: Ipv4Prefix) -> Result<Self> {
        if prefix.bits > 24 {
            return Err(Error::RangeTooNarrow(prefix));
        }
        Ok(Self {
            prefix: masked(prefix),
        })
    }

    pub fn range(self) -> Ipv4Prefix {
        self.prefix
    }

    /// How many user `/24` subnets the range holds.
    pub fn subnets(self) -> u32 {
        1 << (24 - self.prefix.bits)
    }

    /// The `/24` at a subnet index.
    pub fn subnet(self, index: u32) -> Result<Ipv4Prefix> {
        if index >= self.subnets() {
            return Err(Error::SubnetIndex {
                index,
                subnets: self.subnets(),
            });
        }
        Ok(Ipv4Prefix {
            addr: Ipv4Addr::from(u32::from(self.prefix.addr) + (index << 8)),
            bits: 24,
        })
    }

    /// The index of a user `/24`; the inverse of [`Plan::subnet`].
    pub fn index(self, subnet: Ipv4Prefix) -> Result<u32> {
        require_slash_24(subnet)?;
        let subnet = masked(subnet);
        if !self.prefix.contains(subnet.addr) {
            return Err(Error::SubnetOutsideRange {
                subnet,
                range: self.prefix,
            });
        }
        Ok((u32::from(subnet.addr) - u32::from(self.prefix.addr)) >> 8)
    }

    /// The lowest free `/24`; a subnet freed by a deleted user is reused.
    pub async fn allocate<S: SubnetStore + ?Sized>(self, store: &S) -> Result<Ipv4Prefix> {
        let used = store.used_subnets().await.map_err(Error::UsedSubnets)?;
        let taken: HashSet<u32> = used
            .into_iter()
            .filter_map(|subnet| self.index(subnet).ok())
            .collect();
        (0..self.subnets())
            .find(|index| !taken.contains(index))
            .map_or(Err(Error::SubnetsExhausted), |index| self.subnet(index))
    }
}

/// The `/24` of every existing user (`users.subnet`).
#[async_trait]
pub trait SubnetStore: Send + Sync {
    async fn used_subnets(&self) -> std::result::Result<Vec<Ipv4Prefix>, DynError>;
}

/// The address of every instance inside one user subnet
/// (`instances.address`).
#[async_trait]
pub trait AddressStore: Send + Sync {
    async fn used_addresses(
        &self,
        subnet: Ipv4Prefix,
    ) -> std::result::Result<Vec<Ipv4Addr>, DynError>;
}

/// Picks the lowest free address inside one runner slot (SPEC 6.2; no
/// DHCP). The slot bounds the choice so the address alone names the owning
/// runner (MULTI-NODE 7.3). [`Slots::assignable`] holds the exclusions.
pub async fn allocate_address<S: AddressStore + ?Sized>(
    store: &S,
    subnet: Ipv4Prefix,
    slots: Slots,
    slot: SlotNumber,
) -> Result<Ipv4Addr> {
    require_slash_24(subnet)?;
    let hosts = slots.assignable(slot)?;
    let used: HashSet<Ipv4Addr> = store
        .used_addresses(subnet)
        .await
        .map_err(Error::UsedAddresses)?
        .into_iter()
        .collect();
    let base = u32::from(masked(subnet).addr);
    hosts
        .map(|host| Ipv4Addr::from(base + u32::from(host)))
        .find(|address| !used.contains(address))
        .ok_or(Error::AddressesExhausted)
}

/// The `.1` bridge address of a user `/24`.
pub fn gateway(subnet: Ipv4Prefix) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(masked(subnet).addr) + GATEWAY_HOST)
}

/// What cloud-init writes into one guest's network config (SPEC 5.2, 6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestNetwork {
    /// The instance address with the `/24` prefix length.
    pub address: Ipv4Prefix,
    pub gateway: Ipv4Addr,
    pub dns: Vec<IpAddr>,
}

impl GuestNetwork {
    /// `None` selects [`DEFAULT_DNS`]; `Some(&[])` keeps an empty list.
    pub fn new(subnet: Ipv4Prefix, address: Ipv4Addr, dns: Option<&[IpAddr]>) -> Result<Self> {
        require_slash_24(subnet)?;
        if !subnet.contains(address) {
            return Err(Error::AddressOutsideSubnet { address, subnet });
        }
        Ok(Self {
            address: Ipv4Prefix {
                addr: address,
                bits: 24,
            },
            gateway: gateway(subnet),
            dns: dns.unwrap_or(&DEFAULT_DNS).to_vec(),
        })
    }
}

pub(crate) fn require_slash_24(prefix: Ipv4Prefix) -> Result<()> {
    if prefix.bits == 24 {
        Ok(())
    } else {
        Err(Error::NotSlash24(prefix))
    }
}

/// The prefix with its host bits cleared.
pub(crate) fn masked(prefix: Ipv4Prefix) -> Ipv4Prefix {
    let mask = match prefix.bits {
        0 => 0,
        bits @ 1..=32 => u32::MAX << (32 - bits),
        _ => 0,
    };
    Ipv4Prefix {
        addr: Ipv4Addr::from(u32::from(prefix.addr) & mask),
        bits: prefix.bits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSubnetStore(Vec<Ipv4Prefix>);

    #[async_trait]
    impl SubnetStore for FakeSubnetStore {
        async fn used_subnets(&self) -> std::result::Result<Vec<Ipv4Prefix>, DynError> {
            Ok(self.0.clone())
        }
    }

    #[derive(Default)]
    struct FakeAddressStore(Vec<Ipv4Addr>);

    #[async_trait]
    impl AddressStore for FakeAddressStore {
        async fn used_addresses(
            &self,
            _subnet: Ipv4Prefix,
        ) -> std::result::Result<Vec<Ipv4Addr>, DynError> {
            Ok(self.0.clone())
        }
    }

    fn prefix(cidr: &str) -> Ipv4Prefix {
        cidr.parse().unwrap()
    }

    fn host(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 77, 3, last)
    }

    #[test]
    fn plan_new_accepts_24_or_wider_and_masks_host_bits() {
        let cases = [
            ("10.77.0.0/16", Some(256)),
            ("192.168.7.0/24", Some(1)),
            ("10.0.0.0/8", Some(65_536)),
            ("10.77.3.9/16", Some(256)),
            ("10.77.0.0/25", None),
            ("fd00::/64", None),
            ("not-a-cidr", None),
        ];
        for (cidr, subnets) in cases {
            let plan = Plan::new(cidr);
            assert_eq!(plan.as_ref().ok().map(|p| p.subnets()), subnets, "{cidr}");
        }
        assert_eq!(
            Plan::new("10.77.3.9/16").unwrap().range(),
            prefix("10.77.0.0/16")
        );
    }

    #[test]
    fn plan_maps_index_to_subnet_and_back() {
        let plan = Plan::new("10.77.0.0/16").unwrap();
        for (index, want) in [
            (0, "10.77.0.0/24"),
            (1, "10.77.1.0/24"),
            (255, "10.77.255.0/24"),
        ] {
            let subnet = plan.subnet(index).unwrap();
            assert_eq!(subnet.to_string(), want);
            assert_eq!(plan.index(subnet).unwrap(), index);
        }
        assert!(matches!(
            plan.subnet(256),
            Err(Error::SubnetIndex {
                index: 256,
                subnets: 256
            })
        ));
    }

    #[test]
    fn plan_index_rejects_outside_range_and_non_24() {
        let plan = Plan::new("10.77.0.0/16").unwrap();
        for cidr in ["10.78.0.0/24", "192.168.1.0/24", "10.77.0.0/16"] {
            assert!(plan.index(prefix(cidr)).is_err(), "{cidr}");
        }
    }

    #[tokio::test]
    async fn plan_allocate_takes_the_lowest_free_subnet() {
        let plan = Plan::new("10.77.0.0/22").unwrap();
        let all = [
            "10.77.0.0/24",
            "10.77.1.0/24",
            "10.77.2.0/24",
            "10.77.3.0/24",
        ];
        let cases: [(&str, &[&str], Option<&str>); 5] = [
            ("empty range", &[], Some("10.77.0.0/24")),
            ("lowest free", &all[..2], Some("10.77.2.0/24")),
            (
                "reuse freed gap",
                &["10.77.0.0/24", "10.77.2.0/24"],
                Some("10.77.1.0/24"),
            ),
            (
                "foreign subnet ignored",
                &["192.168.0.0/24"],
                Some("10.77.0.0/24"),
            ),
            ("exhausted", &all, None),
        ];
        for (name, used, want) in cases {
            let store = FakeSubnetStore(used.iter().map(|cidr| prefix(cidr)).collect());
            match (plan.allocate(&store).await, want) {
                (Ok(got), Some(want)) => assert_eq!(got.to_string(), want, "{name}"),
                (Err(Error::SubnetsExhausted), None) => {}
                (other, _) => panic!("{name}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn allocate_address_takes_the_lowest_free_host() {
        let subnet = prefix("10.77.3.0/24");
        let full: Vec<_> = (2..=254).map(host).collect();
        let cases: [(&str, Vec<Ipv4Addr>, Option<Ipv4Addr>); 5] = [
            ("first is .2, not the gateway", vec![], Some(host(2))),
            ("skips used", vec![host(2), host(3)], Some(host(4))),
            ("reuses a freed gap", vec![host(2), host(4)], Some(host(3))),
            (
                "all but last",
                full[..full.len() - 1].to_vec(),
                Some(host(254)),
            ),
            ("exhausted", full, None),
        ];
        for (name, used, want) in cases {
            let slots = Slots::new(24).unwrap();
            match (
                allocate_address(&FakeAddressStore(used), subnet, slots, SlotNumber(0)).await,
                want,
            ) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "{name}"),
                (Err(Error::AddressesExhausted), None) => {}
                (other, _) => panic!("{name}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn allocate_address_rejects_non_slash_24() {
        let result = allocate_address(
            &FakeAddressStore::default(),
            prefix("10.77.0.0/16"),
            Slots::new(24).unwrap(),
            SlotNumber(0),
        )
        .await;
        assert!(matches!(result, Err(Error::NotSlash24(_))));
    }

    #[tokio::test]
    async fn allocate_address_stays_inside_its_slot() {
        // MULTI-NODE 7.1: at /25 the slots never hand out each other's
        // addresses or a subprefix boundary.
        let subnet = prefix("10.100.1.0/24");
        let slots = Slots::new(25).unwrap();
        let at = |last| Ipv4Addr::new(10, 100, 1, last);
        let empty = FakeAddressStore::default();
        assert_eq!(
            allocate_address(&empty, subnet, slots, SlotNumber(0))
                .await
                .unwrap(),
            at(2)
        );
        assert_eq!(
            allocate_address(&empty, subnet, slots, SlotNumber(1))
                .await
                .unwrap(),
            at(129)
        );

        let full_low = FakeAddressStore((2..=126).map(at).collect());
        assert!(matches!(
            allocate_address(&full_low, subnet, slots, SlotNumber(0)).await,
            Err(Error::AddressesExhausted)
        ));
        assert_eq!(
            allocate_address(&full_low, subnet, slots, SlotNumber(1))
                .await
                .unwrap(),
            at(129)
        );
        assert!(
            allocate_address(&empty, subnet, slots, SlotNumber(2))
                .await
                .is_err()
        );
    }

    #[test]
    fn gateway_is_dot_one() {
        assert_eq!(gateway(prefix("10.77.3.0/24")), host(1));
    }

    #[test]
    fn guest_network_carries_the_slash_24_and_gateway() {
        let subnet = prefix("10.77.3.0/24");
        let network = GuestNetwork::new(subnet, host(2), None).unwrap();
        assert_eq!(network.address.to_string(), "10.77.3.2/24");
        assert_eq!(network.gateway, host(1));
        assert_eq!(network.dns, DEFAULT_DNS);
        assert!(GuestNetwork::new(subnet, Ipv4Addr::new(10, 77, 4, 2), None).is_err());
        assert!(
            GuestNetwork::new(subnet, host(2), Some(&[]))
                .unwrap()
                .dns
                .is_empty()
        );
    }
}
