//! What the controller last saw of each runner, and the health that
//! follows from it (SPEC 15.7).

use bento_types::{Arch, HostHealth, HostId};
use rusqlite::{OptionalExtension, params};
use time::OffsetDateTime;

use crate::{Result, Store, format_time, get_opt_u64, parse_time, to_sql_int};

/// What one call to a runner produced. A failed call carries `error` and
/// leaves the rest empty.
#[derive(Debug, Clone, Default)]
pub struct HostSeen {
    pub machine_id: Option<String>,
    pub accepted_epoch: i64,
    pub arch: Option<Arch>,
    pub cpu_count: Option<u64>,
    pub memory_total_mib: Option<u64>,
    pub storage_total_gib: Option<u64>,
    pub storage_available_gib: Option<u64>,
    pub hypervisor_version: Option<String>,
    pub error: Option<String>,
}

/// The outcome of the last network apply to a host. `error` is `None`
/// when it worked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkResult {
    pub error: Option<String>,
    pub checked_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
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
}

/// What a runner's answer says about which machine answered (SPEC 15.7).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// No machine id came back: the call failed.
    Unreachable,
    /// First contact: the row had no machine id, so the answer supplies it.
    Learn(String),
    /// First contact, and the machine is the controller's own row, which
    /// has no endpoint. The entry only says how to reach that machine, so
    /// the controller's row takes its endpoint and underlay and the empty
    /// entry row goes (SPEC 3.4).
    Adopt(String),
    /// The answer matches the machine the row records.
    Confirmed,
    /// Another machine answered, or two rows claim one machine. The row
    /// keeps its identity, so nothing is placed on the wrong machine.
    Mismatch(Option<String>),
}

/// Another host row that holds the machine id a runner entry reported.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Claim {
    id: HostId,
    name: String,
    has_endpoint: bool,
    /// The entry's own row holds no instance and no slot, so deleting it
    /// strands nothing.
    entry_is_empty: bool,
}

impl Verdict {
    /// Judges an answer against the row. `claimed_by` is another host row
    /// that already holds the reported machine id.
    fn judge(known: Option<&str>, reported: Option<&str>, claimed_by: Option<&Claim>) -> Self {
        match (known, reported) {
            (_, None) => Self::Unreachable,
            (None, Some(reported)) => match claimed_by {
                Some(Claim {
                    has_endpoint: false,
                    entry_is_empty: true,
                    ..
                }) => Self::Adopt(reported.to_string()),
                Some(Claim { name, .. }) => Self::Mismatch(Some(format!(
                    "machine id {reported} already belongs to host {name}"
                ))),
                None => Self::Learn(reported.to_string()),
            },
            (Some(known), Some(reported)) if known == reported => Self::Confirmed,
            (Some(_), Some(_)) => Self::Mismatch(None),
        }
    }

    fn health(&self) -> HostHealth {
        match self {
            Self::Unreachable => HostHealth::Unreachable,
            Self::Learn(_) | Self::Adopt(_) | Self::Confirmed => HostHealth::Ok,
            Self::Mismatch(_) => HostHealth::Mismatched,
        }
    }
}

/// True when no instance and no slot refers to the host.
fn holds_nothing(tx: &rusqlite::Transaction<'_>, host_id: HostId) -> Result<bool> {
    let refs: i64 = tx.query_row(
        "SELECT (SELECT COUNT(*) FROM instances WHERE host_id = ?1) \
              + (SELECT COUNT(*) FROM runner_slots WHERE owner_host_id = ?1 \
                   OR source_host_id = ?1 OR destination_host_id = ?1)",
        [host_id],
        |row| row.get(0),
    )?;
    Ok(refs == 0)
}

