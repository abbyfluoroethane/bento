//! `bentod sshd`: the SSH frontend.
//!
//! `ssh NAME@bento` opens a shell on a VM, and any other user name reaches the
//! command line. A key nobody registered gets a link to claim it in a browser,
//! and nothing else. This process reads the database but changes VMs only
//! through the API of `bentod serve`.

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

/// Sessions one connection may have open.
const MAX_SESSIONS: usize = 10;
const LINK_TTL: Duration = Duration::from_secs(180);
/// How long a connection has to sign in. One that waits for a link has this
/// much longer than the link lives.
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
    // Each connection and each VM session holds one. The default limit is 1024.
    crate::raise_file_limit()?;
    let listener = TcpListener::bind(config.listen.ssh)
        .await
        .with_context(|| format!("listen on {}", config.listen.ssh))?;
    tracing::info!(listen = %config.listen.ssh, "SSH frontend listening");
    let mut settings = server::Config::default();
    settings.keys = vec![PrivateKey::clone(&host_key)];
    settings.keepalive_interval = Some(Duration::from_secs(30));
    // OpenSSH first asks which methods there are, as a login that fails.
    // Answering that late would add a second to every command.
    settings.auth_rejection_time_initial = Some(Duration::ZERO);
    tokio::select! {
        () = accept(frontend, Arc::new(settings), listener) => {}
        () = crate::shutdown() => {}
    }
    Ok(())
}

/// Accepts connections for as long as the process runs.
async fn accept(frontend: Arc<Frontend>, settings: Arc<server::Config>, listener: TcpListener) {
    let lobby = Arc::new(Lobby::default());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // Out of file descriptors, for example. Others may close.
                tracing::warn!("accept: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // Without a place the stream is dropped, which closes it.
        let Some(place) = lobby.enter(peer.ip()) else {
            tracing::debug!(%peer, "too many connections have not signed in");
            continue;
        };
        tokio::spawn(connection(Arc::clone(&frontend), Arc::clone(&settings), stream, place));
    }
}

/// Serves one connection. Until a registered key signs in, it keeps its place
/// in the lobby and has a deadline.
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
    // Dropping this closes the connection, whatever it waits for. A russh
    // handle cannot do that while a key exchange is under way.
    let session = async { server::start_stream(settings, stream, visitor).await?.1.await };
    tokio::select! {
        result = session => if let Err(error) = result {
            tracing::debug!("SSH connection: {error:#}");
        },
        () = deadline(signed_in, place) => {}
    }
}

/// Resolves when a connection has had its time, which for a registered user is
/// never. `signed_in` says whether the key that signed in is registered.
async fn deadline(signed_in: oneshot::Receiver<bool>, place: Place) {
    match tokio::time::timeout(LOGIN_TIMEOUT, signed_in).await {
        Ok(Ok(true)) => {
            drop(place);
            std::future::pending().await
        }
        // A stranger waits for someone to use the link.
        Ok(Ok(false)) => tokio::time::sleep(LINK_TTL + LOGIN_TIMEOUT).await,
        _ => {}
    }
}

/// Who holds the key of a connection.
#[derive(Clone)]
enum Who {
    User(User),
    Stranger(Box<PublicKey>),
}

/// One SSH connection.
struct Visitor {
    frontend: Arc<Frontend>,
    /// The user name in `ssh NAME@bento`.
    login: String,
    who: Option<Who>,
    /// Tells `deadline` who signed in.
    sign_in: Option<oneshot::Sender<bool>>,
    sessions: Arc<Semaphore>,
}

impl server::Handler for Visitor {
    type Error = anyhow::Error;

    async fn auth_publickey(&mut self, login: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        let key = key.public_key;
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        self.login = login.to_owned();
        self.who = Some(match self.frontend.store.user_with_key(&fingerprint)? {
            Some(user) => Who::User(user),
            None => Who::Stranger(Box::new(key.clone())),
        });
        if let Some(sign_in) = self.sign_in.take() {
            let _ = sign_in.send(matches!(self.who, Some(Who::User(_))));
        }
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        connection: &mut Connection,
    ) -> Result<()> {
        let Some(who) = self.who.clone() else { return Ok(()) };
        // A stranger gets one link for each connection.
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

    // russh answers no request by itself. The session task reads the requests
    // from the channel; these only say yes.
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        connection: &mut Connection,
    ) -> Result<()> {
        Ok(connection.channel_success(channel)?)
    }
    async fn shell_request(
        &mut self,
        channel: ChannelId,
        connection: &mut Connection,
    ) -> Result<()> {
        Ok(connection.channel_success(channel)?)
    }
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _: &[u8],
        connection: &mut Connection,
    ) -> Result<()> {
        Ok(connection.channel_success(channel)?)
    }
    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        connection: &mut Connection,
    ) -> Result<()> {
        Ok(connection.channel_success(channel)?)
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
                while let Some(output) = from_session.recv().await {
                    let sent = match output {
                        Output::Out(data) => handle.data(id, data).await.is_ok(),
                        Output::Err(data) => handle.extended_data(id, 1, data).await.is_ok(),
                    };
                    if !sent {
                        return;
                    }
                }
            })
        };
        let reader = tokio::spawn(async move {
            while let Some(message) = channel.wait().await {
                let input = match message {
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
        // Everything written must arrive before the exit status.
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
        let vm = self.store.vm_named(login).ok().flatten();
        let vm = vm.filter(|vm| {
            matches!(self.store.access(user.id, vm), Ok(Some(level)) if level >= Access::Connect)
        });
        let Some(vm) = vm else {
            let command = match &session.start {
                Start::Exec(command) => String::from_utf8_lossy(command).into_owned(),
                _ => String::new(),
            };
            return cli::run(&self.client, &user, &command, Console::new(session)).await;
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
            Err(error) => {
                let _ = output.send(Output::Err(format!("bento: {error:#}\r\n").into())).await;
                1
            }
        }
    }

    /// Prints a link that claims this key, and waits for someone to use it.
    async fn offer_link(&self, key: &PublicKey, mut console: Console) -> u32 {
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let token = random_token();
        let created = key.to_openssh().map_err(anyhow::Error::from).and_then(|line| {
            let (line, comment) = (line.trim(), key.comment().to_string());
            let expires = Time::now().after(LINK_TTL);
            self.store.create_pairing(&secret_hash(&token), line, &fingerprint, &comment, expires)
        });
        let id = match created {
            Ok(id) => id,
            Err(error) => {
                tracing::error!("offering a link failed: {error:#}");
                console.err("bento: could not start a link").await;
                return 1;
            }
        };
        console
            .out(&format!(
                "bento: this key is not linked to an account\n\
                 bento:   {fingerprint}\n\
                 bento: open this within {} minutes, sign in, and confirm that fingerprint:\n\
                 bento:   https://{}/link/{token}\n\
                 bento: waiting...",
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
                console
                    .out(&format!(
                        "bento: linked to {} ({}), subnet {}\n\
                         bento: run `ssh {host} help` for the command list",
                        user.name, user.email, user.subnet
                    ))
                    .await;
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

/// Reads a channel up to the request that starts it.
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
            // Data before the start is kept, up to what the queue holds.
            ChannelMsg::Data { data } => input.try_send(Input::Data(data)).ok()?,
            ChannelMsg::Eof | ChannelMsg::Close => return None,
            _ => {}
        }
    }
}
