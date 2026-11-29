//! The desired network state of each machine (MULTI-NODE 8).
//!
//! One function answers for every machine, this one included: the
//! controller applies its own answer and sends each runner its own, so both
//! sides render from the same code. Two paths would drift, and a drift
//! makes machines overwrite each other's firewall every tick.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use anyhow::Result;
use bento_network::{MachineNetwork, MachineUser, Plan, PortRange, PublishedInstance, RemoteSlot};
use bento_store::Store;
use bento_types::{Host, SlotState, Visibility};

/// Why a slot gets no route on a machine. A guessed route black-holes the
/// traffic while the machine looks healthy (MULTI-NODE 8.3), so each case
/// is left unrouted and logged.
#[derive(Debug, thiserror::Error)]
enum Unrouted {
    #[error("its machine has no underlay address")]
    NoUnderlay,
    #[error("slot is moving and has no single owner (MULTI-NODE 17)")]
    Moving,
    #[error("slot number is too large for a route")]
    NumberTooLarge,
}

fn underlay_address(host: &Host) -> Option<Ipv4Addr> {
    host.underlay.as_deref()?.parse().ok()
}

fn route_to(
    slot: &bento_types::Slot,
    owner_underlay: Option<Ipv4Addr>,
) -> Result<RemoteSlot, Unrouted> {
    if slot.state == SlotState::Moving {
        return Err(Unrouted::Moving);
    }
    Ok(RemoteSlot {
        slot: u32::try_from(slot.slot).map_err(|_| Unrouted::NumberTooLarge)?,
        next_hop: owner_underlay.ok_or(Unrouted::NoUnderlay)?,
    })
}

/// Builds the desired network state of `host_id`. `controller_host_id` runs
/// the frontends, which may reach a guest's published ports from off-machine
/// (MULTI-NODE 8.4).
pub(crate) async fn machine_network(
    store: &Store,
    plan: Plan,
    high_ports: PortRange,
    host_id: i64,
    controller_host_id: i64,
) -> Result<MachineNetwork> {
    let deployment = store.deployment().await?;
    let hosts = store.hosts().await?;
    let by_id: HashMap<i64, &Host> = hosts.iter().map(|host| (host.id, host)).collect();

    // A route for every slot another machine owns (MULTI-NODE 8.2).
    let mut remote_slots = Vec::new();
    for slot in store.slots().await? {
        if slot.owner_host_id == host_id {
            continue;
        }
        let Some(owner) = by_id.get(&slot.owner_host_id) else {
            continue;
        };
        match route_to(&slot, underlay_address(owner)) {
            Ok(remote) => remote_slots.push(remote),
            Err(reason) => {
                tracing::warn!(slot = slot.slot, owner = %owner.name, %reason, "slot gets no route");
            }
        }
    }

    // Only the instances this machine runs; another machine's are reached by
    // a route and its policy is enforced where they run.
    let mut by_owner: HashMap<i64, Vec<PublishedInstance>> = HashMap::new();
    for instance in store.instances().await? {
        if instance.host_id != host_id {
            continue;
        }
        let Ok(address) = instance.address.parse::<Ipv4Addr>() else {
            continue;
        };
        let published = matches!(
            instance.visibility,
            Visibility::Private | Visibility::Public
        );
        by_owner
            .entry(instance.owner_id)
            .or_default()
            .push(PublishedInstance {
                address,
                http_ports: if published {
                    vec![instance.effective_http_port()]
                } else {
                    Vec::new()
                },
                port_ranges: if published {
                    vec![high_ports]
                } else {
                    Vec::new()
                },
            });
    }

    // Every user gets a bridge on every machine, not only users with an
    // instance here (MULTI-NODE 7.2).
    let mut users = Vec::new();
    for user in store.users().await? {
        let Ok(subnet) = user.subnet.parse::<bento_config::Ipv4Prefix>() else {
            tracing::warn!(user = %user.name, subnet = %user.subnet, "user subnet skipped");
            continue;
        };
        let Ok(index) = plan.index(subnet) else {
            tracing::warn!(user = %user.name, subnet = %user.subnet, "user subnet outside range");
            continue;
        };
        users.push(MachineUser {
            index,
            subnet,
            instances: by_owner.remove(&user.id).unwrap_or_default(),
        });
    }

    // The frontend machine reaches its own guests through the output chain,
    // so it needs no entry for itself.
    let frontends = if host_id == controller_host_id {
        Vec::new()
    } else {
        by_id
            .get(&controller_host_id)
            .and_then(|controller| underlay_address(controller))
            .into_iter()
            .collect()
    };

    // A guest may reach no machine's endpoint or underlay address
    // (MULTI-NODE 11.1); the controller address is among them. Names that
    // are not IPv4 are skipped: config validation refuses them before a host
    // goes active (MULTI-NODE 8.5).
    let mut management: Vec<Ipv4Addr> = hosts
        .iter()
        .flat_map(|host| {
            let endpoint = host
                .endpoint
                .as_deref()
                .and_then(bento_config::endpoint_host);
            [endpoint, host.underlay.as_deref()]
        })
        .flatten()
        .filter_map(|text| text.parse().ok())
        .collect();
    management.sort();
    management.dedup();

    // Sorted so equal database state gives an equal description: the
    // controller digests it to decide whether to re-send, and an unstable
    // order would re-apply the network every tick.
    users.sort_by_key(|user| user.index);
    remote_slots.sort_by_key(|remote| remote.slot);

    Ok(MachineNetwork {
        private_range: plan.range(),
        runner_prefix: deployment.runner_prefix,
        users,
        remote_slots,
        frontends,
        management,
    })
}

