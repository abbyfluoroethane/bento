//! Joins a person's terminal to a shell in a VM (used by both sshd and the web terminal).

use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock};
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

const BOOT_TIMEOUT: Duration = Duration::from_secs(180);
const NOTICE_EVERY: Duration = Duration::from_secs(10);
const MAX_TYPED: usize = 64 * 1024;

pub struct Session {
    pub pty: Option<Pty>,
    pub start: Start,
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

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Exited(u32),
    Interrupted,
    Left,
}

pub struct Guests {
    pub store: Arc<Store>,
    pub key: Arc<PrivateKey>,
}

impl Guests {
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
            Reached::Guest(g) => g,
            Reached::Ended(end) => return Ok(end),
        };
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

    async fn reach(
        &self,
        vm: &Vm,
        session: &mut Session,
        typed: &mut Vec<Input>,
    ) -> Result<Reached> {
        const CONTROL_C: u8 = 0x03;
        let started = Instant::now();
        let connect = async {
            let mut delay = Duration::from_millis(200);
            loop {
                let err = match self.login(vm.address).await {
                    Ok(g) => return Ok(g),
                    Err(e) => e,
                };
                if started.elapsed() > BOOT_TIMEOUT || err.is::<LoginRefused>() {
                    return Err(err.context(format!("{} does not accept an SSH login", vm.name)));
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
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
                input = session.input.recv() => match input {
                    None => return Ok(Reached::Ended(End::Left)),
                    Some(Input::Data(d)) if interactive && d.contains(&CONTROL_C) => {
                        notice(session, &format!("stopped waiting; {} keeps starting", vm.name)).await;
                        return Ok(Reached::Ended(End::Interrupted));
                    }
                    Some(Input::Data(d)) => if kept < MAX_TYPED { kept += d.len(); typed.push(Input::Data(d)); }
                    Some(inp) => {
                        if matches!(inp, Input::Resize { .. }) {
                            typed.retain(|i| !matches!(i, Input::Resize { .. }));
                        }
                        if typed.len() < MAX_TYPED { typed.push(inp); }
                    }
                },
                _ = notices.tick(), if interactive => {
                    notice(session, &format!(
                        "waiting for {} to accept SSH, {}s of {}s; Control-C to stop",
                        vm.name, started.elapsed().as_secs(), BOOT_TIMEOUT.as_secs()
                    )).await;
                }
            }
        }
    }

    async fn login(&self, address: Ipv4Addr) -> Result<client::Handle<AnyHost>> {
        let mut guest = tokio::time::timeout(
            Duration::from_secs(10),
            client::connect(client_config(), (address, 22), AnyHost),
        )
        .await??;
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

fn client_config() -> Arc<client::Config> {
    static CONFIG: OnceLock<Arc<client::Config>> = OnceLock::new();
    Arc::clone(CONFIG.get_or_init(|| {
        let mut cfg = client::Config::default();
        cfg.keepalive_interval = Some(Duration::from_secs(30));
        Arc::new(cfg)
    }))
}

#[derive(Debug, thiserror::Error)]
#[error("the VM refused the frontend's key")]
struct LoginRefused;

async fn notice(session: &Session, text: &str) {
    let _ = session.output.send(Output::Err(format!("bento: {text}\r\n").into())).await;
}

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
    let mut ch = guest.channel_open_session().await?;
    if let Some(pty) = &pty {
        ch.request_pty(true, &pty.term, pty.cols, pty.rows, 0, 0, &[]).await?;
        accepted(&mut ch).await.context("open a terminal")?;
    }
    match start {
        Start::Shell => ch.request_shell(true).await?,
        Start::Exec(cmd) => ch.exec(true, cmd).await?,
        Start::Subsystem(name) => ch.request_subsystem(true, name).await?,
    }
    accepted(&mut ch).await.context("start the command")?;

    let (mut from_guest, to_guest) = ch.split();
    let send = async |inp| match inp {
        Input::Data(d) => to_guest.data_bytes(d).await,
        Input::Resize { cols, rows } => to_guest.window_change(cols, rows, 0, 0).await,
        Input::Eof => to_guest.eof().await,
    };
    for inp in typed {
        send(inp).await?;
    }
    let mut code = None;
    loop {
        tokio::select! {
            inp = input.recv() => match inp {
                Some(inp) => send(inp).await?,
                None => return Ok(End::Left),
            },
            msg = from_guest.wait() => {
                let data = match msg {
                    Some(ChannelMsg::Data { data }) => Output::Out(data),
                    Some(ChannelMsg::ExtendedData { data, .. }) => Output::Err(data),
                    Some(ChannelMsg::ExitStatus { exit_status }) => { code = Some(exit_status); continue; }
                    Some(ChannelMsg::Close) | None => return Ok(End::Exited(code.unwrap_or(1))),
                    Some(_) => continue,
                };
                if output.send(data).await.is_err() { return Ok(End::Left); }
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
