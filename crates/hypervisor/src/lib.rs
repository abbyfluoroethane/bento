//! Libvirt domain management, fixed domain XML generation, and the nested
//! virtualization probe (SPEC sections 4.2, 5, and 11).

mod arch;
mod client;
mod error;
mod fake;
mod nested;
mod rpc;
mod xdr;
mod xml;

pub use arch::{UnsupportedHostArch, host_arch};
pub use client::{
    AutostartClearer, Client, Definer, DomainInfo, DomainSample, DomainSampler, Hypervisor,
    NetworkManager, StopResult,
};
pub use error::{ERR_NO_DOMAIN, ERR_NO_NETWORK, Error, LibvirtError, XmlError};
pub use fake::{Fake, FakeDomain};
pub use nested::{NESTED_PATHS, NestedState, host_nested_state, nested_state};
pub use xml::{DomainSpec, SpecError, domain_xml};

/// The traditional local socket for the `qemu:///system` connection.
pub const DEFAULT_SOCKET_PATH: &str = "/var/run/libvirt/libvirt-sock";