#[cfg(test)]
mod tests {
    use bento_network::Plan;
    use bento_store::HostSeen;

    use super::*;

    const KONATA: &str = "ebb80f403ef641deaa486417f2b6992a";
    const TSUKASA: &str = "167eeb6836c44115aa084e7780e4328c";
    const HIGH_PORTS: PortRange = PortRange {
        from: 3000,
        to: 9999,
    };

    fn plan() -> Plan {
        Plan::new("10.100.0.0/16").unwrap()
    }

    /// Two machines, two users, and one `/25` slot each. This is the
    /// shape of a two-machine deployment.
    async fn fleet() -> (tempfile::TempDir, Store, i64, i64) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        // The first machine takes slot 0 by itself (MULTI-NODE 7.2).
        let konata = store
            .ensure_host(KONATA, "konata", "qemu:///system")
            .await
            .unwrap();
        let tsukasa = store
            .register_runner("tsukasa", "http://10.0.0.97:10443", "10.0.0.97")
            .await
            .unwrap();
        store
            .observe_host(
                tsukasa.id,
                HostSeen {
                    machine_id: Some(TSUKASA.into()),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        // konata needs an underlay too, so the other machine can route
        // back to it.
        store
            .register_runner("konata", "http://10.0.0.188:10443", "10.0.0.188")
            .await
            .unwrap();
        store.set_runner_prefix(25).await.unwrap();
        store.claim_slot(1, tsukasa.id).await.unwrap();
        for name in ["riley", "abby"] {
            store
                .register_user(name, format!("{name}@example.org"), None, plan().range())
                .await
                .unwrap();
        }
        (directory, store, konata.id, tsukasa.id)
    }

    #[tokio::test]
    async fn each_machine_routes_only_the_slots_it_does_not_own() {
        let (_dir, store, konata, tsukasa) = fleet().await;

        let here = machine_network(&store, plan(), HIGH_PORTS, konata, konata)
            .await
            .unwrap();
        assert_eq!(here.runner_prefix, 25);
        assert_eq!(here.remote_slots.len(), 1);
        assert_eq!(here.remote_slots[0].slot, 1);
        assert_eq!(
            here.remote_slots[0].next_hop.to_string(),
            "10.0.0.97",
            "konata must send slot 1 to tsukasa"
        );

        let there = machine_network(&store, plan(), HIGH_PORTS, tsukasa, konata)
            .await
            .unwrap();
        assert_eq!(there.remote_slots.len(), 1);
        assert_eq!(there.remote_slots[0].slot, 0);
        assert_eq!(there.remote_slots[0].next_hop.to_string(), "10.0.0.188");

        // Two users, so two routes on each machine.
        assert_eq!(here.routes().unwrap().len(), 2);
        assert_eq!(there.routes().unwrap().len(), 2);
        here.check().unwrap();
        there.check().unwrap();
    }

    #[tokio::test]
    async fn every_machine_lists_the_management_addresses_of_all_machines() {
        let (_dir, store, konata, tsukasa) = fleet().await;
        for host in [konata, tsukasa] {
            let network = machine_network(&store, plan(), HIGH_PORTS, host, konata)
                .await
                .unwrap();
            let rendered = network.ruleset().render().unwrap();
            assert_eq!(
                network
                    .management
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                ["10.0.0.97", "10.0.0.188"],
            );
            assert!(
                rendered.contains("ip daddr { 10.0.0.97, 10.0.0.188 } drop"),
                "{rendered}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_machine_without_the_frontend_permits_it() {
        let (_dir, store, konata, tsukasa) = fleet().await;

        // The frontend runs on konata and reaches a local guest through
        // the output chain, so konata permits nothing extra.
        let here = machine_network(&store, plan(), HIGH_PORTS, konata, konata)
            .await
            .unwrap();
        assert!(here.frontends.is_empty());

        // tsukasa's guests are reached over the underlay, so it permits
        // konata's address (MULTI-NODE 8.4).
        let there = machine_network(&store, plan(), HIGH_PORTS, tsukasa, konata)
            .await
            .unwrap();
        assert_eq!(
            there
                .frontends
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["10.0.0.188"]
        );
    }

    #[tokio::test]
    async fn every_user_gets_a_bridge_on_every_machine() {
        // A machine carries a bridge for a user it runs nothing for, so
        // the gateway exists before an instance is placed there
        // (MULTI-NODE 7.2).
        let (_dir, store, _konata, tsukasa) = fleet().await;
        let there = machine_network(&store, plan(), HIGH_PORTS, tsukasa, tsukasa)
            .await
            .unwrap();
        assert_eq!(there.users.len(), 2);
        assert!(there.users.iter().all(|user| user.instances.is_empty()));
        assert_eq!(
            there.proxy_arp_bridges(),
            ["bento0", "bento1"],
            "proxy ARP belongs on the user bridges"
        );
    }

    #[tokio::test]
    async fn a_machine_with_no_underlay_gets_no_route_rather_than_a_guess() {
        // An invented next hop black-holes the traffic and still looks
        // like a healthy machine (MULTI-NODE 8.3), so a slot whose owner
        // has no address is left unrouted and logged.
        let (_dir, store, konata, tsukasa) = fleet().await;
        store
            .register_runner("tsukasa", "http://10.0.0.97:10443", "")
            .await
            .unwrap();

        let here = machine_network(&store, plan(), HIGH_PORTS, konata, konata)
            .await
            .unwrap();
        assert!(
            here.remote_slots.is_empty(),
            "a slot was routed to a machine with no address"
        );
        assert!(here.routes().unwrap().is_empty());
        // No remote slot: nothing is admitted from the underlay.
        assert!(!here.ruleset().render().unwrap().contains("rule 6"));
        let _ = tsukasa;
    }

    #[test]
    fn a_slot_is_routed_only_to_an_owner_with_an_underlay_while_it_is_not_moving() {
        let underlay = Some(Ipv4Addr::new(10, 0, 0, 97));
        let slot = |number: u64, state| bento_types::Slot {
            slot: number,
            state,
            owner_host_id: 2,
            ownership_epoch: 1,
            source_host_id: None,
            destination_host_id: None,
            operation_id: None,
        };
        let routed = route_to(&slot(1, SlotState::Active), underlay).unwrap();
        assert_eq!(routed.slot, 1);
        assert_eq!(routed.next_hop, Ipv4Addr::new(10, 0, 0, 97));
        assert!(route_to(&slot(1, SlotState::Draining), underlay).is_ok());
        assert!(matches!(
            route_to(&slot(1, SlotState::Moving), underlay),
            Err(Unrouted::Moving)
        ));
        assert!(matches!(
            route_to(&slot(1, SlotState::Active), None),
            Err(Unrouted::NoUnderlay)
        ));
        assert!(matches!(
            route_to(&slot(u64::MAX, SlotState::Active), underlay),
            Err(Unrouted::NumberTooLarge)
        ));
    }

    #[tokio::test]
    async fn the_same_state_produces_the_same_description() {
        // The controller digests this to decide whether a machine needs
        // telling again. An unstable order would re-apply every tick.
        let (_dir, store, konata, _tsukasa) = fleet().await;
        let first = machine_network(&store, plan(), HIGH_PORTS, konata, konata)
            .await
            .unwrap();
        for _ in 0..5 {
            let again = machine_network(&store, plan(), HIGH_PORTS, konata, konata)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&again).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn a_single_machine_deployment_has_no_routes_and_no_underlay_policy() {
        // One machine, one /24-wide slot.
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        let konata = store
            .ensure_host(KONATA, "konata", "qemu:///system")
            .await
            .unwrap();
        store
            .register_user("riley", "riley@example.org", None, plan().range())
            .await
            .unwrap();

        let here = machine_network(&store, plan(), HIGH_PORTS, konata.id, konata.id)
            .await
            .unwrap();
        assert_eq!(here.runner_prefix, 24);
        assert!(here.remote_slots.is_empty());
        assert!(here.frontends.is_empty());
        assert!(here.routes().unwrap().is_empty());
        let text = here.ruleset().render().unwrap();
        assert!(!text.contains("rule 6"), "{text}");
        assert!(text.contains("policy drop;"));
    }
}
