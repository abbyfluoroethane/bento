use bento_types::{Host, HostId};
use rusqlite::{OptionalExtension, params};

use crate::{Error, Result, Store, format_time, parse_time};

/// Every column of `hosts`, in the order [`scan_host`] reads.
pub(crate) const HOST_COLUMNS: &str = "id, machine_id, name, libvirt_uri, endpoint, underlay, \
     enabled, placement, created_at";

impl Store {
    /// Inserts the controller machine's own host row if absent and returns
    /// it (SPEC 16.1).
    ///
    /// The machine id is the key and the name a label, so a renamed machine
    /// keeps its row and instances. A deployment with no slot yet gives this
    /// machine slot 0 (SPEC 9.1).
    pub async fn ensure_host(
        &self,
        machine_id: impl Into<String>,
        name: impl Into<String>,
        libvirt_uri: impl Into<String>,
    ) -> Result<Host> {
        let machine_id = machine_id.into();
        let name = name.into();
        let libvirt_uri = libvirt_uri.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let known = tx.execute(
                "UPDATE hosts SET name = ?, libvirt_uri = ? WHERE machine_id = ?",
                params![name, libvirt_uri, machine_id],
            )?;
            if known == 0 {
                // A database from before machine ids carries one host row
                // that no machine has claimed. That row is this machine, and
                // claiming it keeps its instances. A configured runner also
                // has no machine id until it reports one (SPEC 15.7), so
                // only the one row with no endpoint qualifies.
                let unclaimed: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM hosts WHERE machine_id IS NULL AND endpoint IS NULL AND \
                         (SELECT COUNT(*) FROM hosts WHERE endpoint IS NULL) = 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?;
                match unclaimed {
                    Some(id) => tx.execute(
                        "UPDATE hosts SET machine_id = ?, name = ?, libvirt_uri = ? WHERE id = ?",
                        params![machine_id, name, libvirt_uri, id],
                    )?,
                    None => tx.execute(
                        "INSERT INTO hosts (machine_id, name, libvirt_uri, created_at) \
                         VALUES (?, ?, ?, ?)",
                        params![machine_id, name, libvirt_uri, format_time(clock.now())?],
                    )?,
                };
            }
            let host: Host = tx.query_row(
                &format!("SELECT {} FROM hosts WHERE machine_id = ?", HOST_COLUMNS),
                [&machine_id],
                scan_host,
            )?;

            crate::slots::seed_first_slot(tx, host.id)?;
            Ok(host)
        })
        .await
    }

    /// Every host, oldest first.
    pub async fn hosts(&self) -> Result<Vec<Host>> {
        self.with_conn(|conn| {
            let mut statement =
                conn.prepare(&format!("SELECT {HOST_COLUMNS} FROM hosts ORDER BY id"))?;
            let rows = statement.query_map([], scan_host)?;
            Ok(rows.collect::<rusqlite::Result<Vec<Host>>>()?)
        })
        .await
    }

    /// Records a runner named in the configuration (SPEC 4.3).
    ///
    /// The row exists before the machine is reachable, so it has no machine
    /// id yet. The runner reports one, and from then on the machine id is
    /// the identity and this name is a label (SPEC 15.7).
    ///
    /// An entry for the controller's own machine under a name other than its
    /// hostname is adopted into the controller's row on first contact
    /// (SPEC 3.4). That row then holds the endpoint and keeps its own name,
    /// so a row found by endpoint is the entry's row and only its underlay
    /// refreshes. This keeps a restart from recreating the empty entry.
    pub async fn register_runner(
        &self,
        name: impl Into<String>,
        endpoint: impl Into<String>,
        underlay: impl Into<String>,
    ) -> Result<Host> {
        let name = name.into();
        let endpoint = endpoint.into();
        let underlay = underlay.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let adopted: Option<i64> = tx
                .query_row(
                    "SELECT id FROM hosts WHERE endpoint = ?",
                    [&endpoint],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = adopted {
                tx.execute(
                    "UPDATE hosts SET underlay = ? WHERE id = ?",
                    params![underlay, id],
                )?;
                return Ok(tx.query_row(
                    &format!("SELECT {HOST_COLUMNS} FROM hosts WHERE id = ?"),
                    [id],
                    scan_host,
                )?);
            }
            tx.execute(
                "INSERT INTO hosts (name, libvirt_uri, endpoint, underlay, created_at) \
                 VALUES (?, '', ?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET endpoint = excluded.endpoint, \
                   underlay = excluded.underlay",
                params![name, endpoint, underlay, format_time(clock.now())?],
            )?;
            Ok(tx.query_row(
                &format!("SELECT {HOST_COLUMNS} FROM hosts WHERE name = ?"),
                [&name],
                scan_host,
            )?)
        })
        .await
    }

    /// Returns one host by id.
    pub async fn host(&self, id: HostId) -> Result<Host> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {HOST_COLUMNS} FROM hosts WHERE id = ?"),
                [id],
                scan_host,
            )
            .optional()?
            .ok_or(Error::NotFound)
        })
        .await
    }
}

