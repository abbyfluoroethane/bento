use std::collections::HashSet;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bento_store::Error as StoreError;
use bento_types::{Instance, InstanceId, SshKey, User, UserId};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId, ChannelOpenFailure};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};

use crate::session::{Authenticated, process_channel};

/// Most session channels one known user may hold open on one connection (the
/// OpenSSH `MaxSessions` default).
const MAX_SESSION_CHANNELS: usize = 10;

/// How often a silent client is probed. With russh's default of three missed
/// replies, a vanished client is dropped after about two minutes.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// The sshd wait needs a nonzero timeout and interval.
#[derive(Debug, thiserror::Error)]
#[error("start timeout and dial interval must be above zero")]
pub struct ZeroDialTiming;

/// Why [`Starter::start_instance`] failed; the message reaches the user's
/// terminal as it is.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct StartError(pub Box<dyn std::error::Error + Send + Sync>);

/// A bidirectional byte stream returned by [`Dialer`].
pub type BoxedIo = Pin<Box<dyn AsyncReadWrite + Send>>;

/// The object-safe combination required of a dialed guest connection.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite + Unpin {}

/// Resolves a presented public key to a user. The SSH frontend looks keys up
/// by fingerprint on every connection.
#[async_trait]
pub trait KeyStore: Send + Sync {
    async fn ssh_key_by_fingerprint(&self, fingerprint: &str) -> bento_store::Result<SshKey>;
    async fn user_by_id(&self, id: UserId) -> bento_store::Result<User>;
}

#[async_trait]
impl KeyStore for bento_store::Store {
    async fn ssh_key_by_fingerprint(&self, fingerprint: &str) -> bento_store::Result<SshKey> {
        self.ssh_key_by_fingerprint(fingerprint).await
    }

    async fn user_by_id(&self, id: UserId) -> bento_store::Result<User> {
        self.user_by_id(id).await
    }
}

/// Resolves names and authorization. This interface deliberately has no way
/// to change desired state: a connection starts an instance without
/// recording that the user asked for it.
#[async_trait]
pub trait InstanceStore: Send + Sync {
    async fn instance_by_name(&self, name: &str) -> bento_store::Result<Instance>;
    async fn has_access(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> bento_store::Result<bool>;
    async fn touch_last_seen(&self, uuid: InstanceId) -> bento_store::Result<()>;
}

#[async_trait]
impl InstanceStore for bento_store::Store {
    async fn instance_by_name(&self, name: &str) -> bento_store::Result<Instance> {
        self.instance_by_name(name).await
    }

    async fn has_access(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> bento_store::Result<bool> {
        self.has_access(instance_uuid, user_id).await
    }

    async fn touch_last_seen(&self, uuid: InstanceId) -> bento_store::Result<()> {
        self.touch_last_seen(uuid).await
    }
}

/// Starts a stopped instance on behalf of an SSH connection.
///
/// Implementations must not change desired state: a
/// later host reboot returns the instance to what the user last asked for.
#[async_trait]
pub trait Starter: Send + Sync {
    async fn start_instance(&self, instance: Instance) -> Result<(), StartError>;
}

/// Runs one command line session. The three streams are owned for
/// the duration of the call and correspond to stdin, stdout, and stderr.
#[async_trait]
pub trait CliRunner: Send + Sync {
    async fn run(
        &self,
        user: User,
        args: Vec<String>,
        stdin: Pin<Box<dyn AsyncRead + Send>>,
        stdout: Pin<Box<dyn AsyncWrite + Send>>,
        stderr: Pin<Box<dyn AsyncWrite + Send>>,
    ) -> i32;
}

/// An unknown public key, offered for linking to an account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairingRequest {
    /// One authorized_keys line, with no trailing newline.
    pub public_key: String,
    /// SHA256 fingerprint of `public_key`.
    pub fingerprint: String,
    pub comment: String,
}

/// A link that has been minted and not yet used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingLink {
    /// Handle for polling. The frontend never holds the link token
    /// itself, only the URL it printed.
    pub id: i64,
    pub url: String,
    /// How long the link stays usable from now.
    pub valid_for: Duration,
}

/// Mints and watches the short-lived links that attach an unknown key to an
/// account. An unknown key creates a link and nothing else: no
/// user row, subnet, or network.
#[async_trait]
pub trait KeyLinker: Send + Sync {
    /// Records the key and returns the link to hand to the user.
    async fn begin(&self, request: PairingRequest) -> Result<PendingLink, StoreError>;

    /// The user who confirmed the link, or `None` while it is pending.
    async fn linked_user(&self, id: i64) -> Result<Option<User>, StoreError>;
}

/// Dials the internal address of an instance. Tests inject a fake; production
/// uses [`TcpStream::connect`].
#[async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, address: &str) -> io::Result<BoxedIo>;
}

/// Dials with a plain TCP connection.
#[derive(Debug)]
pub struct TcpDialer;

#[async_trait]
impl Dialer for TcpDialer {
    async fn dial(&self, address: &str) -> io::Result<BoxedIo> {
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connection timed out"))??;
        Ok(Box::pin(stream))
    }
}

/// Everything a [`Server`] needs; [`Server::new`] validates it.
pub struct ServerConfig {
    pub keys: Arc<dyn KeyStore>,
    pub instances: Arc<dyn InstanceStore>,
    pub starter: Arc<dyn Starter>,
    pub cli: Arc<dyn CliRunner>,
    /// `None` rejects unknown keys outright, with no link offered.
    pub linker: Option<Arc<dyn KeyLinker>>,
    /// The one host key every frontend connection sees.
    pub host_key: Arc<PrivateKey>,
    /// The frontend key installed in every guest by cloud-init.
    pub guest_key: Arc<PrivateKey>,
    pub guest_user: String,
    pub dialer: Arc<dyn Dialer>,
    /// How long the sshd wait lasts ([`crate::DEFAULT_START_TIMEOUT`]); above zero.
    pub start_timeout: Duration,
    /// The pause between attempts ([`crate::DEFAULT_DIAL_INTERVAL`]); above zero.
    pub dial_interval: Duration,
}

