//! SSH frontend seams: start, web terminal, key linking, command line.

use std::{io, pin::Pin, sync::Arc, time::Duration};

use async_trait::async_trait;
use bento_sshfront::{PairingRequest, PendingLink, StartError};
use bento_store::{Error as StoreError, Store};
use bento_types::{Instance, User};
use time::OffsetDateTime;
use tokio::{io::AsyncRead, io::AsyncWrite};

/// Starts through the lifecycle manager, which routes by host, and keeps the
/// desired state (SPEC 12 step 7, 15.6).
pub(crate) struct Starter(pub(crate) Arc<bento_lifecycle::Manager>);

#[async_trait]
impl bento_sshfront::Starter for Starter {
    async fn start_instance(&self, instance: Instance) -> Result<(), StartError> {
        self.0
            .start_for_connection(instance.uuid)
            .await
            .map_err(|error| StartError(Box::new(error)))
    }
}

/// The web terminal (SPEC 17.6) runs the SSH frontend's own path to the guest
/// (SPEC 12 steps 7 to 10), so the two cannot drift.
pub(crate) struct Console(pub(crate) bento_sshfront::Server);

#[async_trait]
impl bento_api::Console for Console {
    async fn attach(
        &self,
        instance: Instance,
        terminal: bento_api::ConsoleTerminal,
    ) -> bento_api::ConsoleEnd {
        let bento_api::ConsoleTerminal {
            size,
            mut resizes,
            input,
            output,
            start,
        } = terminal;
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(size) = resizes.recv().await {
                let size = bento_sshfront::TerminalSize {
                    cols: size.cols,
                    rows: size.rows,
                };
                if sender.send(size).await.is_err() {
                    return;
                }
            }
        });
        let terminal = bento_sshfront::Terminal {
            size: bento_sshfront::TerminalSize {
                cols: size.cols,
                rows: size.rows,
            },
            resizes: receiver,
            input,
            output,
            start,
        };
        match self.0.attach(instance, terminal).await {
            bento_sshfront::Attached::Exited(code) => bento_api::ConsoleEnd::Exited(code),
            bento_sshfront::Attached::Failed(message) => bento_api::ConsoleEnd::Failed(message),
            bento_sshfront::Attached::NotRunning => bento_api::ConsoleEnd::NotRunning,
        }
    }
}

/// How long a key-linking link stays usable (SPEC 13.2).
const LINK_TTL: Duration = Duration::from_secs(180);

/// Mints the links the SSH frontend hands to unknown keys (SPEC 13.2).
pub(crate) struct Linker {
    pub(crate) store: Store,
    pub(crate) base_domain: String,
}

#[async_trait]
impl bento_sshfront::KeyLinker for Linker {
    async fn begin(&self, request: PairingRequest) -> Result<PendingLink, StoreError> {
        let (token, token_hash) = bento_auth::new_link_token();
        let expires_at =
            OffsetDateTime::now_utc() + time::Duration::seconds(LINK_TTL.as_secs() as i64);
        let pairing = self
            .store
            .create_pairing(
                token_hash,
                &request.public_key,
                &request.fingerprint,
                &request.comment,
                expires_at,
            )
            .await?;
        tracing::info!(
            fingerprint = %request.fingerprint,
            "unknown key offered a link"
        );
        Ok(PendingLink {
            id: pairing.id,
            url: format!(
                "https://{}{}{token}",
                self.base_domain,
                bento_auth::LINK_PATH_PREFIX
            ),
            valid_for: LINK_TTL,
        })
    }

    async fn linked_user(&self, id: i64) -> Result<Option<User>, StoreError> {
        let pairing = match self.store.pairing(id).await {
            Ok(pairing) => pairing,
            // The sweep in `create_pairing` may drop an expired row under a
            // waiting session; that reads as still pending.
            Err(StoreError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(user_id) = pairing.linked_user_id else {
            return Ok(None);
        };
        self.store.user_by_id(user_id).await.map(Some)
    }
}

/// Runs the command interpreter, which takes blocking streams, over the async
/// SSH channel.
///
/// `SyncIoBridge` cannot be used: the interpreter runs under `block_on` on a
/// blocking thread, and the bridge calls `block_on` again on every read, which
/// panics. So nothing on the interpreter's side touches the runtime: the
/// writer is an unbounded tokio sender, the reader a std receiver, and pump
/// tasks on the other end do the awaiting.
pub(crate) struct CliRunner(pub(crate) Arc<bento_cli::Cli>);

/// The blocking write half; hands each write to the pump task.
struct ChannelWriter(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

impl io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "ssh stream closed"))?;
        Ok(buf.len())
    }

    /// Nothing is buffered here; the pump writes each chunk as it arrives.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The blocking read half; parks the thread until the pump delivers a chunk,
/// which keeps prompts interactive.
pub(crate) struct ChannelReader {
    pub(crate) rx: std::sync::mpsc::Receiver<Vec<u8>>,
    pub(crate) chunk: Vec<u8>,
    pub(crate) offset: usize,
}

impl io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.chunk.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.offset = 0;
                }
                // The client closed stdin.
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.offset);
        buf[..n].copy_from_slice(&self.chunk[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}

#[async_trait]
impl bento_sshfront::CliRunner for CliRunner {
    async fn run(
        &self,
        user: User,
        args: Vec<String>,
        stdin: Pin<Box<dyn AsyncRead + Send>>,
        stdout: Pin<Box<dyn AsyncWrite + Send>>,
        stderr: Pin<Box<dyn AsyncWrite + Send>>,
    ) -> i32 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (err_tx, mut err_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();

        // Forward stdin until the client closes it or the interpreter exits.
        // Unbounded so it never blocks a worker; the SSH window bounds it.
        let stdin_pump = tokio::spawn(async move {
            let mut stdin = stdin;
            let mut buf = [0u8; 8192];
            while let Ok(n) = stdin.read(&mut buf).await {
                if n == 0 || in_tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        let out_pump = tokio::spawn(async move {
            let mut stdout = stdout;
            while let Some(chunk) = out_rx.recv().await {
                if stdout.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = stdout.flush().await;
        });
        let err_pump = tokio::spawn(async move {
            let mut stderr = stderr;
            while let Some(chunk) = err_rx.recv().await {
                if stderr.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = stderr.flush().await;
        });

        let cli = self.0.clone();
        let handle = tokio::runtime::Handle::current();
        let code = tokio::task::spawn_blocking(move || {
            let mut stdin = ChannelReader {
                rx: in_rx,
                chunk: Vec::new(),
                offset: 0,
            };
            let mut stdout = ChannelWriter(out_tx);
            let mut stderr = ChannelWriter(err_tx);
            handle.block_on(cli.run(user, &args, &mut stdin, &mut stdout, &mut stderr))
            // The senders drop here, which ends both output pumps.
        })
        .await
        .unwrap_or(1);

        // Drain the pumps first: the caller closes the channel on return and
        // anything left in a pump would be lost.
        let _ = out_pump.await;
        let _ = err_pump.await;
        stdin_pump.abort();
        code
    }
}
