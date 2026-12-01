//! Choosing the runner for a new instance (SPEC 8.2).

use std::fmt;

use bento_types::{Arch, Host, HostHealth, HostId, ImageVersion, Placing};
use rusqlite::{OptionalExtension, Transaction};

use crate::hosts::{HOST_COLUMNS, scan_host};
use crate::{Error, Result, Store, get_opt_u64, get_u64};

/// Where an instance should go, and the version of the image that machine
/// backs it with.
#[derive(Debug, Clone)]
pub struct Placement {
    pub host: Host,
    pub version: ImageVersion,
}

/// Why one machine cannot take a request. The text names the machine in
/// the refusal an operator reads, so it says what to fix.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    NeverAnswered,
    NotWell(HostHealth),
    DegradedNetwork(String),
    NoActiveSlot,
    NoVersion {
        image_name: String,
        arch: Option<Arch>,
    },
    NoMemoryReported,
    MemoryLeft {
        left: u64,
        limit: u64,
        wanted: u64,
    },
    DiskFree {
        available: u64,
        wanted: u64,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeverAnswered => f.write_str("never answered the controller"),
            Self::NotWell(health) => write!(f, "last seen {health}"),
            Self::DegradedNetwork(error) => write!(f, "degraded-network: {error}"),
            Self::NoActiveSlot => f.write_str("owns no active slot"),
            Self::NoVersion {
                image_name,
                arch: Some(arch),
            } => write!(f, "holds no {arch} version of {image_name}"),
            Self::NoVersion {
                image_name,
                arch: None,
            } => write!(f, "holds no version of {image_name}"),
            Self::NoMemoryReported => f.write_str("reported no memory"),
            Self::MemoryLeft {
                left,
                limit,
                wanted,
            } => write!(
                f,
                "has {left} MiB left of {limit}, the instance wants {wanted}"
            ),
            Self::DiskFree { available, wanted } => {
                write!(f, "has {available} GiB free, the instance wants {wanted}")
            }
        }
    }
}

/// How loaded an eligible machine would be after the request. The ratios
/// only order machines, so `f64` rounding does not matter.
struct Weight {
    version: ImageVersion,
    memory_ratio: f64,
    vcpu_ratio: f64,
}

/// The columns of the last observation that placement reads.
struct Observed {
    health: HostHealth,
    cpu_count: Option<u64>,
    memory_total: Option<u64>,
    storage_available: Option<u64>,
    network_error: Option<String>,
}

impl Store {
    /// Chooses the runner a new instance should go on (SPEC 8.2).
    ///
    /// A runner is eligible when it is enabled, its placement is active, the
    /// controller last saw it answer as itself, it owns an active slot, it
    /// holds a current version of the image (of the requested architecture,
    /// when one is requested), and it has room.
    ///
    /// Among eligible runners it takes the lowest reserved-memory ratio,
    /// then the lowest reserved-vCPU ratio, then the lowest host id, so an
    /// operator can work out why an instance landed where it did.
    pub async fn choose_host(&self, want: Placing, overcommit_ratio: f64) -> Result<Placement> {
        self.with_tx(move |tx| {
            let mut statement = tx.prepare(&format!(
                "SELECT {HOST_COLUMNS} FROM hosts WHERE enabled = 1 AND placement = 'active' \
                 ORDER BY id"
            ))?;
            let hosts = statement
                .query_map([], scan_host)?
                .collect::<rusqlite::Result<Vec<Host>>>()?;
            drop(statement);

            let mut refusals = Vec::new();
            let mut best: Option<((f64, f64, HostId), Host, ImageVersion)> = None;
            for host in hosts {
                match weigh_host(tx, &host, &want, overcommit_ratio)? {
                    Ok(weight) => {
                        let key = (weight.memory_ratio, weight.vcpu_ratio, host.id);
                        if best.as_ref().is_none_or(|(current, ..)| key < *current) {
                            best = Some((key, host, weight.version));
                        }
                    }
                    Err(refusal) => refusals.push(format!("{}: {refusal}", host.name)),
                }
            }

            match best {
                Some((_, host, version)) => Ok(Placement { host, version }),
                None => Err(Error::NoPlacement {
                    reasons: refusals.join("; "),
                }),
            }
        })
        .await
    }
}

