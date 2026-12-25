use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bento_types::{InstanceId, State};

use crate::DEFAULT_SOCKET_PATH;
use crate::error::{
    ApiError, ERR_NO_DOMAIN, ERR_NO_NETWORK, ERR_OPERATION_INVALID, Error, operation_error,
};
use crate::rpc::RpcApi;

const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
// Every domain boots UEFI through OVMF, so it owns an NVRAM
// file, which goes with the definition.
const DOMAIN_UNDEFINE_NVRAM: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Domain {
    pub(crate) name: String,
    pub(crate) uuid: [u8; 16],
    pub(crate) id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Network {
    pub(crate) name: String,
    pub(crate) uuid: [u8; 16],
}

/// One reading of `remote_domain_get_info_ret` (libvirt procedure 35).
/// Memory is in KiB and processor time is cumulative nanoseconds since
/// the domain started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DomainStats {
    pub(crate) state: u32,
    pub(crate) max_mem_kib: u64,
    pub(crate) memory_kib: u64,
    pub(crate) vcpus: u32,
    pub(crate) cpu_time_ns: u64,
}

#[async_trait]
pub(crate) trait LibvirtApi: Send + Sync {
    async fn domain_define_xml(&self, xml: &str) -> Result<Domain, ApiError>;
    async fn domain_create(&self, domain: &Domain) -> Result<(), ApiError>;
    async fn domain_shutdown(&self, domain: &Domain) -> Result<(), ApiError>;
    async fn domain_reboot(&self, domain: &Domain, flags: u32) -> Result<(), ApiError>;
    async fn domain_destroy(&self, domain: &Domain) -> Result<(), ApiError>;
    async fn domain_undefine_flags(&self, domain: &Domain, flags: u32) -> Result<(), ApiError>;
    async fn domain_set_autostart(&self, domain: &Domain, value: i32) -> Result<(), ApiError>;
    async fn domain_lookup_by_name(&self, name: &str) -> Result<Domain, ApiError>;
    async fn domain_get_state(&self, domain: &Domain, flags: u32) -> Result<(i32, i32), ApiError>;
    async fn domain_get_info(&self, domain: &Domain) -> Result<DomainStats, ApiError>;
    async fn domain_memory_stats(
        &self,
        domain: &Domain,
        max_stats: u32,
        flags: u32,
    ) -> Result<Vec<(i32, u64)>, ApiError>;
    async fn connect_list_all_domains(
        &self,
        need_results: i32,
        flags: u32,
    ) -> Result<(Vec<Domain>, u32), ApiError>;
    async fn capabilities(&self) -> Result<String, ApiError>;
    async fn close(&self) -> Result<(), ApiError>;
}

#[async_trait]
pub(crate) trait NetworkApi: Send + Sync {
    async fn network_lookup_by_name(&self, name: &str) -> Result<Network, ApiError>;
    async fn network_define_xml(&self, xml: &str) -> Result<Network, ApiError>;
    async fn network_create(&self, network: &Network) -> Result<(), ApiError>;
    async fn network_is_active(&self, network: &Network) -> Result<i32, ApiError>;
    async fn network_set_autostart(&self, network: &Network, value: i32) -> Result<(), ApiError>;
}

/// Reports which path a stop took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopResult {
    /// The guest honored the ACPI shutdown request.
    Graceful,
    /// The 60-second wait expired and the domain was destroyed.
    Forced,
    /// The domain was already shut off.
    AlreadyStopped,
}

/// One libvirt domain with its observed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainInfo {
    pub name: String,
    pub uuid: InstanceId,
    pub state: State,
}

/// The consumer-facing libvirt surface.
///
/// A method that names one domain takes its name and its UUID, and acts
/// only when both match. A name can pass to another instance, for example
/// after a database restore, and acting on the name alone would then reach
/// a guest that is not the caller's. A mismatch is
/// [`Error::DomainNotFound`]: the instance the caller means has no domain.
#[async_trait]
pub trait Hypervisor: Send + Sync {
    /// Defines a domain, clears libvirt autostart, and starts it.
    async fn create(&self, xml: &str) -> Result<(), Error>;
    /// Starts an already-defined domain.
    async fn start(&self, name: &str, uuid: InstanceId) -> Result<(), Error>;
    /// Requests ACPI shutdown, waits, and destroys only after the timeout.
    async fn stop(&self, name: &str, uuid: InstanceId) -> Result<StopResult, Error>;
    /// Requests a guest reboot.
    async fn reboot(&self, name: &str, uuid: InstanceId) -> Result<(), Error>;
    /// Destroys a running domain and undefines it with its NVRAM file.
    async fn remove(&self, name: &str, uuid: InstanceId) -> Result<(), Error>;
    /// Lists defined and running domains with their observed state.
    async fn list(&self) -> Result<Vec<DomainInfo>, Error>;
    /// Reads one domain's observed state.
    async fn state(&self, name: &str, uuid: InstanceId) -> Result<State, Error>;
}

/// One reading of what a domain is using, for the dashboard charts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DomainSample {
    /// Cumulative processor time since the domain started, in
    /// nanoseconds. A percentage needs two readings and the time
    /// between them.
    pub cpu_time_ns: u64,
    /// Virtual processors, the divisor that turns processor time into a
    /// share of the machine rather than of one core.
    pub vcpus: u32,
    /// Host memory really backing the guest, in KiB. This is the
    /// `rss` of the QEMU process, which libvirt reports whether or not
    /// the guest balloon driver answers. `None` when the domain does
    /// not report it.
    pub rss_kib: Option<u64>,
}

/// Optional capability for reading what a domain is using.
#[async_trait]
pub trait DomainSampler: Send + Sync {
    /// Reads one domain. A domain that is not running has no sample.
    async fn sample(&self, name: &str) -> Result<Option<DomainSample>, Error>;
}

