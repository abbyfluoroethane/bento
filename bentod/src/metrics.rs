//! The measurements behind the dashboard charts (SPEC 17.7).
//!
//! A task in `serve` reads every machine every 30 seconds into a ring buffer
//! per series. The buffer holds 24 hours, the widest window the API accepts.
//! The controller reads its own machine through libvirt and every other
//! machine through the runner protocol; both arrive as the same reading, and
//! the rate arithmetic happens once, here.
//!
//! Nothing is written to the database: a restart empties the charts and they
//! refill over the following hour.
//!
//! [`SamplerTask`] is the thin host-touching part. [`Sampler`] takes readings
//! as arguments, so its deltas, buffers, and totals are tested without a host.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use bento_api::{BackendError, HostMetrics, InstanceMetrics, Metrics, Point, UserMetrics};
use bento_hostinfo::CpuTimes;
use bento_hypervisor::{DomainSample, DomainSampler};
use bento_lifecycle::Manager;
use bento_store::Store;
use bento_types::{HostId, Instance, InstanceId, UserId};

/// How often [`SamplerTask::tick`] runs; the charts poll on the same period.
pub(crate) const INTERVAL: Duration = Duration::from_secs(30);
/// Points kept per series: 24 hours.
const CAPACITY: usize = 24 * 60 * 60 / 30;

const MIB_BYTES: u64 = 1024 * 1024;
const GIB_BYTES: u64 = 1024 * 1024 * 1024;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
/// Processor time one fully busy virtual processor spends each second.
const NS_PER_SEC: f64 = 1_000_000_000.0;

/// How old a reading may be and still count in an account total, and the
/// longest gap a counter delta may span. A stopped domain or an unreachable
/// runner sends no reading; this keeps its last rate out of the total.
const FRESH_FOR: i64 = 2 * INTERVAL.as_secs() as i64;

/// A bounded series, oldest first.
#[derive(Debug, Default)]
struct Series(VecDeque<Point>);

impl Series {
    fn push(&mut self, at: i64, value: f64) {
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(Point { at, value });
    }

    /// The points inside `window`, oldest first.
    fn window(&self, window: Duration, now: i64) -> Vec<Point> {
        let first = now - window.as_secs() as i64;
        self.0
            .iter()
            .filter(|point| point.at >= first)
            .copied()
            .collect()
    }

    fn last(&self) -> f64 {
        self.0.back().map_or(0.0, |point| point.value)
    }
}

/// The cumulative processor-time counter of one domain, and what a new
/// reading of it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuCounter {
    Unseen,
    Seen { ns: u64, at: i64 },
}

/// The result of folding one reading into a [`CpuCounter`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum CpuStep {
    /// First reading, or the first after a gap: nothing to measure from.
    Baseline,
    /// Processor time spent per wall-clock second, in nanoseconds.
    Rate(f64),
    /// The counter went backwards, so the domain restarted. The old rate
    /// belongs to the domain that ended.
    Reset,
}

impl CpuCounter {
    /// Moves to the new reading. A gap longer than [`FRESH_FOR`] would
    /// average a rate over time the domain did not run, so it is a baseline.
    fn advance(&mut self, ns: u64, at: i64) -> CpuStep {
        let step = match *self {
            CpuCounter::Seen {
                ns: before,
                at: then,
            } if at - then <= FRESH_FOR => match ns.checked_sub(before) {
                None => CpuStep::Reset,
                Some(_) if at <= then => return CpuStep::Baseline,
                Some(spent) => CpuStep::Rate(spent as f64 / (at - then) as f64),
            },
            _ => CpuStep::Baseline,
        };
        *self = CpuCounter::Seen { ns, at };
        step
    }
}

/// What one instance is using.
#[derive(Debug)]
struct InstanceState {
    owner_id: UserId,
    /// The machine that runs it; the account total measures against its cores.
    host_id: HostId,
    /// Percentage of the instance's own virtual processors.
    cpu_pct: Series,
    memory_used_mib: Series,
    storage_used_gib: f64,
    /// Processor time per wall-clock second, in nanoseconds (one busy
    /// virtual processor is 1e9). Apart from `cpu_pct` because the account
    /// total measures against host cores.
    cpu_ns_per_sec: f64,
    counter: CpuCounter,
    /// When the last reading arrived. The account total counts only a fresh
    /// one; the per-instance series keep their points.
    last_seen: i64,
}

