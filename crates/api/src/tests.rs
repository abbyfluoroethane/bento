use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, Method};
use bento_types::{
    Access, Arch, ArchStatus, Checksum, DesiredState, HostId, Image, ImageHolder, ImageStatus,
    MacAddr, State as InstanceState, UserId,
};
use tower::ServiceExt;

use super::*;

#[derive(Default)]
pub(crate) struct FakeData {
    pub(crate) users: HashMap<UserId, User>,
    pub(crate) instances: HashMap<InstanceId, Instance>,
    pub(crate) shares: HashMap<InstanceId, Vec<Share>>,
    pub(crate) everyone: HashMap<InstanceId, Access>,
    pub(crate) keys: HashMap<UserId, Vec<SshKey>>,
    pub(crate) images: Vec<Image>,
    pub(crate) statuses: Vec<ImageStatus>,
    pub(crate) fleet_arches: Vec<Arch>,
    pub(crate) next_key_id: i64,
}

pub(crate) struct FakeStore {
    pub(crate) data: Mutex<FakeData>,
    dump_bytes: Vec<u8>,
}

impl Default for FakeStore {
    fn default() -> Self {
        Self {
            data: Mutex::new(FakeData {
                fleet_arches: vec![Arch::X86_64],
                ..FakeData::default()
            }),
            dump_bytes: b"SQLite format 3\0fake".to_vec(),
        }
    }
}

/// A stable instance id derived from a short name, so a test can write the
/// name where a UUID is due.
pub(crate) fn test_uuid(name: &str) -> InstanceId {
    InstanceId::from_u128(
        name.bytes()
            .fold(1u128, |id, byte| id * 257 + u128::from(byte)),
    )
}

/// The level shares give a user: the higher of the user's own share and
/// the share with everyone.
fn level_in(data: &FakeData, uuid: InstanceId, user_id: UserId) -> Option<Access> {
    let own = data
        .shares
        .get(&uuid)
        .and_then(|shares| shares.iter().find(|share| share.user_id == user_id))
        .map(|share| share.level);
    own.max(data.everyone.get(&uuid).copied())
}

fn not_found_error() -> BackendError {
    BackendError::from(StoreError::NotFound)
}

#[async_trait]
impl Store for FakeStore {
    async fn user_by_id(&self, id: UserId) -> Result<User, BackendError> {
        self.data
            .lock()
            .unwrap()
            .users
            .get(&id)
            .cloned()
            .ok_or_else(not_found_error)
    }

    async fn user_by_name(&self, name: &str) -> Result<User, BackendError> {
        self.data
            .lock()
            .unwrap()
            .users
            .values()
            .find(|user| user.name == name)
            .cloned()
            .ok_or_else(not_found_error)
    }

    async fn users(&self) -> Result<Vec<User>, BackendError> {
        let mut users: Vec<User> = self.data.lock().unwrap().users.values().cloned().collect();
        users.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(users)
    }

    async fn usage_for(&self, user_id: UserId) -> Result<Usage, BackendError> {
        let data = self.data.lock().unwrap();
        let mut usage = Usage::default();
        for instance in data
            .instances
            .values()
            .filter(|instance| instance.owner_id == user_id)
        {
            usage.instances += 1;
            usage.vcpu += u64::from(instance.vcpu);
            usage.memory_mib += instance.memory_mib;
            usage.disk_gib += instance.disk_gib;
        }
        Ok(usage)
    }

    async fn host_name(&self, id: HostId) -> Result<String, BackendError> {
        // The names the placeholder and the second test machine report.
        match id {
            HostId(1) => Ok("runner.example.org".to_string()),
            HostId(2) => Ok("runner-b.example.org".to_string()),
            _ => Err(not_found_error()),
        }
    }

    async fn instance(&self, uuid: InstanceId) -> Result<Instance, BackendError> {
        self.data
            .lock()
            .unwrap()
            .instances
            .get(&uuid)
            .cloned()
            .ok_or_else(not_found_error)
    }

    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BackendError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .instances
            .values()
            .filter(|instance| instance.owner_id == owner_id)
            .cloned()
            .collect())
    }

    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, BackendError> {
        // As the store does: connect and above, through the user's own
        // share or the share with everyone, and never the user's own.
        let data = self.data.lock().unwrap();
        Ok(data
            .instances
            .values()
            .filter(|instance| instance.owner_id != user_id)
            .filter(|instance| {
                level_in(&data, instance.uuid, user_id).is_some_and(|l| l >= Access::Connect)
            })
            .cloned()
            .collect())
    }

    async fn instances(&self) -> Result<Vec<Instance>, BackendError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .instances
            .values()
            .cloned()
            .collect())
    }

    async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>, BackendError> {
        Ok(level_in(&self.data.lock().unwrap(), instance_uuid, user_id))
    }

    async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<(), BackendError> {
        let mut data = self.data.lock().unwrap();
        let shares = data.shares.entry(instance_uuid).or_default();
        match shares.iter_mut().find(|share| share.user_id == user_id) {
            Some(share) => share.level = level,
            None => shares.push(Share {
                instance_uuid,
                user_id,
                level,
                created_at: OffsetDateTime::UNIX_EPOCH,
            }),
        }
        Ok(())
    }

    async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<(), BackendError> {
        let mut data = self.data.lock().unwrap();
        match level {
            Some(level) => data.everyone.insert(instance_uuid, level),
            None => data.everyone.remove(&instance_uuid),
        };
        Ok(())
    }

    async fn everyone_share(
        &self,
        instance_uuid: InstanceId,
    ) -> Result<Option<Access>, BackendError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .everyone
            .get(&instance_uuid)
            .copied())
    }

    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), BackendError> {
        let mut data = self.data.lock().unwrap();
        let Some(shares) = data.shares.get_mut(&instance_uuid) else {
            return Err(not_found_error());
        };
        let old_len = shares.len();
        shares.retain(|share| share.user_id != user_id);
        if shares.len() == old_len {
            return Err(not_found_error());
        }
        Ok(())
    }

    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, BackendError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .shares
            .get(&instance_uuid)
            .cloned()
            .unwrap_or_default())
    }

    async fn images(&self) -> Result<Vec<Image>, BackendError> {
        Ok(self.data.lock().unwrap().images.clone())
    }

    async fn image_status(&self) -> Result<Vec<ImageStatus>, BackendError> {
        Ok(self.data.lock().unwrap().statuses.clone())
    }

    async fn fleet_arches(&self) -> Result<Vec<Arch>, BackendError> {
        Ok(self.data.lock().unwrap().fleet_arches.clone())
    }

    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BackendError> {
        let mut data = self.data.lock().unwrap();
        // Like the store: a fingerprint is registered once.
        if data
            .keys
            .values()
            .flatten()
            .any(|key| key.fingerprint == fingerprint)
        {
            return Err(BackendError::from(StoreError::SshKeyTaken));
        }
        data.next_key_id += 1;
        let id = data.next_key_id;
        data.keys.entry(user_id).or_default().push(SshKey {
            id,
            user_id,
            public_key: public_key.to_string(),
            fingerprint: fingerprint.to_string(),
            comment: comment.to_string(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        });
        Ok(id)
    }

    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, BackendError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .keys
            .get(&user_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), BackendError> {
        let mut data = self.data.lock().unwrap();
        let keys = data.keys.entry(user_id).or_default();
        let old_len = keys.len();
        keys.retain(|key| key.id != key_id);
        if keys.len() == old_len {
            return Err(not_found_error());
        }
        Ok(())
    }

    async fn dump_db(&self, destination: &std::path::Path) -> Result<(), BackendError> {
        std::fs::write(destination, &self.dump_bytes).map_err(BackendError::other)
    }
}

