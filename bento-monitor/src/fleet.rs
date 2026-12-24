//! Every machine of the deployment, not only the one the screen runs on
//! (SPEC 19.4).
//!
//! A runner refuses any request without the controller epoch and an
//! unexpired lease (SPEC 15.3, 15.4), and taking a lease would fence the
//! running control plane out. So the monitor never calls a runner. It reads
//! what the controller recorded in `host_observations` on its poll tick
//! (SPEC 17.7).
//!
//! A machine with no control plane has no such database. It reads its own
//! fence instead: the accepted epoch says which controller it follows.

use std::path::Path;

use bento_config::Config;
use bento_store::{Observation, Store};
use bento_types::{Arch, Deployment, Host, Lease, Placement, Slot, SlotNumber, SlotState};
use bento_types::{HostHealth, HostId};
use time::OffsetDateTime;

use crate::error::ReadError;
use crate::role::Role;

/// What the Fleet screen shows, which depends on what this machine is.
#[derive(Debug)]
pub enum View {
    /// The controller's record of every machine.
    Controller(Result<Fleet, ReadError>),
    /// A runner has no fleet record. It knows which controller it follows.
    Runner(Result<Fence, ReadError>),
}

impl View {
    /// Reads the fleet for `role`. The libvirt census and the host sample
    /// are read elsewhere; this is only what the deployment knows.
    pub fn read(
        runtime: &tokio::runtime::Runtime,
        role: Role,
        config: Option<&Config>,
        machine_id: Option<&str>,
    ) -> View {
        let Some(config) = config else {
            return match role {
                Role::Controller => View::Controller(Err(ReadError::NoConfig)),
                Role::Runner => View::Runner(Err(ReadError::NoConfig)),
            };
        };
        match role {
            Role::Controller => View::Controller(Fleet::read(runtime, &config.db_path, machine_id)),
            Role::Runner => View::Runner(Fence::read(config, machine_id)),
        }
    }
}

/// The deployment as the controller last saw it.
#[derive(Debug)]
pub struct Fleet {
    pub deployment: Deployment,
    pub lease: Option<Lease>,
    pub runners: Vec<Runner>,
    /// Instances across every machine. This is a count of rows, not a
    /// capacity: memory added across machines that cannot share it
    /// describes a machine that does not exist (SPEC 19.4).
    pub instances: usize,
    /// Instances whose `host_id` matches no host row.
    pub orphans: usize,
    /// Allowlist entries that have a current version to hold.
    pub images: usize,
}

impl Fleet {
    /// Reads one snapshot from the controller database.
    ///
    /// The database is opened read-only for each snapshot and closed
    /// again, the same way the libvirt census reconnects each time: a
    /// monitor left open overnight must hold nothing of the control
    /// plane's.
    pub fn read(
        runtime: &tokio::runtime::Runtime,
        db_path: &str,
        machine_id: Option<&str>,
    ) -> Result<Fleet, ReadError> {
        if !Path::new(db_path).is_file() {
            return Err(ReadError::NoControllerDb(db_path.to_string()));
        }
        runtime.block_on(async move {
            let store = Store::open_read_only(db_path)
                .await
                .map_err(|source| ReadError::Open {
                    path: db_path.to_string(),
                    source,
                })?;
            let fleet = collect(&store, machine_id).await;
            let _ = store.close().await;
            fleet
        })
    }

    /// The runner the cursor sits on, if the fleet has any.
    pub fn selected(&self, cursor: usize) -> Option<&Runner> {
        self.runners
            .get(cursor.min(self.runners.len().saturating_sub(1)))
    }
}

async fn collect(store: &Store, machine_id: Option<&str>) -> Result<Fleet, ReadError> {
    let deployment = store.deployment().await?;
    let lease = store.lease().await?;
    let hosts = store.hosts().await?;
    let slots = store.slots().await?;
    let instances = store.instances().await?;
    let images = store.images().await?;

    let mut runners = Vec::with_capacity(hosts.len());
    for host in &hosts {
        let observation = store.host_observation(host.id).await?;
        let arch = observation.as_ref().and_then(|seen| seen.arch);
        let mut ready = 0;
        let mut wanted = 0;
        // A machine runs only its own architecture, so an image counts for
        // it only when the image has a source for that one (SPEC 7.4).
        if let Some(arch) = arch {
            for image in images
                .iter()
                .filter(|image| image.sources.iter().any(|source| source.arch == arch))
            {
                wanted += 1;
                if store
                    .host_current_version(host.id, &image.name)
                    .await?
                    .is_some()
                {
                    ready += 1;
                }
            }
        }
        runners.push(Runner::new(
            host,
            observation,
            &slots,
            &instances,
            ready,
            wanted,
            machine_id,
        ));
    }

    let known: Vec<HostId> = hosts.iter().map(|host| host.id).collect();
    Ok(Fleet {
        deployment,
        lease,
        instances: instances.len(),
        orphans: instances
            .iter()
            .filter(|instance| !known.contains(&instance.host_id))
            .count(),
        images: images.iter().filter(|image| !image.is_retired()).count(),
        runners,
    })
}