impl InstanceState {
    fn new(owner_id: UserId, host_id: HostId, at: i64) -> Self {
        Self {
            owner_id,
            host_id,
            cpu_pct: Series::default(),
            memory_used_mib: Series::default(),
            storage_used_gib: 0.0,
            cpu_ns_per_sec: 0.0,
            counter: CpuCounter::Unseen,
            last_seen: at,
        }
    }

    fn is_fresh(&self, now: i64) -> bool {
        now - self.last_seen <= FRESH_FOR
    }
}

/// The series of one machine.
#[derive(Debug, Default)]
struct HostState {
    /// A chart label; the host row id is the key (SPEC 16.1).
    name: String,
    cpu_pct: Series,
    memory_used_mib: Series,
    memory_total_mib: u64,
    storage_used_gib: f64,
    storage_total_gib: u64,
    cpu_count: u64,
    previous_cpu: Option<CpuTimes>,
}

#[derive(Debug, Default)]
struct State {
    /// Ordered by host row id, so the list is stable between polls.
    hosts: BTreeMap<HostId, HostState>,
    instances: HashMap<InstanceId, InstanceState>,
}

/// One host reading, as [`Sampler::record_host`] wants it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostReading {
    pub(crate) cpu: Option<CpuTimes>,
    pub(crate) memory_total_bytes: u64,
    pub(crate) memory_available_bytes: u64,
    pub(crate) storage_total_bytes: u64,
    pub(crate) storage_available_bytes: u64,
    pub(crate) cpu_count: u64,
}

/// The live [`Metrics`] implementation: holds the series, answers the API.
#[derive(Debug, Default)]
pub(crate) struct Sampler {
    state: Mutex<State>,
}

impl Sampler {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Lists a machine and its size without a usage reading. An unreachable
    /// machine still belongs on the dashboard; its charts stay empty until
    /// it answers.
    pub(crate) fn record_known(
        &self,
        host_id: HostId,
        name: &str,
        cpu_count: u64,
        memory_total_mib: u64,
        storage_total_gib: u64,
    ) {
        let mut state = self.state.lock().expect("metrics state");
        let entry = state.hosts.entry(host_id).or_default();
        entry.name = name.to_owned();
        // A remembered figure never overwrites a reported one.
        if entry.memory_total_mib == 0 {
            entry.memory_total_mib = memory_total_mib;
        }
        if entry.storage_total_gib == 0 {
            entry.storage_total_gib = storage_total_gib;
        }
        if entry.cpu_count == 0 {
            entry.cpu_count = cpu_count;
        }
    }

    /// Drops the series of a machine that is no longer a host row.
    pub(crate) fn retain_hosts(&self, live: &[HostId]) {
        let mut state = self.state.lock().expect("metrics state");
        state.hosts.retain(|host_id, _| live.contains(host_id));
    }

    /// Folds one host reading into the series. The processor share needs two
    /// readings, so the first records no processor point.
    pub(crate) fn record_host(&self, host_id: HostId, name: &str, reading: HostReading, at: i64) {
        let mut state = self.state.lock().expect("metrics state");
        let host = state.hosts.entry(host_id).or_default();
        host.name = name.to_owned();
        if let (Some(before), Some(after)) = (host.previous_cpu, reading.cpu)
            && let Some(busy) = bento_hostinfo::busy_fraction(before, after)
        {
            host.cpu_pct.push(at, busy * 100.0);
        }
        if reading.cpu.is_some() {
            host.previous_cpu = reading.cpu;
        }
        let used = reading
            .memory_total_bytes
            .saturating_sub(reading.memory_available_bytes);
        host.memory_used_mib.push(at, used as f64 / MIB);
        host.memory_total_mib = reading.memory_total_bytes / MIB_BYTES;
        let storage_used = reading
            .storage_total_bytes
            .saturating_sub(reading.storage_available_bytes);
        host.storage_used_gib = storage_used as f64 / GIB;
        host.storage_total_gib = reading.storage_total_bytes / GIB_BYTES;
        host.cpu_count = reading.cpu_count;
    }

