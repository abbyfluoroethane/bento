//! The vocabulary every module shares.

use std::fmt::{self, Write as _};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{Result, anyhow, bail, refuse};
pub use crate::net::Prefix;

/// Gives a type with `Display` and `FromStr` one text form everywhere: in
/// JSON, in TOML, and in SQLite.
macro_rules! as_text {
    ($($name:ty),+) => {$(
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
            }
        }
        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(self.to_string().into())
            }
        }
        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                value.as_str()?.parse().map_err(|e: anyhow::Error| FromSqlError::Other(e.into()))
            }
        }
    )+};
}

/// An enum whose variants each have one spelling on the wire.
macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident {
        $($(#[$doc:meta])* $variant:ident = $text:literal),+ $(,)?
    }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name { $($(#[$doc])* $variant),+ }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(match self { $(Self::$variant => $text),+ })
            }
        }
        impl FromStr for $name {
            type Err = anyhow::Error;
            fn from_str(text: &str) -> Result<Self> {
                Ok(match text {
                    $($text => Self::$variant,)+
                    _ => bail!("{text:?} is not one of {}", [$($text),+].join(", ")),
                })
            }
        }
        as_text!($name);
    };
}

text_enum! {
    /// What a VM was last seen doing.
    State {
        Provisioning = "provisioning",
        Starting = "starting",
        Running = "running",
        Stopped = "stopped",
    }
}
text_enum! {
    /// What the user asked for. A machine that reboots starts these again.
    Desired { Running = "running", Stopped = "stopped" }
}
text_enum! {
    /// Whether a running VM has the size its row says.
    Hardware { Current = "current", RestartPending = "restart-pending" }
}
text_enum! {
    /// Who can open a VM's website.
    Visibility { Off = "off", Private = "private", Public = "public" }
}
text_enum! { Arch { X86_64 = "x86_64", Aarch64 = "aarch64" } }
text_enum! {
    /// What a person may do with a VM. Each level includes the ones before it.
    Access {
        /// Open its website when that is private.
        Visit = "visit",
        /// See it in the dashboard and open a shell on it.
        Connect = "connect",
        /// Change it: power, size, settings, copies.
        Manage = "manage",
        /// Delete it and choose who it is shared with. Never granted by a share.
        Owner = "owner",
    }
}
text_enum! {
    StopResult { Graceful = "graceful", Forced = "forced", AlreadyStopped = "already-stopped" }
}

impl Arch {
    pub fn host() -> Result<Self> {
        std::env::consts::ARCH.parse()
    }
}

macro_rules! row_id {
    ($($name:ident),+) => {$(
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[derive(Serialize, Deserialize)]
        pub struct $name(pub i64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(self.0.into())
            }
        }
        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                i64::column_result(value).map(Self)
            }
        }
    )+};
}
row_id!(UserId, HostId);

/// A VM's identity, and its libvirt domain UUID. The name is only a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VmId(pub uuid::Uuid);

impl VmId {
    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// A stable, locally administered, unicast MAC address.
    pub fn mac(self) -> String {
        let digest = Sha256::digest(format!("bento-mac:{self}"));
        let first = digest[0] & !0x01 | 0x02;
        let rest: String = digest[1..6].iter().map(|byte| format!(":{byte:02x}")).collect();
        format!("{first:02x}{rest}")
    }
}

impl fmt::Display for VmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}
impl FromStr for VmId {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        Ok(Self(uuid::Uuid::parse_str(text)?))
    }
}

/// A SHA-256 content address, written `sha256-<hex>`. The database holds the
/// bare hex, which also parses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Checksum(String);

impl Checksum {
    pub fn of(digest: impl AsRef<[u8]>) -> Self {
        Self(hex(digest))
    }
    pub fn hex(&self) -> &str {
        &self.0
    }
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
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        let lower = text.trim().to_ascii_lowercase();
        let hex = lower.trim_start_matches("sha256-").trim_start_matches("sha256:");
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("{text:?} is not a SHA-256 checksum");
        }
        Ok(Self(hex.to_owned()))
    }
}

/// A moment, in UTC. It is written with whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(pub OffsetDateTime);

impl Time {
    pub fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }
    pub fn after(self, wait: std::time::Duration) -> Self {
        Self(self.0 + wait)
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0.to_offset(time::UtcOffset::UTC).truncate_to_second();
        f.pad(&whole.format(&Rfc3339).map_err(|_| fmt::Error)?)
    }
}
impl FromStr for Time {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        Ok(Self(OffsetDateTime::parse(text, &Rfc3339).map_err(|e| anyhow!("{text:?}: {e}"))?))
    }
}

