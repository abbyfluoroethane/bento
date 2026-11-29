//! Core domain types shared across the Bento crates.
//!
//! The definitions follow SPEC.md sections 11 and 12. This crate holds
//! types only, no behavior beyond parsing and rendering the string enums
//! that reach SQLite, the JSON API, and the command line interface.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Renders an error and its whole `source()` chain as one line, joined
/// with ": ". An error's own text names only its layer, so a message
/// shown to a person or written to a log goes through this to keep the
/// cause.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut current = error.source();
    while let Some(cause) = current {
        let layer = cause.to_string();
        // A transparent wrapper repeats its inner text. Skip that repeat.
        if !text.ends_with(&layer) {
            text.push_str(": ");
            text.push_str(&layer);
        }
        current = cause.source();
    }
    text
}

/// A value that did not name any variant of a string enum.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("types: {value:?} is not a valid {kind}")]
pub struct ParseError {
    /// The name of the enum that rejected the value.
    pub kind: &'static str,
    /// The value that was rejected.
    pub value: String,
}

/// Parses a string enum through its serde form, so the `rename_all`
/// attribute is the one source of the wire names. Each `as_str` must agree
/// with it; a test checks that.
fn parse_wire<T: serde::de::DeserializeOwned>(
    kind: &'static str,
    value: &str,
) -> Result<T, ParseError> {
    use serde::de::IntoDeserializer;
    T::deserialize(IntoDeserializer::<serde::de::value::Error>::into_deserializer(value))
        .map_err(|_| ParseError::new(kind, value))
}

impl ParseError {
    fn new(kind: &'static str, value: &str) -> Self {
        Self {
            kind,
            value: value.to_string(),
        }
    }
}

/// The observed state of an instance. libvirt is authoritative for this
/// value (SPEC 11.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Running,
    Stopped,
    Starting,
    /// The row exists but the domain does not yet. A `create` or `copy`
    /// owns the row until it finishes; the poll must not overwrite this
    /// value and restore must not start the row (SPEC 11.2).
    Provisioning,
}

impl State {
    /// The wire form, as stored in `instances.state`.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Starting => "starting",
            State::Provisioning => "provisioning",
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for State {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("state", s)
    }
}

/// The state the last user action asked for. Bento is authoritative for
/// this value (SPEC 11.1). It never holds `starting`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesiredState {
    Running,
    Stopped,
}

impl DesiredState {
    /// The wire form, as stored in `instances.desired_state`.
    pub fn as_str(self) -> &'static str {
        match self {
            DesiredState::Running => "running",
            DesiredState::Stopped => "stopped",
        }
    }
}

impl fmt::Display for DesiredState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DesiredState {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("desired state", s)
    }
}

/// How the HTTP proxy treats requests for an instance name (SPEC 9.2).
/// The default is [`Visibility::Off`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Off,
    Private,
    Public,
}

impl Visibility {
    /// The wire form, as stored in `instances.visibility`.
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Off => "off",
            Visibility::Private => "private",
            Visibility::Public => "public",
        }
    }
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Visibility {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("visibility", s)
    }
}

/// A CPU architecture, spelled as libvirt and `std::env::consts::ARCH`
/// spell it. Bento runs KVM guests only, so a guest has the architecture
/// of the runner that hosts it (MULTI-NODE 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

impl Arch {
    /// The architecture this binary runs on, or `None` on one Bento does
    /// not support.
    pub fn host() -> Option<Self> {
        std::env::consts::ARCH.parse().ok()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Arch {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("architecture", s)
    }
}

#[cfg(test)]
mod arch_tests {
    use super::*;

    #[test]
    fn arch_round_trips_through_text_and_json() {
        for (arch, text) in [(Arch::X86_64, "x86_64"), (Arch::Aarch64, "aarch64")] {
            assert_eq!(arch.to_string(), text);
            assert_eq!(text.parse::<Arch>().unwrap(), arch);
            assert_eq!(serde_json::to_string(&arch).unwrap(), format!("\"{text}\""));
            assert_eq!(
                serde_json::from_str::<Arch>(&format!("\"{text}\"")).unwrap(),
                arch
            );
        }
    }

