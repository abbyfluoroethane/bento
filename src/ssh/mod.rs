//! `bentod sshd`: the SSH frontend.

pub mod cli;
pub mod guest;
pub mod keys;
mod lobby;

use std::sync::Arc;
use std::time::Duration;

use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, Handle, Msg, Session as Connection, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelMsg, ChannelOpenFailure};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};

use self::cli::{Client, Console};
use self::guest::{End, Guests, Input, Output, Pty, Session, Start};
use self::lobby::{Lobby, Place};
use crate::config::Config;
use crate::error::{Context, Result};
use crate::store::Store;
use crate::types::{Access, Time, User, random_token, secret_hash};

const MAX_SESSIONS: usize = 10;
const LINK_TTL: Duration = Duration::from_secs(180);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

struct Frontend {
    config: Arc<Config>,
    store: Arc<Store>,
    guests: Guests,
    client: Client,
}

pub async fn serve(config: Arc<Config>) -> Result<()> {
    let host_key = keys::load_or_create(&config.key_dir, keys::HOST_KEY)?;
    let frontend_key = keys::load_or_create(&config.key_dir, keys::FRONTEND_KEY)?;
    let store = Arc::new(Store::open(&config.db_path)?);
    let frontend = Arc::new(Frontend {
        client: Client::new(&config, keys::internal_key(&frontend_key)?),
        guests: Guests { store: Arc::clone(&store), key: frontend_key },
        store,
        config: Arc::clone(&config),
    });
    crate::raise_file_limit()?;
    let listener = TcpListener::bind(config.listen.ssh)
        .await
        .with_context(|| format!("listen on {}", config.listen.ssh))?;
    tracing::info!(listen = %config.listen.ssh, "SSH frontend listening");
    let mut settings = server::Config::default();
    settings.keys = vec![PrivateKey::clone(&host_key)];
    settings.keepalive_interval = Some(Duration::from_secs(30));
    settings.auth_rejection_time_initial = Some(Duration::ZERO);
    tokio::select! {
        () = accept(frontend, Arc::new(settings), listener) => {}
        () = crate::shutdown() => {}
    }
    Ok(())
}

async fn accept(frontend: Arc<Frontend>, settings: Arc<server::Config>, listener: TcpListener) {
    let lobby = Arc::new(Lobby::default());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!("accept: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(place) = lobby.enter(peer.ip()) else {
            tracing::debug!(%peer, "too many connections have not signed in");
            continue;
        };
        let _ = stream.set_nodelay(true);
        tokio::spawn(connection(Arc::clone(&frontend), Arc::clone(&settings), stream, place));
    }
}

async fn connection(
    frontend: Arc<Frontend>,
    settings: Arc<server::Config>,
    stream: TcpStream,
    place: Place,
) {
    let (sign_in, signed_in) = oneshot::channel();
    let visitor = Visitor {
        frontend,
        login: String::new(),
        who: None,
        sign_in: Some(sign_in),
        sessions: Arc::new(Semaphore::new(MAX_SESSIONS)),
    };
    let session = async { server::start_stream(settings, stream, visitor).await?.1.await };
    tokio::select! {
        res = session => if let Err(err) = res { tracing::debug!("SSH connection: {err:#}"); },
        () = deadline(signed_in, place) => {}
    }
}

async fn deadline(signed_in: oneshot::Receiver<bool>, place: Place) {
    match tokio::time::timeout(LOGIN_TIMEOUT, signed_in).await {
        Ok(Ok(true)) => {
            drop(place);
            std::future::pending().await
        }
        Ok(Ok(false)) => tokio::time::sleep(LINK_TTL + LOGIN_TIMEOUT).await,
        _ => {}
    }
}

#[derive(Clone)]
enum Who {
    User(User),
    Stranger(Box<PublicKey>),
}

struct Visitor {
    frontend: Arc<Frontend>,
    login: String,
    who: Option<Who>,
    sign_in: Option<oneshot::Sender<bool>>,
    sessions: Arc<Semaphore>,
}

impl server::Handler for Visitor {
    type Error = anyhow::Error;

    async fn auth_publickey(&mut self, login: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        let key = key.public_key;
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        self.login = login.to_owned();
        self.who = Some(match self.frontend.store.user_with_key(&fp)? {
            Some(user) => Who::User(user),
            None => Who::Stranger(Box::new(key.clone())),
        });
        if let Some(tx) = self.sign_in.take() {
            let _ = tx.send(matches!(self.who, Some(Who::User(_))));
        }
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        connection: &mut Connection,
    ) -> Result<()> {
        let Some(who) = self.who.clone() else {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        };
        let cost = if matches!(who, Who::Stranger(_)) { MAX_SESSIONS as u32 } else { 1 };
        let Ok(permit) = Arc::clone(&self.sessions).try_acquire_many_owned(cost) else {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
            return Ok(());
        };
        reply.accept().await;
        let (frontend, login, handle) =
            (Arc::clone(&self.frontend), self.login.clone(), connection.handle());
        tokio::spawn(async move {
            frontend.session(channel, handle, &login, who).await;
            drop(permit);
        });
        Ok(())
    }

    async fn pty_request(
        &mut self,
        ch: ChannelId,
        _: &str,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        conn: &mut Connection,
    ) -> Result<()> {
        Ok(conn.channel_success(ch)?)
    }
    async fn shell_request(&mut self, ch: ChannelId, conn: &mut Connection) -> Result<()> {
        Ok(conn.channel_success(ch)?)
    }
    async fn exec_request(&mut self, ch: ChannelId, _: &[u8], conn: &mut Connection) -> Result<()> {
        Ok(conn.channel_success(ch)?)
    }
    async fn subsystem_request(
        &mut self,
        ch: ChannelId,
        _: &str,
        conn: &mut Connection,
    ) -> Result<()> {
        Ok(conn.channel_success(ch)?)
    }
}

