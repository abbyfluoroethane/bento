use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bento_hypervisor::StopResult;
use bento_store::Error as StoreError;
use bento_types::{
    Access, Arch, ArchStatus, Checksum, DesiredState, HardwareState, HostId, ImageHolder,
    ImageStatus, Instance, InstanceId, MacAddr, Share, SshKey, State, User, UserId, Visibility,
};
use russh::keys::ssh_key::{HashAlg, PublicKey};
use time::OffsetDateTime;

use super::*;

#[derive(Default)]
struct StoreData {
    users: HashMap<UserId, User>,
    instances: Vec<Instance>,
    shared: Vec<Instance>,
    access: HashMap<InstanceId, Vec<UserId>>,
    /// The level of a user in `access`, where it is not `connect`.
    levels: HashMap<(InstanceId, UserId), Access>,
    everyone: HashMap<InstanceId, Access>,
    shares: HashMap<InstanceId, Vec<Share>>,
    keys: Vec<SshKey>,
    images: Vec<ImageStatus>,
    added_shares: Vec<(InstanceId, UserId, Access)>,
    removed_shares: Vec<(InstanceId, UserId)>,
    added_keys: Vec<SshKey>,
    deleted_keys: Vec<i64>,
}

#[derive(Default)]
struct FakeStore(Mutex<StoreData>);

/// A stable instance id derived from a short name.
fn test_uuid(name: &str) -> InstanceId {
    InstanceId::from_u128(
        name.bytes()
            .fold(1u128, |id, byte| id * 257 + u128::from(byte)),
    )
}

#[async_trait]
impl Store for FakeStore {
    async fn user_by_id(&self, id: UserId) -> Result<User, BackendError> {
        self.0
            .lock()
            .unwrap()
            .users
            .get(&id)
            .cloned()
            .ok_or_else(not_found)
    }

    async fn user_by_name(&self, name: &str) -> Result<User, BackendError> {
        self.0
            .lock()
            .unwrap()
            .users
            .values()
            .find(|user| user.name == name)
            .cloned()
            .ok_or_else(not_found)
    }

    async fn instance_by_name(&self, name: &str) -> Result<Instance, BackendError> {
        self.0
            .lock()
            .unwrap()
            .instances
            .iter()
            .find(|instance| instance.name == name)
            .cloned()
            .ok_or_else(not_found)
    }

    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BackendError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .instances
            .iter()
            .filter(|instance| instance.owner_id == owner_id)
            .cloned()
            .collect())
    }

    async fn instances_shared_with(&self, _user_id: UserId) -> Result<Vec<Instance>, BackendError> {
        Ok(self.0.lock().unwrap().shared.clone())
    }

    async fn instances(&self) -> Result<Vec<Instance>, BackendError> {
        Ok(self.0.lock().unwrap().instances.clone())
    }

    async fn has_access(&self, uuid: InstanceId, user_id: UserId) -> Result<bool, BackendError> {
        let data = self.0.lock().unwrap();
        Ok(data
            .instances
            .iter()
            .any(|instance| instance.uuid == uuid && instance.owner_id == user_id)
            || data
                .access
                .get(&uuid)
                .is_some_and(|ids| ids.contains(&user_id)))
    }

    async fn access_for(
        &self,
        uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>, BackendError> {
        let data = self.0.lock().unwrap();
        let own = data
            .access
            .get(&uuid)
            .is_some_and(|ids| ids.contains(&user_id))
            .then(|| {
                data.levels
                    .get(&(uuid, user_id))
                    .copied()
                    .unwrap_or(Access::Connect)
            });
        Ok(own.max(data.everyone.get(&uuid).copied()))
    }

    async fn add_share(
        &self,
        uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<(), BackendError> {
        self.0
            .lock()
            .unwrap()
            .added_shares
            .push((uuid, user_id, level));
        Ok(())
    }

    async fn set_everyone_share(
        &self,
        uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<(), BackendError> {
        let mut data = self.0.lock().unwrap();
        match level {
            Some(level) => data.everyone.insert(uuid, level),
            None => data.everyone.remove(&uuid),
        };
        Ok(())
    }

    async fn everyone_share(&self, uuid: InstanceId) -> Result<Option<Access>, BackendError> {
        Ok(self.0.lock().unwrap().everyone.get(&uuid).copied())
    }

    async fn remove_share(&self, uuid: InstanceId, user_id: UserId) -> Result<(), BackendError> {
        let mut data = self.0.lock().unwrap();
        if data
            .shares
            .get(&uuid)
            .is_some_and(|shares| shares.iter().any(|share| share.user_id == user_id))
        {
            data.removed_shares.push((uuid, user_id));
            Ok(())
        } else {
            Err(not_found())
        }
    }

    async fn shares_for(&self, uuid: InstanceId) -> Result<Vec<Share>, BackendError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .shares
            .get(&uuid)
            .cloned()
            .unwrap_or_default())
    }

    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BackendError> {
        let mut data = self.0.lock().unwrap();
        // Like the store: a fingerprint is registered once (SPEC 13).
        if data
            .added_keys
            .iter()
            .any(|key| key.fingerprint == fingerprint)
        {
            return Err(BackendError::from(StoreError::SshKeyTaken));
        }
        data.added_keys.push(SshKey {
            id: 0,
            user_id,
            public_key: public_key.into(),
            fingerprint: fingerprint.into(),
            comment: comment.into(),
            created_at: test_time(),
        });
        Ok(data.added_keys.len() as i64)
    }

    async fn ssh_keys_for_user(&self, _user_id: UserId) -> Result<Vec<SshKey>, BackendError> {
        Ok(self.0.lock().unwrap().keys.clone())
    }

    async fn delete_ssh_key(&self, _user_id: UserId, key_id: i64) -> Result<(), BackendError> {
        let mut data = self.0.lock().unwrap();
        if data.keys.iter().any(|key| key.id == key_id) {
            data.deleted_keys.push(key_id);
            Ok(())
        } else {
            Err(not_found())
        }
    }

    async fn image_status(&self) -> Result<Vec<ImageStatus>, BackendError> {
        Ok(self.0.lock().unwrap().images.clone())
    }
}

