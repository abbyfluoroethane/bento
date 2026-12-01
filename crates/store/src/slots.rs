//! The runner prefix and the slot table (SPEC 9.1, 19.3).

use bento_types::{Deployment, Handover, HostId, Slot, SlotNumber, SlotState};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::{Error, Result, Store, bad_text};

const SLOT_COLUMNS: &str = "slot, state, owner_host_id, ownership_epoch, \
     source_host_id, destination_host_id, operation_id";

impl Store {
    /// The deployment settings. `schema.sql` creates the row.
    pub async fn deployment(&self) -> Result<Deployment> {
        self.with_conn(deployment_of).await
    }

    /// Persists the runner prefix and renumbers the slots to match
    /// (SPEC 9.1, 19.3).
    ///
    /// Subdividing splits each slot into children that keep its owner, and
    /// each instance moves to the child that holds its address. A merge is
    /// allowed only when the merged slots share one owner and state.
    /// A prefix that leaves an owned slot without a number is refused.
    pub async fn set_runner_prefix(&self, prefix: u8) -> Result<Deployment> {
        if !(24..=27).contains(&prefix) {
            return Err(Error::RunnerPrefix(prefix));
        }
        self.with_tx(move |tx| {
            let old = deployment_of(tx)?;
            let new = Deployment {
                runner_prefix: prefix,
            };
            let slots = read_slots(tx)?;
            if let Some(highest) = slots.iter().map(|slot| slot.number).max()
                && highest.get() >= new.slot_count()
            {
                return Err(Error::RunnerPrefixStrandsSlot {
                    prefix,
                    slot: highest,
                });
            }
            if old != new {
                renumber(tx, slots, old, new)?;
            }
            tx.execute(
                "UPDATE deployment SET runner_prefix = ? WHERE id = 1",
                [prefix],
            )?;
            Ok(new)
        })
        .await
    }

    /// Every slot, lowest first.
    pub async fn slots(&self) -> Result<Vec<Slot>> {
        self.with_conn(read_slots).await
    }

