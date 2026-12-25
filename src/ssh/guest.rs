//! Joins a person's terminal to a shell in a VM. The SSH frontend and the web
//! terminal both use it.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, Disconnect, client};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::error::{Context, Result, anyhow, bail, not_found};
use crate::node::seed::GUEST_USER;
use crate::store::Store;
use crate::types::{Access, State, UserId, Vm};

/// How long a VM gets to boot and accept SSH.
const BOOT_TIMEOUT: Duration = Duration::from_secs(180);
const NOTICE_EVERY: Duration = Duration::from_secs(10);
/// What a person may type before the VM answers.
const MAX_TYPED: usize = 64 * 1024;

pub struct Session {
    pub pty: Option<Pty>,
    pub start: Start,
    /// Closes when the person goes away.
    pub input: mpsc::Receiver<Input>,
    pub output: mpsc::Sender<Output>,
}

#[derive(Debug, Clone)]
pub struct Pty {
    pub term: String,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Debug, Clone)]
pub enum Start {
    Shell,
    Exec(Vec<u8>),
    Subsystem(String),
}

#[derive(Debug)]
pub enum Input {
    Data(Bytes),
    Resize { cols: u32, rows: u32 },
    Eof,
}

#[derive(Debug)]
pub enum Output {
    Out(Bytes),
    Err(Bytes),
}

/// How a session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Exited(u32),
    /// The person pressed Control-C while the VM was starting.
    Interrupted,
    Left,
}

pub struct Guests {
    pub store: Arc<Store>,
    pub key: Arc<PrivateKey>,
}

impl Guests {
    /// Runs a session on `vm`. `wake` starts the VM if it is off.
    pub async fn attach(
        &self,
        vm: Vm,
        user: UserId,
        mut session: Session,
        wake: impl Future<Output = Result<()>>,
    ) -> Result<End> {
        if vm.state == State::Stopped {
            notice(&session, &format!("starting {}", vm.name)).await;
            wake.await.with_context(|| format!("starting {} failed", vm.name))?;
        }
        let mut typed = Vec::new();
        let guest = match self.reach(&vm, &mut session, &mut typed).await? {
            Reached::Guest(guest) => guest,
            Reached::Ended(end) => return Ok(end),
        };
        // The wait can take minutes. Someone may have deleted the VM, taken
        // the access away, or given the address to another VM.
        let (now, _) = self.store.authorize(user, vm.uuid, Access::Connect)?;
        if now.address != vm.address {
            return Err(not_found());
        }
        self.store.touch(vm.uuid)?;
        let end = join(&guest, session, typed)
            .await
            .with_context(|| format!("the session on {}", vm.name));
        let _ = guest.disconnect(Disconnect::ByApplication, "", "en").await;
        end
    }