impl Frontend {
    async fn session(&self, mut channel: Channel<Msg>, handle: Handle, login: &str, who: Who) {
        let id = channel.id();
        let (to_session, input) = mpsc::channel(64);
        let Some((pty, start)) = setup(&mut channel, &to_session).await else {
            let _ = handle.close(id).await;
            return;
        };
        let (output, mut from_session) = mpsc::channel::<Output>(64);
        let writer = {
            let handle = handle.clone();
            tokio::spawn(async move {
                while let Some(out) = from_session.recv().await {
                    let ok = match out {
                        Output::Out(d) => handle.data(id, d).await.is_ok(),
                        Output::Err(d) => handle.extended_data(id, 1, d).await.is_ok(),
                    };
                    if !ok {
                        return;
                    }
                }
            })
        };
        let reader = tokio::spawn(async move {
            while let Some(msg) = channel.wait().await {
                let input = match msg {
                    ChannelMsg::Data { data } => Input::Data(data),
                    ChannelMsg::WindowChange { col_width, row_height, .. } => {
                        Input::Resize { cols: col_width, rows: row_height }
                    }
                    ChannelMsg::Eof => Input::Eof,
                    ChannelMsg::Close => return,
                    _ => continue,
                };
                if to_session.send(input).await.is_err() {
                    return;
                }
            }
        });

        let code = self.run(login, who, Session { pty, start, input, output }).await;
        let _ = writer.await;
        reader.abort();
        let _ = handle.exit_status_request(id, code).await;
        let _ = handle.eof(id).await;
        let _ = handle.close(id).await;
    }

    async fn run(&self, login: &str, who: Who, session: Session) -> u32 {
        let user = match who {
            Who::User(user) => user,
            Who::Stranger(key) => return self.offer_link(&key, Console::new(session)).await,
        };
        let vm = self
            .store
            .visible_vm_named(user.id, login)
            .ok()
            .flatten()
            .and_then(|(vm, level)| (level >= Access::Connect).then_some(vm));
        let Some(vm) = vm else {
            let command = match &session.start {
                Start::Exec(cmd) => String::from_utf8_lossy(cmd).into_owned(),
                _ => String::new(),
            };
            return cli::run(&self.config, &self.client, &user, &command, Console::new(session))
                .await;
        };
        let output = session.output.clone();
        let wake = async {
            let path = format!("/api/instances/{}/wake", vm.uuid);
            self.client.post(user.id, &path, serde_json::Value::Null).await.map(drop)
        };
        match self.guests.attach(vm.clone(), user.id, session, wake).await {
            Ok(End::Exited(code)) => code,
            Ok(End::Interrupted) => 130,
            Ok(End::Left) => 1,
            Err(err) => {
                let _ = output.send(Output::Err(format!("bento: {err:#}\r\n").into())).await;
                1
            }
        }
    }

    async fn offer_link(&self, key: &PublicKey, mut console: Console) -> u32 {
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let token = random_token();
        let created = key.to_openssh().map_err(anyhow::Error::from).and_then(|line| {
            self.store.create_pairing(
                &secret_hash(&token),
                line.trim(),
                &fp,
                key.comment().as_ref(),
                Time::now().after(LINK_TTL),
            )
        });
        let id = match created {
            Ok(id) => id,
            Err(err) => {
                tracing::error!("offering a link failed: {err:#}");
                console.err("bento: could not start a link").await;
                return 1;
            }
        };
        console
            .out(&format!(
                "bento: this key is not linked to an account\nbento:   {fp}\n\
             bento: open this within {} minutes, sign in, and confirm that fingerprint:\n\
             bento:   https://{}/link/{token}\nbento: waiting...",
                LINK_TTL.as_secs() / 60,
                self.config.base_domain
            ))
            .await;
        let linked = async {
            loop {
                if let Ok(Some(user)) = self.store.paired_user(id) {
                    return user;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::select! {
            user = linked => {
                let host = &self.config.base_domain;
                console.out(&format!(
                    "bento: linked to {} ({}), subnet {}\nbento: run `ssh {host} help` for the command list",
                    user.name, user.email, user.subnet
                )).await;
                0
            }
            () = tokio::time::sleep(LINK_TTL) => {
                console.out("bento: the link expired; connect again for a new one").await;
                1
            }
            () = console.interrupted() => 1,
        }
    }
}

async fn setup(
    channel: &mut Channel<Msg>,
    input: &mpsc::Sender<Input>,
) -> Option<(Option<Pty>, Start)> {
    let mut pty = None;
    loop {
        match channel.wait().await? {
            ChannelMsg::RequestPty { term, col_width, row_height, .. } => {
                pty = Some(Pty { term, cols: col_width, rows: row_height });
            }
            ChannelMsg::RequestShell { .. } => return Some((pty, Start::Shell)),
            ChannelMsg::Exec { command, .. } => return Some((pty, Start::Exec(command))),
            ChannelMsg::RequestSubsystem { name, .. } => {
                return Some((pty, Start::Subsystem(name)));
            }
            ChannelMsg::Data { data } => input.try_send(Input::Data(data)).ok()?,
            ChannelMsg::Eof | ChannelMsg::Close => return None,
            _ => {}
        }
    }
}
