use std::ops::Deref;
use std::sync::{Arc, Mutex};

use std::net::Ipv4Addr;

use bento_types::{
    Arch, Checksum, DesiredState, Host, Image, ImageSource, ImageVersion, Instance, InstanceId,
    Ipv4Prefix, MacAddr, State, User, Visibility,
};
use rusqlite::Connection;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

use crate::{SCHEMA_SQL, Store};

#[derive(Clone)]
pub(crate) struct FakeClock(Arc<Mutex<OffsetDateTime>>);

impl FakeClock {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(datetime!(2026-01-01 0:00 UTC))))
    }

    pub(crate) fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap()
    }

    pub(crate) fn advance(&self, duration: Duration) {
        let mut value = self.0.lock().unwrap();
        *value += duration;
    }
}

pub(crate) struct TestStore {
    pub(crate) store: Store,
    _directory: tempfile::TempDir,
}

impl Deref for TestStore {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

pub(crate) async fn new_test_store() -> TestStore {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("bento.db"))
        .await
        .unwrap();
    TestStore {
        store,
        _directory: directory,
    }
}

pub(crate) async fn new_test_store_with_clock(clock: FakeClock) -> TestStore {
    let directory = tempfile::tempdir().unwrap();
    let clock_for_store = clock.clone();
    let store = Store::open_with_clock(directory.path().join("bento.db"), move || {
        clock_for_store.now()
    })
    .await
    .unwrap();
    TestStore {
        store,
        _directory: directory,
    }
}

pub(crate) fn test_range() -> Ipv4Prefix {
    Ipv4Prefix {
        addr: "10.100.0.0".parse().unwrap(),
        bits: 16,
    }
}

pub(crate) async fn seed_store(store: &Store) -> (User, Host) {
    let user = store
        .register_user("alice", "alice@example.org", None, test_range())
        .await
        .unwrap();
    let host = store
        .ensure_host(
            "00000000000000000000000000000001",
            "host1",
            "qemu:///system",
        )
        .await
        .unwrap();
    store
        .sync_allowlist(vec![Image {
            name: "debian-13".into(),
            sources: vec![ImageSource {
                arch: Arch::X86_64,
                url: "https://example.org/d13.qcow2".into(),
                pinned: None,
            }],
        }])
        .await
        .unwrap();
    store
        .record_host_image(host.id, test_version(), true)
        .await
        .unwrap();
    (user, host)
}

/// The version `seed_store` gives its machine and `test_instance` uses.
pub(crate) fn test_version() -> ImageVersion {
    ImageVersion {
        checksum: Checksum::filled(0xaa),
        image_name: "debian-13".into(),
        arch: Arch::X86_64,
        size: 1,
        virtual_size: Some(10 << 30),
        fetched_at: datetime!(2026-01-01 0:00 UTC),
    }
}

pub(crate) fn test_instance(number: usize, name: &str, owner: &User, host: &Host) -> Instance {
    Instance {
        uuid: InstanceId::from_u128(number as u128),
        name: name.into(),
        owner_id: owner.id,
        host_id: host.id,
        image_name: "debian-13".into(),
        base_checksum: Checksum::filled(0xaa),
        arch: Arch::X86_64,
        state: State::Stopped,
        desired_state: DesiredState::Running,
        address: Ipv4Addr::new(10, 100, 0, u8::try_from(number + 2).unwrap()),
        mac: MacAddr::from_octets([0x52, 0x54, 0, 0, 0, u8::try_from(number + 1).unwrap()]),
        vcpu: 1,
        memory_mib: 512,
        disk_gib: 10,
        nested: false,
        ksm: true,
        http_port: 80,
        visibility: Visibility::Off,
        created_at: OffsetDateTime::UNIX_EPOCH,
        last_seen_at: None,
        slot: None,
    }
}

fn open_test_db() -> (tempfile::TempDir, Connection) {
    let directory = tempfile::tempdir().unwrap();
    let connection = Connection::open(directory.path().join("test.db")).unwrap();
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    connection
        .busy_timeout(std::time::Duration::from_millis(5000))
        .unwrap();
    (directory, connection)
}

fn seed(connection: &Connection) {
    connection
        .execute_batch(
            "INSERT INTO users (id, name, email, subnet, created_at) \
             VALUES (1, 'alice', 'alice@example.org', '10.100.1.0/24', \
                     '2026-01-01T00:00:00Z'); \
             INSERT INTO hosts (id, name, libvirt_uri, created_at) \
             VALUES (1, 'host1', 'qemu:///system', '2026-01-01T00:00:00Z'); \
             INSERT INTO images (name, url) \
             VALUES ('debian-13', 'https://example.org/d13.qcow2'); \
             INSERT INTO image_versions (checksum, image_name, path, size, fetched_at) \
             VALUES ('sha256-aa', 'debian-13', \
                     '/var/lib/bento/images/sha256-aa.qcow2', 1, \
                     '2026-01-01T00:00:00Z');",
        )
        .unwrap();
}