    #[test]
    fn arch_rejects_other_spellings() {
        for text in ["", "amd64", "arm64", "X86_64", "riscv64"] {
            let error = text.parse::<Arch>().unwrap_err();
            assert_eq!(error.kind, "architecture");
        }
    }

    #[test]
    fn host_arch_matches_the_build_target() {
        let expected = match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        };
        assert_eq!(Arch::host(), expected);
    }
}

/// One virtual machine. One instance is one libvirt domain. The UUID is
/// the identifier; the name is a label that can change (SPEC 7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    pub uuid: String,
    pub name: String,
    pub owner_id: i64,
    pub host_id: i64,
    pub image_name: String,
    pub base_checksum: Checksum,
    /// The architecture the guest runs, fixed at creation (MULTI-NODE 12).
    pub arch: Arch,
    pub state: State,
    pub desired_state: DesiredState,
    pub address: String,
    pub mac: String,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub ksm: bool,
    pub http_port: u16,
    pub visibility: Visibility,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// The last SSH connection or HTTP request. Bento never acts on this
    /// column; it only helps a user find a forgotten instance (SPEC 12).
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_seen_at: Option<OffsetDateTime>,
    /// The runner slot that supplied `address` (MULTI-NODE 16). `None`
    /// until slot-aware allocation places it (MULTI-NODE 22 step 6).
    pub slot: Option<u64>,
}

/// The guest port that receives HTTP when an instance sets none (SPEC 9.1).
pub const DEFAULT_HTTP_PORT: u16 = 80;

impl Instance {
    /// The guest port that receives HTTP. A stored `0` means the default.
    #[must_use]
    pub fn effective_http_port(&self) -> u16 {
        if self.http_port == 0 {
            DEFAULT_HTTP_PORT
        } else {
            self.http_port
        }
    }
}

/// A person with a Bento account (SPEC 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    /// Set by the operator by hand; until then the user has no dashboard
    /// login (SPEC 13).
    pub oidc_subject: Option<String>,
    /// The `/24` of the user (SPEC 6.2).
    pub subnet: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One resource ceiling of a host (SPEC 6.1). `Limit(0)` means no room at
/// all. Only `Unbounded` skips a check, and no number reads as it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ceiling {
    /// The check is skipped. Tests use this. `bentod` refuses to start
    /// without real host figures, so a running deployment never holds one.
    Unbounded,
    /// The most the host can hold, in the unit of the resource.
    Limit(u64),
}

impl Ceiling {
    /// Whether `total` is more than this ceiling allows.
    pub fn exceeded_by(self, total: u64) -> bool {
        match self {
            Ceiling::Unbounded => false,
            Ceiling::Limit(limit) => total > limit,
        }
    }
}

impl std::fmt::Display for Ceiling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ceiling::Unbounded => f.write_str("unbounded"),
            Ceiling::Limit(limit) => write!(f, "{limit}"),
        }
    }
}

/// What the host can hold (SPEC 6.1). Bento has no per-user limit, so
/// these two ceilings are the only bound on a create or a resize. The
/// binary reads them from the host once at startup. There is no default:
/// a caller names each ceiling, or names [`Capacity::unbounded`].
///
/// vCPU has no entry. Processor time is shared, so a host may carry more
/// virtual processors than it has cores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// Host memory times the operator's overcommit ratio (SPEC 5.3).
    pub memory_mib: Ceiling,
    /// The size of the storage volume, against virtual disk size.
    pub disk_gib: Ceiling,
}

impl Capacity {
    /// Applies the deployment's memory allowance to one host's physical
    /// figures, shared by placement and the final capacity check (SPEC 6.1).
    pub fn from_host(memory_mib: u64, disk_gib: u64, overcommit_ratio: f64) -> Self {
        Self::limited(
            overcommitted_memory_mib(memory_mib, overcommit_ratio),
            disk_gib,
        )
    }

