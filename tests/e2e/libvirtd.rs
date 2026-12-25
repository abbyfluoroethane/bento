//! A libvirt daemon of one machine, with domains that only pretend to run.
//! It speaks the RPC protocol for the calls Bento makes, and makes real
//! bridges, so that routes and firewall rules have something to act on.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::sh;

#[derive(Clone, Debug)]
pub struct Domain {
    pub name: String,
    pub xml: String,
    pub running: bool,
}

#[derive(Default)]
pub struct State {
    pub domains: BTreeMap<String, Domain>,
    networks: BTreeMap<String, String>,
    /// The next call of a procedure fails with this message.
    pub fail: BTreeMap<u32, String>,
    /// Every call of a procedure takes this long.
    pub slow: BTreeMap<u32, Duration>,
}

#[derive(Clone)]
pub struct Libvirtd {
    pub state: Arc<Mutex<State>>,
    /// Puts a command into the machine's network namespace.
    enter: String,
}

/// Procedures of the libvirt protocol that tests disturb.
pub const START: u32 = 9;
pub const DEFINE: u32 = 11;
pub const REBOOT: u32 = 27;

type Answer = Result<Vec<u8>, (u32, String)>;

impl Libvirtd {
    pub fn start(socket: &Path, enter: &str) -> Self {
        let daemon = Self { state: Arc::default(), enter: enter.to_owned() };
        let listener = UnixListener::bind(socket).unwrap();
        let accept = daemon.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(accept.clone().serve(stream));
            }
        });
        daemon
    }

    /// The domain of a VM, by the title Bento gives it.
    pub fn domain(&self, vm: &str) -> Option<Domain> {
        let state = self.state.lock().unwrap();
        state.domains.values().find(|domain| tag(&domain.xml, "title") == vm).cloned()
    }

    pub fn fail(&self, procedure: u32, message: &str) {
        self.state.lock().unwrap().fail.insert(procedure, message.to_owned());
    }

    /// The machine loses power: nothing runs any more.
    pub fn power_loss(&self) {
        self.state.lock().unwrap().domains.values_mut().for_each(|domain| domain.running = false);
    }

    async fn serve(self, mut stream: UnixStream) {
        while let Ok(length) = stream.read_u32().await {
            let mut packet = vec![0; length as usize - 4];
            stream.read_exact(&mut packet).await.unwrap();
            let word = |at: usize| u32::from_be_bytes(packet[at..at + 4].try_into().unwrap());
            let (procedure, serial) = (word(8), word(16));
            let slow = self.state.lock().unwrap().slow.get(&procedure).copied();
            tokio::time::sleep(slow.unwrap_or_default()).await;
            let (status, body) = match self.call(procedure, &packet[24..]) {
                Ok(body) => (0_u32, body),
                Err((code, message)) => {
                    (1, [&int(code), &int(0), &int(1), &*text(&message)].concat())
                }
            };
            let mut reply = int(28 + body.len() as u32).to_vec();
            for word in [0x2000_8086, 1, procedure, 1, serial, status] {
                reply.extend(int(word));
            }
            reply.extend(body);
            if stream.write_all(&reply).await.is_err() {
                return;
            }
        }
    }

    fn call(&self, procedure: u32, args: &[u8]) -> Answer {
        let mut state = self.state.lock().unwrap();
        if let Some(message) = state.fail.remove(&procedure) {
            return Err((1, message));
        }
        let string = |at: usize| {
            let length = u32::from_be_bytes(args[at..at + 4].try_into().unwrap()) as usize;
            String::from_utf8(args[at + 4..at + 4 + length].to_vec()).unwrap()
        };
        // A domain argument is a name, "-" and its padding, and then the UUID.
        let uuid = |at: usize| uuid::Uuid::from_slice(&args[at..at + 16]).unwrap().to_string();
        let gone = || (42, "Domain not found".to_owned());
        let idle = || (55, "domain is not running".to_owned());
        Ok(match procedure {
            66 => int(0).to_vec(),
            1 => vec![],
            // Domains: define, look up, start, shut down or destroy, reboot,
            // undefine, state, and stats.
            DEFINE => {
                let xml = string(0);
                let (id, name) = (tag(&xml, "uuid"), tag(&xml, "name"));
                if state
                    .domains
                    .iter()
                    .any(|(other, domain)| (*other == id) != (domain.name == name))
                {
                    return Err((9, format!("domain {name} is already defined with another uuid")));
                }
                let running = state.domains.get(&id).is_some_and(|domain| domain.running);
                state.domains.insert(id, Domain { name: name.clone(), xml, running });
                text(&name)
            }
            23 | 24 => {
                let found = state.domains.iter().find(|(id, domain)| {
                    if procedure == 24 { **id == uuid(0) } else { domain.name == string(0) }
                });
                text(&found.ok_or_else(gone)?.1.name)
            }
            START => {
                let domain = state.domains.get_mut(&uuid(8)).ok_or_else(gone)?;
                if std::mem::replace(&mut domain.running, true) {
                    return Err((55, "domain is already running".into()));
                }
                vec![]
            }
            12 | 33 => {
                let domain = state.domains.get_mut(&uuid(8)).ok_or_else(gone)?;
                if !std::mem::replace(&mut domain.running, false) {
                    return Err(idle());
                }
                vec![]
            }
            REBOOT if state.domains.get(&uuid(8)).ok_or_else(gone)?.running => vec![],
            REBOOT => return Err(idle()),
            231 => {
                state.domains.remove(&uuid(8)).ok_or_else(gone)?;
                vec![]
            }
            212 => {
                let domain = state.domains.get(&uuid(8)).ok_or_else(gone)?;
                [int(if domain.running { 1 } else { 5 }), int(0)].concat()
            }
            344 => {
                let mut body = int(state.domains.len() as u32).to_vec();
                for (id, domain) in &state.domains {
                    body.extend(text(&domain.name));
                    body.extend(uuid::Uuid::parse_str(id).unwrap().as_bytes());
                    body.extend([int(1), int(2)].concat());
                    body.extend(
                        [&*text("state.state"), &int(1), &int(if domain.running { 1 } else { 5 })]
                            .concat(),
                    );
                    body.extend([&*text("balloon.rss"), &int(4), &2048_u64.to_be_bytes()].concat());
                }
                body
            }
            // Networks: look up, define, set autostart, is active, start.
            46 if !state.networks.contains_key(&string(0)) => {
                return Err((43, "Network not found".into()));
            }
            41 => {
                let xml = string(0);
                let name = tag(&xml, "name");
                state.networks.insert(name.clone(), xml);
                [text(&name), vec![0; 16]].concat()
            }
            46 => [text(&string(0)), vec![0; 16]].concat(),
            48 => vec![],
            152 | 39 => {
                let xml = &state.networks[&string(0)];
                let bridge = xml.split("bridge name='").nth(1).unwrap().split('\'').next().unwrap();
                let address = xml.split("ip address='").nth(1).unwrap().split('\'').next().unwrap();
                let show = format!(
                    "{} ip link show {bridge} >/dev/null 2>&1 && echo up || true",
                    self.enter
                );
                let up = sh(&show).contains("up");
                if procedure == 39 {
                    let enter = &self.enter;
                    sh(&format!("{enter} ip link add {bridge} type bridge"));
                    sh(&format!("{enter} ip addr add {address}/24 dev {bridge}"));
                    sh(&format!("{enter} ip link set {bridge} up"));
                }
                int(up.into()).to_vec()
            }
            other => panic!("the test daemon does not know procedure {other}"),
        })
    }
}

fn int(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

fn text(value: &str) -> Vec<u8> {
    let mut bytes = int(value.len() as u32).to_vec();
    bytes.extend(value.as_bytes());
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

/// The text of an XML element.
fn tag(xml: &str, name: &str) -> String {
    let (_, rest) = xml.split_once(&format!("<{name}>")).unwrap();
    rest.split_once("</").unwrap().0.to_owned()
}