#[derive(Clone)]
pub(crate) enum Failure {
    Capacity,
    NoPlacement,
    Cooldown,
    NameTaken,
    Teapot,
}

pub(crate) struct FakeLifecycle {
    store: Arc<FakeStore>,
    pub(crate) calls: Mutex<Vec<String>>,
    /// The architecture each create asked for.
    pub(crate) created_arches: Mutex<Vec<Option<Arch>>>,
    pub(crate) failure: Mutex<Option<Failure>>,
}

impl FakeLifecycle {
    fn new(store: Arc<FakeStore>) -> Self {
        Self {
            store,
            calls: Mutex::new(Vec::new()),
            created_arches: Mutex::new(Vec::new()),
            failure: Mutex::new(None),
        }
    }

    /// A power action moves the row as the real lifecycle does, so a page
    /// that stops an instance, changes it, and starts it again sees each
    /// state.
    fn set_state(&self, uuid: InstanceId, state: InstanceState, desired: DesiredState) {
        if let Some(row) = self.store.data.lock().unwrap().instances.get_mut(&uuid) {
            row.state = state;
            row.desired_state = desired;
        }
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn error(&self) -> Option<BackendError> {
        match self.failure.lock().unwrap().clone()? {
            Failure::NoPlacement => Some(BackendError::from(StoreError::NoPlacement {
                reasons: "runner-a.example.org: has 0 MiB left; runner-b.example.org: last seen unreachable".into(),
            })),
            Failure::Capacity => Some(BackendError::from(StoreError::Capacity {
                resource: "memory".to_string(),
                used: 6144,
                requested: 4096,
                limit: 8192,
            })),
            Failure::Cooldown => Some(BackendError::from(StoreError::NameCooldown {
                name: "api".to_string(),
                remaining: Duration::from_secs(3 * 3600),
            })),
            Failure::NameTaken => Some(BackendError::from(StoreError::NameTaken)),
            Failure::Teapot => Some(BackendError::from(StatusError::new(
                StatusCode::IM_A_TEAPOT,
                "short and stout",
            ))),
        }
    }
}

#[async_trait]
impl Lifecycle for FakeLifecycle {
    async fn create(&self, owner: User, spec: CreateSpec) -> Result<Instance, BackendError> {
        self.record(format!("create {}", spec.name));
        self.created_arches.lock().unwrap().push(spec.arch);
        if let Some(error) = self.error() {
            return Err(error);
        }
        let instance = Instance {
            uuid: test_uuid(&spec.name),
            name: spec.name,
            owner_id: owner.id,
            host_id: HostId(1),
            image_name: spec.image,
            arch: spec.arch.unwrap_or(Arch::X86_64),
            base_checksum: Checksum::filled(0xaa),
            state: InstanceState::Starting,
            desired_state: DesiredState::Running,
            hardware: bento_types::HardwareState::Current,
            address: Ipv4Addr::UNSPECIFIED,
            mac: MacAddr::from_octets([0; 6]),
            vcpu: spec.vcpu,
            memory_mib: spec.memory_mib,
            disk_gib: spec.disk_gib,
            nested: spec.nested,
            ksm: spec.ksm,
            http_port: 80,
            visibility: Visibility::Off,
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_seen_at: None,
            slot: None,
        };
        self.store
            .data
            .lock()
            .unwrap()
            .instances
            .insert(instance.uuid, instance.clone());
        Ok(instance)
    }

    async fn delete(&self, uuid: InstanceId) -> Result<(), BackendError> {
        self.record(format!("delete {uuid}"));
        if let Some(error) = self.error() {
            return Err(error);
        }
        let mut data = self.store.data.lock().unwrap();
        data.instances.remove(&uuid);
        data.shares.remove(&uuid);
        Ok(())
    }

    async fn start(&self, uuid: InstanceId) -> Result<(), BackendError> {
        self.record(format!("start {uuid}"));
        self.error().map_or(Ok(()), Err)?;
        self.set_state(uuid, InstanceState::Running, DesiredState::Running);
        Ok(())
    }

    async fn stop(&self, uuid: InstanceId) -> Result<(), BackendError> {
        self.record(format!("stop {uuid}"));
        self.error().map_or(Ok(()), Err)?;
        self.set_state(uuid, InstanceState::Stopped, DesiredState::Stopped);
        Ok(())
    }

    async fn restart(&self, uuid: InstanceId) -> Result<(), BackendError> {
        self.record(format!("restart {uuid}"));
        self.error().map_or(Ok(()), Err)
    }

    async fn copy(
        &self,
        owner: User,
        source: InstanceId,
        spec: CreateSpec,
    ) -> Result<Instance, BackendError> {
        self.record(format!("copy {source} {}", spec.name));
        let source_row = self.store.instance(source).await?;
        // The real lifecycle refuses a source that is not stopped.
        if source_row.state != InstanceState::Stopped {
            return Err(
                StatusError::new(StatusCode::CONFLICT, "the source must be stopped").into(),
            );
        }
        let mut copy = self.create(owner, spec).await?;
        copy.host_id = source_row.host_id;
        Ok(copy)
    }

    async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<(), BackendError> {
        self.record(format!("rename {uuid} {new_name}"));
        if let Some(error) = self.error() {
            return Err(error);
        }
        self.store
            .data
            .lock()
            .unwrap()
            .instances
            .get_mut(&uuid)
            .unwrap()
            .name = new_name.to_string();
        Ok(())
    }

    async fn resize(&self, uuid: InstanceId, spec: ResizeSpec) -> Result<(), BackendError> {
        self.record(format!(
            "resize {uuid} vcpu={} mem={} disk={} nested={} restart={}",
            spec.vcpu, spec.memory_mib, spec.disk_gib, spec.nested, spec.restart
        ));
        if let Some(error) = self.error() {
            return Err(error);
        }
        let mut data = self.store.data.lock().unwrap();
        let instance = data.instances.get_mut(&uuid).unwrap();
        instance.vcpu = spec.vcpu;
        instance.memory_mib = spec.memory_mib;
        instance.disk_gib = spec.disk_gib;
        instance.nested = spec.nested;
        Ok(())
    }

    async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<(), BackendError> {
        self.record(format!("port {uuid} {port}"));
        if let Some(error) = self.error() {
            return Err(error);
        }
        self.store
            .data
            .lock()
            .unwrap()
            .instances
            .get_mut(&uuid)
            .unwrap()
            .http_port = port;
        Ok(())
    }

    async fn set_visibility(
        &self,
        uuid: InstanceId,
        visibility: Visibility,
    ) -> Result<(), BackendError> {
        self.record(format!("visibility {uuid} {visibility}"));
        if let Some(error) = self.error() {
            return Err(error);
        }
        self.store
            .data
            .lock()
            .unwrap()
            .instances
            .get_mut(&uuid)
            .unwrap()
            .visibility = visibility;
        Ok(())
    }
}

pub(crate) struct FakeAuth(pub(crate) Mutex<Option<User>>);

#[async_trait]
impl Authenticator for FakeAuth {
    async fn user_from_headers(&self, _headers: &HeaderMap) -> Result<User, BackendError> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| BackendError::other(std::io::Error::other("no session")))
    }
}

