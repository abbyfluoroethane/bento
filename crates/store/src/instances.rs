use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use bento_types::{
    Capacity, Ceiling, DesiredState, HardwareState, HostId, Instance, InstanceId, State, UserId,
    Visibility,
};
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Transaction, params, params_from_iter};

use crate::names::{claim_name_tx, release_name_tx};
use crate::{Error, Result, Store, format_time, get_u64, parse_time, to_sql_int};

const INSTANCE_COLUMNS: &str = "uuid, name, owner_id, host_id, image_name, base_checksum, \
     state, desired_state, address, mac, vcpu, memory, disk, nested, ksm, \
     http_port, visibility, created_at, last_seen_at, slot, arch, hardware";

/// Writes an observed state. A domain that is off has no running hardware to
/// be out of date, so its next start uses the row as it is.
const SET_STATE: &str = "UPDATE instances SET state = ?1, \
     hardware = CASE WHEN ?1 = 'stopped' THEN 'current' ELSE hardware END";

impl Store {
    /// Inserts an instance after checking name cooldown (SPEC 10.2) and
    /// host capacity (SPEC 8.1) in the same transaction. The check and
    /// the insert share a transaction so that two concurrent creates
    /// cannot both pass when only one fits.
    pub async fn create_instance(
        &self,
        instance: Instance,
        name_cooldown: Duration,
        capacity: Capacity,
    ) -> Result<()> {
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            claim_name_tx(
                tx,
                &instance.name,
                instance.owner_id,
                name_cooldown,
                clock.now(),
            )?;
            check_capacity_tx(
                tx,
                instance.host_id,
                None,
                instance.memory_mib,
                instance.disk_gib,
                capacity,
            )?;
            let created_at = if instance.created_at == time::OffsetDateTime::UNIX_EPOCH {
                clock.now()
            } else {
                instance.created_at
            };
            tx.execute(
                "INSERT INTO instances \
                 (uuid, name, owner_id, host_id, image_name, base_checksum, \
                  state, desired_state, address, mac, vcpu, memory, disk, \
                  nested, ksm, http_port, visibility, created_at, slot, arch) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    instance.uuid,
                    instance.name,
                    instance.owner_id,
                    instance.host_id,
                    instance.image_name,
                    instance.base_checksum.hex(),
                    instance.state,
                    instance.desired_state,
                    instance.address.to_string(),
                    instance.mac,
                    instance.vcpu,
                    to_sql_int(instance.memory_mib)?,
                    to_sql_int(instance.disk_gib)?,
                    instance.nested,
                    instance.ksm,
                    instance.http_port,
                    instance.visibility,
                    format_time(created_at)?,
                    instance.slot,
                    instance.arch,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Deletes an instance and releases its name in one transaction. Shares
    /// cascade with the row (SPEC 10.2). The returned instance lets the
    /// caller clean up its domain and overlay.
    pub async fn delete_instance(&self, uuid: InstanceId) -> Result<Instance> {
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let instance = get_instance_tx(tx, uuid)?;
            tx.execute("DELETE FROM instances WHERE uuid = ?", [uuid])?;
            release_name_tx(tx, &instance.name, instance.owner_id, clock.now())?;
            Ok(instance)
        })
        .await
    }