#[tokio::test]
async fn schema_executes() {
    let (_directory, connection) = open_test_db();
    connection.execute_batch(SCHEMA_SQL).unwrap();

    for table in [
        "users",
        "ssh_keys",
        "hosts",
        "images",
        "image_versions",
        "instances",
        "shares",
        "released_names",
        "tokens",
    ] {
        let found: String = connection
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, table);
    }
    for index in ["idx_ssh_keys_fingerprint", "idx_instances_name"] {
        let found: String = connection
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?",
                [index],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, index);
    }
    connection.execute_batch(SCHEMA_SQL).unwrap();
}

#[tokio::test]
async fn instance_name_unique() {
    let (_directory, connection) = open_test_db();
    connection.execute_batch(SCHEMA_SQL).unwrap();
    seed(&connection);
    let insert = |uuid: &str, name: &str, address: &str, mac: &str| {
        connection.execute(
            "INSERT INTO instances \
             (uuid, name, owner_id, host_id, image_name, base_checksum, \
              address, mac, vcpu, memory, disk, created_at) \
             VALUES (?, ?, 1, 1, 'debian-13', 'sha256-aa', ?, ?, 1, 512, 10, \
                     '2026-01-01T00:00:00Z')",
            rusqlite::params![uuid, name, address, mac],
        )
    };
    insert(
        &InstanceId::from_u128(1).to_string(),
        "web",
        "10.100.1.2",
        "52:54:00:00:00:01",
    )
    .unwrap();
    assert!(
        insert(
            &InstanceId::from_u128(2).to_string(),
            "web",
            "10.100.1.3",
            "52:54:00:00:00:02"
        )
        .is_err()
    );
    assert!(
        insert(
            &InstanceId::from_u128(1).to_string(),
            "other",
            "10.100.1.4",
            "52:54:00:00:00:03"
        )
        .is_err()
    );
}

#[tokio::test]
async fn shares_cascade_on_instance_delete() {
    let (_directory, connection) = open_test_db();
    connection.execute_batch(SCHEMA_SQL).unwrap();
    seed(&connection);
    connection
        .execute_batch(
            "INSERT INTO instances \
             (uuid, name, owner_id, host_id, image_name, base_checksum, address, mac, \
              vcpu, memory, disk, created_at) \
             VALUES ('uuid-1', 'web', 1, 1, 'debian-13', 'sha256-aa', \
                     '10.100.1.2', '52:54:00:00:00:01', 1, 512, 10, \
                     '2026-01-01T00:00:00Z'); \
             INSERT INTO users (id, name, email, subnet, created_at) \
             VALUES (2, 'bob', 'bob@example.org', '10.100.2.0/24', \
                     '2026-01-01T00:00:00Z'); \
             INSERT INTO shares (instance_uuid, user_id, created_at) \
             VALUES ('uuid-1', 2, '2026-01-01T00:00:00Z'); \
             DELETE FROM instances WHERE uuid = 'uuid-1';",
        )
        .unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM shares", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_read_only_store_reads_a_live_database_and_writes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bento.db");

    // A reader must not create the database: a wrong path has to say so
    // rather than answer for an empty deployment.
    assert!(Store::open_read_only(&path).await.is_err());

    let writer = Store::open(&path).await.unwrap();
    writer
        .register_runner("runner-a", "http://10.0.0.21:10443", "10.0.0.21")
        .await
        .unwrap();

    let reader = Store::open_read_only(&path).await.unwrap();
    let hosts = reader.hosts().await.unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].name, "runner-a");
    assert_eq!(reader.deployment().await.unwrap().runner_prefix, 24);

    // Every write is refused, so the reader cannot disturb the control
    // plane that owns the file.
    assert!(
        reader
            .register_runner("runner-b", "http://10.0.0.22:10443", "10.0.0.22")
            .await
            .is_err()
    );
    assert_eq!(writer.hosts().await.unwrap().len(), 1);
}

#[test]
fn a_value_too_large_for_sqlite_is_not_written() {
    assert_eq!(crate::to_sql_int(512).unwrap(), 512);
    assert!(crate::to_sql_int(u64::MAX).is_err());
    assert!(crate::from_sql_int(0, -1).is_err());
}

#[tokio::test]
async fn a_negative_stored_size_is_a_store_error_not_a_wrapped_number() {
    let store = new_test_store().await;
    let (user, host) = seed_store(&store).await;
    let instance = test_instance(1, "web", &user, &host);
    store
        .create_instance(
            instance.clone(),
            std::time::Duration::ZERO,
            bento_types::Capacity::unbounded(),
        )
        .await
        .unwrap();
    store
        .with_conn(|conn| {
            conn.execute("UPDATE instances SET memory = -1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let error = store.instance(instance.uuid).await.unwrap_err();
    assert!(matches!(error, crate::Error::Sqlite(_)), "{error}");
}