/// Decides whether one host can take the request, and how loaded it is.
fn weigh_host(
    tx: &Transaction<'_>,
    host: &Host,
    want: &Placing,
    overcommit_ratio: f64,
) -> rusqlite::Result<std::result::Result<Weight, Refusal>> {
    let observed = tx
        .query_row(
            "SELECT health, cpu_count, memory_total_mib, storage_available_gib, network_error \
             FROM host_observations WHERE host_id = ?",
            [host.id],
            |row| {
                Ok(Observed {
                    health: row.get(0)?,
                    cpu_count: get_opt_u64(row, 1)?,
                    memory_total: get_opt_u64(row, 2)?,
                    storage_available: get_opt_u64(row, 3)?,
                    network_error: row.get(4)?,
                })
            },
        )
        .optional()?;
    let Some(observed) = observed else {
        return Ok(Err(Refusal::NeverAnswered));
    };
    if observed.health != HostHealth::Ok {
        return Ok(Err(Refusal::NotWell(observed.health)));
    }
    // A runner that answers but has no working network black-holes the new
    // instance (SPEC 9.8). The controller's own host has no endpoint and
    // applies its network locally, so it is never refused for this.
    if host.endpoint.is_some()
        && let Some(error) = observed.network_error
    {
        return Ok(Err(Refusal::DegradedNetwork(error)));
    }

    let active_slots: u64 = tx.query_row(
        "SELECT COUNT(*) FROM runner_slots WHERE owner_host_id = ? AND state = 'active'",
        [host.id],
        |row| get_u64(row, 0),
    )?;
    if active_slots == 0 {
        return Ok(Err(Refusal::NoActiveSlot));
    }

    // The machine's own current version carries its architecture (SPEC 7.4).
    let no_version = || Refusal::NoVersion {
        image_name: want.image_name.clone(),
        arch: want.arch,
    };
    let Some(version) = crate::images::current_version_of(tx, host.id, &want.image_name)? else {
        return Ok(Err(no_version()));
    };
    if want.arch.is_some_and(|arch| arch != version.arch) {
        return Ok(Err(no_version()));
    }

    let (reserved_memory, reserved_vcpu): (u64, u64) = tx.query_row(
        "SELECT COALESCE(SUM(memory), 0), COALESCE(SUM(vcpu), 0) FROM instances WHERE host_id = ?",
        [host.id],
        |row| Ok((get_u64(row, 0)?, get_u64(row, 1)?)),
    )?;

    let memory_total = observed.memory_total.unwrap_or(0);
    if memory_total == 0 {
        return Ok(Err(Refusal::NoMemoryReported));
    }
    let memory_limit = bento_types::overcommitted_memory_mib(memory_total, overcommit_ratio);
    let memory_after = reserved_memory.saturating_add(want.memory_mib);
    if memory_after > memory_limit {
        return Ok(Err(Refusal::MemoryLeft {
            left: memory_limit.saturating_sub(reserved_memory),
            limit: memory_limit,
            wanted: want.memory_mib,
        }));
    }
    if let Some(available) = observed.storage_available
        && want.disk_gib > available
    {
        return Ok(Err(Refusal::DiskFree {
            available,
            wanted: want.disk_gib,
        }));
    }

    let cpu_count = observed.cpu_count.unwrap_or(0).max(1);
    let vcpu_after = reserved_vcpu.saturating_add(u64::from(want.vcpu));
    Ok(Ok(Weight {
        version,
        memory_ratio: memory_after as f64 / memory_limit as f64,
        vcpu_ratio: vcpu_after as f64 / cpu_count as f64,
    }))
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    #[test]
    fn a_refusal_says_what_to_fix() {
        let cases = [
            (Refusal::NeverAnswered, "never answered the controller"),
            (
                Refusal::NotWell(HostHealth::Unreachable),
                "last seen unreachable",
            ),
            (Refusal::NoActiveSlot, "owns no active slot"),
            (
                Refusal::NoVersion {
                    image_name: "debian-13".into(),
                    arch: Some(Arch::X86_64),
                },
                "holds no x86_64 version of debian-13",
            ),
            (
                Refusal::DiskFree {
                    available: 3,
                    wanted: 9,
                },
                "has 3 GiB free, the instance wants 9",
            ),
        ];
        for (refusal, text) in cases {
            assert_eq!(refusal.to_string(), text);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bento_types::{Arch, Checksum, Image, ImageSource, ImageVersion, SlotNumber};

    use crate::Error;
    use crate::HostSeen;
    use crate::tests::new_test_store;
    use bento_types::Placing;

    const ALPHA: &str = "ebb80f403ef641deaa486417f2b6992a";
    const BRAVO: &str = "167eeb6836c44115aa084e7780e4328c";

    fn seen(machine_id: &str, memory_total_mib: u64, storage_available_gib: u64) -> HostSeen {
        HostSeen {
            machine_id: Some(machine_id.to_string()),
            accepted_epoch: 1,
            arch: Some(Arch::Aarch64),
            cpu_count: Some(8),
            memory_total_mib: Some(memory_total_mib),
            storage_total_gib: Some(storage_available_gib + 10),
            storage_available_gib: Some(storage_available_gib),
            hypervisor_version: Some("QEMU".into()),
            error: None,
        }
    }

    fn want(memory_mib: u64, disk_gib: u64) -> Placing {
        Placing {
            vcpu: 2,
            memory_mib,
            disk_gib,
            image_name: "debian-13".into(),
            arch: None,
        }
    }

    pub(super) fn version(arch: Arch, byte: u8) -> ImageVersion {
        ImageVersion {
            checksum: Checksum::filled(byte),
            image_name: "debian-13".into(),
            arch,
            size: 1,
            virtual_size: Some(2 << 30),
            fetched_at: time::macros::datetime!(2026-01-01 0:00 UTC),
        }
    }

    /// Allows debian-13 for aarch64 and gives each host its version.
    async fn hold_debian(store: &crate::Store, hosts: &[bento_types::HostId]) {
        store
            .sync_allowlist(vec![Image {
                name: "debian-13".into(),
                sources: vec![ImageSource {
                    arch: Arch::Aarch64,
                    url: "https://images.example.org/debian-13.qcow2".into(),
                    pinned: None,
                }],
            }])
            .await
            .unwrap();
        for host in hosts {
            store
                .record_host_image(*host, version(Arch::Aarch64, 1), true)
                .await
                .unwrap();
        }
    }

    /// Two runners, both healthy, both owning a slot.
    async fn two_runners() -> (
        crate::tests::TestStore,
        bento_types::HostId,
        bento_types::HostId,
    ) {
        let store = new_test_store().await;
        store.set_runner_prefix(25).await.unwrap();
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let bravo = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();
        store.claim_slot(SlotNumber(1), bravo.id).await.unwrap();
        hold_debian(&store, &[alpha.id, bravo.id]).await;
        store
            .observe_host(alpha.id, seen(ALPHA, 23527, 8))
            .await
            .unwrap();
        store
            .observe_host(bravo.id, seen(BRAVO, 7549, 153))
            .await
            .unwrap();
        (store, alpha.id, bravo.id)
    }

    #[tokio::test]
    async fn a_runner_whose_network_apply_failed_is_not_placeable_until_one_works() {
        let (store, alpha, bravo) = two_runners().await;
        // Take the controller's own host out, so bravo is the only
        // candidate.
        store
            .observe_host(alpha, HostSeen::default())
            .await
            .unwrap();
        assert_eq!(
            store.choose_host(want(512, 5), 1.0).await.unwrap().host.id,
            bravo
        );

        store
            .record_network_result(bravo, Some("route add failed".into()))
            .await
            .unwrap();
        let Err(Error::NoPlacement { reasons }) = store.choose_host(want(512, 5), 1.0).await else {
            panic!("a runner with a network error was chosen");
        };
        assert!(
            reasons.contains("bravo: degraded-network: route add failed"),
            "{reasons}"
        );
        let result = store.host_network(bravo).await.unwrap().unwrap();
        assert_eq!(result.error.as_deref(), Some("route add failed"));

        // A poll that finds the runner reachable does not clear it.
        store
            .observe_host(bravo, seen(BRAVO, 7549, 153))
            .await
            .unwrap();
        assert!(store.choose_host(want(512, 5), 1.0).await.is_err());
        assert_eq!(
            store
                .host_network(bravo)
                .await
                .unwrap()
                .unwrap()
                .error
                .as_deref(),
            Some("route add failed")
        );

        store.record_network_result(bravo, None).await.unwrap();
        assert_eq!(
            store.choose_host(want(512, 5), 1.0).await.unwrap().host.id,
            bravo
        );
        assert_eq!(
            store.host_network(bravo).await.unwrap().unwrap().error,
            None
        );
    }

    #[tokio::test]
    async fn the_controllers_own_host_is_never_refused_for_its_network() {
        let (store, alpha, bravo) = two_runners().await;
        store
            .observe_host(bravo, HostSeen::default())
            .await
            .unwrap();
        store
            .record_network_result(alpha, Some("local apply failed".into()))
            .await
            .unwrap();
        assert_eq!(
            store.choose_host(want(512, 5), 1.0).await.unwrap().host.id,
            alpha
        );
    }

    #[tokio::test]
    async fn a_network_result_is_kept_for_a_host_with_no_observation() {
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        assert!(store.host_network(runner.id).await.unwrap().is_none());
        store
            .record_network_result(runner.id, Some("down".into()))
            .await
            .unwrap();
        assert_eq!(
            store
                .host_network(runner.id)
                .await
                .unwrap()
                .unwrap()
                .error
                .as_deref(),
            Some("down")
        );
        // The row reads as never observed, not as healthy.
        let observation = store.host_observation(runner.id).await.unwrap().unwrap();
        assert!(!observation.health.placeable());
        // The first real observation keeps the error.
        store
            .observe_host(runner.id, seen(BRAVO, 7549, 153))
            .await
            .unwrap();
        assert_eq!(
            store
                .host_network(runner.id)
                .await
                .unwrap()
                .unwrap()
                .error
                .as_deref(),
            Some("down")
        );
    }

    #[tokio::test]
    async fn a_full_runner_gives_way_to_an_empty_one() {
        // This is the case that started the multi-node work: alpha is
        // nearly full and bravo is empty.
        let (store, alpha, bravo) = two_runners().await;
        let (owner, _) = crate::tests::seed_store(&store).await;

        // Fill alpha to just under its ceiling.
        for index in 0..4 {
            let mut instance = crate::tests::test_instance(
                index + 10,
                &format!("big{index}"),
                &owner,
                &host_row(&store, alpha).await,
            );
            instance.memory_mib = 5000;
            instance.disk_gib = 1;
            instance.slot = Some(SlotNumber(0));
            store
                .create_instance(
                    instance,
                    std::time::Duration::ZERO,
                    bento_types::Capacity::unbounded(),
                )
                .await
                .unwrap();
        }

        let chosen = store.choose_host(want(2048, 20), 1.0).await.unwrap();
        assert_eq!(chosen.host.id, bravo, "the emptier runner takes it");
    }

    async fn host_row(
        store: &crate::tests::TestStore,
        id: bento_types::HostId,
    ) -> bento_types::Host {
        store.host(id).await.unwrap()
    }

    #[tokio::test]
    async fn a_runner_that_cannot_hold_it_says_why() {
        let (store, _, _) = two_runners().await;
        // More memory than either runner has.
        let error = store.choose_host(want(99_000, 1), 1.0).await.unwrap_err();
        let Error::NoPlacement { reasons } = &error else {
            panic!("expected no placement, got {error}");
        };
        assert!(reasons.contains("alpha"), "{reasons}");
        assert!(reasons.contains("bravo"), "{reasons}");
        assert!(reasons.contains("MiB left"), "{reasons}");
    }

    #[tokio::test]
    async fn placement_and_creation_share_the_overcommitted_memory_ceiling() {
        let (store, first, second) = two_runners().await;
        let (owner, _) = crate::tests::seed_store(&store).await;
        for (index, host_id, machine) in [(20, first, ALPHA), (21, second, BRAVO)] {
            store
                .observe_host(host_id, seen(machine, 4097, 100))
                .await
                .unwrap();
            let mut instance = crate::tests::test_instance(
                index,
                &format!("existing-{index}"),
                &owner,
                &host_row(&store, host_id).await,
            );
            instance.memory_mib = 4096;
            instance.disk_gib = 1;
            store
                .create_instance(instance, Duration::ZERO, bento_types::Capacity::unbounded())
                .await
                .unwrap();
        }

        assert!(matches!(
            store.choose_host(want(2049, 1), 1.0).await,
            Err(Error::NoPlacement { .. })
        ));
        // The fractional MiB is truncated by both checks: 4097 * 1.5 = 6145.5.
        let chosen = store.choose_host(want(2049, 1), 1.5).await.unwrap();
        assert_eq!(
            chosen.host.id, first,
            "equal weights keep the stable host order"
        );
        let error = store.choose_host(want(2050, 1), 1.5).await.unwrap_err();
        let Error::NoPlacement { reasons } = error else {
            panic!("expected placement refusal")
        };
        assert!(
            reasons.contains("alpha: has 2049 MiB left of 6145"),
            "{reasons}"
        );
        assert!(
            reasons.contains("bravo: has 2049 MiB left of 6145"),
            "{reasons}"
        );
        assert!(
            matches!(
                store.choose_host(want(2049, 101), 1.5).await,
                Err(Error::NoPlacement { .. })
            ),
            "overcommit does not increase free disk"
        );

        let mut instance = crate::tests::test_instance(22, "overcommitted", &owner, &chosen.host);
        instance.memory_mib = 2049;
        instance.disk_gib = 1;
        store
            .create_instance(
                instance,
                Duration::ZERO,
                bento_types::Capacity::from_host(4097, 110, 1.5),
            )
            .await
            .unwrap();
        assert_eq!(
            store.choose_host(want(2049, 1), 1.5).await.unwrap().host.id,
            second
        );
    }

    #[tokio::test]
    async fn an_unreachable_runner_is_not_chosen() {
        let (store, alpha, bravo) = two_runners().await;
        store
            .observe_host(
                bravo,
                HostSeen {
                    error: Some("connection refused".into()),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        let chosen = store.choose_host(want(1024, 1), 1.0).await.unwrap();
        assert_eq!(chosen.host.id, alpha);
    }

    #[tokio::test]
    async fn a_mixed_fleet_places_on_the_machine_of_the_requested_architecture() {
        let (store, alpha, bravo) = two_runners().await;
        store
            .record_host_image(bravo, version(Arch::X86_64, 2), true)
            .await
            .unwrap();

        let mut request = want(1024, 1);
        request.arch = Some(Arch::X86_64);
        let chosen = store.choose_host(request.clone(), 1.0).await.unwrap();
        assert_eq!(chosen.host.id, bravo);
        assert_eq!(chosen.version.checksum, Checksum::filled(2));

        request.arch = Some(Arch::Aarch64);
        let chosen = store.choose_host(request, 1.0).await.unwrap();
        assert_eq!(chosen.host.id, alpha);
        assert_eq!(chosen.version.checksum, Checksum::filled(1));

        // With no preference, each machine offers its own version.
        let chosen = store.choose_host(want(1024, 1), 1.0).await.unwrap();
        assert_eq!(chosen.version.arch, Arch::Aarch64);
    }

    #[tokio::test]
    async fn no_machine_with_the_requested_architecture_says_so() {
        let (store, _, _) = two_runners().await;
        let mut request = want(1024, 1);
        request.arch = Some(Arch::X86_64);
        let Err(Error::NoPlacement { reasons }) = store.choose_host(request, 1.0).await else {
            panic!("no machine holds an x86_64 version");
        };
        assert!(
            reasons.contains("alpha: holds no x86_64 version of debian-13"),
            "{reasons}"
        );
        assert!(
            reasons.contains("bravo: holds no x86_64 version"),
            "{reasons}"
        );
    }

    #[tokio::test]
    async fn a_machine_without_the_image_is_not_chosen() {
        let (store, _, _) = two_runners().await;
        let mut request = want(1024, 1);
        request.image_name = "ubuntu-24".into();
        let Err(Error::NoPlacement { reasons }) = store.choose_host(request, 1.0).await else {
            panic!("no machine holds ubuntu-24");
        };
        assert!(
            reasons.contains("holds no version of ubuntu-24"),
            "{reasons}"
        );
        // The same machines still take debian-13.
        let chosen = store.choose_host(want(1024, 1), 1.0).await.unwrap();
        assert!(chosen.host.id.0 > 0);
    }

    #[tokio::test]
    async fn the_first_machine_takes_slot_zero_by_itself() {
        // A deployment with no slot holds every address in slot 0, which
        // the one machine running them owns (SPEC 9.1). Without it a new
        // deployment could place nothing.
        let store = new_test_store().await;
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let slots = store.slots().await.unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(
            (slots[0].number, slots[0].owner_host_id),
            (SlotNumber(0), alpha.id)
        );

        // A second machine does not take a slot this way. It joins the
        // fleet with none until an operator gives it one, which is what
        // makes it ineligible for placement below.
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu:///system")
            .await
            .unwrap();
        let slots = store.slots().await.unwrap();
        assert_eq!(slots.len(), 1, "a second machine claimed a slot");
        assert_eq!(slots[0].owner_host_id, alpha.id);

        hold_debian(&store, &[alpha.id, bravo.id]).await;
        for (host, machine) in [(alpha.id, ALPHA), (bravo.id, BRAVO)] {
            store
                .observe_host(host, seen(machine, 23527, 100))
                .await
                .unwrap();
        }
        // Both machines are healthy, but only the one holding a slot has
        // addresses to give.
        for _ in 0..4 {
            let chosen = store.choose_host(want(1024, 1), 1.0).await.unwrap();
            assert_eq!(
                chosen.host.id, alpha.id,
                "a machine with no slot was chosen"
            );
        }
    }
}
