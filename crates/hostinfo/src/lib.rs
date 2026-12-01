//! What the host has: identity, processor time, memory, and filesystem space.
//! Used for the capacity ceiling (SPEC 8.1), the metrics sampler (SPEC 17.7),
//! and `bento-monitor`. Parsers take text so tests can supply any host; only
//! the `read_*` functions and [`disk_usage`] touch the real one.

use std::ffi::CString;
use std::io;
use std::path::Path;

/// Where systemd writes the machine ID; it survives a rename and a new lease.
const MACHINE_ID_FILE: &str = "/etc/machine-id";

/// The D-Bus copy, for a host whose `/etc` copy is absent or empty.
const DBUS_MACHINE_ID_FILE: &str = "/var/lib/dbus/machine-id";

/// The durable identity of this machine: 32 lowercase hexadecimal digits. The
/// `hosts` row is keyed on it (SPEC 16.1).
///
/// `BENTO_MACHINE_ID_FILE` names a file to read instead. Only the end-to-end
/// suite sets it, so two `bentod` processes on one host can be two machines.
pub fn read_machine_id() -> io::Result<String> {
    if let Some(path) = std::env::var_os("BENTO_MACHINE_ID_FILE") {
        let text = std::fs::read_to_string(&path)?;
        return parse_machine_id(&text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no machine ID in {}", Path::new(&path).display()),
            )
        });
    }
    for path in [MACHINE_ID_FILE, DBUS_MACHINE_ID_FILE] {
        // Only a missing file falls through; other errors reach the operator.
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(id) = parse_machine_id(&text) {
            return Ok(id);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no machine ID in {MACHINE_ID_FILE} or {DBUS_MACHINE_ID_FILE}"),
    ))
}

/// The machine ID in the text of a machine-id file. An empty file or
/// `uninitialized` is not an identity: a row must not be keyed on a value
/// every machine shares.
pub fn parse_machine_id(text: &str) -> Option<String> {
    let id = text.trim();
    let shaped = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    (shaped && id.chars().all(|c| !c.is_ascii_uppercase())).then(|| id.to_owned())
}

/// The kernel hostname: a label, never an identity (see [`read_machine_id`]).
pub fn read_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|text| text.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

/// The kernel boot ID. A new value means the machine restarted and lost its
/// kernel network state (SPEC 9.8).
pub fn read_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// One reading of the aggregate processor counters of `/proc/stat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub total: u64,
    pub idle: u64,
}

/// Reads the `cpu` line, the one that sums every core.
pub fn parse_cpu(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|field| field.parse().ok())
        .collect();
    if fields.len() < 5 {
        return None;
    }
    // Idle and iowait (fields 4 and 5) both count as idle.
    Some(CpuTimes {
        total: fields.iter().sum(),
        idle: fields[3] + fields[4],
    })
}

/// The busy share between two readings, from 0.0 to 1.0. `None` when no time
/// has passed or a counter went backwards (after a suspend).
pub fn busy_fraction(before: CpuTimes, after: CpuTimes) -> Option<f64> {
    let total = after.total.checked_sub(before.total)?;
    let idle = after.idle.checked_sub(before.idle)?;
    if total == 0 {
        return None;
    }
    Some((total.saturating_sub(idle) as f64 / total as f64).clamp(0.0, 1.0))
}

/// Reads `/proc/stat` from the host.
pub fn read_cpu() -> io::Result<Option<CpuTimes>> {
    Ok(parse_cpu(&std::fs::read_to_string("/proc/stat")?))
}

/// Logical processors, the number provisioned vCPUs are shown against
/// (SPEC 8.1). Zero when the platform does not say.
pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(0, |count| count.get())
}

/// Memory and swap, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    /// `MemAvailable`: what a new workload can take, unlike `MemFree`.
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

impl Memory {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    pub fn swap_used(&self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }
}

/// Reads the four `/proc/meminfo` lines that matter. A line the host does
/// not print stays zero.
pub fn parse_meminfo(meminfo: &str) -> Memory {
    let mut memory = Memory::default();
    for line in meminfo.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kib) = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let bytes = kib.saturating_mul(1024);
        match key {
            "MemTotal" => memory.total = bytes,
            "MemAvailable" => memory.available = bytes,
            "SwapTotal" => memory.swap_total = bytes,
            "SwapFree" => memory.swap_free = bytes,
            _ => {}
        }
    }
    memory
}

