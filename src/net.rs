//! Addressing, and what one machine's network must look like.
//!
//! Every user has one /24 out of `private_range`, the same on every machine.
//! The deployment divides each /24 into 1, 2, 4 or 8 *slots*, and a machine
//! owns whole slots: it holds the VMs whose addresses fall in them. A VM sees
//! one flat /24; the machines route between slots and answer ARP for them.

use std::fmt::{self, Write};
use std::net::Ipv4Addr;
use std::ops::RangeInclusive;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Context, Result, bail};

/// The IPv4 ranges that are not the internet: this host, private networks,
/// carrier NAT and Tailscale, link-local with its cloud metadata, benchmarks,
/// multicast, and reserved addresses.
const NOT_INTERNET: &str = "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, \
    169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15, \
    224.0.0.0/4, 240.0.0.0/4";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Prefix {
    pub addr: Ipv4Addr,
    pub bits: u8,
}

impl Prefix {
    /// The prefix of `bits` around `addr`, with the host bits cleared.
    pub fn new(addr: impl Into<u32>, bits: u8) -> Self {
        let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
        Self { addr: Ipv4Addr::from(addr.into() & mask), bits }
    }
    pub fn contains(self, addr: Ipv4Addr) -> bool {
        Self::new(addr, self.bits) == Self::new(self.addr, self.bits)
    }
    pub fn host(self, number: u32) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.addr) + number)
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.bits)
    }
}
impl FromStr for Prefix {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        let (addr, bits) = text.split_once('/').context("an address range needs a /length")?;
        let addr: Ipv4Addr = addr.parse().with_context(|| format!("{addr:?}"))?;
        match bits.parse() {
            Ok(bits @ 0..=32) => Ok(Self::new(addr, bits)),
            _ => bail!("/{bits} is not a prefix length"),
        }
    }
}

/// The user /24s of `range`, in order. A user's index names their bridge.
pub fn user_subnets(range: Prefix) -> impl Iterator<Item = Prefix> {
    (0..1_u32 << (24 - range.bits)).map(move |index| Prefix::new(range.host(index << 8), 24))
}

pub fn user_index(range: Prefix, subnet: Prefix) -> u32 {
    (u32::from(subnet.addr) - u32::from(range.addr)) >> 8
}

/// The libvirt network that a user's VMs attach to.
pub fn network_name(index: u32) -> String {
    format!("bento-user-{index}")
}

pub fn gateway(subnet: Prefix) -> Ipv4Addr {
    subnet.host(1)
}

/// How many slots a prefix length of 24 to 27 divides each /24 into.
pub fn slot_count(runner_prefix: u8) -> u32 {
    1 << (runner_prefix - 24)
}

pub fn slot_prefix(subnet: Prefix, runner_prefix: u8, slot: u32) -> Prefix {
    Prefix::new(subnet.host(slot << (32 - runner_prefix)), runner_prefix)
}

/// The host numbers a slot can hand out: not the network address, the
/// gateway, or a broadcast address.
pub fn slot_hosts(runner_prefix: u8, slot: u32) -> RangeInclusive<u32> {
    let width = 1 << (32 - runner_prefix);
    (slot * width + 1).max(2)..=(slot + 1) * width - 2
}

/// Everything a machine needs to know to build its network. These are facts,
/// not commands, so applying them twice changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MachineNetwork {
    pub private_range: Prefix,
    pub runner_prefix: u8,
    /// The /24 of every user.
    pub subnets: Vec<Prefix>,
    /// VMs of this machine with a website, and its port.
    pub published: Vec<(Ipv4Addr, u16)>,
    /// The ports the proxy forwards as they are, on every published VM.
    pub high_ports: (u16, u16),
    /// Slots that other machines own, and where to send their packets.
    pub remote_slots: Vec<(u32, Ipv4Addr)>,
    /// The controller, when it is another machine: its proxy and SSH
    /// frontend reach VMs from this address.
    pub frontends: Vec<Ipv4Addr>,
    /// Addresses that no VM may reach.
    pub management: Vec<Ipv4Addr>,
    /// Networks outside the internet that VMs may reach.
    pub vm_private_access: Vec<Prefix>,
    /// The resolvers of the VMs, open on port 53 even on a private network.
    pub resolvers: Vec<Ipv4Addr>,
}