    /// A capacity with a real limit for each resource.
    pub const fn limited(memory_mib: u64, disk_gib: u64) -> Self {
        Self {
            memory_mib: Ceiling::Limit(memory_mib),
            disk_gib: Ceiling::Limit(disk_gib),
        }
    }

    /// A capacity that bounds nothing. A caller that wants no ceiling
    /// says so by name; no number means it.
    pub const fn unbounded() -> Self {
        Self {
            memory_mib: Ceiling::Unbounded,
            disk_gib: Ceiling::Unbounded,
        }
    }
}

/// Host memory times the operator's overcommit ratio (SPEC 5.3).
pub fn overcommitted_memory_mib(memory_mib: u64, overcommit_ratio: f64) -> u64 {
    // A float scale has no exact integer form; `as` saturates, so a
    // negative or NaN ratio gives 0 and an overflow gives `u64::MAX`.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let scaled = (memory_mib as f64 * overcommit_ratio) as u64;
    scaled
}

/// A float rounded to the nearest `u64`. `as` from a float saturates: a
/// negative or NaN input gives 0 and a huge one gives `u64::MAX`, so a
/// caller's minimum check refuses both.
pub fn whole_u64(value: f64) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let whole = value.round() as u64;
    whole
}

/// Whole MiB from a GiB figure typed into a form.
pub fn mib_from_gib(gib: f64) -> u64 {
    whole_u64(gib * 1024.0)
}

/// One public key registered by a user. The SSH frontend looks keys up by
/// fingerprint on every connection (SPEC 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshKey {
    pub id: i64,
    pub user_id: i64,
    pub public_key: String,
    pub fingerprint: String,
    pub comment: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// A machine that runs libvirtd and holds instances. Version 1 supports
/// one host (SPEC 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub id: i64,
    /// The durable identity of the machine, from `/etc/machine-id`. This
    /// is the key; `name` is a label (MULTI-NODE 16). It is `None` only
    /// for a row a version-1 database carried and no machine has claimed.
    pub machine_id: Option<String>,
    pub name: String,
    pub libvirt_uri: String,
    /// Where the controller reaches this host's runner service
    /// (MULTI-NODE 11.2). `None` for a version-1 host, which the controller
    /// drives through its own libvirt socket.
    pub endpoint: Option<String>,
    /// The next hop other machines use to reach this machine's guest
    /// slots (MULTI-NODE 8.5).
    ///
    /// It is separate from `endpoint` because management traffic and
    /// guest data need not share a path: a deployment can keep management
    /// on the LAN and carry guest traffic over a tunnel. `None` means no
    /// machine can route to this one, so it gets no slot route.
    pub underlay: Option<String>,
    /// A disabled host keeps its guests and its routes. It only stops
    /// taking new placement.
    pub enabled: bool,
    pub placement: Placement,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Whether a host takes new instances (MULTI-NODE 18).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    #[default]
    Active,
    /// Keeps its guests, takes nothing new, and waits to be emptied.
    Draining,
    /// Emptied and retired. The row stays for the audit trail.
    Removed,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Active => "active",
            Placement::Draining => "draining",
            Placement::Removed => "removed",
        }
    }
}

impl FromStr for Placement {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("placement", s)
    }
}

/// What a new instance needs from a machine, so placement can weigh
/// every machine against it (MULTI-NODE 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placing {
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub image_name: String,
    /// The architecture the user asked for, if any.
    pub arch: Option<Arch>,
}

/// One runner slot: the same subprefix of every user `/24` (MULTI-NODE 7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub slot: u64,
    pub state: SlotState,
    pub owner_host_id: i64,
    /// Increases every time the slot changes hands. A runner refuses an
    /// ownership claim older than the one it holds (MULTI-NODE 11.3).
    pub ownership_epoch: i64,
    pub source_host_id: Option<i64>,
    pub destination_host_id: Option<i64>,
    pub operation_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlotState {
    #[default]
    Active,
    Draining,
    Moving,
}