pub(crate) fn scan_host(row: &rusqlite::Row<'_>) -> rusqlite::Result<Host> {
    let placement: String = row.get(7)?;
    let created: String = row.get(8)?;
    Ok(Host {
        id: row.get(0)?,
        machine_id: row.get(1)?,
        name: row.get(2)?,
        libvirt_uri: row.get(3)?,
        endpoint: row.get(4)?,
        underlay: row.get(5)?,
        enabled: row.get(6)?,
        placement: crate::instances::parse_enum(7, &placement)?,
        created_at: parse_time(8, &created)?,
    })
}

#[cfg(test)]
mod tests {
    use crate::tests::new_test_store;
    use bento_types::HostId;

    const ALPHA: &str = "ebb80f403ef641deaa486417f2b6992a";
    const BRAVO: &str = "167eeb6836c44115aa084e7780e4328c";

    #[tokio::test]
    async fn ensure_host_idempotent() {
        let store = new_test_store().await;
        let first = store
            .ensure_host(ALPHA, "host1", "qemu:///system")
            .await
            .unwrap();
        let second = store
            .ensure_host(ALPHA, "host1", "qemu+ssh://root@host1/system")
            .await
            .unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(second.libvirt_uri, "qemu+ssh://root@host1/system");
    }

    #[tokio::test]
    async fn a_renamed_machine_keeps_its_row() {
        // The bug this replaced: the transient kernel hostname drifted,
        // and every drift minted a second row for the one machine.
        let store = new_test_store().await;
        let before = store
            .ensure_host(ALPHA, "localhost.localdomain", "qemu:///system")
            .await
            .unwrap();
        let after = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.name, "alpha");
    }

    #[tokio::test]
    async fn a_configured_runner_row_is_not_claimed_as_the_controller() {
        // `bentod sync-images` can register the runner before the first
        // `serve` calls `ensure_host`.
        let store = new_test_store().await;
        let runner = store
            .register_runner("bravo", "https://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        let own = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        assert_ne!(own.id, runner.id, "the controller took the runner's row");
        let after = store.host(runner.id).await.unwrap();
        assert_eq!(after.machine_id, None);
        assert_eq!(after.name, "bravo");
        assert_eq!(after.endpoint.as_deref(), Some("https://192.0.2.97:10443"));
    }

    #[tokio::test]
    async fn a_second_machine_gets_its_own_row() {
        let store = new_test_store().await;
        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu+ssh://root@bravo/system")
            .await
            .unwrap();
        assert_ne!(bravo.id, alpha.id);
        assert_eq!(store.host(alpha.id).await.unwrap().name, "alpha");
    }

    #[tokio::test]
    async fn the_first_machine_claims_the_row_a_version_one_database_left() {
        let store = new_test_store().await;
        let id = store
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO hosts (name, libvirt_uri, created_at) VALUES (?, ?, ?)",
                    rusqlite::params!["linux", "qemu:///system", "1970-01-01T00:00:00Z"],
                )?;
                Ok(HostId(tx.last_insert_rowid()))
            })
            .await
            .unwrap();
        let claimed = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        assert_eq!(claimed.id, id, "a new row would strand the instances");
        assert_eq!(claimed.machine_id.as_deref(), Some(ALPHA));

        // Only the first machine claims it. The next one is its own host.
        let bravo = store
            .ensure_host(BRAVO, "bravo", "qemu:///system")
            .await
            .unwrap();
        assert_ne!(bravo.id, id);
    }

    #[tokio::test]
    async fn a_machine_never_claims_the_row_of_another_machine() {
        // A configured runner has a row and no machine id until it reports
        // one (SPEC 15.7). The controller makes its own row and does not
        // take the runner's.
        let store = new_test_store().await;
        store
            .ensure_host(BRAVO, "bravo", "qemu+ssh://root@bravo/system")
            .await
            .unwrap();
        let pending = store
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO hosts (name, libvirt_uri, created_at) VALUES (?, ?, ?)",
                    rusqlite::params!["runner-b", "qemu:///system", "1970-01-01T00:00:00Z"],
                )?;
                Ok(HostId(tx.last_insert_rowid()))
            })
            .await
            .unwrap();

        let alpha = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        assert_ne!(alpha.id, pending, "alpha took the row of runner-b");
        assert_eq!(
            store.host(pending).await.unwrap().machine_id,
            None,
            "the pending runner has not reported its machine yet"
        );
    }

    #[tokio::test]
    async fn a_restart_finds_the_row_an_entry_was_adopted_into() {
        let store = new_test_store().await;
        let own = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let entry = store
            .register_runner("ctl", "https://192.0.2.96:10443", "192.0.2.96")
            .await
            .unwrap();
        store.observe_host(entry.id, seen(ALPHA)).await.unwrap();
        let again = store
            .register_runner("ctl", "https://192.0.2.96:10443", "192.0.2.99")
            .await
            .unwrap();
        assert_eq!(again.id, own.id);
        assert_eq!(again.name, "alpha");
        assert_eq!(again.underlay.as_deref(), Some("192.0.2.99"));
        assert_eq!(store.hosts().await.unwrap().len(), 1);
    }

    fn seen(machine_id: &str) -> crate::HostSeen {
        crate::HostSeen {
            machine_id: Some(machine_id.into()),
            ..crate::HostSeen::default()
        }
    }

    #[tokio::test]
    async fn an_entry_for_the_controller_machine_is_adopted_into_its_row() {
        let store = new_test_store().await;
        let own = store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let entry = store
            .register_runner("ctl", "https://192.0.2.96:10443", "192.0.2.96")
            .await
            .unwrap();
        let health = store.observe_host(entry.id, seen(ALPHA)).await.unwrap();
        assert_eq!(health, bento_types::HostHealth::Ok);

        let hosts = store.hosts().await.unwrap();
        assert_eq!(hosts.len(), 1, "{hosts:?}");
        let adopted = &hosts[0];
        assert_eq!(adopted.id, own.id);
        assert_eq!(adopted.name, "alpha");
        assert_eq!(adopted.machine_id.as_deref(), Some(ALPHA));
        assert_eq!(
            adopted.endpoint.as_deref(),
            Some("https://192.0.2.96:10443")
        );
        assert_eq!(adopted.underlay.as_deref(), Some("192.0.2.96"));
        let observed = store.host_observation(own.id).await.unwrap().unwrap();
        assert_eq!(observed.health, bento_types::HostHealth::Ok);
        assert!(matches!(
            store.host(entry.id).await,
            Err(crate::Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn an_entry_is_not_adopted_into_a_row_that_has_an_endpoint() {
        let store = new_test_store().await;
        store
            .register_runner("bravo", "https://192.0.2.97:10443", "192.0.2.97")
            .await
            .unwrap();
        let bravo = store.hosts().await.unwrap()[0].id;
        store.observe_host(bravo, seen(BRAVO)).await.unwrap();
        let copy = store
            .register_runner("bravo-copy", "https://192.0.2.98:10443", "192.0.2.98")
            .await
            .unwrap();
        let health = store.observe_host(copy.id, seen(BRAVO)).await.unwrap();
        assert_eq!(health, bento_types::HostHealth::Mismatched);
        assert_eq!(store.hosts().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_entry_that_holds_a_slot_is_not_adopted() {
        let store = new_test_store().await;
        store
            .ensure_host(ALPHA, "alpha", "qemu:///system")
            .await
            .unwrap();
        let entry = store
            .register_runner("ctl", "https://192.0.2.96:10443", "192.0.2.96")
            .await
            .unwrap();
        store
            .with_tx(move |tx| {
                tx.execute(
                    "INSERT INTO runner_slots (slot, owner_host_id) VALUES (7, ?)",
                    [entry.id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let health = store.observe_host(entry.id, seen(ALPHA)).await.unwrap();
        assert_eq!(health, bento_types::HostHealth::Mismatched);
        assert_eq!(store.hosts().await.unwrap().len(), 2);
    }
}