/// Optional capability for replacing persistent domain XML.
#[async_trait]
pub trait Definer: Send + Sync {
    async fn define(&self, xml: &str) -> Result<(), Error>;
}

/// Optional capability for making the control plane the only reboot
/// restorer.
#[async_trait]
pub trait AutostartClearer: Send + Sync {
    async fn clear_autostart(&self, name: &str) -> Result<(), Error>;
}

/// Optional capability for per-user libvirt networks.
#[async_trait]
pub trait NetworkManager: Send + Sync {
    async fn ensure_network(&self, name: &str, xml: &str) -> Result<(), Error>;
}

/// A client for the libvirt XDR RPC protocol on a local Unix socket.
pub struct Client {
    api: Arc<dyn LibvirtApi>,
    network_api: Arc<dyn NetworkApi>,
    stop_timeout: Duration,
    poll_interval: Duration,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Client")
            .field("stop_timeout", &self.stop_timeout)
            .field("poll_interval", &self.poll_interval)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Connects to `qemu:///system`; `None` selects [`DEFAULT_SOCKET_PATH`].
    pub async fn connect(socket_path: Option<&Path>) -> Result<Self, Error> {
        let path = socket_path.unwrap_or(Path::new(DEFAULT_SOCKET_PATH));
        let rpc = Arc::new(RpcApi::connect(path, 0).await.map_err(|error| {
            operation_error(format!("connect to libvirtd at {}", path.display()), error)
        })?);
        Ok(Self::with_apis(rpc.clone(), rpc))
    }

