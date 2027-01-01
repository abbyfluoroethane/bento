//! A client for libvirt's RPC protocol over its local socket: only the calls
//! Bento makes. It needs no C library, so the binary stays static.
//!
//! A packet is a length, a 24-byte header, and XDR: big-endian integers, and
//! strings padded to four bytes. A connection costs well under a millisecond,
//! so every action opens its own. That gives concurrency and leaves no broken
//! connection to detect.

use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::VmUsage;
use crate::error::{Context, Result, bail};
use crate::types::VmId;

const PROGRAM: u32 = 0x2000_8086;
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Procedure numbers, from libvirt's `remote_protocol.x`.
mod procedure {
    pub const CONNECT_OPEN: u32 = 1;
    pub const DOMAIN_CREATE: u32 = 9;
    pub const DOMAIN_DEFINE_XML: u32 = 11;
    pub const DOMAIN_DESTROY: u32 = 12;
    pub const DOMAIN_LOOKUP_BY_NAME: u32 = 23;
    pub const DOMAIN_LOOKUP_BY_UUID: u32 = 24;
    pub const DOMAIN_REBOOT: u32 = 27;
    pub const DOMAIN_SHUTDOWN: u32 = 33;
    pub const NETWORK_CREATE: u32 = 39;
    pub const NETWORK_DEFINE_XML: u32 = 41;
    pub const NETWORK_LOOKUP_BY_NAME: u32 = 46;
    pub const NETWORK_SET_AUTOSTART: u32 = 48;
    pub const AUTH_LIST: u32 = 66;
    pub const AUTH_POLKIT: u32 = 70;
    pub const NETWORK_IS_ACTIVE: u32 = 152;
    pub const DOMAIN_GET_STATE: u32 = 212;
    pub const DOMAIN_UNDEFINE_FLAGS: u32 = 231;
    pub const CONNECT_GET_ALL_DOMAIN_STATS: u32 = 344;
}

pub const NO_DOMAIN: u32 = 42;
const NO_NETWORK: u32 = 43;
pub const OPERATION_INVALID: u32 = 55;

/// An error libvirt itself reported.
#[derive(Debug, thiserror::Error)]
#[error("libvirt: {message}")]
pub struct LibvirtError {
    pub code: u32,
    message: String,
}

pub fn has_code(error: &anyhow::Error, code: u32) -> bool {
    error.downcast_ref::<LibvirtError>().is_some_and(|error| error.code == code)
}

/// Turns one libvirt error into success.
pub trait Ignore {
    fn ignore(self, code: u32) -> Result<()>;
}
impl Ignore for Result<()> {
    fn ignore(self, code: u32) -> Result<()> {
        self.or_else(|error| if has_code(&error, code) { Ok(()) } else { Err(error) })
    }
}

pub struct Libvirt {
    stream: UnixStream,
    serial: u32,
}