impl Store {
    /// Records what a runner said, and learns its machine on first contact
    /// (SPEC 15.1, 15.7).
    ///
    /// A runner named in the configuration has a name and an endpoint but
    /// no machine id; the first answer supplies it. Once learned it never
    /// changes silently: an answer from a different machine marks the host
    /// `mismatched`, because that is an operator mistake and not a
    /// migration.
    pub async fn observe_host(&self, host_id: HostId, seen: HostSeen) -> Result<HostHealth> {
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let known: Option<String> = tx.query_row(
                "SELECT machine_id FROM hosts WHERE id = ?",
                [host_id],
                |row| row.get(0),
            )?;
            // The unique index on `machine_id` would fail the UPDATE and
            // roll the whole observation back, so look for the other row
            // first.
            let claimed_by: Option<Claim> = match (&known, &seen.machine_id) {
                (None, Some(reported)) => tx
                    .query_row(
                        "SELECT id, name, endpoint IS NOT NULL FROM hosts \
                         WHERE machine_id = ? AND id <> ?",
                        params![reported, host_id],
                        |row| {
                            Ok(Claim {
                                id: row.get(0)?,
                                name: row.get(1)?,
                                has_endpoint: row.get(2)?,
                                entry_is_empty: false,
                            })
                        },
                    )
                    .optional()?,
                _ => None,
            };
            let claimed_by = claimed_by
                .map(|claim| {
                    Ok::<_, crate::Error>(Claim {
                        entry_is_empty: holds_nothing(tx, host_id)?,
                        ..claim
                    })
                })
                .transpose()?;
            let verdict = Verdict::judge(
                known.as_deref(),
                seen.machine_id.as_deref(),
                claimed_by.as_ref(),
            );
            let mut host_id = host_id;
            match (&verdict, &claimed_by) {
                (Verdict::Learn(machine_id), _) => {
                    tx.execute(
                        "UPDATE hosts SET machine_id = ? WHERE id = ?",
                        params![machine_id, host_id],
                    )?;
                }
                (Verdict::Adopt(_), Some(claim)) => {
                    let (endpoint, underlay): (Option<String>, Option<String>) = tx.query_row(
                        "SELECT endpoint, underlay FROM hosts WHERE id = ?",
                        [host_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    // Delete first: the entry's row may hold the endpoint a
                    // unique index covers.
                    tx.execute("DELETE FROM hosts WHERE id = ?", [host_id])?;
                    tx.execute(
                        "UPDATE hosts SET endpoint = ?, underlay = ? WHERE id = ?",
                        params![endpoint, underlay, claim.id],
                    )?;
                    host_id = claim.id;
                }
                _ => {}
            }
            let health = verdict.health();
            let ok = health == HostHealth::Ok;
            let contact = ok.then(|| format_time(clock.now())).transpose()?;

            // Figures from a machine that is not the recorded one describe
            // the wrong hardware, and the epoch belongs to the machine
            // that gave it, so only a good answer writes them (SPEC 8.2).
            let conflict = match verdict {
                Verdict::Mismatch(reason) => reason,
                _ => None,
            };
            let seen = HostSeen {
                arch: seen.arch.filter(|_| ok),
                cpu_count: seen.cpu_count.filter(|_| ok),
                memory_total_mib: seen.memory_total_mib.filter(|_| ok),
                storage_total_gib: seen.storage_total_gib.filter(|_| ok),
                storage_available_gib: seen.storage_available_gib.filter(|_| ok),
                hypervisor_version: seen.hypervisor_version.filter(|_| ok),
                accepted_epoch: if ok { seen.accepted_epoch } else { 0 },
                error: conflict.or(seen.error),
                ..seen
            };
            // A figure the call did not report keeps its last value. A
            // failed call also keeps the last epoch and contact time:
            // the operator reads those to see how long a runner has been
            // gone. A good answer replaces the epoch even with a lower
            // one, because a runner may have lost its fence state.
            tx.execute(
                "INSERT INTO host_observations (host_id, health, last_contact_at, \
                   accepted_epoch, arch, cpu_count, memory_total_mib, storage_total_gib, \
                   storage_available_gib, hypervisor_version, last_error) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(host_id) DO UPDATE SET \
                   health = excluded.health, \
                   accepted_epoch = CASE WHEN excluded.health = 'ok' \
                     THEN excluded.accepted_epoch ELSE accepted_epoch END, \
                   arch = COALESCE(excluded.arch, arch), \
                   cpu_count = COALESCE(excluded.cpu_count, cpu_count), \
                   memory_total_mib = COALESCE(excluded.memory_total_mib, memory_total_mib), \
                   storage_total_gib = COALESCE(excluded.storage_total_gib, storage_total_gib), \
                   storage_available_gib = \
                     COALESCE(excluded.storage_available_gib, storage_available_gib), \
                   hypervisor_version = \
                     COALESCE(excluded.hypervisor_version, hypervisor_version), \
                   last_error = excluded.last_error, \
                   last_contact_at = COALESCE(excluded.last_contact_at, last_contact_at)",
                params![
                    host_id,
                    health,
                    contact,
                    seen.accepted_epoch,
                    seen.arch,
                    seen.cpu_count.map(to_sql_int).transpose()?,
                    seen.memory_total_mib.map(to_sql_int).transpose()?,
                    seen.storage_total_gib.map(to_sql_int).transpose()?,
                    seen.storage_available_gib.map(to_sql_int).transpose()?,
                    seen.hypervisor_version,
                    seen.error,
                ],
            )?;
            Ok(health)
        })
        .await
    }

