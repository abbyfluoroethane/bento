use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bento_types::{Instance, State, User, UserId};
use bytes::Bytes;
use russh::keys::PrivateKeyWithHashAlg;
use russh::server::{Handle, Msg};
use russh::{Channel, ChannelId, ChannelMsg, Disconnect, Pty};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, watch};

use tokio::time::Instant;

use crate::server::{GuestClient, KeyLinker, PairingRequest, PendingLink, Server};

pub(crate) type SessionInput = Pin<Box<dyn AsyncRead + Send>>;
pub(crate) type SessionOutput = Pin<Box<dyn AsyncWrite + Send>>;

/// Translates bare newlines to CRLF on the way to the channel.
///
/// A PTY client's terminal is in raw mode, where a bare `\n` staircases. A
/// stock sshd gets `ONLCR` from the kernel pty; this frontend writes to the
/// channel itself. The CLI writes plain `\n` (right for a redirect), so the
/// translation happens here, only when a PTY was requested.
struct CrlfWriter {
    inner: SessionOutput,
    /// Translated bytes not yet accepted by the channel.
    pending: Vec<u8>,
    offset: usize,
    /// Whether the last byte written was a carriage return, so that a CRLF
    /// the interpreter already wrote is not turned into CR CR LF.
    after_cr: bool,
}

