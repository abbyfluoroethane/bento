use std::error::Error as StdError;
use std::path::Path;
use std::pin::Pin;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use bento_store::Usage;
use bento_types::{Access, HostId, Instance, InstanceId, Share, SshKey, User, UserId, Visibility};

/// Why a call through a consumer-side interface failed. The producer picks
/// the variant; [`crate::error_parts`] maps each to one HTTP status.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    /// A persistence failure with its own answer (404, 409).
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A failure whose producer chose the status.
    #[error(transparent)]
    Status(#[from] StatusError),
    /// Anything else. It answers 500.
    #[error(transparent)]
    Other(Box<dyn StdError + Send + Sync + 'static>),
}

impl BackendError {
    /// Wraps a failure that has no status of its own.
    pub fn other(error: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self::Other(error.into())
    }
}

/// An error whose producer chooses the HTTP response status.
///
/// Without it an error answers 500.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct StatusError {
    status: StatusCode,
    message: String,
}

/// Persistence failures with a stable API status. The binary maps the data
/// layer's errors into these when it wires [`Store`] and [`Lifecycle`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found")]
    NotFound,
    #[error("name is taken by an existing instance")]
    NameTaken,
    /// The fingerprint is already registered.
    #[error("that SSH key is already registered")]
    SshKeyTaken,
    /// Every runner refused the request.
    #[error("no runner can take this instance: {reasons}")]
    NoPlacement { reasons: String },
    /// A create or resize would provision more than the host holds. There is no per-user limit to report.
    #[error(
        "the host has no room: the {resource} limit is {limit}, {used} provisioned, {requested} requested"
    )]
    Capacity {
        resource: String,
        used: u64,
        requested: u64,
        limit: u64,
    },
    #[error(
        "name {name:?} was released by another user and is in cooldown for another {remaining:?}"
    )]
    NameCooldown {
        name: String,
        remaining: std::time::Duration,
    },
}

impl StatusError {
    /// Builds an error with an explicit HTTP status.
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    /// Returns the status selected by the producer.
    pub fn http_status(&self) -> StatusCode {
        self.status
    }
}

/// The subset of the data layer that the API reads and writes directly.
/// The binary wires the persistence implementation; tests use a fake.
#[async_trait]
pub trait Store: Send + Sync + 'static {
    async fn user_by_id(&self, id: UserId) -> Result<User, BackendError>;
    async fn user_by_name(&self, name: &str) -> Result<User, BackendError>;
    /// Every account, sorted by name.
    async fn users(&self) -> Result<Vec<User>, BackendError>;
    async fn usage_for(&self, user_id: UserId) -> Result<Usage, BackendError>;

    /// The name of one machine. It is known before the first metrics reading.
    async fn host_name(&self, id: HostId) -> Result<String, BackendError>;

    async fn instance(&self, uuid: InstanceId) -> Result<Instance, BackendError>;
    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BackendError>;
    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, BackendError>;
    async fn instances(&self) -> Result<Vec<Instance>, BackendError>;

    /// The level shares give the user on the instance: the higher of the
    /// user's own share and the share with everyone. It ignores ownership.
    async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>, BackendError>;
    /// Grants a level, or changes the level of a share that exists.
    async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<(), BackendError>;
    /// Shares with every account at a level, or with `None` ends that.
    async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<(), BackendError>;
    async fn everyone_share(
        &self,
        instance_uuid: InstanceId,
    ) -> Result<Option<Access>, BackendError>;
    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), BackendError>;
    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, BackendError>;

    async fn images(&self) -> Result<Vec<bento_types::Image>, BackendError>;
    /// Per image and architecture: sources, holders, and instances on an
    /// older version.
    async fn image_status(&self) -> Result<Vec<bento_types::ImageStatus>, BackendError>;
    /// The architectures of the machines that take new instances.
    async fn fleet_arches(&self) -> Result<Vec<bento_types::Arch>, BackendError>;

    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BackendError>;
    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, BackendError>;
    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), BackendError>;

    /// Writes a consistent snapshot with the SQLite backup API.
    /// `destination` must not exist.
    async fn dump_db(&self, destination: &Path) -> Result<(), BackendError>;
}

/// A new instance, with every default already filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSpec {
    pub name: String,
    pub image: String,
    /// `None` lets placement choose.
    pub arch: Option<bento_types::Arch>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub ksm: bool,
}

/// The full target shape for a resize. The handler fills omitted fields from
/// the current row, so the lifecycle always receives a complete spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeSpec {
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    /// Stops a running instance for the change and starts it again.
    pub restart: bool,
}

