//! Public-key authentication, instance forwarding, key linking, and the
//! command line session for the SSH frontend (SPEC 12, 13, 18.1).
//!
//! One server answers every connection with one host key. The SSH user name
//! is the instance name; a stock client always sends one, so a known key
//! whose user name is not a reachable instance runs the CLI, and an unknown
//! key is offered a sign-in link whatever the user name says.

mod attach;
mod server;
mod session;

pub use attach::{Attached, Terminal, TerminalSize, WEB_TERM};
pub use server::{
    AsyncReadWrite, BoxedIo, CliRunner, Dialer, InstanceStore, KeyLinker, KeyStore, PairingRequest,
    PendingLink, Server, ServerConfig, StartError, Starter, TcpDialer, ZeroDialTiming,
};

/// How long the frontend waits for sshd in a freshly started instance
/// (SPEC 12 step 8).
pub const DEFAULT_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The pause between connection attempts during the sshd wait.
pub const DEFAULT_DIAL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The account cloud-init creates in every instance (SPEC 6.3).
pub const DEFAULT_GUEST_USER: &str = "bento";