#[derive(Clone)]
enum Failure {
    Cooldown { name: String, remaining: Duration },
    Capacity,
}

#[derive(Default)]
struct LifecycleData {
    failure: Option<Failure>,
    stop_result: Option<StopResult>,
    created: Vec<CreateRequest>,
    started: Vec<String>,
    stopped: Vec<String>,
    restarted: Vec<String>,
    removed: Vec<String>,
    renamed: Vec<(String, String)>,
    copied: Vec<CreateRequest>,
    resized: Vec<ResizeRequest>,
    consoled: Vec<String>,
    set_port: Option<(InstanceId, u16)>,
    set_visibility: Option<(InstanceId, Visibility)>,
}

#[derive(Default)]
struct FakeLifecycle(Mutex<LifecycleData>);

impl FakeLifecycle {
    fn failure(&self) -> Option<BackendError> {
        self.0
            .lock()
            .unwrap()
            .failure
            .clone()
            .map(|failure| match failure {
                Failure::Cooldown { name, remaining } => {
                    BackendError::from(StoreError::NameCooldown { name, remaining })
                }
                Failure::Capacity => BackendError::from(StoreError::Capacity {
                    resource: "memory",
                    used: 6144,
                    requested: 4096,
                    limit: 8192,
                }),
            })
    }
}

#[async_trait]
impl Lifecycle for FakeLifecycle {
    async fn create(&self, request: CreateRequest) -> Result<Instance, BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0.lock().unwrap().created.push(request.clone());
        Ok(instance(
            test_uuid(&request.name),
            &request.name,
            request.owner_id,
            State::Starting,
            "10.100.0.2",
            request.vcpu,
            request.memory_mib,
            request.disk_gib,
            Visibility::Off,
        ))
    }

    async fn start(&self, instance: Instance) -> Result<(), BackendError> {
        self.0.lock().unwrap().started.push(instance.name);
        if let Some(error) = self.failure() {
            Err(error)
        } else {
            Ok(())
        }
    }

    async fn stop(&self, instance: Instance) -> Result<StopResult, BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let mut data = self.0.lock().unwrap();
        data.stopped.push(instance.name);
        Ok(data.stop_result.unwrap_or(StopResult::Graceful))
    }

    async fn restart(&self, instance: Instance) -> Result<(), BackendError> {
        self.0.lock().unwrap().restarted.push(instance.name);
        if let Some(error) = self.failure() {
            Err(error)
        } else {
            Ok(())
        }
    }

    async fn remove(&self, instance: Instance) -> Result<(), BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0.lock().unwrap().removed.push(instance.name);
        Ok(())
    }

    async fn rename(&self, instance: Instance, new_name: &str) -> Result<(), BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0
            .lock()
            .unwrap()
            .renamed
            .push((instance.name, new_name.into()));
        Ok(())
    }

    async fn copy(
        &self,
        _source: Instance,
        request: CreateRequest,
    ) -> Result<Instance, BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0.lock().unwrap().copied.push(request.clone());
        Ok(instance(
            test_uuid("copy"),
            &request.name,
            request.owner_id,
            State::Stopped,
            "10.100.0.3",
            request.vcpu,
            request.memory_mib,
            request.disk_gib,
            Visibility::Off,
        ))
    }

    async fn resize(
        &self,
        _instance: Instance,
        request: ResizeRequest,
    ) -> Result<HardwareState, BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let restart = request.restart;
        self.0.lock().unwrap().resized.push(request);
        Ok(if restart {
            HardwareState::Current
        } else {
            HardwareState::RestartPending
        })
    }

    async fn console(
        &self,
        instance: Instance,
        _rw: &mut dyn ReadWrite,
    ) -> Result<(), BackendError> {
        self.0.lock().unwrap().consoled.push(instance.name);
        if let Some(error) = self.failure() {
            Err(error)
        } else {
            Ok(())
        }
    }

    async fn set_http_port(&self, instance: Instance, port: u16) -> Result<(), BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0.lock().unwrap().set_port = Some((instance.uuid, port));
        Ok(())
    }

    async fn set_visibility(
        &self,
        instance: Instance,
        visibility: Visibility,
    ) -> Result<(), BackendError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        self.0.lock().unwrap().set_visibility = Some((instance.uuid, visibility));
        Ok(())
    }
}