    /// Folds one domain reading into the series of an instance. The first
    /// reading records memory but no processor point (see [`CpuCounter`]).
    pub(crate) fn record_instance(
        &self,
        uuid: InstanceId,
        owner_id: UserId,
        host_id: HostId,
        sample: &DomainSample,
        storage_used_gib: f64,
        at: i64,
    ) {
        let mut state = self.state.lock().expect("metrics state");
        let entry = state
            .instances
            .entry(uuid)
            .or_insert_with(|| InstanceState::new(owner_id, host_id, at));
        entry.owner_id = owner_id;
        entry.host_id = host_id;
        entry.storage_used_gib = storage_used_gib;
        if let Some(rss_kib) = sample.rss_kib {
            entry.memory_used_mib.push(at, rss_kib as f64 / 1024.0);
        }
        entry.last_seen = at;
        match entry.counter.advance(sample.cpu_time_ns, at) {
            CpuStep::Rate(rate) => {
                entry.cpu_ns_per_sec = rate;
                let vcpus = sample.vcpus.max(1) as f64;
                entry
                    .cpu_pct
                    .push(at, (rate / (vcpus * NS_PER_SEC) * 100.0).clamp(0.0, 100.0));
            }
            CpuStep::Baseline | CpuStep::Reset => entry.cpu_ns_per_sec = 0.0,
        }
    }

    /// Drops the series of an instance that no longer exists.
    pub(crate) fn retain(&self, live: &[InstanceId]) {
        let mut state = self.state.lock().expect("metrics state");
        state.instances.retain(|uuid, _| live.contains(uuid));
    }
}

/// How the controller reads a machine that is not its own: a
/// [`bento_runner::Operation::Sample`] over the runner protocol.
#[async_trait]
pub(crate) trait RemoteSampler: Send + Sync {
    async fn sample(&self, host: &bento_types::Host) -> anyhow::Result<bento_runner::Samples>;
}

/// Reads every machine and every running domain into a [`Sampler`].
pub(crate) struct SamplerTask {
    pub(crate) sampler: Arc<Sampler>,
    pub(crate) store: Store,
    pub(crate) manager: Arc<Manager>,
    pub(crate) domains: Arc<dyn DomainSampler>,
    pub(crate) storage_dir: String,
    /// The machine this controller runs on, read through the local libvirt
    /// socket; every other machine is asked.
    pub(crate) local_host_id: HostId,
    /// Reads the other machines; `None` when there are none to read.
    pub(crate) remote: Option<Arc<dyn RemoteSampler>>,
}