/// One machine, as the controller last saw it (SPEC 19.4).
#[derive(Debug, Clone)]
pub struct Runner {
    pub id: HostId,
    pub name: String,
    pub machine_id: Option<String>,
    pub endpoint: Option<String>,
    pub underlay: Option<String>,
    pub enabled: bool,
    pub placement: Placement,
    pub health: HostHealth,
    pub last_contact_at: Option<OffsetDateTime>,
    pub accepted_epoch: i64,
    pub arch: Option<Arch>,
    pub cpu_count: Option<u64>,
    pub memory_total_mib: Option<u64>,
    pub storage_total_gib: Option<u64>,
    pub storage_available_gib: Option<u64>,
    pub hypervisor_version: Option<String>,
    pub last_error: Option<String>,
    /// The slots this machine owns, and what each one is doing.
    pub slots: Vec<(SlotNumber, SlotState)>,
    pub instances: usize,
    pub running: usize,
    /// What the instance rows on this machine reserve (SPEC 8.1).
    pub vcpu: u64,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub images_ready: usize,
    pub images_wanted: usize,
    /// Whether this row describes the machine the screen runs on.
    pub is_local: bool,
}

impl Runner {
    fn new(
        host: &Host,
        observation: Option<Observation>,
        slots: &[Slot],
        instances: &[bento_types::Instance],
        images_ready: usize,
        images_wanted: usize,
        machine_id: Option<&str>,
    ) -> Runner {
        let observation = observation.unwrap_or(Observation {
            health: HostHealth::Unknown,
            last_contact_at: None,
            accepted_epoch: 0,
            arch: None,
            cpu_count: None,
            memory_total_mib: None,
            storage_total_gib: None,
            storage_available_gib: None,
            hypervisor_version: None,
            last_error: None,
        });
        let mine: Vec<&bento_types::Instance> = instances
            .iter()
            .filter(|instance| instance.host_id == host.id)
            .collect();
        Runner {
            id: host.id,
            name: host.name.clone(),
            machine_id: host.machine_id.clone(),
            endpoint: host.endpoint.clone(),
            underlay: host.underlay.clone(),
            enabled: host.enabled,
            placement: host.placement,
            health: observation.health,
            last_contact_at: observation.last_contact_at,
            accepted_epoch: observation.accepted_epoch,
            arch: observation.arch,
            cpu_count: observation.cpu_count,
            memory_total_mib: observation.memory_total_mib,
            storage_total_gib: observation.storage_total_gib,
            storage_available_gib: observation.storage_available_gib,
            hypervisor_version: observation.hypervisor_version,
            last_error: observation.last_error,
            slots: slots
                .iter()
                .filter(|slot| slot.owner_host_id == host.id)
                .map(|slot| (slot.number, slot.state.clone()))
                .collect(),
            instances: mine.len(),
            running: mine
                .iter()
                .filter(|instance| instance.state == bento_types::State::Running)
                .count(),
            vcpu: mine.iter().map(|instance| u64::from(instance.vcpu)).sum(),
            memory_mib: mine.iter().map(|instance| instance.memory_mib).sum(),
            disk_gib: mine.iter().map(|instance| instance.disk_gib).sum(),
            images_ready,
            images_wanted,
            is_local: match (&host.machine_id, machine_id) {
                (Some(host), Some(local)) => host == local,
                _ => false,
            },
        }
    }