pub(crate) fn user(id: i64, name: &str, email: &str, created_at: i64) -> User {
    User {
        id: UserId(id),
        name: name.to_string(),
        email: email.to_string(),
        oidc_subject: None,
        subnet: format!("10.42.{id}.0/24").parse().unwrap(),
        created_at: OffsetDateTime::from_unix_timestamp(created_at).unwrap(),
    }
}

pub(crate) fn instance(
    uuid: InstanceId,
    name: &str,
    owner_id: UserId,
    state: InstanceState,
    desired_state: DesiredState,
    resources: (u32, u64, u64),
) -> Instance {
    Instance {
        uuid,
        name: name.to_string(),
        owner_id,
        host_id: HostId(1),
        image_name: "debian-13".to_string(),
        arch: Arch::X86_64,
        base_checksum: Checksum::filled(0xaa),
        state,
        desired_state,
        hardware: bento_types::HardwareState::Current,
        address: if name == "web" {
            "10.42.0.2".parse().unwrap()
        } else {
            "10.42.1.2".parse().unwrap()
        },
        mac: if name == "web" {
            "ba:c9:e6:00:00:01".parse().unwrap()
        } else {
            MacAddr::from_octets([0; 6])
        },
        vcpu: resources.0,
        memory_mib: resources.1,
        disk_gib: resources.2,
        nested: false,
        ksm: true,
        http_port: 80,
        visibility: Visibility::Off,
        created_at: OffsetDateTime::UNIX_EPOCH,
        last_seen_at: None,
        slot: None,
    }
}

/// A guest shell that echoes the keyboard and reports each resize, so a
/// test can see both directions of the web terminal.
#[derive(Default)]
pub(crate) struct FakeConsole {
    /// One entry per attach: the UUID, the first size, and the start flag.
    pub(crate) attached: Mutex<Vec<(InstanceId, TerminalSize, bool)>>,
}

#[async_trait]
impl Console for FakeConsole {
    async fn attach(&self, instance: Instance, terminal: ConsoleTerminal) -> ConsoleEnd {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        self.attached
            .lock()
            .unwrap()
            .push((instance.uuid, terminal.size, terminal.start));
        if instance.state == InstanceState::Stopped && !terminal.start {
            return ConsoleEnd::NotRunning;
        }
        let ConsoleTerminal {
            mut resizes,
            mut input,
            mut output,
            ..
        } = terminal;
        let _ = output
            .write_all(format!("hello from {}\r\n", instance.name).as_bytes())
            .await;
        let mut buffer = [0_u8; 1024];
        loop {
            tokio::select! {
                read = input.read(&mut buffer) => match read {
                    Ok(0) | Err(_) => return ConsoleEnd::Exited(0),
                    Ok(count) if &buffer[..count] == b"exit" => return ConsoleEnd::Exited(3),
                    Ok(count) => {
                        let _ = output.write_all(&buffer[..count]).await;
                    }
                },
                Some(size) = resizes.recv() => {
                    let _ = output
                        .write_all(format!("size {}x{}\r\n", size.cols, size.rows).as_bytes())
                        .await;
                }
            }
        }
    }
}

pub(crate) struct Fixture {
    pub(crate) store: Arc<FakeStore>,
    pub(crate) lifecycle: Arc<FakeLifecycle>,
    pub(crate) auth: Arc<FakeAuth>,
    pub(crate) console: Arc<FakeConsole>,
    pub(crate) app: Router,
    pub(crate) alice: User,
    pub(crate) bob: User,
}

pub(crate) fn fixture() -> Fixture {
    fixture_with_metrics(Arc::new(crate::PlaceholderMetrics))
}

pub(crate) fn fixture_with_metrics(metrics: Arc<dyn Metrics>) -> Fixture {
    fixture_with(metrics, &["alice"])
}

/// The fixture with chosen metrics and operator names.
pub(crate) fn fixture_with(metrics: Arc<dyn Metrics>, operators: &[&str]) -> Fixture {
    let alice = user(1, "alice", "alice@example.com", 1000);
    let bob = user(2, "bob", "bob@example.com", 0);
    let store = Arc::new(FakeStore::default());
    {
        let mut data = store.data.lock().unwrap();
        data.users.insert(alice.id, alice.clone());
        data.users.insert(bob.id, bob.clone());
        data.instances.insert(
            "00000000-0000-0000-0000-0000017b573f".parse().unwrap(),
            instance(
                test_uuid("web"),
                "web",
                alice.id,
                InstanceState::Running,
                DesiredState::Running,
                (2, 2048, 20),
            ),
        );
        data.instances.insert(
            "00000000-0000-0000-0000-0000000166c7".parse().unwrap(),
            instance(
                test_uuid("db"),
                "db",
                bob.id,
                InstanceState::Stopped,
                DesiredState::Stopped,
                (1, 1024, 10),
            ),
        );
        data.shares.insert(
            "00000000-0000-0000-0000-0000000166c7".parse().unwrap(),
            vec![Share {
                instance_uuid: "00000000-0000-0000-0000-0000000166c7".parse().unwrap(),
                user_id: alice.id,
                level: Access::Connect,
                created_at: OffsetDateTime::UNIX_EPOCH,
            }],
        );
    }
    let lifecycle = Arc::new(FakeLifecycle::new(store.clone()));
    let auth = Arc::new(FakeAuth(Mutex::new(Some(alice.clone()))));
    let console = Arc::new(FakeConsole::default());
    let config = Arc::new(Config {
        store: store.clone(),
        lifecycle: lifecycle.clone(),
        auth: auth.clone(),
        operators: operators.iter().map(|name| (*name).to_owned()).collect(),
        db_path: "/var/lib/bento/bento.db".to_string(),
        metrics,
        console: console.clone(),
        base_domain: "bento.example".to_string(),
        instance_domain: "bento.example".to_string(),
        reserved_names: vec!["www".to_string(), "bento".to_string()],
        defaults: CreateDefaults {
            image: None,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        settings: vec![Setting {
            section: "oidc".to_string(),
            key: "client_id".to_string(),
            value: "bento".to_string(),
        }],
    });
    let app = router(config);
    Fixture {
        store,
        lifecycle,
        auth,
        console,
        app,
        alice,
        bob,
    }
}

pub(crate) struct TestResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: axum::http::HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) async fn request(app: &Router, method: Method, path: &str, body: &str) -> TestResponse {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    TestResponse {
        status,
        headers,
        body,
    }
}

fn decode<T: for<'de> Deserialize<'de>>(response: &TestResponse) -> T {
    serde_json::from_slice(&response.body).unwrap_or_else(|error| {
        panic!(
            "decoding {:?}: {error}",
            String::from_utf8_lossy(&response.body)
        )
    })
}

