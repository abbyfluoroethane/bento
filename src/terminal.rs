//! The web terminal: a WebSocket joined to a shell in a VM.
//!
//! Binary frames are keystrokes and screen output. Text frames are JSON, for
//! now only `{"type": "resize", "cols": 80, "rows": 24}`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::api::{App, Error};
use crate::error::refuse;
use crate::ssh::guest::{End, Input, Output, Pty, Session, Start};
use crate::types::{self, Access, User, Vm, VmId};

/// Close codes the page knows (web/src/lib/terminal-state.ts).
const ENDED: u16 = 1000;
const ACCESS_ENDED: u16 = 1008;
const FAILED: u16 = 1011;
const NOT_RUNNING: u16 = 4409;

const RECHECK_EVERY: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
pub struct Size {
    #[serde(default)]
    cols: u32,
    #[serde(default)]
    rows: u32,
    /// `1` starts a VM that is off.
    start: Option<String>,
}

pub async fn open(
    State(app): State<Arc<App>>,
    user: User,
    id: VmId,
    Query(size): Query<Size>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, Error> {
    // Browsers let any site open a WebSocket with our cookies.
    let own = format!("https://{}", app.config.base_domain);
    if headers.get(header::ORIGIN).is_none_or(|origin| origin.as_bytes() != own.as_bytes()) {
        return Err(refuse(403, "the terminal only opens from the dashboard").into());
    }
    let (vm, _) = app.store.authorize(user.id, id, Access::Connect)?;
    let upgrade = upgrade.max_message_size(1 << 20);
    Ok(upgrade.on_upgrade(move |socket| run(app, user, vm, size, headers, socket)).into_response())
}

fn cells(cols: u32, rows: u32) -> (u32, u32) {
    let or = |value: u32, default| if value == 0 { default } else { value.min(1000) };
    (or(cols, 80), or(rows, 24))
}

async fn run(app: Arc<App>, user: User, vm: Vm, size: Size, headers: HeaderMap, socket: WebSocket) {
    let (mut to_page, mut from_page) = socket.split();
    let id = vm.uuid;
    tracing::info!(user = %user.name, vm = %vm.name, "web terminal opened");
    let (typed, input) = mpsc::channel(64);
    let (output, mut screen) = mpsc::channel(64);

    let read_page = async {
        while let Some(Ok(message)) = from_page.next().await {
            let input = match message {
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
        loop {
            tokio::time::sleep(RECHECK_EVERY).await;
            let still = app
                .auth
                .user(&headers)
                .and_then(|user| app.store.authorize(user.id, id, Access::Connect));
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
            while let Some(Output::Out(data) | Output::Err(data)) = screen.recv().await {
                if to_page.send(Message::Binary(data)).await.is_err() {
                    return;
                }
            }
        };
        let attach = app.guests.attach(vm, user.id, session, app.vms.wake(id));
        match tokio::join!(attach, show).0 {
            Ok(End::Exited(code)) => (ENDED, format!("exit {code}")),
            Ok(End::Interrupted | End::Left) => (ENDED, String::new()),
            Err(error) => (FAILED, format!("{error:#}")),
        }
    };
    let (code, mut reason) = tokio::select! {
        ended = session => ended,
        () = read_page => return,
        () = access_ends => (ACCESS_ENDED, "access ended".to_owned()),
    };
    // A close frame holds at most 123 bytes of reason.
    reason.truncate(reason.floor_char_boundary(123));
    let _ = to_page.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u32, rows: u32 },
}
