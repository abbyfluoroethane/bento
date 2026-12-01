//! The complete desired network state of one machine (MULTI-NODE 8).
//!
//! The controller applies its own copy and sends each runner that
//! machine's copy; both render bridges, routes, proxy ARP, and firewall
//! from it (MULTI-NODE 11.2). Applying is a full re-render, so applying
//! the same state twice changes nothing and a machine recovers by
//! re-applying rather than by replaying history.

use std::collections::HashSet;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use bento_types::SlotNumber;

use crate::slot::Slots;
use crate::subnet::require_slash_24;
use crate::{
    Error, FirewallUser, Ipv4Prefix, PublishedInstance, Result, Route, Ruleset, UserNetwork,
};

/// What one machine should have on its network, in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineNetwork {
    /// The whole private range. Egress leaving it is masqueraded; traffic
    /// inside it is routed between machines with the guest source address
    /// kept (MULTI-NODE 8.4).
    pub private_range: Ipv4Prefix,
    /// How each user `/24` divides into runner slots (MULTI-NODE 7.1).
    pub runner_prefix: u8,
    /// Every user network. A machine carries a bridge for every user, so
    /// the `.1` gateway exists wherever a guest is placed later
    /// (MULTI-NODE 7.2).
    pub users: Vec<MachineUser>,
    /// Every slot this machine does not own. Routes are the product of
    /// this and [`Self::users`] (MULTI-NODE 8.2).
    pub remote_slots: Vec<RemoteSlot>,
    /// Frontend addresses on other machines that may reach an instance
    /// here; empty on the machine running the frontend.
    pub frontends: Vec<Ipv4Addr>,
    /// Addresses a guest must never reach: every machine's endpoint and
    /// underlay address (MULTI-NODE 11.1). Absent in older descriptions.
    #[serde(default)]
    pub management: Vec<Ipv4Addr>,
}

/// One user's network as one machine sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineUser {
    /// The subnet index inside the private range; bridge and libvirt
    /// network names derive from it.
    pub index: u32,
    pub subnet: Ipv4Prefix,
    /// Only the instances this machine runs; another machine's instance is
    /// reached by a route.
    pub instances: Vec<PublishedInstance>,
}

/// One slot owned by another machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSlot {
    pub slot: SlotNumber,
    /// Where to send that slot's traffic (MULTI-NODE 8.5).
    pub next_hop: Ipv4Addr,
}

impl MachineNetwork {
    /// The libvirt networks this machine defines.
    pub fn networks(&self) -> Vec<UserNetwork> {
        self.users
            .iter()
            .map(|user| UserNetwork::at(user.index, user.subnet))
            .collect()
    }

    /// Bridges that need proxy ARP: the user bridges and nothing else.
    /// A guest ARPs for an address it thinks is on-link, and the kernel
    /// answers only because a more specific route sends it through the
    /// underlay. Host-wide proxy ARP would answer for unrouted addresses
    /// (MULTI-NODE 8.3).
    pub fn proxy_arp_bridges(&self) -> Vec<String> {
        self.networks().into_iter().map(|net| net.bridge).collect()
    }

    /// One route per user `/24` and remote slot (MULTI-NODE 8.2).
    ///
    /// None for a slot this machine owns: the bridge's connected route
    /// already covers it. At `/24` there is one slot and a slot route would
    /// replace the connected route of the same prefix, sending the
    /// machine's own guests off-machine; a machine without that slot has
    /// no guests of the user, so it needs no route either.
    pub fn routes(&self) -> Result<Vec<Route>> {
        let slots = Slots::new(self.runner_prefix)?;
        if slots.count() == 1 {
            return Ok(Vec::new());
        }
        let mut routes = Vec::with_capacity(self.users.len() * self.remote_slots.len());
        for user in &self.users {
            for remote in &self.remote_slots {
                routes.push(Route {
                    destination: slots.prefix(user.subnet, remote.slot)?,
                    next_hop: remote.next_hop,
                });
            }
        }
        Ok(routes)
    }

    /// The firewall policy for this machine (SPEC 6.3, MULTI-NODE 8.4).
    pub fn ruleset(&self) -> Ruleset {
        let users = self
            .networks()
            .into_iter()
            .zip(&self.users)
            .map(|(network, user)| FirewallUser {
                network,
                instances: user.instances.clone(),
            })
            .collect();
        Ruleset {
            private_range: self.private_range,
            users,
            frontends: self.frontends.clone(),
            runner_prefix: self.runner_prefix,
            remote_slots: self.remote_slots.iter().map(|remote| remote.slot).collect(),
            management: self.management.clone(),
        }
    }

    /// Refuses a plan that would black-hole traffic while the machine
    /// looks healthy (MULTI-NODE 8.3). Runs before anything is applied.
    pub fn check(&self) -> Result<()> {
        let slots = Slots::new(self.runner_prefix)?;
        if self.private_range.bits > 24 {
            return Err(Error::RangeTooNarrow(self.private_range));
        }
        for user in &self.users {
            require_slash_24(user.subnet)?;
            if !self.private_range.contains(user.subnet.addr) {
                return Err(Error::SubnetOutsideRange {
                    subnet: user.subnet,
                    range: self.private_range,
                });
            }
        }
        let mut seen = HashSet::new();
        for remote in &self.remote_slots {
            if remote.slot.get() >= slots.count() {
                return Err(Error::NoSuchSlot {
                    slot: remote.slot,
                    bits: self.runner_prefix,
                });
            }
            if !seen.insert(remote.slot) {
                return Err(Error::DuplicateSlot(remote.slot));
            }
            // A next hop inside the range would be reached through the
            // routes being installed (MULTI-NODE 8.5).
            self.refuse_inside_range("next hop", remote.next_hop)?;
        }
        for frontend in &self.frontends {
            self.refuse_inside_range("frontend address", *frontend)?;
        }
        Ok(())
    }