/// The SSH frontend. Build it with [`Server::new`], then call
/// [`Server::listen_and_serve`] or [`Server::serve`].
#[derive(Clone)]
pub struct Server {
    pub(crate) keys: Arc<dyn KeyStore>,
    pub(crate) instances: Arc<dyn InstanceStore>,
    pub(crate) starter: Arc<dyn Starter>,
    pub(crate) cli: Arc<dyn CliRunner>,
    pub(crate) linker: Option<Arc<dyn KeyLinker>>,
    pub(crate) host_key: Arc<PrivateKey>,
    pub(crate) guest_key: Arc<PrivateKey>,
    pub(crate) guest_user: String,
    pub(crate) dialer: Arc<dyn Dialer>,
    pub(crate) start_timeout: Duration,
    pub(crate) dial_interval: Duration,
}

impl Server {
    pub fn new(config: ServerConfig) -> Result<Self, ZeroDialTiming> {
        if config.start_timeout.is_zero() || config.dial_interval.is_zero() {
            return Err(ZeroDialTiming);
        }
        Ok(Self {
            keys: config.keys,
            instances: config.instances,
            starter: config.starter,
            cli: config.cli,
            linker: config.linker,
            host_key: config.host_key,
            guest_key: config.guest_key,
            guest_user: config.guest_user,
            dialer: config.dialer,
            start_timeout: config.start_timeout,
            dial_interval: config.dial_interval,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        keys: Arc<dyn KeyStore>,
        instances: Arc<dyn InstanceStore>,
        starter: Arc<dyn Starter>,
        cli: Arc<dyn CliRunner>,
        host_key: Arc<PrivateKey>,
        guest_key: Arc<PrivateKey>,
    ) -> Self {
        Self::new(ServerConfig {
            keys,
            instances,
            starter,
            cli,
            linker: None,
            host_key,
            guest_key,
            guest_user: crate::DEFAULT_GUEST_USER.to_owned(),
            dialer: Arc::new(TcpDialer),
            start_timeout: crate::DEFAULT_START_TIMEOUT,
            dial_interval: crate::DEFAULT_DIAL_INTERVAL,
        })
        .unwrap()
    }

    fn ssh_config(&self) -> Arc<server::Config> {
        // One host key for every instance: renames and name reuse raise no
        // known_hosts warning; authorization protects the instance.
        Arc::new(server::Config {
            keys: vec![self.host_key.as_ref().clone()],
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            ..server::Config::default()
        })
    }

    /// Listens on `address` until the listener fails.
    pub async fn listen_and_serve<A>(&self, address: A) -> io::Result<()>
    where
        A: ToSocketAddrs,
    {
        let listener = TcpListener::bind(address).await?;
        self.serve(listener).await
    }

    /// Serves on an existing listener.
    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        use russh::server::Server as _;

        let mut factory = self.clone();
        factory.run_on_socket(self.ssh_config(), &listener).await
    }

    /// Finds the user of a key. An unknown key may pass, to be offered a link.
    async fn authenticate_key(&self, public_key: &PublicKey) -> Option<Authenticated> {
        let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
        match self.keys.ssh_key_by_fingerprint(&fingerprint).await {
            Ok(key) => self
                .keys
                .user_by_id(key.user_id)
                .await
                .ok()
                .map(Authenticated::User),
            Err(StoreError::NotFound) if self.linker.is_some() => {
                // Stored without the trailing newline: the cloud-init seed
                // rejects control characters.
                let public_key = public_key.to_openssh().ok()?.trim().to_owned();
                let comment = public_key
                    .split_whitespace()
                    .nth(2)
                    .unwrap_or_default()
                    .to_owned();
                Some(Authenticated::Unlinked(PairingRequest {
                    public_key,
                    fingerprint,
                    comment,
                }))
            }
            // A store failure is not an unknown key: reject, never offer a link.
            Err(_) => None,
        }
    }

    pub(crate) async fn guest_auth_key(
        &self,
        client: &russh::client::Handle<GuestClient>,
    ) -> Result<PrivateKeyWithHashAlg, russh::Error> {
        let hash = if matches!(
            self.guest_key.algorithm(),
            russh::keys::Algorithm::Rsa { .. }
        ) {
            client.best_supported_rsa_hash().await?.flatten()
        } else {
            None
        };
        Ok(PrivateKeyWithHashAlg::new(
            Arc::clone(&self.guest_key),
            hash,
        ))
    }
}

impl server::Server for Server {
    type Handler = ConnectionHandler;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        ConnectionHandler {
            server: self.clone(),
            state: ConnectionState::Anonymous,
            started: HashSet::new(),
        }
    }
}

/// Where a connection stands after public-key authentication.
enum ConnectionState {
    /// No key accepted yet; channels are dropped unanswered.
    Anonymous,
    /// A known key. The count caps its open session channels.
    Known {
        user_name: String,
        user: User,
        open_sessions: Arc<AtomicUsize>,
    },
    /// An unknown key. It gets one link offer per connection; each
    /// offer is a `pairings` row and a polling task.
    Unlinked {
        user_name: String,
        request: PairingRequest,
        offered: bool,
    },
}

/// The verdict on a new session channel.
enum Admission {
    /// No accepted key; do not answer the open.
    Unauthenticated,
    /// Over a limit; refuse the open.
    Refused,
    Open {
        authenticated: Authenticated,
        user_name: String,
        /// Held by known users only; released when the channel task ends.
        slot: Option<SessionSlot>,
    },
}

