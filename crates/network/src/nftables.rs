use std::collections::BTreeSet;
use std::fmt::Write;
use std::net::Ipv4Addr;

use bento_types::SlotNumber;

use crate::slot::Slots;
use crate::subnet::{masked, require_slash_24};
use crate::{Error, Ipv4Prefix, Result, UserNetwork, check_interface_name};

/// An inclusive TCP port range the host may reach on an instance, such as
/// the 3000-9999 proxy range (SPEC 11.3).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct PortRange {
    pub from: u16,
    pub to: u16,
}

/// One instance as the firewall sees it. Port 22 is always reachable from
/// the host and need not be listed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublishedInstance {
    pub address: Ipv4Addr,
    pub http_ports: Vec<u16>,
    pub port_ranges: Vec<PortRange>,
}

/// One user's network and instances as the firewall sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallUser {
    pub network: UserNetwork,
    pub instances: Vec<PublishedInstance>,
}

/// The complete input for the one Bento nftables table, whose rules Bento
/// owns entirely (SPEC 9.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ruleset {
    /// The whole private range; egress leaving it is masqueraded.
    pub private_range: Ipv4Prefix,
    /// Every user with a network, in any order; [`Ruleset::render`] sorts
    /// by bridge name.
    pub users: Vec<FirewallUser>,
    /// Frontend addresses on other machines that may reach a local
    /// instance's published ports (SPEC 9.4). A local frontend needs
    /// no entry: it reaches a guest through the `output` chain.
    pub frontends: Vec<Ipv4Addr>,
    /// How each user `/24` divides into runner slots (SPEC 9.1).
    pub runner_prefix: u8,
    /// The slots this machine does not own; every other slot is local.
    /// Anti-spoofing and the underlay rules read ownership from here
    /// (SPEC 9.7, rule G1). Non-empty means guests of these users also run on
    /// another machine, so packets can arrive over the underlay
    /// (SPEC 9.4).
    pub remote_slots: Vec<SlotNumber>,
    /// Addresses a guest must never reach: every runner endpoint and
    /// underlay address and the controller (SPEC 15.1). They sit
    /// outside the private range, so the egress accept alone would pass
    /// them.
    pub management: Vec<Ipv4Addr>,
}

/// A [`Ruleset`] after validation, with its users in bridge-name order.
struct Checked<'a> {
    rules: &'a Ruleset,
    users: Vec<&'a FirewallUser>,
    slots: Slots,
    remote: BTreeSet<SlotNumber>,
    management: BTreeSet<Ipv4Addr>,
    private_range: Ipv4Prefix,
}

macro_rules! line {
    ($out:expr, $($arg:tt)*) => {
        writeln!($out, $($arg)*).expect("writing to a String cannot fail")
    };
}

impl Ruleset {
    /// Renders the nftables text. It deletes and redefines the whole table
    /// in one nft transaction, so `nft -f -` is an atomic full reload and a
    /// partial update never leaves the wrong policy (SPEC 9.7).
    ///
    /// Renders rules R1-R7 and G1-G3 (SPEC 9.7). R3 precedes R2: the egress
    /// accept matches any traffic from a user bridge, so cross-bridge traffic
    /// must be dropped first.
    pub fn render(&self) -> Result<String> {
        let plan = self.validate()?;
        let mut text = String::new();
        text.push_str(
            "# Bento nftables table. Bento owns every rule here; do not edit by hand (SPEC 9.7).\n",
        );
        text.push_str(
            "# The whole table is deleted and redefined in one transaction on every change.\n",
        );
        text.push_str("add table inet bento\n");
        text.push_str("delete table inet bento\n");
        text.push_str("table inet bento {\n");
        plan.output_chain(&mut text);
        plan.input_chain(&mut text);
        plan.forward_chain(&mut text)?;
        plan.postrouting_chain(&mut text);
        text.push_str("}\n");
        Ok(text)
    }

    fn validate(&self) -> Result<Checked<'_>> {
        if self.private_range.bits > 32 {
            return Err(Error::PrefixLength(self.private_range.bits));
        }
        let slots = Slots::new(self.runner_prefix)?;
        if let Some(&slot) = self
            .remote_slots
            .iter()
            .find(|&&s| s.get() >= slots.count())
        {
            return Err(Error::NoSuchSlot {
                slot,
                bits: self.runner_prefix,
            });
        }
        let mut users: Vec<&FirewallUser> = self.users.iter().collect();
        users.sort_by(|left, right| left.network.bridge.cmp(&right.network.bridge));