/// The consumer-side view of instance lifecycle orchestration.
/// Every operation touching libvirt, an overlay, the firewall, or cloud-init
/// goes through this interface.
#[async_trait]
pub trait Lifecycle: Send + Sync + 'static {
    async fn create(&self, owner: User, spec: CreateSpec) -> Result<Instance, BackendError>;
    async fn delete(&self, uuid: InstanceId) -> Result<(), BackendError>;
    async fn start(&self, uuid: InstanceId) -> Result<(), BackendError>;
    async fn stop(&self, uuid: InstanceId) -> Result<(), BackendError>;
    async fn restart(&self, uuid: InstanceId) -> Result<(), BackendError>;
    async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<(), BackendError>;
    /// Clones the stopped instance `source` into a new one owned by `owner`. The spec keeps the source's image and architecture.
    async fn copy(
        &self,
        owner: User,
        source: InstanceId,
        spec: CreateSpec,
    ) -> Result<Instance, BackendError>;
    async fn resize(&self, uuid: InstanceId, spec: ResizeSpec) -> Result<(), BackendError>;

    /// This lives on the lifecycle because a port change must also reload the
    /// nftables table (rule R1).
    async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<(), BackendError>;

    /// This lives here for the same reason: published ports follow visibility,
    /// and every change reloads the whole table.
    async fn set_visibility(
        &self,
        uuid: InstanceId,
        visibility: Visibility,
    ) -> Result<(), BackendError>;
}

/// Resolves the user behind a request. An error means the request is
/// unauthenticated and the API answers HTTP 401.
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    async fn user_from_headers(&self, headers: &HeaderMap) -> Result<User, BackendError>;
}

/// One sample of a time series: Unix seconds and the value at that time.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Point {
    pub at: i64,
    pub value: f64,
}

/// Host-wide resource figures for the dashboard's front page.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HostMetrics {
    pub host_id: HostId,
    pub host_name: String,
    /// CPU busy time as a percentage of all cores, oldest first.
    pub cpu_pct: Vec<Point>,
    /// Memory in use on the host, oldest first.
    pub memory_used_mib: Vec<Point>,
    pub memory_total_mib: u64,
    /// Real bytes on the storage volume, not virtual disk size.
    pub storage_used_gib: f64,
    pub storage_total_gib: u64,
    /// Logical CPUs on the host, the ceiling for provisioned vCPUs.
    pub cpu_count: u64,
    /// `true` while the figures are generated rather than measured.
    pub placeholder: bool,
}

/// Resource figures for one instance.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct InstanceMetrics {
    /// Guest CPU time as a percentage of the instance's vCPUs, oldest first.
    pub cpu_pct: Vec<Point>,
    /// Guest memory in use, oldest first.
    pub memory_used_mib: Vec<Point>,
    /// Real size of the overlay disk, not its virtual size.
    pub storage_used_gib: f64,
    pub placeholder: bool,
}

/// Aggregate figures for one user's instances, for the operator page.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct UserMetrics {
    pub cpu_pct: f64,
    pub memory_used_mib: u64,
    pub storage_used_gib: f64,
    pub placeholder: bool,
}

/// Resource measurements behind the dashboard charts. The
/// binary wires the sampler that reads the host and libvirt.
/// [`crate::PlaceholderMetrics`] generates plausible figures instead, for
/// the tests and the dashboard preview server.
#[async_trait]
pub trait Metrics: Send + Sync + 'static {
    /// Returns one series per runner, sorted by host ID.
    /// Bento deliberately returns no deployment total. Memory on machines
    /// that cannot share it does not describe a machine that exists.
    async fn hosts(&self, window: std::time::Duration) -> Result<Vec<HostMetrics>, BackendError>;
    async fn instance(
        &self,
        uuid: InstanceId,
        window: std::time::Duration,
    ) -> Result<InstanceMetrics, BackendError>;
    async fn user(&self, user_id: UserId) -> Result<UserMetrics, BackendError>;
}

/// The operator's defaults for a new instance. The form shows them, and a
/// create that leaves a value out gets them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDefaults {
    /// `None` makes every create name its image.
    pub image: Option<String>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
}

/// A terminal size in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: u32,
    pub rows: u32,
}

/// The browser side of one web terminal.
pub struct ConsoleTerminal {
    /// The size of the first PTY.
    pub size: TerminalSize,
    /// Each later size.
    pub resizes: tokio::sync::mpsc::Receiver<TerminalSize>,
    /// Keyboard input from the browser.
    pub input: Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    /// Guest output for the browser.
    pub output: Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    /// Starts a stopped instance. The page sets this only after a click.
    pub start: bool,
}

/// How a web terminal ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleEnd {
    /// The guest shell ended with this exit status.
    Exited(u32),
    /// The control plane could not join the guest. The message is also in
    /// the output.
    Failed(String),
    /// The instance is stopped and the page did not ask to start it.
    NotRunning,
}

/// Joins a web terminal to a shell in an instance, as the SSH frontend
/// joins an SSH session. The caller has
/// checked the access. The binary wires the SSH frontend; tests use a fake.
#[async_trait]
pub trait Console: Send + Sync + 'static {
    async fn attach(&self, instance: Instance, terminal: ConsoleTerminal) -> ConsoleEnd;
}