impl SlotState {
    pub fn as_str(self) -> &'static str {
        match self {
            SlotState::Active => "active",
            SlotState::Draining => "draining",
            SlotState::Moving => "moving",
        }
    }
}

impl FromStr for SlotState {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_wire("slot state", s)
    }
}

/// The controller lease (MULTI-NODE 11.3). Only its holder may dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Random, one for each controller process.
    pub holder_id: String,
    /// Durable and strictly increasing across acquisitions.
    pub epoch: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// Settings that belong to the deployment (MULTI-NODE 19).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deployment {
    /// 24, 25, 26, or 27.
    pub runner_prefix: u8,
}

impl Deployment {
    /// How many slots the prefix divides a user `/24` into: 1, 2, 4, or 8.
    pub fn slot_count(&self) -> u64 {
        1 << (self.runner_prefix.saturating_sub(24)).min(3)
    }
}

/// A named entry in the operator allowlist: one source for each
/// architecture the image is offered for (SPEC 5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub name: String,
    pub sources: Vec<ImageSource>,
}

impl Image {
    /// An image with no source is retired: it is never fetched and cannot
    /// back a new instance, but instances built on it keep working.
    pub fn is_retired(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn source(&self, arch: Arch) -> Option<&ImageSource> {
        self.sources.iter().find(|source| source.arch == arch)
    }
}

/// Where one architecture's build of an image comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSource {
    pub arch: Arch,
    /// qcow2 download URL.
    pub url: String,
    /// When set, a download whose checksum differs is rejected. `None`
    /// means trust on first use.
    pub pinned: Option<Checksum>,
}

/// One downloaded file for an image, identified by its checksum. Each
/// machine derives the path from its own image directory (SPEC 5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageVersion {
    pub checksum: Checksum,
    pub image_name: String,
    pub arch: Arch,
    pub size: u64,
    /// The disk size the guest sees, from `qemu-img info`.
    pub virtual_size: Option<u64>,
    #[serde(with = "time::serde::rfc3339")]
    pub fetched_at: OffsetDateTime,
}