    /// Waits until the VM accepts an SSH login, and keeps what the person
    /// types meanwhile.
    async fn reach(
        &self,
        vm: &Vm,
        session: &mut Session,
        typed: &mut Vec<Input>,
    ) -> Result<Reached> {
        const CONTROL_C: u8 = 0x03;
        let started = Instant::now();
        let connect = async {
            loop {
                let error = match self.login(vm.address).await {
                    Ok(guest) => return Ok(guest),
                    Err(error) => error,
                };
                if started.elapsed() > BOOT_TIMEOUT || error.is::<LoginRefused>() {
                    return Err(error.context(format!("{} does not accept an SSH login", vm.name)));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::pin!(connect);
        let interactive = session.pty.is_some();
        let mut notices = tokio::time::interval_at(started + NOTICE_EVERY, NOTICE_EVERY);
        let mut kept = 0;
        loop {
            tokio::select! {
                biased;
                guest = &mut connect => return Ok(Reached::Guest(guest?)),
                input = session.input.recv(), if kept < MAX_TYPED => match input {
                    None => return Ok(Reached::Ended(End::Left)),
                    Some(Input::Data(data)) if interactive && data.contains(&CONTROL_C) => {
                        notice(session, &format!("stopped waiting; {} keeps starting", vm.name)).await;
                        return Ok(Reached::Ended(End::Interrupted));
                    }
                    Some(input) => {
                        if let Input::Data(data) = &input {
                            kept += data.len();
                        }
                        typed.push(input);
                    }
                },
                _ = notices.tick(), if interactive => {
                    let text = format!(
                        "waiting for {} to accept SSH, {}s of {}s; Control-C to stop",
                        vm.name, started.elapsed().as_secs(), BOOT_TIMEOUT.as_secs()
                    );
                    notice(session, &text).await;
                }
            }
        }
    }

    async fn login(&self, address: Ipv4Addr) -> Result<client::Handle<AnyHost>> {
        let mut config = client::Config::default();
        config.keepalive_interval = Some(Duration::from_secs(30));
        let connect = client::connect(Arc::new(config), (address, 22), AnyHost);
        let mut guest = tokio::time::timeout(Duration::from_secs(10), connect).await??;
        let key = PrivateKeyWithHashAlg::new(Arc::clone(&self.key), None);
        if !guest.authenticate_publickey(GUEST_USER, key).await?.success() {
            return Err(LoginRefused.into());
        }
        Ok(guest)
    }
}

enum Reached {
    Guest(client::Handle<AnyHost>),
    Ended(End),
}

/// Waiting does not help here: the VM runs and does not know the key.
#[derive(Debug, thiserror::Error)]
#[error("the VM refused the frontend's key")]
struct LoginRefused;

async fn notice(session: &Session, text: &str) {
    let _ = session.output.send(Output::Err(format!("bento: {text}\r\n").into())).await;
}

/// Accepts any host key. A VM's key is new on first boot, and the path to it
/// is Bento's own bridge.
///
/// It takes nothing else from a VM: russh refuses every channel that the VM
/// opens, unless a method here accepts it. Whoever is root there could
/// otherwise open them until this process runs out of memory.
struct AnyHost;
impl client::Handler for AnyHost {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        _: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

async fn join(guest: &client::Handle<AnyHost>, session: Session, typed: Vec<Input>) -> Result<End> {
    let Session { pty, start, mut input, output } = session;
    let mut channel = guest.channel_open_session().await?;
    if let Some(pty) = &pty {
        channel.request_pty(true, &pty.term, pty.cols, pty.rows, 0, 0, &[]).await?;
        accepted(&mut channel).await.context("open a terminal")?;
    }
    match start {
        Start::Shell => channel.request_shell(true).await?,
        Start::Exec(command) => channel.exec(true, command).await?,
        Start::Subsystem(name) => channel.request_subsystem(true, name).await?,
    }
    accepted(&mut channel).await.context("start the command")?;

    let (mut from_guest, to_guest) = channel.split();
    let send = async |input| match input {
        Input::Data(data) => to_guest.data_bytes(data).await,
        Input::Resize { cols, rows } => to_guest.window_change(cols, rows, 0, 0).await,
        Input::Eof => to_guest.eof().await,
    };
    for input in typed {
        send(input).await?;
    }
    let mut code = None;
    loop {
        tokio::select! {
            input = input.recv() => match input {
                Some(input) => send(input).await?,
                None => return Ok(End::Left),
            },
            message = from_guest.wait() => {
                let data = match message {
                    Some(ChannelMsg::Data { data }) => Output::Out(data),
                    Some(ChannelMsg::ExtendedData { data, .. }) => Output::Err(data),
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        code = Some(exit_status);
                        continue;
                    }
                    // Output can still follow the exit status, so only the
                    // close ends the session.
                    Some(ChannelMsg::Close) | None => return Ok(End::Exited(code.unwrap_or(1))),
                    Some(_) => continue,
                };
                if output.send(data).await.is_err() {
                    return Ok(End::Left);
                }
            }
        }
    }
}

async fn accepted(channel: &mut Channel<client::Msg>) -> Result<()> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => bail!("the VM refused"),
            Some(ChannelMsg::Close) | None => return Err(anyhow!("the VM closed the session")),
            Some(_) => {}
        }
    }
}
