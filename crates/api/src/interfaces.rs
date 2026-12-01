use std::error::Error as StdError;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use bento_store::Usage;
use bento_types::{HostId, Instance, InstanceId, Share, SshKey, User, UserId, Visibility};

/// An error returned through a consumer-side interface.
pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;

/// An error whose producer chooses the HTTP response status.
///
/// Lifecycle and authentication implementations use this when a failure has
/// a meaningful client-facing status. Errors without this wrapper receive the
/// safe default of HTTP 500.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct StatusError {
    status: StatusCode,
    message: String,
}

/// Persistence failures whose response carries structured or stable API
/// semantics. The binary maps corresponding data-layer errors into these
/// variants when wiring [`Store`] and [`Lifecycle`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("store: not found")]
    NotFound,
    #[error("store: name is taken by an existing instance")]
    NameTaken,
    /// The fingerprint is already registered (SPEC 13).
    #[error("store: that SSH key is already registered")]
    SshKeyTaken,
    /// Every runner refused the request (MULTI-NODE 12).
    #[error("store: no runner can take this instance: {reasons}")]
    NoPlacement { reasons: String },
    /// A create or resize would provision more than the host holds
    /// (SPEC 6.1). There is no per-user limit to report.
    #[error(
        "store: the host has no room: the {resource} limit is {limit}, {used} provisioned, {requested} requested"
    )]
    Capacity {
        resource: String,
        used: u64,
        requested: u64,
        limit: u64,
    },
    #[error(
        "store: name {name:?} was released by another user and is in cooldown for another {remaining:?}"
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
    async fn user_by_id(&self, id: UserId) -> Result<User, BoxError>;
    async fn user_by_name(&self, name: &str) -> Result<User, BoxError>;
    /// Every account, sorted by name.
    async fn users(&self) -> Result<Vec<User>, BoxError>;
    async fn usage_for(&self, user_id: UserId) -> Result<Usage, BoxError>;

    async fn instance(&self, uuid: InstanceId) -> Result<Instance, BoxError>;
    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BoxError>;
    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, BoxError>;
    async fn instances(&self) -> Result<Vec<Instance>, BoxError>;

    async fn add_share(&self, instance_uuid: InstanceId, user_id: UserId) -> Result<(), BoxError>;
    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), BoxError>;
    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, BoxError>;

    async fn images(&self) -> Result<Vec<bento_types::Image>, BoxError>;
    /// Per image and architecture: sources, holders, and instances on an
    /// older version (SPEC 15).
    async fn image_status(&self) -> Result<Vec<bento_types::ImageStatus>, BoxError>;
    /// The architectures of the machines that take new instances.
    async fn fleet_arches(&self) -> Result<Vec<bento_types::Arch>, BoxError>;

    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BoxError>;
    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, BoxError>;
    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), BoxError>;

    /// Writes a consistent snapshot with the SQLite backup API (SPEC 12.1).
    /// `destination` must not exist.
    async fn dump_db(&self, destination: &Path) -> Result<(), BoxError>;
}

/// What the dashboard sends to create an instance. Zero resource values mean
/// "use the operator default"; the lifecycle layer applies those defaults.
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
}

/// The consumer-side view of instance lifecycle orchestration (SPEC 11.1).
/// Every operation touching libvirt, an overlay, the firewall, or cloud-init
/// goes through this interface.
#[async_trait]
pub trait Lifecycle: Send + Sync + 'static {
    async fn create(&self, owner: User, spec: CreateSpec) -> Result<Instance, BoxError>;
    async fn delete(&self, uuid: InstanceId) -> Result<(), BoxError>;
    async fn start(&self, uuid: InstanceId) -> Result<(), BoxError>;
    async fn stop(&self, uuid: InstanceId) -> Result<(), BoxError>;
    async fn restart(&self, uuid: InstanceId) -> Result<(), BoxError>;
    async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<(), BoxError>;
    async fn resize(&self, uuid: InstanceId, spec: ResizeSpec) -> Result<(), BoxError>;

    /// This lives on the lifecycle because a port change must also reload the
    /// nftables table (SPEC 6.3 rule 1).
    async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<(), BoxError>;

    /// This lives here for the same reason: published ports follow visibility,
    /// and SPEC 6.3 reloads the whole table on every change.
    async fn set_visibility(
        &self,
        uuid: InstanceId,
        visibility: Visibility,
    ) -> Result<(), BoxError>;
}

/// Resolves the user behind a request. An error means the request is
/// unauthenticated and the API answers HTTP 401 (SPEC 13).
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    async fn user_from_headers(&self, headers: &HeaderMap) -> Result<User, BoxError>;
}

/// The operator-only route predicate supplied by the binary.
pub type OperatorPredicate = Arc<dyn Fn(&User) -> bool + Send + Sync>;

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

/// Resource measurements behind the dashboard charts (SPEC 14.1). The
/// binary wires the sampler that reads the host and libvirt.
/// [`crate::PlaceholderMetrics`] generates plausible figures instead, for
/// the tests and the dashboard preview server.
#[async_trait]
pub trait Metrics: Send + Sync + 'static {
    /// Returns one series per runner, sorted by host ID (MULTI-NODE 20).
    /// Bento deliberately returns no deployment total. Memory on machines
    /// that cannot share it does not describe a machine that exists.
    async fn hosts(&self, window: std::time::Duration) -> Result<Vec<HostMetrics>, BoxError>;
    async fn instance(
        &self,
        uuid: InstanceId,
        window: std::time::Duration,
    ) -> Result<InstanceMetrics, BoxError>;
    async fn user(&self, user_id: UserId) -> Result<UserMetrics, BoxError>;
}

/// The operator's defaults for a new instance, shown in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateDefaults {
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

/// The browser side of one web terminal (SPEC 14.6).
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
/// joins an SSH session (SPEC 10 steps 7 to 10, SPEC 14.6). The caller has
/// checked the access. The binary wires the SSH frontend; tests use a fake.
#[async_trait]
pub trait Console: Send + Sync + 'static {
    async fn attach(&self, instance: Instance, terminal: ConsoleTerminal) -> ConsoleEnd;
}