/// What the `images` views show for one allowlist entry: each
/// architecture's source, who holds which current version, and how many
/// instances run an older one (SPEC 15). No arches means retired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageStatus {
    pub name: String,
    pub arches: Vec<ArchStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchStatus {
    pub arch: Arch,
    pub url: String,
    pub pinned: Option<Checksum>,
    /// Each machine of this architecture and its current version.
    pub holders: Vec<ImageHolder>,
    /// Instances of this image and architecture whose base is not their
    /// machine's current version.
    pub older_instances: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageHolder {
    pub host: String,
    pub checksum: Checksum,
}

/// A SHA-256 content address. The canonical text is `sha256-<64 lowercase
/// hex>`; parsing also takes the bare hex and the `sha256:` prefix that old
/// rows and protocol messages carry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Checksum(String);

impl Checksum {
    /// Builds the checksum of a finished SHA-256 digest.
    pub fn from_digest(digest: &[u8; 32]) -> Self {
        Self(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// A checksum of 32 copies of one byte, for fixtures.
    pub fn filled(byte: u8) -> Self {
        Self::from_digest(&[byte; 32])
    }

    /// The 64 hex digits, without the prefix.
    pub fn hex(&self) -> &str {
        &self.0
    }

    /// The name of the file that holds this content in an image directory.
    pub fn file_name(&self) -> String {
        format!("{self}.qcow2")
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256-{}", self.0)
    }
}

impl FromStr for Checksum {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lower = s.trim().to_ascii_lowercase();
        let hex = lower
            .strip_prefix("sha256-")
            .or_else(|| lower.strip_prefix("sha256:"))
            .unwrap_or(&lower);
        if hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Ok(Self(hex.to_owned()))
        } else {
            Err(ParseError::new("checksum", s))
        }
    }
}

impl Serialize for Checksum {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Checksum {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod checksum_tests {
    use super::*;

    #[test]
    fn every_spelling_normalises_to_the_canonical_form() {
        let hex = "ab".repeat(32);
        for text in [
            hex.clone(),
            hex.to_uppercase(),
            format!("sha256:{hex}"),
            format!("sha256-{hex}"),
            format!(" sha256-{} ", hex.to_uppercase()),
        ] {
            let checksum: Checksum = text.parse().unwrap();
            assert_eq!(checksum.to_string(), format!("sha256-{hex}"));
            assert_eq!(checksum.file_name(), format!("sha256-{hex}.qcow2"));
        }
    }

    #[test]
    fn malformed_checksums_are_refused() {
        for text in ["", "ab", "zz".repeat(32).as_str(), "../../etc/passwd"] {
            assert_eq!(text.parse::<Checksum>().unwrap_err().kind, "checksum");
        }
    }

    #[test]
    fn json_uses_the_canonical_form_and_reads_the_bare_one() {
        let hex = "0f".repeat(32);
        let checksum: Checksum = serde_json::from_str(&format!("\"{hex}\"")).unwrap();
        assert_eq!(
            serde_json::to_string(&checksum).unwrap(),
            format!("\"sha256-{hex}\"")
        );
    }
}

/// Grants a second user access to an instance. Shares key on the instance
/// UUID, never on the name (SPEC 7.2, 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub instance_uuid: String,
    pub user_id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// A name released by a delete or a rename, for the cooldown in SPEC 7.2.
/// Rows are kept after the cooldown expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedName {
    pub name: String,
    pub previous_owner_id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub released_at: OffsetDateTime,
}

/// A pending request to link one SSH public key to an account (SPEC 13).
///
/// The SSH frontend creates one of these when it meets a key it does not
/// know, and creates nothing else: an unknown key allocates no account,
/// no subnet, and no network until a browser session confirms it. Only
/// the hash of the link token is stored, as for [`Token::hash`]; the
/// token itself exists once, in the URL handed to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    pub id: i64,
    pub token_hash: String,
    pub public_key: String,
    pub fingerprint: String,
    pub comment: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// Set once the key has been linked. A pairing is single-use.
    pub linked_user_id: Option<i64>,
}

/// Programmatic access. Only the hash of the token is stored (SPEC 13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub id: i64,
    pub user_id: i64,
    pub hash: String,
    /// `None` for a token that never expires.
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

/// The shape rule for an instance name (SPEC 7.2).
///
/// A name is one DNS label: lower-case letters, digits, and inner hyphens,
/// 1 to 63 characters. The name becomes a host name and an SSH user name,
/// so both ends must be alphanumeric.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let label_char = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= 63
        && label_char(bytes[0])
        && label_char(bytes[bytes.len() - 1])
        && bytes.iter().all(|byte| label_char(*byte) || *byte == b'-')
}

/// Whether `name` is reserved and so cannot become an instance name
/// (SPEC 7.4). Both a create and a rename consult this.
pub fn is_reserved(name: &str, reserved: &[String]) -> bool {
    reserved.iter().any(|entry| entry == name)
}

/// The refusal text for a name that breaks the shape rule.
pub const BAD_NAME: &str = "instance name must be a DNS label: lower-case letters, digits, and hyphens, up to 63 characters";