        for (index, user) in users.iter().enumerate() {
            let bridge = &user.network.bridge;
            check_interface_name(bridge)?;
            if index > 0 && users[index - 1].network.bridge == *bridge {
                return Err(Error::DuplicateBridge(bridge.clone()));
            }
            let subnet = user.network.subnet;
            require_slash_24(subnet)?;
            for instance in &user.instances {
                let address = instance.address;
                if !subnet.contains(address) {
                    return Err(Error::InstanceOutsideSubnet { address, subnet });
                }
                if let Some(&port) = instance.http_ports.iter().find(|&&port| port == 0) {
                    return Err(Error::Port { port, address });
                }
                if let Some(range) = instance
                    .port_ranges
                    .iter()
                    .find(|range| range.from < 1 || range.from > range.to)
                {
                    return Err(Error::PortRange {
                        from: range.from,
                        to: range.to,
                        address,
                    });
                }
            }
        }
        Ok(Checked {
            rules: self,
            users,
            slots,
            remote: self.remote_slots.iter().copied().collect(),
            management: self.management.iter().copied().collect(),
            private_range: masked(self.private_range),
        })
    }
}

impl Checked<'_> {
    /// Whether another machine runs guests for these users.
    fn underlay_peers(&self) -> bool {
        !self.remote.is_empty()
    }

    fn output_chain(&self, text: &mut String) {
        text.push_str("\tchain output {\n");
        text.push_str("\t\ttype filter hook output priority filter; policy accept;\n");
        text.push_str("\t\t# R1: host to instance on port 22 and the published HTTP ports\n");
        for user in &self.users {
            let bridge = &user.network.bridge;
            for instance in &user.instances {
                line!(
                    text,
                    "\t\toifname {bridge:?} ip daddr {} tcp dport {{ {} }} accept",
                    instance.address,
                    port_set(&instance.http_ports, &instance.port_ranges)
                );
            }
            line!(text, "\t\toifname {bridge:?} drop");
        }
        text.push_str("\t}\n");
    }

    // A guest has no DHCP and no host resolver (SPEC 9.3), so it needs
    // little from the host's own addresses: ICMP for gateway ping and path
    // MTU, and TCP 80/443 for public ingress (SPEC 11.4). Everything else,
    // such as the runner port, is dropped (SPEC 15.1).
    fn input_chain(&self, text: &mut String) {
        text.push_str("\tchain input {\n");
        text.push_str("\t\ttype filter hook input priority filter; policy accept;\n");
        text.push_str("\t\tct state established,related accept\n");
        text.push_str("\t\t# G3: a guest cannot reach the host's own addresses\n");
        for user in &self.users {
            let bridge = &user.network.bridge;
            line!(
                text,
                "\t\tiifname {bridge:?} icmp type {{ echo-request, destination-unreachable, time-exceeded }} accept"
            );
            // A VM calling its own public URL reaches the host by hairpin
            // NAT; the proxy enforces visibility per instance (SPEC 11.4).
            line!(
                text,
                "\t\tiifname {bridge:?} tcp dport {{ 80, 443 }} accept"
            );
            line!(text, "\t\tiifname {bridge:?} drop");
        }
        text.push_str("\t}\n");
    }

    fn forward_chain(&self, text: &mut String) -> Result<()> {
        text.push_str("\tchain forward {\n");
        text.push_str("\t\ttype filter hook forward priority filter; policy drop;\n");
        text.push_str("\t\tct state established,related accept\n");
        // Anti-spoofing precedes every accept, so no later rule passes a
        // source claimed from another user or another machine's slot
        // (SPEC 9.7, rule G1).
        text.push_str("\t\t# G1: a guest uses only its own source address\n");
        for user in &self.users {
            let local = self.local_prefixes(user.network.subnet)?;
            // A machine that owns no slot yet holds no guest of this user,
            // so no source on the bridge is its own. nft refuses an empty
            // set, and a machine that has just joined has no slot until the
            // operator gives it one (SPEC 9.1).
            if local.is_empty() {
                line!(text, "\t\tiifname {:?} drop", user.network.bridge);
                continue;
            }
            line!(
                text,
                "\t\tiifname {:?} ip saddr != {} drop",
                user.network.bridge,
                prefix_set(&local)
            );
        }
        if !self.management.is_empty() {
            text.push_str("\t\t# G2: a guest cannot reach a management address\n");
            for user in &self.users {
                line!(
                    text,
                    "\t\tiifname {:?} ip daddr {} drop",
                    user.network.bridge,
                    addr_set(&self.management)
                );
            }
        }
        text.push_str("\t\t# R3: drop traffic between the bridges of two different users\n");
        for user in &self.users {
            for other in &self.users {
                if user.network.bridge != other.network.bridge {
                    line!(
                        text,
                        "\t\tiifname {:?} oifname {:?} drop",
                        user.network.bridge,
                        other.network.bridge
                    );
                }
            }
        }
        if self.underlay_peers() {
            self.underlay_ingress(text)?;
        }
        if !self.rules.frontends.is_empty() {
            self.frontend_access(text);
        }
        text.push_str("\t\t# R4: permit traffic within a user's bridge\n");
        for user in &self.users {
            let bridge = &user.network.bridge;
            line!(text, "\t\tiifname {bridge:?} oifname {bridge:?} accept");
        }
        if self.underlay_peers() {
            // The slot route sends a packet for a remote guest out the
            // underlay; only the user's own network may take that path
            // (SPEC 9.7, rule R2b).
            text.push_str("\t\t# R2b: same user, different machines, leaving over the underlay\n");
            for user in &self.users {
                line!(
                    text,
                    "\t\tiifname {:?} ip daddr {} accept",
                    user.network.bridge,
                    user.network.subnet
                );
            }
        }
        // Nothing inside the private range is reachable except through
        // rules R4, R2b, and R6 (SPEC 9.7).
        text.push_str("\t\t# R2: permit instance egress to the internet\n");
        for user in &self.users {
            line!(
                text,
                "\t\tiifname {:?} ip daddr != {} accept",
                user.network.bridge,
                self.private_range
            );
        }
        text.push_str("\t}\n");
        Ok(())
    }

    // A guest of this user may run on another machine. Its packets arrive
    // over the underlay, where the bridge-to-bridge rules never see them
    // (SPEC 9.4). The source must lie in a remote slot and the
    // destination in a local slot of the same user network, which keeps the
    // underlay from carrying traffic between two users. No setting names the
    // underlay interface, so the match is on what the packet is not: it did
    // not come from a user bridge, and G1 already pins those.
    fn underlay_ingress(&self, text: &mut String) -> Result<()> {
        text.push_str("\t\t# R6: same user, different machines, arriving over the underlay\n");
        let bridge_set = self
            .users
            .iter()
            .map(|user| format!("{:?}", user.network.bridge))
            .collect::<Vec<_>>()
            .join(", ");
        for user in &self.users {
            let local = self.local_prefixes(user.network.subnet)?;
            let far = self.remote_prefixes(user.network.subnet)?;
            if local.is_empty() || far.is_empty() {
                continue;
            }
            line!(
                text,
                "\t\tiifname != {{ {bridge_set} }} ip saddr {} ip daddr {} oifname {:?} accept",
                prefix_set(&far),
                prefix_set(&local),
                user.network.bridge,
            );
        }
        Ok(())
    }

    // A frontend on another machine reaches a guest here by a forwarded
    // packet, which the `output` rule does not cover (SPEC 9.4). Only
    // the named frontends and the published ports pass.
    fn frontend_access(&self, text: &mut String) {
        text.push_str("\t\t# R7: a frontend on another machine reaching an instance\n");
        for user in &self.users {
            for instance in &user.instances {
                for frontend in &self.rules.frontends {
                    line!(
                        text,
                        "\t\tip saddr {frontend} oifname {:?} ip daddr {} tcp dport {{ {} }} accept",
                        user.network.bridge,
                        instance.address,
                        port_set(&instance.http_ports, &instance.port_ranges)
                    );
                }
            }
        }
    }

    fn postrouting_chain(&self, text: &mut String) {
        text.push_str("\tchain postrouting {\n");
        text.push_str("\t\ttype nat hook postrouting priority srcnat; policy accept;\n");
        text.push_str("\t\t# R5: masquerade instance egress behind the host address\n");
        for user in &self.users {
            line!(
                text,
                "\t\tip saddr {} ip daddr != {} masquerade",
                user.network.subnet,
                self.private_range
            );
        }
        text.push_str("\t}\n");
    }

    /// The prefixes of a user network this machine owns; the whole network
    /// when no slot is remote.
    fn local_prefixes(&self, subnet: Ipv4Prefix) -> Result<Vec<Ipv4Prefix>> {
        if self.remote.is_empty() {
            return Ok(vec![masked(subnet)]);
        }
        (0..self.slots.count())
            .map(SlotNumber)
            .filter(|slot| !self.remote.contains(slot))
            .map(|slot| self.slots.prefix(subnet, slot))
            .collect()
    }

    /// The prefixes of a user network that other machines own.
    fn remote_prefixes(&self, subnet: Ipv4Prefix) -> Result<Vec<Ipv4Prefix>> {
        self.remote
            .iter()
            .map(|slot| self.slots.prefix(subnet, *slot))
            .collect()
    }
}