#[tokio::test]
async fn authentication_is_required_on_every_route() {
    let fixture = fixture();
    *fixture.auth.0.lock().unwrap() = None;
    let id = "/api/instances/00000000-0000-0000-0000-0000017b573f";
    let routes = [
        (Method::GET, "/api/whoami".to_owned()),
        (Method::GET, "/api/instances".to_owned()),
        (Method::POST, "/api/instances".to_owned()),
        (Method::GET, id.to_owned()),
        (Method::DELETE, id.to_owned()),
        (Method::POST, format!("{id}/start")),
        (Method::POST, format!("{id}/stop")),
        (Method::POST, format!("{id}/restart")),
        (Method::POST, format!("{id}/rename")),
        (Method::POST, format!("{id}/copy")),
        (Method::POST, format!("{id}/resize")),
        (Method::POST, format!("{id}/port")),
        (Method::POST, format!("{id}/visibility")),
        (Method::GET, format!("{id}/shares")),
        (Method::POST, format!("{id}/shares")),
        (Method::DELETE, format!("{id}/shares/bob")),
        (Method::PUT, format!("{id}/everyone")),
        (Method::GET, "/api/user-names".to_owned()),
        (Method::GET, "/api/images".to_owned()),
        (Method::POST, "/api/images".to_owned()),
        (Method::GET, "/api/ssh-keys".to_owned()),
        (Method::POST, "/api/ssh-keys".to_owned()),
        (Method::DELETE, "/api/ssh-keys/1".to_owned()),
        (Method::GET, "/api/db.sqlite".to_owned()),
        (Method::GET, format!("{id}/metrics")),
        (Method::GET, "/api/create-options".to_owned()),
        (Method::GET, "/api/machines".to_owned()),
        (Method::GET, "/api/users".to_owned()),
        (Method::GET, "/api/config".to_owned()),
    ];
    for (method, path) in routes {
        let response = request(&fixture.app, method, &path, "").await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(
            response
                .headers
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{path}"
        );
    }
    assert!(fixture.lifecycle.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_api_route_is_a_json_404() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/nope", "").await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let body: ErrorBody = decode(&response);
    assert!(!body.error.is_empty());
}

#[tokio::test]
async fn whoami_reports_identity_usage_and_operator_fields() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/whoami", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let body: WhoamiResponse = decode(&response);
    assert_eq!(body.user.name, "alice");
    assert_eq!(body.user.email, "alice@example.com");
    assert_eq!(body.usage.instances, 1);
    assert_eq!(body.usage.vcpu, 2);
    assert_eq!(body.usage.memory_mib, 2048);
    assert_eq!(body.usage.disk_gib, 20);
    assert!(body.operator);
    assert_eq!(body.db_path.as_deref(), Some("/var/lib/bento/bento.db"));
    assert_eq!(body.base_domain, "bento.example");
    assert_eq!(body.instance_domain, "bento.example");

    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/whoami", "").await;
    let body: WhoamiResponse = decode(&response);
    assert!(!body.operator);
    assert!(body.db_path.is_none());
    // The response carries no per-user limit at all.
    assert!(!String::from_utf8_lossy(&response.body).contains("quota"));
}

#[tokio::test]
async fn instance_list_combines_sorts_and_marks_owned_and_shared_rows() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/instances", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let body: InstanceListResponse = decode(&response);
    assert_eq!(body.instances.len(), 2);
    assert_eq!(body.instances[0].name, "db");
    assert_eq!(body.instances[1].name, "web");
    assert!(body.instances[0].shared_with_me);
    assert_eq!(body.instances[0].owner, "bob");
    assert!(!body.instances[1].shared_with_me);
    assert_eq!(body.instances[1].owner, "alice");
    assert_eq!(body.usage.instances, 1);
    assert!(!String::from_utf8_lossy(&response.body).contains("quota"));
}

#[tokio::test]
async fn create_validates_input_defaults_ksm_and_maps_typed_errors() {
    let cases = [
        (
            r#"{"name":"api","image":"debian-13","vcpu":2,"memory_mib":2048,"disk_gib":20}"#,
            StatusCode::CREATED,
            true,
        ),
        (
            r#"{"name":"noksm","image":"debian-13","ksm":false}"#,
            StatusCode::CREATED,
            true,
        ),
        (
            r#"{"name":"Web","image":"debian-13"}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        (
            r#"{"name":"-web","image":"debian-13"}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        (
            r#"{"name":"","image":"debian-13"}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        (r#"{"name":"api"}"#, StatusCode::BAD_REQUEST, false),
        (
            r#"{"name":"api","image":"debian-13","memory_mib":-1}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        // The sizes are unsigned: a negative number fails to decode.
        (
            r#"{"name":"api","image":"debian-13","vcpu":-1}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        (
            r#"{"name":"api","image":"debian-13","disk_gib":-5}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
        (
            r#"{"name":"api","image":"debian-13","bogus":1}"#,
            StatusCode::BAD_REQUEST,
            false,
        ),
    ];
    for (body, expected, called) in cases {
        let fixture = fixture();
        let response = request(&fixture.app, Method::POST, "/api/instances", body).await;
        assert_eq!(response.status, expected, "{body}");
        assert_eq!(
            !fixture.lifecycle.calls.lock().unwrap().is_empty(),
            called,
            "{body}"
        );
    }

    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances",
        r#"{"name":"api","image":"debian-13"}"#,
    )
    .await;
    let instance: InstanceJson = decode(&response);
    assert!(instance.ksm);

    for (failure, status) in [
        (Failure::Capacity, StatusCode::CONFLICT),
        (Failure::NoPlacement, StatusCode::CONFLICT),
        (Failure::Cooldown, StatusCode::CONFLICT),
        (Failure::NameTaken, StatusCode::CONFLICT),
        (Failure::Teapot, StatusCode::IM_A_TEAPOT),
    ] {
        let fixture = self::fixture();
        *fixture.lifecycle.failure.lock().unwrap() = Some(failure.clone());
        let response = request(
            &fixture.app,
            Method::POST,
            "/api/instances",
            r#"{"name":"api","image":"debian-13"}"#,
        )
        .await;
        assert_eq!(response.status, status);
        let body: ErrorBody = decode(&response);
        match failure {
            Failure::NoPlacement => {
                assert!(body.error.contains("runner-a.example.org: has 0 MiB left"));
                assert!(
                    body.error
                        .contains("runner-b.example.org: last seen unreachable")
                );
            }
            Failure::Capacity => {
                // The refusal is a plain 409 with a readable message.
                // The structured per-limit body went with the quota.
                assert!(
                    body.error.contains("the host has no room"),
                    "{}",
                    body.error
                );
                assert!(body.error.contains("memory"), "{}", body.error);
            }
            Failure::Cooldown => {
                assert_eq!(body.cooldown_seconds, Some(3 * 3600));
                assert!(body.error.contains("cooldown"));
            }
            Failure::Teapot => assert_eq!(body.error, "short and stout"),
            Failure::NameTaken => {}
        }
    }
}

#[tokio::test]
async fn mutation_authorization_uses_uuid_and_hides_strangers() {
    for (uuid, expected) in [
        ("00000000-0000-0000-0000-0000017b573f", StatusCode::ACCEPTED),
        (
            "00000000-0000-0000-0000-0000000166c7",
            StatusCode::FORBIDDEN,
        ),
        (
            "00000000-0000-0000-0000-000173c19db3",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let fixture = fixture();
        let response = request(
            &fixture.app,
            Method::POST,
            &format!("/api/instances/{uuid}/start"),
            "",
        )
        .await;
        assert_eq!(response.status, expected, "{uuid}");
    }
    let fixture = fixture();
    fixture.store.data.lock().unwrap().instances.insert(
        "00000000-0000-0000-0001-7bb9918c4d87".parse().unwrap(),
        instance(
            test_uuid("secret"),
            "secret",
            fixture.bob.id,
            InstanceState::Stopped,
            DesiredState::Stopped,
            (1, 512, 5),
        ),
    );
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0001-7bb9918c4d87/stop",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    let response = request(
        &fixture.app,
        Method::GET,
        "/api/instances/00000000-0000-0000-0000-0000000166c7",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let body: InstanceJson = decode(&response);
    assert!(body.shared_with_me);
    assert_eq!(body.owner, "bob");
}

#[tokio::test]
async fn lifecycle_actions_return_accepted_and_call_the_requested_action() {
    for action in ["start", "stop", "restart"] {
        let fixture = fixture();
        let response = request(
            &fixture.app,
            Method::POST,
            &format!("/api/instances/00000000-0000-0000-0000-0000017b573f/{action}"),
            "",
        )
        .await;
        assert_eq!(response.status, StatusCode::ACCEPTED);
        assert_eq!(
            fixture.lifecycle.calls.lock().unwrap().as_slice(),
            &[format!("{action} 00000000-0000-0000-0000-0000017b573f")]
        );
        let body: serde_json::Value = decode(&response);
        assert_eq!(
            body,
            serde_json::json!({"uuid":"00000000-0000-0000-0000-0000017b573f","action":action})
        );
    }
}

#[tokio::test]
async fn delete_is_explicit_and_removes_only_the_named_uuid() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::DELETE,
        "/api/instances/00000000-0000-0000-0000-0000017b573f",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(
        fixture.lifecycle.calls.lock().unwrap().as_slice(),
        &["delete 00000000-0000-0000-0000-0000017b573f"]
    );
    let data = fixture.store.data.lock().unwrap();
    assert!(!data.instances.contains_key(&test_uuid("web")));
    assert!(data.instances.contains_key(&test_uuid("db")));
}

#[tokio::test]
async fn rename_returns_the_refreshed_row_and_rejects_bad_names() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/rename",
        r#"{"new_name":"web2"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(decode::<InstanceJson>(&response).name, "web2");
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/rename",
        r#"{"new_name":"Bad_Name"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn resize_fills_partial_specs_rejects_shrink_and_accepts_nested_toggle() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/resize",
        r#"{"memory_mib":4096}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        fixture.lifecycle.calls.lock().unwrap().as_slice(),
        &[
            "resize 00000000-0000-0000-0000-0000017b573f vcpu=2 mem=4096 disk=20 nested=false restart=false"
        ]
    );

    let fixture = self::fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/resize",
        r#"{"disk_gib":10}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(fixture.lifecycle.calls.lock().unwrap().is_empty());

    let fixture = self::fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/resize",
        r#"{"nested":true}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(fixture.lifecycle.calls.lock().unwrap()[0].contains("nested=true"));
}

