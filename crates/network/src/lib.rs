//! Per-user libvirt networks, address allocation, MAC assignment, and
//! the Bento nftables table.

mod apply;
mod firewalld;
mod libvirt;
mod mac;
mod machine;
mod nftables;
mod routes;
mod slot;
mod subnet;

use std::net::Ipv4Addr;

pub use apply::{Applier, ApplyError, NftApplier, reload};
pub use bento_types::{Ipv4Prefix, MacAddr, SlotNumber};
pub use firewalld::{Firewalld, FirewalldOutcome};
pub use libvirt::UserNetwork;
pub use mac::mac;
pub use machine::{MachineNetwork, MachineUser, RemoteSlot};
pub use nftables::{FirewallUser, PortRange, PublishedInstance, Ruleset};
pub use routes::{Converged, InterfaceFlag, IpRouteApplier, Route, RouteApplier, converge};
pub use slot::{MAX_SLOT_BITS, MIN_SLOT_BITS, Slots};
pub use subnet::{
    AddressStore, DEFAULT_DNS, GuestNetwork, Plan, SubnetStore, allocate_address, gateway,
};

/// An error from network planning, rendering, or policy application.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid private range")]
    ParseRange(#[source] bento_types::PrefixError),
    #[error("private range {0} is narrower than /24")]
    RangeTooNarrow(Ipv4Prefix),
    #[error("{0} is not an IPv4 /24")]
    NotSlash24(Ipv4Prefix),
    #[error("prefix length /{0} is not an IPv4 prefix")]
    PrefixLength(u8),
    #[error("subnet index {index} is outside 0..{subnets}")]
    SubnetIndex { index: u32, subnets: u32 },
    #[error("subnet {subnet} is outside the private range {range}")]
    SubnetOutsideRange {
        subnet: Ipv4Prefix,
        range: Ipv4Prefix,
    },
    #[error("address {address} is outside subnet {subnet}")]
    AddressOutsideSubnet {
        address: Ipv4Addr,
        subnet: Ipv4Prefix,
    },
    /// Every `/24` in the private range is assigned to a user.
    #[error("no free /24 subnet in the private range")]
    SubnetsExhausted,
    /// Every usable address in the slot is assigned to an instance.
    #[error("no free address in the slot")]
    AddressesExhausted,
    #[error("runner slot prefix /{0} is outside /{MIN_SLOT_BITS}-/{MAX_SLOT_BITS}")]
    SlotPrefix(u8),
    #[error("slot {slot} does not exist at /{bits}")]
    NoSuchSlot { slot: SlotNumber, bits: u8 },
    #[error("slot {0} has more than one next hop; two machines cannot own one slot")]
    DuplicateSlot(SlotNumber),
    #[error("{what} {address} is inside the private range {range}")]
    InsidePrivateRange {
        what: &'static str,
        address: Ipv4Addr,
        range: Ipv4Prefix,
    },
    #[error("route destination {0} is not a runner-slot prefix")]
    NotSlotPrefix(Ipv4Prefix),
    #[error("unsafe interface name {0:?}")]
    InterfaceName(String),
    #[error("duplicate bridge name {0:?}")]
    DuplicateBridge(String),
    #[error("instance address {address} is outside subnet {subnet}")]
    InstanceOutsideSubnet {
        address: Ipv4Addr,
        subnet: Ipv4Prefix,
    },
    #[error("invalid port {port} for instance {address}")]
    Port { port: u16, address: Ipv4Addr },
    #[error("invalid port range {from}-{to} for instance {address}")]
    PortRange {
        from: u16,
        to: u16,
        address: Ipv4Addr,
    },
    #[error("network has no name")]
    EmptyName,
    #[error("string contains a character that XML cannot represent")]
    XmlCharacter,
    #[error("list used subnets")]
    UsedSubnets(#[source] DynError),
    #[error("list used addresses")]
    UsedAddresses(#[source] DynError),
    #[error(transparent)]
    Apply(#[from] ApplyError),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The error of a store view that a caller supplies (`SubnetStore`,
/// `AddressStore`).
pub type DynError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Interface names reach nft and sysctl syntax unescaped, so only a
/// conservative set passes. Linux limits names to 15 bytes.
pub(crate) fn check_interface_name(name: &str) -> Result<()> {
    let safe = (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    if safe {
        Ok(())
    } else {
        Err(Error::InterfaceName(name.to_owned()))
    }
}
