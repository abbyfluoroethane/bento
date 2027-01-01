//! Machines, slots, and the image versions each machine holds.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::{Store, all, first, one};
use crate::config::Config;
use crate::error::{Result, bail};
use crate::net::{self, MachineNetwork};
use crate::types::{Arch, Checksum, Host, HostId, ImageSource, Prefix, Time, Visibility};

macro_rules! select_host {
    ($rest:literal) => {
        concat!(
            "SELECT h.*, o.* FROM hosts h LEFT JOIN host_observations o ON o.host_id = h.id ",
            $rest
        )
    };
}

pub(super) const HOSTS: &str = select_host!("ORDER BY h.id");
pub(super) const HOST_BY_ID: &str = select_host!("WHERE h.id = ?");

pub(super) fn prefix_of(conn: &Connection) -> Result<u8> {
    Ok(conn.prepare_cached("SELECT runner_prefix FROM deployment")?.query_row([], first)?)
}

pub(super) fn address(row: &Row<'_>, column: &str) -> rusqlite::Result<Ipv4Addr> {
    let text: String = row.get(column)?;
    text.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(super) fn read_host(row: &Row<'_>) -> rusqlite::Result<Host> {
    let number = |column| row.get::<_, Option<u64>>(column).map(Option::unwrap_or_default);
    let network_error: Option<String> = row.get("network_error")?;
    let healthy = row.get::<_, Option<String>>("health")?.as_deref() == Some("ok");
    Ok(from_row!(row => Host {
        id, name, machine_id, endpoint, arch;
        underlay: row.get::<_, Option<String>>("underlay")?.and_then(|text| text.parse().ok()),
        active: row.get("enabled")? && row.get::<_, String>("placement")? == "active",
        healthy: healthy && network_error.is_none(),
        cpu_count: number("cpu_count")?,
        memory_mib: number("memory_total_mib")?,
        storage_gib: number("storage_total_gib")?,
        storage_free_gib: number("storage_available_gib")?,
        error: row.get::<_, Option<String>>("last_error")?.or(network_error)
    }))
}

/// What a machine says about itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostReport {
    pub machine_id: String,
    pub arch: Arch,
    pub cpu_count: u64,
    pub memory_mib: u64,
    pub storage_gib: u64,
    pub storage_free_gib: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageStatus {
    pub name: String,
    pub retired: bool,
    pub arches: Vec<ArchStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ArchStatus {
    #[serde(flatten)]
    pub source: ImageSource,
    /// The machines that hold it, with the version new VMs there use.
    pub holders: Vec<Holder>,
    /// VMs whose base is an older version.
    pub older_instances: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Holder {
    pub host: String,
    pub checksum: Checksum,
}

impl Store {
    pub fn hosts(&self) -> Result<Vec<Host>> {
        self.all(HOSTS, [], read_host)
    }

    pub fn host(&self, id: HostId) -> Result<Host> {
        self.read(|conn| Ok(conn.prepare_cached(HOST_BY_ID)?.query_row([id], read_host)?))
    }

    /// The row of the controller's own machine. The first machine of a
    /// deployment owns slot 0.
    pub fn ensure_local_host(
        &self,
        machine_id: &str,
        name: &str,
        libvirt_uri: &str,
    ) -> Result<HostId> {
        self.tx(|tx| {
            let known = "SELECT id FROM hosts WHERE machine_id = ?";
            if one(tx, known, [machine_id], first::<HostId>)?.is_none() {
                tx.execute(
                    "INSERT INTO hosts (machine_id, name, libvirt_uri, created_at) VALUES (?, ?, ?, ?)",
                    params![machine_id, name, libvirt_uri, Time::now()],
                )?;
            }
            let id: HostId = tx.query_row(known, [machine_id], first)?;
            tx.execute("UPDATE hosts SET name = ? WHERE id = ?", params![name, id])?;
            tx.execute(
                "INSERT INTO runner_slots (slot, owner_host_id) \
                 SELECT 0, ? WHERE NOT EXISTS (SELECT 1 FROM runner_slots)",
                [id],
            )?;
            Ok(id)
        })
    }

    /// Makes the runners in the configuration the only ones with an endpoint.
    /// Each entry is `(name, endpoint, underlay)`; `local` is the entry of
    /// the controller's own machine, which needs an underlay address but no
    /// calls.
    pub fn sync_runners(
        &self,
        local: HostId,
        local_underlay: Option<Ipv4Addr>,
        runners: &[(String, String, Ipv4Addr)],
    ) -> Result<()> {
        self.tx(|tx| {
            let text = |address: Ipv4Addr| address.to_string();
            tx.execute(
                "UPDATE hosts SET endpoint = NULL, underlay = ? WHERE id = ?",
                params![local_underlay.map(text), local],
            )?;
            let keep: Vec<&str> = runners.iter().map(|(_, endpoint, _)| &**endpoint).collect();
            for (id, endpoint) in
                all(tx, "SELECT id, endpoint FROM hosts WHERE endpoint IS NOT NULL", [], |row| {
                    Ok((row.get::<_, HostId>(0)?, row.get::<_, String>(1)?))
                })?
            {
                if !keep.contains(&&*endpoint) {
                    tx.execute("UPDATE hosts SET endpoint = NULL WHERE id = ?", [id])?;
                }
            }
            for (name, endpoint, underlay) in runners {
                let updated = tx.execute(
                    "UPDATE hosts SET underlay = ? WHERE endpoint = ?",
                    params![text(*underlay), endpoint],
                )?;
                if updated == 0 {
                    tx.execute(
                        "INSERT INTO hosts (name, libvirt_uri, endpoint, underlay, created_at) \
                         VALUES (?, '', ?, ?, ?) ON CONFLICT(name) DO UPDATE \
                         SET endpoint = excluded.endpoint, underlay = excluded.underlay",
                        params![name, endpoint, text(*underlay), Time::now()],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Records a report. A machine that another row already describes keeps
    /// that row, and takes over the endpoint.
    pub fn record_report(&self, host: HostId, report: &HostReport) -> Result<HostId> {
        self.tx(|tx| {
            let known: Option<HostId> =
                one(tx, "SELECT id FROM hosts WHERE machine_id = ?", [&report.machine_id], first)?;
            let id = known.unwrap_or(host);
            if id != host {
                let moved = "UPDATE hosts SET (endpoint, underlay) = \
                             (SELECT endpoint, underlay FROM hosts WHERE id = ?) WHERE id = ?";
                tx.execute(moved, params![host, id])?;
                tx.execute("DELETE FROM hosts WHERE id = ?", [host])?;
            }
            tx.execute(
                "UPDATE hosts SET machine_id = ? WHERE id = ? AND machine_id IS NULL",
                params![report.machine_id, id],
            )?;
            tx.execute(
                "INSERT INTO host_observations (host_id, health, last_contact_at, arch, cpu_count, \
                 memory_total_mib, storage_total_gib, storage_available_gib) \
                 VALUES (?, 'ok', ?, ?, ?, ?, ?, ?) ON CONFLICT DO UPDATE SET health = 'ok', \
                 last_error = NULL, last_contact_at = excluded.last_contact_at, arch = excluded.arch, \
                 cpu_count = excluded.cpu_count, memory_total_mib = excluded.memory_total_mib, \
                 storage_total_gib = excluded.storage_total_gib, \
                 storage_available_gib = excluded.storage_available_gib",
                params![
                    id,
                    Time::now(),
                    report.arch,
                    report.cpu_count,
                    report.memory_mib,
                    report.storage_gib,
                    report.storage_free_gib
                ],
            )?;
            Ok(id)
        })
    }

    pub fn record_unreachable(&self, host: HostId, error: &str) -> Result<()> {
        let sql = "INSERT INTO host_observations (host_id, health, last_error) VALUES (?, 'unreachable', ?) \
                   ON CONFLICT DO UPDATE SET health = 'unreachable', last_error = excluded.last_error";
        self.exec(sql, params![host, error])
    }

    pub fn record_network(&self, host: HostId, error: Option<&str>) -> Result<()> {
        let sql = "UPDATE host_observations SET network_error = ?, network_checked_at = ? WHERE host_id = ?";
        self.exec(sql, params![error, Time::now(), host])
    }

    /// Stops or resumes placing new VMs on a machine.
    pub fn set_active(&self, name: &str, active: bool) -> Result<()> {
        let placement = if active { "active" } else { "draining" };
        match self.run("UPDATE hosts SET placement = ? WHERE name = ?", [placement, name])? {
            0 => bail!("no machine named {name:?}"),
            _ => Ok(()),
        }
    }

    // ------------------------------------------------------------ slots

    pub fn runner_prefix(&self) -> Result<u8> {
        self.read(prefix_of)
    }

    /// `(slot, owner, VMs in it)`.
    pub fn slots(&self) -> Result<Vec<(u32, HostId, u64)>> {
        self.all(
            "SELECT s.slot, s.owner_host_id, COUNT(i.uuid) FROM runner_slots s \
             LEFT JOIN instances i ON i.slot = s.slot GROUP BY s.slot ORDER BY s.slot",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    }

    /// Divides every slot. Each part keeps its owner, so no VM moves and no
    /// address changes.
    pub fn split_slots(&self, prefix: u8) -> Result<()> {
        self.tx(|tx| {
            let old = prefix_of(tx)?;
            if prefix < old || prefix > 27 {
                bail!("the prefix is /{old}; it can grow up to /27 and never shrink");
            }
            let parts = 1_u32 << (prefix - old);
            let owners: Vec<(u32, HostId)> =
                all(tx, "SELECT slot, owner_host_id FROM runner_slots", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            tx.execute("UPDATE instances SET slot = NULL", [])?;
            tx.execute("DELETE FROM runner_slots", [])?;
            for (slot, owner) in owners {
                for part in slot * parts..(slot + 1) * parts {
                    tx.execute(
                        "INSERT INTO runner_slots (slot, owner_host_id) VALUES (?, ?)",
                        params![part, owner],
                    )?;
                }
            }
            tx.execute("UPDATE deployment SET runner_prefix = ?", [prefix])?;
            let vms: Vec<(String, String)> =
                all(tx, "SELECT uuid, address FROM instances", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            for (uuid, address) in vms {
                let host = u32::from(address.parse::<Ipv4Addr>()?) & 0xff;
                let slot = host >> (32 - prefix);
                tx.execute("UPDATE instances SET slot = ? WHERE uuid = ?", params![slot, uuid])?;
            }
            Ok(())
        })
    }

    pub fn give_slot(&self, slot: u32, machine: &str) -> Result<()> {
        self.tx(|tx| {
            let host = tx
                .query_row(select_host!("WHERE h.name = ?"), [machine], read_host)
                .optional()?;
            let Some(host) = host else { bail!("no machine named {machine:?}") };
            if host.underlay.is_none() {
                bail!("{machine} has no underlay address: add a [[runners]] entry for it and restart serve");
            }
            let prefix = prefix_of(tx)?;
            if slot >= net::slot_count(prefix) {
                bail!("slot {slot} does not exist: a /{prefix} prefix makes {}", net::slot_count(prefix));
            }
            let held: u64 = tx.query_row(
                "SELECT COUNT(*) FROM instances WHERE slot = ? AND host_id <> ?",
                params![slot, host.id],
                first,
            )?;
            if held > 0 {
                bail!("slot {slot} still holds {held} VM(s) of its current machine");
            }
            tx.execute(
                "INSERT INTO runner_slots (slot, owner_host_id) VALUES (?, ?) ON CONFLICT DO UPDATE \
                 SET owner_host_id = excluded.owner_host_id, ownership_epoch = ownership_epoch + 1",
                params![slot, host.id],
            )?;
            Ok(())
        })
    }

    /// The network a machine must have now.
    pub fn machine_network(
        &self,
        host: HostId,
        controller: HostId,
        config: &Config,
    ) -> Result<MachineNetwork> {
        let private_range = config.private_range;
        let hosts = self.hosts()?;
        let underlay =
            |id: HostId| hosts.iter().find(|host| host.id == id).and_then(|h| h.underlay);
        let slots = self.slots()?.into_iter().filter(|(_, owner, _)| *owner != host);
        let mut subnets: Vec<Prefix> = self.users()?.iter().map(|user| user.subnet).collect();
        subnets.retain(|subnet| private_range.contains(subnet.addr));
        subnets.sort_by_key(|subnet| subnet.addr);
        let published =
            self.vms_on(host)?.into_iter().filter(|vm| vm.visibility != Visibility::Off);
        let mut management: Vec<Ipv4Addr> = hosts.iter().filter_map(|host| host.underlay).collect();
        // A runner can listen on another address than the one for its VMs.
        management.extend(
            config.runners.iter().filter_map(|runner| runner.host().parse::<Ipv4Addr>().ok()),
        );
        management.sort();
        management.dedup();
        Ok(MachineNetwork {
            private_range,
            runner_prefix: self.runner_prefix()?,
            subnets,
            published: published.map(|vm| (vm.address, vm.http_port)).collect(),
            high_ports: (config.listen.proxy_port_min, config.listen.proxy_port_max),
            remote_slots: slots
                .filter_map(|(slot, owner, _)| Some((slot, underlay(owner)?)))
                .collect(),
            frontends: underlay(controller).filter(|_| host != controller).into_iter().collect(),
            management,
            vm_private_access: config.vm_private_access.clone(),
            resolvers: config
                .dns
                .iter()
                .filter_map(|address| match address {
                    IpAddr::V4(address) => Some(*address),
                    IpAddr::V6(_) => None,
                })
                .collect(),
        })
    }

    // ----------------------------------------------------------- images

    /// Makes the configured images the ones on offer. An image that left the
    /// configuration keeps its row and loses its sources.
    pub fn sync_images<'a>(
        &self,
        images: impl Iterator<Item = (&'a str, Vec<ImageSource>)>,
    ) -> Result<()> {
        self.tx(|tx| {
            tx.execute("DELETE FROM image_sources", [])?;
            for (name, sources) in images {
                tx.execute("INSERT OR IGNORE INTO images (name) VALUES (?)", [name])?;
                for source in sources {
                    tx.execute(
                        "INSERT INTO image_sources (image_name, arch, url, pinned_checksum) \
                         VALUES (?, ?, ?, ?)",
                        params![
                            name,
                            source.arch,
                            source.url,
                            source.pinned.as_ref().map(Checksum::hex)
                        ],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn image_status(&self) -> Result<Vec<ImageStatus>> {
        self.read(|conn| {
            // One snapshot for the three queries.
            let tx = conn.unchecked_transaction()?;
            let mut holders: HashMap<(String, Arch), Vec<Holder>> = HashMap::new();
            for (image, holder) in all(
                &tx,
                "SELECT c.image_name, v.arch, h.name, c.checksum FROM host_images c \
                 JOIN hosts h ON h.id = c.host_id \
                 JOIN image_versions v ON v.checksum = c.checksum \
                 WHERE c.current = 1 ORDER BY h.name",
                [],
                |row| {
                    let holder = Holder { host: row.get(2)?, checksum: row.get(3)? };
                    Ok(((row.get(0)?, row.get(1)?), holder))
                },
            )? {
                holders.entry(image).or_default().push(holder);
            }
            let older: HashMap<(String, Arch), u64> = all(
                &tx,
                "SELECT i.image_name, i.arch, COUNT(*) FROM instances i WHERE NOT EXISTS \
                 (SELECT 1 FROM host_images c WHERE c.host_id = i.host_id \
                 AND c.checksum = i.base_checksum AND c.current = 1) \
                 GROUP BY i.image_name, i.arch",
                [],
                |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)),
            )?
            .into_iter()
            .collect();
            // A retired image has one row, with no source.
            let sources = all(
                &tx,
                "SELECT i.name, s.arch, s.url, s.pinned_checksum FROM images i \
                 LEFT JOIN image_sources s ON s.image_name = i.name ORDER BY i.name, s.arch",
                [],
                |row| {
                    let source = match row.get(1)? {
                        Some(arch) => {
                            Some(ImageSource { arch, url: row.get(2)?, pinned: row.get(3)? })
                        }
                        None => None,
                    };
                    Ok((row.get::<_, String>(0)?, source))
                },
            )?;
            let mut status: Vec<ImageStatus> = Vec::new();
            for (name, source) in sources {
                if status.last().is_none_or(|image| image.name != name) {
                    let image = ImageStatus { name: name.clone(), retired: true, arches: vec![] };
                    status.push(image);
                }
                let (Some(source), Some(image)) = (source, status.last_mut()) else { continue };
                let key = (name, source.arch);
                image.retired = false;
                image.arches.push(ArchStatus {
                    holders: holders.remove(&key).unwrap_or_default(),
                    older_instances: older.get(&key).copied().unwrap_or_default(),
                    source,
                });
            }
            Ok(status)
        })
    }

    /// The images a machine should hold: name, source, and the version it
    /// holds now.
    pub fn wanted_images(
        &self,
        host: HostId,
        arch: Arch,
    ) -> Result<Vec<(String, ImageSource, Option<Checksum>)>> {
        let sql = "SELECT s.image_name, s.url, s.pinned_checksum, h.checksum FROM image_sources s \
                   LEFT JOIN host_images h ON h.host_id = ? AND h.image_name = s.image_name \
                   AND h.current = 1 WHERE s.arch = ?";
        self.all(sql, params![host, arch], |row| {
            let source = ImageSource { arch, url: row.get(1)?, pinned: row.get(2)? };
            Ok((row.get(0)?, source, row.get(3)?))
        })
    }

    /// The versions a machine must not delete: the base of each of its VMs.
    pub fn image_bases(&self, host: HostId) -> Result<Vec<Checksum>> {
        self.all("SELECT DISTINCT base_checksum FROM instances WHERE host_id = ?", [host], first)
    }

    /// Records that a machine holds a version, as the one new VMs use.
    pub fn record_image(
        &self,
        host: HostId,
        name: &str,
        arch: Arch,
        checksum: &Checksum,
        size: u64,
        virtual_size: u64,
    ) -> Result<()> {
        // Machines report what they hold again and again. When it is current
        // already, only `verified_at` would change, which nothing reads.
        let current = "SELECT 1 FROM host_images \
                       WHERE host_id = ? AND image_name = ? AND checksum = ? AND current = 1";
        if self.one(current, params![host, name, checksum.hex()], first::<i64>)?.is_some() {
            return Ok(());
        }
        self.tx(|tx| {
            let now = Time::now();
            tx.execute(
                "INSERT INTO image_versions (checksum, image_name, arch, size, virtual_size, fetched_at) \
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
                params![checksum.hex(), name, arch, size, virtual_size, now],
            )?;
            tx.execute(
                "UPDATE host_images SET current = 0 WHERE host_id = ? AND image_name = ? AND checksum <> ?",
                params![host, name, checksum.hex()],
            )?;
            tx.execute(
                "INSERT INTO host_images (host_id, image_name, checksum, verified_at, current) \
                 VALUES (?, ?, ?, ?, 1) \
                 ON CONFLICT DO UPDATE SET current = 1, verified_at = excluded.verified_at",
                params![host, name, checksum.hex(), now],
            )?;
            Ok(())
        })
    }

    /// Forgets versions that a machine no longer needs, after it deleted them.
    pub fn forget_images(&self, host: HostId) -> Result<()> {
        self.tx(|tx| {
            tx.execute(
                "DELETE FROM host_images WHERE host_id = ?1 AND current = 0 AND checksum NOT IN \
                 (SELECT base_checksum FROM instances WHERE host_id = ?1)",
                [host],
            )?;
            tx.execute(
                "DELETE FROM image_versions WHERE checksum NOT IN (SELECT checksum FROM host_images) \
                 AND checksum NOT IN (SELECT base_checksum FROM instances)",
                [],
            )?;
            Ok(())
        })
    }
}
