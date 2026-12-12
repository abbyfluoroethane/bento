//! The web terminal socket (SPEC 17.6). One WebSocket is one guest shell,
//! with the same access as `ssh $NAME@` the base domain.

use std::time::Duration;

use axum::Extension;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bento_types::{Instance, InstanceId, User};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::{AppState, BackendError, ConsoleEnd, ConsoleTerminal, StatusError, TerminalSize};

/// The largest size a page may ask for, in each direction (SPEC 17.6).
const MAX_CELLS: u32 = 1000;
const MAX_MESSAGE: usize = 1 << 20;
/// A stopped instance the page did not ask to start. 4000 to 4999 belong to
/// the application (RFC 6455 7.4.2).
pub(crate) const CLOSE_NOT_RUNNING: u16 = 4409;
/// How often an open terminal re-checks the session and the user's access
/// (SPEC 17.6). Tests run with a short period because they cannot pause the
/// clock (tokio `test-util` is off).
const RECHECK_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(30)
};
/// Session ended or access removed: policy violation (RFC 6455 7.4.1).
pub(crate) const CLOSE_ACCESS_ENDED: u16 = 1008;
/// A close reason has at most 123 bytes (RFC 6455 5.5).
const MAX_REASON: usize = 123;

#[derive(Debug, Deserialize)]
pub(crate) struct SocketParams {
    #[serde(default)]
    cols: Option<u32>,
    #[serde(default)]
    rows: Option<u32>,
    #[serde(default)]
    start: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u32, rows: u32 },
}

fn clamped(cols: Option<u32>, rows: Option<u32>) -> TerminalSize {
    TerminalSize {
        cols: cols.unwrap_or(80).clamp(1, MAX_CELLS),
        rows: rows.unwrap_or(24).clamp(1, MAX_CELLS),
    }
}

/// The instance when the user may read it. A malformed UUID, an unknown one,
/// and one the user may not read all answer `None`: a stranger learns
/// nothing (SPEC 17.6 step 4).
async fn readable_instance(
    state: &AppState,
    uuid: &str,
    user: &User,
) -> Result<Option<Instance>, BackendError> {
    match uuid.parse() {
        Ok(uuid) => readable_instance_by_id(state, uuid, user).await,
        Err(_) => Ok(None),
    }
}

async fn readable_instance_by_id(
    state: &AppState,
    uuid: InstanceId,
    user: &User,
) -> Result<Option<Instance>, BackendError> {
    let instance = match state.0.store.instance(uuid).await {
        Ok(instance) => instance,
        Err(error) if crate::is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if crate::can_read_instance(state, &instance, user).await {
        Ok(Some(instance))
    } else {
        Ok(None)
    }
}

fn refuse(error: BackendError) -> Response {
    let (status, message) = crate::error_parts(&error);
    (status, message).into_response()
}

/// Checks SPEC 17.6 steps 2 to 4, then upgrades. The API router has done
/// step 1: a request that reaches a handler has a session.
pub(crate) async fn socket(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    Query(params): Query<SocketParams>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    // Step 2. A browser sends the session cookie with a WebSocket request
    // from any page on the same site, and an instance subdomain is the same
    // site. Only the `Origin` header tells the dashboard from a guest page.
    let expected = crate::origin::dashboard_origin(&state.0.base_domain);
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if origin != Some(expected.as_str()) {
        tracing::warn!(user = %user.name, %uuid, ?origin, "web terminal: origin refused");
        return refuse(BackendError::from(StatusError::new(
            StatusCode::FORBIDDEN,
            "the terminal only opens from the dashboard",
        )));
    }
    // Steps 3 and 4. A user without access gets the same answer as for a
    // UUID that does not exist.
    let instance = match readable_instance(&state, &uuid, &user).await {
        Ok(Some(instance)) => instance,
        Ok(None) => return refuse(BackendError::from(crate::StoreError::NotFound)),
        Err(error) => return refuse(error),
    };
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let size = clamped(params.cols, params.rows);
    let start = params.start.as_deref() == Some("1");
    upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| run(socket, state, headers, user, instance, size, start))
}

/// Returns when the session has ended or the user may no longer read the
/// instance (SPEC 17.6). A shell outlives the checks made before the upgrade,
/// so a removed share or a logout must close it. A store error leaves the
/// shell open, because the answer is unknown.
async fn access_ended(state: &AppState, headers: &HeaderMap, uuid: InstanceId) {
    let mut ticks =
        tokio::time::interval_at(tokio::time::Instant::now() + RECHECK_EVERY, RECHECK_EVERY);
    loop {
        ticks.tick().await;
        let user = match state.0.auth.user_from_headers(headers).await {
            Ok(user) => user,
            Err(_) => return,
        };
        match readable_instance_by_id(state, uuid, &user).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%uuid, error = %error, "web terminal: access re-check failed");
            }
        }
    }
}