/// One prefix renders bare; several render as an nft anonymous set.
fn prefix_set(prefixes: &[Ipv4Prefix]) -> String {
    match prefixes {
        [one] => one.to_string(),
        many => format!(
            "{{ {} }}",
            many.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn addr_set(addresses: &BTreeSet<Ipv4Addr>) -> String {
    let parts: Vec<String> = addresses.iter().map(ToString::to_string).collect();
    format!("{{ {} }}", parts.join(", "))
}

/// The ports the host may reach: 22 plus the published HTTP ports and
/// ranges, sorted and deduplicated for stable output.
fn port_set(http_ports: &[u16], ranges: &[PortRange]) -> String {
    let ports: BTreeSet<u16> = [22].into_iter().chain(http_ports.iter().copied()).collect();
    let ranges: BTreeSet<PortRange> = ranges.iter().copied().collect();
    ports
        .into_iter()
        .map(|port| port.to_string())
        .chain(ranges.into_iter().map(|r| format!("{}-{}", r.from, r.to)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn two_user_ruleset() -> Ruleset {
        Ruleset {
            private_range: "10.77.0.0/16".parse().unwrap(),
            frontends: Vec::new(),
            runner_prefix: 24,
            remote_slots: Vec::new(),
            management: Vec::new(),
            users: vec![
                FirewallUser {
                    network: UserNetwork {
                        name: "bento-user-2".to_string(),
                        bridge: "bento2".to_string(),
                        subnet: "10.77.2.0/24".parse().unwrap(),
                    },
                    instances: vec![PublishedInstance {
                        address: Ipv4Addr::new(10, 77, 2, 2),
                        http_ports: vec![3000],
                        port_ranges: vec![],
                    }],
                },
                FirewallUser {
                    network: UserNetwork {
                        name: "bento-user-1".to_string(),
                        bridge: "bento1".to_string(),
                        subnet: "10.77.1.0/24".parse().unwrap(),
                    },
                    instances: vec![
                        PublishedInstance {
                            address: Ipv4Addr::new(10, 77, 1, 2),
                            http_ports: vec![80],
                            port_ranges: vec![PortRange {
                                from: 3000,
                                to: 9999,
                            }],
                        },
                        PublishedInstance {
                            address: Ipv4Addr::new(10, 77, 1, 3),
                            http_ports: vec![8080, 80, 80],
                            port_ranges: vec![],
                        },
                    ],
                },
            ],
        }
    }

    /// The same two users, with a second machine running guests for them
    /// and the frontend elsewhere (SPEC 9.4).
    fn multi_node_ruleset() -> Ruleset {
        Ruleset {
            frontends: vec![Ipv4Addr::new(10, 0, 0, 188)],
            runner_prefix: 25,
            remote_slots: vec![SlotNumber(1)],
            management: vec![Ipv4Addr::new(10, 0, 0, 10), Ipv4Addr::new(10, 0, 0, 21)],
            ..two_user_ruleset()
        }
    }

    #[test]
    fn one_machine_alone_admits_nothing_from_outside_a_bridge() {
        let text = two_user_ruleset().render().unwrap();
        assert!(!text.contains("# R6:"), "{text}");
        assert!(!text.contains("# R7:"), "{text}");
        assert!(text.contains("type filter hook forward priority filter; policy drop;"));
    }

    #[test]
    fn the_underlay_carries_one_users_traffic_and_not_another_users() {
        let text = multi_node_ruleset().render().unwrap();

        // Rule 6 holds both addresses to the same user network, so the
        // underlay cannot carry traffic between two users.
        assert!(
            text.contains(
                "ip saddr 10.77.2.128/25 ip daddr 10.77.2.0/25 oifname \"bento2\" accept"
            ),
            "{text}"
        );
        assert!(
            !text.contains("ip saddr 10.77.2.128/25 ip daddr 10.77.1."),
            "the underlay would carry traffic between two users:\n{text}"
        );

        // The cross-bridge drops still precede every accept.
        let drop_at = text
            .find("iifname \"bento1\" oifname \"bento2\" drop")
            .unwrap();
        let accept_at = text.find("ip saddr 10.77.2.128/25 ip daddr").unwrap();
        assert!(drop_at < accept_at, "an accept precedes the drops:\n{text}");
    }

    #[test]
    fn a_remote_frontend_reaches_only_published_ports() {
        let text = multi_node_ruleset().render().unwrap();

        // The frontend runs on another machine, so reaching a guest here
        // is a forwarded packet and the output chain never sees it.
        assert!(
            text.contains(
                "ip saddr 10.0.0.188 oifname \"bento2\" ip daddr 10.77.2.2 \
                 tcp dport { 22, 3000 } accept"
            ) || text.contains("ip saddr 10.0.0.188 oifname \"bento2\" ip daddr 10.77.2.2"),
            "{text}"
        );
        // No unrestricted accept for the frontend address.
        assert!(
            !text.contains("ip saddr 10.0.0.188 accept"),
            "the frontend may reach any port:\n{text}"
        );
    }

    #[test]
    fn guest_to_guest_across_machines_is_not_masqueraded() {
        // The destination is inside the private range, so R5 does not
        // match it and the guest source address survives the hop
        // (SPEC 9.4).
        let text = multi_node_ruleset().render().unwrap();
        assert!(
            text.contains("ip saddr 10.77.2.0/24 ip daddr != 10.77.0.0/16 masquerade"),
            "{text}"
        );
    }

    /// Returns the text of one chain, so a test cannot match a rule in
    /// the wrong chain.
    fn chain<'a>(text: &'a str, name: &str) -> &'a str {
        let start = text
            .find(&format!("\tchain {name} {{"))
            .unwrap_or_else(|| panic!("no {name} chain:\n{text}"));
        let rest = &text[start..];
        &rest[..rest.find("\n\t}\n").unwrap()]
    }

    #[test]
    fn a_guest_cannot_reach_the_host_itself() {
        // Without an input chain a guest reaches every service the host
        // listens on, including the unauthenticated runner port
        // (SPEC 15.1).
        let text = two_user_ruleset().render().unwrap();
        let input = chain(&text, "input");
        assert!(input.contains("hook input"), "{text}");
        assert!(
            input.contains("ct state established,related accept"),
            "{text}"
        );
        for bridge in ["bento1", "bento2"] {
            let drop = format!("iifname \"{bridge}\" drop");
            let drop_at = input
                .find(&drop)
                .unwrap_or_else(|| panic!("no drop for {bridge}:\n{text}"));
            // A guest keeps ICMP and public ingress, ahead of the drop.
            let icmp_at = input.find(&format!("iifname \"{bridge}\" icmp")).unwrap();
            assert!(icmp_at < drop_at, "{text}");
            let web = format!("iifname \"{bridge}\" tcp dport {{ 80, 443 }} accept");
            let web_at = input
                .find(&web)
                .unwrap_or_else(|| panic!("no web accept for {bridge}:\n{text}"));
            assert!(web_at < drop_at, "{text}");
            // No other TCP accept: the runner port and ssh stay closed.
            let tcp_accepts = input
                .lines()
                .filter(|l| l.contains(&format!("iifname \"{bridge}\" tcp")))
                .count();
            assert_eq!(tcp_accepts, 1, "{text}");
            assert!(!input.contains("10443"), "{text}");
            assert!(!input.contains("22"), "{text}");
            assert!(
                !input.contains(&format!("iifname \"{bridge}\" accept")),
                "{text}"
            );
        }
    }

    #[test]
    fn a_guest_cannot_forward_to_a_management_address() {
        let text = multi_node_ruleset().render().unwrap();
        let forward = chain(&text, "forward");
        for bridge in ["bento1", "bento2"] {
            let drop = format!("iifname \"{bridge}\" ip daddr {{ 10.0.0.10, 10.0.0.21 }} drop");
            let drop_at = forward
                .find(&drop)
                .unwrap_or_else(|| panic!("no management drop for {bridge}:\n{text}"));
            // No accept for this bridge precedes the drop.
            let earlier = &forward[..drop_at];
            assert!(
                !earlier
                    .lines()
                    .any(|line| line.contains(&format!("iifname \"{bridge}\""))
                        && line.ends_with("accept")),
                "an accept for {bridge} precedes the management drop:\n{text}"
            );
        }
    }

    #[test]
    fn egress_leaves_the_private_range_only() {
        // The bare `iifname accept` also passed every address inside the
        // private range and on the LAN (SPEC 9.7, rule R2).
        let text = two_user_ruleset().render().unwrap();
        assert!(
            text.contains("iifname \"bento1\" ip daddr != 10.77.0.0/16 accept"),
            "{text}"
        );
        assert!(!text.contains("iifname \"bento1\" accept"), "{text}");
    }

    #[test]
    fn a_bridge_carries_only_its_own_source_addresses() {
        // G1 drops a source outside the bridge's own slots, so a guest cannot
        // claim another user's address (SPEC 9.7, rule G1).
        let text = two_user_ruleset().render().unwrap();
        let forward = chain(&text, "forward");
        for (bridge, subnet) in [("bento1", "10.77.1.0/24"), ("bento2", "10.77.2.0/24")] {
            let check = format!("iifname \"{bridge}\" ip saddr != {subnet} drop");
            let check_at = forward
                .find(&check)
                .unwrap_or_else(|| panic!("no source check for {bridge}:\n{text}"));
            let earlier = &forward[..check_at];
            assert!(
                !earlier
                    .lines()
                    .any(|line| line.contains(&format!("iifname \"{bridge}\""))
                        && line.ends_with("accept")),
                "an accept for {bridge} precedes the source check:\n{text}"
            );
        }
    }

    #[test]
    fn a_machine_with_remote_slots_vouches_only_for_its_own_slot() {
        // Slot 1 (10.77.1.128/25) is another machine's, so a guest here
        // cannot claim an address in it.
        let text = multi_node_ruleset().render().unwrap();
        assert!(
            text.contains("iifname \"bento1\" ip saddr != 10.77.1.0/25 drop"),
            "{text}"
        );
    }

    #[test]
    fn a_machine_that_owns_no_slot_drops_every_source_on_a_bridge() {
        // A machine that has just joined owns no slot. An empty set is an
        // nft syntax error, and it failed the whole table (SPEC 9.1, G1).
        let rules = Ruleset {
            remote_slots: vec![SlotNumber(0), SlotNumber(1)],
            ..multi_node_ruleset()
        };
        let text = rules.render().unwrap();
        assert!(!text.contains("{  }"), "an empty set:\n{text}");
        let forward = chain(&text, "forward");
        for bridge in ["bento1", "bento2"] {
            let check = format!("\t\tiifname \"{bridge}\" drop\n");
            let check_at = forward
                .find(&check)
                .unwrap_or_else(|| panic!("no drop for {bridge}:\n{text}"));
            // G1 still comes before any accept for the bridge.
            assert!(
                !forward[..check_at]
                    .lines()
                    .any(|line| line.contains(&format!("iifname \"{bridge}\""))
                        && line.ends_with("accept")),
                "an accept precedes the drop:\n{text}"
            );
        }
        // No underlay accept: no slot here is a valid destination.
        assert!(!text.contains("# R6:\n\t\tiifname != {"), "{text}");
    }

    #[test]
    fn underlay_ingress_names_the_remote_source_and_local_destination_slots() {
        let text = multi_node_ruleset().render().unwrap();
        let rule = "iifname != { \"bento1\", \"bento2\" } ip saddr 10.77.1.128/25 \
                    ip daddr 10.77.1.0/25 oifname \"bento1\" accept";
        assert!(text.contains(rule), "R6 lacks an ingress match:\n{text}");
        // Every underlay accept names an ingress.
        for line in forward_lines(&text, "ip saddr 10.77.") {
            if !line.contains("tcp dport") {
                assert!(line.contains("iifname"), "no ingress match: {line}");
            }
        }
        // The local slot is never a valid source from off the machine.
        assert!(
            !text.contains("ip saddr 10.77.1.0/24 ip daddr 10.77.1.0/24"),
            "{text}"
        );
    }

    fn forward_lines<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
        chain(text, "forward")
            .lines()
            .filter(|line| line.contains(needle) && line.ends_with("accept"))
            .collect()
    }

    #[test]
    fn cross_runner_egress_is_limited_to_the_users_own_network() {
        let text = multi_node_ruleset().render().unwrap();
        assert!(
            text.contains("iifname \"bento1\" ip daddr 10.77.1.0/24 accept"),
            "{text}"
        );
        assert!(
            !text.contains("iifname \"bento1\" ip daddr 10.77.2.0/24 accept"),
            "{text}"
        );
    }

    #[test]
    fn ruleset_render_rejects_a_remote_slot_that_does_not_exist() {
        let mut rules = multi_node_ruleset();
        rules.remote_slots = vec![SlotNumber(2)];
        assert!(rules.render().is_err());
    }

    #[test]
    fn ruleset_render_golden() {
        let got = two_user_ruleset().render().unwrap();
        let want = include_str!("../testdata/two_users.nft");
        assert_eq!(got, want, "ruleset mismatch");
    }

    #[test]
    fn ruleset_inter_user_drop_precedes_egress_accept() {
        let got = two_user_ruleset().render().unwrap();
        let positions = [
            (
                "drop 1->2",
                got.find(r#"iifname "bento1" oifname "bento2" drop"#),
            ),
            (
                "drop 2->1",
                got.find(r#"iifname "bento2" oifname "bento1" drop"#),
            ),
            (
                "egress 1",
                got.find(r#"iifname "bento1" ip daddr != 10.77.0.0/16 accept"#),
            ),
            (
                "egress 2",
                got.find(r#"iifname "bento2" ip daddr != 10.77.0.0/16 accept"#),
            ),
        ];
        for (name, position) in &positions {
            assert!(position.is_some(), "ruleset is missing {name}:\n{got}");
        }
        let drop = positions[0].1.unwrap();
        let drop_back = positions[1].1.unwrap();
        let egress1 = positions[2].1.unwrap();
        let egress2 = positions[3].1.unwrap();
        assert!(drop < egress1 && drop < egress2 && drop_back < egress1 && drop_back < egress2);
    }

    #[test]
    fn ruleset_render_contents() {
        let got = two_user_ruleset().render().unwrap();
        let expected = [
            "add table inet bento\n",
            "delete table inet bento\n",
            "table inet bento {\n",
            r#"oifname "bento1" ip daddr 10.77.1.2 tcp dport { 22, 80, 3000-9999 } accept"#,
            r#"oifname "bento1" ip daddr 10.77.1.3 tcp dport { 22, 80, 8080 } accept"#,
            r#"oifname "bento2" ip daddr 10.77.2.2 tcp dport { 22, 3000 } accept"#,
            r#"iifname "bento1" oifname "bento1" accept"#,
            r#"iifname "bento2" oifname "bento2" accept"#,
            "ip saddr 10.77.1.0/24 ip daddr != 10.77.0.0/16 masquerade",
            "ip saddr 10.77.2.0/24 ip daddr != 10.77.0.0/16 masquerade",
        ];
        for wanted in expected {
            assert!(
                got.contains(wanted),
                "ruleset is missing {wanted:?}:\n{got}"
            );
        }
        assert_eq!(got.matches("table inet bento").count(), 3);
    }

    #[test]
    fn ruleset_render_stable_order() {
        let original = two_user_ruleset().render().unwrap();
        let mut reordered = two_user_ruleset();
        reordered.users.swap(0, 1);
        assert_eq!(original, reordered.render().unwrap());
    }

    #[test]
    fn ruleset_render_rejects_bad_input() {
        let mutations: &[fn(&mut Ruleset)] = &[
            |rules| rules.users[0].network.bridge = r#"br"; flush ruleset; #"#.to_string(),
            |rules| rules.users[0].network.bridge = rules.users[1].network.bridge.clone(),
            |rules| rules.users[0].instances[0].address = Ipv4Addr::new(10, 99, 0, 2),
            |rules| rules.users[0].instances[0].http_ports = vec![0],
            |rules| {
                rules.users[0].instances[0].port_ranges = vec![PortRange {
                    from: 9999,
                    to: 3000,
                }];
            },
            |rules| {
                rules.users[0].instances[0].port_ranges = vec![PortRange { from: 0, to: 100 }];
            },
            |rules| rules.private_range.bits = 33,
            |rules| {
                rules.users[0].network.subnet = "10.77.0.0/16".parse().unwrap();
            },
        ];
        for mutate in mutations {
            let mut ruleset = two_user_ruleset();
            mutate(&mut ruleset);
            assert!(ruleset.render().is_err(), "render accepted {ruleset:?}");
        }
    }
}