fn not_found() -> BackendError {
    BackendError::from(StoreError::NotFound)
}

fn test_time() -> OffsetDateTime {
    time::macros::datetime!(2026-08-10 12:00 UTC)
}

struct FixedClock;

impl bento_types::Clock for FixedClock {
    fn now(&self) -> OffsetDateTime {
        test_time()
    }
}

fn user(id: i64, name: &str) -> User {
    User {
        id: UserId(id),
        name: name.into(),
        email: format!("{name}@example.com"),
        oidc_subject: None,
        subnet: format!("10.100.{}.0/24", id - 1).parse().unwrap(),
        created_at: test_time(),
    }
}

#[allow(clippy::too_many_arguments)]
fn instance(
    uuid: InstanceId,
    name: &str,
    owner_id: UserId,
    state: State,
    address: &str,
    vcpu: u32,
    memory_mib: u64,
    disk_gib: u64,
    visibility: Visibility,
) -> Instance {
    Instance {
        uuid,
        name: name.into(),
        owner_id,
        host_id: HostId(1),
        image_name: "debian-13".into(),
        arch: Arch::X86_64,
        base_checksum: Checksum::filled(0xaa),
        state,
        hardware: HardwareState::Current,
        desired_state: if state == State::Stopped {
            DesiredState::Stopped
        } else {
            DesiredState::Running
        },
        address: address.parse().unwrap(),
        mac: MacAddr::from_octets([0; 6]),
        vcpu,
        memory_mib,
        disk_gib,
        nested: false,
        ksm: true,
        http_port: 80,
        visibility,
        created_at: test_time(),
        last_seen_at: None,
        slot: None,
    }
}

fn fixture() -> (Arc<FakeStore>, Arc<FakeLifecycle>, Cli) {
    let alice = user(1, "alice");
    let bob = user(2, "bob");
    let mut web = instance(
        test_uuid("web"),
        "web",
        UserId(1),
        State::Running,
        "10.100.0.2",
        2,
        2048,
        20,
        Visibility::Off,
    );
    web.last_seen_at = Some(test_time() - time::Duration::hours(3));
    let mut db = instance(
        test_uuid("db"),
        "db",
        UserId(1),
        State::Stopped,
        "10.100.0.3",
        4,
        4096,
        40,
        Visibility::Public,
    );
    db.base_checksum = Checksum::filled(0xbb);
    db.arch = Arch::Aarch64;
    let theirs = instance(
        test_uuid("theirs"),
        "theirs",
        UserId(2),
        State::Stopped,
        "10.100.1.2",
        1,
        1024,
        10,
        Visibility::Off,
    );
    let store = Arc::new(FakeStore(Mutex::new(StoreData {
        users: HashMap::from([(UserId(1), alice), (UserId(2), bob)]),
        instances: vec![web, db, theirs],
        access: HashMap::from([(test_uuid("theirs"), vec![UserId(1)])]),
        ..StoreData::default()
    })));
    let lifecycle = Arc::new(FakeLifecycle::default());
    let cli = Cli::new(
        store.clone(),
        lifecycle.clone(),
        Options {
            domain: Some("bento.example.org".into()),
            instance_domain: "example.org".into(),
            reserved_names: vec!["www".into(), "bento".into()],
            default_image: Some("debian-13".into()),
            clock: Arc::new(FixedClock),
            ..Options::default()
        },
    );
    (store, lifecycle, cli)
}

async fn run(cli: &Cli, acting_user: User, input: &str, args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
    let mut input = Cursor::new(input.as_bytes().to_vec());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = cli
        .run(acting_user, &args, &mut input, &mut output, &mut error)
        .await;
    (
        code,
        String::from_utf8(output).unwrap(),
        String::from_utf8(error).unwrap(),
    )
}