#[tokio::test]
async fn an_instance_with_no_port_of_its_own_shows_the_default() {
    let fixture = fixture();
    for row in fixture.store.data.lock().unwrap().instances.values_mut() {
        row.http_port = 0;
    }
    let path = "/api/instances/00000000-0000-0000-0000-0000017b573f";
    let response = request(&fixture.app, Method::GET, path, "").await;
    let instance: InstanceJson = decode(&response);
    assert_eq!(instance.http_port, bento_types::DEFAULT_HTTP_PORT);
}

#[tokio::test]
async fn port_range_is_checked_and_the_lifecycle_updates_the_row() {
    for (body, expected) in [
        (r#"{"port":8080}"#, StatusCode::OK),
        (r#"{"port":0}"#, StatusCode::BAD_REQUEST),
        (r#"{"port":70000}"#, StatusCode::BAD_REQUEST),
    ] {
        let fixture = fixture();
        let response = request(
            &fixture.app,
            Method::POST,
            "/api/instances/00000000-0000-0000-0000-0000017b573f/port",
            body,
        )
        .await;
        assert_eq!(response.status, expected);
        if expected == StatusCode::OK {
            assert_eq!(decode::<InstanceJson>(&response).http_port, 8080);
            assert_eq!(
                fixture.lifecycle.calls.lock().unwrap().as_slice(),
                &["port 00000000-0000-0000-0000-0000017b573f 8080"]
            );
        }
    }
}

#[tokio::test]
async fn visibility_is_validated_and_changed_through_the_lifecycle() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/visibility",
        r#"{"visibility":"public"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        fixture
            .store
            .data
            .lock()
            .unwrap()
            .instances
            .get(&test_uuid("web"))
            .unwrap()
            .visibility,
        Visibility::Public
    );
    assert_eq!(
        fixture.lifecycle.calls.lock().unwrap().as_slice(),
        &["visibility 00000000-0000-0000-0000-0000017b573f public"]
    );
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/visibility",
        r#"{"visibility":"hidden"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn shares_can_be_added_listed_and_removed_only_by_the_owner() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares",
        r#"{"user":"bob"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let response = request(
        &fixture.app,
        Method::GET,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares",
        "",
    )
    .await;
    let shares = decode::<SharesJson>(&response).users;
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].user, "bob");
    let response = request(
        &fixture.app,
        Method::DELETE,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares/bob",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let response = request(
        &fixture.app,
        Method::GET,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares",
        "",
    )
    .await;
    assert!(decode::<SharesJson>(&response).users.is_empty());

    let fixture = self::fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares",
        r#"{"user":"mallory"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/shares",
        r#"{"user":"alice"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000000166c7/shares",
        r#"{"user":"alice"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn images_list_each_architecture() {
    let fixture = fixture();
    fixture.store.data.lock().unwrap().statuses = vec![
        ImageStatus {
            name: "debian-13".to_string(),
            arches: vec![
                ArchStatus {
                    arch: Arch::X86_64,
                    url: "https://example.org/d13-amd64.qcow2".to_string(),
                    pinned: None,
                    holders: vec![ImageHolder {
                        host: "runner-a.example.org".to_string(),
                        checksum: Checksum::filled(0xbb),
                    }],
                    older_instances: 2,
                },
                ArchStatus {
                    arch: Arch::Aarch64,
                    url: "https://example.org/d13-arm64.qcow2".to_string(),
                    pinned: Some(Checksum::filled(0xcc)),
                    holders: Vec::new(),
                    older_instances: 0,
                },
            ],
        },
        ImageStatus {
            name: "fedora-42".to_string(),
            arches: Vec::new(),
        },
    ];
    let response = request(&fixture.app, Method::GET, "/api/images", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let images: Vec<ImageJson> = decode(&response);
    let by_name: HashMap<_, _> = images
        .into_iter()
        .map(|image| (image.name.clone(), image))
        .collect();
    let debian = &by_name["debian-13"];
    assert!(!debian.retired);
    assert_eq!(debian.arches.len(), 2);
    assert_eq!(debian.arches[0].arch, Arch::X86_64);
    assert_eq!(debian.arches[0].older_instances, 2);
    assert_eq!(debian.arches[0].holders[0].host, "runner-a.example.org");
    assert_eq!(debian.arches[1].pinned, Some(Checksum::filled(0xcc)));
    assert!(by_name["fedora-42"].retired);
    assert!(by_name["fedora-42"].arches.is_empty());

    let body: serde_json::Value = decode(&response);
    assert_eq!(
        body[0]["arches"][0]["holders"][0]["checksum"],
        Checksum::filled(0xbb).to_string()
    );
}