async fn run(
    socket: WebSocket,
    state: AppState,
    headers: HeaderMap,
    user: User,
    instance: Instance,
    size: TerminalSize,
    start: bool,
) {
    let console = state.0.console.clone();
    let uuid = instance.uuid;
    tracing::info!(user = %user.name, %uuid, "web terminal opened");

    let (mut sink, mut stream) = socket.split();
    let (mut keyboard, input) = tokio::io::duplex(64 * 1024);
    let (output, mut screen) = tokio::io::duplex(64 * 1024);
    let (resize_sender, resizes) = mpsc::channel(16);
    let terminal = ConsoleTerminal {
        size,
        resizes,
        input: Box::pin(input),
        output: Box::pin(output),
        start,
    };

    // Browser to guest. This ends when the page closes the socket.
    let from_browser = async move {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Binary(bytes) => {
                    if keyboard.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Message::Text(text) => {
                    if let Ok(Control::Resize { cols, rows }) = serde_json::from_str(&text) {
                        let _ = resize_sender.send(clamped(Some(cols), Some(rows))).await;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => {}
            }
        }
    };

    // Guest to browser. The output ends when the shell does, so the last
    // bytes arrive before the close frame.
    let session = async {
        let to_browser = async {
            let mut buffer = vec![0_u8; 32 * 1024];
            loop {
                match screen.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let bytes = bytes_of(&buffer[..count]);
                        if sink.send(Message::Binary(bytes)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        let (end, ()) = tokio::join!(console.attach(instance, terminal), to_browser);
        end
    };

    // The first future to finish ends the socket; dropping the others closes
    // the guest connection, so the server keeps no session (SPEC 17.6).
    let closed = tokio::select! {
        end = session => Closed::Shell(end),
        () = from_browser => Closed::Page,
        () = access_ended(&state, &headers, uuid) => Closed::AccessEnded,
    };
    tracing::info!(user = %user.name, %uuid, ?closed, "web terminal closed");
    if let Some(frame) = closed.frame() {
        let _ = sink.send(Message::Close(Some(frame))).await;
    }
}

/// Why a terminal socket ended. Only the page closing first needs no close
/// frame, since the page already left.
#[derive(Debug)]
enum Closed {
    Shell(ConsoleEnd),
    Page,
    AccessEnded,
}

impl Closed {
    fn frame(&self) -> Option<CloseFrame> {
        match self {
            Self::Shell(end) => Some(close_frame(end)),
            Self::Page => None,
            Self::AccessEnded => Some(CloseFrame {
                code: CLOSE_ACCESS_ENDED,
                reason: "access ended".into(),
            }),
        }
    }
}

fn bytes_of(slice: &[u8]) -> axum::body::Bytes {
    axum::body::Bytes::copy_from_slice(slice)
}

pub(crate) fn close_frame(end: &ConsoleEnd) -> CloseFrame {
    let (code, reason) = match end {
        ConsoleEnd::Exited(status) => (1000, format!("exit {status}")),
        ConsoleEnd::Failed(message) => (1011, message.clone()),
        ConsoleEnd::NotRunning => (CLOSE_NOT_RUNNING, "the VM is not running".to_owned()),
    };
    CloseFrame {
        code,
        reason: truncate(&reason, MAX_REASON).into(),
    }
}

fn truncate(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_frames_by_cause() {
        assert!(Closed::Page.frame().is_none());
        let ended = Closed::AccessEnded.frame().unwrap();
        assert_eq!(
            (ended.code, ended.reason.as_str()),
            (CLOSE_ACCESS_ENDED, "access ended")
        );
        let exited = Closed::Shell(ConsoleEnd::Exited(3)).frame().unwrap();
        assert_eq!((exited.code, exited.reason.as_str()), (1000, "exit 3"));
    }

    #[test]
    fn sizes_are_clamped_and_defaulted() {
        assert_eq!(clamped(None, None), TerminalSize { cols: 80, rows: 24 });
        assert_eq!(
            clamped(Some(0), Some(5000)),
            TerminalSize {
                cols: 1,
                rows: MAX_CELLS
            }
        );
    }

    #[test]
    fn a_long_reason_is_cut_on_a_character_boundary() {
        let frame = close_frame(&ConsoleEnd::Failed("é".repeat(100)));
        assert_eq!(frame.code, 1011);
        assert!(frame.reason.len() <= MAX_REASON);
        assert!(frame.reason.as_str().chars().all(|c| c == 'é'));
    }

    #[test]
    fn close_codes_follow_the_spec() {
        assert_eq!(close_frame(&ConsoleEnd::Exited(0)).code, 1000);
        assert_eq!(
            close_frame(&ConsoleEnd::Exited(0)).reason.as_str(),
            "exit 0"
        );
        assert_eq!(close_frame(&ConsoleEnd::NotRunning).code, CLOSE_NOT_RUNNING);
    }

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use crate::tests::{fixture, test_uuid};

    /// A WebSocket handshake for the web terminal, without the upgrade: the
    /// checks of SPEC 17.6 answer before it.
    async fn terminal_handshake(app: &Router, path: &str, origin: Option<&str>) -> StatusCode {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        app.clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_terminal_socket_refuses_another_origin_and_a_stranger() {
        let fx = fixture();
        let path = "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws";
        // A page on an instance subdomain is same-site and carries the cookie,
        // so only the Origin header keeps it out (SPEC 17.6 step 2).
        for origin in [
            None,
            Some("https://web.bento.example"),
            Some("http://bento.example"),
        ] {
            assert_eq!(
                terminal_handshake(&fx.app, path, origin).await,
                StatusCode::FORBIDDEN,
                "{origin:?}"
            );
        }
        *fx.auth.0.lock().unwrap() = Some(fx.bob.clone());
        assert_eq!(
            terminal_handshake(&fx.app, path, Some("https://bento.example")).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            terminal_handshake(
                &fx.app,
                "/vm/00000000-0000-0000-0000-000173c19bb1/terminal/ws",
                Some("https://bento.example")
            )
            .await,
            StatusCode::NOT_FOUND
        );
        assert!(fx.console.attached.lock().unwrap().is_empty());
    }

    mod terminal_socket {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        use super::*;

        type Socket = tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >;

        async fn serve(app: Router) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            address
        }

        async fn open(address: &str, path: &str) -> Socket {
            let mut request = format!("ws://{address}{path}")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert(header::ORIGIN, "https://bento.example".parse().unwrap());
            tokio_tungstenite::connect_async(request).await.unwrap().0
        }

        /// Reads binary frames until `want` has arrived.
        async fn read_until(socket: &mut Socket, want: &str) -> String {
            let mut seen = String::new();
            while !seen.contains(want) {
                match socket.next().await {
                    Some(Ok(Message::Binary(bytes))) => {
                        seen.push_str(&String::from_utf8_lossy(&bytes))
                    }
                    other => panic!("waiting for {want:?} after {seen:?}, got {other:?}"),
                }
            }
            seen
        }

        async fn close_of(socket: &mut Socket) -> (CloseCode, String) {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(Some(frame)))) => {
                        return (frame.code, frame.reason.to_string());
                    }
                    Some(Ok(Message::Binary(_))) => {}
                    other => panic!("expected a close frame, got {other:?}"),
                }
            }
        }

        #[tokio::test]
        async fn keyboard_resize_and_exit_cross_the_socket() {
            let fx = fixture();
            let address = serve(fx.app.clone()).await;
            let mut socket = open(
                &address,
                "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws?cols=5000&rows=30",
            )
            .await;

            read_until(&mut socket, "hello from web").await;
            socket.send(Message::binary(&b"ls\r"[..])).await.unwrap();
            read_until(&mut socket, "ls\r").await;
            socket
                .send(Message::text(r#"{"type":"resize","cols":120,"rows":40}"#))
                .await
                .unwrap();
            read_until(&mut socket, "size 120x40").await;
            socket.send(Message::binary(&b"exit"[..])).await.unwrap();
            assert_eq!(
                close_of(&mut socket).await,
                (CloseCode::Normal, "exit 3".to_owned())
            );

            let attached = fx.console.attached.lock().unwrap().clone();
            assert_eq!(
                attached,
                [(
                    test_uuid("web"),
                    crate::TerminalSize {
                        cols: 1000,
                        rows: 30
                    },
                    false
                )]
            );
        }

        #[tokio::test]
        async fn an_open_terminal_closes_when_the_share_is_removed() {
            // Alice reads the VM `db` through a share (SPEC 17.6).
            let fx = fixture();
            let address = serve(fx.app.clone()).await;
            let mut socket = open(
                &address,
                "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws?start=1",
            )
            .await;
            read_until(&mut socket, "hello from db").await;

            fx.store
                .data
                .lock()
                .unwrap()
                .shares
                .remove(&test_uuid("db"));
            assert_eq!(
                close_of(&mut socket).await,
                (CloseCode::Policy, "access ended".to_owned())
            );
        }

        #[tokio::test]
        async fn an_open_terminal_closes_when_the_session_ends() {
            let fx = fixture();
            let address = serve(fx.app.clone()).await;
            let mut socket = open(
                &address,
                "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws",
            )
            .await;
            read_until(&mut socket, "hello from web").await;

            *fx.auth.0.lock().unwrap() = None;
            assert_eq!(
                close_of(&mut socket).await,
                (CloseCode::Policy, "access ended".to_owned())
            );
        }

        #[tokio::test]
        async fn a_stopped_vm_starts_only_when_the_page_asks() {
            // Alice holds a share on the stopped VM `db`.
            let fx = fixture();
            let address = serve(fx.app.clone()).await;

            let mut socket = open(
                &address,
                "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws",
            )
            .await;
            assert_eq!(
                close_of(&mut socket).await,
                (
                    CloseCode::Library(super::super::CLOSE_NOT_RUNNING),
                    "the VM is not running".to_owned()
                )
            );

            let mut socket = open(
                &address,
                "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws?start=1",
            )
            .await;
            read_until(&mut socket, "hello from db").await;
            let starts: Vec<bool> = fx
                .console
                .attached
                .lock()
                .unwrap()
                .iter()
                .map(|(_, _, start)| *start)
                .collect();
            assert_eq!(starts, [false, true]);
        }
    }
}