    fn with_apis(api: Arc<dyn LibvirtApi>, network_api: Arc<dyn NetworkApi>) -> Self {
        Self {
            api,
            network_api,
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    /// Sends `ConnectClose` to libvirt.
    pub async fn close(&self) -> Result<(), Error> {
        self.api
            .close()
            .await
            .map_err(|error| operation_error("close libvirt connection", error))
    }

    /// Returns libvirt's host capabilities XML.
    pub async fn capabilities(&self) -> Result<String, Error> {
        self.api
            .capabilities()
            .await
            .map_err(|error| operation_error("get libvirt capabilities", error))
    }

    async fn lookup(&self, name: &str) -> Result<Domain, Error> {
        match self.api.domain_lookup_by_name(name).await {
            Ok(domain) => Ok(domain),
            Err(ApiError::Libvirt(error)) if error.code == ERR_NO_DOMAIN => {
                Err(Error::DomainNotFound(name.to_string()))
            }
            Err(error) => Err(operation_error(format!("lookup domain {name}"), error)),
        }
    }

    /// Looks a domain up and refuses one that only shares the name. Later
    /// calls pass the returned [`Domain`], which libvirt resolves by UUID,
    /// so a rename in between cannot redirect them.
    async fn lookup_exact(&self, name: &str, uuid: InstanceId) -> Result<Domain, Error> {
        let domain = self.lookup(name).await?;
        if InstanceId::from_bytes(domain.uuid) == uuid {
            Ok(domain)
        } else {
            Err(Error::DomainNotFound(name.to_string()))
        }
    }

    /// Destroys a domain. `VIR_ERR_OPERATION_INVALID` from a domain that
    /// stopped on its own is success: the goal state holds.
    async fn destroy(&self, domain: &Domain, operation: String) -> Result<(), Error> {
        match self.api.domain_destroy(domain).await {
            Ok(()) => Ok(()),
            Err(ApiError::Libvirt(error))
                if error.code == ERR_OPERATION_INVALID
                    && self.domain_state(domain).await? == State::Stopped =>
            {
                Ok(())
            }
            Err(error) => Err(operation_error(operation, error)),
        }
    }

    async fn domain_state(&self, domain: &Domain) -> Result<State, Error> {
        let (state, _) = self
            .api
            .domain_get_state(domain, 0)
            .await
            .map_err(|error| {
                operation_error(format!("get state of domain {}", domain.name), error)
            })?;
        Ok(state_from_libvirt(state))
    }
}

#[async_trait]
impl Hypervisor for Client {
    /// A failed start undefines the new definition so a retry cannot hit a
    /// stale domain. Autostart is cleared first because Bento restores the
    /// desired state after a host reboot.
    async fn create(&self, xml: &str) -> Result<(), Error> {
        let domain = self
            .api
            .domain_define_xml(xml)
            .await
            .map_err(|error| operation_error("define domain", error))?;
        if let Err(error) = self.api.domain_set_autostart(&domain, 0).await {
            let _ = self
                .api
                .domain_undefine_flags(&domain, DOMAIN_UNDEFINE_NVRAM)
                .await;
            return Err(operation_error(
                format!("clear autostart on {}", domain.name),
                error,
            ));
        }
        if let Err(error) = self.api.domain_create(&domain).await {
            // A lost reply does not mean the start failed: QEMU may be
            // running, and undefining an active domain leaves it running
            // while the caller deletes its disks. Destroy it first.
            let mut cleanup = Vec::new();
            if matches!(error, ApiError::Io(_)) {
                match self.domain_state(&domain).await {
                    Ok(State::Stopped) => {}
                    Ok(_) => {
                        if let Err(error) = self.api.domain_destroy(&domain).await {
                            cleanup.push(format!("destroy: {error}"));
                        }
                    }
                    Err(error) => cleanup.push(format!("read state: {error}")),
                }
            }
            if let Err(error) = self
                .api
                .domain_undefine_flags(&domain, DOMAIN_UNDEFINE_NVRAM)
                .await
            {
                cleanup.push(format!("undefine: {error}"));
            }
            let start_error = operation_error(format!("start domain {}", domain.name), error);
            if cleanup.is_empty() {
                return Err(start_error);
            }
            // The caller must know the domain can still exist.
            return Err(Error::StartCleanupFailed {
                start: Box::new(start_error),
                cleanup,
            });
        }
        Ok(())
    }

    async fn start(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        let domain = self.lookup_exact(name, uuid).await?;
        self.api
            .domain_create(&domain)
            .await
            .map_err(|error| operation_error(format!("start domain {name}"), error))
    }

    async fn stop(&self, name: &str, uuid: InstanceId) -> Result<StopResult, Error> {
        let domain = self.lookup_exact(name, uuid).await?;
        if self.domain_state(&domain).await? == State::Stopped {
            return Ok(StopResult::AlreadyStopped);
        }
        match self.api.domain_shutdown(&domain).await {
            Ok(()) => {}
            // The guest powered off between the state read and the call.
            Err(ApiError::Libvirt(error))
                if error.code == ERR_OPERATION_INVALID
                    && self.domain_state(&domain).await? == State::Stopped =>
            {
                return Ok(StopResult::AlreadyStopped);
            }
            Err(error) => {
                return Err(operation_error(format!("shutdown domain {name}"), error));
            }
        }

        let mut elapsed = Duration::ZERO;
        loop {
            if self.domain_state(&domain).await? == State::Stopped {
                return Ok(StopResult::Graceful);
            }
            if elapsed >= self.stop_timeout {
                break;
            }
            tokio::time::sleep(self.poll_interval).await;
            elapsed += self.poll_interval;
        }
        self.destroy(
            &domain,
            format!("destroy domain {name} after shutdown timeout"),
        )
        .await?;
        Ok(StopResult::Forced)
    }

    async fn reboot(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        let domain = self.lookup_exact(name, uuid).await?;
        self.api
            .domain_reboot(&domain, 0)
            .await
            .map_err(|error| operation_error(format!("reboot domain {name}"), error))
    }

    async fn remove(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        let domain = self.lookup_exact(name, uuid).await?;
        if self.domain_state(&domain).await? != State::Stopped {
            self.destroy(&domain, format!("destroy domain {name}"))
                .await?;
        }
        self.api
            .domain_undefine_flags(&domain, DOMAIN_UNDEFINE_NVRAM)
            .await
            .map_err(|error| operation_error(format!("undefine domain {name}"), error))
    }

    async fn list(&self) -> Result<Vec<DomainInfo>, Error> {
        let (domains, _) = self
            .api
            .connect_list_all_domains(1, 0)
            .await
            .map_err(|error| operation_error("list domains", error))?;
        let mut infos = Vec::with_capacity(domains.len());
        for domain in domains {
            let state = match self.domain_state(&domain).await {
                Ok(state) => state,
                // The domain was removed after the list call. One vanished
                // entry must not fail the whole poll.
                Err(error) if error.is_libvirt_code(ERR_NO_DOMAIN) => continue,
                Err(error) => return Err(error),
            };
            infos.push(DomainInfo {
                name: domain.name.clone(),
                uuid: InstanceId::from_bytes(domain.uuid),
                state,
            });
        }
        Ok(infos)
    }

    async fn state(&self, name: &str, uuid: InstanceId) -> Result<State, Error> {
        let domain = self.lookup_exact(name, uuid).await?;
        self.domain_state(&domain).await
    }
}

/// `VIR_DOMAIN_MEMORY_STAT_RSS`. See `libvirt-domain.h`.
const MEMORY_STAT_RSS: i32 = 7;
/// Enough room for every tag libvirt defines today, with headroom.
const MEMORY_STAT_MAX: u32 = 32;

#[async_trait]
impl DomainSampler for Client {
    async fn sample(&self, name: &str) -> Result<Option<DomainSample>, Error> {
        let domain = self.lookup(name).await?;
        let info = self
            .api
            .domain_get_info(&domain)
            .await
            .map_err(|error| operation_error("read domain info", error))?;
        // State 1 is running. A stopped domain has no reading, and its
        // memory statistics are an error rather than an empty answer.
        if info.state != 1 {
            return Ok(None);
        }
        // No memory statistics means the guest driver has not reported;
        // the chart then shows processor time alone.
        let rss_kib = match self
            .api
            .domain_memory_stats(&domain, MEMORY_STAT_MAX, 0)
            .await
        {
            Ok(stats) => stats
                .into_iter()
                .find(|(tag, _)| *tag == MEMORY_STAT_RSS)
                .map(|(_, value)| value),
            Err(_) => None,
        };
        Ok(Some(DomainSample {
            cpu_time_ns: info.cpu_time_ns,
            vcpus: info.vcpus,
            rss_kib,
        }))
    }
}

#[async_trait]
impl Definer for Client {
    async fn define(&self, xml: &str) -> Result<(), Error> {
        self.api
            .domain_define_xml(xml)
            .await
            .map(|_| ())
            .map_err(|error| operation_error("define domain", error))
    }
}

#[async_trait]
impl AutostartClearer for Client {
    async fn clear_autostart(&self, name: &str) -> Result<(), Error> {
        let domain = self.lookup(name).await?;
        self.api
            .domain_set_autostart(&domain, 0)
            .await
            .map_err(|error| operation_error(format!("clear autostart on {name}"), error))
    }
}

#[async_trait]
impl NetworkManager for Client {
    async fn ensure_network(&self, name: &str, xml: &str) -> Result<(), Error> {
        let api = &self.network_api;
        let network = match api.network_lookup_by_name(name).await {
            Ok(network) => network,
            Err(ApiError::Libvirt(error)) if error.code == ERR_NO_NETWORK => api
                .network_define_xml(xml)
                .await
                .map_err(|error| operation_error(format!("define network {name}"), error))?,
            Err(error) => {
                return Err(operation_error(format!("lookup network {name}"), error));
            }
        };
        api.network_set_autostart(&network, 1)
            .await
            .map_err(|error| operation_error(format!("set autostart on network {name}"), error))?;
        let active = api
            .network_is_active(&network)
            .await
            .map_err(|error| operation_error(format!("check network {name}"), error))?;
        if active == 0 {
            api.network_create(&network)
                .await
                .map_err(|error| operation_error(format!("start network {name}"), error))?;
        }
        Ok(())
    }
}

fn state_from_libvirt(state: i32) -> State {
    match state {
        // running, blocked, paused, shutdown, and pmsuspended all have a
        // live QEMU process. Only its absence counts as stopped.
        1 | 2 | 3 | 4 | 7 => State::Running,
        // nostate, shutoff, and crashed.
        0 | 5 | 6 => State::Stopped,
        // An unknown number is a newer libvirt state. Assume a live process
        // so `remove` still destroys it instead of undefining it running.
        _ => State::Running,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Mutex, MutexGuard};

    use super::*;
    use crate::LibvirtError;

    /// The UUID of every domain [`FakeApi::add`] makes.
    const ADDED_UUID: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

    fn added_uuid() -> InstanceId {
        InstanceId::from_bytes(ADDED_UUID)
    }

    const DOMAIN_RUNNING: i32 = 1;
    const DOMAIN_SHUTOFF: i32 = 5;

    #[derive(Debug, Clone)]
    struct ApiDomain {
        domain: Domain,
        state: i32,
        autostart: i32,
        xml: String,
    }

    #[derive(Debug, Clone)]
    struct ApiNetwork {
        network: Network,
        active: i32,
        autostart: i32,
    }

    #[derive(Debug, Clone)]
    enum InjectedError {
        Message(String),
        Libvirt(LibvirtError),
        /// The reply was lost; the daemon may have done the work.
        Io,
    }

    impl InjectedError {
        fn api(&self) -> ApiError {
            match self {
                Self::Message(message) => ApiError::Protocol(message.clone()),
                Self::Libvirt(error) => ApiError::Libvirt(error.clone()),
                Self::Io => ApiError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "reply lost",
                )),
            }
        }
    }