impl Libvirt {
    pub async fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connect to libvirt at {}", socket.display()))?;
        let mut client = Self { stream, serial: 0 };
        // Root always gets polkit's yes; the socket may still ask for it.
        let mut offered = client.call(procedure::AUTH_LIST, Args::new()).await?;
        if offered.u32()? > 0 && offered.u32()? == 2 {
            client.call(procedure::AUTH_POLKIT, Args::new()).await?;
        }
        let open = Args::new().u32(1).text("qemu:///system").u32(0);
        client.call(procedure::CONNECT_OPEN, open).await?;
        Ok(client)
    }

    async fn call(&mut self, procedure: u32, args: Args) -> Result<Reply> {
        tokio::time::timeout(CALL_TIMEOUT, self.exchange(procedure, args))
            .await
            .context("libvirt did not answer in time")?
    }

    async fn exchange(&mut self, procedure: u32, args: Args) -> Result<Reply> {
        self.serial += 1;
        let length = u32::try_from(28 + args.0.len())?;
        let mut packet = Vec::with_capacity(length as usize);
        for word in [length, PROGRAM, 1, procedure, 0, self.serial, 0] {
            packet.extend_from_slice(&word.to_be_bytes());
        }
        packet.extend_from_slice(&args.0);
        self.stream.write_all(&packet).await?;
        loop {
            let length = self.stream.read_u32().await? as usize;
            if !(28..=32 << 20).contains(&length) {
                bail!("libvirt sent a packet of {length} bytes");
            }
            let mut body = vec![0; length - 4];
            self.stream.read_exact(&mut body).await?;
            let mut reply = Reply { body, at: 0 };
            let (program, _version, _procedure) = (reply.u32()?, reply.u32()?, reply.u32()?);
            let (kind, serial, status) = (reply.u32()?, reply.u32()?, reply.u32()?);
            // Skip keepalives and events.
            if program != PROGRAM || kind != 1 || serial != self.serial {
                continue;
            }
            if status == 0 {
                return Ok(reply);
            }
            let (code, _domain) = (reply.u32()?, reply.u32()?);
            let message = if reply.u32()? == 1 { reply.text()? } else { "unknown error".into() };
            return Err(LibvirtError { code, message }.into());
        }
    }

    async fn domain_call(&mut self, procedure: u32, id: VmId, flags: Option<u32>) -> Result<Reply> {
        // libvirt finds a domain by its UUID and ignores the name.
        let args = Args::new().text("-").uuid(id).u32(u32::MAX);
        let args = match flags {
            Some(flags) => args.u32(flags),
            None => args,
        };
        self.call(procedure, args).await
    }

    pub async fn start(&mut self, id: VmId) -> Result<()> {
        self.domain_call(procedure::DOMAIN_CREATE, id, None).await.map(drop)
    }
    pub async fn shutdown(&mut self, id: VmId) -> Result<()> {
        self.domain_call(procedure::DOMAIN_SHUTDOWN, id, None).await.map(drop)
    }
    pub async fn destroy(&mut self, id: VmId) -> Result<()> {
        self.domain_call(procedure::DOMAIN_DESTROY, id, None).await.map(drop)
    }
    pub async fn reboot(&mut self, id: VmId) -> Result<()> {
        self.domain_call(procedure::DOMAIN_REBOOT, id, Some(0)).await.map(drop)
    }

    /// Forgets a stopped domain with its firmware variables, saved state, and
    /// snapshot records.
    pub async fn undefine(&mut self, id: VmId) -> Result<()> {
        const MANAGED_SAVE: u32 = 1;
        const SNAPSHOTS_METADATA: u32 = 2;
        const NVRAM: u32 = 4;
        let flags = MANAGED_SAVE | SNAPSHOTS_METADATA | NVRAM;
        self.domain_call(procedure::DOMAIN_UNDEFINE_FLAGS, id, Some(flags)).await.map(drop)
    }

    pub async fn running(&mut self, id: VmId) -> Result<bool> {
        let state = self.domain_call(procedure::DOMAIN_GET_STATE, id, Some(0)).await?.u32()?;
        Ok(is_running(state))
    }

    /// libvirt's name for a domain: the one it has, or for a new domain
    /// `wanted`. A name cannot change while the domain runs, so a VM that was
    /// renamed can still hold the name another one wants now.
    pub async fn name_for(&mut self, id: VmId, wanted: &str) -> Result<String> {
        if let Some(name) =
            self.lookup(procedure::DOMAIN_LOOKUP_BY_UUID, Args::new().uuid(id)).await?
        {
            return Ok(name);
        }
        let taken = self.lookup(procedure::DOMAIN_LOOKUP_BY_NAME, Args::new().text(wanted)).await?;
        Ok(if taken.is_some() { format!("bento-{id}") } else { wanted.to_owned() })
    }

    async fn lookup(&mut self, procedure: u32, args: Args) -> Result<Option<String>> {
        match self.call(procedure, args).await {
            Ok(mut reply) => Ok(Some(reply.text()?)),
            Err(error) if has_code(&error, NO_DOMAIN) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn define(&mut self, xml: &str) -> Result<()> {
        self.call(procedure::DOMAIN_DEFINE_XML, Args::new().text(xml)).await.map(drop)
    }

    /// Every domain, in one round trip.
    pub async fn stats(&mut self) -> Result<Vec<VmUsage>> {
        const STATE: u32 = 1;
        const CPU_TOTAL: u32 = 2;
        const BALLOON: u32 = 4;
        const VCPU: u32 = 8;
        // Answer with what is known instead of waiting for a busy domain.
        const NOWAIT: u32 = 1 << 29;
        let args = Args::new().u32(0).u32(STATE | CPU_TOTAL | BALLOON | VCPU).u32(NOWAIT);
        let mut reply = self.call(procedure::CONNECT_GET_ALL_DOMAIN_STATS, args).await?;
        let mut domains = Vec::new();
        for _ in 0..reply.u32()? {
            reply.text()?;
            let id = reply.uuid()?;
            reply.u32()?;
            let mut vm = VmUsage {
                id,
                running: false,
                cpu_ns: 0,
                vcpus: 0,
                memory_used_mib: 0.0,
                storage_used_gib: 0.0,
            };
            for _ in 0..reply.u32()? {
                let (key, value) = (reply.text()?, reply.typed_value()?);
                match &*key {
                    "state.state" => vm.running = is_running(value as u32),
                    "cpu.time" => vm.cpu_ns = value,
                    "vcpu.current" => vm.vcpus = value as u32,
                    "balloon.rss" => vm.memory_used_mib = value as f64 / 1024.0,
                    _ => {}
                }
            }
            domains.push(vm);
        }
        Ok(domains)
    }

    /// Defines a network if it is missing, and starts it if it is down.
    pub async fn ensure_network(&mut self, name: &str, xml: &str) -> Result<()> {
        let found = self.call(procedure::NETWORK_LOOKUP_BY_NAME, Args::new().text(name)).await;
        let mut network = match found {
            Err(error) if has_code(&error, NO_NETWORK) => {
                self.call(procedure::NETWORK_DEFINE_XML, Args::new().text(xml)).await?
            }
            found => found?,
        };
        network.text()?;
        let id = network.uuid()?;
        let args = || Args::new().text(name).uuid(id);
        // Do not autostart bridges on host reboot before nftables is loaded.
        self.call(procedure::NETWORK_SET_AUTOSTART, args().u32(0)).await?;
        if self.call(procedure::NETWORK_IS_ACTIVE, args()).await?.u32()? == 0 {
            self.call(procedure::NETWORK_CREATE, args()).await?;
        }
        Ok(())
    }
}

/// Everything but "shut off" (5) and "crashed" (6) still has a QEMU process.
fn is_running(state: u32) -> bool {
    !matches!(state, 5 | 6)
}

/// XDR arguments.
struct Args(Vec<u8>);

impl Args {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }
    fn uuid(mut self, id: VmId) -> Self {
        self.0.extend_from_slice(id.0.as_bytes());
        self
    }
    fn text(self, text: &str) -> Self {
        let mut args = self.u32(text.len() as u32);
        args.0.extend_from_slice(text.as_bytes());
        args.0.resize(args.0.len().next_multiple_of(4), 0);
        args
    }
}