impl SamplerTask {
    /// Takes one reading of every machine and of every running instance.
    pub(crate) async fn tick(&self) {
        let at = time::OffsetDateTime::now_utc().unix_timestamp();
        let instances = match self.store.instances().await {
            Ok(instances) => instances,
            Err(error) => {
                tracing::warn!(%error, "metrics sampler: listing instances");
                return;
            }
        };
        self.sampler.retain(
            &instances
                .iter()
                .map(|instance| instance.uuid)
                .collect::<Vec<_>>(),
        );

        let hosts = match self.store.hosts().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::warn!(%error, "metrics sampler: listing machines");
                return;
            }
        };
        // A retired machine holds no guests and is not charted (SPEC 21.5).
        let hosts: Vec<_> = hosts
            .into_iter()
            .filter(|host| host.placement != bento_types::Placement::Removed)
            .collect();
        self.sampler
            .retain_hosts(&hosts.iter().map(|host| host.id).collect::<Vec<_>>());

        for host in &hosts {
            if host.id == self.local_host_id {
                self.read_local(host, &instances, at).await;
            } else {
                self.read_remote(host, &instances, at).await;
            }
        }
    }

    /// Reads this machine through its own libvirt socket and filesystem.
    async fn read_local(&self, host: &bento_types::Host, instances: &[Instance], at: i64) {
        let memory = bento_hostinfo::read_memory().unwrap_or_default();
        let storage = bento_hostinfo::disk_usage(Path::new(&self.storage_dir)).unwrap_or_default();
        self.sampler.record_host(
            host.id,
            &host.name,
            HostReading {
                cpu: bento_hostinfo::read_cpu().ok().flatten(),
                memory_total_bytes: memory.total,
                memory_available_bytes: memory.available,
                storage_total_bytes: storage.total,
                storage_available_bytes: storage.available,
                cpu_count: u64::try_from(bento_hostinfo::cpu_count()).unwrap_or(0),
            },
            at,
        );

        for instance in instances.iter().filter(|i| i.host_id == host.id) {
            // A stopped domain has no sample; one libvirt failure must not
            // stop the rest.
            let sample = match self.domains.sample(&instance.name).await {
                Ok(Some(sample)) => sample,
                Ok(None) => continue,
                Err(error) => {
                    tracing::debug!(name = %instance.name, %error, "metrics: sampling domain");
                    continue;
                }
            };
            let overlay = self.manager.overlay_path(instance.uuid);
            let storage_used_gib = overlay_size_gib(&overlay);
            self.sampler.record_instance(
                instance.uuid,
                instance.owner_id,
                host.id,
                &sample,
                storage_used_gib,
                at,
            );
        }
    }

    /// Asks another machine what it and its guests are using. One that does
    /// not answer is still listed, with the size it last reported
    /// (SPEC 17.7).
    async fn read_remote(&self, host: &bento_types::Host, instances: &[Instance], at: i64) {
        let samples = match &self.remote {
            Some(remote) => match remote.sample(host).await {
                Ok(samples) => Some(samples),
                Err(error) => {
                    tracing::debug!(runner = %host.name, %error, "metrics: sampling a machine");
                    None
                }
            },
            None => None,
        };
        let Some(samples) = samples else {
            self.remember(host).await;
            return;
        };

        self.sampler.record_host(
            host.id,
            &host.name,
            HostReading {
                cpu: samples.host.cpu.map(|cpu| CpuTimes {
                    total: cpu.total,
                    idle: cpu.idle,
                }),
                memory_total_bytes: samples.host.memory_total_bytes,
                memory_available_bytes: samples.host.memory_available_bytes,
                storage_total_bytes: samples.host.storage_total_bytes,
                storage_available_bytes: samples.host.storage_available_bytes,
                cpu_count: samples.host.cpu_count,
            },
            at,
        );

        let owners: HashMap<InstanceId, UserId> = instances
            .iter()
            .map(|instance| (instance.uuid, instance.owner_id))
            .collect();
        for usage in samples.domains {
            // Only the controller knows an instance's owner; a domain with no
            // row is not charted.
            let Some(owner_id) = owners.get(&usage.uuid).copied() else {
                continue;
            };
            self.sampler.record_instance(
                usage.uuid,
                owner_id,
                host.id,
                &DomainSample {
                    cpu_time_ns: usage.cpu_time_ns,
                    vcpus: usage.vcpus,
                    rss_kib: usage.rss_kib,
                },
                usage.storage_used_bytes as f64 / GIB,
                at,
            );
        }
    }

    /// Lists a machine that did not answer with its last reported size.
    async fn remember(&self, host: &bento_types::Host) {
        let observed = match self.store.host_observation(host.id).await {
            Ok(observed) => observed,
            Err(error) => {
                tracing::debug!(runner = %host.name, %error, "metrics: reading an observation");
                None
            }
        };
        let (cpu_count, memory_total_mib, storage_total_gib) = observed.map_or((0, 0, 0), |o| {
            (
                o.cpu_count.unwrap_or_default(),
                o.memory_total_mib.unwrap_or_default(),
                o.storage_total_gib.unwrap_or_default(),
            )
        });
        self.sampler.record_known(
            host.id,
            &host.name,
            cpu_count,
            memory_total_mib,
            storage_total_gib,
        );
    }
}

/// The space an overlay occupies on disk. A thin qcow2 is far smaller than
/// its virtual size.
fn overlay_size_gib(path: &Path) -> f64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(0.0, |meta| (meta.blocks() * 512) as f64 / GIB)
}

