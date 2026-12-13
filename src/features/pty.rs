//! `/api/experimental/…terminal` — persistent shell PTYs for Rune's Terminal
//! panel.
//!
//! Shapes come from `vendor/opencode/packages/schema/src/{pty,persistent-pty,
//! pty-ticket}.ts` and the attach frames from
//! `vendor/opencode/packages/server/src/handlers/persistent-pty.ts`. Each PTY
//! owns a reader thread: output is fed to a `vt100` screen (snapshots), kept in
//! a bounded replay buffer (attach `cursor`), and broadcast to every attached
//! WebSocket. PTY state lives here rather than in the core `Store`; the routes
//! only translate the protocol.
//!
//! Minimum supported surface: list/create per session, get/update/snapshot/
//! delete per terminal, single-use connect tickets, the attach WebSocket
//! (`attached`, `replay_complete`, raw output, `resized`, `exited`), the
//! session-level `/read`, `shutdown` and `handoff` (null: no migration), and
//! shell titles from OSC 0/2. Output replay defaults to 2 MiB (raise with
//! `ANTEX_PTY_REPLAY_BYTES`, max 64 MiB); older clients restore from the
//! snapshot checkpoint.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        Path, Query,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use futures::SinkExt as _;
use portable_pty::{
    Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::Store;

/// Header that guards ticket creation (`protocol/groups/pty.ts`).
pub const PTY_CONNECT_TOKEN_HEADER: &str = "x-opencode-ticket";
pub const PTY_CONNECT_TOKEN_HEADER_VALUE: &str = "1";

/// Query field carrying the single-use ticket on the WebSocket upgrade.
const PTY_CONNECT_TICKET_QUERY: &str = "ticket";

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
/// `vt100` allocates one 32-byte cell per row×col. A malicious resize of
/// 65535×65535 would ask for ~137 GB and abort the whole shim, so the wire
/// boundary is capped before the parser sees it.
const MAX_COLS: u16 = 1000;
const MAX_ROWS: u16 = 500;

fn checked_size(cols: u16, rows: u16) -> Result<(u16, u16), String> {
    if cols == 0 || rows == 0 {
        return Err("terminal size must be positive".to_string());
    }
    if cols > MAX_COLS || rows > MAX_ROWS {
        return Err(format!(
            "terminal size {cols}x{rows} exceeds the {MAX_COLS}x{MAX_ROWS} limit"
        ));
    }
    Ok((cols, rows))
}
const TICKET_TTL: Duration = Duration::from_secs(60);
/// Replay history kept per terminal. Once output is dropped, `output.head`
/// moves forward and clients restore from the snapshot checkpoint instead.
/// Default 2 MiB; `ANTEX_PTY_REPLAY_BYTES` can raise it to 64 MiB.
fn replay_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("ANTEX_PTY_REPLAY_BYTES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map(|value| value.clamp(64 << 10, 64 << 20))
            .unwrap_or(2 << 20)
    })
}
const BROADCAST_CAPACITY: usize = 256;

pub fn routes(router: Router<Store>) -> Router<Store> {
    router
        .route(
            "/api/experimental/session/{sessionID}/terminal",
            get(list).post(create),
        )
        .route(
            "/api/experimental/session/{sessionID}/terminal/read",
            get(read_terminal),
        )
        .route(
            "/api/experimental/persistent-pty/shutdown",
            post(shutdown_all),
        )
        .route(
            "/api/experimental/persistent-pty/handoff",
            post(handoff),
        )
        .route(
            "/api/experimental/persistent-pty/{ptyID}",
            get(get_one).put(update).delete(remove),
        )
        .route(
            "/api/experimental/persistent-pty/{ptyID}/snapshot",
            get(snapshot),
        )
        .route(
            "/api/experimental/persistent-pty/{ptyID}/connect-token",
            post(connect_token),
        )
        .route(
            "/api/experimental/persistent-pty/{ptyID}/connect",
            get(connect),
        )
}

/// One terminal's process-wide state. `master`/`writer` are the handles used
/// by routes; the reader thread owns the `Child` and waits for it.
static STORE: OnceLock<crate::Store> = OnceLock::new();

/// The shim installs its Store once so PTY lifecycle events can reach the same
/// SSE feed the clients already watch. Tests that exercise PTY routes directly
/// leave it unset and simply publish no events.
pub fn bind_store(store: crate::Store) {
    let _ = STORE.set(store);
}

fn event_store() -> Option<&'static crate::Store> {
    STORE.get()
}

fn publish_terminal(name: &str, session_id: &str, terminal: Value) {
    if let Some(store) = event_store() {
        store.publish_durable(
            name,
            json!({ "sessionID": session_id, "terminal": terminal }),
            session_id,
        );
    }
}

fn publish_removed(session_id: &str, terminal_id: &str) {
    if let Some(store) = event_store() {
        store.publish_durable(
            "persistent-pty.removed",
            json!({ "sessionID": session_id, "ptyID": terminal_id }),
            session_id,
        );
    }
}