    #[derive(Debug)]
    struct FakeApiInner {
        domains: HashMap<String, ApiDomain>,
        calls: Vec<String>,
        err_on: HashMap<String, InjectedError>,
        shutdown_after_polls: i32,
        polls_since_shutdown: i32,
        shutting_down: String,
        undefine_flags: Vec<u32>,
        /// Operations that apply their effect and then return the
        /// injected error, as a call whose reply was lost.
        fail_after_effect: HashSet<String>,
        /// Domains that disappear before their state is read.
        vanished: HashSet<String>,
        networks: HashMap<String, ApiNetwork>,
        net_calls: Vec<String>,
        net_err_on: HashMap<String, InjectedError>,
        define_xml: String,
        /// What the fake answers for procedures 35 and 159. `None` for
        /// the memory stats models a guest whose driver never reported.
        cpu_time_ns: u64,
        rss_kib: Option<u64>,
    }

    impl Default for FakeApiInner {
        fn default() -> Self {
            Self {
                domains: HashMap::new(),
                calls: Vec::new(),
                err_on: HashMap::new(),
                shutdown_after_polls: -1,
                polls_since_shutdown: 0,
                shutting_down: String::new(),
                undefine_flags: Vec::new(),
                fail_after_effect: HashSet::new(),
                vanished: HashSet::new(),
                networks: HashMap::new(),
                net_calls: Vec::new(),
                net_err_on: HashMap::new(),
                define_xml: String::new(),
                cpu_time_ns: 1_000_000_000,
                rss_kib: Some(512 * 1024),
            }
        }
    }

    #[derive(Debug, Default)]
    struct FakeApi {
        inner: Mutex<FakeApiInner>,
    }

    impl FakeApi {
        fn lock(&self) -> MutexGuard<'_, FakeApiInner> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        fn add(&self, name: &str, state: i32) {
            let mut inner = self.lock();
            let id = inner.domains.len() as i32 + 1;
            inner.domains.insert(
                name.to_string(),
                ApiDomain {
                    domain: Domain {
                        name: name.to_string(),
                        uuid: ADDED_UUID,
                        id,
                    },
                    state,
                    autostart: 1,
                    xml: String::new(),
                },
            );
        }

        fn fail(&self, operation: &str, message: &str) {
            self.lock().err_on.insert(
                operation.to_string(),
                InjectedError::Message(message.to_string()),
            );
        }

        fn call(inner: &mut FakeApiInner, operation: &str) -> Result<(), ApiError> {
            inner.calls.push(operation.to_string());
            if let Some(error) = inner.err_on.get(operation) {
                return Err(error.api());
            }
            Ok(())
        }

        /// Like `call`, but an operation in `fail_after_effect` returns its
        /// error only after the caller has applied its effect.
        fn call_with_effect(
            inner: &mut FakeApiInner,
            operation: &str,
            name: &str,
            state: i32,
        ) -> Result<(), ApiError> {
            let result = Self::call(inner, operation);
            if (result.is_ok() || inner.fail_after_effect.contains(operation))
                && let Some(entry) = inner.domains.get_mut(name)
            {
                entry.state = state;
            }
            result
        }