    /// Records whether the last network apply to a host worked (SPEC 9.8,
    /// 15.7). `Some(text)` makes placement refuse the host until a later
    /// call records `None`. `observe_host` never changes it, so a poll that
    /// finds the runner reachable does not hide a failed apply.
    pub async fn record_network_result(
        &self,
        host_id: HostId,
        error: Option<String>,
    ) -> Result<()> {
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            tx.execute(
                "INSERT INTO host_observations (host_id, network_error, network_checked_at) \
                 VALUES (?, ?, ?) \
                 ON CONFLICT(host_id) DO UPDATE SET \
                   network_error = excluded.network_error, \
                   network_checked_at = excluded.network_checked_at",
                params![host_id, error, format_time(clock.now())?],
            )?;
            Ok(())
        })
        .await
    }

    /// The last recorded network apply of one host, if any.
    pub async fn host_network(&self, host_id: HostId) -> Result<Option<NetworkResult>> {
        self.with_conn(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT network_error, network_checked_at FROM host_observations \
                     WHERE host_id = ? AND network_checked_at IS NOT NULL",
                    [host_id],
                    |row| {
                        let checked: String = row.get(1)?;
                        Ok(NetworkResult {
                            error: row.get(0)?,
                            checked_at: parse_time(1, &checked)?,
                        })
                    },
                )
                .optional()?)
        })
        .await
    }

    /// What the controller last saw of one host, if it ever called it.
    pub async fn host_observation(&self, host_id: HostId) -> Result<Option<Observation>> {
        self.with_conn(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT health, last_contact_at, accepted_epoch, arch, cpu_count, \
                       memory_total_mib, storage_total_gib, storage_available_gib, \
                       hypervisor_version, last_error \
                     FROM host_observations WHERE host_id = ?",
                    [host_id],
                    scan_observation,
                )
                .optional()?)
        })
        .await
    }
}

fn scan_observation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Observation> {
    let contact: Option<String> = row.get(1)?;
    Ok(Observation {
        health: row.get(0)?,
        last_contact_at: contact.as_deref().map(|t| parse_time(1, t)).transpose()?,
        accepted_epoch: row.get(2)?,
        arch: row.get(3)?,
        cpu_count: get_opt_u64(row, 4)?,
        memory_total_mib: get_opt_u64(row, 5)?,
        storage_total_gib: get_opt_u64(row, 6)?,
        storage_available_gib: get_opt_u64(row, 7)?,
        hypervisor_version: row.get(8)?,
        last_error: row.get(9)?,
    })
}

#[cfg(test)]
mod verdict_tests {
    use super::*;

    #[test]
    fn an_answer_is_judged_against_the_machine_the_row_records() {
        let cases = [
            (
                None,
                None,
                None,
                Verdict::Unreachable,
                HostHealth::Unreachable,
            ),
            (
                Some("a"),
                None,
                None,
                Verdict::Unreachable,
                HostHealth::Unreachable,
            ),
            (
                None,
                Some("a"),
                None,
                Verdict::Learn("a".into()),
                HostHealth::Ok,
            ),
            (
                Some("a"),
                Some("a"),
                None,
                Verdict::Confirmed,
                HostHealth::Ok,
            ),
            (
                Some("a"),
                Some("b"),
                None,
                Verdict::Mismatch(None),
                HostHealth::Mismatched,
            ),
        ];
        for (known, reported, claimed_by, verdict, health) in cases {
            let got = Verdict::judge(known, reported, claimed_by);
            assert_eq!(got, verdict, "{known:?} {reported:?}");
            assert_eq!(got.health(), health);
        }
    }

    fn claim(name: &str, has_endpoint: bool, entry_is_empty: bool) -> Claim {
        Claim {
            id: HostId(1),
            name: name.into(),
            has_endpoint,
            entry_is_empty,
        }
    }

    #[test]
    fn the_controllers_own_row_is_adopted_only_by_an_empty_entry() {
        let cases = [
            (claim("alpha", false, true), true),
            (claim("alpha", false, false), false),
            (claim("alpha", true, true), false),
        ];
        for (claim, adopted) in cases {
            let got = Verdict::judge(None, Some("a"), Some(&claim));
            if adopted {
                assert_eq!(got, Verdict::Adopt("a".into()));
                assert_eq!(got.health(), HostHealth::Ok);
            } else {
                assert!(matches!(got, Verdict::Mismatch(Some(_))), "{got:?}");
            }
        }
    }