struct Pty {
    id: String,
    session_id: String,
    command: String,
    args: Vec<String>,
    cwd: String,
    pid: u32,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    state: Mutex<PtyState>,
    /// Attachment id that may write/resize. `None` means nobody owns it yet.
    controller: Mutex<Option<String>>,
    tx: broadcast::Sender<PtyEvent>,
}

struct PtyState {
    parser: vt100::Parser,
    /// `(cols, rows)`.
    size: (u16, u16),
    /// What the pane shows: `user_title` when set, otherwise `shell_title`.
    title: String,
    /// The title the shell advertised via OSC 0/2.
    shell_title: String,
    user_title: Option<String>,
    /// Bytes held between reads while an OSC title is still incomplete.
    osc: Vec<u8>,
    running: bool,
    exit_code: Option<u32>,
    /// Replay bytes from absolute offset `head` through `tail`.
    output: Vec<u8>,
    head: u64,
    tail: u64,
    generation: u64,
}

#[derive(Clone)]
enum PtyEvent {
    Output(Arc<[u8]>),
    Resized {
        cols: u16,
        rows: u16,
        checkpoint: Arc<[u8]>,
        generation: u64,
    },
    Exited {
        exit_code: Option<u32>,
    },
    ControllerChanged {
        attachment_id: Option<String>,
    },
}

struct Ticket {
    pty_id: String,
    expires_at: Instant,
}

fn registry() -> &'static Mutex<HashMap<String, Arc<Pty>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Pty>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tickets() -> &'static Mutex<HashMap<String, Ticket>> {
    static TICKETS: OnceLock<Mutex<HashMap<String, Ticket>>> = OnceLock::new();
    TICKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "message": message.into(), "type": "rpc.error" })),
    )
        .into_response()
}

fn nz(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value.max(1)).expect("max(1) is non-zero")
}

fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "cmd.exe".to_string()
            } else {
                "/bin/sh".to_string()
            }
        })
}

fn new_id() -> String {
    format!("pty_{}", crate::random_hex(12))
}

fn find(id: &str) -> Option<Arc<Pty>> {
    lock(registry()).get(id).cloned()
}

#[derive(Deserialize)]
struct SizeInput {
    cols: u16,
    rows: u16,
}

#[derive(Deserialize)]
struct CreateInput {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    size: Option<SizeInput>,
}