    /// Changes an instance label (SPEC 10.3). Claiming the new name,
    /// updating the row, and releasing the old name share one transaction.
    /// Bento never redirects the old name.
    pub async fn rename_instance(
        &self,
        uuid: InstanceId,
        new_name: impl Into<String>,
        name_cooldown: Duration,
    ) -> Result<()> {
        let new_name = new_name.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let instance = get_instance_tx(tx, uuid)?;
            if instance.name == new_name {
                return Ok(());
            }
            claim_name_tx(tx, &new_name, instance.owner_id, name_cooldown, clock.now())?;
            tx.execute(
                "UPDATE instances SET name = ? WHERE uuid = ?",
                params![new_name, uuid],
            )?;
            release_name_tx(tx, &instance.name, instance.owner_id, clock.now())
        })
        .await
    }

    /// Updates vCPU, memory, disk, and nested virtualization, rerunning
    /// the capacity check with the instance's own current figures
    /// excluded (SPEC 8.1, 14.2).
    pub async fn resize(
        &self,
        uuid: InstanceId,
        vcpu: u32,
        memory_mib: u64,
        disk_gib: u64,
        nested: bool,
        capacity: Capacity,
    ) -> Result<()> {
        self.with_tx(move |tx| {
            // Read to fail with NotFound on an unknown UUID, and to learn
            // which machine the instance is on: a resize is weighed
            // against that machine's ceiling, not the controller's
            // (SPEC 8.1).
            let existing = get_instance_tx(tx, uuid)?;
            check_capacity_tx(
                tx,
                existing.host_id,
                Some(uuid),
                memory_mib,
                disk_gib,
                capacity,
            )?;
            tx.execute(
                "UPDATE instances SET vcpu = ?, memory = ?, disk = ?, nested = ? WHERE uuid = ?",
                params![
                    vcpu,
                    to_sql_int(memory_mib)?,
                    to_sql_int(disk_gib)?,
                    nested,
                    uuid
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Runs the capacity check of [`Store::resize`] and writes nothing.
    /// A disk resize cannot be undone, so the caller asks here before it
    /// grows a file, and writes the row only after the file has grown
    /// (SPEC 8.1, 14.2).
    pub async fn check_resize(
        &self,
        uuid: InstanceId,
        memory_mib: u64,
        disk_gib: u64,
        capacity: Capacity,
    ) -> Result<()> {
        self.with_tx(move |tx| {
            let existing = get_instance_tx(tx, uuid)?;
            check_capacity_tx(
                tx,
                existing.host_id,
                Some(uuid),
                memory_mib,
                disk_gib,
                capacity,
            )
        })
        .await
    }

    /// Returns one instance by UUID, its identifier (SPEC 10.2).
    pub async fn instance(&self, uuid: InstanceId) -> Result<Instance> {
        self.get_instance("uuid", uuid).await
    }

    /// Returns one instance by its current label. The proxy and SSH
    /// frontend resolve the name on every request (SPEC 10.1).
    pub async fn instance_by_name(&self, name: impl Into<String>) -> Result<Instance> {
        self.get_instance("name", name.into()).await
    }

    /// Lists one user's instances, oldest first.
    pub async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>> {
        self.list_instances(
            "WHERE owner_id = ? ORDER BY created_at, uuid",
            vec![Value::Integer(owner_id.0)],
        )
        .await
    }

    /// Lists every instance, oldest first. The reconcile report compares
    /// this list with host domains (SPEC 8.3).
    pub async fn instances(&self) -> Result<Vec<Instance>> {
        self.list_instances("ORDER BY created_at, uuid", Vec::new())
            .await
    }

    /// Lists one host's instances, oldest first. Host-local checks must not
    /// treat instances on another host as missing (SPEC 8.3).
    pub async fn instances_on_host(&self, host_id: HostId) -> Result<Vec<Instance>> {
        self.list_instances(
            "WHERE host_id = ? ORDER BY created_at, uuid",
            vec![Value::Integer(host_id.0)],
        )
        .await
    }

    /// Lists instances whose desired state is running while observed state
    /// is stopped (SPEC 14.5). A `provisioning` row has no domain yet and
    /// is not listed. Restore never acts on another host's instances.
    pub async fn instances_to_restore(&self, host_id: HostId) -> Result<Vec<Instance>> {
        self.list_instances(
            "WHERE host_id = ? AND desired_state = 'running' AND state = 'stopped' \
             ORDER BY created_at, uuid",
            vec![Value::Integer(host_id.0)],
        )
        .await
    }

    /// Records the last user action. Bento is authoritative for desired
    /// state (SPEC 14.1).
    pub async fn set_desired_state(&self, uuid: InstanceId, state: DesiredState) -> Result<()> {
        self.update_instance(uuid, "desired_state", Value::Text(state.to_string()))
            .await
    }

    /// Records what libvirt reports. Libvirt is authoritative for observed
    /// state (SPEC 14.1).
    pub async fn set_observed_state(&self, uuid: InstanceId, state: State) -> Result<()> {
        self.with_conn(move |conn| {
            let sql = format!("{SET_STATE} WHERE uuid = ?2");
            if conn.execute(&sql, params![state, uuid])? == 0 {
                return Err(Error::NotFound);
            }
            Ok(())
        })
        .await
    }

    /// Records whether the running guest has the size of its row.
    pub async fn set_hardware_state(
        &self,
        uuid: InstanceId,
        hardware: HardwareState,
    ) -> Result<()> {
        self.update_instance(uuid, "hardware", Value::Text(hardware.to_string()))
            .await
    }

    /// Records an observed state only while the row still holds
    /// `expected`, and says whether a row changed. A caller that read the
    /// state, acted, and writes the result uses this so that a poll or a
    /// second process that moved the row in between is not overwritten
    /// (SPEC 14.1).
    pub async fn set_observed_state_if(
        &self,
        uuid: InstanceId,
        expected: State,
        new: State,
    ) -> Result<bool> {
        self.with_tx(move |tx| {
            let sql = format!("{SET_STATE} WHERE uuid = ?2 AND state = ?3");
            let changed = tx.execute(&sql, params![new, uuid, expected])?;
            Ok(changed > 0)
        })
        .await
    }

    /// Ends provisioning: records `observed` on a row that still holds
    /// `provisioning`, and says whether a row changed. It is false for a
    /// row that is gone or already finished, so the caller can tell that
    /// someone else (a cleanup) took the row (SPEC 14.4).
    pub async fn finish_provisioning(&self, uuid: InstanceId, observed: State) -> Result<bool> {
        self.with_tx(move |tx| {
            let changed = tx.execute(
                "UPDATE instances SET state = ? WHERE uuid = ? AND state = 'provisioning'",
                params![observed, uuid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Lists the rows of one host that a `create` or `copy` started and
    /// did not finish. At startup each is either a crash leftover or a
    /// create still running in this process, so the caller decides which.
    pub async fn provisioning_instances(&self, host_id: HostId) -> Result<Vec<Instance>> {
        self.list_instances(
            "WHERE host_id = ? AND state = 'provisioning' ORDER BY created_at, uuid",
            vec![Value::Integer(host_id.0)],
        )
        .await
    }

    /// Applies the 30-second domain poll in one transaction (SPEC 14.6).
    /// UUIDs without rows are skipped; the reconcile report covers them.
    pub async fn update_observed_states(&self, states: HashMap<InstanceId, State>) -> Result<()> {
        if states.is_empty() {
            return Ok(());
        }
        self.with_tx(move |tx| {
            // A `provisioning` row belongs to the `create` or `copy` that
            // inserted it until `finish_provisioning` runs. A poll that
            // finds no domain must not turn it into `stopped` (SPEC 14.4).
            let sql = format!("{SET_STATE} WHERE uuid = ?2 AND state <> 'provisioning'");
            let mut statement = tx.prepare(&sql)?;
            for (uuid, state) in states {
                statement.execute(params![state, uuid])?;
            }
            Ok(())
        })
        .await
    }

    /// Sets proxy visibility (SPEC 11.4).
    pub async fn set_visibility(&self, uuid: InstanceId, visibility: Visibility) -> Result<()> {
        self.update_instance(uuid, "visibility", Value::Text(visibility.to_string()))
            .await
    }

    /// Sets the default HTTP port targeted by the proxy (SPEC 11.3).
    pub async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<()> {
        self.update_instance(uuid, "http_port", Value::Integer(i64::from(port)))
            .await
    }

    /// Records an SSH connection or HTTP request (SPEC 16.1). Bento never
    /// acts on this column; it only feeds instance listings.
    pub async fn touch_last_seen(&self, uuid: InstanceId) -> Result<()> {
        let value = format_time(self.clock.now())?;
        self.update_instance(uuid, "last_seen_at", Value::Text(value))
            .await
    }

    async fn update_instance(
        &self,
        uuid: InstanceId,
        column: &'static str,
        value: Value,
    ) -> Result<()> {
        self.with_conn(move |conn| {
            let sql = format!("UPDATE instances SET {column} = ? WHERE uuid = ?");
            if conn.execute(&sql, params![value, uuid])? == 0 {
                return Err(Error::NotFound);
            }
            Ok(())
        })
        .await
    }

    async fn get_instance(
        &self,
        column: &'static str,
        value: impl rusqlite::ToSql + Send + 'static,
    ) -> Result<Instance> {
        self.with_conn(move |conn| {
            let sql = format!("SELECT {INSTANCE_COLUMNS} FROM instances WHERE {column} = ?");
            conn.query_row(&sql, [&value as &dyn rusqlite::ToSql], scan_instance)
                .optional()?
                .ok_or(Error::NotFound)
        })
        .await
    }

    pub(crate) async fn list_instances(
        &self,
        tail: &'static str,
        arguments: Vec<Value>,
    ) -> Result<Vec<Instance>> {
        self.with_conn(move |conn| {
            let sql = format!("SELECT {INSTANCE_COLUMNS} FROM instances {tail}");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(arguments), scan_instance)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }
}

fn get_instance_tx(tx: &Transaction<'_>, uuid: InstanceId) -> Result<Instance> {
    let sql = format!("SELECT {INSTANCE_COLUMNS} FROM instances WHERE uuid = ?");
    tx.query_row(&sql, [uuid], scan_instance)
        .optional()?
        .ok_or(Error::NotFound)
}

/// Refuses work that would take one machine past its ceiling (SPEC 8.1).
///
/// The sum covers that machine's instances only, whoever owns them, and
/// `capacity` is that machine's ceiling: capacity belongs to a host
/// (SPEC 8.1). `exclude` drops the row being resized from the sum, so
/// a resize is measured against its new figures only. An unbounded ceiling
/// skips its check; a limit of zero allows nothing.
fn check_capacity_tx(
    tx: &Transaction<'_>,
    host_id: HostId,
    exclude: Option<InstanceId>,
    add_memory: u64,
    add_disk: u64,
    capacity: Capacity,
) -> Result<()> {
    let (memory, disk) = tx.query_row(
        "SELECT COALESCE(SUM(memory), 0), COALESCE(SUM(disk), 0) \
         FROM instances WHERE host_id = ?1 AND (?2 IS NULL OR uuid != ?2)",
        params![host_id, exclude],
        |row| Ok((get_u64(row, 0)?, get_u64(row, 1)?)),
    )?;
    for (resource, used, requested, limit) in [
        ("memory", memory, add_memory, capacity.memory_mib),
        ("disk", disk, add_disk, capacity.disk_gib),
    ] {
        if limit.exceeded_by(used.saturating_add(requested)) {
            let Ceiling::Limit(limit) = limit else {
                unreachable!("an unbounded ceiling is never exceeded");
            };
            return Err(Error::Capacity {
                resource,
                used,
                requested,
                limit,
            });
        }
    }
    Ok(())
}

pub(crate) fn scan_instance(row: &rusqlite::Row<'_>) -> rusqlite::Result<Instance> {
    let created_text: String = row.get(17)?;
    let last_seen_text: Option<String> = row.get(18)?;
    Ok(Instance {
        uuid: row.get(0)?,
        name: row.get(1)?,
        owner_id: row.get(2)?,
        host_id: row.get(3)?,
        image_name: row.get(4)?,
        base_checksum: parse_enum(5, &row.get::<_, String>(5)?)?,
        arch: row.get(20)?,
        state: row.get(6)?,
        desired_state: row.get(7)?,
        hardware: row.get(21)?,
        address: parse_enum(8, &row.get::<_, String>(8)?)?,
        mac: row.get(9)?,
        vcpu: row.get(10)?,
        memory_mib: get_u64(row, 11)?,
        disk_gib: get_u64(row, 12)?,
        nested: row.get(13)?,
        ksm: row.get(14)?,
        http_port: row.get(15)?,
        visibility: row.get(16)?,
        slot: row.get(19)?,
        created_at: parse_time(17, &created_text)?,
        last_seen_at: last_seen_text
            .as_deref()
            .map(|text| parse_time(18, text))
            .transpose()?,
    })
}

pub(crate) fn parse_enum<T>(column: usize, value: &str) -> rusqlite::Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    value.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use bento_types::{
        Capacity, Ceiling, DesiredState, HardwareState, InstanceId, SlotNumber, State, Visibility,
    };
    use time::Duration as TimeDuration;

    use crate::Error;
    use crate::tests::{
        new_test_store, new_test_store_with_clock, seed_store, test_clock, test_instance,
        test_range,
    };

    #[tokio::test]
    async fn set_observed_state_if_changes_only_a_row_in_the_expected_state() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        store
            .set_observed_state(instance.uuid, State::Running)
            .await
            .unwrap();

        let moved = store
            .set_observed_state_if(instance.uuid, State::Stopped, State::Running)
            .await
            .unwrap();
        assert!(!moved, "the row was not stopped");
        let moved = store
            .set_observed_state_if(instance.uuid, State::Running, State::Stopped)
            .await
            .unwrap();
        assert!(moved);
        let row = store.instance(instance.uuid).await.unwrap();
        assert_eq!(row.state, State::Stopped);
    }

    #[tokio::test]
    async fn a_domain_seen_off_has_no_old_hardware() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        let uuid = instance.uuid;
        store
            .create_instance(instance, Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        let hardware = async || store.instance(uuid).await.unwrap().hardware;
        assert_eq!(hardware().await, HardwareState::Current);

        let pending = async || {
            store
                .set_hardware_state(uuid, HardwareState::RestartPending)
                .await
                .unwrap();
        };
        pending().await;
        store
            .set_observed_state(uuid, State::Running)
            .await
            .unwrap();
        store
            .update_observed_states(HashMap::from([(uuid, State::Running)]))
            .await
            .unwrap();
        assert_eq!(hardware().await, HardwareState::RestartPending);

        store
            .update_observed_states(HashMap::from([(uuid, State::Stopped)]))
            .await
            .unwrap();
        assert_eq!(hardware().await, HardwareState::Current);

        pending().await;
        store
            .set_observed_state(uuid, State::Stopped)
            .await
            .unwrap();
        assert_eq!(hardware().await, HardwareState::Current);
    }

    #[tokio::test]
    async fn create_instance_capacity_limits() {
        for (case, expected) in [
            ("fits", None),
            ("memory", Some("memory")),
            ("disk", Some("disk")),
            // Processor time is shared, so vCPU has no ceiling. A second
            // instance with more vCPUs than the host has cores passes.
            ("vcpu", None),
        ] {
            let store = new_test_store().await;
            let (owner, host) = seed_store(&store).await;
            let capacity = Capacity::limited(4096, 50);
            let mut first = test_instance(1, "first", &owner, &host);
            first.memory_mib = 1024;
            first.disk_gib = 10;
            let mut second = test_instance(2, "second", &owner, &host);
            second.memory_mib = 1024;
            second.disk_gib = 10;
            match case {
                "memory" => second.memory_mib = 4000,
                "disk" => second.disk_gib = 41,
                "vcpu" => second.vcpu = 512,
                _ => {}
            }
            store
                .create_instance(first, Duration::ZERO, capacity)
                .await
                .unwrap();
            let result = store
                .create_instance(second, Duration::ZERO, capacity)
                .await;
            match expected {
                None => assert!(result.is_ok(), "{case}: {result:?}"),
                Some(want) => match result.unwrap_err() {
                    Error::Capacity { resource, .. } => assert_eq!(resource, want, "{case}"),
                    error => panic!("{case}: got {error}, want a capacity error"),
                },
            }
        }
    }

    #[tokio::test]
    async fn a_zero_limit_allows_nothing_and_only_unbounded_skips_the_check() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let mut first = test_instance(1, "first", &owner, &host);
        first.memory_mib = 1;
        first.disk_gib = 1;
        // A limit of zero is no room, not "no ceiling".
        assert!(matches!(
            store
                .create_instance(first.clone(), Duration::ZERO, Capacity::limited(0, 0))
                .await,
            Err(Error::Capacity { limit: 0, .. })
        ));
        // One unbounded resource skips its own check only.
        let memory_unbounded = Capacity {
            memory_mib: Ceiling::Unbounded,
            disk_gib: Ceiling::Limit(0),
        };
        assert!(matches!(
            store
                .create_instance(first.clone(), Duration::ZERO, memory_unbounded)
                .await,
            Err(Error::Capacity {
                resource: "disk",
                ..
            })
        ));
        store
            .create_instance(first, Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn capacity_counts_every_owner_not_one() {
        // The ceiling is the host, so another user's instance takes room
        // from this one (SPEC 8.1).
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        let capacity = Capacity::limited(2048, 100);
        let mut theirs = test_instance(1, "theirs", &other, &host);
        theirs.memory_mib = 1536;
        store
            .create_instance(theirs, Duration::ZERO, capacity)
            .await
            .unwrap();

        let mut mine = test_instance(2, "mine", &owner, &host);
        mine.memory_mib = 1024;
        assert!(matches!(
            store.create_instance(mine, Duration::ZERO, capacity).await,
            Err(Error::Capacity {
                resource: "memory",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn capacity_counts_one_machine_not_the_whole_deployment() {
        // Capacity belongs to a host (SPEC 8.1). Summing every
        // instance in the deployment against one machine's ceiling was
        // right when there was one machine, and refuses work the moment
        // there are two: a full machine would block a create bound for an
        // empty one.
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let second = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.claim_slot(SlotNumber(0), second.id).await.unwrap();
        let capacity = Capacity::limited(2048, 100);

        // Fill the second machine.
        let mut theirs = test_instance(1, "theirs", &owner, &second);
        theirs.memory_mib = 2048;
        store
            .create_instance(theirs, Duration::ZERO, capacity)
            .await
            .unwrap();

        // The first machine is still empty, so a create bound for it fits.
        store.claim_slot(SlotNumber(0), host.id).await.unwrap();
        let mut mine = test_instance(2, "mine", &owner, &host);
        mine.memory_mib = 2048;
        store
            .create_instance(mine, Duration::ZERO, capacity)
            .await
            .expect("a full machine refused a create bound for an empty one");

        // And the machine that is full still refuses.
        store.claim_slot(SlotNumber(0), second.id).await.unwrap();
        let mut third = test_instance(3, "third", &owner, &second);
        third.memory_mib = 1;
        assert!(matches!(
            store.create_instance(third, Duration::ZERO, capacity).await,
            Err(Error::Capacity { .. })
        ));
    }

    #[tokio::test]
    async fn create_instance_concurrent_capacity() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        // Room for exactly one of the eight racers below.
        let capacity = Capacity::limited(1024, 1 << 20);
        let mut tasks = Vec::new();
        for number in 0..8 {
            let store = store.store.clone();
            let owner = owner.clone();
            let host = host.clone();
            tasks.push(tokio::spawn(async move {
                let mut instance = test_instance(number, &format!("racer-{number}"), &owner, &host);
                instance.memory_mib = 1024;
                store
                    .create_instance(instance, Duration::ZERO, capacity)
                    .await
            }));
        }
        let mut successes = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(()) => successes += 1,
                Err(Error::Capacity { .. }) => {}
                Err(error) => panic!("loser got {error}, want a capacity error"),
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(store.usage_for(owner.id).await.unwrap().instances, 1);
    }

    #[tokio::test]
    async fn a_zero_ceiling_bounds_nothing() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        for number in 0..3 {
            let mut instance = test_instance(number, &format!("inst-{number}"), &owner, &host);
            instance.memory_mib = 1 << 30;
            instance.disk_gib = 1 << 30;
            store
                .create_instance(instance, Duration::ZERO, Capacity::unbounded())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn instance_round_trip() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        let (owner, host) = seed_store(&store).await;
        let mut expected = test_instance(1, "web", &owner, &host);
        expected.nested = true;
        expected.ksm = false;
        expected.http_port = 3000;
        expected.visibility = Visibility::Public;
        store
            .create_instance(expected.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        expected.created_at = clock.now();
        assert_eq!(store.instance(expected.uuid).await.unwrap(), expected);
        assert_eq!(store.instance_by_name("web").await.unwrap(), expected);
    }

    #[tokio::test]
    async fn delete_instance_releases_name_and_shares() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        store
            .add_share(instance.uuid, other.id, bento_types::Access::Connect)
            .await
            .unwrap();
        store
            .set_everyone_share(instance.uuid, Some(bento_types::Access::Visit))
            .await
            .unwrap();
        let deleted = store.delete_instance(instance.uuid).await.unwrap();
        assert_eq!(deleted.uuid, instance.uuid);
        assert_eq!(deleted.name, "web");
        assert!(matches!(
            store.instance(instance.uuid).await,
            Err(Error::NotFound)
        ));
        assert!(store.shares_for(instance.uuid).await.unwrap().is_empty());
        // The share with everyone goes with the instance too (SPEC 14.2).
        assert!(store.everyone_share(instance.uuid).await.unwrap().is_none());
        assert!(!store.may_visit(instance.uuid, other.id).await.unwrap());
        assert_eq!(
            store.released_name("web").await.unwrap().previous_owner_id,
            owner.id
        );
        assert!(matches!(
            store.delete_instance(InstanceId::from_u128(999)).await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn observed_state_batch_and_restore_list() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        for (number, name) in ["a", "b", "c"].into_iter().enumerate() {
            store
                .create_instance(
                    test_instance(number, name, &owner, &host),
                    Duration::ZERO,
                    Capacity::unbounded(),
                )
                .await
                .unwrap();
        }
        store
            .set_desired_state(InstanceId::from_u128(1), DesiredState::Stopped)
            .await
            .unwrap();
        store
            .update_observed_states(HashMap::from([
                (InstanceId::from_u128(0), State::Stopped),
                (InstanceId::from_u128(1), State::Stopped),
                (InstanceId::from_u128(2), State::Running),
                (InstanceId::from_u128(999), State::Running),
            ]))
            .await
            .unwrap();
        let restore = store.instances_to_restore(host.id).await.unwrap();
        assert_eq!(restore.len(), 1);
        assert_eq!(restore[0].uuid, InstanceId::from_u128(0));
        assert_eq!(
            store
                .instance(InstanceId::from_u128(2))
                .await
                .unwrap()
                .state,
            State::Running
        );
    }

    #[tokio::test]
    async fn a_provisioning_row_is_held_by_its_create() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let mut row = test_instance(0, "new", &owner, &host);
        row.state = State::Provisioning;
        store
            .create_instance(row, Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        let mut other = test_instance(1, "other", &owner, &host);
        other.state = State::Stopped;
        store
            .create_instance(other, Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();

        // Restore does not start a row with no domain.
        let restore = store.instances_to_restore(host.id).await.unwrap();
        assert_eq!(
            restore.iter().map(|i| i.uuid).collect::<Vec<_>>(),
            vec![InstanceId::from_u128(1)]
        );
        // It still holds its resources, its name, and its address.
        let usage = store.usage_for(owner.id).await.unwrap();
        assert_eq!(usage.instances, 2);
        let dup = test_instance(2, "new", &owner, &host);
        assert!(matches!(
            store
                .create_instance(dup, Duration::ZERO, Capacity::unbounded())
                .await,
            Err(Error::NameTaken)
        ));
        // The poll does not overwrite it; it still updates other rows.
        store
            .update_observed_states(HashMap::from([
                (InstanceId::from_u128(0), State::Stopped),
                (InstanceId::from_u128(1), State::Running),
            ]))
            .await
            .unwrap();
        assert_eq!(
            store
                .instance(InstanceId::from_u128(0))
                .await
                .unwrap()
                .state,
            State::Provisioning
        );
        assert_eq!(
            store
                .instance(InstanceId::from_u128(1))
                .await
                .unwrap()
                .state,
            State::Running
        );
        let listed = store.provisioning_instances(host.id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].uuid, InstanceId::from_u128(0));

        // finish_provisioning changes only a provisioning row, once.
        assert!(
            !store
                .finish_provisioning(InstanceId::from_u128(1), State::Stopped)
                .await
                .unwrap()
        );
        assert!(
            store
                .finish_provisioning(InstanceId::from_u128(0), State::Stopped)
                .await
                .unwrap()
        );
        assert!(
            !store
                .finish_provisioning(InstanceId::from_u128(0), State::Running)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .instance(InstanceId::from_u128(0))
                .await
                .unwrap()
                .state,
            State::Stopped
        );
        assert!(
            store
                .provisioning_instances(host.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .finish_provisioning(InstanceId::from_u128(999), State::Stopped)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn host_scoped_instance_lists_exclude_other_hosts() {
        let store = new_test_store().await;
        let (owner, host_a) = seed_store(&store).await;
        let host_b = store
            .ensure_host(
                "00000000000000000000000000000002",
                "host-b.example.org",
                "qemu+ssh://root@host-b.example.org/system",
            )
            .await
            .unwrap();
        let local = test_instance(1, "local", &owner, &host_a);
        let remote = test_instance(2, "remote", &owner, &host_b);
        for instance in [local.clone(), remote] {
            store
                .create_instance(instance, Duration::ZERO, Capacity::unbounded())
                .await
                .unwrap();
        }

        let on_host = store.instances_on_host(host_a.id).await.unwrap();
        assert_eq!(on_host.len(), 1);
        assert_eq!(on_host[0].uuid, local.uuid);
        let restore = store.instances_to_restore(host_a.id).await.unwrap();
        assert_eq!(restore.len(), 1);
        assert_eq!(restore[0].uuid, local.uuid);
    }

    #[tokio::test]
    async fn listings_and_setters() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        let mine = test_instance(1, "mine", &owner, &host);
        let theirs = test_instance(2, "theirs", &other, &host);
        store
            .create_instance(mine.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        store
            .create_instance(theirs, Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        assert_eq!(store.instances().await.unwrap().len(), 2);
        let owned = store.instances_by_owner(owner.id).await.unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].uuid, mine.uuid);
        store
            .set_visibility(mine.uuid, Visibility::Private)
            .await
            .unwrap();
        store.set_http_port(mine.uuid, 8080).await.unwrap();
        let updated = store.instance(mine.uuid).await.unwrap();
        assert_eq!(updated.visibility, Visibility::Private);
        assert_eq!(updated.http_port, 8080);
        assert!(matches!(
            store
                .set_visibility(InstanceId::from_u128(999), Visibility::Off)
                .await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn touch_last_seen() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        assert_eq!(
            store.instance(instance.uuid).await.unwrap().last_seen_at,
            None
        );
        clock.advance(TimeDuration::minutes(90));
        store.touch_last_seen(instance.uuid).await.unwrap();
        assert_eq!(
            store.instance(instance.uuid).await.unwrap().last_seen_at,
            Some(clock.now())
        );
    }

    #[tokio::test]
    async fn resize_excludes_the_instance_being_resized() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        // Exactly enough for the instance below at its larger size. A
        // check that counted the old figures as well as the new ones
        // would refuse the growth that fills the host precisely.
        let capacity = Capacity::limited(4096, 40);
        let mut instance = test_instance(1, "web", &owner, &host);
        instance.vcpu = 2;
        instance.memory_mib = 2048;
        instance.disk_gib = 20;
        store
            .create_instance(instance.clone(), Duration::ZERO, capacity)
            .await
            .unwrap();
        store
            .resize(instance.uuid, 4, 4096, 40, true, capacity)
            .await
            .unwrap();
        let resized = store.instance(instance.uuid).await.unwrap();
        assert_eq!(resized.vcpu, 4);
        assert_eq!(resized.memory_mib, 4096);
        assert_eq!(resized.disk_gib, 40);
        assert!(resized.nested);

        // One MiB past the host refuses, and changes nothing.
        assert!(matches!(
            store
                .resize(instance.uuid, 4, 4097, 40, true, capacity)
                .await,
            Err(Error::Capacity {
                resource: "memory",
                ..
            })
        ));
        assert_eq!(
            store.instance(instance.uuid).await.unwrap().memory_mib,
            4096
        );

        // A resize of an instance that does not exist is still a 404,
        // not a pass because the sums happen to fit.
        assert!(matches!(
            store
                .resize(InstanceId::from_u128(999), 1, 1, 1, false, capacity)
                .await,
            Err(Error::NotFound)
        ));
    }
}