impl ConnectionState {
    fn authenticated(user_name: &str, authenticated: Authenticated) -> Self {
        let user_name = user_name.to_owned();
        match authenticated {
            Authenticated::User(user) => Self::Known {
                user_name,
                user,
                open_sessions: Arc::new(AtomicUsize::new(0)),
            },
            Authenticated::Unlinked(request) => Self::Unlinked {
                user_name,
                request,
                offered: false,
            },
        }
    }

    fn admit_channel(&mut self) -> Admission {
        match self {
            Self::Anonymous => Admission::Unauthenticated,
            Self::Known {
                user_name,
                user,
                open_sessions,
            } => match SessionSlot::take(open_sessions) {
                Some(slot) => Admission::Open {
                    authenticated: Authenticated::User(user.clone()),
                    user_name: user_name.clone(),
                    slot: Some(slot),
                },
                None => Admission::Refused,
            },
            Self::Unlinked { offered: true, .. } => Admission::Refused,
            Self::Unlinked {
                user_name,
                request,
                offered,
            } => {
                *offered = true;
                Admission::Open {
                    authenticated: Authenticated::Unlinked(request.clone()),
                    user_name: user_name.clone(),
                    slot: None,
                }
            }
        }
    }
}

#[doc(hidden)]
pub struct ConnectionHandler {
    server: Server,
    state: ConnectionState,
    /// Channels that already got a shell or a command; a second request is
    /// refused.
    started: HashSet<ChannelId>,
}

/// One counted session channel of a known user. The count falls when the
/// channel task ends, however it ends.
struct SessionSlot(Arc<AtomicUsize>);

impl SessionSlot {
    fn take(count: &Arc<AtomicUsize>) -> Option<Self> {
        count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |open| {
                (open < MAX_SESSION_CHANNELS).then_some(open + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(count)))
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, thiserror::Error)]
#[doc(hidden)]
pub enum HandlerError {
    #[error(transparent)]
    Ssh(#[from] russh::Error),
}

impl server::Handler for ConnectionHandler {
    type Error = HandlerError;

    async fn auth_publickey(
        &mut self,
        user: &str,
        public_key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        if let Some(authenticated) = self.server.authenticate_key(public_key).await {
            self.state = ConnectionState::authenticated(user, authenticated);
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let (authenticated, user_name, slot) = match self.state.admit_channel() {
            Admission::Unauthenticated => {
                drop(reply);
                return Ok(());
            }
            Admission::Refused => {
                reply.reject(ChannelOpenFailure::ResourceShortage).await;
                return Ok(());
            }
            Admission::Open {
                authenticated,
                user_name,
                slot,
            } => (authenticated, user_name, slot),
        };
        let server = self.server.clone();
        let handle = session.handle();
        reply.accept().await;
        tokio::spawn(async move {
            let _slot = slot;
            process_channel(server, authenticated, user_name, channel, handle).await;
        });
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.answer_start(channel, session)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.answer_start(channel, session)
    }

    /// Subsystems (`ssh -s sftp`) are not offered. russh sends no reply by
    /// default, so the client would wait for ever.
    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel)?;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.started.remove(&channel);
        Ok(())
    }
}