#[tokio::test]
async fn new_flags_and_defaults() {
    for (args, expected) in [
        (
            vec!["new", "box"],
            CreateRequest {
                owner_id: UserId(1),
                name: "box".into(),
                image: "debian-13".into(),
                arch: None,
                vcpu: 2,
                memory_mib: 2048,
                disk_gib: 20,
                nested: false,
                ksm: true,
            },
        ),
        (
            vec![
                "new",
                "--image",
                "ubuntu-lts",
                "--arch",
                "aarch64",
                "--memory",
                "4G",
                "--cpu",
                "8",
                "--disk",
                "50G",
                "--nested",
                "--no-ksm",
                "box",
            ],
            CreateRequest {
                owner_id: UserId(1),
                name: "box".into(),
                image: "ubuntu-lts".into(),
                arch: Some(Arch::Aarch64),
                vcpu: 8,
                memory_mib: 4096,
                disk_gib: 50,
                nested: true,
                ksm: false,
            },
        ),
    ] {
        let (_, lifecycle, cli) = fixture();
        let (code, output, error) = run(&cli, user(1, "alice"), "", &args).await;
        assert_eq!(code, 0, "{error}");
        assert_eq!(lifecycle.0.lock().unwrap().created, vec![expected]);
        assert!(output.contains("created box"));
    }
}

#[tokio::test]
async fn new_rejects_bad_input() {
    for (args, expected_code, expected_error) in [
        (vec!["new"], 2, "usage"),
        (vec!["new", "Bad_Name"], 1, "lowercase"),
        (vec!["new", "bento"], 1, "reserved"),
        (vec!["new", "--memory", "lots", "box"], 1, "memory"),
        (vec!["new", "--cpu", "0", "box"], 1, "--cpu"),
        (
            vec!["new", "--arch", "arm", "box"],
            2,
            "--arch must be x86_64 or aarch64",
        ),
    ] {
        let (_, lifecycle, cli) = fixture();
        let (code, _, error) = run(&cli, user(1, "alice"), "", &args).await;
        assert_eq!(code, expected_code, "{error}");
        assert!(error.contains(expected_error), "{error}");
        assert!(lifecycle.0.lock().unwrap().created.is_empty());
    }
}

#[tokio::test]
async fn new_reports_cooldown() {
    let (_, lifecycle, cli) = fixture();
    lifecycle.0.lock().unwrap().failure = Some(Failure::Cooldown {
        name: "web".into(),
        remaining: Duration::from_secs(90 * 60),
    });
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["new", "web"]).await;
    assert_eq!(code, 1);
    for value in ["\"web\"", "released by another user", "cooldown", "1h30m"] {
        assert!(error.contains(value), "{error}");
    }
}

#[tokio::test]
async fn new_reports_a_full_host() {
    let (_, lifecycle, cli) = fixture();
    lifecycle.0.lock().unwrap().failure = Some(Failure::Capacity);
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["new", "box"]).await;
    assert_eq!(code, 1);
    assert!(
        error.contains("the host has no room") && error.contains("memory limit is 8192"),
        "{error}"
    );
}

#[tokio::test]
async fn rm_confirmation() {
    for (input, args, expected_code, removed, prompted) in [
        ("n\n", vec!["rm", "web"], 1, false, true),
        ("", vec!["rm", "web"], 1, false, true),
        ("y\n", vec!["rm", "web"], 0, true, true),
        ("", vec!["rm", "--force", "web"], 0, true, false),
    ] {
        let (_, lifecycle, cli) = fixture();
        let (code, output, _) = run(&cli, user(1, "alice"), input, &args).await;
        assert_eq!(code, expected_code);
        assert_eq!(!lifecycle.0.lock().unwrap().removed.is_empty(), removed);
        assert_eq!(output.contains("delete instance \"web\"?"), prompted);
    }
}

#[tokio::test]
async fn rename_confirmation_gating() {
    for (args, input, expected_code, renamed, prompted) in [
        (vec!["rename", "web", "web2"], "", 0, true, false),
        (vec!["rename", "db", "db2"], "n\n", 1, false, true),
        (vec!["rename", "db", "db2"], "yes\n", 0, true, true),
    ] {
        let (_, lifecycle, cli) = fixture();
        let (code, output, _) = run(&cli, user(1, "alice"), input, &args).await;
        assert_eq!(code, expected_code);
        assert_eq!(!lifecycle.0.lock().unwrap().renamed.is_empty(), renamed);
        if prompted {
            for fact in [
                "https://db.example.org/ stops working",
                "no redirect",
                "SSH user name changes",
            ] {
                assert!(output.contains(fact), "{output}");
            }
        } else {
            assert!(!output.contains("[y/N]"));
        }
    }
}

#[tokio::test]
async fn rename_propagates_cooldown() {
    let (_, lifecycle, cli) = fixture();
    lifecycle.0.lock().unwrap().failure = Some(Failure::Cooldown {
        name: "web2".into(),
        remaining: Duration::from_secs(24 * 3600),
    });
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["rename", "web", "web2"]).await;
    assert_eq!(code, 1);
    assert!(
        error.contains("cooldown") && error.contains("24h"),
        "{error}"
    );
}