impl MachineNetwork {
    /// Each user's network: index, bridge, and /24.
    pub fn users(&self) -> impl Iterator<Item = (u32, String, Prefix)> + '_ {
        self.subnets.iter().map(|subnet| {
            let index = user_index(self.private_range, *subnet);
            (index, format!("bento{index}"), *subnet)
        })
    }

    /// The routes to the slots other machines own.
    ///
    /// A /24 prefix has none. Its one slot is the whole subnet, and that
    /// route would replace the one to this machine's own bridge.
    pub fn routes(&self) -> Vec<(Prefix, Ipv4Addr)> {
        if self.runner_prefix == 24 {
            return Vec::new();
        }
        let slots = |subnet: Prefix| {
            let route = move |(slot, hop): &(u32, Ipv4Addr)| {
                (slot_prefix(subnet, self.runner_prefix, *slot), *hop)
            };
            self.remote_slots.iter().map(route)
        };
        self.subnets.iter().copied().flat_map(slots).collect()
    }

    /// The nftables script that replaces Bento's table in one transaction.
    /// The number of rules does not depend on the number of users or VMs.
    pub fn ruleset(&self) -> String {
        let remote: Vec<u32> = self.remote_slots.iter().map(|(slot, _)| *slot).collect();
        let (mut own, mut near, mut far) = (vec![], vec![], vec![]);
        for (_, bridge, subnet) in self.users() {
            own.push(format!("{bridge:?} . {subnet}"));
            for slot in 0..slot_count(self.runner_prefix) {
                let prefix = slot_prefix(subnet, self.runner_prefix, slot);
                if remote.contains(&slot) {
                    far.push(format!("{prefix} . {bridge:?}"));
                } else {
                    near.push(format!("{bridge:?} . {prefix}"));
                }
            }
        }
        let (low, high) = self.high_ports;
        let mut open = Vec::new();
        for (address, port) in &self.published {
            open.push(format!("{address} . {low}-{high}"));
            if !(low..=high).contains(port) {
                open.push(format!("{address} . {port}"));
            }
        }

        let mut text = String::new();
        let mut line = |rule: &str| writeln!(text, "{rule}").expect("write to a String");
        line("table inet bento\ndelete table inet bento\ntable inet bento {");

        line("  # This machine reaches a VM for SSH and on its published ports.");
        line("  chain output {\n    type filter hook output priority filter; policy accept;");
        line("    oifname != \"bento*\" accept");
        line("    ct state established,related accept");
        line("    tcp dport 22 accept");
        rule(&mut line, "ip daddr . tcp dport", &open, "accept");
        line("    drop\n  }");

        line("  # A VM reaches this machine only for the websites it serves.");
        line("  chain input {\n    type filter hook input priority filter; policy accept;");
        line("    iifname != \"bento*\" accept");
        line("    ct state established,related accept");
        line("    icmp type { echo-request, destination-unreachable, time-exceeded } accept");
        line("    tcp dport { 80, 443 } accept");
        line("    drop\n  }");

        line("  chain forward {\n    type filter hook forward priority filter; policy drop;");
        line("    ct state established,related accept");
        line("    # A VM uses only an address this machine gave out.");
        rule(&mut line, "iifname \"bento*\" iifname . ip saddr !=", &near, "drop");
        line("    # No VM reaches a runner.");
        rule(&mut line, "iifname \"bento*\" ip daddr", &texts(&self.management), "drop");
        line("    # A user's own VMs reach each other, here and on other machines.");
        rule(&mut line, "iifname . ip daddr", &own, "accept");
        rule(&mut line, "iifname != \"bento*\" ip saddr . oifname", &far, "accept");
        let frontends = texts(&self.frontends);
        if !frontends.is_empty() {
            line("    # The controller's SSH frontend and proxy.");
            let from = format!("ip saddr {{ {} }} oifname \"bento*\"", frontends.join(", "));
            line(&format!("    {from} tcp dport 22 accept"));
            rule(&mut line, &format!("{from} ip daddr . tcp dport"), &open, "accept");
        }
        line("    # Nobody else's VMs.");
        line(&format!("    iifname \"bento*\" ip daddr {} drop", self.private_range));
        line("    # The private networks the operator opened, and DNS at the VMs' resolvers.");
        let access = texts(&self.vm_private_access);
        rule(&mut line, "iifname \"bento*\" ip daddr", &access, "accept");
        let dns = "meta l4proto { tcp, udp } th dport 53 accept";
        rule(&mut line, "iifname \"bento*\" ip daddr", &texts(&self.resolvers), dns);
        line("    # Everything else a VM may reach is the internet.");
        line(&format!("    iifname \"bento*\" ip daddr != {{ {NOT_INTERNET} }} accept\n  }}"));

        line(
            "  chain postrouting {\n    type nat hook postrouting priority srcnat; policy accept;",
        );
        line(&format!("    ip saddr {0} ip daddr != {0} masquerade\n  }}\n}}", self.private_range));
        text
    }
}