impl CrlfWriter {
    fn new(inner: SessionOutput) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            offset: 0,
            after_cr: false,
        }
    }

    /// Pushes buffered bytes into the channel until it takes them all.
    fn poll_drain(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        while self.offset < self.pending.len() {
            match self
                .inner
                .as_mut()
                .poll_write(cx, &self.pending[self.offset..])
            {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(written)) => self.offset += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.pending.clear();
        self.offset = 0;
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for CrlfWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::task::Poll;
        // Anything left from a previous call goes first, to keep the order.
        if let Poll::Ready(Err(error)) = self.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        if !self.pending.is_empty() {
            return Poll::Pending;
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        for &byte in buf {
            if byte == b'\n' && !self.after_cr {
                self.pending.push(b'\r');
            }
            self.after_cr = byte == b'\r';
            self.pending.push(byte);
        }
        // The whole input is buffered, so it counts as written whether or not
        // the channel takes it now; `poll_flush` and the next call drain it.
        if let Poll::Ready(Err(error)) = self.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        match self.poll_drain(cx) {
            Poll::Ready(Ok(())) => self.inner.as_mut().poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        match self.poll_drain(cx) {
            Poll::Ready(Ok(())) => self.inner.as_mut().poll_shutdown(cx),
            other => other,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Authenticated {
    User(User),
    Unlinked(PairingRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) col_width: u32,
    pub(crate) row_height: u32,
    pub(crate) pix_width: u32,
    pub(crate) pix_height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PtyRequest {
    pub(crate) term: String,
    pub(crate) window: Window,
}

#[async_trait]
pub(crate) trait SessionExit: Send + Sync {
    async fn exit(&self, code: u32);

    /// Ends a session the frontend could not join; the message is already on
    /// stderr. SSH exits 1; the web terminal reports the message so the page
    /// can tell a failure from a guest exit status (SPEC 17.6).
    async fn fail(&self, message: &str) {
        let _ = message;
        self.exit(1).await;
    }
}

impl SessionParts {
    /// Tells the user what the frontend is doing. It goes to stderr: stdout
    /// belongs to the guest's command, and may be a file or a pipe.
    async fn notice(&mut self, message: &str) {
        let _ = self
            .stderr
            .write_all(format!("bento: {message}\r\n").as_bytes())
            .await;
    }

    /// Tells the client why the session cannot join the guest, then ends it
    /// as failed.
    async fn refuse(&mut self, message: String) {
        let _ = self
            .stderr
            .write_all(format!("{message}\r\n").as_bytes())
            .await;
        self.exit.fail(&message).await;
    }
}

pub(crate) struct SessionParts {
    pub(crate) user: String,
    pub(crate) raw_command: Vec<u8>,
    pub(crate) command: Vec<String>,
    pub(crate) pty: Option<PtyRequest>,
    /// The latest window size. A sender never waits, so a session that does
    /// not read sizes (CLI, link offer) cannot stall the forwarder (SPEC 12).
    pub(crate) windows: watch::Receiver<Option<Window>>,
    /// Fires on Close or connection end, not on EOF: `ssh host cmd < file`
    /// sends EOF and still wants the output. `None` for the web terminal,
    /// which drops the whole session instead (SPEC 17.6).
    pub(crate) client_gone: Option<oneshot::Receiver<()>>,
    pub(crate) stdin: SessionInput,
    pub(crate) stdout: SessionOutput,
    pub(crate) stderr: SessionOutput,
    pub(crate) exit: Arc<dyn SessionExit>,
}

/// The terminal-session seam used by dispatch; tests supply an in-memory one.
trait TermSession: Send {
    fn into_parts(self: Box<Self>) -> SessionParts;
}

struct RusshTermSession(SessionParts);

impl TermSession for RusshTermSession {
    fn into_parts(self: Box<Self>) -> SessionParts {
        self.0
    }
}

struct RusshExit {
    handle: Handle,
    channel: ChannelId,
}

#[async_trait]
impl SessionExit for RusshExit {
    async fn exit(&self, code: u32) {
        let _ = self.handle.exit_status_request(self.channel, code).await;
        let _ = self.handle.eof(self.channel).await;
        let _ = self.handle.close(self.channel).await;
    }
}

/// Most input kept for a channel that has not yet asked for a shell or a
/// command. A client that sends more is closed, not buffered.
pub(crate) const MAX_PENDING_INPUT: usize = 64 * 1024;

/// What a channel has collected before its shell or command request.
#[derive(Default)]
struct ChannelSetup {
    pty: Option<PtyRequest>,
    input: Vec<Bytes>,
    input_len: usize,
}

/// What to do after one message on a channel that has not started.
#[derive(Debug, PartialEq, Eq)]
enum SetupStep {
    Wait,
    /// The session starts with this command; empty means a shell.
    Start(Vec<u8>),
    Close,
}

impl ChannelSetup {
    /// `None` is the end of the connection.
    fn step(&mut self, message: Option<ChannelMsg>) -> SetupStep {
        match message {
            Some(ChannelMsg::RequestPty {
                term,
                col_width,
                row_height,
                pix_width,
                pix_height,
                ..
            }) => {
                self.pty = Some(PtyRequest {
                    term,
                    window: Window {
                        col_width,
                        row_height,
                        pix_width,
                        pix_height,
                    },
                });
                SetupStep::Wait
            }
            Some(ChannelMsg::RequestShell { .. }) => SetupStep::Start(Vec::new()),
            Some(ChannelMsg::Exec { command, .. }) => SetupStep::Start(command),
            Some(ChannelMsg::Data { data }) => {
                self.input_len = self.input_len.saturating_add(data.len());
                if self.input_len > MAX_PENDING_INPUT {
                    return SetupStep::Close;
                }
                self.input.push(data);
                SetupStep::Wait
            }
            // The client ended the channel before asking for anything; close
            // our side too or the channel stays open for good.
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => SetupStep::Close,
            Some(_) => SetupStep::Wait,
        }
    }
}

pub(crate) async fn process_channel(
    server: Server,
    authenticated: Authenticated,
    user_name: String,
    mut channel: Channel<Msg>,
    handle: Handle,
) {
    let channel_id = channel.id();
    let mut setup = ChannelSetup::default();
    let (pty, pending_data, raw_command) = loop {
        match setup.step(channel.wait().await) {
            SetupStep::Wait => {}
            SetupStep::Start(command) => break (setup.pty, setup.input, command),
            SetupStep::Close => {
                let _ = handle.close(channel_id).await;
                return;
            }
        }
    };

    let stdout: SessionOutput = Box::pin(channel.make_writer());
    let stderr: SessionOutput = Box::pin(channel.make_writer_ext(Some(1)));
    let (mut input_writer, input_reader) = tokio::io::duplex(64 * 1024);
    let (window_sender, window_receiver) = watch::channel(None);
    let (gone_sender, gone_receiver) = oneshot::channel();

    tokio::spawn(async move {
        for data in pending_data {
            if input_writer.write_all(&data).await.is_err() {
                return;
            }
        }
        let mut input_open = true;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    if input_open && input_writer.write_all(&data).await.is_err() {
                        return;
                    }
                }
                ChannelMsg::WindowChange {
                    col_width,
                    row_height,
                    pix_width,
                    pix_height,
                } => {
                    // Never waits: the newest size replaces the older one.
                    window_sender.send_replace(Some(Window {
                        col_width,
                        row_height,
                        pix_width,
                        pix_height,
                    }));
                }
                // EOF ends the input only. The loop goes on so that a later
                // Close, or the end of the connection, still reaches the
                // session as "client gone".
                ChannelMsg::Eof => {
                    if input_open {
                        input_open = false;
                        let _ = input_writer.shutdown().await;
                    }
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        let _ = gone_sender.send(());
    });

    let term = RusshTermSession(SessionParts {
        user: user_name,
        command: split_command(&String::from_utf8_lossy(&raw_command)),
        raw_command,
        pty,
        windows: window_receiver,
        client_gone: Some(gone_receiver),
        stdin: Box::pin(input_reader),
        stdout,
        stderr,
        exit: Arc::new(RusshExit {
            handle,
            channel: channel_id,
        }),
    });
    dispatch(&server, authenticated, Box::new(term)).await;
}

/// Routes one session. An accessible instance name is forwarded; any other
/// known-user session runs the CLI, which tolerates a stock client's local
/// login name and reveals no instance names. An unknown key is always
/// offered a link (SPEC 13).
async fn dispatch(server: &Server, authenticated: Authenticated, session: Box<dyn TermSession>) {
    let parts = session.into_parts();
    match authenticated {
        Authenticated::User(user) => {
            if let Some(instance) = resolve_instance(server, &parts.user, user.id).await {
                proxy(server, instance, Some(user.id), parts).await;
            } else {
                let SessionParts {
                    command,
                    pty,
                    stdin,
                    stdout,
                    stderr,
                    exit,
                    ..
                } = parts;
                // With a PTY the client's terminal is in raw mode, where the
                // interpreter's bare newlines would staircase down the screen.
                let (stdout, stderr): (SessionOutput, SessionOutput) = if pty.is_some() {
                    (
                        Box::pin(CrlfWriter::new(stdout)),
                        Box::pin(CrlfWriter::new(stderr)),
                    )
                } else {
                    (stdout, stderr)
                };
                let code = server.cli.run(user, command, stdin, stdout, stderr).await;
                exit.exit(exit_code(code)).await;
            }
        }
        Authenticated::Unlinked(request) => {
            offer_link(server, request, parts).await;
        }
    }
}

/// Implements SPEC 12 steps 4-6: the SSH user name is the instance name,
/// resolved to a UUID, and the connecting user must own it or hold a share on
/// that UUID.
async fn resolve_instance(server: &Server, name: &str, user_id: UserId) -> Option<Instance> {
    if name.is_empty() {
        return None;
    }
    let instance = server.instances.instance_by_name(name).await.ok()?;
    match server.instances.has_access(instance.uuid, user_id).await {
        Ok(true) => Some(instance),
        Ok(false) | Err(_) => None,
    }
}

/// Implements SPEC 12 steps 7-10 for one resolved connection.
///
/// `user_id` is rechecked after the sshd wait, which can last minutes while
/// the instance is removed, unshared, or its address reused (SPEC 12 steps
/// 5-6). The web terminal passes `None`: its caller checked access, so only
/// the identity is compared.
pub(crate) async fn proxy(
    server: &Server,
    instance: Instance,
    user_id: Option<UserId>,
    mut session: SessionParts,
) {
    // The start does not change the desired state: a connection is not a
    // request to keep the instance running.
    if instance.state == State::Stopped {
        session.notice(&format!("starting {}", instance.name)).await;
        if let Err(error) = server.starter.start_instance(instance.clone()).await {
            session
                .refuse(format!(
                    "bento: starting {} failed: {}",
                    instance.name,
                    bento_types::error_chain(&error)
                ))
                .await;
            return;
        }
    }

    let timeout = server.start_timeout;
    let mut typed = TypeAhead::default();
    let connection = match wait_guest(server, &instance, &mut session, &mut typed).await {
        GuestWait::Answered(connection) => connection,
        GuestWait::GaveUp(error) => {
            session
                .refuse(format!(
                    "bento: {} did not accept an SSH connection within {}: {error}",
                    instance.name,
                    display_duration(timeout)
                ))
                .await;
            return;
        }
        GuestWait::Interrupted => {
            session
                .notice(&format!(
                    "stopped waiting; {} keeps starting",
                    instance.name
                ))
                .await;
            session.exit.exit(EXIT_INTERRUPTED).await;
            return;
        }
        GuestWait::ClientLeft => {
            session.exit.exit(1).await;
            return;
        }
    };
    // What the user typed while waiting reaches the guest first.
    let stdin = std::mem::replace(&mut session.stdin, Box::pin(tokio::io::empty()));
    session.stdin = Box::pin(io::Cursor::new(typed.bytes).chain(stdin));

    // Re-read the instance: same UUID, address, and access, or a reused
    // address could join this user to another instance. One message for
    // every cause (SPEC 12 steps 5-6).
    if !still_the_same(server, &instance, user_id).await {
        session
            .refuse(format!("bento: {} was not found", instance.name))
            .await;
        return;
    }

    // SPEC 16.1: last_seen_at records the last SSH connection.
    let _ = server.instances.touch_last_seen(instance.uuid).await;

    // Steps 9 and 10 open the guest session and join both directions.
    join(server, &instance, connection, session).await;
}

/// The exit status of a shell command that Control-C ended.
const EXIT_INTERRUPTED: u32 = 130;

/// How often a waiting terminal is told that the wait goes on.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// How the wait for sshd in the guest ended.
enum GuestWait {
    Answered(crate::BoxedIo),
    /// The time ran out; this is the last failure.
    GaveUp(io::Error),
    /// The user pressed Control-C.
    Interrupted,
    /// The client closed the channel or the connection.
    ClientLeft,
}

/// What a terminal user types before the guest listens. A raw terminal sends
/// Control-C as a byte, so the wait has to read the keyboard to see it, and
/// everything else it reads belongs to the guest.
#[derive(Debug, Default, PartialEq, Eq)]
struct TypeAhead {
    bytes: Vec<u8>,
    ended: bool,
}

impl TypeAhead {
    /// Takes one read; an empty one is the end of the input. Returns true
    /// when the user interrupted the wait.
    fn take(&mut self, read: &[u8]) -> bool {
        const CONTROL_C: u8 = 0x03;
        if read.is_empty() {
            self.ended = true;
        }
        self.bytes.extend_from_slice(read);
        read.contains(&CONTROL_C)
    }

    /// Whether to keep reading. A full buffer leaves the rest in the channel.
    fn wants_more(&self) -> bool {
        !self.ended && self.bytes.len() < MAX_PENDING_INPUT
    }
}

/// Waits for sshd in the guest, for as long as the client wants to.
async fn wait_guest(
    server: &Server,
    instance: &Instance,
    session: &mut SessionParts,
    typed: &mut TypeAhead,
) -> GuestWait {
    let address = std::net::SocketAddr::new(instance.address.into(), 22).to_string();
    let timeout = server.start_timeout;
    let answer = wait_ssh(server, &address, timeout, server.dial_interval);
    tokio::pin!(answer);
    // Without a terminal the input is data for the command, not keys, and
    // nobody reads the progress.
    let interactive = session.pty.is_some();
    let started = Instant::now();
    let mut notices = tokio::time::interval_at(started + NOTICE_EVERY, NOTICE_EVERY);
    let mut buffer = [0_u8; 1024];
    loop {
        tokio::select! {
            biased;
            result = &mut answer => {
                return match result {
                    Ok(connection) => GuestWait::Answered(connection),
                    Err(error) => GuestWait::GaveUp(error),
                };
            }
            () = wait_client_gone(&mut session.client_gone) => return GuestWait::ClientLeft,
            read = session.stdin.read(&mut buffer), if interactive && typed.wants_more() => {
                if typed.take(&buffer[..read.unwrap_or(0)]) {
                    return GuestWait::Interrupted;
                }
            }
            _ = notices.tick(), if interactive => {
                let line = format!(
                    "waiting for {} to accept SSH, {} of {}; Control-C to stop",
                    instance.name,
                    display_duration(Duration::from_secs(started.elapsed().as_secs())),
                    display_duration(timeout),
                );
                session.notice(&line).await;
            }
        }
    }
}

async fn still_the_same(server: &Server, snapshot: &Instance, user_id: Option<UserId>) -> bool {
    let Ok(current) = server.instances.instance_by_name(&snapshot.name).await else {
        return false;
    };
    if current.uuid != snapshot.uuid || current.address != snapshot.address {
        return false;
    }
    match user_id {
        Some(user_id) => matches!(
            server.instances.has_access(current.uuid, user_id).await,
            Ok(true)
        ),
        None => true,
    }
}

/// Dials until the address accepts a connection or the timeout budget is
/// exhausted. The successful stream is reused for the SSH handshake.
async fn wait_ssh(
    server: &Server,
    address: &str,
    timeout: Duration,
    interval: Duration,
) -> io::Result<crate::BoxedIo> {
    let mut elapsed = Duration::ZERO;
    loop {
        let remaining = timeout.saturating_sub(elapsed);
        let started = tokio::time::Instant::now();
        let attempt = tokio::time::timeout(remaining, server.dialer.dial(address)).await;
        elapsed = elapsed.saturating_add(started.elapsed());
        match attempt {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) => {
                if elapsed.saturating_add(interval) >= timeout {
                    return Err(error);
                }
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connection timed out",
                ));
            }
        }
        tokio::time::sleep(interval).await;
        elapsed = elapsed.saturating_add(interval);
    }
}

/// The step of joining a guest that failed (SPEC 12 steps 9-10).
#[derive(Clone, Copy, Debug)]
enum JoinStep {
    Connect,
    OpenSession,
    RequestPty,
    RunCommand,
}

impl JoinStep {
    fn description(self) -> &'static str {
        match self {
            Self::Connect => "connecting to",
            Self::OpenSession => "opening a session on",
            Self::RequestPty => "pty request on",
            Self::RunCommand => "running the command on",
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum JoinError {
    #[error(transparent)]
    Ssh(#[from] russh::Error),
    #[error("SSH handshake timed out")]
    HandshakeTimeout,
    #[error("public key authentication failed")]
    AuthRejected,
    #[error("request rejected")]
    RequestRejected,
}

/// Opens the guest session: handshake, key auth, optional PTY, then the
/// shell or command, each acknowledged by the guest.
async fn open_guest(
    server: &Server,
    pty: Option<&PtyRequest>,
    command: &[u8],
    connection: crate::BoxedIo,
) -> Result<
    (
        russh::client::Handle<GuestClient>,
        Channel<russh::client::Msg>,
    ),
    (JoinStep, JoinError),
> {
    let config = Arc::new(russh::client::Config::default());
    let mut client = tokio::time::timeout(
        Duration::from_secs(10),
        russh::client::connect_stream(config, connection, GuestClient),
    )
    .await
    .map_err(|_| (JoinStep::Connect, JoinError::HandshakeTimeout))?
    .map_err(|error| (JoinStep::Connect, error.into()))?;

    let key: PrivateKeyWithHashAlg = server
        .guest_auth_key(&client)
        .await
        .map_err(|error| (JoinStep::Connect, error.into()))?;
    let auth = client
        .authenticate_publickey(server.guest_user.clone(), key)
        .await
        .map_err(|error| (JoinStep::Connect, error.into()))?;
    if !auth.success() {
        return Err((JoinStep::Connect, JoinError::AuthRejected));
    }

    let mut channel = client
        .channel_open_session()
        .await
        .map_err(|error| (JoinStep::OpenSession, error.into()))?;

    if let Some(pty) = pty {
        channel
            .request_pty(
                true,
                &pty.term,
                pty.window.col_width,
                pty.window.row_height,
                pty.window.pix_width,
                pty.window.pix_height,
                &[(Pty::ECHO, 1)],
            )
            .await
            .map_err(|error| (JoinStep::RequestPty, error.into()))?;
        wait_request_reply(&mut channel)
            .await
            .map_err(|()| (JoinStep::RequestPty, JoinError::RequestRejected))?;
    }

    let request = if command.is_empty() {
        channel.request_shell(true).await
    } else {
        channel.exec(true, command.to_vec()).await
    };
    request.map_err(|error| (JoinStep::RunCommand, error.into()))?;
    wait_request_reply(&mut channel)
        .await
        .map_err(|()| (JoinStep::RunCommand, JoinError::RequestRejected))?;
    Ok((client, channel))
}

async fn join(
    server: &Server,
    instance: &Instance,
    connection: crate::BoxedIo,
    mut session: SessionParts,
) {
    let (client, channel) = match open_guest(
        server,
        session.pty.as_ref(),
        &session.raw_command,
        connection,
    )
    .await
    {
        Ok(opened) => opened,
        Err((step, error)) => {
            session
                .refuse(format!(
                    "bento: {} {} failed: {error}",
                    step.description(),
                    instance.name
                ))
                .await;
            return;
        }
    };

    let (mut guest_read, guest_write) = channel.split();
    let mut stdin_open = true;
    let mut windows_open = session.pty.is_some();
    let mut client_gone = session.client_gone.take();
    let mut input_buffer = vec![0_u8; 32 * 1024];
    let mut code = 0;

    loop {
        tokio::select! {
            read = session.stdin.read(&mut input_buffer), if stdin_open => {
                match read {
                    Ok(0) => {
                        stdin_open = false;
                        let _ = guest_write.eof().await;
                    }
                    Ok(count) => {
                        if guest_write.data_bytes(Bytes::copy_from_slice(&input_buffer[..count])).await.is_err() {
                            code = 1;
                            break;
                        }
                    }
                    Err(_) => {
                        stdin_open = false;
                        let _ = guest_write.eof().await;
                    }
                }
            }
            changed = session.windows.changed(), if windows_open => {
                if changed.is_err() {
                    windows_open = false;
                } else {
                    // Copy out first: the borrow guard must not live across the await.
                    let latest = session.windows.borrow_and_update().clone();
                    if let Some(window) = latest {
                        let _ = guest_write.window_change(
                            window.col_width,
                            window.row_height,
                            window.pix_width,
                            window.pix_height,
                        ).await;
                    }
                }
            }
            // The client closed or vanished. Without this arm a command such
            // as `tail -f` keeps the guest session until the guest ends it.
            () = wait_client_gone(&mut client_gone) => {
                code = 1;
                break;
            }
            message = guest_read.wait() => {
                match message {
                    Some(ChannelMsg::Data { data }) => {
                        if session.stdout.write_all(&data).await.is_err() {
                            code = 1;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { ext: 1, data }) => {
                        if session.stderr.write_all(&data).await.is_err() {
                            code = 1;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        code = exit_status;
                        break;
                    }
                    Some(ChannelMsg::ExitSignal { .. }) => {
                        code = 1;
                        break;
                    }
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
    }

    let _ = client
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    session.exit.exit(code).await;
}

/// Resolves when the client is gone, and never when there is no signal.
async fn wait_client_gone(signal: &mut Option<oneshot::Receiver<()>>) {
    match signal {
        Some(receiver) => {
            // A dropped sender means the same as a sent one.
            let _ = receiver.await;
        }
        None => std::future::pending().await,
    }
}

async fn wait_request_reply(channel: &mut Channel<russh::client::Msg>) -> Result<(), ()> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure | ChannelMsg::Close) | None => return Err(()),
            _ => {}
        }
    }
}

/// How often the waiting session asks whether the link has been used.
const LINK_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Runs the SPEC 13 flow for an unknown key: mint a link, print it, and wait
/// for a browser to confirm the fingerprint. Nothing is created for the key
/// before then; the session waits so the user sees whether the click worked.
async fn offer_link(server: &Server, request: PairingRequest, mut session: SessionParts) {
    let Some(linker) = &server.linker else {
        session.exit.exit(1).await;
        return;
    };
    let fingerprint = request.fingerprint.clone();
    let link = match linker.begin(request).await {
        Ok(link) => link,
        Err(error) => {
            let _ = session
                .stderr
                .write_all(format!("bento: could not start a link: {error}\r\n").as_bytes())
                .await;
            session.exit.exit(1).await;
            return;
        }
    };

    let announcement = format!(
        "bento: this key is not linked to an account\r\n\
         bento:   {fingerprint}\r\n\
         bento: open this within {}, sign in, and confirm that fingerprint:\r\n\
         bento:   {}\r\n\
         bento: waiting...\r\n",
        display_duration(link.valid_for),
        link.url,
    );
    if session
        .stdout
        .write_all(announcement.as_bytes())
        .await
        .is_err()
    {
        session.exit.exit(1).await;
        return;
    }

    match wait_for_link(linker.as_ref(), &link, &mut session.stdin).await {
        LinkOutcome::Linked(user) => {
            let _ = session
                .stdout
                .write_all(
                    format!(
                        "bento: linked to {}, subnet {}\r\n\
                         bento: reconnect for the command line; run \"help\" for the \
                         command list\r\n",
                        user.name, user.subnet
                    )
                    .as_bytes(),
                )
                .await;
            session.exit.exit(0).await;
        }
        LinkOutcome::Expired => {
            let _ = session
                .stdout
                .write_all(b"bento: the link expired; connect again for a new one\r\n")
                .await;
            session.exit.exit(1).await;
        }
        LinkOutcome::Cancelled => {
            session.exit.exit(1).await;
        }
        LinkOutcome::Failed(error) => {
            let _ = session
                .stderr
                .write_all(
                    format!(
                        "bento: waiting for the link failed: {}\r\n",
                        bento_types::error_chain(&error)
                    )
                    .as_bytes(),
                )
                .await;
            session.exit.exit(1).await;
        }
    }
}

enum LinkOutcome {
    Linked(Box<User>),
    Expired,
    Cancelled,
    Failed(bento_store::Error),
}

/// Polls until the link is confirmed, expires, or the user gives up. Under a
/// PTY control-C arrives as a stdin byte, so stdin is read to honor it.
async fn wait_for_link(
    linker: &dyn KeyLinker,
    link: &PendingLink,
    stdin: &mut SessionInput,
) -> LinkOutcome {
    let deadline = Instant::now() + link.valid_for;
    let mut byte = [0_u8; 1];
    // EOF at once (`ssh host < /dev/null`) is not the user giving up; stop
    // reading so the loop does not spin, and wait on the timer alone.
    let mut watch_stdin = true;
    loop {
        match linker.linked_user(link.id).await {
            Ok(Some(user)) => return LinkOutcome::Linked(Box::new(user)),
            Ok(None) => {}
            Err(error) => return LinkOutcome::Failed(error),
        }
        let now = Instant::now();
        if now >= deadline {
            return LinkOutcome::Expired;
        }
        let pause = LINK_POLL_INTERVAL.min(deadline - now);
        if !watch_stdin {
            tokio::time::sleep(pause).await;
            continue;
        }
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            read = stdin.read(&mut byte) => match read {
                Ok(0) | Err(_) => watch_stdin = false,
                Ok(_) if matches!(byte[0], 0x03 | 0x04) => return LinkOutcome::Cancelled,
                // Anything else is a stray keystroke, not an answer.
                Ok(_) => {}
            },
        }
    }
}

fn exit_code(code: i32) -> u32 {
    u32::try_from(code).unwrap_or(1)
}

fn display_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if duration.subsec_nanos() == 0 && seconds >= 60 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else if duration.subsec_nanos() == 0 {
        format!("{seconds}s")
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn split_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut started = false;

    for character in command.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            started = true;
            continue;
        }
        match (quote, character) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => {
                quote = Some(character);
                started = true;
            }
            (Some('\''), _) => {
                current.push(character);
                started = true;
            }
            (_, '\\') => escaped = true,
            (None, value) if value.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (_, value) => {
                current.push(value);
                started = true;
            }
        }
    }
    if escaped {
        current.push('\\');
    }
    if started {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use crate::StartError;
    use async_trait::async_trait;
    use bento_store::Error as StoreError;
    use bento_types::{
        DesiredState, HostId, Instance, InstanceId, SshKey, State, User, UserId, Visibility,
    };
    use russh::keys::{Algorithm, PrivateKey};
    use time::OffsetDateTime;
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
    use tokio::sync::{oneshot, watch};

    use super::{
        Authenticated, ChannelSetup, MAX_PENDING_INPUT, PtyRequest, SessionExit, SessionParts,
        SetupStep, TermSession, TypeAhead, Window, dispatch, wait_ssh,
    };
    use crate::server::{
        BoxedIo, CliRunner, Dialer, InstanceStore, KeyLinker, KeyStore, PairingRequest,
        PendingLink, Server, Starter,
    };
    use bytes::Bytes;
    use russh::ChannelMsg;

    #[derive(Default)]
    struct FakeKeys;

    #[async_trait]
    impl KeyStore for FakeKeys {
        async fn ssh_key_by_fingerprint(&self, _fingerprint: &str) -> bento_store::Result<SshKey> {
            Err(StoreError::NotFound)
        }

        async fn user_by_id(&self, _id: UserId) -> bento_store::Result<User> {
            Err(StoreError::NotFound)
        }
    }

    #[derive(Default)]
    struct FakeInstances {
        by_name: Mutex<HashMap<String, Instance>>,
        access: Mutex<HashMap<InstanceId, Vec<UserId>>>,
        touched: Mutex<Vec<InstanceId>>,
    }

    #[async_trait]
    impl InstanceStore for FakeInstances {
        async fn instance_by_name(&self, name: &str) -> bento_store::Result<Instance> {
            self.by_name
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or(StoreError::NotFound)
        }

        async fn has_access(
            &self,
            instance_uuid: InstanceId,
            user_id: UserId,
        ) -> bento_store::Result<bool> {
            Ok(self
                .access
                .lock()
                .unwrap()
                .get(&instance_uuid)
                .is_some_and(|users| users.contains(&user_id)))
        }

        async fn touch_last_seen(&self, uuid: InstanceId) -> bento_store::Result<()> {
            self.touched.lock().unwrap().push(uuid);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeStarter {
        started: Mutex<Vec<String>>,
        error: Mutex<Option<String>>,
    }

    #[async_trait]
    impl Starter for FakeStarter {
        async fn start_instance(&self, instance: Instance) -> Result<(), StartError> {
            if let Some(error) = self.error.lock().unwrap().clone() {
                return Err(StartError(error.into()));
            }
            self.started.lock().unwrap().push(instance.name);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeCli {
        user: Mutex<Option<User>>,
        args: Mutex<Option<Vec<String>>>,
        code: i32,
    }

    #[async_trait]
    impl CliRunner for FakeCli {
        async fn run(
            &self,
            user: User,
            args: Vec<String>,
            _stdin: Pin<Box<dyn AsyncRead + Send>>,
            mut stdout: Pin<Box<dyn AsyncWrite + Send>>,
            _stderr: Pin<Box<dyn AsyncWrite + Send>>,
        ) -> i32 {
            *self.user.lock().unwrap() = Some(user);
            *self.args.lock().unwrap() = Some(args);
            stdout.write_all(b"cli ran\n").await.unwrap();
            self.code
        }
    }

    #[derive(Default)]
    struct FakeLinker {
        got: Mutex<Option<PairingRequest>>,
        /// Set to make `linked_user` report a confirmation.
        user: Mutex<Option<User>>,
        /// Polls to answer `None` before `user` is reported.
        pending_polls: Mutex<usize>,
        polls: AtomicUsize,
        valid_for: Mutex<Duration>,
        begin_error: Mutex<Option<String>>,
        poll_error: Mutex<Option<String>>,
    }

    impl FakeLinker {
        fn new() -> Arc<Self> {
            let linker = Arc::new(Self::default());
            *linker.valid_for.lock().unwrap() = Duration::from_secs(180);
            linker
        }

        fn confirms_after(self: &Arc<Self>, polls: usize, user: User) {
            *self.pending_polls.lock().unwrap() = polls;
            *self.user.lock().unwrap() = Some(user);
        }
    }

    #[async_trait]
    impl KeyLinker for FakeLinker {
        async fn begin(&self, request: PairingRequest) -> Result<PendingLink, StoreError> {
            if let Some(error) = self.begin_error.lock().unwrap().clone() {
                return Err(StoreError::NoPlacement { reasons: error });
            }
            *self.got.lock().unwrap() = Some(request);
            Ok(PendingLink {
                id: 7,
                url: "https://bento.example.org/link/tok".to_owned(),
                valid_for: *self.valid_for.lock().unwrap(),
            })
        }

        async fn linked_user(&self, id: i64) -> Result<Option<User>, StoreError> {
            assert_eq!(id, 7);
            if let Some(error) = self.poll_error.lock().unwrap().clone() {
                return Err(StoreError::NoPlacement { reasons: error });
            }
            let seen = self.polls.fetch_add(1, Ordering::SeqCst);
            if seen < *self.pending_polls.lock().unwrap() {
                return Ok(None);
            }
            Ok(self.user.lock().unwrap().clone())
        }
    }

    struct RefusingDialer {
        attempts: AtomicUsize,
        succeed_on: usize,
        stream: Mutex<Option<BoxedIo>>,
    }

    #[async_trait]
    impl Dialer for RefusingDialer {
        async fn dial(&self, _address: &str) -> io::Result<BoxedIo> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == self.succeed_on {
                return self.stream.lock().unwrap().take().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused")
                });
            }
            Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "connection refused",
            ))
        }
    }

    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl SharedWriter {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl AsyncWrite for SharedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct FakeExit(Mutex<Option<u32>>);

    #[async_trait]
    impl SessionExit for FakeExit {
        async fn exit(&self, code: u32) {
            *self.0.lock().unwrap() = Some(code);
        }
    }

    struct FakeTerm(Option<SessionParts>);

    impl TermSession for FakeTerm {
        fn into_parts(mut self: Box<Self>) -> SessionParts {
            self.0.take().unwrap()
        }
    }

    struct FakeSession {
        term: Box<dyn TermSession>,
        stdout: SharedWriter,
        stderr: SharedWriter,
        exit: Arc<FakeExit>,
    }

    async fn fake_session(user: &str, input: &str, pty: bool) -> FakeSession {
        let (mut input_writer, input_reader) = tokio::io::duplex(4096);
        input_writer.write_all(input.as_bytes()).await.unwrap();
        input_writer.shutdown().await.unwrap();
        let stdout = SharedWriter::default();
        let stderr = SharedWriter::default();
        let exit = Arc::new(FakeExit::default());
        let (_window_tx, window_rx) = watch::channel(None);
        let parts = SessionParts {
            user: user.to_owned(),
            raw_command: Vec::new(),
            command: Vec::new(),
            pty: pty.then(|| PtyRequest {
                term: "xterm".to_owned(),
                window: Window {
                    col_width: 80,
                    row_height: 24,
                    pix_width: 0,
                    pix_height: 0,
                },
            }),
            windows: window_rx,
            client_gone: None,
            stdin: Box::pin(input_reader),
            stdout: Box::pin(stdout.clone()),
            stderr: Box::pin(stderr.clone()),
            exit: exit.clone(),
        };
        FakeSession {
            term: Box::new(FakeTerm(Some(parts))),
            stdout,
            stderr,
            exit,
        }
    }

    fn user(name: &str) -> User {
        User {
            id: UserId(1),
            name: name.to_owned(),
            email: format!("{name}@example.com"),
            oidc_subject: None,
            subnet: "10.100.0.0/24".parse().unwrap(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn web_instance(state: State) -> Instance {
        Instance {
            uuid: InstanceId::from_u128(1),
            name: "web".to_owned(),
            owner_id: UserId(1),
            host_id: HostId(1),
            image_name: "debian".to_owned(),
            base_checksum: bento_types::Checksum::filled(1),
            arch: bento_types::Arch::X86_64,
            state,
            desired_state: DesiredState::Running,
            hardware: bento_types::HardwareState::Current,
            address: "10.100.0.2".parse().unwrap(),
            mac: "52:54:00:00:00:02".parse().unwrap(),
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
            nested: false,
            ksm: true,
            http_port: 80,
            visibility: Visibility::Off,
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_seen_at: None,
            slot: None,
        }
    }

    fn test_key() -> Arc<PrivateKey> {
        Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap())
    }

    fn test_server(
        instances: Arc<FakeInstances>,
        starter: Arc<FakeStarter>,
        cli: Arc<FakeCli>,
    ) -> Server {
        let mut server = Server::for_test(
            Arc::new(FakeKeys),
            instances,
            starter,
            cli,
            test_key(),
            test_key(),
        );
        server.start_timeout = Duration::from_secs(120);
        server.dial_interval = Duration::from_secs(120);
        server.dialer = Arc::new(RefusingDialer {
            attempts: AtomicUsize::new(0),
            succeed_on: usize::MAX,
            stream: Mutex::new(None),
        });
        server
    }

    #[tokio::test]
    async fn dispatch_runs_cli_for_every_inaccessible_name() {
        for (name, no_access) in [("", false), ("shaun", false), ("web", true)] {
            let instances = Arc::new(FakeInstances::default());
            instances
                .by_name
                .lock()
                .unwrap()
                .insert("web".to_owned(), web_instance(State::Running));
            if !no_access {
                instances
                    .access
                    .lock()
                    .unwrap()
                    .insert(InstanceId::from_u128(1), vec![UserId(1)]);
            }
            let starter = Arc::new(FakeStarter::default());
            let cli = Arc::new(FakeCli {
                code: 3,
                ..FakeCli::default()
            });
            let server = test_server(instances, starter.clone(), cli.clone());
            let mut fake = fake_session(name, "", false).await;
            let mut parts = fake.term.into_parts();
            parts.command = vec!["ls".to_owned()];
            fake.term = Box::new(FakeTerm(Some(parts)));
            dispatch(&server, Authenticated::User(user("frank")), fake.term).await;
            assert_eq!(cli.user.lock().unwrap().as_ref().unwrap().name, "frank");
            assert_eq!(cli.args.lock().unwrap().as_ref().unwrap(), &["ls"]);
            assert_eq!(*fake.exit.0.lock().unwrap(), Some(3));
            assert!(starter.started.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn dispatch_forwards_an_accessible_instance() {
        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), web_instance(State::Running));
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let cli = Arc::new(FakeCli::default());
        let server = test_server(instances, Arc::new(FakeStarter::default()), cli.clone());
        let fake = fake_session("web", "", false).await;
        dispatch(&server, Authenticated::User(user("frank")), fake.term).await;
        assert!(cli.args.lock().unwrap().is_none());
        assert!(
            fake.stderr
                .text()
                .contains("did not accept an SSH connection")
        );
    }

    #[tokio::test]
    async fn proxy_starts_a_stopped_instance_and_times_out_clearly() {
        let instances = Arc::new(FakeInstances::default());
        let starter = Arc::new(FakeStarter::default());
        let server = test_server(
            instances.clone(),
            starter.clone(),
            Arc::new(FakeCli::default()),
        );
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), web_instance(State::Stopped));
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let fake = fake_session("web", "", false).await;
        dispatch(&server, Authenticated::User(user("frank")), fake.term).await;
        assert_eq!(starter.started.lock().unwrap().as_slice(), &["web"]);
        assert!(fake.stderr.text().contains("bento: starting web"));
        assert!(
            fake.stderr
                .text()
                .contains("did not accept an SSH connection within 2m0s")
        );
        assert_eq!(*fake.exit.0.lock().unwrap(), Some(1));
        assert!(instances.touched.lock().unwrap().is_empty());
    }

    /// A session on a VM that never answers SSH, with both ends of the
    /// client still open.
    struct WaitingSession {
        server: Server,
        fake: FakeSession,
        keyboard: tokio::io::DuplexStream,
        gone: oneshot::Sender<()>,
    }

    async fn waiting_session(state: State, pty: bool) -> WaitingSession {
        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), web_instance(state));
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let mut server = test_server(
            instances,
            Arc::new(FakeStarter::default()),
            Arc::new(FakeCli::default()),
        );
        server.dial_interval = crate::DEFAULT_DIAL_INTERVAL;
        let mut fake = fake_session("web", "", pty).await;
        let mut parts = fake.term.into_parts();
        let (keyboard, stdin) = tokio::io::duplex(4096);
        let (gone, client_gone) = oneshot::channel();
        parts.stdin = Box::pin(stdin);
        parts.client_gone = Some(client_gone);
        fake.term = Box::new(FakeTerm(Some(parts)));
        WaitingSession {
            server,
            fake,
            keyboard,
            gone,
        }
    }

    #[tokio::test]
    async fn control_c_ends_the_wait_for_a_guest_at_once() {
        let mut session = waiting_session(State::Stopped, true).await;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let (stdout, stderr) = (session.fake.stdout.clone(), session.fake.stderr.clone());
        let press = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            session.keyboard.write_all(b"ls\r\x03").await.unwrap();
        };
        tokio::join!(
            dispatch(
                &session.server,
                Authenticated::User(user("frank")),
                session.fake.term,
            ),
            press
        );
        let waited = started.elapsed() - Duration::from_secs(5);
        assert!(waited < Duration::from_secs(1), "ended after {waited:?}");
        assert_eq!(*session.fake.exit.0.lock().unwrap(), Some(130));
        let shown = stdout.text() + &stderr.text();
        assert!(shown.contains("web keeps starting"), "{shown}");
        drop(session.gone);
    }

    #[tokio::test]
    async fn a_client_that_leaves_ends_the_wait_for_a_guest() {
        let session = waiting_session(State::Running, false).await;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let gone = session.gone;
        let leave = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            gone.send(()).unwrap();
        };
        tokio::join!(
            dispatch(
                &session.server,
                Authenticated::User(user("frank")),
                session.fake.term,
            ),
            leave
        );
        let waited = started.elapsed() - Duration::from_secs(5);
        assert!(waited < Duration::from_secs(1), "ended after {waited:?}");
        drop(session.keyboard);
    }

    #[tokio::test]
    async fn a_waiting_terminal_hears_how_long_it_has_waited() {
        let session = waiting_session(State::Running, true).await;
        tokio::time::pause();
        dispatch(
            &session.server,
            Authenticated::User(user("frank")),
            session.fake.term,
        )
        .await;
        let shown = session.fake.stderr.text();
        assert!(
            shown.contains("bento: waiting for web to accept SSH, 10s of 2m0s; Control-C to stop"),
            "{shown}"
        );
        assert!(shown.contains("1m50s of 2m0s"), "{shown}");
        assert!(shown.contains("did not accept an SSH connection within 2m0s"));
        drop((session.keyboard, session.gone));
    }

    #[test]
    fn type_ahead_keeps_every_byte_and_notices_control_c() {
        let mut typed = TypeAhead::default();
        assert!(!typed.take(b"ls\r"));
        assert!(typed.wants_more());
        assert!(!typed.take(b"top\r\x04"), "Control-D is for the guest");
        assert_eq!(typed.bytes, b"ls\rtop\r\x04");
        assert!(typed.take(b"x\x03"));

        let mut full = TypeAhead::default();
        full.take(&vec![b'a'; MAX_PENDING_INPUT]);
        assert!(!full.wants_more());

        let mut ended = TypeAhead::default();
        assert!(!ended.take(b""), "end of input is not a request to stop");
        assert!(!ended.wants_more());
    }

    #[tokio::test]
    async fn a_command_gets_clean_stdout_while_the_vm_starts() {
        // `ssh web cat file > copy` must not put a notice in the copy.
        let session = waiting_session(State::Stopped, false).await;
        tokio::time::pause();
        dispatch(
            &session.server,
            Authenticated::User(user("frank")),
            session.fake.term,
        )
        .await;
        assert_eq!(session.fake.stdout.text(), "");
        assert!(session.fake.stderr.text().contains("bento: starting web"));
        drop((session.keyboard, session.gone));
    }

    #[tokio::test]
    async fn running_instance_does_not_start() {
        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), web_instance(State::Running));
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let starter = Arc::new(FakeStarter::default());
        let server = test_server(instances, starter.clone(), Arc::new(FakeCli::default()));
        let fake = fake_session("web", "", false).await;
        dispatch(&server, Authenticated::User(user("frank")), fake.term).await;
        assert!(starter.started.lock().unwrap().is_empty());
        assert!(!fake.stdout.text().contains("starting"));
    }

    #[tokio::test]
    async fn wait_ssh_retries_then_reuses_the_successful_stream() {
        let (client, _server_end) = tokio::io::duplex(32);
        let dialer = Arc::new(RefusingDialer {
            attempts: AtomicUsize::new(0),
            succeed_on: 3,
            stream: Mutex::new(Some(Box::pin(client))),
        });
        let instances = Arc::new(FakeInstances::default());
        let mut server = test_server(
            instances,
            Arc::new(FakeStarter::default()),
            Arc::new(FakeCli::default()),
        );
        server.dialer = dialer.clone();
        let result = wait_ssh(
            &server,
            "10.0.0.2:22",
            Duration::from_millis(120),
            Duration::from_millis(1),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(dialer.attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn wait_ssh_times_out_without_an_extra_attempt() {
        let dialer = Arc::new(RefusingDialer {
            attempts: AtomicUsize::new(0),
            succeed_on: usize::MAX,
            stream: Mutex::new(None),
        });
        let mut server = test_server(
            Arc::new(FakeInstances::default()),
            Arc::new(FakeStarter::default()),
            Arc::new(FakeCli::default()),
        );
        server.dialer = dialer.clone();
        assert!(
            wait_ssh(
                &server,
                "10.0.0.2:22",
                Duration::from_millis(10),
                Duration::from_millis(2),
            )
            .await
            .is_err()
        );
        assert_eq!(dialer.attempts.load(Ordering::SeqCst), 5);
    }

    fn linked_user_row() -> User {
        User {
            id: UserId(9),
            subnet: "10.100.7.0/24".parse().unwrap(),
            ..user("carol")
        }
    }

    fn server_with_linker(linker: Arc<FakeLinker>) -> Server {
        let mut server = test_server(
            Arc::new(FakeInstances::default()),
            Arc::new(FakeStarter::default()),
            Arc::new(FakeCli::default()),
        );
        server.linker = Some(linker);
        server
    }

    #[tokio::test]
    async fn an_unknown_key_is_offered_a_link_and_told_when_it_is_used() {
        let linker = FakeLinker::new();
        linker.confirms_after(2, linked_user_row());
        let server = server_with_linker(linker.clone());
        let fake = fake_session("", "", false).await;

        tokio::time::pause();
        dispatch(
            &server,
            Authenticated::Unlinked(PairingRequest {
                public_key: "ssh-ed25519 AAAA carol@laptop".to_owned(),
                fingerprint: "SHA256:abcdef".to_owned(),
                comment: "carol@laptop".to_owned(),
            }),
            fake.term,
        )
        .await;

        // The key reached the linker untouched; nothing else was created.
        let got = linker.got.lock().unwrap().clone().unwrap();
        assert_eq!(got.public_key, "ssh-ed25519 AAAA carol@laptop");
        assert_eq!(got.fingerprint, "SHA256:abcdef");
        assert_eq!(got.comment, "carol@laptop");

        let output = fake.stdout.text();
        // The fingerprint is printed so it can be compared with the page.
        assert!(output.contains("SHA256:abcdef"), "{output}");
        assert!(
            output.contains("https://bento.example.org/link/tok"),
            "{output}"
        );
        assert!(output.contains("3m0s"), "{output}");
        assert!(output.contains("linked to carol"), "{output}");
        assert!(output.contains("10.100.7.0/24"), "{output}");
        // Every line is CRLF-terminated: this path runs before any PTY-only
        // translation and a raw-mode client would otherwise staircase.
        assert!(!output.replace("\r\n", "").contains('\n'), "{output:?}");
        assert_eq!(*fake.exit.0.lock().unwrap(), Some(0));
        assert!(linker.polls.load(Ordering::SeqCst) >= 3);
    }

    /// Stdin is empty here, so it reads end-of-file on the first poll --
    /// what `ssh host < /dev/null` does. That must not read as the user
    /// giving up: the wait runs its whole window on the timer.
    #[tokio::test]
    async fn a_link_that_is_never_used_expires_rather_than_waiting_forever() {
        let linker = FakeLinker::new();
        *linker.valid_for.lock().unwrap() = Duration::from_secs(6);
        let server = server_with_linker(linker.clone());
        let fake = fake_session("", "", false).await;

        tokio::time::pause();
        dispatch(
            &server,
            Authenticated::Unlinked(PairingRequest::default()),
            fake.term,
        )
        .await;

        assert!(
            fake.stdout.text().contains("expired"),
            "{}",
            fake.stdout.text()
        );
        assert_eq!(*fake.exit.0.lock().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn control_c_gives_up_on_the_wait() {
        let linker = FakeLinker::new();
        // Never confirms: only the keystroke can end this session.
        *linker.pending_polls.lock().unwrap() = usize::MAX;
        let server = server_with_linker(linker.clone());
        let fake = fake_session("", "\x03", false).await;

        tokio::time::pause();
        dispatch(
            &server,
            Authenticated::Unlinked(PairingRequest::default()),
            fake.term,
        )
        .await;

        assert!(!fake.stdout.text().contains("expired"));
        assert_eq!(*fake.exit.0.lock().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn a_linker_that_cannot_mint_says_so() {
        let linker = FakeLinker::new();
        *linker.begin_error.lock().unwrap() = Some("database is down".to_owned());
        let server = server_with_linker(linker);
        let fake = fake_session("", "", false).await;
        dispatch(
            &server,
            Authenticated::Unlinked(PairingRequest::default()),
            fake.term,
        )
        .await;
        assert!(fake.stderr.text().contains("database is down"));
        assert_eq!(*fake.exit.0.lock().unwrap(), Some(1));
    }

    #[test]
    fn command_words_follow_shell_quoting() {
        assert_eq!(
            super::split_command("new 'my vm' --image=debian\\ stable"),
            ["new", "my vm", "--image=debian stable"]
        );
    }

    /// A client that asks for a PTY puts its terminal in raw mode, where a
    /// bare `\n` drops a row without returning the carriage and the help
    /// screen walks off the right of the screen. The interpreter writes plain
    /// `\n` by design, so the frontend translates — but only with a PTY, so
    /// that `ssh host help > file` still gets ordinary newlines.
    #[tokio::test]
    async fn pty_sessions_get_crlf_from_the_interpreter() {
        for (pty, expected) in [(true, "cli ran\r\n"), (false, "cli ran\n")] {
            let cli = Arc::new(FakeCli::default());
            let server = test_server(
                Arc::new(FakeInstances::default()),
                Arc::new(FakeStarter::default()),
                cli.clone(),
            );
            let fake = fake_session("riley", "", pty).await;
            dispatch(&server, Authenticated::User(user("riley")), fake.term).await;
            assert_eq!(
                fake.stdout.text(),
                expected,
                "pty={pty} did not get the right line endings"
            );
        }
    }

    /// Translation must not touch a CRLF the interpreter wrote itself, or the
    /// terminal gets a blank line between every row.
    #[tokio::test]
    async fn crlf_writer_leaves_existing_crlf_alone() {
        let sink = SharedWriter::default();
        let mut writer = super::CrlfWriter::new(Box::pin(sink.clone()));
        writer.write_all(b"a\r\nb\nc\r\n").await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(sink.text(), "a\r\nb\r\nc\r\n");
    }

    /// A newline split across two writes must still come out as CRLF: the
    /// interpreter's formatter writes in whatever chunks it likes.
    #[tokio::test]
    async fn crlf_writer_translates_across_write_boundaries() {
        let sink = SharedWriter::default();
        let mut writer = super::CrlfWriter::new(Box::pin(sink.clone()));
        writer.write_all(b"row").await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.write_all(b"\r").await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(sink.text(), "row\r\n\r\n");
    }

    /// A guest sshd that runs on one in-memory stream. A shell request gets
    /// a success, one line of output and then silence, like `tail -f`.
    struct QuietGuest;

    impl russh::server::Handler for QuietGuest {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: &russh::keys::PublicKey,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            session.data(channel, bytes::Bytes::from_static(b"output\n"))?;
            Ok(())
        }
    }

    fn spawn_quiet_guest() -> BoxedIo {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let config = Arc::new(russh::server::Config {
            keys: vec![test_key().as_ref().clone()],
            ..russh::server::Config::default()
        });
        tokio::spawn(async move {
            if let Ok(running) = russh::server::run_stream(config, far, QuietGuest).await {
                let _ = running.await;
            }
        });
        Box::pin(near)
    }

    struct BrokenWriter;

    impl AsyncWrite for BrokenWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            _data: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn running_server_with_guest(instances: Arc<FakeInstances>) -> Server {
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), web_instance(State::Running));
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let mut server = test_server(
            instances,
            Arc::new(FakeStarter::default()),
            Arc::new(FakeCli::default()),
        );
        server.dialer = Arc::new(RefusingDialer {
            attempts: AtomicUsize::new(0),
            succeed_on: 1,
            stream: Mutex::new(Some(spawn_quiet_guest())),
        });
        server
    }

    /// A client whose connection no longer takes output must end the guest
    /// session. Before, the write error was dropped and a quiet command kept
    /// the guest channel for ever.
    #[tokio::test]
    async fn a_failed_write_to_the_client_ends_the_guest_session() {
        let server = running_server_with_guest(Arc::new(FakeInstances::default()));
        let (_keyboard, stdin) = tokio::io::duplex(64);
        let (_window_tx, windows) = watch::channel(None);
        let exit = Arc::new(FakeExit::default());
        let parts = SessionParts {
            user: "web".to_owned(),
            raw_command: Vec::new(),
            command: Vec::new(),
            pty: None,
            windows,
            client_gone: None,
            stdin: Box::pin(stdin),
            stdout: Box::pin(BrokenWriter),
            stderr: Box::pin(BrokenWriter),
            exit: exit.clone(),
        };
        let instance = web_instance(State::Running);
        tokio::time::timeout(
            Duration::from_secs(5),
            super::proxy(&server, instance, Some(UserId(1)), parts),
        )
        .await
        .expect("the session did not end after a failed write");
        assert_eq!(*exit.0.lock().unwrap(), Some(1));
    }

    /// The client-gone signal ends a session that has no output to fail on.
    #[tokio::test]
    async fn the_client_gone_signal_ends_the_guest_session() {
        let server = running_server_with_guest(Arc::new(FakeInstances::default()));
        let (_keyboard, stdin) = tokio::io::duplex(64);
        let (_window_tx, windows) = watch::channel(None);
        let (gone, client_gone) = oneshot::channel();
        let exit = Arc::new(FakeExit::default());
        let stdout = SharedWriter::default();
        let parts = SessionParts {
            user: "web".to_owned(),
            raw_command: Vec::new(),
            command: Vec::new(),
            pty: None,
            windows,
            client_gone: Some(client_gone),
            stdin: Box::pin(stdin),
            stdout: Box::pin(stdout.clone()),
            stderr: Box::pin(SharedWriter::default()),
            exit: exit.clone(),
        };
        let session = tokio::spawn({
            let instance = web_instance(State::Running);
            async move { super::proxy(&server, instance, Some(UserId(1)), parts).await }
        });
        // Wait until the guest output arrives: the session is joined.
        for _ in 0..100 {
            if stdout.text().contains("output") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(stdout.text().contains("output"), "the guest never answered");
        assert!(exit.0.lock().unwrap().is_none());
        gone.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), session)
            .await
            .expect("the session did not end when the client left")
            .unwrap();
        assert_eq!(*exit.0.lock().unwrap(), Some(1));
    }

    /// Changes the instance table while the dialer runs, as an owner can
    /// during the wait for sshd.
    struct SwappingDialer {
        instances: Arc<FakeInstances>,
        swap: Box<dyn Fn(&FakeInstances) + Send + Sync>,
    }

    #[async_trait]
    impl Dialer for SwappingDialer {
        async fn dial(&self, _address: &str) -> io::Result<BoxedIo> {
            (self.swap)(&self.instances);
            let (near, _far) = tokio::io::duplex(64);
            Ok(Box::pin(near))
        }
    }

    /// SPEC 12 steps 5-6: the access check and the address both belong to
    /// the instance the user named, so a change during the wait ends the
    /// session before any dial result is used.
    #[tokio::test]
    async fn the_instance_is_checked_again_after_the_wait_for_sshd() {
        type Swap = Box<dyn Fn(&FakeInstances) + Send + Sync>;
        let swaps: Vec<(&str, Swap)> = vec![
            (
                "removed and replaced at the same address",
                Box::new(|instances: &FakeInstances| {
                    let mut other = web_instance(State::Running);
                    other.uuid = InstanceId::from_u128(2);
                    instances
                        .by_name
                        .lock()
                        .unwrap()
                        .insert("web".to_owned(), other);
                }),
            ),
            (
                "moved to another address",
                Box::new(|instances: &FakeInstances| {
                    let mut moved = web_instance(State::Running);
                    moved.address = "10.100.0.9".parse().unwrap();
                    instances
                        .by_name
                        .lock()
                        .unwrap()
                        .insert("web".to_owned(), moved);
                }),
            ),
            (
                "share removed",
                Box::new(|instances: &FakeInstances| {
                    instances.access.lock().unwrap().clear();
                }),
            ),
            (
                "removed",
                Box::new(|instances: &FakeInstances| {
                    instances.by_name.lock().unwrap().clear();
                }),
            ),
        ];
        for (label, swap) in swaps {
            let instances = Arc::new(FakeInstances::default());
            let mut server = running_server_with_guest(instances.clone());
            server.dialer = Arc::new(SwappingDialer {
                instances: instances.clone(),
                swap,
            });
            let fake = fake_session("web", "", false).await;
            dispatch(&server, Authenticated::User(user("frank")), fake.term).await;
            assert!(
                fake.stderr.text().contains("bento: web was not found"),
                "{label}: {}",
                fake.stderr.text()
            );
            assert_eq!(*fake.exit.0.lock().unwrap(), Some(1), "{label}");
            assert!(instances.touched.lock().unwrap().is_empty(), "{label}");
        }
    }

    fn data(bytes: &[u8]) -> Option<ChannelMsg> {
        Some(ChannelMsg::Data {
            data: Bytes::copy_from_slice(bytes),
        })
    }

    #[test]
    fn a_channel_waits_through_a_pty_and_input_until_a_command() {
        let mut setup = ChannelSetup::default();
        let pty = ChannelMsg::RequestPty {
            want_reply: false,
            term: "xterm".into(),
            col_width: 80,
            row_height: 24,
            pix_width: 0,
            pix_height: 0,
            terminal_modes: Vec::new(),
        };
        assert_eq!(setup.step(Some(pty)), SetupStep::Wait);
        assert_eq!(setup.step(data(b"ab")), SetupStep::Wait);
        let exec = ChannelMsg::Exec {
            want_reply: false,
            command: b"ls".to_vec(),
        };
        assert_eq!(setup.step(Some(exec)), SetupStep::Start(b"ls".to_vec()));
        assert_eq!(setup.pty.as_ref().map(|pty| pty.window.col_width), Some(80));
        assert_eq!(setup.input.len(), 1);
    }

    #[test]
    fn a_channel_closes_on_eof_end_of_connection_or_too_much_input() {
        assert_eq!(
            ChannelSetup::default().step(Some(ChannelMsg::Eof)),
            SetupStep::Close
        );
        assert_eq!(ChannelSetup::default().step(None), SetupStep::Close);
        let mut setup = ChannelSetup::default();
        let chunk = vec![0_u8; MAX_PENDING_INPUT];
        assert_eq!(setup.step(data(&chunk)), SetupStep::Wait);
        assert_eq!(setup.step(data(b"x")), SetupStep::Close);
    }

    #[test]
    fn a_shell_request_starts_with_an_empty_command() {
        let shell = ChannelMsg::RequestShell { want_reply: false };
        assert_eq!(
            ChannelSetup::default().step(Some(shell)),
            SetupStep::Start(Vec::new())
        );
    }
}