#[tokio::test]
async fn create_parses_arch() {
    let fixture = fixture();
    for (body, arch) in [
        (r#"{"name":"a1","image":"debian-13"}"#, None),
        (
            r#"{"name":"a2","image":"debian-13","arch":"aarch64"}"#,
            Some(Arch::Aarch64),
        ),
        (
            r#"{"name":"a3","image":"debian-13","arch":"x86_64"}"#,
            Some(Arch::X86_64),
        ),
    ] {
        let response = request(&fixture.app, Method::POST, "/api/instances", body).await;
        assert_eq!(response.status, StatusCode::CREATED, "{body}");
        let instance: InstanceJson = decode(&response);
        assert_eq!(instance.arch, arch.unwrap_or(Arch::X86_64));
        assert_eq!(instance.base_checksum, Checksum::filled(0xaa));
    }
    assert_eq!(
        *fixture.lifecycle.created_arches.lock().unwrap(),
        vec![None, Some(Arch::Aarch64), Some(Arch::X86_64)]
    );

    let response = request(
        &fixture.app,
        Method::POST,
        "/api/instances",
        r#"{"name":"bad","image":"debian-13","arch":"riscv"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let body: ErrorBody = decode(&response);
    assert!(body.error.contains("x86_64 or aarch64"), "{}", body.error);
    assert_eq!(fixture.lifecycle.created_arches.lock().unwrap().len(), 3);
}

const TEST_PUBLIC_KEY: &str = concat!(
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/",
    "XFSqti alice@laptop"
);

#[tokio::test]
async fn registering_a_taken_ssh_key_answers_409() {
    let fixture = fixture();
    let body = serde_json::json!({"public_key": TEST_PUBLIC_KEY}).to_string();
    let response = request(&fixture.app, Method::POST, "/api/ssh-keys", &body).await;
    assert_eq!(response.status, StatusCode::CREATED);
    // The same key again, whether from this user or another, is refused.
    let response = request(&fixture.app, Method::POST, "/api/ssh-keys", &body).await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    let error: ErrorBody = decode(&response);
    assert!(
        error.error.contains("already registered"),
        "{}",
        error.error
    );
    let response = request(&fixture.app, Method::GET, "/api/ssh-keys", "").await;
    assert_eq!(decode::<Vec<SshKeyJson>>(&response).len(), 1);
}

#[tokio::test]
async fn ssh_keys_are_validated_fingerprinted_listed_and_scoped_on_delete() {
    let fixture = fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/ssh-keys",
        &serde_json::json!({"public_key": TEST_PUBLIC_KEY}).to_string(),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let key: SshKeyJson = decode(&response);
    assert!(key.fingerprint.starts_with("SHA256:"));
    assert_eq!(key.comment, "alice@laptop");

    let response = request(&fixture.app, Method::GET, "/api/ssh-keys", "").await;
    let keys: Vec<SshKeyJson> = decode(&response);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].id, key.id);
    let response = request(
        &fixture.app,
        Method::DELETE,
        &format!("/api/ssh-keys/{}", key.id),
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);

    let fixture = self::fixture();
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/ssh-keys",
        r#"{"public_key":"not a key"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let response = request(
        &fixture.app,
        Method::POST,
        "/api/ssh-keys",
        &serde_json::json!({"public_key": TEST_PUBLIC_KEY, "comment": "work"}).to_string(),
    )
    .await;
    assert_eq!(decode::<SshKeyJson>(&response).comment, "work");
    let response = request(
        &fixture.app,
        Method::DELETE,
        "/api/ssh-keys/not-a-number",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn database_download_is_a_consistent_operator_only_snapshot() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/db.sqlite", "").await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.headers.get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.sqlite3"
    );
    assert!(
        response
            .headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("attachment")
    );
    assert_eq!(response.body, fixture.store.dump_bytes);

    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/db.sqlite", "").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    let app = router(Arc::new(Config {
        store: fixture.store.clone(),
        lifecycle: fixture.lifecycle.clone(),
        auth: fixture.auth.clone(),
        operators: Default::default(),
        db_path: String::new(),
        metrics: Arc::new(crate::PlaceholderMetrics),
        console: fixture.console.clone(),
        base_domain: "bento.example".to_string(),
        instance_domain: "bento.example".to_string(),
        reserved_names: vec!["www".to_string(), "bento".to_string()],
        defaults: CreateDefaults {
            image: None,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        settings: Vec::new(),
    }));
    *fixture.auth.0.lock().unwrap() = Some(fixture.alice.clone());
    let response = request(&app, Method::GET, "/api/db.sqlite", "").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn handler_error_maps_through_error_parts() {
    let teapot: HandlerError = StatusError::new(StatusCode::IM_A_TEAPOT, "short and stout").into();
    assert_eq!(teapot.into_response().status(), StatusCode::IM_A_TEAPOT);

    let missing: HandlerError = BackendError::from(StoreError::NotFound).into();
    assert_eq!(missing.into_response().status(), StatusCode::NOT_FOUND);

    let plain: HandlerError = BackendError::other("disk on fire").into();
    assert_eq!(
        plain.into_response().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[test]
fn action_names_serialize_in_lowercase() {
    for (action, name) in [
        (Action::Start, "start"),
        (Action::Stop, "stop"),
        (Action::Restart, "restart"),
    ] {
        assert_eq!(serde_json::to_value(action).unwrap(), name);
    }
}

#[tokio::test]
async fn a_json_handler_refuses_a_body_that_is_not_json() {
    let fixture = fixture();
    for content_type in [
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        None,
    ] {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/api/instances/00000000-0000-0000-0000-0000017b573f/rename");
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let response = fixture
            .app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(r#"{"new_name":"renamed"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{content_type:?}"
        );
    }
    assert!(fixture.lifecycle.calls.lock().unwrap().is_empty());
    let ok = request(
        &fixture.app,
        Method::POST,
        "/api/instances/00000000-0000-0000-0000-0000017b573f/rename",
        r#"{"new_name":"renamed"}"#,
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK);
}

#[test]
fn error_parts_maps_each_backend_error_to_one_status() {
    let cases: Vec<(BackendError, StatusCode, &str)> = vec![
        (
            StoreError::NotFound.into(),
            StatusCode::NOT_FOUND,
            "not found",
        ),
        (
            StoreError::NameTaken.into(),
            StatusCode::CONFLICT,
            "that name is taken",
        ),
        (
            StoreError::SshKeyTaken.into(),
            StatusCode::CONFLICT,
            "that SSH key is already registered",
        ),
        (
            StoreError::NoPlacement {
                reasons: "runner-a.example.org: full".into(),
            }
            .into(),
            StatusCode::CONFLICT,
            "no runner can take this instance: runner-a.example.org: full",
        ),
        (
            StoreError::Capacity {
                resource: "memory".into(),
                used: 1,
                requested: 2,
                limit: 2,
            }
            .into(),
            StatusCode::CONFLICT,
            "the host has no room: the memory limit is 2, 1 provisioned, 2 requested",
        ),
        (
            StoreError::NameCooldown {
                name: "api".into(),
                remaining: Duration::from_secs(3 * 3600),
            }
            .into(),
            StatusCode::CONFLICT,
            "the name api was released by another user and is in cooldown for about 3 h more",
        ),
        (
            StatusError::new(StatusCode::IM_A_TEAPOT, "short and stout").into(),
            StatusCode::IM_A_TEAPOT,
            "short and stout",
        ),
        (
            BackendError::other("disk on fire"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "disk on fire",
        ),
    ];
    for (error, status, message) in cases {
        assert_eq!(
            error_parts(&error),
            (status, message.to_string()),
            "{error:?}"
        );
    }
}

#[test]
fn a_server_fault_answers_with_its_whole_cause_chain() {
    #[derive(Debug, thiserror::Error)]
    #[error("write the overlay")]
    struct Outer(#[source] std::io::Error);

    let outer = Outer(std::io::Error::other("no space left"));
    let (status, message) = error_parts(&BackendError::other(outer));
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(message, "write the overlay: no space left");
}

/// Two machines, so a test can see that each card counts only its own
/// instances.
struct TwoMachines;

#[async_trait]
impl Metrics for TwoMachines {
    async fn hosts(&self, window: Duration) -> Result<Vec<HostMetrics>, BackendError> {
        let mut hosts = crate::PlaceholderMetrics.hosts(window).await?;
        let mut second = hosts[0].clone();
        second.host_id = HostId(2);
        second.host_name = "runner-b.example.org".to_string();
        second.cpu_count = 4;
        hosts.push(second);
        Ok(hosts)
    }

    async fn instance(
        &self,
        uuid: InstanceId,
        window: Duration,
    ) -> Result<InstanceMetrics, BackendError> {
        crate::PlaceholderMetrics.instance(uuid, window).await
    }

    async fn user(&self, user_id: UserId) -> Result<UserMetrics, BackendError> {
        crate::PlaceholderMetrics.user(user_id).await
    }
}

#[tokio::test]
async fn machines_list_one_card_each_counting_only_its_own_instances() {
    let fixture = fixture_with_metrics(Arc::new(TwoMachines));
    let db: InstanceId = "00000000-0000-0000-0000-0000000166c7".parse().unwrap();
    fixture
        .store
        .data
        .lock()
        .unwrap()
        .instances
        .get_mut(&db)
        .unwrap()
        .host_id = HostId(2);

    let response = request(&fixture.app, Method::GET, "/api/machines?window=600", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let machines: Vec<MachineJson> = decode(&response);
    assert_eq!(machines.len(), 2);
    let (a, b) = (&machines[0], &machines[1]);
    assert_eq!((a.host_id, b.host_id), (HostId(1), HostId(2)));
    assert_eq!(b.name, "runner-b.example.org");
    assert_eq!(b.cpu_count, 4);
    // "web" (2 vCPU, 2 GiB, 20 GiB) is on the first machine, "db" on the second.
    assert_eq!(
        (
            a.provisioned.instances,
            a.provisioned.vcpu,
            a.provisioned.memory_mib,
            a.provisioned.disk_gib
        ),
        (1, 2, 2048, 20)
    );
    assert_eq!(
        (
            b.provisioned.instances,
            b.provisioned.vcpu,
            b.provisioned.memory_mib,
            b.provisioned.disk_gib
        ),
        (1, 1, 1024, 10)
    );
    assert!(a.placeholder);
    assert_eq!(a.cpu_pct.at.len(), a.cpu_pct.value.len());
    // 600 s at one point per 30 s, both ends included.
    assert!(
        (20..=22).contains(&a.cpu_pct.at.len()),
        "{}",
        a.cpu_pct.at.len()
    );
    // No deployment total anywhere in the answer.
    assert!(!String::from_utf8_lossy(&response.body).contains("total_provisioned"));
}

#[tokio::test]
async fn instance_metrics_follow_read_access() {
    let fixture = fixture();
    let web = "/api/instances/00000000-0000-0000-0000-0000017b573f/metrics";
    let db = "/api/instances/00000000-0000-0000-0000-0000000166c7/metrics";

    let response = request(&fixture.app, Method::GET, web, "").await;
    assert_eq!(response.status, StatusCode::OK);
    let metrics: InstanceMetricsJson = decode(&response);
    assert_eq!(metrics.memory_total_mib, 2048);
    assert!(metrics.placeholder);
    assert!(!metrics.cpu_pct.at.is_empty());

    // Alice reads "db" through a share.
    let response = request(&fixture.app, Method::GET, db, "").await;
    assert_eq!(response.status, StatusCode::OK);

    // Bob is a stranger to "web": the same answer as an unknown UUID.
    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    for path in [
        web,
        "/api/instances/00000000-0000-0000-0000-00000000ffff/metrics",
        "/api/instances/not-a-uuid/metrics",
    ] {
        let response = request(&fixture.app, Method::GET, path, "").await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn create_options_offer_live_images_every_arch_and_the_defaults() {
    let fixture = fixture();
    {
        let mut data = fixture.store.data.lock().unwrap();
        data.images = vec![
            Image {
                name: "debian-13".to_string(),
                sources: vec![bento_types::ImageSource {
                    arch: Arch::X86_64,
                    url: "https://example.org/d13.qcow2".to_string(),
                    pinned: None,
                }],
            },
            Image {
                name: "web-os".to_string(),
                sources: Vec::new(),
            },
        ];
        data.fleet_arches = vec![Arch::X86_64, Arch::Aarch64];
    }
    // Bob is not an operator; the form is for everyone.
    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/create-options", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let options: CreateOptionsJson = decode(&response);
    // A retired image cannot back a new instance.
    assert_eq!(options.images, ["debian-13"]);
    assert_eq!(options.arches, [Arch::X86_64, Arch::Aarch64]);
    assert_eq!(
        (
            options.defaults.vcpu,
            options.defaults.memory_mib,
            options.defaults.disk_gib
        ),
        (2, 2048, 20)
    );
    assert_eq!(options.reserved_names, ["www", "bento"]);
}

#[tokio::test]
async fn users_list_every_account_for_operators_only() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/users", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let users: Vec<UserRowJson> = decode(&response);
    let names: Vec<&str> = users.iter().map(|user| user.name.as_str()).collect();
    assert_eq!(names, ["alice", "bob"]);
    assert!(users[0].operator);
    assert!(!users[1].operator);
    assert_eq!(users[1].email, "bob@example.com");
    assert_eq!(
        (users[1].provisioned.instances, users[1].provisioned.vcpu),
        (1, 1)
    );
    assert!(users[0].placeholder);
    assert!(!String::from_utf8_lossy(&response.body).contains("quota"));

    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/users", "").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn config_shows_the_settings_to_operators_only() {
    let fixture = fixture();
    let response = request(&fixture.app, Method::GET, "/api/config", "").await;
    assert_eq!(response.status, StatusCode::OK);
    let config: ConfigJson = decode(&response);
    assert_eq!(config.db_path, "/var/lib/bento/bento.db");
    assert_eq!(config.base_domain, "bento.example");
    assert_eq!(config.operators, ["alice"]);
    assert_eq!(config.defaults.memory_mib, 2048);
    assert_eq!(config.settings[0].key, "client_id");

    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/config", "").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let body: ErrorBody = decode(&response);
    assert_eq!(body.error, "operator only");
}

#[tokio::test]
async fn copy_clones_a_stopped_instance_for_its_owner_only() {
    let fixture = fixture();
    let web = "/api/instances/00000000-0000-0000-0000-0000017b573f/copy";
    let db = "/api/instances/00000000-0000-0000-0000-0000000166c7/copy";

    // "web" runs: the lifecycle refuses and the status passes through.
    let response = request(&fixture.app, Method::POST, web, r#"{"name":"web2"}"#).await;
    assert_eq!(response.status, StatusCode::CONFLICT);

    // A bad or reserved name stops at the edge, before the lifecycle.
    for name in ["Bad Name", "www"] {
        let body = serde_json::json!({ "name": name }).to_string();
        let response = request(&fixture.app, Method::POST, web, &body).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{name}");
    }

    // Alice reads "db" through a share but may not copy it.
    let response = request(&fixture.app, Method::POST, db, r#"{"name":"db2"}"#).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Bob owns "db", which is stopped. The copy keeps its image, arch, and
    // sizes, and grows the disk when asked.
    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(
        &fixture.app,
        Method::POST,
        db,
        r#"{"name":"db2","disk_gib":30}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let copy: InstanceJson = decode(&response);
    assert_eq!(copy.name, "db2");
    assert_eq!(copy.owner, "bob");
    assert_eq!((copy.vcpu, copy.memory_mib, copy.disk_gib), (1, 1024, 30));
    let calls = fixture.lifecycle.calls.lock().unwrap();
    assert!(calls.iter().any(|call| call.ends_with(" db2")), "{calls:?}");
}

/// What each level opens through the API. "db" is Bob's; Alice
/// acts on it with each level in turn, through her own share and through
/// the share with everyone.
#[tokio::test]
async fn each_share_level_opens_what_it_names_and_no_more() {
    let db: InstanceId = "00000000-0000-0000-0000-0000000166c7".parse().unwrap();
    let path = "/api/instances/00000000-0000-0000-0000-0000000166c7";
    // (level, sees it, may change it)
    let cases = [
        (None, false, false),
        (Some(Access::Visit), false, false),
        (Some(Access::Connect), true, false),
        (Some(Access::Manage), true, true),
    ];
    for through_everyone in [false, true] {
        for (level, sees, changes) in cases {
            let fixture = fixture();
            {
                let mut data = fixture.store.data.lock().unwrap();
                data.shares.clear();
                match (level, through_everyone) {
                    (Some(level), true) => {
                        data.everyone.insert(db, level);
                    }
                    (Some(level), false) => data.shares.entry(db).or_default().push(Share {
                        instance_uuid: db,
                        user_id: fixture.alice.id,
                        level,
                        created_at: OffsetDateTime::UNIX_EPOCH,
                    }),
                    (None, _) => {}
                }
            }
            let case = format!("{level:?}, everyone: {through_everyone}");
            let app = &fixture.app;

            // Seeing it: the row, the list, and the charts.
            let seen = if sees {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(
                request(app, Method::GET, path, "").await.status,
                seen,
                "{case}"
            );
            let metrics = request(app, Method::GET, &format!("{path}/metrics"), "").await;
            assert_eq!(metrics.status, seen, "{case}");
            let list: InstanceListResponse =
                decode(&request(app, Method::GET, "/api/instances", "").await);
            assert_eq!(
                list.instances.iter().any(|i| i.name == "db"),
                sees,
                "{case}"
            );
            if let Some(row) = list.instances.iter().find(|i| i.name == "db") {
                assert_eq!(row.access, level.unwrap().as_str(), "{case}");
                assert!(row.shared_with_me, "{case}");
            }

            // Changing it: power, settings, and copy. A user who can only
            // see it is told so; one who cannot see it gets the 404 of an
            // unknown instance.
            let refused = if sees {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::NOT_FOUND
            };
            for (action, body, ok) in [
                ("start", "", StatusCode::ACCEPTED),
                ("stop", "", StatusCode::ACCEPTED),
                ("restart", "", StatusCode::ACCEPTED),
                ("port", r#"{"port":8080}"#, StatusCode::OK),
                ("visibility", r#"{"visibility":"private"}"#, StatusCode::OK),
                ("resize", r#"{"vcpu":2}"#, StatusCode::OK),
                ("rename", r#"{"new_name":"db9"}"#, StatusCode::OK),
            ] {
                let response = request(app, Method::POST, &format!("{path}/{action}"), body).await;
                let expected = if changes { ok } else { refused };
                assert_eq!(response.status, expected, "{case}: {action}");
            }
            // The copy belongs to the user who made it.
            let copy = request(
                app,
                Method::POST,
                &format!("{path}/copy"),
                r#"{"name":"db-copy"}"#,
            )
            .await;
            if changes {
                assert_eq!(copy.status, StatusCode::CREATED, "{case}");
                assert_eq!(decode::<InstanceJson>(&copy).owner, "alice", "{case}");
            } else {
                assert_eq!(copy.status, refused, "{case}");
            }

            // Never, at any level: delete it or change who it is shared with.
            for (method, tail, body) in [
                (Method::DELETE, "", ""),
                (Method::GET, "/shares", ""),
                (
                    Method::POST,
                    "/shares",
                    r#"{"user":"alice","level":"manage"}"#,
                ),
                (Method::DELETE, "/shares/alice", ""),
                (Method::PUT, "/everyone", r#"{"level":"manage"}"#),
            ] {
                let response = request(app, method.clone(), &format!("{path}{tail}"), body).await;
                assert_eq!(response.status, refused, "{case}: {method} {tail}");
            }
            assert!(
                fixture
                    .store
                    .data
                    .lock()
                    .unwrap()
                    .instances
                    .contains_key(&db),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn the_owner_sets_levels_for_a_user_and_for_everyone() {
    let fixture = fixture();
    let web = "/api/instances/00000000-0000-0000-0000-0000017b573f";

    // A share with a level, then the same user at another level: one row.
    for level in ["visit", "manage"] {
        let body = format!(r#"{{"user":"bob","level":"{level}"}}"#);
        let response = request(&fixture.app, Method::POST, &format!("{web}/shares"), &body).await;
        assert_eq!(response.status, StatusCode::CREATED, "{level}");
    }
    // Without a level a share is what it was before levels: connect.
    let response = request(
        &fixture.app,
        Method::POST,
        &format!("{web}/shares"),
        r#"{"user":"bob"}"#,
    )
    .await;
    assert_eq!(decode::<ShareJson>(&response).level, Access::Connect);
    let response = request(
        &fixture.app,
        Method::POST,
        &format!("{web}/shares"),
        r#"{"user":"bob","level":"root"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    // Everyone: set, read back, change, and end.
    for (body, expected) in [
        (r#"{"level":"visit"}"#, Some(Access::Visit)),
        (r#"{"level":"connect"}"#, Some(Access::Connect)),
        (r#"{"level":null}"#, None),
    ] {
        let response = request(&fixture.app, Method::PUT, &format!("{web}/everyone"), body).await;
        assert_eq!(response.status, StatusCode::OK, "{body}");
        let shares: SharesJson =
            decode(&request(&fixture.app, Method::GET, &format!("{web}/shares"), "").await);
        assert_eq!(shares.everyone, expected, "{body}");
        assert_eq!(shares.users.len(), 1);
        assert_eq!(shares.users[0].level, Access::Connect);
    }
    let response = request(
        &fixture.app,
        Method::PUT,
        &format!("{web}/everyone"),
        r#"{"level":"root"}"#,
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn any_user_can_list_the_account_names_and_nothing_more() {
    let fixture = fixture();
    // Bob is not an operator.
    *fixture.auth.0.lock().unwrap() = Some(fixture.bob.clone());
    let response = request(&fixture.app, Method::GET, "/api/user-names", "").await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(decode::<Vec<String>>(&response), ["alice", "bob"]);
    assert!(!String::from_utf8_lossy(&response.body).contains('@'));
}