fn texts(items: &[impl ToString]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

/// Writes a rule that matches a set. nftables has no empty set, and a rule
/// over one would never match, so it is left out.
fn rule(line: &mut impl FnMut(&str), matches: &str, set: &[String], verdict: &str) {
    if !set.is_empty() {
        line(&format!("    {matches} {{ {} }} {verdict}", set.join(", ")));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn two_machines() -> MachineNetwork {
        MachineNetwork {
            private_range: "10.100.0.0/16".parse().unwrap(),
            runner_prefix: 25,
            subnets: vec!["10.100.0.0/24".parse().unwrap(), "10.100.7.0/24".parse().unwrap()],
            published: vec![
                ("10.100.0.2".parse().unwrap(), 80),
                ("10.100.7.2".parse().unwrap(), 8080),
            ],
            high_ports: (3000, 9999),
            remote_slots: vec![(1, "192.168.1.2".parse().unwrap())],
            frontends: vec!["192.168.1.9".parse().unwrap()],
            management: vec!["192.168.1.2".parse().unwrap(), "192.168.1.9".parse().unwrap()],
            vm_private_access: vec!["192.168.0.0/16".parse().unwrap()],
            resolvers: vec!["10.0.0.53".parse().unwrap()],
        }
    }

    /// The first rule that matches wins, so what the operator opens comes after
    /// what must stay closed.
    #[test]
    fn private_access_opens_neither_machines_nor_other_users() {
        let text = two_machines().ruleset();
        let at = |rule: &str| text.find(rule).expect(rule);
        let opened = at("ip daddr { 192.168.0.0/16 } accept");
        assert!(at("ip daddr { 192.168.1.2, 192.168.1.9 } drop") < opened);
        assert!(at("ip daddr 10.100.0.0/16 drop") < opened);
        assert!(at("10.100.0.0/16 drop") < at("ip daddr { 10.0.0.53 } meta l4proto"));
    }

    #[test]
    fn slots_divide_a_subnet_without_the_reserved_addresses() {
        let subnet: Prefix = "10.100.3.0/24".parse().unwrap();
        assert_eq!(slot_hosts(24, 0), 2..=254);
        assert_eq!(slot_hosts(25, 0), 2..=126);
        assert_eq!(slot_hosts(25, 1), 129..=254);
        assert_eq!(slot_hosts(27, 7), 225..=254);
        assert_eq!(slot_prefix(subnet, 25, 1).to_string(), "10.100.3.128/25");
        assert_eq!(slot_prefix(subnet, 24, 0), subnet);
    }

    #[test]
    fn prefixes_parse_and_match() {
        let range: Prefix = "10.100.7.9/16".parse().unwrap();
        assert_eq!(range.to_string(), "10.100.0.0/16");
        assert!(range.contains("10.100.255.1".parse().unwrap()));
        assert!(!range.contains("10.101.0.1".parse().unwrap()));
        assert!(Prefix::new(Ipv4Addr::new(1, 2, 3, 4), 0).contains(Ipv4Addr::BROADCAST));
        assert!("10.0.0.0/33".parse::<Prefix>().is_err());
        assert_eq!(user_subnets(range).nth(7).unwrap().to_string(), "10.100.7.0/24");
        assert_eq!(user_index(range, "10.100.7.0/24".parse().unwrap()), 7);
    }

    #[test]
    fn every_user_gets_a_route_to_every_remote_slot() {
        let routes = two_machines().routes();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[1].0.to_string(), "10.100.7.128/25");
        let whole = MachineNetwork {
            runner_prefix: 24,
            remote_slots: vec![(0, "192.168.1.2".parse().unwrap())],
            ..two_machines()
        };
        assert!(whole.routes().is_empty());
    }

    /// nftables refuses a set whose intervals overlap, and one bad rule stops
    /// the whole table from loading.
    #[test]
    fn a_website_port_inside_the_high_range_is_not_listed_twice() {
        let text = two_machines().ruleset();
        assert!(
            text.contains("{ 10.100.0.2 . 3000-9999, 10.100.0.2 . 80, 10.100.7.2 . 3000-9999 }")
        );
    }

    #[test]
    fn a_machine_without_users_still_gets_a_valid_table() {
        let mut network = two_machines();
        network.subnets.clear();
        network.published.clear();
        network.management.clear();
        network.vm_private_access.clear();
        network.resolvers.clear();
        assert!(!network.ruleset().contains("{  }"));
    }
}