        fn net_call(inner: &mut FakeApiInner, operation: &str) -> Result<(), ApiError> {
            inner.net_calls.push(operation.to_string());
            if let Some(error) = inner.net_err_on.get(operation) {
                return Err(error.api());
            }
            Ok(())
        }
    }

    #[async_trait]
    impl LibvirtApi for FakeApi {
        async fn domain_define_xml(&self, xml: &str) -> Result<Domain, ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "define")?;
            let domain = Domain {
                name: "defined".to_string(),
                uuid: [0; 16],
                id: -1,
            };
            inner.domains.insert(
                domain.name.clone(),
                ApiDomain {
                    domain: domain.clone(),
                    state: DOMAIN_SHUTOFF,
                    autostart: 1,
                    xml: xml.to_string(),
                },
            );
            Ok(domain)
        }

        async fn domain_create(&self, domain: &Domain) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::call_with_effect(&mut inner, "create", &domain.name, DOMAIN_RUNNING)
        }

        async fn domain_shutdown(&self, domain: &Domain) -> Result<(), ApiError> {
            let mut inner = self.lock();
            // A guest that powers off during the call fails it with
            // "not running"; on success the state changes later, by polls.
            let result = Self::call(&mut inner, "shutdown");
            if result.is_err()
                && inner.fail_after_effect.contains("shutdown")
                && let Some(entry) = inner.domains.get_mut(&domain.name)
            {
                entry.state = DOMAIN_SHUTOFF;
            }
            result?;
            if !inner.domains.contains_key(&domain.name) {
                return Err(ApiError::Protocol(format!(
                    "no such domain {:?}",
                    domain.name
                )));
            }
            inner.shutting_down.clone_from(&domain.name);
            inner.polls_since_shutdown = 0;
            Ok(())
        }

        async fn domain_reboot(&self, domain: &Domain, _flags: u32) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "reboot")?;
            if inner.domains.contains_key(&domain.name) {
                Ok(())
            } else {
                Err(ApiError::Protocol(format!(
                    "no such domain {:?}",
                    domain.name
                )))
            }
        }

        async fn domain_destroy(&self, domain: &Domain) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::call_with_effect(&mut inner, "destroy", &domain.name, DOMAIN_SHUTOFF)
        }

        async fn domain_undefine_flags(&self, domain: &Domain, flags: u32) -> Result<(), ApiError> {
            let mut inner = self.lock();
            inner.undefine_flags.push(flags);
            Self::call(&mut inner, "undefine")?;
            if flags & DOMAIN_UNDEFINE_NVRAM == 0 {
                return Err(ApiError::Protocol(format!(
                    "cannot undefine domain {}: it owns an NVRAM file",
                    domain.name
                )));
            }
            // Real libvirt keeps an active domain as a transient one.
            if inner.domains.get(&domain.name).map(|entry| entry.state) == Some(DOMAIN_RUNNING) {
                return Ok(());
            }
            inner
                .domains
                .remove(&domain.name)
                .ok_or_else(|| ApiError::Protocol(format!("no such domain {:?}", domain.name)))?;
            Ok(())
        }

        async fn domain_set_autostart(&self, domain: &Domain, value: i32) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "autostart")?;
            inner
                .domains
                .get_mut(&domain.name)
                .ok_or_else(|| ApiError::Protocol(format!("no such domain {:?}", domain.name)))?
                .autostart = value;
            Ok(())
        }

        async fn domain_lookup_by_name(&self, name: &str) -> Result<Domain, ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "lookup")?;
            inner
                .domains
                .get(name)
                .map(|domain| domain.domain.clone())
                .ok_or_else(|| ApiError::Protocol(format!("no such domain {name:?}")))
        }

        async fn domain_get_state(
            &self,
            domain: &Domain,
            _flags: u32,
        ) -> Result<(i32, i32), ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "state")?;
            if inner.vanished.contains(&domain.name) {
                return Err(ApiError::Libvirt(LibvirtError {
                    code: ERR_NO_DOMAIN,
                    message: "no domain".to_string(),
                }));
            }
            if inner.shutting_down == domain.name && inner.shutdown_after_polls >= 0 {
                inner.polls_since_shutdown += 1;
                if inner.polls_since_shutdown > inner.shutdown_after_polls {
                    inner.domains.get_mut(&domain.name).unwrap().state = DOMAIN_SHUTOFF;
                }
            }
            let state = inner
                .domains
                .get(&domain.name)
                .ok_or_else(|| ApiError::Protocol(format!("no such domain {:?}", domain.name)))?
                .state;
            Ok((state, 0))
        }

        async fn domain_get_info(&self, domain: &Domain) -> Result<DomainStats, ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "info")?;
            let state = inner
                .domains
                .get(&domain.name)
                .ok_or_else(|| ApiError::Protocol(format!("no such domain {:?}", domain.name)))?
                .state;
            Ok(DomainStats {
                state: state as u32,
                max_mem_kib: 2 * 1024 * 1024,
                memory_kib: 2 * 1024 * 1024,
                vcpus: 2,
                cpu_time_ns: inner.cpu_time_ns,
            })
        }

        async fn domain_memory_stats(
            &self,
            domain: &Domain,
            _max_stats: u32,
            _flags: u32,
        ) -> Result<Vec<(i32, u64)>, ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "memstats")?;
            if !inner.domains.contains_key(&domain.name) {
                return Err(ApiError::Protocol(format!(
                    "no such domain {:?}",
                    domain.name
                )));
            }
            // A real answer carries tags the caller does not want, so the
            // fake does too.
            let mut stats = vec![(4_i32, 900_u64), (6, 2 * 1024 * 1024)];
            if let Some(rss) = inner.rss_kib {
                stats.push((MEMORY_STAT_RSS, rss));
            }
            Ok(stats)
        }

        async fn connect_list_all_domains(
            &self,
            _need_results: i32,
            _flags: u32,
        ) -> Result<(Vec<Domain>, u32), ApiError> {
            let mut inner = self.lock();
            Self::call(&mut inner, "list")?;
            let domains: Vec<_> = inner
                .domains
                .values()
                .map(|entry| entry.domain.clone())
                .collect();
            let count = domains.len() as u32;
            Ok((domains, count))
        }

        async fn capabilities(&self) -> Result<String, ApiError> {
            Ok("<capabilities/>".to_string())
        }

        async fn close(&self) -> Result<(), ApiError> {
            Ok(())
        }
    }

    #[async_trait]
    impl NetworkApi for FakeApi {
        async fn network_lookup_by_name(&self, name: &str) -> Result<Network, ApiError> {
            let mut inner = self.lock();
            Self::net_call(&mut inner, "lookup")?;
            inner
                .networks
                .get(name)
                .map(|entry| entry.network.clone())
                .ok_or_else(|| {
                    ApiError::Libvirt(LibvirtError {
                        code: ERR_NO_NETWORK,
                        message: "network not found".to_string(),
                    })
                })
        }

        async fn network_define_xml(&self, xml: &str) -> Result<Network, ApiError> {
            let mut inner = self.lock();
            Self::net_call(&mut inner, "define")?;
            inner.define_xml = xml.to_string();
            let network = Network {
                name: "defined".to_string(),
                uuid: [0; 16],
            };
            inner.networks.insert(
                network.name.clone(),
                ApiNetwork {
                    network: network.clone(),
                    active: 0,
                    autostart: 0,
                },
            );
            Ok(network)
        }

        async fn network_create(&self, network: &Network) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::net_call(&mut inner, "start")?;
            if let Some(entry) = inner.networks.get_mut(&network.name) {
                entry.active = 1;
            }
            Ok(())
        }

        async fn network_is_active(&self, network: &Network) -> Result<i32, ApiError> {
            let mut inner = self.lock();
            Self::net_call(&mut inner, "isactive")?;
            Ok(inner
                .networks
                .get(&network.name)
                .map_or(0, |entry| entry.active))
        }

        async fn network_set_autostart(
            &self,
            network: &Network,
            value: i32,
        ) -> Result<(), ApiError> {
            let mut inner = self.lock();
            Self::net_call(&mut inner, "autostart")?;
            if let Some(entry) = inner.networks.get_mut(&network.name) {
                entry.autostart = value;
            }
            Ok(())
        }
    }

    /// A connection with no network support, for tests of domain calls.
    struct NoNetworks;

    #[async_trait]
    impl NetworkApi for NoNetworks {
        async fn network_lookup_by_name(&self, _: &str) -> Result<Network, ApiError> {
            Err(ApiError::Protocol("networks are not supported".to_string()))
        }
        async fn network_define_xml(&self, _: &str) -> Result<Network, ApiError> {
            Err(ApiError::Protocol("networks are not supported".to_string()))
        }
        async fn network_create(&self, _: &Network) -> Result<(), ApiError> {
            Err(ApiError::Protocol("networks are not supported".to_string()))
        }
        async fn network_is_active(&self, _: &Network) -> Result<i32, ApiError> {
            Err(ApiError::Protocol("networks are not supported".to_string()))
        }
        async fn network_set_autostart(&self, _: &Network, _: i32) -> Result<(), ApiError> {
            Err(ApiError::Protocol("networks are not supported".to_string()))
        }
    }

    fn test_client(api: Arc<FakeApi>) -> Client {
        Client::with_apis(api, Arc::new(NoNetworks))
    }

    #[tokio::test]
    async fn sampler_reads_a_running_domain() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        api.lock().cpu_time_ns = 42_000_000_000;
        api.lock().rss_kib = Some(180_464);
        let client = test_client(api.clone());

        let sample = client.sample("web").await.unwrap().expect("a sample");
        assert_eq!(sample.cpu_time_ns, 42_000_000_000);
        assert_eq!(sample.vcpus, 2);
        // The RSS tag is picked out of an answer that carries others.
        assert_eq!(sample.rss_kib, Some(180_464));
    }

    #[tokio::test]
    async fn sampler_skips_a_domain_that_is_not_running() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_SHUTOFF);
        let client = test_client(api.clone());
        assert_eq!(client.sample("web").await.unwrap(), None);
        // A stopped domain is never asked for memory statistics.
        assert!(!api.lock().calls.iter().any(|call| call == "memstats"));
    }

    #[tokio::test]
    async fn a_guest_that_reports_no_memory_still_yields_processor_time() {
        // The balloon driver is absent or has never pushed statistics.
        // Processor time comes from the host either way, so the sample
        // is still worth having.
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        api.lock().rss_kib = None;
        let client = test_client(api.clone());
        let sample = client.sample("web").await.unwrap().expect("a sample");
        assert_eq!(sample.rss_kib, None);
        assert!(sample.cpu_time_ns > 0);
    }

    #[tokio::test]
    async fn a_memory_stats_failure_does_not_lose_the_whole_sample() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        api.fail("memstats", "not supported");
        let client = test_client(api.clone());
        let sample = client.sample("web").await.unwrap().expect("a sample");
        assert_eq!(sample.rss_kib, None);
    }

    #[tokio::test]
    async fn client_create_clears_autostart() {
        let api = Arc::new(FakeApi::default());
        let client = test_client(api.clone());
        client.create("<domain/>").await.unwrap();
        let inner = api.lock();
        let domain = inner.domains.get("defined").unwrap();
        assert_eq!(domain.autostart, 0);
        assert_eq!(domain.state, DOMAIN_RUNNING);
        assert_eq!(inner.calls, ["define", "autostart", "create"]);
    }

    #[tokio::test]
    async fn client_create_undefines_on_start_failure() {
        let api = Arc::new(FakeApi::default());
        api.fail("create", "no memory");
        let client = test_client(api.clone());
        assert!(client.create("<domain/>").await.is_err());
        assert!(!api.lock().domains.contains_key("defined"));
    }

    #[tokio::test(start_paused = true)]
    async fn client_stop_gracefully() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        api.lock().shutdown_after_polls = 3;
        let client = test_client(api.clone());
        let started = tokio::time::Instant::now();
        assert_eq!(
            client.stop("web", added_uuid()).await.unwrap(),
            StopResult::Graceful
        );
        assert!(!api.lock().calls.iter().any(|call| call == "destroy"));
        assert_eq!(started.elapsed(), 3 * DEFAULT_POLL_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn client_stop_forces_after_sixty_seconds() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        let client = test_client(api.clone());
        let started = tokio::time::Instant::now();
        assert_eq!(
            client.stop("web", added_uuid()).await.unwrap(),
            StopResult::Forced
        );
        assert_eq!(api.lock().domains["web"].state, DOMAIN_SHUTOFF);
        assert_eq!(started.elapsed(), DEFAULT_STOP_TIMEOUT);
    }

    #[tokio::test]
    async fn client_stop_of_stopped_domain_is_a_noop() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_SHUTOFF);
        let client = test_client(api.clone());
        assert_eq!(
            client.stop("web", added_uuid()).await.unwrap(),
            StopResult::AlreadyStopped
        );
        assert!(
            !api.lock()
                .calls
                .iter()
                .any(|call| matches!(call.as_str(), "shutdown" | "destroy"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn client_stop_is_cancel_safe_while_sleeping() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        let client = test_client(api);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), client.stop("web", added_uuid()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn client_remove_destroys_only_a_running_domain() {
        for (state, should_destroy) in [(DOMAIN_RUNNING, true), (DOMAIN_SHUTOFF, false)] {
            let api = Arc::new(FakeApi::default());
            api.add("web", state);
            let client = test_client(api.clone());
            client.remove("web", added_uuid()).await.unwrap();
            let inner = api.lock();
            assert!(!inner.domains.contains_key("web"));
            assert_eq!(
                inner.calls.iter().any(|call| call == "destroy"),
                should_destroy
            );
        }
    }

    #[tokio::test]
    async fn every_undefine_carries_the_nvram_flag() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        let client = test_client(api.clone());
        client.remove("web", added_uuid()).await.unwrap();
        assert_eq!(api.lock().undefine_flags, [DOMAIN_UNDEFINE_NVRAM]);

        let api = Arc::new(FakeApi::default());
        api.fail("create", "no memory");
        let client = test_client(api.clone());
        assert!(client.create("<domain/>").await.is_err());
        assert_eq!(api.lock().undefine_flags, [DOMAIN_UNDEFINE_NVRAM]);
    }

    #[tokio::test]
    async fn client_list_and_state() {
        let api = Arc::new(FakeApi::default());
        api.add("running-vm", DOMAIN_RUNNING);
        api.add("stopped-vm", DOMAIN_SHUTOFF);
        let client = test_client(api);
        let domains = client.list().await.unwrap();
        assert_eq!(domains.len(), 2);
        let by_name: HashMap<_, _> = domains
            .into_iter()
            .map(|domain| (domain.name, domain.state))
            .collect();
        assert_eq!(by_name["running-vm"], State::Running);
        assert_eq!(by_name["stopped-vm"], State::Stopped);
        assert_eq!(
            client.state("running-vm", added_uuid()).await.unwrap(),
            State::Running
        );
        assert!(client.state("missing", added_uuid()).await.is_err());
    }

    #[test]
    fn libvirt_states_collapse_to_observed_states() {
        for state in [1, 2, 3, 4, 7] {
            assert_eq!(state_from_libvirt(state), State::Running);
        }
        for state in [0, 5, 6] {
            assert_eq!(state_from_libvirt(state), State::Stopped);
        }
        // An unknown number must not read as stopped: `remove` would skip
        // the destroy and undefine a live domain.
        for state in [-1, 8, 99] {
            assert_eq!(state_from_libvirt(state), State::Running);
        }
    }

    #[tokio::test]
    async fn client_define() {
        let api = Arc::new(FakeApi::default());
        let client = test_client(api.clone());
        client.define("<domain/>").await.unwrap();
        assert_eq!(api.lock().domains["defined"].xml, "<domain/>");
        api.fail("define", "boom");
        assert!(client.define("<domain/>").await.is_err());
    }

    #[tokio::test]
    async fn client_clear_autostart() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_SHUTOFF);
        let client = test_client(api.clone());
        client.clear_autostart("web").await.unwrap();
        assert_eq!(api.lock().domains["web"].autostart, 0);
    }

    #[tokio::test]
    async fn client_ensures_network() {
        for case in ["missing", "inactive", "active", "lookup failure"] {
            let api = Arc::new(FakeApi::default());
            let expected: &[&str] = match case {
                "missing" => &["lookup", "define", "autostart", "isactive", "start"],
                "inactive" => {
                    api.lock().networks.insert(
                        "bento-user-1".to_string(),
                        ApiNetwork {
                            network: Network {
                                name: "bento-user-1".to_string(),
                                uuid: [0; 16],
                            },
                            active: 0,
                            autostart: 0,
                        },
                    );
                    &["lookup", "autostart", "isactive", "start"]
                }
                "active" => {
                    api.lock().networks.insert(
                        "bento-user-1".to_string(),
                        ApiNetwork {
                            network: Network {
                                name: "bento-user-1".to_string(),
                                uuid: [0; 16],
                            },
                            active: 1,
                            autostart: 0,
                        },
                    );
                    &["lookup", "autostart", "isactive"]
                }
                "lookup failure" => {
                    api.lock().net_err_on.insert(
                        "lookup".to_string(),
                        InjectedError::Message("connection lost".to_string()),
                    );
                    &["lookup"]
                }
                _ => unreachable!(),
            };
            let domain_api: Arc<dyn LibvirtApi> = api.clone();
            let network_api: Arc<dyn NetworkApi> = api.clone();
            let client = Client::with_apis(domain_api, network_api);
            let result = client.ensure_network("bento-user-1", "<network/>").await;
            assert_eq!(
                result.is_err(),
                case == "lookup failure",
                "{case}: {result:?}"
            );
            let calls = api.lock().net_calls.clone();
            assert_eq!(calls, expected, "{case}");
        }
    }

    #[tokio::test]
    async fn client_without_network_api_cannot_manage_networks() {
        let client = test_client(Arc::new(FakeApi::default()));
        assert!(client.ensure_network("n", "<network/>").await.is_err());
    }

    #[tokio::test]
    async fn lookup_maps_no_domain_error() {
        let api = Arc::new(FakeApi::default());
        api.lock().err_on.insert(
            "lookup".to_string(),
            InjectedError::Libvirt(LibvirtError {
                code: ERR_NO_DOMAIN,
                message: "no domain".to_string(),
            }),
        );
        let client = test_client(api);
        assert!(matches!(
            client.state("ghost", added_uuid()).await,
            Err(Error::DomainNotFound(_))
        ));
    }

    fn invalid(message: &str) -> InjectedError {
        InjectedError::Libvirt(LibvirtError {
            code: ERR_OPERATION_INVALID,
            message: message.to_string(),
        })
    }

    #[tokio::test]
    async fn a_start_with_a_lost_reply_leaves_no_running_domain() {
        let api = Arc::new(FakeApi::default());
        {
            let mut inner = api.lock();
            inner.err_on.insert("create".to_string(), InjectedError::Io);
            inner.fail_after_effect.insert("create".to_string());
        }
        let client = test_client(api.clone());
        assert!(client.create("<domain/>").await.is_err());
        let inner = api.lock();
        assert!(
            inner
                .domains
                .values()
                .all(|entry| entry.state != DOMAIN_RUNNING),
            "a domain is still running: {:?}",
            inner.domains
        );
        assert!(inner.domains.is_empty());
    }

    #[tokio::test]
    async fn a_start_that_failed_cleanly_is_not_destroyed() {
        let api = Arc::new(FakeApi::default());
        api.fail("create", "no memory");
        let client = test_client(api.clone());
        assert!(client.create("<domain/>").await.is_err());
        assert!(!api.lock().calls.iter().any(|call| call == "destroy"));
    }

    #[tokio::test]
    async fn a_failed_cleanup_after_a_lost_reply_is_reported() {
        let api = Arc::new(FakeApi::default());
        {
            let mut inner = api.lock();
            inner.err_on.insert("create".to_string(), InjectedError::Io);
            inner.fail_after_effect.insert("create".to_string());
        }
        api.lock()
            .err_on
            .insert("destroy".to_string(), InjectedError::Io);
        let client = test_client(api.clone());
        let error = client.create("<domain/>").await.unwrap_err();
        assert!(error.to_string().contains("cleanup failed"), "{error}");
    }

    #[tokio::test]
    async fn stop_treats_a_guest_that_powered_off_meanwhile_as_stopped() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        {
            let mut inner = api.lock();
            inner
                .err_on
                .insert("shutdown".to_string(), invalid("domain is not running"));
            inner.fail_after_effect.insert("shutdown".to_string());
        }
        let client = test_client(api);
        assert_eq!(
            client.stop("web", added_uuid()).await.unwrap(),
            StopResult::AlreadyStopped
        );
    }

    #[tokio::test]
    async fn stop_still_fails_on_an_invalid_operation_while_the_domain_runs() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        api.lock()
            .err_on
            .insert("shutdown".to_string(), invalid("busy"));
        let client = test_client(api);
        assert!(client.stop("web", added_uuid()).await.is_err());
    }

    #[tokio::test]
    async fn remove_treats_a_guest_that_powered_off_meanwhile_as_stopped() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        {
            let mut inner = api.lock();
            inner
                .err_on
                .insert("destroy".to_string(), invalid("domain is not running"));
            inner.fail_after_effect.insert("destroy".to_string());
        }
        let client = test_client(api.clone());
        client.remove("web", added_uuid()).await.unwrap();
        assert!(api.lock().domains.is_empty());
    }

    #[tokio::test]
    async fn list_skips_a_domain_that_vanished_after_the_list_call() {
        let api = Arc::new(FakeApi::default());
        api.add("kept", DOMAIN_RUNNING);
        api.add("gone", DOMAIN_RUNNING);
        api.lock().vanished.insert("gone".to_string());
        let client = test_client(api);
        let domains = client.list().await.unwrap();
        assert_eq!(domains.len(), 1);
        assert_eq!(domains[0].name, "kept");
    }

    #[tokio::test]
    async fn an_action_leaves_another_domain_with_the_same_name_alone() {
        let api = Arc::new(FakeApi::default());
        api.add("web", DOMAIN_RUNNING);
        let client = test_client(api.clone());
        let other = InstanceId::from_u128(2);

        assert!(matches!(
            client.remove("web", other).await,
            Err(Error::DomainNotFound(name)) if name == "web"
        ));
        assert!(matches!(
            client.stop("web", other).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            client.start("web", other).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            client.reboot("web", other).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            client.state("web", other).await,
            Err(Error::DomainNotFound(_))
        ));

        // Nothing past the lookup reached libvirt.
        let inner = api.lock();
        assert!(inner.calls.iter().all(|call| call == "lookup"));
        assert_eq!(inner.domains["web"].state, DOMAIN_RUNNING);
    }
}