/// Reads `/proc/meminfo` from the host.
pub fn read_memory() -> io::Result<Memory> {
    Ok(parse_meminfo(&std::fs::read_to_string("/proc/meminfo")?))
}

/// Free space on one filesystem, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Disk {
    pub total: u64,
    pub available: u64,
}

impl Disk {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
}

/// Reads the filesystem that holds `path`. Available is the unprivileged
/// count; reserved space is no room for an overlay.
pub fn disk_usage(path: &Path) -> io::Result<Disk> {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::other("path contains a NUL byte"))?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // Safety: `statvfs` writes into the struct above and reads a
    // NUL-terminated path that outlives the call.
    let code = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if code != 0 {
        return Err(io::Error::last_os_error());
    }
    let block = stats.f_frsize as u64;
    Ok(Disk {
        total: block.saturating_mul(stats.f_blocks as u64),
        available: block.saturating_mul(stats.f_bavail as u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 50 0 25 400 25 0 0 0 0 0\nintr 1\n";

    #[test]
    fn a_machine_id_is_thirty_two_lowercase_hexadecimal_digits() {
        let id = "ebb80f403ef641deaa486417f2b6992a";
        assert_eq!(parse_machine_id(id).as_deref(), Some(id));
        // systemd writes the value with a trailing newline.
        assert_eq!(parse_machine_id(&format!("{id}\n")).as_deref(), Some(id));
    }

    #[test]
    fn a_host_without_an_identity_yet_reports_none() {
        for text in ["", "\n", "uninitialized\n"] {
            assert_eq!(parse_machine_id(text), None, "{text:?}");
        }
        // Too short, too long, not hexadecimal, and not lowercase.
        for text in [
            "ebb80f403ef641deaa486417f2b6992",
            "ebb80f403ef641deaa486417f2b6992ab",
            "ebb80f403ef641deaa486417f2b6992g",
            "EBB80F403EF641DEAA486417F2B6992A",
        ] {
            assert_eq!(parse_machine_id(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_aggregate_processor_line_counts_iowait_as_idle() {
        let times = parse_cpu(STAT).expect("cpu line");
        assert_eq!(times.total, 1000);
        assert_eq!(times.idle, 850);
    }

    #[test]
    fn the_busy_share_comes_from_the_difference_of_two_readings() {
        let before = CpuTimes {
            total: 1000,
            idle: 850,
        };
        let after = CpuTimes {
            total: 2000,
            idle: 1600,
        };
        assert_eq!(busy_fraction(before, after), Some(0.25));
        // Two identical readings measure nothing, rather than 0 percent.
        assert_eq!(busy_fraction(after, after), None);
        // Counters that went backwards (after a suspend) are refused.
        assert_eq!(busy_fraction(after, before), None);
    }

    #[test]
    fn meminfo_reads_in_bytes() {
        let memory = parse_meminfo(
            "MemTotal:       16384 kB\nMemFree:  1024 kB\nMemAvailable:    8192 kB\nSwapTotal: 2048 kB\nSwapFree: 1024 kB\n",
        );
        assert_eq!(memory.total, 16_384 * 1024);
        assert_eq!(memory.available, 8192 * 1024);
        assert_eq!(memory.used(), 8192 * 1024);
        assert_eq!(memory.swap_used(), 1024 * 1024);
    }

    #[test]
    fn a_host_without_swap_reports_none_used() {
        let memory = parse_meminfo("MemTotal: 100 kB\nMemAvailable: 50 kB\n");
        assert_eq!(memory.swap_total, 0);
        assert_eq!(memory.swap_used(), 0);
    }

    #[test]
    fn a_line_without_a_number_is_skipped() {
        let memory = parse_meminfo("MemTotal: nonsense\nMemAvailable: 50 kB\nbroken line\n");
        assert_eq!(memory.total, 0);
        assert_eq!(memory.available, 50 * 1024);
    }

    #[test]
    fn the_root_filesystem_answers_statvfs() {
        let disk = disk_usage(Path::new("/")).expect("statvfs of /");
        assert!(disk.total > 0);
        assert!(disk.available <= disk.total);
        assert!(disk_usage(Path::new("/no/such/place")).is_err());
    }
}
