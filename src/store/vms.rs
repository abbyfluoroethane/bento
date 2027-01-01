//! VMs: placement, names, sizes, states, and shares.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use super::fleet::{HOST_BY_ID, HOSTS};
use super::{Store, all, first, fleet, one};
use crate::error::{Refusal, Result, not_found, refuse};
use crate::net;
use crate::types::{
    Access, Arch, Checksum, Desired, Hardware, Host, HostId, State, Time, User, UserId, Visibility,
    Vm, VmId,
};

/// A VM with the names of its owner and machine: more columns, then the rest
/// of the query.
macro_rules! select_vm {
    ($columns:literal, $rest:literal) => {
        concat!(
            "SELECT i.*, u.name AS owner, h.name AS node",
            $columns,
            " FROM instances i JOIN users u ON u.id = i.owner_id JOIN hosts h ON h.id = i.host_id ",
            $rest
        )
    };
}

/// The VMs that `?1` owns or can connect to, with what the shares grant.
macro_rules! select_visible {
    ($rest:literal) => {
        concat!(
            select_vm!(
                ", s.level AS shared, e.level AS everyone",
                "LEFT JOIN shares s ON s.instance_uuid = i.uuid AND s.user_id = ?1 \
                 LEFT JOIN everyone_shares e ON e.instance_uuid = i.uuid \
                 WHERE (i.owner_id = ?1 OR s.level IN ('connect', 'manage') \
                 OR e.level IN ('connect', 'manage')) "
            ),
            $rest
        )
    };
}

const VM_BY_ID: &str = select_vm!("", "WHERE i.uuid = ?");

/// Sets state `?1` of VM `?2`, unless `?3` is a state it no longer has.
const SET_STATE: &str = "UPDATE instances SET state = ?1, \
    hardware = CASE ?1 WHEN 'stopped' THEN 'current' ELSE hardware END \
    WHERE uuid = ?2 AND (?3 IS NULL OR state = ?3)";

fn read_vm(row: &Row<'_>) -> rusqlite::Result<Vm> {
    let port: u16 = row.get("http_port")?;
    Ok(from_row!(row => Vm {
        uuid, name, owner, node, state, desired_state, hardware, mac, arch, base_checksum, vcpu,
        nested, ksm, visibility, created_at, last_seen_at, owner_id, host_id;
        address: fleet::address(row, "address")?,
        image: row.get("image_name")?,
        memory_mib: row.get("memory")?,
        disk_gib: row.get("disk")?,
        http_port: if port == 0 { 80 } else { port }
    }))
}

/// A VM and the best level its shares grant.
fn read_shared(row: &Row<'_>) -> rusqlite::Result<(Vm, Option<Access>)> {
    let shared: Option<Access> = row.get("shared")?;
    Ok((read_vm(row)?, shared.max(row.get("everyone")?)))
}

fn access_of(user: UserId, (vm, shared): (Vm, Option<Access>)) -> Option<(Vm, Access)> {
    let access = if vm.owner_id == user { Some(Access::Owner) } else { shared };
    access.map(|access| (vm, access))
}

fn read_usage(row: &Row<'_>) -> rusqlite::Result<Usage> {
    Ok(Usage {
        instances: row.get(0)?,
        vcpu: row.get(1)?,
        memory_mib: row.get(2)?,
        disk_gib: row.get(3)?,
    })
}

/// What a user has provisioned.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub instances: u64,
    pub vcpu: u64,
    pub memory_mib: u64,
    pub disk_gib: u64,
}