    #[test]
    fn a_machine_another_row_already_holds_is_a_mismatch_with_a_reason() {
        let claim = claim("bravo", true, true);
        let got = Verdict::judge(None, Some("a"), Some(&claim));
        assert_eq!(got.health(), HostHealth::Mismatched);
        let Verdict::Mismatch(Some(reason)) = got else {
            panic!("no reason");
        };
        assert!(reason.contains("bravo"), "{reason}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::new_test_store;

    const BRAVO: &str = "167eeb6836c44115aa084e7780e4328c";
    const ALPHA: &str = "ebb80f403ef641deaa486417f2b6992a";

    fn seen(machine_id: &str) -> HostSeen {
        HostSeen {
            machine_id: Some(machine_id.to_string()),
            accepted_epoch: 3,
            arch: Some(Arch::Aarch64),
            cpu_count: Some(8),
            memory_total_mib: Some(7549),
            storage_total_gib: Some(164),
            storage_available_gib: Some(153),
            hypervisor_version: Some("libvirt local RPC".into()),
            error: None,
        }
    }

    #[tokio::test]
    async fn the_first_answer_from_an_endpoint_supplies_the_machine() {
        // The operator writes a name and an endpoint. Only the machine
        // itself can say which machine it is (SPEC 15.1).
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        assert_eq!(runner.machine_id, None);

        let health = store.observe_host(runner.id, seen(BRAVO)).await.unwrap();
        assert_eq!(health, HostHealth::Ok);
        assert_eq!(
            store.host(runner.id).await.unwrap().machine_id.as_deref(),
            Some(BRAVO)
        );

        let observed = store.host_observation(runner.id).await.unwrap().unwrap();
        assert_eq!(observed.accepted_epoch, 3);
        assert_eq!(observed.memory_total_mib, Some(7549));
        assert!(observed.last_contact_at.is_some());
        assert!(observed.health.placeable());
    }

    #[tokio::test]
    async fn an_endpoint_that_answers_as_another_machine_is_not_placeable() {
        // The endpoint was repointed, or two rows share one address. The
        // row keeps the machine it knew, so nothing lands on the wrong
        // machine (SPEC 15.7).
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.observe_host(runner.id, seen(BRAVO)).await.unwrap();

        let health = store.observe_host(runner.id, seen(ALPHA)).await.unwrap();
        assert_eq!(health, HostHealth::Mismatched);
        assert!(!health.placeable());
        assert_eq!(
            store.host(runner.id).await.unwrap().machine_id.as_deref(),
            Some(BRAVO),
            "the row kept the machine it already knew"
        );
    }

    #[tokio::test]
    async fn a_failed_call_keeps_what_the_runner_last_reported() {
        // An unreachable runner is not an empty runner. The operator
        // needs its last known size and when it was last well.
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.observe_host(runner.id, seen(BRAVO)).await.unwrap();
        let well = store.host_observation(runner.id).await.unwrap().unwrap();

        let health = store
            .observe_host(
                runner.id,
                HostSeen {
                    error: Some("connection refused".into()),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(health, HostHealth::Unreachable);

        let after = store.host_observation(runner.id).await.unwrap().unwrap();
        assert_eq!(
            after.memory_total_mib,
            Some(7549),
            "its size is still known"
        );
        assert_eq!(
            after.last_contact_at, well.last_contact_at,
            "when it was last well"
        );
        assert_eq!(after.last_error.as_deref(), Some("connection refused"));
        assert!(!after.health.placeable());
        assert_eq!(
            after.accepted_epoch, well.accepted_epoch,
            "the last known epoch is not reset to 0"
        );
        assert_eq!(well.accepted_epoch, 3);
    }

    #[tokio::test]
    async fn two_rows_for_one_machine_record_a_mismatch_instead_of_an_error() {
        let store = new_test_store().await;
        let first = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        let second = store
            .register_runner("bravo-copy", "http://192.0.2.98:10443", "192.0.2.98")
            .await
            .unwrap();
        store.observe_host(first.id, seen(BRAVO)).await.unwrap();

        let health = store.observe_host(second.id, seen(BRAVO)).await.unwrap();
        assert_eq!(health, HostHealth::Mismatched);
        let observation = store.host_observation(second.id).await.unwrap().unwrap();
        assert_eq!(observation.health, HostHealth::Mismatched);
        let text = observation.last_error.unwrap();
        assert!(text.contains("bravo"), "{text}");
        assert_eq!(store.host(second.id).await.unwrap().machine_id, None);
    }

    #[tokio::test]
    async fn a_mismatched_answer_does_not_write_the_wrong_machines_figures() {
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "http://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        store.observe_host(runner.id, seen(BRAVO)).await.unwrap();

        let other = HostSeen {
            memory_total_mib: Some(1),
            cpu_count: Some(1),
            ..seen(ALPHA)
        };
        let health = store.observe_host(runner.id, other).await.unwrap();
        assert_eq!(health, HostHealth::Mismatched);
        let after = store.host_observation(runner.id).await.unwrap().unwrap();
        assert_eq!(after.memory_total_mib, Some(7549));
        assert_eq!(after.cpu_count, Some(8));
    }
}