    fn refuse_inside_range(&self, what: &'static str, address: Ipv4Addr) -> Result<()> {
        if self.private_range.contains(address) {
            return Err(Error::InsidePrivateRange {
                what,
                address,
                range: self.private_range,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PortRange;

    fn prefix(cidr: &str) -> Ipv4Prefix {
        cidr.parse().unwrap()
    }

    fn hop(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 0, 0, last)
    }

    /// Two users; this machine owns slot 0 and a neighbour owns slot 1 at
    /// `/25`.
    fn two_machines() -> MachineNetwork {
        MachineNetwork {
            private_range: prefix("10.100.0.0/16"),
            runner_prefix: 25,
            users: vec![
                MachineUser {
                    index: 0,
                    subnet: prefix("10.100.0.0/24"),
                    instances: vec![PublishedInstance {
                        address: Ipv4Addr::new(10, 100, 0, 2),
                        http_ports: vec![80],
                        port_ranges: Vec::<PortRange>::new(),
                    }],
                },
                MachineUser {
                    index: 1,
                    subnet: prefix("10.100.1.0/24"),
                    instances: Vec::new(),
                },
            ],
            remote_slots: vec![RemoteSlot {
                slot: SlotNumber(1),
                next_hop: hop(97),
            }],
            frontends: Vec::new(),
            management: Vec::new(),
        }
    }

    #[test]
    fn one_route_per_user_and_remote_slot() {
        let rendered: Vec<String> = two_machines()
            .routes()
            .unwrap()
            .iter()
            .map(|route| format!("{} via {}", route.destination, route.next_hop))
            .collect();
        // Nothing for slot 0, which this machine owns.
        assert_eq!(
            rendered,
            [
                "10.100.0.128/25 via 10.0.0.97",
                "10.100.1.128/25 via 10.0.0.97"
            ]
        );
    }

    #[test]
    fn a_slash_24_installs_no_route_that_would_replace_the_bridge_route() {
        let mut plan = two_machines();
        plan.runner_prefix = 24;
        plan.remote_slots = vec![RemoteSlot {
            slot: SlotNumber(0),
            next_hop: hop(97),
        }];
        assert!(plan.routes().unwrap().is_empty());
    }

    #[test]
    fn every_route_is_narrower_than_the_bridge() {
        for bits in 25..=27 {
            let mut plan = two_machines();
            plan.runner_prefix = bits;
            for route in plan.routes().unwrap() {
                assert!(
                    route.destination.bits > 24,
                    "/{bits}: {}",
                    route.destination
                );
            }
        }
    }

    #[test]
    fn a_lone_machine_has_no_routes_and_no_underlay_policy() {
        let mut plan = two_machines();
        plan.remote_slots.clear();
        assert!(plan.routes().unwrap().is_empty());
        let text = plan.ruleset().render().unwrap();
        assert!(!text.contains("rule 6"), "{text}");
    }

    #[test]
    fn every_user_gets_a_bridge_even_with_no_instance_here() {
        let plan = two_machines();
        let networks = plan.networks();
        assert_eq!(networks.len(), 2);
        assert_eq!(networks[1].bridge, "bento1");
        assert_eq!(plan.proxy_arp_bridges(), ["bento0", "bento1"]);
    }

    #[test]
    fn the_ruleset_describes_only_instances_on_this_machine() {
        let text = two_machines().ruleset().render().unwrap();
        assert!(text.contains("ip daddr 10.100.0.2"), "{text}");
        // bento1 has no instance here: a bridge and a drop, no accept.
        assert!(text.contains("oifname \"bento1\" drop"), "{text}");
        assert!(!text.contains("oifname \"bento1\" ip daddr"), "{text}");
    }

    #[test]
    fn check_refuses_a_plan_that_would_black_hole() {
        type Break = fn(&mut MachineNetwork);
        let cases: [(&str, Break); 5] = [
            ("next hop inside the guest range", |plan| {
                plan.remote_slots[0].next_hop = Ipv4Addr::new(10, 100, 4, 9)
            }),
            ("two machines owning one slot", |plan| {
                plan.remote_slots.push(RemoteSlot {
                    slot: SlotNumber(1),
                    next_hop: hop(98),
                })
            }),
            ("a slot that does not exist", |plan| {
                plan.remote_slots[0].slot = SlotNumber(2)
            }),
            ("a user subnet outside the range", |plan| {
                plan.users[0].subnet = prefix("192.168.9.0/24")
            }),
            ("a frontend inside the guest range", |plan| {
                plan.frontends.push(Ipv4Addr::new(10, 100, 1, 1))
            }),
        ];
        for (name, break_it) in cases {
            let mut plan = two_machines();
            break_it(&mut plan);
            assert!(plan.check().is_err(), "accepted {name}");
        }
        two_machines().check().unwrap();
    }

    #[test]
    fn a_plan_survives_the_wire_unchanged() {
        let plan = two_machines();
        let back: MachineNetwork =
            serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(plan, back);
    }

    #[test]
    fn a_plan_without_management_addresses_still_parses() {
        let mut value = serde_json::to_value(two_machines()).unwrap();
        value.as_object_mut().unwrap().remove("management");
        let plan: MachineNetwork = serde_json::from_value(value).unwrap();
        assert!(plan.management.is_empty());
    }
}