impl ConnectionHandler {
    /// Only the first shell or command of a channel starts a session; the
    /// channel task ignores any later one, so the client must be told.
    fn answer_start(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        if self.started.insert(channel) {
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }
}

pub(crate) struct GuestClient;

impl russh::client::Handler for GuestClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        // Guest host keys are generated on first boot and not recorded; the
        // frontend reached the guest at a Bento-assigned address.
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, ConnectionState, MAX_SESSION_CHANNELS};
    use crate::session::Authenticated;
    use crate::{DEFAULT_GUEST_USER, ServerConfig, StartError, TcpDialer};
    use std::collections::HashMap;
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use bento_store::Error as StoreError;
    use bento_types::{
        DesiredState, HostId, Instance, InstanceId, SshKey, State, User, UserId, Visibility,
    };
    use bytes::Bytes;
    use russh::client;
    use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
    use russh::server::{self, Auth, Msg, Session};
    use russh::{Channel, ChannelId, ChannelMsg};
    use time::OffsetDateTime;
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::{
        BoxedIo, CliRunner, Dialer, InstanceStore, KeyLinker, KeyStore, PairingRequest,
        PendingLink, Server, Starter,
    };

    struct FakeKeys {
        by_fingerprint: Mutex<HashMap<String, SshKey>>,
        users: Mutex<HashMap<UserId, User>>,
        fail: Mutex<bool>,
    }

    #[async_trait]
    impl KeyStore for FakeKeys {
        async fn ssh_key_by_fingerprint(&self, fingerprint: &str) -> bento_store::Result<SshKey> {
            if *self.fail.lock().unwrap() {
                return Err(StoreError::MutexPoisoned);
            }
            self.by_fingerprint
                .lock()
                .unwrap()
                .get(fingerprint)
                .cloned()
                .ok_or(StoreError::NotFound)
        }

        async fn user_by_id(&self, id: UserId) -> bento_store::Result<User> {
            self.users
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .ok_or(StoreError::NotFound)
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
    struct FakeStarter;

    #[async_trait]
    impl Starter for FakeStarter {
        async fn start_instance(&self, _instance: Instance) -> Result<(), StartError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeCli {
        user: Mutex<Option<User>>,
        args: Mutex<Option<Vec<String>>>,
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
            0
        }
    }

    struct FakeLinker;

    #[async_trait]
    impl KeyLinker for FakeLinker {
        async fn begin(&self, _request: PairingRequest) -> Result<PendingLink, StoreError> {
            unreachable!()
        }

        async fn linked_user(&self, _id: i64) -> Result<Option<User>, StoreError> {
            unreachable!()
        }
    }

    struct RewriteDialer(String);

    #[async_trait]
    impl Dialer for RewriteDialer {
        async fn dial(&self, _address: &str) -> io::Result<BoxedIo> {
            Ok(Box::pin(TcpStream::connect(&self.0).await?))
        }
    }

    fn private_key() -> Arc<PrivateKey> {
        Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap())
    }

    fn user() -> User {
        User {
            id: UserId(1),
            name: "frank".to_owned(),
            email: "frank@example.com".to_owned(),
            oidc_subject: None,
            subnet: "10.100.0.0/24".parse().unwrap(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn ssh_key(user_id: UserId, fingerprint: &str) -> SshKey {
        SshKey {
            id: 1,
            user_id,
            public_key: String::new(),
            fingerprint: fingerprint.to_owned(),
            comment: String::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn instance() -> Instance {
        Instance {
            uuid: InstanceId::from_u128(1),
            name: "web".to_owned(),
            owner_id: UserId(1),
            host_id: HostId(1),
            image_name: "debian".to_owned(),
            base_checksum: bento_types::Checksum::filled(1),
            arch: bento_types::Arch::X86_64,
            state: State::Running,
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

    fn keys_for(key: &PrivateKey) -> Arc<FakeKeys> {
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        Arc::new(FakeKeys {
            by_fingerprint: Mutex::new(HashMap::from([(
                fingerprint.clone(),
                ssh_key(UserId(1), &fingerprint),
            )])),
            users: Mutex::new(HashMap::from([(UserId(1), user())])),
            fail: Mutex::new(false),
        })
    }

    fn frontend(
        client_key: &PrivateKey,
        host_key: Arc<PrivateKey>,
        guest_key: Arc<PrivateKey>,
        instances: Arc<FakeInstances>,
        cli: Arc<FakeCli>,
    ) -> Server {
        Server::for_test(
            keys_for(client_key),
            instances,
            Arc::new(FakeStarter),
            cli,
            host_key,
            guest_key,
        )
    }

    #[tokio::test]
    async fn public_key_authentication_handles_known_unknown_and_store_failures() {
        let known = private_key();
        let unknown = private_key();
        let host = private_key();
        let guest = private_key();
        let keys = keys_for(&known);
        let mut server = Server::for_test(
            keys.clone(),
            Arc::new(FakeInstances::default()),
            Arc::new(FakeStarter),
            Arc::new(FakeCli::default()),
            host,
            guest,
        );

        for username in ["web", ""] {
            let auth = server.authenticate_key(known.public_key()).await;
            assert!(
                matches!(auth, Some(super::Authenticated::User(_))),
                "{username}"
            );
        }
        for username in ["web", ""] {
            assert!(
                server
                    .authenticate_key(unknown.public_key())
                    .await
                    .is_none(),
                "{username}"
            );
        }

        server.linker = Some(Arc::new(FakeLinker));
        for username in ["web", ""] {
            let auth = server.authenticate_key(unknown.public_key()).await;
            let Some(super::Authenticated::Unlinked(request)) = auth else {
                panic!("unknown key was not offered a link as {username:?}");
            };
            assert_eq!(
                request.fingerprint,
                unknown
                    .public_key()
                    .fingerprint(HashAlg::Sha256)
                    .to_string()
            );
            assert!(!request.public_key.is_empty());
            assert_eq!(request.public_key, request.public_key.trim());
            assert!(!request.public_key.contains(['\r', '\n']));
        }

        *keys.fail.lock().unwrap() = true;
        assert!(
            server
                .authenticate_key(unknown.public_key())
                .await
                .is_none()
        );
    }

    #[derive(Clone, Default)]
    struct GuestFactory {
        /// Set when a guest connection or channel is closed or dropped.
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl server::Server for GuestFactory {
        type Handler = GuestHandler;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            GuestHandler {
                closed: self.closed.clone(),
            }
        }
    }

    struct GuestHandler {
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for GuestHandler {
        fn drop(&mut self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl server::Handler for GuestHandler {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _public_key: &PublicKey,
        ) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            // A command that never ends, like `tail -f`.
            if data == b"hang" {
                return Ok(());
            }
            session.data(
                channel,
                Bytes::from(format!("guest ran: {}\n", String::from_utf8_lossy(data))),
            )?;
            session.exit_status_request(channel, 7)?;
            Ok(())
        }

        async fn channel_close(
            &mut self,
            _channel: ChannelId,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct ClientHandler {
        expected: Option<PublicKey>,
    }

    impl client::Handler for ClientHandler {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            server_public_key: &PublicKey,
        ) -> Result<bool, Self::Error> {
            Ok(self
                .expected
                .as_ref()
                .is_none_or(|key| key == server_public_key))
        }
    }

    async fn start_guest(host_key: Arc<PrivateKey>) -> (String, tokio::task::JoinHandle<()>) {
        start_guest_with(host_key, GuestFactory::default()).await
    }

    async fn start_guest_with(
        host_key: Arc<PrivateKey>,
        factory: GuestFactory,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use russh::server::Server as _;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let config = Arc::new(server::Config {
            keys: vec![host_key.as_ref().clone()],
            ..server::Config::default()
        });
        let task = tokio::spawn(async move {
            let mut guest = factory;
            let _ = guest.run_on_socket(config, &listener).await;
        });
        (address, task)
    }

    async fn start_frontend(server: Server) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            let _ = server.serve(listener).await;
        });
        (address, task)
    }

    async fn connect_client(
        address: &str,
        username: &str,
        key: Arc<PrivateKey>,
        expected_host_key: Option<PublicKey>,
    ) -> (client::Handle<ClientHandler>, bool) {
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(5)),
            ..client::Config::default()
        });
        let mut client = client::connect(
            config,
            address,
            ClientHandler {
                expected: expected_host_key,
            },
        )
        .await
        .unwrap();
        let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
            client.best_supported_rsa_hash().await.unwrap().flatten()
        } else {
            None
        };
        let auth = client
            .authenticate_publickey(username, PrivateKeyWithHashAlg::new(key, hash))
            .await
            .unwrap();
        (client, auth.success())
    }

    async fn run_command(client: &client::Handle<ClientHandler>, command: &str) -> (Vec<u8>, u32) {
        let mut channel = client.channel_open_session().await.unwrap();
        channel.exec(true, command.as_bytes()).await.unwrap();
        let mut output = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => output.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => {
                    status = Some(exit_status);
                    break;
                }
                _ => {}
            }
        }
        (output, status.unwrap())
    }

    #[tokio::test]
    async fn end_to_end_exec_splices_output_exit_status_and_last_seen() {
        let client_key = private_key();
        let frontend_key = private_key();
        let guest_auth_key = private_key();
        let guest_host_key = private_key();
        let (guest_address, guest_task) = start_guest(guest_host_key).await;

        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), instance());
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let mut frontend = frontend(
            &client_key,
            frontend_key.clone(),
            guest_auth_key,
            instances.clone(),
            Arc::new(FakeCli::default()),
        );
        frontend.dialer = Arc::new(RewriteDialer(guest_address));
        let (frontend_address, frontend_task) = start_frontend(frontend).await;

        let (client, authenticated) = connect_client(
            &frontend_address,
            "web",
            client_key,
            Some(frontend_key.public_key().clone()),
        )
        .await;
        assert!(authenticated);
        let (output, status) = run_command(&client, "uname -a").await;
        assert_eq!(status, 7);
        assert_eq!(output, b"guest ran: uname -a\n");
        assert_eq!(
            instances.touched.lock().unwrap().as_slice(),
            &[InstanceId::from_u128(1)]
        );

        frontend_task.abort();
        guest_task.abort();
    }

    #[derive(Clone)]
    struct PtyGuestFactory {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl server::Server for PtyGuestFactory {
        type Handler = PtyGuestHandler;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            PtyGuestHandler {
                events: self.events.clone(),
                active_channel: None,
            }
        }
    }

    struct PtyGuestHandler {
        events: Arc<Mutex<Vec<String>>>,
        active_channel: Option<ChannelId>,
    }

    impl server::Handler for PtyGuestHandler {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _public_key: &PublicKey,
        ) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: ChannelId,
            term: &str,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            modes: &[(russh::Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.events.lock().unwrap().push(format!(
                "pty:{term}:{col_width}x{row_height}:echo={}",
                modes.contains(&(russh::Pty::ECHO, 1))
            ));
            session.channel_success(channel)?;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            _data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.active_channel = Some(channel);
            session.channel_success(channel)?;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.events.lock().unwrap().push("shell".to_owned());
            self.active_channel = Some(channel);
            session.channel_success(channel)?;
            Ok(())
        }

        async fn window_change_request(
            &mut self,
            _channel: ChannelId,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.events
                .lock()
                .unwrap()
                .push(format!("window:{col_width}x{row_height}"));
            if let Some(channel) = self.active_channel {
                session.data(channel, Bytes::from_static(b"resized\n"))?;
                session.exit_status_request(channel, 0)?;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn end_to_end_forwards_pty_and_window_changes() {
        use russh::server::Server as _;

        let events = Arc::new(Mutex::new(Vec::new()));
        let guest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest_address = guest_listener.local_addr().unwrap().to_string();
        let guest_config = Arc::new(server::Config {
            keys: vec![private_key().as_ref().clone()],
            ..server::Config::default()
        });
        let guest_events = events.clone();
        let guest_task = tokio::spawn(async move {
            let mut guest = PtyGuestFactory {
                events: guest_events,
            };
            let _ = guest.run_on_socket(guest_config, &guest_listener).await;
        });

        let client_key = private_key();
        let frontend_key = private_key();
        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), instance());
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let mut frontend = frontend(
            &client_key,
            frontend_key.clone(),
            private_key(),
            instances,
            Arc::new(FakeCli::default()),
        );
        frontend.dialer = Arc::new(RewriteDialer(guest_address));
        let (frontend_address, frontend_task) = start_frontend(frontend).await;
        let (client, authenticated) = connect_client(
            &frontend_address,
            "web",
            client_key,
            Some(frontend_key.public_key().clone()),
        )
        .await;
        assert!(authenticated);

        let mut channel = client.channel_open_session().await.unwrap();
        channel
            .request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
            .await
            .unwrap();
        channel.exec(true, "watch date").await.unwrap();
        channel.window_change(132, 43, 0, 0).await.unwrap();
        let mut output = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => output.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => {
                    status = Some(exit_status);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(status, Some(0));
        assert_eq!(output, b"resized\n");
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["pty:xterm-256color:80x24:echo=true", "window:132x43"]
        );

        frontend_task.abort();
        guest_task.abort();
    }

    #[tokio::test]
    async fn end_to_end_unknown_key_is_rejected_for_every_username() {
        let known_key = private_key();
        let unknown_key = private_key();
        let frontend_key = private_key();
        let frontend = frontend(
            &known_key,
            frontend_key,
            private_key(),
            Arc::new(FakeInstances::default()),
            Arc::new(FakeCli::default()),
        );
        let (address, task) = start_frontend(frontend).await;
        for username in ["web", ""] {
            let (_client, authenticated) =
                connect_client(&address, username, unknown_key.clone(), None).await;
            assert!(!authenticated, "unknown key authenticated as {username:?}");
        }
        task.abort();
    }

    #[tokio::test]
    async fn end_to_end_cli_accepts_a_stock_clients_username() {
        let client_key = private_key();
        let frontend_key = private_key();
        let cli = Arc::new(FakeCli::default());
        let frontend = frontend(
            &client_key,
            frontend_key.clone(),
            private_key(),
            Arc::new(FakeInstances::default()),
            cli.clone(),
        );
        let (address, task) = start_frontend(frontend).await;
        let (client, authenticated) = connect_client(
            &address,
            "shaun",
            client_key,
            Some(frontend_key.public_key().clone()),
        )
        .await;
        assert!(authenticated);
        let (output, status) = run_command(&client, "ls").await;
        assert_eq!(status, 0);
        assert_eq!(output, b"cli ran\n");
        assert_eq!(cli.user.lock().unwrap().as_ref().unwrap().name, "frank");
        assert_eq!(cli.args.lock().unwrap().as_ref().unwrap(), &["ls"]);
        task.abort();
    }

    async fn start_pty_guest(
        events: Arc<Mutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use russh::server::Server as _;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let config = Arc::new(server::Config {
            keys: vec![private_key().as_ref().clone()],
            ..server::Config::default()
        });
        let task = tokio::spawn(async move {
            let mut guest = PtyGuestFactory { events };
            let _ = guest.run_on_socket(config, &listener).await;
        });
        (address, task)
    }

    fn web_terminal(
        start: bool,
    ) -> (
        crate::Terminal,
        tokio::sync::mpsc::Sender<crate::TerminalSize>,
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
    ) {
        let (resize_sender, resizes) = tokio::sync::mpsc::channel(4);
        let (keyboard, input) = tokio::io::duplex(1024);
        let (output, screen) = tokio::io::duplex(64 * 1024);
        let terminal = crate::Terminal {
            size: crate::TerminalSize { cols: 80, rows: 24 },
            resizes,
            input: Box::pin(input),
            output: Box::pin(output),
            start,
        };
        (terminal, resize_sender, keyboard, screen)
    }

    #[tokio::test]
    async fn attach_joins_a_web_terminal_to_a_guest_shell() {
        use tokio::io::AsyncReadExt as _;

        let events = Arc::new(Mutex::new(Vec::new()));
        let (guest_address, guest_task) = start_pty_guest(events.clone()).await;
        let instances = Arc::new(FakeInstances::default());
        // The frontend reads the instance again after the wait for sshd.
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), instance());
        let mut frontend = Server::for_guests(
            instances.clone(),
            Arc::new(FakeStarter),
            private_key(),
            DEFAULT_GUEST_USER.to_owned(),
        );
        frontend.dialer = Arc::new(RewriteDialer(guest_address));

        let (terminal, resizes, _keyboard, mut screen) = web_terminal(false);
        // The fake guest answers the first resize with output and exit 0.
        resizes
            .send(crate::TerminalSize {
                cols: 132,
                rows: 43,
            })
            .await
            .unwrap();
        let attached = frontend.attach(instance(), terminal).await;
        let mut output = Vec::new();
        screen.read_to_end(&mut output).await.unwrap();

        assert_eq!(attached, crate::Attached::Exited(0));
        assert_eq!(output, b"resized\n");
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                "pty:xterm-256color:80x24:echo=true",
                "shell",
                "window:132x43"
            ]
        );
        // The web terminal counts as a use, as SSH does.
        assert_eq!(
            instances.touched.lock().unwrap().as_slice(),
            [InstanceId::from_u128(1)]
        );
        guest_task.abort();
    }

    #[tokio::test]
    async fn attach_does_not_start_a_stopped_instance_without_a_request() {
        let frontend = Server::for_guests(
            Arc::new(FakeInstances::default()),
            Arc::new(FakeStarter),
            private_key(),
            DEFAULT_GUEST_USER.to_owned(),
        );
        let mut stopped = instance();
        stopped.state = State::Stopped;
        let (terminal, _resizes, _keyboard, _screen) = web_terminal(false);
        assert_eq!(
            frontend.attach(stopped, terminal).await,
            crate::Attached::NotRunning
        );
    }

    #[test]
    fn dial_timing_refuses_zero() {
        let config = |start_timeout, dial_interval| ServerConfig {
            keys: keys_for(&private_key()),
            instances: Arc::new(FakeInstances::default()),
            starter: Arc::new(FakeStarter),
            cli: Arc::new(FakeCli::default()),
            linker: None,
            host_key: private_key(),
            guest_key: private_key(),
            guest_user: DEFAULT_GUEST_USER.to_owned(),
            dialer: Arc::new(TcpDialer),
            start_timeout,
            dial_interval,
        };
        let one = std::time::Duration::from_secs(1);
        assert!(Server::new(config(std::time::Duration::ZERO, one)).is_err());
        assert!(Server::new(config(one, std::time::Duration::ZERO)).is_err());
        assert_eq!(Server::new(config(one, one)).unwrap().start_timeout, one);
    }

    #[tokio::test]
    async fn attach_reports_a_guest_that_never_accepts() {
        use tokio::io::AsyncReadExt as _;

        // A bound and dropped listener leaves a port that refuses.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = closed.local_addr().unwrap().to_string();
        drop(closed);
        let mut frontend = Server::for_guests(
            Arc::new(FakeInstances::default()),
            Arc::new(FakeStarter),
            private_key(),
            DEFAULT_GUEST_USER.to_owned(),
        );
        frontend.dialer = Arc::new(RewriteDialer(address));
        frontend.start_timeout = std::time::Duration::from_millis(50);
        frontend.dial_interval = std::time::Duration::from_millis(10);

        let (terminal, _resizes, _keyboard, mut screen) = web_terminal(true);
        let attached = frontend.attach(instance(), terminal).await;
        let mut output = String::new();
        screen.read_to_string(&mut output).await.unwrap();

        let crate::Attached::Failed(message) = attached else {
            panic!("expected a failure, got {attached:?}");
        };
        assert!(
            message.contains("web did not accept an SSH connection"),
            "{message}"
        );
        assert_eq!(output, format!("{message}\r\n"));
    }

    /// Echoes one line of input, so a test can tell that stdin still flows.
    struct EchoCli;

    #[async_trait]
    impl CliRunner for EchoCli {
        async fn run(
            &self,
            _user: User,
            _args: Vec<String>,
            stdin: Pin<Box<dyn AsyncRead + Send>>,
            mut stdout: Pin<Box<dyn AsyncWrite + Send>>,
            _stderr: Pin<Box<dyn AsyncWrite + Send>>,
        ) -> i32 {
            use tokio::io::AsyncBufReadExt as _;
            let mut line = String::new();
            let _ = tokio::io::BufReader::new(stdin).read_line(&mut line).await;
            let _ = stdout.write_all(format!("got:{line}").as_bytes()).await;
            0
        }
    }

    /// Starts a frontend for the known key with `cli`, and connects to it.
    async fn cli_frontend(
        cli: Arc<dyn CliRunner>,
        linker: Option<Arc<dyn KeyLinker>>,
        use_known_key: bool,
    ) -> (client::Handle<ClientHandler>, tokio::task::JoinHandle<()>) {
        let known = private_key();
        let mut server = frontend(
            &known,
            private_key(),
            private_key(),
            Arc::new(FakeInstances::default()),
            Arc::new(FakeCli::default()),
        );
        server.cli = cli;
        server.linker = linker;
        let (address, task) = start_frontend(server).await;
        let key = if use_known_key { known } else { private_key() };
        let (client, authenticated) = connect_client(&address, "shaun", key, None).await;
        assert!(authenticated);
        (client, task)
    }

    async fn next_message_within(
        channel: &mut Channel<client::Msg>,
        what: &str,
    ) -> Option<ChannelMsg> {
        tokio::time::timeout(Duration::from_secs(2), channel.wait())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Window changes go to a session that never reads them (the command
    /// line). Before the fix the forwarder blocked after about 17 of them and
    /// the input behind them never arrived.
    #[tokio::test]
    async fn end_to_end_window_changes_do_not_freeze_a_cli_session() {
        for pty in [true, false] {
            let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
            let mut channel = client.channel_open_session().await.unwrap();
            if pty {
                channel
                    .request_pty(false, "xterm", 80, 24, 0, 0, &[])
                    .await
                    .unwrap();
            }
            channel.exec(false, "echo").await.unwrap();
            for width in 0..40 {
                channel.window_change(100 + width, 30, 0, 0).await.unwrap();
            }
            channel.data(&b"hello\n"[..]).await.unwrap();
            let mut output = Vec::new();
            loop {
                match next_message_within(&mut channel, "the CLI output").await {
                    Some(ChannelMsg::Data { data }) => {
                        output.extend_from_slice(&data);
                        break;
                    }
                    Some(_) => {}
                    None => panic!("channel ended without output (pty={pty})"),
                }
            }
            assert!(String::from_utf8_lossy(&output).contains("got:hello"));
            task.abort();
        }
    }

    /// Dropping the client closes the guest side too, even when the guest
    /// command never ends.
    #[tokio::test]
    async fn end_to_end_a_vanished_client_closes_the_guest_session() {
        let client_key = private_key();
        let frontend_key = private_key();
        let factory = GuestFactory::default();
        let closed = factory.closed.clone();
        let (guest_address, guest_task) = start_guest_with(private_key(), factory).await;
        let instances = Arc::new(FakeInstances::default());
        instances
            .by_name
            .lock()
            .unwrap()
            .insert("web".to_owned(), instance());
        instances
            .access
            .lock()
            .unwrap()
            .insert(InstanceId::from_u128(1), vec![UserId(1)]);
        let mut frontend = frontend(
            &client_key,
            frontend_key,
            private_key(),
            instances,
            Arc::new(FakeCli::default()),
        );
        frontend.dialer = Arc::new(RewriteDialer(guest_address));
        let (address, frontend_task) = start_frontend(frontend).await;
        let (client, authenticated) = connect_client(&address, "web", client_key, None).await;
        assert!(authenticated);
        let mut channel = client.channel_open_session().await.unwrap();
        channel.exec(true, "hang").await.unwrap();
        loop {
            if let Some(ChannelMsg::Success) = next_message_within(&mut channel, "the reply").await
            {
                break;
            }
        }
        // Let the frontend finish the join before the client leaves.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!closed.load(std::sync::atomic::Ordering::SeqCst));
        drop(channel);
        client
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .unwrap();
        drop(client);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !closed.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the guest side never saw the session end");
        frontend_task.abort();
        guest_task.abort();
    }

    struct CountingLinker {
        begins: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl KeyLinker for CountingLinker {
        async fn begin(&self, _request: PairingRequest) -> Result<PendingLink, StoreError> {
            self.begins
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(PendingLink {
                id: 1,
                url: "https://bento.example.org/link/tok".to_owned(),
                valid_for: Duration::from_secs(180),
            })
        }

        async fn linked_user(&self, _id: i64) -> Result<Option<User>, StoreError> {
            Ok(None)
        }
    }

    /// An unknown key gets one link. More channels on the same
    /// connection must not mint more `pairings` rows.
    #[tokio::test]
    async fn end_to_end_an_unknown_key_gets_one_link_offer_per_connection() {
        let linker = Arc::new(CountingLinker {
            begins: std::sync::atomic::AtomicUsize::new(0),
        });
        let (client, task) = cli_frontend(Arc::new(EchoCli), Some(linker.clone()), false).await;
        let mut channels = Vec::new();
        let mut opened = 0;
        for _ in 0..10 {
            if let Ok(channel) = client.channel_open_session().await {
                opened += 1;
                channel.exec(false, "x").await.unwrap();
                channels.push(channel);
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(opened, 1);
        assert_eq!(linker.begins.load(std::sync::atomic::Ordering::SeqCst), 1);
        task.abort();
    }

    /// The command that the MCP `shell` tool returns as `check`, run by the
    /// OpenSSH client with no terminal. An unknown key gets a link to pass
    /// on, and a machine with no key fails at once instead of prompting.
    #[tokio::test]
    async fn end_to_end_the_openssh_client_offers_a_link_or_fails_without_a_prompt() {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt as _;

        let mut frontend = frontend(
            &private_key(),
            private_key(),
            private_key(),
            Arc::new(FakeInstances::default()),
            Arc::new(FakeCli::default()),
        );
        frontend.linker = Some(Arc::new(CountingLinker {
            begins: std::sync::atomic::AtomicUsize::new(0),
        }));
        let (address, task) = start_frontend(frontend).await;
        let (host, port) = address.rsplit_once(':').unwrap();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        let made = tokio::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .await
            .unwrap();
        assert!(made.success());

        let check = |identity: std::path::PathBuf| {
            let known_hosts = dir.path().join("known_hosts");
            let mut command = tokio::process::Command::new("ssh");
            command
                .args(["-F", "none", "-p", port])
                .args(["-o", "IdentityAgent=none", "-o", "IdentitiesOnly=yes"])
                .arg("-o")
                .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
                .arg("-i")
                .arg(identity)
                .args(["-o", "BatchMode=yes"])
                .args(["-o", "StrictHostKeyChecking=accept-new"])
                .args([host, "whoami"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };

        // The link arrives while the command still waits for the person.
        let mut offered = check(key).spawn().unwrap();
        let mut stdout = offered.stdout.take().unwrap();
        let mut seen = String::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !seen.contains("waiting...") {
                let mut chunk = [0_u8; 1024];
                let count = stdout.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0, "ssh ended early: {seen}");
                seen.push_str(&String::from_utf8_lossy(&chunk[..count]));
            }
        })
        .await
        .expect("no link was offered");
        assert!(
            seen.contains("https://bento.example.org/link/tok"),
            "{seen}"
        );
        assert!(seen.contains("SHA256:"), "{seen}");
        assert!(offered.try_wait().unwrap().is_none(), "ssh did not wait");
        drop(offered);

        let refused = tokio::time::timeout(
            Duration::from_secs(20),
            check(dir.path().join("absent")).output(),
        )
        .await
        .expect("ssh waited with no key")
        .unwrap();
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success());
        assert!(error.contains("Permission denied (publickey)"), "{error}");
        task.abort();
    }

    /// A known user may multiplex, but not without limit.
    #[tokio::test]
    async fn end_to_end_session_channels_are_capped_per_connection() {
        let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
        let mut channels = Vec::new();
        for _ in 0..super::MAX_SESSION_CHANNELS {
            let channel = client.channel_open_session().await.unwrap();
            channel.exec(false, "x").await.unwrap();
            channels.push(channel);
        }
        assert!(client.channel_open_session().await.is_err());
        task.abort();
    }

    #[tokio::test]
    async fn end_to_end_a_subsystem_request_is_refused() {
        let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
        let mut channel = client.channel_open_session().await.unwrap();
        channel.request_subsystem(true, "sftp").await.unwrap();
        loop {
            match next_message_within(&mut channel, "the subsystem reply").await {
                Some(ChannelMsg::Failure) => break,
                Some(ChannelMsg::Success) => panic!("subsystem accepted"),
                Some(_) => {}
                None => panic!("channel ended without a reply"),
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn end_to_end_a_second_exec_on_one_channel_is_refused() {
        let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
        let mut channel = client.channel_open_session().await.unwrap();
        channel.exec(true, "one").await.unwrap();
        channel.exec(true, "two").await.unwrap();
        let mut replies = Vec::new();
        while replies.len() < 2 {
            match next_message_within(&mut channel, "the replies").await {
                Some(ChannelMsg::Success) => replies.push(true),
                Some(ChannelMsg::Failure) => replies.push(false),
                Some(_) => {}
                None => panic!("channel ended early: {replies:?}"),
            }
        }
        assert_eq!(replies, [true, false]);
        task.abort();
    }

    async fn expect_close(channel: &mut Channel<client::Msg>, what: &str) {
        loop {
            match next_message_within(channel, what).await {
                Some(ChannelMsg::Close) | None => return,
                Some(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn end_to_end_eof_before_a_request_closes_the_channel() {
        let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
        let mut channel = client.channel_open_session().await.unwrap();
        channel.eof().await.unwrap();
        expect_close(&mut channel, "the close").await;
        task.abort();
    }

    #[tokio::test]
    async fn end_to_end_unbounded_input_before_a_request_closes_the_channel() {
        let (client, task) = cli_frontend(Arc::new(EchoCli), None, true).await;
        let mut channel = client.channel_open_session().await.unwrap();
        let chunk = vec![0_u8; 16 * 1024];
        for _ in 0..(super::super::session::MAX_PENDING_INPUT / chunk.len() + 2) {
            if channel.data(&chunk[..]).await.is_err() {
                break;
            }
        }
        expect_close(&mut channel, "the close").await;
        task.abort();
    }

    #[test]
    fn channel_admission_follows_the_connection_state() {
        let mut state = ConnectionState::Anonymous;
        assert!(matches!(state.admit_channel(), Admission::Unauthenticated));

        let mut known = ConnectionState::authenticated("riley", Authenticated::User(user()));
        let slots: Vec<_> = (0..MAX_SESSION_CHANNELS)
            .map(|_| match known.admit_channel() {
                Admission::Open {
                    slot, user_name, ..
                } => {
                    assert_eq!(user_name, "riley");
                    slot.expect("a known user holds a slot")
                }
                _ => panic!("expected an open channel"),
            })
            .collect();
        assert!(matches!(known.admit_channel(), Admission::Refused));
        drop(slots);
        assert!(matches!(known.admit_channel(), Admission::Open { .. }));

        let mut unlinked = ConnectionState::authenticated(
            "anyone",
            Authenticated::Unlinked(PairingRequest::default()),
        );
        assert!(matches!(
            unlinked.admit_channel(),
            Admission::Open { slot: None, .. }
        ));
        assert!(matches!(unlinked.admit_channel(), Admission::Refused));
    }
}