#[derive(Deserialize)]
struct UpdateInput {
    #[serde(default)]
    size: Option<SizeInput>,
    /// Absent means “leave the title alone”; `null` clears the user title.
    #[serde(default, deserialize_with = "present")]
    title: Option<Option<String>>,
    #[serde(default, rename = "attachmentID", alias = "attachment_id")]
    attachment_id: Option<String>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl Pty {
    fn info_json(&self, state: &PtyState) -> Value {
        let mut info = json!({
            "id": self.id,
            "title": state.title.clone(),
            "command": self.command.clone(),
            "args": self.args.clone(),
            "cwd": self.cwd.clone(),
            "status": if state.running { "running" } else { "exited" },
            "pid": self.pid,
            "sessionID": self.session_id.clone(),
            "userTitle": state.user_title.clone(),
            "foregroundProcess": Value::Null,
            "size": { "cols": state.size.0, "rows": state.size.1 },
            "output": { "head": state.head, "tail": state.tail },
        });
        if let Some(code) = state.exit_code {
            info["exitCode"] = json!(code);
        }
        info
    }
}

async fn list(Path(session_id): Path<String>) -> Response {
    let terminals: Vec<Value> = lock(registry())
        .values()
        .filter(|pty| pty.session_id == session_id)
        .map(|pty| pty.info_json(&lock(&pty.state)))
        .collect();
    Json(json!({ "data": terminals })).into_response()
}

async fn create(Path(session_id): Path<String>, Json(input): Json<CreateInput>) -> Response {
    let event_session = session_id.clone();
    match spawn_terminal(session_id, input) {
        Ok(pty) => {
            let info = pty.info_json(&lock(&pty.state));
            lock(registry()).insert(pty.id.clone(), Arc::clone(&pty));
            publish_terminal("persistent-pty.added", &event_session, info.clone());
            Json(json!({ "data": info })).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}

async fn get_one(Path(pty_id): Path<String>) -> Response {
    match find(&pty_id) {
        Some(pty) => Json(json!({ "data": pty.info_json(&lock(&pty.state)) })).into_response(),
        None => not_found(&pty_id),
    }
}

#[derive(Deserialize)]
struct ReadQuery {
    #[serde(default)]
    lines: Option<usize>,
}

/// `GET /api/experimental/session/{id}/terminal/read` — the session's most
/// recently controlled terminal, without attaching or changing selection.
async fn read_terminal(
    Path(session_id): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Response {
    let terminal = lock(registry())
        .values()
        .filter(|pty| pty.session_id == session_id)
        .max_by_key(|pty| lock(&pty.state).tail)
        .cloned();
    let Some(pty) = terminal else {
        return Json(json!({ "data": null })).into_response();
    };
    let state = lock(&pty.state);
    let mut text = state.parser.screen().contents();
    if let Some(lines) = query.lines.filter(|lines| *lines > 0) {
        let lines = lines.min(65535);
        let kept: Vec<&str> = text.lines().rev().take(lines).collect();
        text = kept.into_iter().rev().collect::<Vec<_>>().join("\n");
    }
    let (row, col) = state.parser.screen().cursor_position();
    Json(json!({
        "data": {
            "ptyID": pty.id,
            "title": state.title,
            "cwd": pty.cwd,
            "foregroundProcess": Value::Null,
            "screen": {
                "text": text,
                "cols": state.size.0,
                "rows": state.size.1,
                "cursor": { "x": col, "y": row },
            }
        }
    }))
    .into_response()
}

/// `POST /api/experimental/persistent-pty/shutdown` — close every terminal.
/// `portable-pty`'s killer only sends SIGHUP on Unix, which a shell can trap.
/// Escalate to the process group so DELETE/shutdown really end the terminal.
fn terminate(pty: &Pty) {
    let _ = lock(&pty.killer).kill();
    if pty.pid == 0 {
        return;
    }
    let group = format!("-{}", pty.pid);
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &group])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &group])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Drop every terminal belonging to a session. `session_delete` calls this for
/// both the client id and the archive id; without it a deleted session leaves
/// shells and reader threads running.
pub fn remove_session(session_id: &str) {
    let terminals: Vec<Arc<Pty>> = {
        let mut registry = lock(registry());
        let ids: Vec<String> = registry
            .iter()
            .filter(|(_, pty)| pty.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter().filter_map(|id| registry.remove(&id)).collect()
    };
    for pty in terminals {
        terminate(&pty);
        let mut state = lock(&pty.state);
        state.running = false;
        let _ = pty.tx.send(PtyEvent::Exited { exit_code: None });
        drop(state);
        publish_removed(&pty.session_id, &pty.id);
    }
}

async fn shutdown_all() -> Response {
    let terminals: Vec<Arc<Pty>> = lock(registry()).drain().map(|(_, pty)| pty).collect();
    for pty in terminals {
        terminate(&pty);
        let mut state = lock(&pty.state);
        state.running = false;
        let _ = pty.tx.send(PtyEvent::Exited { exit_code: None });
        drop(state);
        publish_removed(&pty.session_id, &pty.id);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/experimental/persistent-pty/handoff` — antex does not migrate a
/// live PTY to another instance; a null handoff is the honest answer.
async fn handoff() -> Json<Value> {
    Json(json!({ "handoff": null }))
}

async fn update(Path(pty_id): Path<String>, Json(input): Json<UpdateInput>) -> Response {
    let Some(pty) = find(&pty_id) else {
        return not_found(&pty_id);
    };
    if let Some(size) = input.size {
        // Only the current controller may resize. Rune sends attachment_id on
        // update; a request without one is allowed only while nobody owns it.
        let owner = lock(&pty.controller).clone();
        if let Some(owner) = owner
            && input.attachment_id.as_deref() != Some(owner.as_str())
        {
            return error(StatusCode::CONFLICT, "terminal is controlled by another attachment");
        }
        if let Err(message) = set_size(&pty, size.cols, size.rows) {
            return error(StatusCode::BAD_REQUEST, message);
        }
    }
    match input.title {
        Some(Some(title)) => {
            let mut state = lock(&pty.state);
            state.title = title.clone();
            state.user_title = Some(title);
        }
        Some(None) => {
            let mut state = lock(&pty.state);
            state.user_title = None;
            state.title = state.shell_title.clone();
        }
        None => {}
    }
    let info = pty.info_json(&lock(&pty.state));
    publish_terminal("persistent-pty.updated", &pty.session_id, info.clone());
    Json(json!({ "data": info })).into_response()
}

async fn snapshot(Path(pty_id): Path<String>) -> Response {
    let Some(pty) = find(&pty_id) else {
        return not_found(&pty_id);
    };
    let state = lock(&pty.state);
    let info = pty.info_json(&state);
    let text = state.parser.screen().contents();
    let checkpoint = state
        .parser
        .screen()
        .contents_formatted()
        .into_bytes();
    let (row, col) = state.parser.screen().cursor_position();
    Json(json!({
        "data": {
            "info": info,
            "text": text,
            "checkpoint": base64::engine::general_purpose::STANDARD.encode(checkpoint),
            "cursor": { "x": col, "y": row },
        }
    }))
    .into_response()
}

async fn remove(Path(pty_id): Path<String>) -> Response {
    let Some(pty) = lock(registry()).remove(&pty_id) else {
        return not_found(&pty_id);
    };
    terminate(&pty);
    {
        let mut state = lock(&pty.state);
        state.running = false;
        let _ = pty.tx.send(PtyEvent::Exited { exit_code: None });
    }
    publish_removed(&pty.session_id, &pty.id);
    StatusCode::NO_CONTENT.into_response()
}

async fn connect_token(Path(pty_id): Path<String>, headers: HeaderMap) -> Response {
    if headers
        .get(PTY_CONNECT_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        != Some(PTY_CONNECT_TOKEN_HEADER_VALUE)
    {
        return error(
            StatusCode::FORBIDDEN,
            "Invalid persistent PTY connect token request",
        );
    }
    if find(&pty_id).is_none() {
        return not_found(&pty_id);
    }
    let ticket = crate::random_hex(32);
    lock(tickets()).insert(
        ticket.clone(),
        Ticket {
            pty_id,
            expires_at: Instant::now() + TICKET_TTL,
        },
    );
    Json(json!({
        "data": {
            "ticket": ticket,
            "expires_in": TICKET_TTL.as_secs(),
        }
    }))
    .into_response()
}

fn consume_ticket(ticket: &str, pty_id: &str) -> bool {
    let Some(entry) = lock(tickets()).remove(ticket) else {
        return false;
    };
    entry.pty_id == pty_id && entry.expires_at > Instant::now()
}

/// The parsed query for one attach. `role=controller` is the default.
struct AttachOptions {
    attachment_id: String,
    role: &'static str,
    input_protocol: bool,
    cursor: u64,
    takeover: bool,
}

async fn connect(
    Path(pty_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(pty) = find(&pty_id) else {
        return not_found(&pty_id);
    };
    let Some(ticket) = params.get(PTY_CONNECT_TICKET_QUERY) else {
        return error(StatusCode::FORBIDDEN, "PTY ticket required");
    };
    if !consume_ticket(ticket, &pty_id) {
        return error(StatusCode::FORBIDDEN, "Invalid or expired PTY ticket");
    }
    let cursor = match params.get("cursor") {
        None => 0,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if value >= 0 => value as u64,
            _ => return error(StatusCode::BAD_REQUEST, "cursor must be a non-negative integer"),
        },
    };
    let options = AttachOptions {
        attachment_id: params
            .get("attachment_id")
            .filter(|id| !id.is_empty())
            .cloned()
            .unwrap_or_else(new_id),
        role: if params.get("role").map(String::as_str) == Some("observer") {
            "observer"
        } else {
            "controller"
        },
        input_protocol: params.get("input_protocol").map(String::as_str) == Some("1"),
        cursor,
        takeover: params.get("takeover").map(String::as_str) == Some("true"),
    };
    ws.on_upgrade(move |socket| attached(socket, pty, options))
}

async fn attached(
    socket: WebSocket,
    pty: Arc<Pty>,
    options: AttachOptions,
) {
    use futures::{SinkExt, StreamExt};

    let framed = options.input_protocol;
    let role = if options.role == "observer" {
        "observer"
    } else {
        let mut owner = lock(&pty.controller);
        if options.takeover || owner.is_none() {
            *owner = Some(options.attachment_id.clone());
            "controller"
        } else if owner.as_deref() == Some(options.attachment_id.as_str()) {
            "controller"
        } else {
            "observer"
        }
    };
    if role == "controller" {
        let _ = pty.tx.send(PtyEvent::ControllerChanged {
            attachment_id: Some(options.attachment_id.clone()),
        });
    }
    let mut is_controller = role == "controller";
    let _attachment = AttachmentGuard {
        pty: Arc::clone(&pty),
        attachment_id: options.attachment_id.clone(),
    };
    let (mut sender, mut receiver) = socket.split();

    // Subscribe and take the replay slice under the same lock the reader uses
    // to append+broadcast, so no byte is both replayed and delivered live.
    let (mut events, info, generation, requested, available, end, replay, truncated) = {
        let state = lock(&pty.state);
        let events = pty.tx.subscribe();
        let end = state.tail;
        let available = state.head;
        let start = options.cursor.clamp(available, end);
        let offset = (start - available) as usize;
        let replay = state.output.get(offset..).map(<[u8]>::to_vec).unwrap_or_default();
        (
            events,
            pty.info_json(&state),
            state.generation,
            options.cursor,
            available,
            end,
            replay,
            options.cursor < available,
        )
    };

    let attached = json!({
        "type": "attached",
        "attachmentID": options.attachment_id,
        "inputProtocol": u8::from(framed),
        "info": info,
        "role": role,
        "generation": generation,
        "replay": {
            "requestedOffset": requested,
            "availableOffset": available,
            "endOffset": end,
            "truncated": truncated,
        },
    });
    if send_text(&mut sender, &attached).await.is_err() {
        return;
    }
    if !replay.is_empty()
        && sender
            .send(Message::Binary(Bytes::from(replay)))
            .await
            .is_err()
    {
        return;
    }
    if send_text(
        &mut sender,
        &json!({ "type": "replay_complete", "endOffset": end }),
    )
    .await
    .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(PtyEvent::Output(data)) => {
                    if sender.send(Message::Binary(Bytes::from(data.to_vec()))).await.is_err() {
                        return;
                    }
                }
                Ok(PtyEvent::Resized { cols, rows, checkpoint, generation }) => {
                    let frame = json!({
                        "type": "resized",
                        "cols": cols,
                        "rows": rows,
                        "generation": generation,
                        "checkpoint": base64::engine::general_purpose::STANDARD.encode(&checkpoint[..]),
                    });
                    if send_text(&mut sender, &frame).await.is_err() {
                        return;
                    }
                }
                Ok(PtyEvent::ControllerChanged { attachment_id }) => {
                    is_controller = attachment_id.as_deref() == Some(options.attachment_id.as_str());
                    let frame = json!({ "type": "controller_changed", "attachmentID": attachment_id });
                    if send_text(&mut sender, &frame).await.is_err() {
                        return;
                    }
                }
                Ok(PtyEvent::Exited { exit_code }) => {
                    let frame = json!({ "type": "exited", "exitCode": exit_code });
                    let _ = send_text(&mut sender, &frame).await;
                    let _ = sender.send(Message::Close(None)).await;
                    return;
                }
                // A slow reader missed frames. Repaint from the live screen so
                // the client's grid returns to the server's state.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let frame = {
                        let state = lock(&pty.state);
                        resized_json(&state)
                    };
                    if send_text(&mut sender, &frame).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let _ = sender.send(Message::Close(None)).await;
                    return;
                }
            },
            message = receiver.next() => match message {
                Some(Ok(Message::Binary(data))) => ingest_binary(&pty, !is_controller, framed, &data),
                Some(Ok(Message::Text(text))) => ingest_text(&pty, !is_controller, framed, &text),
                Some(Ok(Message::Ping(data))) => {
                    if sender.send(Message::Pong(data)).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | None => return,
                Some(Ok(_)) => {}
                Some(Err(_)) => return,
            },
        }
    }
}

/// Releases the controller slot when the socket closes, so the next attach can
/// take over instead of finding a dead owner forever.
struct AttachmentGuard {
    pty: Arc<Pty>,
    attachment_id: String,
}

impl Drop for AttachmentGuard {
    fn drop(&mut self) {
        let mut owner = lock(&self.pty.controller);
        if owner.as_deref() == Some(self.attachment_id.as_str()) {
            *owner = None;
            let _ = self.pty.tx.send(PtyEvent::ControllerChanged {
                attachment_id: None,
            });
        }
    }
}

async fn send_text(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    value: &Value,
) -> Result<(), axum::Error> {
    sender.send(Message::Text(value.to_string().into())).await
}

/// The `resized` frame, used both for real resizes and to repaint a lagged
/// attachment. Rune resets its grid before feeding the checkpoint.
fn resized_json(state: &PtyState) -> Value {
    let checkpoint = state.parser.screen().contents_formatted();
    json!({
        "type": "resized",
        "cols": state.size.0,
        "rows": state.size.1,
        "generation": state.generation,
        "checkpoint": base64::engine::general_purpose::STANDARD.encode(checkpoint),
    })
}

fn ingest_binary(pty: &Pty, observer: bool, framed: bool, data: &[u8]) {
    if !framed {
        if !observer {
            let _ = write_input(pty, data);
        }
        return;
    }
    // Rune's framed input: [type u8][cols u16 BE][rows u16 BE][payload…],
    // type 0 = control/resize, type 1 = input (+ resize).
    if observer || data.len() < 5 {
        return;
    }
    let kind = data[0];
    let cols = u16::from_be_bytes([data[1], data[2]]);
    let rows = u16::from_be_bytes([data[3], data[4]]);
    if (kind != 0 && kind != 1) || cols == 0 || rows == 0 {
        return;
    }
    if let Err(message) = set_size(pty, cols, rows) {
        crate::log_line(&format!("pty {}: resize failed: {message}", pty.id));
        return;
    }
    if kind == 1 {
        let _ = write_input(pty, &data[5..]);
    }
}

/// Text fallback for clients that frame input as JSON. Rune itself sends the
/// binary frame above.
fn ingest_text(pty: &Pty, observer: bool, framed: bool, text: &str) {
    if !framed {
        if !observer {
            let _ = write_input(pty, text.as_bytes());
        }
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let size = (
        value.get("cols").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()),
        value.get("rows").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()),
    );
    match value.get("type").and_then(Value::as_str) {
        Some("resize" | "control") => {
            if let (Some(cols), Some(rows)) = size
                && !observer
                && let Err(message) = set_size(pty, cols, rows)
            {
                crate::log_line(&format!("pty {}: resize failed: {message}", pty.id));
            }
        }
        Some("input") => {
            if observer {
                return;
            }
            if let (Some(cols), Some(rows)) = size
                && let Err(message) = set_size(pty, cols, rows)
            {
                crate::log_line(&format!("pty {}: resize failed: {message}", pty.id));
                return;
            }
            if let Some(encoded) = value.get("data_base64").and_then(Value::as_str) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                    let _ = write_input(pty, &bytes);
                }
            } else if let Some(data) = value.get("data").and_then(Value::as_str) {
                let _ = write_input(pty, data.as_bytes());
            }
        }
        _ => {}
    }
}

fn write_input(pty: &Pty, data: &[u8]) -> std::io::Result<()> {
    let mut writer = lock(&pty.writer);
    writer.write_all(data)?;
    writer.flush()
}

fn set_size(pty: &Pty, cols: u16, rows: u16) -> Result<(), String> {
    let (cols, rows) = checked_size(cols, rows)?;
    if lock(&pty.state).size == (cols, rows) {
        return Ok(());
    }
    lock(&pty.master)
        .resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| err.to_string())?;
    let mut state = lock(&pty.state);
    state.parser.set_size(nz(rows), nz(cols));
    state.size = (cols, rows);
    state.generation += 1;
    let checkpoint = Arc::<[u8]>::from(state.parser.screen().contents_formatted().into_bytes());
    let _ = pty.tx.send(PtyEvent::Resized {
        cols,
        rows,
        checkpoint,
        generation: state.generation,
    });
    Ok(())
}

fn spawn_terminal(session_id: String, input: CreateInput) -> Result<Arc<Pty>, String> {
    let size = input.size.unwrap_or(SizeInput {
        cols: DEFAULT_COLS,
        rows: DEFAULT_ROWS,
    });
    let (cols, rows) = checked_size(size.cols, size.rows)?;
    let cwd = input
        .cwd
        .filter(|cwd| !cwd.trim().is_empty())
        .unwrap_or_else(crate::default_directory);
    if !FsPath::new(&cwd).is_dir() {
        return Err(format!("cwd is not a directory: {cwd}"));
    }
    let default_program = input.command.is_none() && input.args.is_empty();
    let command = input
        .command
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(default_shell);
    let mut builder = if default_program {
        // A bare default shell (the platform's login-shell behavior).
        CommandBuilder::new_default_prog()
    } else {
        let mut builder = CommandBuilder::new(&command);
        builder.args(&input.args);
        builder
    };
    builder.cwd(&cwd);
    for (key, value) in &input.env {
        builder.env(key, value);
    }

    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| format!("openpty failed: {err}"))?;
    let child = pair
        .slave
        .spawn_command(builder)
        .map_err(|err| format!("spawn failed: {err}"))?;
    drop(pair.slave);
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| format!("pty reader failed: {err}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|err| format!("pty writer failed: {err}"))?;
    let killer = child.clone_killer();
    let pid = child.process_id().unwrap_or(0);
    let title = input
        .title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Terminal".to_string());
    let id = new_id();
    let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);

    let pty = Arc::new(Pty {
        id,
        session_id,
        command,
        args: input.args,
        cwd,
        pid,
        master: Mutex::new(pair.master),
        writer: Mutex::new(writer),
        killer: Mutex::new(killer),
        controller: Mutex::new(None),
        state: Mutex::new(PtyState {
            parser: vt100::Parser::new(nz(rows), nz(cols), 0),
            size: (cols, rows),
            title: title.clone(),
            shell_title: title,
            user_title: None,
            osc: Vec::new(),
            running: true,
            exit_code: None,
            output: Vec::new(),
            head: 0,
            tail: 0,
            generation: 1,
        }),
        tx,
    });

    let reader_pty = Arc::clone(&pty);
    std::thread::Builder::new()
        .name(format!("pty-{}", pty.id))
        .spawn(move || pump(reader_pty, reader, child))
        .map_err(|err| format!("pty thread failed: {err}"))?;
    Ok(pty)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Track OSC 0/2 (`ESC ] 0 ; title BEL` / `ESC ] 2 ; title ST`) across chunk
/// boundaries. A user title wins; clearing it falls back to the shell title.
fn scan_title(state: &mut PtyState, chunk: &[u8]) {
    state.osc.extend_from_slice(chunk);
    if state.osc.len() > 4096 {
        let drop = state.osc.len() - 4096;
        state.osc.drain(..drop);
    }
    loop {
        let start = find_bytes(&state.osc, b"\x1b]0;")
            .into_iter()
            .chain(find_bytes(&state.osc, b"\x1b]2;"))
            .min();
        let Some(start) = start else {
            let keep = state.osc.len().saturating_sub(3);
            state.osc.drain(..keep);
            return;
        };
        if start > 0 {
            state.osc.drain(..start);
        }
        let payload_start = 4;
        let bel = state.osc[payload_start..]
            .iter()
            .position(|byte| *byte == 0x07)
            .map(|position| payload_start + position);
        let st = find_bytes(&state.osc[payload_start..], b"\x1b\\")
            .map(|position| payload_start + position);
        let end = match (bel, st) {
            (Some(bel), Some(st)) => Some(bel.min(st)),
            (Some(bel), None) => Some(bel),
            (None, Some(st)) => Some(st),
            (None, None) => None,
        };
        let Some(end) = end else {
            return;
        };
        let title = String::from_utf8_lossy(&state.osc[payload_start..end])
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
            .trim()
            .to_string();
        let consume = if state.osc.get(end) == Some(&0x07) {
            end + 1
        } else {
            end + 2
        };
        state.osc.drain(..consume);
        if title.is_empty() {
            continue;
        }
        state.shell_title = title.clone();
        if state.user_title.is_none() {
            state.title = title;
        }
    }
}

/// Owns one terminal's output and child. Every chunk updates the screen and
/// replay buffer before it is broadcast; exit is announced only after the
/// reader has drained the PTY, so the last output reaches clients first.
fn pump(pty: Arc<Pty>, mut reader: Box<dyn Read + Send>, mut child: Box<dyn Child + Send + Sync>) {
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = Arc::<[u8]>::from(&buffer[..n]);
                let mut state = lock(&pty.state);
                state.parser.process(&buffer[..n]);
                scan_title(&mut state, &buffer[..n]);
                state.output.extend_from_slice(&buffer[..n]);
                state.tail += n as u64;
                if state.output.len() > replay_limit() {
                    let drop = state.output.len() - replay_limit();
                    state.output.drain(..drop);
                    state.head += drop as u64;
                }
                let _ = pty.tx.send(PtyEvent::Output(chunk));
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let exit_code = child.wait().ok().map(|status| status.exit_code());
    let mut state = lock(&pty.state);
    state.running = false;
    state.exit_code = exit_code;
    let info = pty.info_json(&state);
    let _ = pty.tx.send(PtyEvent::Exited { exit_code });
    drop(state);
    publish_terminal("persistent-pty.updated", &pty.session_id, info);
    let id = pty.id.clone();
    let session = pty.session_id.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        if lock(registry()).remove(&id).is_some() {
            publish_removed(&session, &id);
        }
    });
}

fn not_found(pty_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "message": format!("PTY session not found: {pty_id}"),
            "type": "pty.not_found",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use axum::body::to_bytes;
    use axum::http::HeaderValue;
    use serde_json::Value as JsonValue;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "antex-pty-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    async fn body(response: Response) -> JsonValue {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[test]
    fn terminal_sizes_are_bounded() {
        assert!(checked_size(0, 24).is_err());
        assert!(checked_size(80, 0).is_err());
        assert!(checked_size(MAX_COLS + 1, 24).is_err());
        assert!(checked_size(80, MAX_ROWS + 1).is_err());
        assert_eq!(checked_size(80, 24).unwrap(), (80, 24));
    }

    #[cfg(unix)]
    async fn create_test_pty(
        session: &str,
        command: &str,
        args: Vec<String>,
        cwd: &FsPath,
    ) -> (String, JsonValue) {
        let response = create(
            Path(session.to_string()),
            Json(CreateInput {
                command: Some(command.to_string()),
                args,
                cwd: Some(cwd.to_string_lossy().into_owned()),
                title: Some("test".to_string()),
                env: HashMap::new(),
                size: Some(SizeInput { cols: 80, rows: 24 }),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body(response).await;
        let id = body["data"]["id"].as_str().expect("pty id").to_string();
        (id, body["data"].clone())
    }

    fn cleanup(id: &str) {
        if let Some(pty) = lock(registry()).remove(id) {
            let _ = lock(&pty.killer).kill();
            let mut state = lock(&pty.state);
            state.running = false;
            let _ = pty.tx.send(PtyEvent::Exited { exit_code: None });
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_echoes_written_input_into_the_snapshot() {
        let dir = temp_dir("echo");
        let (id, info) =
            create_test_pty("ses_pty_echo", "/bin/sh", vec!["-i".to_string()], &dir).await;
        assert_eq!(info["status"], "running");
        assert_eq!(info["sessionID"], "ses_pty_echo");
        assert_eq!(info["size"]["cols"], 80);
        assert_eq!(info["userTitle"], JsonValue::Null);

        {
            let pty = find(&id).expect("pty");
            write_input(&pty, b"echo hello\n").expect("write input");
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut text = String::new();
        while Instant::now() < deadline {
            let response = snapshot(Path(id.clone())).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body(response).await;
            text = body["data"]["text"].as_str().unwrap_or("").to_string();
            if text.contains("hello") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(text.contains("hello"), "snapshot missing hello: {text:?}");

        let response = snapshot(Path(id.clone())).await;
        let body = body(response).await;
        assert!(body["data"]["checkpoint"].as_str().is_some_and(|s| !s.is_empty()));
        cleanup(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn framed_input_matches_runes_binary_layout() {
        let dir = temp_dir("framed");
        let (id, _) =
            create_test_pty("ses_pty_framed", "/bin/sh", vec!["-i".to_string()], &dir).await;

        let mut frame = vec![1u8];
        frame.extend_from_slice(&80u16.to_be_bytes());
        frame.extend_from_slice(&24u16.to_be_bytes());
        frame.extend_from_slice(b"echo framed-hello\n");
        {
            let pty = find(&id).expect("pty");
            ingest_binary(&pty, false, true, &frame);
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut text = String::new();
        while Instant::now() < deadline {
            let body = body(snapshot(Path(id.clone())).await).await;
            text = body["data"]["text"].as_str().unwrap_or("").to_string();
            if text.contains("framed-hello") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(text.contains("framed-hello"), "snapshot missing framed-hello: {text:?}");

        cleanup(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_updates_status_and_the_exit_code() {
        let dir = temp_dir("exit");
        let (id, _) = create_test_pty(
            "ses_pty_exit",
            "/bin/sh",
            vec!["-c".to_string(), "exit 7".to_string()],
            &dir,
        )
        .await;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut info = JsonValue::Null;
        while Instant::now() < deadline {
            let body = body(get_one(Path(id.clone())).await).await;
            info = body["data"].clone();
            if info["status"] == "exited" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(info["status"], "exited", "{info:?}");
        assert_eq!(info["exitCode"], 7, "{info:?}");

        cleanup(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_tokens_require_the_header_and_are_single_use() {
        let dir = temp_dir("ticket");
        let (id, _) =
            create_test_pty("ses_pty_ticket", "/bin/sh", vec!["-i".to_string()], &dir).await;

        let missing = connect_token(Path(id.clone()), HeaderMap::new()).await;
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert(
            PTY_CONNECT_TOKEN_HEADER,
            HeaderValue::from_static("0"),
        );
        let wrong = connect_token(Path(id.clone()), headers.clone()).await;
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        headers.insert(
            PTY_CONNECT_TOKEN_HEADER,
            HeaderValue::from_static(PTY_CONNECT_TOKEN_HEADER_VALUE),
        );
        let response = connect_token(Path(id.clone()), headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body(response).await;
        let ticket = body["data"]["ticket"].as_str().expect("ticket").to_string();
        assert_eq!(body["data"]["expires_in"], 60);

        assert!(consume_ticket(&ticket, &id));
        assert!(!consume_ticket(&ticket, &id), "ticket must be single-use");

        cleanup(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_get_update_and_delete_follow_the_protocol() {
        let dir = temp_dir("crud");
        let (id, _) =
            create_test_pty("ses_pty_crud", "/bin/sh", vec!["-i".to_string()], &dir).await;

        let listed = body(list(Path("ses_pty_crud".to_string())).await).await;
        assert!(
            listed["data"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == id)),
            "{listed:?}"
        );

        let got = body(get_one(Path(id.clone())).await).await;
        assert_eq!(got["data"]["id"], id);

        let renamed = body(
            update(
                Path(id.clone()),
                Json(UpdateInput {
                    size: Some(SizeInput { cols: 100, rows: 30 }),
                    title: Some(Some("renamed".to_string())),
                    attachment_id: None,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(renamed["data"]["title"], "renamed");
        assert_eq!(renamed["data"]["userTitle"], "renamed");
        assert_eq!(renamed["data"]["size"]["cols"], 100);
        assert_eq!(renamed["data"]["size"]["rows"], 30);

        let cleared = body(
            update(
                Path(id.clone()),
                Json(UpdateInput {
                    size: None,
                    title: Some(None),
                    attachment_id: None,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(cleared["data"]["title"], "test");
        assert_eq!(cleared["data"]["userTitle"], JsonValue::Null);

        let response = remove(Path(id.clone())).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let missing = get_one(Path(id)).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_terminal_is_a_404() {
        let response = get_one(Path("pty_missing".to_string())).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = snapshot(Path("pty_missing".to_string())).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = remove(Path("pty_missing".to_string())).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    fn empty_state() -> PtyState {
        PtyState {
            parser: vt100::Parser::new(nz(24), nz(80), 0),
            size: (80, 24),
            title: "Terminal".to_string(),
            shell_title: "Terminal".to_string(),
            user_title: None,
            osc: Vec::new(),
            running: true,
            exit_code: None,
            output: Vec::new(),
            head: 0,
            tail: 0,
            generation: 1,
        }
    }

    #[test]
    fn osc_title_survives_a_chunk_boundary_and_respects_user_title() {
        let mut state = empty_state();
        scan_title(&mut state, b"\x1b]2;he");
        scan_title(&mut state, b"llo\x07");
        assert_eq!(state.shell_title, "hello");
        assert_eq!(state.title, "hello");

        state.user_title = Some("renamed".to_string());
        state.title = "renamed".to_string();
        scan_title(&mut state, b"\x1b]0;shell title\x07");
        assert_eq!(state.shell_title, "shell title");
        assert_eq!(state.title, "renamed");
    }

    #[tokio::test]
    async fn read_without_a_terminal_is_null_and_handoff_is_null() {
        let response = read_terminal(
            Path("ses_pty_none".to_string()),
            Query(ReadQuery { lines: Some(10) }),
        )
        .await;
        let body = body(response).await;
        assert!(body["data"].is_null());
        let body = handoff().await.0;
        assert!(body["handoff"].is_null());
    }
}