#[tokio::test]
async fn authorization() {
    for (acting_user, args, expected) in [
        (
            user(2, "bob"),
            vec!["start", "web"],
            "no such instance or no access: web",
        ),
        (
            user(1, "alice"),
            vec!["start", "ghost"],
            "no such instance or no access: ghost",
        ),
        (
            user(1, "alice"),
            vec!["rm", "--force", "theirs"],
            "only the owner",
        ),
        // Alice can connect to "theirs". Changing it takes manage
        // (SPEC 13.6); deleting and sharing it take the owner.
        (
            user(1, "alice"),
            vec!["rename", "theirs", "mine"],
            "you need manage access",
        ),
        (
            user(1, "alice"),
            vec!["visibility", "theirs", "public"],
            "you need manage access",
        ),
        (
            user(1, "alice"),
            vec!["start", "theirs"],
            "you need manage access",
        ),
        (
            user(1, "alice"),
            vec!["share", "theirs", "bob"],
            "only the owner",
        ),
    ] {
        let (_, lifecycle, cli) = fixture();
        let (code, _, error) = run(&cli, acting_user, "", &args).await;
        assert_eq!(code, 1);
        assert!(error.contains(expected), "{error}");
        let data = lifecycle.0.lock().unwrap();
        assert!(data.started.is_empty() && data.removed.is_empty() && data.renamed.is_empty());
    }
}

#[tokio::test]
async fn a_user_with_manage_can_start_but_not_delete_or_share() {
    let (store, lifecycle, cli) = fixture();
    store
        .0
        .lock()
        .unwrap()
        .levels
        .insert((test_uuid("theirs"), UserId(1)), Access::Manage);
    for args in [
        vec!["rm", "--force", "theirs"],
        vec!["share", "theirs", "bob"],
    ] {
        let (code, _, error) = run(&cli, user(1, "alice"), "", &args).await;
        assert_eq!(code, 1, "{args:?}");
        assert!(error.contains("only the owner"), "{error}");
    }
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["start", "theirs"]).await;
    assert_eq!(code, 0, "{error}");
    assert_eq!(lifecycle.0.lock().unwrap().started, ["theirs"]);
    assert!(output.contains("theirs is starting"));
}

#[tokio::test]
async fn start_already_running() {
    let (_, lifecycle, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["start", "web"]).await;
    assert_eq!(code, 0);
    assert!(output.contains("already running"));
    assert!(lifecycle.0.lock().unwrap().started.is_empty());
}

#[tokio::test]
async fn stop_reports_path() {
    for (result, expected) in [
        (StopResult::Graceful, "shut down after the ACPI request"),
        (StopResult::Forced, "forced off"),
        (StopResult::AlreadyStopped, "already stopped"),
    ] {
        let (_, lifecycle, cli) = fixture();
        lifecycle.0.lock().unwrap().stop_result = Some(result);
        let (code, output, _) = run(&cli, user(1, "alice"), "", &["stop", "web"]).await;
        assert_eq!(code, 0);
        assert!(output.contains(expected), "{output}");
    }
}

#[tokio::test]
async fn copy_requires_stopped_source() {
    let (_, lifecycle, cli) = fixture();
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["cp", "web", "web2"]).await;
    assert_eq!(code, 1);
    assert!(error.contains("must be stopped"));
    assert!(lifecycle.0.lock().unwrap().copied.is_empty());
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["cp", "db", "db2"]).await;
    assert_eq!(code, 0, "{error}");
    let copied = lifecycle.0.lock().unwrap().copied.clone();
    assert_eq!(copied[0].name, "db2");
    assert_eq!(copied[0].arch, Some(Arch::Aarch64));
    assert_eq!(
        (copied[0].vcpu, copied[0].memory_mib, copied[0].disk_gib),
        (4, 4096, 40)
    );
    assert!(output.contains("created db2 from db"));
}

#[tokio::test]
async fn resize() {
    let (_, lifecycle, cli) = fixture();
    let (code, output, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["resize", "--memory", "8G", "--cpu", "4", "web"],
    )
    .await;
    assert_eq!(code, 0, "{error}");
    assert!(
        output.contains("keeps its old size until you run: restart web"),
        "{output}"
    );
    assert_eq!(
        lifecycle.0.lock().unwrap().resized,
        [ResizeRequest {
            vcpu: Some(4),
            memory_mib: Some(8192),
            disk_gib: None,
            nested: None,
            restart: false,
        }]
    );

    let (_, lifecycle, cli) = fixture();
    let (code, output, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["resize", "--cpu", "4", "--restart", "web"],
    )
    .await;
    assert_eq!(code, 0, "{error}");
    assert!(
        output.contains("restarting web with its new size"),
        "{output}"
    );
    assert!(!output.contains("old size"), "{output}");
    assert!(lifecycle.0.lock().unwrap().resized[0].restart);

    let (_, lifecycle, cli) = fixture();
    let (code, _, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["resize", "--disk", "10", "web"],
    )
    .await;
    assert_eq!(code, 1);
    assert!(error.contains("can only grow"));
    assert!(lifecycle.0.lock().unwrap().resized.is_empty());

    let (_, _, cli) = fixture();
    assert_eq!(
        run(&cli, user(1, "alice"), "", &["resize", "web"]).await.0,
        2
    );
    assert_eq!(
        run(
            &cli,
            user(1, "alice"),
            "",
            &["resize", "--nested", "--no-nested", "web"]
        )
        .await
        .0,
        2
    );
}