impl Usage {
    pub fn of<'a>(vms: impl IntoIterator<Item = &'a Vm>) -> Self {
        vms.into_iter().fold(Self::default(), |sum, vm| Self {
            instances: sum.instances + 1,
            vcpu: sum.vcpu + u64::from(vm.vcpu),
            memory_mib: sum.memory_mib + vm.memory_mib,
            disk_gib: sum.disk_gib + vm.disk_gib,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Share {
    pub user: String,
    pub level: Access,
    pub created_at: Time,
}

/// The operator's limits.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub overcommit_ratio: f64,
    pub name_cooldown: Duration,
}

pub struct NewVm<'a> {
    pub name: &'a str,
    pub owner: &'a User,
    pub image: &'a str,
    pub arch: Option<Arch>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub ksm: bool,
    /// A copy goes on the machine that holds its source, on the same base.
    pub copy_of: Option<&'a Vm>,
}

/// Where a new VM can go, and how full that machine would be.
struct Place {
    host: HostId,
    base: Checksum,
    arch: Arch,
    slot: u32,
    address: std::net::Ipv4Addr,
    fill: (f64, f64),
}

impl Store {
    pub fn vm(&self, id: VmId) -> Result<Vm> {
        self.one(VM_BY_ID, [id], read_vm)?.ok_or_else(not_found)
    }

    pub fn vm_named(&self, name: &str) -> Result<Option<Vm>> {
        self.one(select_vm!("", "WHERE i.name = ?"), [name], read_vm)
    }

    pub fn vms(&self) -> Result<Vec<Vm>> {
        self.all(select_vm!("", "ORDER BY i.name"), [], read_vm)
    }

    pub fn vms_on(&self, host: HostId) -> Result<Vec<Vm>> {
        self.all(select_vm!("", "WHERE i.host_id = ? ORDER BY i.name"), [host], read_vm)
    }

    /// The VMs a user owns or can connect to, with what they may do.
    pub fn visible_vms(&self, user: UserId) -> Result<Vec<(Vm, Access)>> {
        let vms = self.all(select_visible!("ORDER BY i.name"), [user], read_shared)?;
        Ok(vms.into_iter().filter_map(|vm| access_of(user, vm)).collect())
    }

    /// One of [`Store::visible_vms`], by name.
    pub fn visible_vm_named(&self, user: UserId, name: &str) -> Result<Option<(Vm, Access)>> {
        let sql = select_visible!("AND i.name = ?2");
        let vm = self.one(sql, params![user, name], read_shared)?;
        Ok(vm.and_then(|vm| access_of(user, vm)))
    }

    /// The [`Usage`] of the VMs a user owns.
    pub fn owned_usage(&self, user: UserId) -> Result<Usage> {
        let sql = "SELECT COUNT(*), COALESCE(SUM(vcpu), 0), COALESCE(SUM(memory), 0), \
                   COALESCE(SUM(disk), 0) FROM instances WHERE owner_id = ?";
        Ok(self.one(sql, [user], read_usage)?.unwrap_or_default())
    }

    pub fn access(&self, user: UserId, vm: &Vm) -> Result<Option<Access>> {
        if vm.owner_id == user {
            return Ok(Some(Access::Owner));
        }
        let levels: Vec<Access> = self.all(
            "SELECT level FROM shares WHERE instance_uuid = ?1 AND user_id = ?2 \
             UNION ALL SELECT level FROM everyone_shares WHERE instance_uuid = ?1",
            params![vm.uuid, user],
            first,
        )?;
        Ok(levels.into_iter().max())
    }

    /// The one authorization check. A VM the user cannot see answers like one
    /// that does not exist.
    pub fn authorize(&self, user: UserId, id: VmId, need: Access) -> Result<(Vm, Access)> {
        let vm = self.vm(id)?;
        match self.access(user, &vm)? {
            Some(access) if access >= need => Ok((vm, access)),
            Some(access) if access >= Access::Connect => Err(refuse(
                403,
                if need == Access::Owner {
                    "only the owner may do this"
                } else {
                    "you need manage access to do this"
                },
            )),
            _ => Err(not_found()),
        }
    }

    /// Adds a VM in state `provisioning`. One transaction claims its name,
    /// chooses its machine, and allocates its address, so two creates cannot
    /// take the same room.
    pub fn place(&self, new: &NewVm<'_>, policy: Policy) -> Result<Vm> {
        self.tx(|tx| {
            claim_name(tx, new.name, new.owner.id, policy.name_cooldown)?;
            let place = choose_place(tx, new, policy.overcommit_ratio)?;
            let id = VmId::random();
            tx.execute(
                "INSERT INTO instances (uuid, name, owner_id, host_id, image_name, base_checksum, \
                 state, desired_state, address, mac, vcpu, memory, disk, nested, ksm, created_at, \
                 slot, arch) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    id,
                    new.name,
                    new.owner.id,
                    place.host,
                    new.image,
                    place.base.hex(),
                    State::Provisioning,
                    Desired::Running,
                    place.address.to_string(),
                    id.mac(),
                    new.vcpu,
                    new.memory_mib,
                    new.disk_gib,
                    new.nested,
                    new.ksm,
                    Time::now(),
                    place.slot,
                    place.arch,
                ],
            )?;
            Ok(tx.query_row(VM_BY_ID, [id], read_vm)?)
        })
    }

    pub fn delete_vm(&self, vm: &Vm) -> Result<()> {
        self.tx(|tx| {
            tx.execute("DELETE FROM instances WHERE uuid = ?", [vm.uuid])?;
            release_name(tx, &vm.name, vm.owner_id)
        })
    }

    /// Removes a VM that was never built. Its name is free at once.
    pub fn discard_vm(&self, id: VmId) -> Result<()> {
        self.exec("DELETE FROM instances WHERE uuid = ?", [id])
    }

    pub fn rename_vm(&self, vm: &Vm, name: &str, cooldown: Duration) -> Result<()> {
        if vm.name == name {
            return Ok(());
        }
        self.tx(|tx| {
            claim_name(tx, name, vm.owner_id, cooldown)?;
            tx.execute("UPDATE instances SET name = ? WHERE uuid = ?", params![name, vm.uuid])?;
            release_name(tx, &vm.name, vm.owner_id)
        })
    }

    /// Records the size in `vm`, if its machine has the room.
    pub fn resize_vm(&self, vm: &Vm, overcommit_ratio: f64) -> Result<()> {
        self.tx(|tx| {
            let host = tx.query_row(HOST_BY_ID, [vm.host_id], fleet::read_host)?;
            let used = provisioned(tx, vm.host_id, Some(vm.uuid))?;
            let old: (u64, u64) = tx.query_row(
                "SELECT memory, disk FROM instances WHERE uuid = ?",
                [vm.uuid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            // Only what grows needs room: a machine that shrank must not refuse a
            // VM that shrinks, or a resize that is taken back.
            let memory = (vm.memory_mib > old.0).then_some(vm.memory_mib);
            let disk = (vm.disk_gib > old.1).then_some(vm.disk_gib);
            if let Some(reason) = room(&host, used, memory, disk, overcommit_ratio) {
                return Err(refuse(409, format!("{} {reason}", host.name)));
            }
            tx.execute(
                "UPDATE instances SET vcpu = ?, memory = ?, disk = ?, nested = ? WHERE uuid = ?",
                params![vm.vcpu, vm.memory_mib, vm.disk_gib, vm.nested, vm.uuid],
            )?;
            Ok(())
        })
    }

    /// Records what a VM does now. A stopped VM starts with its current size.
    pub fn set_state(&self, id: VmId, state: State) -> Result<()> {
        self.exec(SET_STATE, params![state, id, None::<State>])
    }

    /// Records an observation, unless an action changed the VM since `before`
    /// was read.
    pub fn observe_state(&self, before: &Vm, state: State) -> Result<()> {
        // Most polls find nothing new, and need no write.
        if before.state == state {
            return Ok(());
        }
        self.exec(SET_STATE, params![state, before.uuid, before.state])
    }

    pub fn set_desired(&self, id: VmId, desired: Desired) -> Result<()> {
        self.set("UPDATE instances SET desired_state = ? WHERE uuid = ?", id, desired)
    }
    pub fn set_hardware(&self, id: VmId, hardware: Hardware) -> Result<()> {
        self.set("UPDATE instances SET hardware = ? WHERE uuid = ?", id, hardware)
    }
    pub fn set_visibility(&self, id: VmId, visibility: Visibility) -> Result<()> {
        self.set("UPDATE instances SET visibility = ? WHERE uuid = ?", id, visibility)
    }
    pub fn set_port(&self, id: VmId, port: u16) -> Result<()> {
        self.set("UPDATE instances SET http_port = ? WHERE uuid = ?", id, port)
    }
    pub fn touch(&self, id: VmId) -> Result<()> {
        self.set("UPDATE instances SET last_seen_at = ? WHERE uuid = ?", id, Time::now())
    }

    fn set(&self, sql: &'static str, id: VmId, value: impl rusqlite::ToSql) -> Result<()> {
        self.exec(sql, params![value, id])
    }

    pub fn shares(&self, id: VmId) -> Result<Vec<Share>> {
        self.all(
            "SELECT u.name, s.level, s.created_at FROM shares s JOIN users u ON u.id = s.user_id \
             WHERE s.instance_uuid = ? ORDER BY u.name",
            [id],
            |row| Ok(Share { user: row.get(0)?, level: row.get(1)?, created_at: row.get(2)? }),
        )
    }

    pub fn share(&self, id: VmId, user: UserId, level: Access) -> Result<()> {
        let sql = "INSERT INTO shares (instance_uuid, user_id, level, created_at) VALUES (?, ?, ?, ?) \
                   ON CONFLICT DO UPDATE SET level = excluded.level";
        self.exec(sql, params![id, user, level, Time::now()])
    }

    pub fn unshare(&self, id: VmId, user: UserId) -> Result<()> {
        let sql = "DELETE FROM shares WHERE instance_uuid = ? AND user_id = ?";
        match self.run(sql, params![id, user])? {
            0 => Err(not_found()),
            _ => Ok(()),
        }
    }

    pub fn everyone_share(&self, id: VmId) -> Result<Option<Access>> {
        self.one("SELECT level FROM everyone_shares WHERE instance_uuid = ?", [id], first)
    }

    pub fn share_with_everyone(&self, id: VmId, level: Option<Access>) -> Result<()> {
        let Some(level) = level else {
            return self.exec("DELETE FROM everyone_shares WHERE instance_uuid = ?", [id]);
        };
        let sql = "INSERT INTO everyone_shares (instance_uuid, level, created_at) VALUES (?, ?, ?) \
                   ON CONFLICT DO UPDATE SET level = excluded.level";
        self.exec(sql, params![id, level, Time::now()])
    }
}

fn claim_name(tx: &Transaction<'_>, name: &str, user: UserId, cooldown: Duration) -> Result<()> {
    if tx.prepare("SELECT 1 FROM instances WHERE name = ?")?.exists([name])? {
        return Err(refuse(409, "that name is taken"));
    }
    let released: Option<Time> = tx
        .query_row(
            "SELECT released_at FROM released_names WHERE name = ? AND previous_owner_id <> ?",
            params![name, user],
            first,
        )
        .optional()?;
    let wait = released.map(|at| (at.after(cooldown).0 - Time::now().0).whole_seconds());
    match wait {
        Some(seconds @ 1..) => Err(Refusal {
            status: 409,
            message: format!(
                "the name {name} was released by another user and is in cooldown for {} more",
                rough(seconds)
            ),
            cooldown_seconds: Some(seconds.unsigned_abs()),
        }
        .into()),
        _ => Ok(()),
    }
}

/// A wait in its largest unit, rounded up.
fn rough(seconds: i64) -> String {
    match seconds {
        3600.. => format!("{} h", (seconds + 3599) / 3600),
        60.. => format!("{} min", (seconds + 59) / 60),
        _ => format!("{seconds} s"),
    }
}

fn release_name(tx: &Transaction<'_>, name: &str, owner: UserId) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO released_names (name, previous_owner_id, released_at) VALUES (?, ?, ?)",
        params![name, owner, Time::now()],
    )?;
    Ok(())
}

/// The memory, disk, and vCPUs promised to a machine's VMs.
fn provisioned(tx: &Connection, host: HostId, except: Option<VmId>) -> Result<(u64, u64, u64)> {
    let sql = "SELECT COALESCE(SUM(memory), 0), COALESCE(SUM(disk), 0), COALESCE(SUM(vcpu), 0) \
               FROM instances WHERE host_id = ?1 AND (?2 IS NULL OR uuid <> ?2)";
    Ok(tx
        .prepare_cached(sql)?
        .query_row(params![host, except], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?)
}

fn memory_limit(host: &Host, overcommit_ratio: f64) -> u64 {
    (host.memory_mib as f64 * overcommit_ratio) as u64
}

/// Why a machine has no room, or `None` when it has. A `None` amount is not
/// checked.
fn room(
    host: &Host,
    used: (u64, u64, u64),
    memory: Option<u64>,
    disk: Option<u64>,
    ratio: f64,
) -> Option<String> {
    let limit = memory_limit(host, ratio);
    if let Some(memory) = memory.filter(|memory| used.0 + memory > limit) {
        let left = limit.saturating_sub(used.0);
        return Some(format!("has {left} MiB of memory left of {limit}, the VM wants {memory}"));
    }
    if let Some(disk) = disk.filter(|disk| used.1 + disk > host.storage_gib) {
        let (left, limit) = (host.storage_gib.saturating_sub(used.1), host.storage_gib);
        return Some(format!("has {left} GiB of disk left of {limit}, the VM wants {disk}"));
    }
    None
}

/// Picks the emptiest machine that can take the VM, by memory and then by
/// vCPU. When none can, the refusal gives every machine's reason.
fn choose_place(tx: &Transaction<'_>, new: &NewVm<'_>, ratio: f64) -> Result<Place> {
    let known =
        tx.prepare("SELECT 1 FROM image_sources WHERE image_name = ?")?.exists([new.image])?;
    if !known && new.copy_of.is_none() {
        return Err(refuse(400, format!("no image named {:?} is offered", new.image)));
    }
    let mut reasons = Vec::new();
    let mut best: Option<Place> = None;
    for host in all(tx, HOSTS, [], fleet::read_host)? {
        if new.copy_of.is_some_and(|source| source.host_id != host.id) {
            continue;
        }
        match consider(tx, &host, new, ratio)? {
            Ok(place) if best.as_ref().is_none_or(|best| place.fill < best.fill) => {
                best = Some(place)
            }
            Ok(_) => {}
            Err(reason) => reasons.push(format!("{} {reason}", host.name)),
        }
    }
    best.ok_or_else(|| refuse(409, format!("no machine can take this VM: {}", reasons.join("; "))))
}

fn consider(
    tx: &Transaction<'_>,
    host: &Host,
    new: &NewVm<'_>,
    ratio: f64,
) -> Result<std::result::Result<Place, String>> {
    if !host.active {
        return Ok(Err("takes no new VMs".into()));
    }
    if !host.healthy {
        let error = host.error.as_deref().unwrap_or("it has not answered yet");
        return Ok(Err(format!("is not ready: {error}")));
    }
    let (base, arch, virtual_size) = match new.copy_of {
        Some(source) => (source.base_checksum.clone(), source.arch, None),
        None => {
            let current: Option<(Checksum, Arch, Option<u64>)> = one(
                tx,
                "SELECT v.checksum, v.arch, v.virtual_size FROM host_images h \
                 JOIN image_versions v ON v.checksum = h.checksum \
                 WHERE h.host_id = ? AND h.image_name = ? AND h.current = 1",
                params![host.id, new.image],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            match current {
                Some(version) if new.arch.is_none_or(|arch| arch == version.1) => version,
                Some((_, arch, _)) => return Ok(Err(format!("is {arch}"))),
                None => return Ok(Err(format!("does not hold {} yet", new.image))),
            }
        }
    };
    let smallest = virtual_size.unwrap_or(0).div_ceil(1 << 30);
    if new.disk_gib < smallest {
        let message = format!("{} needs a disk of at least {smallest} GiB", new.image);
        return Err(refuse(400, message));
    }
    let used = provisioned(tx, host.id, None)?;
    let (memory, disk) = (Some(new.memory_mib), Some(new.disk_gib));
    if let Some(reason) = room(host, used, memory, disk, ratio) {
        return Ok(Err(reason));
    }
    if new.copy_of.is_none() && new.disk_gib > host.storage_free_gib {
        return Ok(Err(format!(
            "has {} GiB free, the VM wants {}",
            host.storage_free_gib, new.disk_gib
        )));
    }
    let Some((slot, address)) = free_address(tx, host.id, new.owner)? else {
        return Ok(Err("has no free address for you".into()));
    };
    let fill = (
        (used.0 + new.memory_mib) as f64 / memory_limit(host, ratio) as f64,
        (used.2 + u64::from(new.vcpu)) as f64 / host.cpu_count.max(1) as f64,
    );
    Ok(Ok(Place { host: host.id, base, arch, slot, address, fill }))
}

fn free_address(
    tx: &Transaction<'_>,
    host: HostId,
    owner: &User,
) -> Result<Option<(u32, std::net::Ipv4Addr)>> {
    let prefix = fleet::prefix_of(tx)?;
    let slots: Vec<u32> = all(
        tx,
        "SELECT slot FROM runner_slots WHERE owner_host_id = ? AND state = 'active' ORDER BY slot",
        [host],
        first,
    )?;
    let used: Vec<String> =
        all(tx, "SELECT address FROM instances WHERE owner_id = ?", [owner.id], first)?;
    Ok(slots
        .into_iter()
        .flat_map(|slot| net::slot_hosts(prefix, slot).map(move |host| (slot, host)))
        .map(|(slot, host)| (slot, owner.subnet.host(host)))
        .find(|(_, address)| !used.contains(&address.to_string())))
}