    /// Gives a slot to a host and raises its ownership epoch.
    ///
    /// Setup and an operator adding a runner to an empty slot use this.
    /// Taking a slot from a host whose instances still hold addresses in
    /// it is refused: the address decides, not the stored slot number, so
    /// a stale number cannot hide a live guest (SPEC 19.3).
    pub async fn claim_slot(&self, number: SlotNumber, host_id: HostId) -> Result<Slot> {
        self.with_tx(move |tx| {
            let deployment = deployment_of(tx)?;
            let count = deployment.slot_count();
            if number.get() >= count {
                return Err(Error::NoSuchSlot {
                    slot: number,
                    count,
                });
            }

            // An instance with no slot holds no range yet (`bentod
            // reconcile` places it), so it does not count.
            let mut statement = tx
                .prepare("SELECT address FROM instances WHERE slot IS NOT NULL AND host_id <> ?")?;
            let occupied = statement
                .query_map([host_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .filter(|address| {
                    address
                        .parse()
                        .is_ok_and(|address| deployment.slot_of(address) == number)
                })
                .count();
            drop(statement);
            if occupied > 0 {
                return Err(Error::SlotInUse {
                    slot: number,
                    occupied,
                });
            }

            let current = read_slots(tx)?
                .into_iter()
                .find(|slot| slot.number == number);
            let next = match current {
                Some(slot) => slot.given_to(host_id),
                None => Slot::new(number, host_id),
            };
            write_slot(tx, &next)?;
            Ok(next)
        })
        .await
    }
}

fn deployment_of(conn: &rusqlite::Connection) -> Result<Deployment> {
    let runner_prefix = conn.query_row(
        "SELECT runner_prefix FROM deployment WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(Deployment { runner_prefix })
}

fn read_slots(conn: &rusqlite::Connection) -> Result<Vec<Slot>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {SLOT_COLUMNS} FROM runner_slots ORDER BY slot"
    ))?;
    let rows = statement.query_map([], scan_slot)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Writes one slot row, replacing the row with that number.
fn write_slot(tx: &Transaction<'_>, slot: &Slot) -> Result<()> {
    let (source, destination, operation) = match &slot.state {
        SlotState::Moving(handover) => (
            Some(handover.source),
            Some(handover.destination),
            Some(handover.operation_id.as_str()),
        ),
        SlotState::Active | SlotState::Draining => (None, None, None),
    };
    tx.execute(
        &format!(
            "INSERT INTO runner_slots ({SLOT_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(slot) DO UPDATE SET state = excluded.state, \
               owner_host_id = excluded.owner_host_id, \
               ownership_epoch = excluded.ownership_epoch, \
               source_host_id = excluded.source_host_id, \
               destination_host_id = excluded.destination_host_id, \
               operation_id = excluded.operation_id"
        ),
        params![
            slot.number,
            slot.state.name(),
            slot.owner_host_id,
            slot.ownership_epoch,
            source,
            destination,
            operation
        ],
    )?;
    Ok(())
}

/// Gives the controller's own host slot 0 in a deployment with no slot,
/// which is a new one (SPEC 9.1). Any slot row stops it, so a second
/// machine never claims a slot this way.
pub(crate) fn seed_first_slot(tx: &Transaction<'_>, host_id: HostId) -> Result<()> {
    let any: Option<i64> = tx
        .query_row("SELECT 1 FROM runner_slots", [], |row| row.get(0))
        .optional()?;
    if any.is_none() {
        write_slot(tx, &Slot::new(SlotNumber(0), host_id))?;
    }
    Ok(())
}

/// Rewrites slot rows and instance slot numbers from one prefix to
/// another inside the caller's transaction (SPEC 9.1).
fn renumber(
    tx: &Transaction<'_>,
    slots: Vec<Slot>,
    old: Deployment,
    new: Deployment,
) -> Result<()> {
    let mut next: Vec<Slot> = Vec::new();
    for slot in slots {
        let children: Vec<SlotNumber> = if new.runner_prefix > old.runner_prefix {
            let ratio = 1u32 << (new.runner_prefix - old.runner_prefix);
            (0..ratio)
                .map(|k| SlotNumber(slot.number.get() * ratio + k))
                .collect()
        } else {
            vec![SlotNumber(
                slot.number.get() >> (old.runner_prefix - new.runner_prefix),
            )]
        };
        for number in children {
            match next.iter().find(|existing| existing.number == number) {
                None => next.push(Slot {
                    number,
                    ..slot.clone()
                }),
                Some(existing)
                    if existing.owner_host_id == slot.owner_host_id
                        && existing.state == slot.state => {}
                Some(_) => {
                    return Err(Error::RunnerPrefixSplitsOwners {
                        prefix: new.runner_prefix,
                        slot: number,
                    });
                }
            }
        }
    }

    // Unlink first: the foreign key forbids deleting a referenced row, and
    // old and new numbers overlap.
    tx.execute("UPDATE instances SET slot = NULL", [])?;
    tx.execute("DELETE FROM runner_slots", [])?;
    for slot in &next {
        write_slot(tx, slot)?;
    }

    let held: Vec<(String, String)> = {
        let mut statement = tx.prepare("SELECT uuid, address FROM instances")?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (uuid, address) in held {
        if let Ok(address) = address.parse() {
            tx.execute(
                "UPDATE instances SET slot = ? WHERE uuid = ?",
                params![new.slot_of(address), uuid],
            )?;
        }
    }
    Ok(())
}

fn scan_slot(row: &Row<'_>) -> rusqlite::Result<Slot> {
    let state: String = row.get(1)?;
    let handover = |row: &Row<'_>| -> rusqlite::Result<Handover> {
        let missing = |column| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Null,
                "a moving slot needs a source, a destination, and an operation".into(),
            )
        };
        Ok(Handover {
            source: row.get::<_, Option<HostId>>(4)?.ok_or_else(|| missing(4))?,
            destination: row.get::<_, Option<HostId>>(5)?.ok_or_else(|| missing(5))?,
            operation_id: row.get::<_, Option<String>>(6)?.ok_or_else(|| missing(6))?,
        })
    };
    let state = match state.as_str() {
        "active" => SlotState::Active,
        "draining" => SlotState::Draining,
        "moving" => SlotState::Moving(handover(row)?),
        other => return Err(bad_text(1, "slot state", other)),
    };
    Ok(Slot {
        number: row.get(0)?,
        state,
        owner_host_id: row.get(2)?,
        ownership_epoch: row.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bento_types::{SlotNumber, SlotState};

    use super::*;
    use crate::tests::new_test_store;

    const ALPHA: &str = "ebb80f403ef641deaa486417f2b6992a";
    const BRAVO: &str = "167eeb6836c44115aa084e7780e4328c";

    #[tokio::test]
    async fn a_new_database_is_one_slot_wide() {
        let store = new_test_store().await;
        let deployment = store.deployment().await.unwrap();
        assert_eq!(deployment.runner_prefix, 24);
        assert_eq!(deployment.slot_count(), 1, "a /24 is one slot");

        for (prefix, count) in [(25, 2), (26, 4), (27, 8)] {
            let deployment = store.set_runner_prefix(prefix).await.unwrap();
            assert_eq!(deployment.slot_count(), count);
        }
        assert!(matches!(
            store.set_runner_prefix(28).await,
            Err(Error::RunnerPrefix(28))
        ));
    }

    #[tokio::test]
    async fn a_smaller_prefix_may_not_strand_an_owned_slot() {
        let store = new_test_store().await;
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        store.set_runner_prefix(26).await.unwrap();
        store.claim_slot(SlotNumber(3), alpha.id).await.unwrap();

        // /25 has slots 0 and 1. Slot 3 would have no number.
        let error = store.set_runner_prefix(25).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::RunnerPrefixStrandsSlot {
                    slot: SlotNumber(3),
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(store.deployment().await.unwrap().runner_prefix, 26);
    }
    #[tokio::test]
    async fn a_slot_is_claimed_by_number_and_the_number_must_exist() {
        let store = new_test_store().await;
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let bravo = store
            .register_runner("bravo", "https://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        assert_eq!(bravo.endpoint.as_deref(), Some("https://192.0.2.97:10443"));
        assert_eq!(bravo.machine_id, None, "it has not reported a machine");

        // A /24 has only slot 0.
        let error = store.claim_slot(SlotNumber(1), bravo.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::NoSuchSlot {
                    slot: SlotNumber(1),
                    count: 1
                }
            ),
            "{error}"
        );

        store.set_runner_prefix(25).await.unwrap();
        let slot = store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();
        assert_eq!(slot.state, SlotState::Active);
        assert_eq!(slot.owner_host_id, alpha.id);
        assert_eq!(slot.ownership_epoch, 0, "the first owner is not a change");

        store.claim_slot(SlotNumber(1), bravo.id).await.unwrap();
        let slots = store.slots().await.unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[1].owner_host_id, bravo.id);

        // Handing a slot on raises its ownership epoch. Slot 1 began as
        // a child of alpha's old slot 0 (SPEC 9.1), so bravo
        // took it at epoch 1 and alpha takes it back at epoch 2.
        let moved = store.claim_slot(SlotNumber(1), alpha.id).await.unwrap();
        assert_eq!(moved.owner_host_id, alpha.id);
        assert_eq!(moved.ownership_epoch, 2);

        // Claiming it again for the same host changes nothing.
        let again = store.claim_slot(SlotNumber(1), alpha.id).await.unwrap();
        assert_eq!(again.ownership_epoch, 2);
    }

    #[tokio::test]
    async fn a_slot_that_still_holds_instances_of_another_host_is_not_reassigned() {
        let store = new_test_store().await;
        let (owner, alpha) = crate::tests::seed_store(&store).await;
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu:///system")
            .await
            .unwrap();
        store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();

        let mut instance = crate::tests::test_instance(1, "web", &owner, &alpha);
        instance.slot = Some(SlotNumber(0));
        store
            .create_instance(instance, Duration::ZERO, bento_types::Capacity::unbounded())
            .await
            .unwrap();

        // Moving a slot that is in use is the evacuation workflow
        // (SPEC 21.4), not a plain reassignment.
        let error = store.claim_slot(SlotNumber(0), bravo.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::SlotInUse {
                    slot: SlotNumber(0),
                    occupied: 1
                }
            ),
            "{error}"
        );
        assert_eq!(
            store.slots().await.unwrap()[0].owner_host_id,
            alpha.id,
            "the refused claim left the slot alone"
        );
    }

    #[tokio::test]
    async fn subdividing_splits_each_slot_and_renumbers_its_instances() {
        // SPEC 9.1: each old slot splits into children that stay
        // with the old owner, and an instance moves to the child whose
        // prefix holds its address.
        let store = new_test_store().await;
        let (owner, alpha) = crate::tests::seed_store(&store).await;
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu:///system")
            .await
            .unwrap();
        store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();

        // Host octet 200 is in the upper half of the /24.
        let mut instance = crate::tests::test_instance(1, "web", &owner, &alpha);
        instance.address = "10.100.0.200".parse().unwrap();
        instance.slot = Some(SlotNumber(0));
        store
            .create_instance(instance, Duration::ZERO, bento_types::Capacity::unbounded())
            .await
            .unwrap();

        store.set_runner_prefix(25).await.unwrap();
        let slots = store.slots().await.unwrap();
        assert_eq!(slots.len(), 2, "slot 0 splits into slots 0 and 1");
        assert!(slots.iter().all(|slot| slot.owner_host_id == alpha.id));
        let held = store.instances().await.unwrap();
        assert_eq!(
            held[0].slot,
            Some(SlotNumber(1)),
            "octet 200 is in the second half"
        );

        // The child that holds a live guest may not go to another machine.
        let error = store.claim_slot(SlotNumber(1), bravo.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::SlotInUse {
                    slot: SlotNumber(1),
                    ..
                }
            ),
            "{error}"
        );
        // The empty child may.
        store.claim_slot(SlotNumber(0), bravo.id).await.unwrap();
    }

    #[tokio::test]
    async fn a_merge_of_slots_with_different_owners_is_refused() {
        // SPEC 9.1: one prefix never has two owners.
        let store = new_test_store().await;
        let alpha = store
            .register_runner("alpha", "https://192.0.2.96:10443", "192.0.2.96")
            .await
            .unwrap();
        let bravo = store
            .register_runner("bravo", "https://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.set_runner_prefix(26).await.unwrap();
        store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();
        store.claim_slot(SlotNumber(1), bravo.id).await.unwrap();

        // At /25, old slots 0 and 1 (/26) would both become slot 0.
        let error = store.set_runner_prefix(25).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::RunnerPrefixSplitsOwners {
                    slot: SlotNumber(0),
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(store.deployment().await.unwrap().runner_prefix, 26);
        assert_eq!(store.slots().await.unwrap().len(), 2, "nothing changed");
    }

    #[tokio::test]
    async fn a_slot_claim_checks_the_address_not_the_stored_slot_number() {
        // A database written before the split fix holds a stale slot
        // number. The address is the truth (SPEC 9.1).
        let store = new_test_store().await;
        let (owner, alpha) = crate::tests::seed_store(&store).await;
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu:///system")
            .await
            .unwrap();
        store.claim_slot(SlotNumber(0), alpha.id).await.unwrap();
        store.set_runner_prefix(25).await.unwrap();
        let mut instance = crate::tests::test_instance(1, "web", &owner, &alpha);
        instance.address = "10.100.0.200".parse().unwrap();
        instance.slot = Some(SlotNumber(0)); // stale: the address is in slot 1
        store
            .create_instance(instance, Duration::ZERO, bento_types::Capacity::unbounded())
            .await
            .unwrap();
        let error = store.claim_slot(SlotNumber(1), bravo.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::SlotInUse {
                    slot: SlotNumber(1),
                    ..
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_moving_slot_keeps_its_handover_and_a_bare_moving_row_is_refused() {
        let store = new_test_store().await;
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let handover = Handover {
            source: alpha.id,
            destination: alpha.id,
            operation_id: "op-1".into(),
        };
        let moving = Slot {
            state: SlotState::Moving(handover),
            ..Slot::new(SlotNumber(0), alpha.id)
        };
        let written = moving.clone();
        store
            .with_tx(move |tx| write_slot(tx, &written))
            .await
            .unwrap();
        assert_eq!(store.slots().await.unwrap(), vec![moving]);

        store
            .with_tx(|tx| {
                tx.execute("UPDATE runner_slots SET operation_id = NULL", [])?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(store.slots().await.is_err());
    }
}