    /// Whether the controller may place a new instance here, and why not
    /// when it may not (SPEC 8.2).
    pub fn refusal(&self) -> Option<&'static str> {
        if !self.enabled {
            return Some("disabled");
        }
        match self.placement {
            Placement::Draining => return Some("draining"),
            Placement::Removed => return Some("removed"),
            Placement::Active => {}
        }
        match self.health {
            HostHealth::Ok => None,
            HostHealth::Unknown => Some("never answered"),
            HostHealth::Unreachable => Some("unreachable"),
            HostHealth::Mismatched => Some("answers as another machine"),
        }
    }

    /// How the endpoint reads when the operator has not set one.
    pub fn endpoint_text(&self) -> String {
        self.endpoint
            .clone()
            .unwrap_or_else(|| "none (driven through the local libvirt socket)".to_string())
    }
}

/// What a runner machine knows without a controller database
/// (SPEC 15.4).
#[derive(Debug, Clone, Default)]
pub struct Fence {
    pub machine_id: Option<String>,
    pub listen: String,
    pub fence_db: String,
    pub accepted_epoch: i64,
    /// Objects this runner has accepted a generation for: instances and
    /// user networks it has been told to build.
    pub objects: i64,
    /// Mutations it has finished and remembers the outcome of.
    pub outcomes: i64,
    pub last_change_at: Option<OffsetDateTime>,
}

impl Fence {
    pub fn read(config: &Config, machine_id: Option<&str>) -> Result<Fence, ReadError> {
        let path = config.runner.fence_db.clone();
        if !Path::new(&path).is_file() {
            return Err(ReadError::NoFenceDb(path));
        }
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = rusqlite::Connection::open_with_flags(&path, flags).map_err(|source| {
            ReadError::Fence {
                path: path.clone(),
                source,
            }
        })?;
        // The runner owns this file. The monitor only reads it, and
        // SQLite is told so rather than trusted to be asked politely.
        conn.pragma_update(None, "query_only", true)
            .map_err(|source| ReadError::Fence {
                path: path.clone(),
                source,
            })?;

        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap_or(0)
        };
        let last: Option<String> = conn
            .query_row("SELECT MAX(finished_at) FROM request_outcomes", [], |row| {
                row.get(0)
            })
            .unwrap_or(None);
        Ok(Fence {
            machine_id: machine_id.map(str::to_owned),
            listen: config.runner.listen.clone(),
            accepted_epoch: conn
                .query_row("SELECT accepted_epoch FROM fence WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .map_err(|source| ReadError::Fence {
                    path: path.clone(),
                    source,
                })?,
            objects: count("object_generations"),
            outcomes: count("request_outcomes"),
            last_change_at: last.and_then(|text| {
                OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339).ok()
            }),
            fence_db: path,
        })
    }
}

/// The machine this screen runs on (SPEC 16.1). The hostname is a
/// label and drifts; `/etc/machine-id` is the key. It is read the way
/// `bentod` reads it, with the D-Bus fallback and the refusal of an empty
/// or uninitialized file, so that both name one machine the same way.
pub fn machine_id() -> Option<String> {
    bento_hostinfo::read_machine_id().ok()
}

/// How long ago something happened, for a screen that redraws every two
/// seconds. `None` reads as never.
pub fn ago(then: Option<OffsetDateTime>, now: OffsetDateTime) -> String {
    let Some(then) = then else {
        return "never".to_string();
    };
    let elapsed = now - then;
    if elapsed.is_negative() {
        // The controller wrote a time this machine has not reached. That
        // is a clock disagreement, and saying "in 4s" hides it.
        return format!("{}s ahead", elapsed.abs().whole_seconds());
    }
    match std::time::Duration::try_from(elapsed) {
        Ok(duration) => format!("{} ago", crate::host::human_duration(duration)),
        Err(_) => "never".to_string(),
    }
}