#[tokio::test]
async fn ls_output() {
    let (store, _, cli) = fixture();
    store.0.lock().unwrap().shared = vec![instance(
        test_uuid("theirs"),
        "theirs",
        UserId(2),
        State::Stopped,
        "10.100.1.2",
        0,
        0,
        0,
        Visibility::Off,
    )];
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["ls"]).await;
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        output,
        "NAME  STATE    ADDRESS     IMAGE      ARCH     VISIBILITY  LAST USE\n\
db    stopped  10.100.0.3  debian-13  aarch64  public      never\n\
web   running  10.100.0.2  debian-13  x86_64   off         3h ago\n\
\nshared with you:\n\
NAME    STATE    ADDRESS     OWNER  LAST USE\n\
theirs  stopped  10.100.1.2  bob    never\n"
    );
}

#[tokio::test]
async fn ls_names_an_instance_that_waits_for_a_restart() {
    let (store, _, cli) = fixture();
    for row in store.0.lock().unwrap().instances.iter_mut() {
        if row.name == "web" {
            row.hardware = HardwareState::RestartPending;
        }
    }
    let (_, output, _) = run(&cli, user(1, "alice"), "", &["ls"]).await;
    assert!(
        output.ends_with("web runs with its old size until you run: restart web\n"),
        "{output}"
    );
    assert_eq!(output.matches("old size").count(), 1, "{output}");
}

#[tokio::test]
async fn images_output() {
    let (store, _, cli) = fixture();
    store.0.lock().unwrap().images = vec![
        ImageStatus {
            name: "ubuntu-lts".into(),
            arches: Vec::new(),
        },
        ImageStatus {
            name: "debian-13".into(),
            arches: vec![
                ArchStatus {
                    arch: Arch::X86_64,
                    url: "https://example.org/d-amd64".into(),
                    pinned: None,
                    holders: vec![
                        ImageHolder {
                            host: "alpha".into(),
                            checksum: Checksum::filled(0xaa),
                        },
                        ImageHolder {
                            host: "beta".into(),
                            checksum: Checksum::filled(0xaa),
                        },
                    ],
                    older_instances: 1,
                },
                ArchStatus {
                    arch: Arch::Aarch64,
                    url: "https://example.org/d-arm64".into(),
                    pinned: Some(Checksum::filled(0xcc)),
                    holders: Vec::new(),
                    older_instances: 0,
                },
            ],
        },
    ];
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["images"]).await;
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        output,
        "IMAGE       ARCH     SOURCE                       PIN             HOLDERS                                    OLDER\n\
debian-13   x86_64   https://example.org/d-amd64  no              alpha sha256-aaaaaaa, beta sha256-aaaaaaa  1\n\
debian-13   aarch64  https://example.org/d-arm64  sha256-ccccccc  none                                       0\n\
ubuntu-lts  -        retired                      -               -                                          -\n"
    );
}

#[tokio::test]
async fn port() {
    let (_, lifecycle, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["port", "web", "3456"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        lifecycle.0.lock().unwrap().set_port,
        Some((test_uuid("web"), 3456))
    );
    assert!(output.contains("now 3456"));
    for bad in ["0", "65536", "-1", "http"] {
        let (code, _, error) = run(&cli, user(1, "alice"), "", &["port", "web", bad]).await;
        assert_eq!(code, 1);
        assert!(error.contains("not a port"));
    }
}

#[tokio::test]
async fn visibility() {
    let (_, lifecycle, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["visibility", "web", "public"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        lifecycle.0.lock().unwrap().set_visibility,
        Some((test_uuid("web"), Visibility::Public))
    );
    assert!(output.contains("anyone can reach https://web.example.org/"));
    assert_eq!(
        run(&cli, user(1, "alice"), "", &["visibility", "web", "hidden"])
            .await
            .0,
        2
    );
}

#[tokio::test]
async fn share() {
    let (store, _, cli) = fixture();
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["share", "web", "bob"]).await;
    assert_eq!(code, 0, "{error}");
    // Without --level a share is what it was before levels: connect.
    assert_eq!(
        store.0.lock().unwrap().added_shares,
        [(test_uuid("web"), UserId(2), Access::Connect)]
    );
    assert!(output.contains("bob can connect to web"), "{output}");

    let (store, _, cli) = fixture();
    let (code, output, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--level", "manage", "web", "bob"],
    )
    .await;
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        store.0.lock().unwrap().added_shares,
        [(test_uuid("web"), UserId(2), Access::Manage)]
    );
    assert!(output.contains("bob can manage web"), "{output}");
    let (code, _, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--level", "root", "web", "bob"],
    )
    .await;
    assert_eq!(code, 1);
    assert!(error.contains("not a level"), "{error}");

    // Everyone: set, list, and end.
    let (store, _, cli) = fixture();
    let (code, output, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--everyone", "--level", "visit", "web"],
    )
    .await;
    assert_eq!(code, 0, "{error}");
    assert!(output.contains("everyone can visit web"), "{output}");
    assert_eq!(
        store.0.lock().unwrap().everyone.get(&test_uuid("web")),
        Some(&Access::Visit)
    );
    let (_, output, _) = run(&cli, user(1, "alice"), "", &["share", "web"]).await;
    assert!(
        output.contains("(everyone)") && output.contains("visit"),
        "{output}"
    );
    let (code, output, _) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--revoke", "--everyone", "web"],
    )
    .await;
    assert_eq!(code, 0);
    assert!(
        output.contains("no longer shared with everyone"),
        "{output}"
    );
    assert!(store.0.lock().unwrap().everyone.is_empty());
    // --everyone takes no user name.
    let (code, _, _) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--everyone", "web", "bob"],
    )
    .await;
    assert_eq!(code, 2);

    let (store, _, cli) = fixture();
    store.0.lock().unwrap().shares.insert(
        test_uuid("web"),
        vec![Share {
            instance_uuid: test_uuid("web"),
            user_id: UserId(2),
            level: Access::Connect,
            created_at: test_time(),
        }],
    );
    let (code, output, _) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--revoke", "web", "bob"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(store.0.lock().unwrap().removed_shares.len(), 1);
    assert!(output.contains("no longer has access"));

    let (_, _, cli) = fixture();
    let (code, _, error) = run(
        &cli,
        user(1, "alice"),
        "",
        &["share", "--revoke", "web", "bob"],
    )
    .await;
    assert_eq!(code, 1);
    assert!(error.contains("has no share"));
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["share", "web", "mallory"]).await;
    assert_eq!(code, 1);
    assert!(error.contains("no such user: mallory"));
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["share", "web", "alice"]).await;
    assert_eq!(code, 1);
    assert!(error.contains("you own"));
}