as_text!(VmId, Checksum, Time, Prefix);

/// A virtual machine, as the API shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vm {
    pub uuid: VmId,
    pub name: String,
    pub owner: String,
    /// The machine that holds it.
    pub node: String,
    pub state: State,
    pub desired_state: Desired,
    pub hardware: Hardware,
    pub address: std::net::Ipv4Addr,
    pub mac: String,
    pub image: String,
    pub arch: Arch,
    pub base_checksum: Checksum,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub ksm: bool,
    pub http_port: u16,
    pub visibility: Visibility,
    pub created_at: Time,
    pub last_seen_at: Option<Time>,
    #[serde(skip)]
    pub owner_id: UserId,
    #[serde(skip)]
    pub host_id: HostId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub name: String,
    pub email: String,
    /// The /24 that holds this user's VMs, on every machine.
    pub subnet: Prefix,
    pub created_at: Time,
}

/// One machine of the fleet, with what it last reported.
#[derive(Debug, Clone)]
pub struct Host {
    pub id: HostId,
    pub name: String,
    pub machine_id: Option<String>,
    /// Where its runner answers. `None` for a machine that needs no runner
    /// (the controller) or that left the configuration.
    pub endpoint: Option<String>,
    /// The next hop to its VMs for every other machine.
    pub underlay: Option<std::net::Ipv4Addr>,
    /// Takes new VMs.
    pub active: bool,
    pub healthy: bool,
    pub arch: Option<Arch>,
    pub cpu_count: u64,
    pub memory_mib: u64,
    pub storage_gib: u64,
    pub storage_free_gib: u64,
    /// Why the last contact or network change failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSource {
    pub arch: Arch,
    pub url: String,
    pub pinned: Option<Checksum>,
}

/// A VM name is a DNS label: it becomes a host name and an SSH user name.
pub fn check_name(name: &str, reserved: &[String]) -> Result<()> {
    let inner = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    if name.is_empty()
        || name.len() > 63
        || !name.bytes().all(inner)
        || name.starts_with('-')
        || name.ends_with('-')
    {
        let rule = "instance name must be a DNS label: lower-case letters, digits, and hyphens, up to 63 characters";
        return Err(refuse(400, rule));
    }
    if reserved.iter().any(|entry| entry == name) {
        return Err(refuse(400, format!("the name {name:?} is reserved")));
    }
    Ok(())
}

pub fn hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The guard, also after a holder panicked.
pub fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The digest a secret is stored under.
pub fn secret_hash(secret: &str) -> String {
    hex(Sha256::digest(secret))
}

/// 256 random bits, URL-safe.
pub fn random_token() -> String {
    use base64::Engine;
    let mut bytes = [0_u8; 32];
    rand::fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_dns_labels() {
        for good in ["a", "web-1", &"a".repeat(63)] {
            assert!(check_name(good, &[]).is_ok(), "{good}");
        }
        for bad in ["", "-a", "a-", "A", "a.b", "a_b", &"a".repeat(64)] {
            assert!(check_name(bad, &[]).is_err(), "{bad}");
        }
        assert!(check_name("www", &["www".to_owned()]).is_err());
    }

    #[test]
    fn checksums_accept_the_spellings_old_rows_use() {
        let hex = "ab".repeat(32);
        for text in
            [hex.clone(), hex.to_uppercase(), format!("sha256:{hex}"), format!("sha256-{hex}")]
        {
            assert_eq!(
                text.parse::<Checksum>().unwrap().file_name(),
                format!("sha256-{hex}.qcow2")
            );
        }
        assert!("../../etc/passwd".parse::<Checksum>().is_err());
    }

    #[test]
    fn macs_are_stable_and_locally_administered() {
        let id: VmId = "00000000-0000-0000-0000-000000000001".parse().unwrap();
        assert_eq!(id.mac(), id.mac());
        let first = u8::from_str_radix(&id.mac()[..2], 16).unwrap();
        assert_eq!(first & 0b11, 0b10);
    }

    #[test]
    fn hex_writes_two_digits_a_byte() {
        assert_eq!(hex([0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
    }

    #[test]
    fn times_drop_fractions_and_read_old_rows() {
        let time: Time = "2026-12-25T03:08:25.832212837Z".parse().unwrap();
        assert_eq!(time.to_string(), "2026-12-25T03:08:25Z");
    }
}