impl Sampler {
    fn host_series(&self, window: Duration) -> Vec<HostMetrics> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let state = self.state.lock().expect("metrics state");
        state
            .hosts
            .iter()
            .map(|(host_id, host)| HostMetrics {
                host_id: *host_id,
                host_name: host.name.clone(),
                cpu_pct: host.cpu_pct.window(window, now),
                memory_used_mib: host.memory_used_mib.window(window, now),
                memory_total_mib: host.memory_total_mib,
                storage_used_gib: host.storage_used_gib,
                storage_total_gib: host.storage_total_gib,
                cpu_count: host.cpu_count,
                placeholder: false,
            })
            .collect()
    }

    /// An instance with no readings yet answers empty, so the chart says
    /// "No samples yet" instead of showing a zero.
    fn instance_series(&self, uuid: InstanceId, window: Duration) -> InstanceMetrics {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let state = self.state.lock().expect("metrics state");
        state
            .instances
            .get(&uuid)
            .map_or_else(InstanceMetrics::default, |entry| InstanceMetrics {
                cpu_pct: entry.cpu_pct.window(window, now),
                memory_used_mib: entry.memory_used_mib.window(window, now),
                storage_used_gib: entry.storage_used_gib,
                placeholder: false,
            })
    }

    /// Storage counts at any age, since a stopped instance still holds its
    /// disk. Processor and memory count only while the instance is read.
    /// Each instance is measured against the cores of its own machine and
    /// the shares are added, so accounts compare fairly.
    fn user_totals(&self, user_id: UserId) -> UserMetrics {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let state = self.state.lock().expect("metrics state");
        let mut totals = UserMetrics::default();
        let mut cpu_pct = 0.0;
        for entry in state
            .instances
            .values()
            .filter(|entry| entry.owner_id == user_id)
        {
            let cores = state
                .hosts
                .get(&entry.host_id)
                .map_or(0, |host| host.cpu_count)
                .max(1) as f64;
            if entry.is_fresh(now) {
                cpu_pct += entry.cpu_ns_per_sec / (cores * NS_PER_SEC) * 100.0;
                totals.memory_used_mib += bento_types::whole_u64(entry.memory_used_mib.last());
            }
            totals.storage_used_gib += entry.storage_used_gib;
        }
        totals.cpu_pct = cpu_pct.clamp(0.0, 100.0);
        totals
    }
}

#[async_trait]
impl Metrics for Sampler {
    async fn hosts(&self, window: Duration) -> Result<Vec<HostMetrics>, BackendError> {
        Ok(self.host_series(window))
    }

    async fn instance(
        &self,
        uuid: InstanceId,
        window: Duration,
    ) -> Result<InstanceMetrics, BackendError> {
        Ok(self.instance_series(uuid, window))
    }