/// The refusal text for a reserved name (SPEC 7.4).
pub fn reserved_name_message(name: &str) -> String {
    format!("the name {name:?} is reserved")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unbounded_skips_a_ceiling_and_zero_allows_nothing() {
        assert!(!Ceiling::Unbounded.exceeded_by(u64::MAX));
        assert!(Ceiling::Limit(0).exceeded_by(1));
        assert!(!Ceiling::Limit(0).exceeded_by(0));
        assert!(!Ceiling::Limit(10).exceeded_by(10));
        assert!(Ceiling::Limit(10).exceeded_by(11));
        assert_eq!(
            Capacity::from_host(1024, 0, 1.0).disk_gib,
            Ceiling::Limit(0)
        );
        assert_eq!(
            Capacity::from_host(1000, 5, 1.5).memory_mib,
            Ceiling::Limit(1500)
        );
    }

    #[test]
    fn string_enums_round_trip() {
        for s in [
            State::Running,
            State::Stopped,
            State::Starting,
            State::Provisioning,
        ] {
            assert_eq!(s.as_str().parse::<State>().unwrap(), s);
        }
        for s in [DesiredState::Running, DesiredState::Stopped] {
            assert_eq!(s.as_str().parse::<DesiredState>().unwrap(), s);
        }
        for v in [Visibility::Off, Visibility::Private, Visibility::Public] {
            assert_eq!(v.as_str().parse::<Visibility>().unwrap(), v);
        }
    }

    #[test]
    fn zero_http_port_means_the_default() {
        let mut instance = Instance {
            uuid: "u".into(),
            name: "n".into(),
            owner_id: 1,
            host_id: 1,
            image_name: "i".into(),
            base_checksum: Checksum::filled(1),
            arch: Arch::X86_64,
            state: State::Stopped,
            desired_state: DesiredState::Stopped,
            address: "10.0.0.2".into(),
            mac: String::new(),
            vcpu: 1,
            memory_mib: 512,
            disk_gib: 1,
            nested: false,
            ksm: false,
            http_port: 0,
            visibility: Visibility::Off,
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_seen_at: None,
            slot: None,
        };
        assert_eq!(instance.effective_http_port(), 80);
        instance.http_port = 8080;
        assert_eq!(instance.effective_http_port(), 8080);
    }

    #[test]
    fn as_str_matches_the_serde_name() {
        fn check<T: Serialize>(value: &T, name: &str) {
            assert_eq!(serde_json::to_string(value).unwrap(), format!("\"{name}\""));
        }
        for v in [
            State::Running,
            State::Stopped,
            State::Starting,
            State::Provisioning,
        ] {
            check(&v, v.as_str());
        }
        for v in [DesiredState::Running, DesiredState::Stopped] {
            check(&v, v.as_str());
        }
        for v in [Visibility::Off, Visibility::Private, Visibility::Public] {
            check(&v, v.as_str());
        }
        for v in [Placement::Active, Placement::Draining, Placement::Removed] {
            check(&v, v.as_str());
            assert_eq!(v.as_str().parse::<Placement>().unwrap(), v);
        }
        for v in [SlotState::Active, SlotState::Draining, SlotState::Moving] {
            check(&v, v.as_str());
            assert_eq!(v.as_str().parse::<SlotState>().unwrap(), v);
        }
    }

    #[test]
    fn desired_state_rejects_starting() {
        // The desired state comes from a user action and never holds the
        // transitional value (SPEC 11.1).
        assert!("starting".parse::<DesiredState>().is_err());
    }

    #[test]
    fn unknown_values_are_rejected() {
        assert!("gone".parse::<State>().is_err());
        assert_eq!(
            "provisioning".parse::<State>().unwrap(),
            State::Provisioning
        );
        assert!("provisioning".parse::<DesiredState>().is_err());
        assert!("".parse::<Visibility>().is_err());
    }

    #[test]
    fn visibility_defaults_to_off() {
        assert_eq!(Visibility::default(), Visibility::Off);
    }

    #[test]
    fn name_shape_rule() {
        for name in ["a", "a1", "web", "my-vm", "x9", &"a".repeat(63)] {
            assert!(valid_name(name), "{name} should be valid");
        }
        for name in ["", "-a", "a-", "A", "a_b", "a.b", &"a".repeat(64)] {
            assert!(!valid_name(name), "{name:?} should be refused");
        }
    }

    #[test]
    fn reserved_lookup_is_exact() {
        let reserved = vec!["www".to_string(), "bento".to_string()];
        assert!(is_reserved("www", &reserved));
        assert!(is_reserved("bento", &reserved));
        assert!(!is_reserved("wwwx", &reserved));
        assert!(!is_reserved("web", &reserved));
        assert!(!is_reserved("", &reserved));
    }
}
