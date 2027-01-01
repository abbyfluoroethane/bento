//! The web terminal: a WebSocket joined to a shell in a VM.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::api::{App, Error};
use crate::error::refuse;
use crate::ssh::guest::{End, Input, Output, Pty, Session, Start};
use crate::types::{self, Access, User, Vm, VmId};

const ENDED: u16 = 1000;
const ACCESS_ENDED: u16 = 1008;
const FAILED: u16 = 1011;
const NOT_RUNNING: u16 = 4409;
const RECHECK_EVERY: Duration = Duration::from_secs(30);
const MAX_COALESCE: usize = 64 << 10;

#[derive(Deserialize)]
pub struct Size {
    #[serde(default)]
    cols: u32,
    #[serde(default)]
    rows: u32,
    start: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u32, rows: u32 },
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<HeaderValue> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .map(str::trim)
        .find(|p| p.starts_with("bento_session="))
        .and_then(|p| HeaderValue::from_str(p).ok())
}

fn cells(cols: u32, rows: u32) -> (u32, u32) {
    let clamp = |v: u32, def| if v == 0 { def } else { v.min(1000) };
    (clamp(cols, 80), clamp(rows, 24))
}

pub async fn open(
    State(app): State<Arc<App>>,
    user: User,
    id: VmId,
    Query(size): Query<Size>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, Error> {
    let own = format!("https://{}", app.config.base_domain);
    if headers.get(header::ORIGIN).is_none_or(|o| o.as_bytes() != own.as_bytes()) {
        return Err(refuse(403, "the terminal only opens from the dashboard").into());
    }
    let (vm, _) = app.store.authorize(user.id, id, Access::Connect)?;
    let cookie = extract_session_cookie(&headers);
    Ok(upgrade
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| run(app, user, vm, size, cookie, socket))
        .into_response())
}

async fn run(
    app: Arc<App>,
    user: User,
    vm: Vm,
    size: Size,
    session_cookie: Option<HeaderValue>,
    socket: WebSocket,
) {
    let (mut to_page, mut from_page) = socket.split();
    let id = vm.uuid;
    tracing::info!(user = %user.name, vm = %vm.name, "web terminal opened");
    let (typed, input) = mpsc::channel(64);
    let (output, mut screen) = mpsc::channel(64);

    let read_page = async {
        while let Some(Ok(msg)) = from_page.next().await {
            let input = match msg {
                Message::Binary(data) => Input::Data(data),
                Message::Text(text) => match serde_json::from_str(&text) {
                    Ok(Control::Resize { cols, rows }) => {
                        let (cols, rows) = cells(cols, rows);
                        Input::Resize { cols, rows }
                    }
                    Err(_) => continue,
                },
                Message::Close(_) => return,
                _ => continue,
            };
            if typed.send(input).await.is_err() {
                return;
            }
        }
    };
    let access_ends = async {
        let mut auth_headers = HeaderMap::new();
        if let Some(cookie) = session_cookie {
            auth_headers.insert(header::COOKIE, cookie);
        }
        loop {
            tokio::time::sleep(RECHECK_EVERY).await;
            let still = app
                .auth
                .user(&auth_headers)
                .and_then(|u| app.store.authorize(u.id, id, Access::Connect));
            if still.is_err() {
                return;
            }
        }
    };
    let session = async {
        if vm.state == types::State::Stopped && size.start.as_deref() != Some("1") {
            return (NOT_RUNNING, "the VM is not running".to_owned());
        }
        let (cols, rows) = cells(size.cols, size.rows);
        let pty = Some(Pty { term: "xterm-256color".into(), cols, rows });
        let session = Session { pty, start: Start::Shell, input, output };
        let show = async {
            let mut buf = BytesMut::new();
            while let Some(Output::Out(first) | Output::Err(first)) = screen.recv().await {
                let frame = match screen.try_recv() {
                    Err(_) => first,
                    Ok(Output::Out(second) | Output::Err(second)) => {
                        buf.clear();
                        buf.reserve(first.len() + second.len());
                        buf.extend_from_slice(&first);
                        buf.extend_from_slice(&second);
                        while buf.len() < MAX_COALESCE {
                            match screen.try_recv() {
                                Ok(Output::Out(more) | Output::Err(more)) => {
                                    buf.extend_from_slice(&more)
                                }
                                Err(_) => break,
                            }
                        }
                        buf.split().freeze()
                    }
                };
                if to_page.send(Message::Binary(frame)).await.is_err() {
                    return;
                }
            }
        };
        let attach = app.guests.attach(vm, user.id, session, app.vms.wake(id));
        match tokio::join!(attach, show).0 {
            Ok(End::Exited(code)) => (ENDED, format!("exit {code}")),
            Ok(End::Interrupted | End::Left) => (ENDED, String::new()),
            Err(err) => (FAILED, format!("{err:#}")),
        }
    };
    let (code, mut reason) = tokio::select! {
        ended = session => ended,
        () = read_page => return,
        () = access_ends => (ACCESS_ENDED, "access ended".to_owned()),
    };
    reason.truncate(reason.floor_char_boundary(123));
    let _ = to_page.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}