    async fn user(&self, user_id: UserId) -> Result<UserMetrics, BackendError> {
        Ok(self.user_totals(user_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bento_types::HostId;

    fn reading(busy_total: u64, busy_idle: u64) -> HostReading {
        HostReading {
            cpu: Some(CpuTimes {
                total: busy_total,
                idle: busy_idle,
            }),
            memory_total_bytes: 16 * 1024 * 1024 * 1024,
            memory_available_bytes: 4 * 1024 * 1024 * 1024,
            storage_total_bytes: 160 * 1024 * 1024 * 1024,
            storage_available_bytes: 60 * 1024 * 1024 * 1024,
            cpu_count: 8,
        }
    }

    /// The machine every test below records against, unless it names a
    /// second one.
    const HOST: HostId = HostId(7);
    const HOST_NAME: &str = "runner.example.org";

    fn id(name: &str) -> InstanceId {
        crate::test_fixtures::test_uuid(name)
    }

    fn sampler() -> Sampler {
        Sampler::new()
    }

    /// The series are read against the wall clock, so a test that pushes
    /// a point has to place it near now for a window to contain it.
    fn now() -> i64 {
        time::OffsetDateTime::now_utc().unix_timestamp()
    }

    #[test]
    fn the_first_host_reading_has_no_processor_point() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts.len(), 1);
        let host = &hosts[0];
        assert_eq!(host.host_id, HostId(7));
        assert_eq!(host.host_name, "runner.example.org");
        // Memory and storage are absolute, so one reading is enough.
        assert_eq!(host.memory_used_mib.len(), 1);
        assert_eq!(host.memory_used_mib[0].value, 12.0 * 1024.0);
        assert_eq!(host.memory_total_mib, 16 * 1024);
        assert_eq!(host.storage_used_gib, 100.0);
        assert_eq!(host.storage_total_gib, 160);
        assert_eq!(host.cpu_count, 8);
        // Processor time is a counter, so a share needs two readings.
        assert!(host.cpu_pct.is_empty());
        assert!(!host.placeholder);

        sampler.record_host(HOST, HOST_NAME, reading(2000, 1600), t + 30);
        let hosts = sampler.host_series(Duration::from_secs(3600));
        let host = &hosts[0];
        assert_eq!(host.cpu_pct.len(), 1);
        assert_eq!(host.cpu_pct[0].value, 25.0);
    }

    #[test]
    fn instance_processor_time_becomes_a_share_of_its_own_vcpus() {
        let sampler = sampler();
        let at = now();
        // Two virtual processors, both idle to start.
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(0, 2, Some(512 * 1024)),
            1.5,
            at,
        );
        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert!(metrics.cpu_pct.is_empty(), "one reading is not a rate");
        assert_eq!(metrics.memory_used_mib.len(), 1);
        assert_eq!(metrics.memory_used_mib[0].value, 512.0);
        assert_eq!(metrics.storage_used_gib, 1.5);

        // 30 seconds later one of the two processors was fully busy:
        // 30e9 nanoseconds of processor time over 30 seconds of wall
        // clock, against two virtual processors, is 50 percent.
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(30_000_000_000, 2, Some(512 * 1024)),
            1.5,
            at + 30,
        );
        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert_eq!(metrics.cpu_pct.len(), 1);
        assert_eq!(metrics.cpu_pct[0].value, 50.0);
    }

    fn sample(cpu_time_ns: u64, vcpus: u32, rss_kib: Option<u64>) -> DomainSample {
        DomainSample {
            cpu_time_ns,
            vcpus,
            rss_kib,
        }
    }

    #[test]
    fn a_restarted_domain_resets_rather_than_spiking() {
        let sampler = sampler();
        let t = now();
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(90_000_000_000, 2, None),
            0.0,
            t,
        );
        // The domain restarted, so its cumulative counter went backwards.
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(5_000_000_000, 2, None),
            0.0,
            t + 30,
        );
        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert!(
            metrics.cpu_pct.is_empty(),
            "a backwards counter must not produce a point: {:?}",
            metrics.cpu_pct
        );
        // The next reading measures from the new baseline.
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(35_000_000_000, 2, None),
            0.0,
            t + 60,
        );
        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert_eq!(metrics.cpu_pct.len(), 1);
        assert_eq!(metrics.cpu_pct[0].value, 50.0);
    }

    #[test]
    fn a_guest_without_memory_statistics_still_charts_its_processor() {
        let sampler = sampler();
        let t = now();
        sampler.record_instance(id("a"), UserId(1), HOST, &sample(0, 1, None), 0.0, t);
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(15_000_000_000, 1, None),
            0.0,
            t + 30,
        );
        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert_eq!(metrics.cpu_pct.len(), 1);
        assert_eq!(metrics.cpu_pct[0].value, 50.0);
        assert!(metrics.memory_used_mib.is_empty());
        // The figures that exist are real, so nothing is flagged.
        assert!(!metrics.placeholder);
    }

    #[test]
    fn an_unknown_instance_answers_empty_rather_than_failing() {
        let sampler = sampler();
        let metrics = sampler.instance_series(id("no-such-uuid"), Duration::from_secs(3600));
        assert!(metrics.cpu_pct.is_empty());
        assert_eq!(metrics.storage_used_gib, 0.0);
        assert!(!metrics.placeholder);
    }

    #[test]
    fn a_user_total_measures_against_the_cores_of_the_host() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        // Two instances of one user, one of another.
        for (uuid, owner) in [
            (id("a"), UserId(1)),
            (id("b"), UserId(1)),
            (id("c"), UserId(2)),
        ] {
            sampler.record_instance(uuid, owner, HOST, &sample(0, 2, Some(1024 * 1024)), 2.0, t);
            sampler.record_instance(
                uuid,
                owner,
                HOST,
                &sample(30_000_000_000, 2, Some(1024 * 1024)),
                2.0,
                t + 30,
            );
        }
        let user = sampler.user_totals(UserId(1));
        // Each instance burned one core. Two cores of the host's eight
        // is 25 percent, not the 50 percent each instance shows against
        // its own two virtual processors.
        assert_eq!(user.cpu_pct, 25.0);
        assert_eq!(user.memory_used_mib, 2048);
        assert_eq!(user.storage_used_gib, 4.0);
        assert!(!user.placeholder);

        let other = sampler.user_totals(UserId(2));
        assert_eq!(other.memory_used_mib, 1024);
    }

    #[test]
    fn a_deleted_instance_is_dropped_from_the_series() {
        let sampler = sampler();
        let t = now();
        sampler.record_instance(
            id("gone"),
            UserId(1),
            HOST,
            &sample(0, 1, Some(1024)),
            1.0,
            t,
        );
        sampler.record_instance(
            id("kept"),
            UserId(1),
            HOST,
            &sample(0, 1, Some(1024)),
            1.0,
            t,
        );
        sampler.retain(&[id("kept")]);
        assert_eq!(
            sampler
                .instance_series(id("gone"), Duration::from_secs(3600))
                .storage_used_gib,
            0.0
        );
        assert_eq!(
            sampler
                .instance_series(id("kept"), Duration::from_secs(3600))
                .storage_used_gib,
            1.0
        );
    }

    #[test]
    fn each_machine_keeps_its_own_series() {
        let sampler = sampler();
        let t = now();
        // Two machines of different sizes, read at the same instant.
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        sampler.record_host(HOST, HOST_NAME, reading(2000, 1600), t + 30);
        let small = |total, idle| {
            let mut small = reading(total, idle);
            small.memory_total_bytes = 8 * 1024 * 1024 * 1024;
            small.memory_available_bytes = 6 * 1024 * 1024 * 1024;
            small.cpu_count = 4;
            small
        };
        sampler.record_host(HostId(3), "tsukasa.example.org", small(1000, 900), t);
        // Every tick of processor time was idle, so this machine did
        // nothing while the other one was a quarter busy.
        sampler.record_host(HostId(3), "tsukasa.example.org", small(2000, 1900), t + 30);

        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts.len(), 2, "both machines are charted");
        // Ordered by host row id, so the list does not shuffle between
        // polls.
        assert_eq!(hosts[0].host_id, HostId(3));
        assert_eq!(hosts[0].host_name, "tsukasa.example.org");
        assert_eq!(hosts[0].memory_total_mib, 8 * 1024);
        assert_eq!(hosts[0].cpu_count, 4);
        // One machine's reading must not become another's.
        assert_eq!(hosts[0].cpu_pct[0].value, 0.0);
        assert_eq!(hosts[1].host_id, HOST);
        assert_eq!(hosts[1].memory_total_mib, 16 * 1024);
        assert_eq!(hosts[1].cpu_pct[0].value, 25.0);
    }

    #[test]
    fn a_machine_that_did_not_answer_is_still_listed() {
        let sampler = sampler();
        sampler.record_known(HostId(3), "tsukasa.example.org", 4, 7549, 165);
        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_name, "tsukasa.example.org");
        assert_eq!(hosts[0].memory_total_mib, 7549);
        assert_eq!(hosts[0].storage_total_gib, 165);
        // Nothing was measured, so nothing is charted. The card shows
        // the machine and what is provisioned on it.
        assert!(hosts[0].cpu_pct.is_empty());
        assert!(hosts[0].memory_used_mib.is_empty());

        // A reading is worth more than a memory, and replaces it.
        sampler.record_host(HostId(3), "tsukasa.example.org", reading(1000, 850), now());
        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts[0].memory_total_mib, 16 * 1024);
        assert_eq!(hosts[0].memory_used_mib.len(), 1);
        // And the memory never overwrites the reading.
        sampler.record_known(HostId(3), "tsukasa.example.org", 4, 7549, 165);
        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts[0].memory_total_mib, 16 * 1024);
    }

    #[test]
    fn an_account_measures_each_instance_against_its_own_machine() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        let mut small = reading(1000, 900);
        small.cpu_count = 4;
        sampler.record_host(HostId(3), "tsukasa.example.org", small, t);

        // One instance of the same account on each machine, each burning
        // one core.
        for (uuid, host_id) in [(id("here"), HOST), (id("there"), HostId(3))] {
            sampler.record_instance(
                uuid,
                UserId(1),
                host_id,
                &sample(0, 2, Some(1024 * 1024)),
                2.0,
                t,
            );
            sampler.record_instance(
                uuid,
                UserId(1),
                host_id,
                &sample(30_000_000_000, 2, Some(1024 * 1024)),
                2.0,
                t + 30,
            );
        }
        let user = sampler.user_totals(UserId(1));
        // One core of eight is 12.5 percent; one core of four is 25.
        // Measuring both against one machine would report the wrong
        // figure for the instance that is not on it.
        assert_eq!(user.cpu_pct, 37.5);
        assert_eq!(user.memory_used_mib, 2048);
        assert_eq!(user.storage_used_gib, 4.0);
    }

    #[test]
    fn a_machine_that_is_no_longer_a_host_row_leaves_the_charts() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        sampler.record_host(HostId(3), "retired.example.org", reading(1000, 850), t);
        sampler.retain_hosts(&[HOST]);
        let hosts = sampler.host_series(Duration::from_secs(3600));
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_id, HOST);
    }

    #[test]
    fn a_counter_moves_through_baseline_rate_reset_and_gap() {
        let gap = FRESH_FOR + 1;
        let mut counter = CpuCounter::Unseen;
        assert_eq!(counter.advance(100, 1_000), CpuStep::Baseline);
        assert_eq!(counter.advance(30_000_000_100, 1_030), CpuStep::Rate(1e9));
        // Backwards: the domain restarted. The new value is the baseline.
        assert_eq!(counter.advance(50, 1_060), CpuStep::Reset);
        assert_eq!(counter.advance(1_000_000_050, 1_061), CpuStep::Rate(1e9));
        // Too long since the last reading: no rate is averaged over it.
        assert_eq!(
            counter.advance(9_000_000_000, 1_061 + gap),
            CpuStep::Baseline
        );
        // Two readings at one instant give no rate.
        assert_eq!(
            counter.advance(9_000_000_001, 1_061 + gap),
            CpuStep::Baseline
        );
    }

    #[test]
    fn a_reading_is_fresh_for_two_intervals() {
        let state = InstanceState::new(UserId(1), HOST, 1_000);
        assert!(state.is_fresh(1_000 + FRESH_FOR));
        assert!(!state.is_fresh(1_001 + FRESH_FOR));
    }

    #[test]
    fn a_series_holds_a_day_and_then_drops_its_oldest_point() {
        let mut series = Series::default();
        for step in 0..(CAPACITY as i64 + 10) {
            series.push(step * 30, step as f64);
        }
        assert_eq!(series.0.len(), CAPACITY);
        assert_eq!(series.0.front().unwrap().value, 10.0);
        assert_eq!(series.last(), (CAPACITY as f64) + 9.0);
    }

    #[test]
    fn a_window_returns_only_the_points_inside_it() {
        let mut series = Series::default();
        for step in 0..10 {
            series.push(1_000 + step * 30, step as f64);
        }
        // The last 100 seconds of a series that spans 270.
        let points = series.window(Duration::from_secs(100), 1_270);
        assert_eq!(points.len(), 4);
        assert_eq!(points[0].at, 1_180);
    }

    #[test]
    fn an_instance_that_is_no_longer_read_leaves_the_account_total() {
        // A stopped VM, or a VM on a runner that does not answer, sends no
        // reading. Its last rate and memory must not stay in the total
        // (SPEC 17.7).
        let sampler = sampler();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), now());
        let t = now();
        let old = t - 4 * INTERVAL.as_secs() as i64;
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(0, 2, Some(512 * 1024)),
            2.0,
            old,
        );
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(30_000_000_000, 2, Some(512 * 1024)),
            2.0,
            old + 30,
        );
        // The last reading is 3 intervals old.
        let stale = old + 30;
        assert!(t - stale > FRESH_FOR);

        let totals = sampler.user_totals(UserId(1));
        assert_eq!(totals.cpu_pct, 0.0);
        assert_eq!(totals.memory_used_mib, 0);
        // The disk is still there.
        assert_eq!(totals.storage_used_gib, 2.0);

        // The same instance counts again once it is read.
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(60_000_000_000, 2, Some(512 * 1024)),
            2.0,
            t,
        );
        assert_eq!(sampler.user_totals(UserId(1)).memory_used_mib, 512);
    }

    #[test]
    fn a_counter_reset_clears_the_old_rate() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        sampler.record_instance(id("a"), UserId(1), HOST, &sample(0, 2, None), 0.0, t - 60);
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(30_000_000_000, 2, None),
            0.0,
            t - 30,
        );
        assert!(sampler.user_totals(UserId(1)).cpu_pct > 0.0);

        // The domain restarted: the counter is lower than before.
        sampler.record_instance(id("a"), UserId(1), HOST, &sample(1_000, 2, None), 0.0, t);
        assert_eq!(sampler.user_totals(UserId(1)).cpu_pct, 0.0);
    }

    #[test]
    fn a_delta_is_not_averaged_over_a_long_gap() {
        let sampler = sampler();
        let t = now();
        sampler.record_host(HOST, HOST_NAME, reading(1000, 850), t);
        let gap = 10 * INTERVAL.as_secs() as i64;
        sampler.record_instance(id("a"), UserId(1), HOST, &sample(0, 1, None), 0.0, t - gap);
        sampler.record_instance(
            id("a"),
            UserId(1),
            HOST,
            &sample(60_000_000_000, 1, None),
            0.0,
            t,
        );

        let metrics = sampler.instance_series(id("a"), Duration::from_secs(3600));
        assert!(metrics.cpu_pct.is_empty(), "no rate over a long gap");
        assert_eq!(sampler.user_totals(UserId(1)).cpu_pct, 0.0);
    }
}