/// An XDR answer, read from front to back.
struct Reply {
    body: Vec<u8>,
    at: usize,
}

impl Reply {
    fn take(&mut self, length: usize) -> Result<&[u8]> {
        let start = self.at;
        self.at =
            start.checked_add(length.next_multiple_of(4)).context("libvirt sent a bad length")?;
        self.body.get(start..start + length).context("libvirt sent a short answer")
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into()?))
    }
    fn uuid(&mut self) -> Result<VmId> {
        Ok(VmId(uuid::Uuid::from_slice(self.take(16)?)?))
    }
    fn text(&mut self) -> Result<String> {
        let length = self.u32()? as usize;
        Ok(String::from_utf8_lossy(self.take(length)?).into_owned())
    }
    /// A `virTypedParameter` value. Bento reads only whole numbers.
    fn typed_value(&mut self) -> Result<u64> {
        Ok(match self.u32()? {
            1 | 2 | 6 => u64::from(self.u32()?),
            3 | 4 => self.u64()?,
            5 => self.u64().map(|_| 0)?,
            7 => self.text().map(|_| 0)?,
            other => bail!("libvirt sent a parameter of unknown type {other}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdr_pads_strings_and_reads_them_back() {
        let args = Args::new().u32(7).text("hello").u32(9);
        assert_eq!(args.0.len(), 4 + 4 + 8 + 4);
        let mut reply = Reply { body: args.0, at: 0 };
        assert_eq!(reply.u32().unwrap(), 7);
        assert_eq!(reply.text().unwrap(), "hello");
        assert_eq!(reply.u32().unwrap(), 9);
        assert!(reply.u32().is_err());
    }

    #[test]
    fn a_lying_length_is_an_error_and_not_a_panic() {
        let mut reply = Reply { body: Args::new().u32(u32::MAX).0, at: 0 };
        assert!(reply.text().is_err());
    }
}