#[tokio::test]
async fn ssh_key_add_list_remove() {
    let line =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti laptop";
    let expected = PublicKey::from_openssh(line)
        .unwrap()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let (store, _, cli) = fixture();
    let (code, output, error) = run(&cli, user(1, "alice"), "", &["ssh-key", "add", line]).await;
    assert_eq!(code, 0, "{error}");
    {
        let data = store.0.lock().unwrap();
        assert_eq!(data.added_keys.len(), 1);
        assert_eq!(
            (
                data.added_keys[0].fingerprint.as_str(),
                data.added_keys[0].comment.as_str(),
                data.added_keys[0].user_id
            ),
            (expected.as_str(), "laptop", UserId(1))
        );
    }
    assert!(output.contains(&expected));

    // A second registration of the same key is refused with a clear line.
    let (code, _, error) = run(&cli, user(2, "bob"), "", &["ssh-key", "add", line]).await;
    assert_eq!(code, 1);
    assert!(error.contains("already registered"), "{error}");
    assert_eq!(store.0.lock().unwrap().added_keys.len(), 1);

    let (store2, _, cli2) = fixture();
    assert_eq!(
        run(
            &cli2,
            user(1, "alice"),
            &format!("{line}\n"),
            &["ssh-key", "add"]
        )
        .await
        .0,
        0
    );
    assert_eq!(store2.0.lock().unwrap().added_keys.len(), 1);
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["ssh-key", "add", "not a key"]).await;
    assert_eq!(code, 1);
    assert!(error.contains("authorized_keys"));

    store.0.lock().unwrap().keys = vec![SshKey {
        id: 7,
        user_id: UserId(1),
        public_key: line.into(),
        fingerprint: expected.clone(),
        comment: "laptop".into(),
        created_at: test_time(),
    }];
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["ssh-key", "list"]).await;
    assert_eq!(code, 0);
    assert!(output.contains(&expected) && output.contains('7'));
    assert_eq!(
        run(&cli, user(1, "alice"), "", &["ssh-key", "remove", "7"])
            .await
            .0,
        0
    );
    assert_eq!(store.0.lock().unwrap().deleted_keys, [7]);
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["ssh-key", "remove", "99"]).await;
    assert_eq!(code, 1);
    assert!(error.contains("no key with id 99"));
}

#[tokio::test]
async fn whoami() {
    let (_, _, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["whoami"]).await;
    assert_eq!(code, 0);
    for expected in ["alice", "alice@example.com", "10.100.0.0/24"] {
        assert!(output.contains(expected), "{output}");
    }
    // No per-user limit is reported anywhere (SPEC 8.1).
    assert!(!output.contains("quota"), "{output}");
}

#[tokio::test]
async fn console() {
    let (_, lifecycle, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &["console", "web"]).await;
    assert_eq!(code, 0);
    assert_eq!(lifecycle.0.lock().unwrap().consoled, ["web"]);
    assert!(output.contains("attached to web"));
}

