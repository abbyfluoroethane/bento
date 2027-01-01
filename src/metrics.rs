//! A day of processor and memory readings for each machine and VM, in memory,
//! for the dashboard's charts.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;

use crate::fleet::POLL;
use crate::node::{HostUsage, VmUsage};
use crate::types::{HostId, UserId, Vm, VmId, lock_unpoison};

const KEEP: usize = 24 * 60 * 60 / POLL.as_secs() as usize;
/// A reading older than this no longer describes the present.
const FRESH: i64 = 2 * POLL.as_secs() as i64 + 5;

/// The shape the charts take: times, and a value for each.
#[derive(Debug, Default, Serialize)]
pub struct Series {
    at: Vec<i64>,
    value: Vec<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct Usage {
    pub cpu_pct: Series,
    pub memory_used_mib: Series,
    pub storage_used_gib: f64,
}

#[derive(Default)]
struct Track {
    points: VecDeque<Point>,
    /// The processor counter at the last reading: time, busy, total.
    counter: Option<(i64, u128, u128)>,
    storage_used_gib: f64,
}

struct Point {
    at: i64,
    /// `None` on the first reading, which has nothing to compare with.
    cpu_pct: Option<f64>,
    memory_used_mib: f64,
}

impl Track {
    /// `busy` and `total` are counters. The share of `total` that was busy
    /// since the last reading is the processor use.
    fn record(&mut self, at: i64, busy: u128, total: u128, memory_used_mib: f64, storage: f64) {
        let previous = self.counter.replace((at, busy, total));
        let cpu_pct = previous.and_then(|(then, was_busy, was_total)| {
            let (busy, total) = (busy.checked_sub(was_busy)?, total.checked_sub(was_total)?);
            (at - then <= FRESH && total > 0)
                .then(|| (busy as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
        });
        if self.points.len() == KEEP {
            self.points.pop_front();
        }
        self.points.push_back(Point { at, cpu_pct, memory_used_mib });
        self.storage_used_gib = storage;
    }

    fn window(&self, now: i64, window: Duration) -> Usage {
        let since = now - window.as_secs() as i64;
        let mut usage = Usage { storage_used_gib: self.storage_used_gib, ..Usage::default() };
        for point in self.points.iter().filter(|point| point.at >= since) {
            if let Some(cpu) = point.cpu_pct {
                usage.cpu_pct.at.push(point.at);
                usage.cpu_pct.value.push(cpu);
            }
            usage.memory_used_mib.at.push(point.at);
            usage.memory_used_mib.value.push(point.memory_used_mib);
        }
        usage
    }

    fn latest(&self, now: i64) -> Option<&Point> {
        self.points.back().filter(|point| now - point.at <= FRESH)
    }
}

#[derive(Default)]
struct Tracks {
    hosts: HashMap<HostId, Track>,
    vms: HashMap<VmId, Track>,
}

#[derive(Default)]
pub struct Metrics {
    tracks: Mutex<Tracks>,
    generation: AtomicU64,
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

impl Metrics {
    /// Moves after the readings changed.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn record(&self, host: HostId, usage: &HostUsage, vms: &[VmUsage]) {
        let at = now();
        let mut tracks = lock_unpoison(&self.tracks);
        let total = u128::from(usage.cpu_total);
        let busy = total.saturating_sub(u128::from(usage.cpu_idle));
        let track = tracks.hosts.entry(host).or_default();
        track.record(at, busy, total, usage.memory_used_mib, usage.storage_used_gib);
        for vm in vms.iter().filter(|vm| vm.running) {
            // All its processors for the whole time, in nanoseconds.
            let total = u128::from(at.unsigned_abs()) * u128::from(vm.vcpus.max(1)) * 1_000_000_000;
            let track = tracks.vms.entry(vm.id).or_default();
            track.record(at, u128::from(vm.cpu_ns), total, vm.memory_used_mib, vm.storage_used_gib);
        }
        drop(tracks);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn forget(&self, vm: VmId) {
        lock_unpoison(&self.tracks).vms.remove(&vm);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn host(&self, id: HostId, window: Duration) -> Usage {
        lock_unpoison(&self.tracks)
            .hosts
            .get(&id)
            .map(|track| track.window(now(), window))
            .unwrap_or_default()
    }

    pub fn vm(&self, id: VmId, window: Duration) -> Usage {
        lock_unpoison(&self.tracks)
            .vms
            .get(&id)
            .map(|track| track.window(now(), window))
            .unwrap_or_default()
    }

    /// What a user's VMs use now: percent of their machines' processors, MiB
    /// of memory, GiB of storage.
    pub fn user(&self, user: UserId, vms: &[Vm], cores: impl Fn(HostId) -> u64) -> (f64, u64, f64) {
        let (now, tracks) = (now(), lock_unpoison(&self.tracks));
        let mut sum = (0.0, 0.0, 0.0);
        for vm in vms.iter().filter(|vm| vm.owner_id == user) {
            let Some(track) = tracks.vms.get(&vm.uuid) else { continue };
            sum.2 += track.storage_used_gib;
            if let Some(point) = track.latest(now) {
                let share = f64::from(vm.vcpu) / cores(vm.host_id).max(1) as f64;
                sum.0 += point.cpu_pct.unwrap_or(0.0) * share;
                sum.1 += point.memory_used_mib;
            }
        }
        (sum.0.min(100.0), sum.1 as u64, sum.2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_use_is_the_busy_share_between_two_readings() {
        let mut track = Track::default();
        track.record(1000, 50, 100, 1.0, 0.0);
        track.record(1030, 80, 200, 2.0, 0.0);
        let usage = track.window(1030, Duration::from_secs(60));
        assert_eq!(usage.cpu_pct.value, [30.0]);
        assert_eq!(usage.memory_used_mib.value, [1.0, 2.0]);
    }

    #[test]
    fn a_reset_counter_or_a_long_gap_is_not_a_rate() {
        let mut track = Track::default();
        track.record(1000, 50, 100, 1.0, 0.0);
        track.record(1030, 10, 200, 1.0, 0.0); // The VM restarted.
        track.record(2000, 20, 300, 1.0, 0.0); // The machine was away.
        assert!(track.window(2000, Duration::from_secs(3600)).cpu_pct.value.is_empty());
    }

    #[test]
    fn many_vcpus_do_not_overflow_total_time() {
        let mut track = Track::default();
        let vcpus = 32_u128;
        let t1 = 1_800_000_000_i64;
        let t2 = t1 + 30;
        let total1 = u128::from(t1.unsigned_abs()) * vcpus * 1_000_000_000;
        let total2 = u128::from(t2.unsigned_abs()) * vcpus * 1_000_000_000;
        track.record(t1, 0, total1, 512.0, 1.0);
        // Half of 32 vCPUs busy for 30s = 480s = 50%.
        track.record(t2, 480 * 1_000_000_000, total2, 512.0, 1.0);
        let usage = track.window(t2, Duration::from_secs(60));
        assert_eq!(usage.cpu_pct.value, [50.0]);
    }
}