/// How long until something happens, for a deadline rather than a past
/// event. A deadline already gone reads as gone, not as a negative wait.
pub fn until(deadline: OffsetDateTime, now: OffsetDateTime) -> String {
    let left = deadline - now;
    match std::time::Duration::try_from(left) {
        Ok(duration) => format!("expires in {}", crate::host::human_duration(duration)),
        Err(_) => format!("ran out {}", ago(Some(deadline), now)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bento_store::HostSeen;
    use bento_types::Handover;
    use bento_types::{Checksum, HostId, Image, ImageSource, ImageVersion, InstanceId, UserId};
    use time::macros::datetime;

    #[test]
    fn this_machine_is_keyed_the_way_bentod_keys_it() {
        assert_eq!(machine_id(), bento_hostinfo::read_machine_id().ok());
    }

    fn host(id: i64, name: &str, machine_id: Option<&str>) -> Host {
        Host {
            id: HostId(id),
            machine_id: machine_id.map(str::to_owned),
            name: name.to_string(),
            libvirt_uri: String::new(),
            endpoint: Some(format!("http://10.0.0.{id}:10443")),
            underlay: Some(format!("10.0.0.{id}")),
            enabled: true,
            placement: Placement::Active,
            created_at: datetime!(2026-01-01 0:00 UTC),
        }
    }

    fn instance(host_id: i64, state: bento_types::State) -> bento_types::Instance {
        bento_types::Instance {
            uuid: InstanceId::from_u128(u128::try_from(host_id).unwrap() * 16 + state as u128),
            name: "vm".to_string(),
            owner_id: UserId(1),
            host_id: HostId(host_id),
            image_name: "debian-13".to_string(),
            base_checksum: Checksum::filled(0xaa),
            arch: Arch::X86_64,
            state,
            desired_state: bento_types::DesiredState::Running,
            hardware: bento_types::HardwareState::Current,
            address: "10.100.1.10".parse().unwrap(),
            mac: "52:54:00:00:00:01".parse().unwrap(),
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
            nested: false,
            ksm: false,
            http_port: 0,
            visibility: bento_types::Visibility::Private,
            created_at: datetime!(2026-01-01 0:00 UTC),
            last_seen_at: None,
            slot: Some(SlotNumber(0)),
        }
    }

    fn slot(number: u32, owner: i64, state: SlotState) -> Slot {
        Slot {
            state,
            ownership_epoch: 1,
            ..Slot::new(SlotNumber(number), HostId(owner))
        }
    }

    fn moving() -> SlotState {
        SlotState::Moving(Handover {
            source: HostId(2),
            destination: HostId(1),
            operation_id: "op".into(),
        })
    }

    fn runner(host: &Host, observation: Option<Observation>) -> Runner {
        Runner::new(
            host,
            observation,
            &[slot(0, 1, SlotState::Active), slot(1, 2, moving())],
            &[
                instance(1, bento_types::State::Running),
                instance(1, bento_types::State::Stopped),
                instance(2, bento_types::State::Running),
            ],
            1,
            2,
            Some("ebb80f403ef641deaa486417f2b6992a"),
        )
    }

    fn observation(health: HostHealth) -> Observation {
        Observation {
            health,
            last_contact_at: Some(datetime!(2026-01-01 0:00 UTC)),
            accepted_epoch: 7,
            arch: Some(Arch::Aarch64),
            cpu_count: Some(8),
            memory_total_mib: Some(15685),
            storage_total_gib: Some(400),
            storage_available_gib: Some(120),
            hypervisor_version: Some("libvirt local RPC".to_string()),
            last_error: None,
        }
    }

    #[test]
    fn a_runner_row_counts_only_what_sits_on_that_machine() {
        let host = host(1, "konata", Some("ebb80f403ef641deaa486417f2b6992a"));
        let runner = runner(&host, Some(observation(HostHealth::Ok)));
        assert_eq!(runner.instances, 2);
        assert_eq!(runner.running, 1);
        assert_eq!(runner.memory_mib, 4096);
        assert_eq!(runner.disk_gib, 40);
        assert_eq!(runner.vcpu, 4);
        assert_eq!(runner.slots, vec![(SlotNumber(0), SlotState::Active)]);
        assert!(runner.is_local, "the machine ids match");
        assert_eq!(runner.refusal(), None);
    }

    #[test]
    fn a_machine_the_controller_never_reached_says_so_rather_than_showing_zeroes() {
        let host = host(2, "tsukasa", None);
        let runner = runner(&host, None);
        assert_eq!(runner.health, HostHealth::Unknown);
        assert_eq!(runner.arch, None);
        assert_eq!(runner.refusal(), Some("never answered"));
        assert!(!runner.is_local);
        // The rows are still counted: the controller placed them, and a
        // machine it cannot reach still holds them.
        assert_eq!(runner.instances, 1);
        assert_eq!(runner.slots, vec![(SlotNumber(1), moving())]);
    }

    #[test]
    fn a_machine_that_takes_nothing_new_says_which_reason_stopped_it() {
        let mut host = host(1, "konata", None);
        host.placement = Placement::Draining;
        assert_eq!(
            runner(&host, Some(observation(HostHealth::Ok))).refusal(),
            Some("draining")
        );
        host.placement = Placement::Active;
        host.enabled = false;
        assert_eq!(
            runner(&host, Some(observation(HostHealth::Ok))).refusal(),
            Some("disabled")
        );
        host.enabled = true;
        assert_eq!(
            runner(&host, Some(observation(HostHealth::Mismatched))).refusal(),
            Some("answers as another machine")
        );
    }

    #[test]
    fn readiness_is_counted_per_architecture_in_a_mixed_fleet() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let directory = tempfile::tempdir().expect("tempdir");
        let db = directory.path().join("bento.db").display().to_string();
        let fleet = runtime.block_on(async {
            let store = Store::open(&db).await.expect("open");
            let source = |arch, name: &str| ImageSource {
                arch,
                url: format!("https://example.org/{name}.qcow2"),
                pinned: None,
            };
            store
                .sync_allowlist(vec![
                    Image {
                        name: "debian-13".to_string(),
                        sources: vec![
                            source(Arch::X86_64, "debian-amd64"),
                            source(Arch::Aarch64, "debian-arm64"),
                        ],
                    },
                    Image {
                        name: "fedora-44".to_string(),
                        sources: vec![source(Arch::X86_64, "fedora-amd64")],
                    },
                ])
                .await
                .expect("allowlist");
            let mut ids = Vec::new();
            for (machine, name, arch) in [
                ("00000000000000000000000000000001", "konata", Arch::X86_64),
                ("00000000000000000000000000000002", "tsukasa", Arch::Aarch64),
            ] {
                let host = store
                    .ensure_host(machine, name, "qemu:///system")
                    .await
                    .expect("host");
                store
                    .observe_host(
                        host.id,
                        HostSeen {
                            machine_id: Some(machine.to_string()),
                            arch: Some(arch),
                            ..HostSeen::default()
                        },
                    )
                    .await
                    .expect("observation");
                ids.push(host.id);
            }
            // Only the x86_64 machine holds a version.
            store
                .record_host_image(
                    ids[0],
                    ImageVersion {
                        checksum: Checksum::filled(0xaa),
                        image_name: "debian-13".to_string(),
                        arch: Arch::X86_64,
                        size: 1,
                        virtual_size: None,
                        fetched_at: datetime!(2026-01-01 0:00 UTC),
                    },
                    true,
                )
                .await
                .expect("version");
            let fleet = collect(&store, None).await.expect("fleet");
            store.close().await.expect("close");
            fleet
        });
        let counts: Vec<_> = fleet
            .runners
            .iter()
            .map(|runner| {
                (
                    runner.name.as_str(),
                    runner.images_ready,
                    runner.images_wanted,
                )
            })
            .collect();
        // The aarch64 machine wants only the image with an aarch64 source.
        assert_eq!(counts, vec![("konata", 1, 2), ("tsukasa", 0, 1)]);
    }

    #[test]
    fn a_missing_database_names_the_path_rather_than_reporting_an_empty_fleet() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let error = Fleet::read(&runtime, "/no/such/bento.db", None).expect_err("no database");
        assert!(matches!(error, ReadError::NoControllerDb(_)));
        let error = error.to_string();
        assert!(error.contains("/no/such/bento.db"), "{error}");
        assert!(error.contains("only guests"), "{error}");

        let mut config = Config::default();
        config.runner.fence_db = "/no/such/runner.db".to_string();
        let error = Fence::read(&config, None).expect_err("no fence");
        assert!(matches!(error, ReadError::NoFenceDb(_)));
        let error = error.to_string();
        assert!(error.contains("/no/such/runner.db"), "{error}");
    }

    #[test]
    fn a_lease_reads_as_the_time_it_has_left_or_as_gone() {
        let now = datetime!(2026-01-01 1:00 UTC);
        assert_eq!(
            until(datetime!(2026-01-01 1:00:40 UTC), now),
            "expires in 40s"
        );
        assert_eq!(
            until(datetime!(2026-01-01 0:58 UTC), now),
            "ran out 2m 0s ago"
        );
    }

    #[test]
    fn a_contact_time_reads_as_an_age_and_a_clock_disagreement_reads_as_one() {
        let now = datetime!(2026-01-01 1:00 UTC);
        assert_eq!(ago(None, now), "never");
        assert_eq!(ago(Some(datetime!(2026-01-01 0:59 UTC)), now), "1m 0s ago");
        assert_eq!(
            ago(Some(datetime!(2026-01-01 1:00:30 UTC)), now),
            "30s ahead"
        );
    }
}