#[tokio::test]
async fn unknown_command() {
    let (_, _, cli) = fixture();
    let (code, _, error) = run(&cli, user(1, "alice"), "", &["destroy", "web"]).await;
    assert_eq!(code, 2);
    assert!(error.contains("unknown command \"destroy\""));
}

#[tokio::test]
async fn help_on_no_args() {
    let (_, _, cli) = fixture();
    let (code, output, _) = run(&cli, user(1, "alice"), "", &[]).await;
    assert_eq!(code, 0);
    assert!(output.contains("ssh bento.example.org <command>"));
}

/// Rebuilds the expected help layout from the command table and compares it,
/// so a lost indent or a stranded description shows up as a diff.
#[tokio::test]
async fn help_lines_up_in_one_column() {
    let (_, _, cli) = fixture();
    let (_, output, _) = run(&cli, user(1, "alice"), "", &[]).await;

    let indent = super::HELP_INDENT;
    let width = super::HELP_USAGE_WIDTH;
    let mut expected = String::new();
    for (usage, description) in super::Command::ALL.map(super::Command::help) {
        if usage.len() <= width {
            expected.push_str(&format!("{indent}{usage:<width$}{description}\n"));
        } else {
            expected.push_str(&format!("{indent}{usage}\n"));
            expected.push_str(&format!("{indent}{:<width$}{description}\n", ""));
        }
    }

    let body = output.split_once("\n\n").expect("header and body").1;
    assert_eq!(body, expected);

    // The alignment the layout exists for: descriptions share one column,
    // and the entries too wide for it still have theirs.
    let column = indent.len() + width;
    for line in body.lines() {
        assert!(line.starts_with(indent), "line lost its indent: {line:?}");
        let Some(description) = line.get(column..).filter(|rest| !rest.is_empty()) else {
            continue;
        };
        // A usage wider than the column sits alone on its line and has no gap.
        if line[..column].trim().len() <= width && line.trim_start().contains("  ") {
            assert!(
                !description.starts_with(' '),
                "description is not flush at column {column}: {line:?}"
            );
        }
    }
    assert!(body.contains("create an instance"));
}

/// The published URL follows the instance domain while the SSH host stays on
/// the control plane (SPEC 10.1).
#[tokio::test]
async fn visibility_message_uses_the_instance_domain() {
    let (_, _, cli) = fixture();
    let (code, out, error) =
        run(&cli, user(1, "alice"), "", &["visibility", "web", "public"]).await;
    assert_eq!(code, 0, "{error}");
    assert!(out.contains("https://web.example.org/"), "{out}");
    assert!(!out.contains("bento.example.org"), "{out}");

    let (code, out, error) = run(&cli, user(1, "alice"), "", &["ls"]).await;
    assert_eq!(code, 0, "{error}");
    let _ = out;
}

#[test]
fn every_command_parses_from_its_own_name_and_has_a_help_line() {
    for command in Command::ALL {
        assert_eq!(Command::parse(command.name()), Some(command));
        assert!(command.help().0.starts_with(command.name()), "{command:?}");
    }
    assert_eq!(Command::parse("help"), None);
    assert_eq!(Command::parse("LS"), None);
}

#[test]
fn fail_words_each_backend_error() {
    let cases: Vec<(BackendError, &str)> = vec![
        (
            StoreError::NameCooldown {
                name: "web".into(),
                remaining: std::time::Duration::from_secs(3 * 3600),
            }
            .into(),
            "bento: the name \"web\" was released by another user and is in cooldown; try again in 3h\n",
        ),
        (
            StoreError::Capacity {
                resource: "memory",
                used: 1,
                requested: 2,
                limit: 2,
            }
            .into(),
            "bento: the host has no room: the memory limit is 2, 1 provisioned, 2 requested\n",
        ),
        (
            StoreError::SshKeyTaken.into(),
            "bento: that SSH key is already registered\n",
        ),
        (
            StoreError::NameTaken.into(),
            "bento: that name is taken by an existing instance\n",
        ),
        (StoreError::NotFound.into(), "bento: not found\n"),
        (BackendError::other("disk on fire"), "bento: disk on fire\n"),
    ];
    for (error, expected) in cases {
        let mut input: &[u8] = b"";
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut env = Env {
            user: user(1, "amber"),
            args: &[],
            input: &mut input,
            out: &mut out,
            err: &mut err,
        };
        assert_eq!(env.fail(error), 1);
        assert_eq!(String::from_utf8(err).unwrap(), expected);
    }
}

#[tokio::test]
async fn flags_work_where_the_help_puts_them() {
    for args in [
        &["rm", "web", "--force"][..],
        &["new", "api", "--image", "debian-13", "--cpu", "4"],
        &["resize", "web", "--memory", "8G", "--restart"],
        &["resize", "--memory", "8G", "web", "--restart"],
        &["share", "web", "bob", "--level", "manage"],
    ] {
        let (_, _, cli) = fixture();
        let (code, output, error) = run(&cli, user(1, "alice"), "", args).await;
        assert_eq!(code, 0, "{args:?}: {output}{error}");
    }
}
