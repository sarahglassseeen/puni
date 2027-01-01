//! Single-port TLS HTTP/1.1 REST API + multiplexed WebSocket (`GET /api/v1/ws`) server.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch, OnceCell};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use crate::agent::{admit, unqueue, Admission, TurnInput, TurnRequest};
use crate::commands::{self, Submitted, UserInput};
use crate::config::{APP_VERSION, main_model, model_choices, resolve_model_runtime};
use crate::events::{chat_id_of, local_session_key, LOCAL_SESSION_PREFIX};
use crate::gemini_api::http::{decode, reason, write_reply, Reply, Request};
use crate::plan_mode::{Decision, Proposed};
use crate::sessions;
use crate::state::{AppState, WorkspaceScope};
use crate::workspaces;

use super::auth::{AuthStore, PairError};
use super::ws::{handle_ws_upgrade, live_stream_for, Connections, Ending};

const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 2 * 1024 * 1024;
/// A request to pair: a code and two names. Nobody may send more before it is
/// known that they belong to a paired phone.
const MAX_PAIR_BODY: usize = 8 * 1024;
/// The line that says how long a chunk is.
const MAX_CHUNK_LINE: usize = 100;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an answer may take to be read.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Connections open at the same time that have not shown yet that they belong
/// to a paired phone, in all and from one address.
const STRANGERS: usize = 64;
const STRANGERS_OF_ONE: usize = 16;

/// How long the phone waits for a look at the folders it is shown, and for one
/// into a folder it opens (it gives up by itself after 20 s).
const FOLDERS_WAIT: Duration = Duration::from_secs(2);
const FOLDER_WAIT: Duration = Duration::from_secs(12);

/// How long the phone waits to hear what a command came to.
const COMMAND_WAIT: Duration = Duration::from_secs(1);
/// The most events of a chat that are given out at once.
const MAX_HISTORY: usize = 2000;
/// For how long a message that comes in a second time is known.
const SENT_KEPT: Duration = Duration::from_secs(30 * 60);

pub struct ServerCtx {
    pub state: Arc<AppState>,
    pub auth: Arc<AuthStore>,
    pub conns: Arc<Connections>,
    pub server_id: String,
    pub server_name: Arc<RwLock<String>>,
    /// Whether this server has ended, and why.
    pub ending: watch::Receiver<Ending>,
}

struct ParsedHead {
    req: Request,
    raw_target_path: String,
    rest: Vec<u8>,
    raw_head: Vec<u8>,
}

/// The connections nobody has vouched for yet, the oldest first. When there is
/// no room, one that is there already has to go, not the one that comes: the
/// oldest of the same address, else of the address with the most of them. So
/// nobody in the network can take up the places of the owner's phone.
#[derive(Default)]
struct Strangers {
    next: AtomicU64,
    here: Mutex<Vec<Stranger>>,
}

struct Stranger {
    id: u64,
    ip: IpAddr,
    /// Dropped when it has to go.
    _stays: oneshot::Sender<()>,
}

/// One of the [`Strangers`], until it is dropped.
struct Place {
    of: Arc<Strangers>,
    id: u64,
}

impl Strangers {
    /// Lets one more in. The receiver ends when it has to go.
    fn enter(self: &Arc<Self>, ip: IpAddr) -> (Place, oneshot::Receiver<()>) {
        let (stays, gone) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut here = self.here.lock().unwrap_or_else(|p| p.into_inner());
        let of = |ip: IpAddr| here.iter().filter(|s| s.ip == ip).count();
        let crowded = if of(ip) >= STRANGERS_OF_ONE {
            Some(ip)
        } else if here.len() >= STRANGERS {
            // (Of several with as many the last one is taken: the oldest.)
            here.iter().rev().map(|s| s.ip).max_by_key(|ip| of(*ip))
        } else {
            None
        };
        if let Some(oldest) = crowded.and_then(|ip| here.iter().position(|s| s.ip == ip)) {
            here.remove(oldest);
        }
        here.push(Stranger { id, ip, _stays: stays });
        drop(here);
        (Place { of: self.clone(), id }, gone)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.of.here.lock().unwrap_or_else(|p| p.into_inner()).retain(|s| s.id != self.id);
    }
}

async fn read_head<S: AsyncRead + Unpin>(sock: &mut S) -> Result<ParsedHead, u16> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8 * 1024];
    // Where the search goes on: whoever sends one byte at a time must not have
    // everything looked through again for each of them.
    let mut from = 0;
    let head_end = loop {
        if let Some(p) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            break from + p;
        }
        from = buf.len().saturating_sub(3);
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
        let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = std::str::from_utf8(&buf[..head_end]).map_err(|_| 400u16)?;
    let mut lines = head_str.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target, version) = (
        first.next().unwrap_or(""),
        first.next().unwrap_or(""),
        first.next().unwrap_or("HTTP/1.1"),
    );
    if method.is_empty() || !target.starts_with('/') || !version.starts_with("HTTP/1.") {
        return Err(400);
    }
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let (raw_target_path, query) = target.split_once('?').unwrap_or((target, ""));
    let rest = buf[head_end + 4..].to_vec();
    let req = Request {
        method: method.to_ascii_uppercase(),
        path: decode(raw_target_path),
        query: query.to_string(),
        headers,
        body: Vec::new(),
        peer: String::new(),
    };
    Ok(ParsedHead {
        req,
        raw_target_path: raw_target_path.to_string(),
        rest,
        raw_head: buf,
    })
}

/// Reads the body of a request, of at most `max` bytes (`body`: what of it came
/// with the head). All numbers in it were chosen by the client: nothing is
/// added to one of them before it has been compared.
async fn read_body<S: AsyncRead + AsyncWrite + Unpin>(
    sock: &mut S,
    req: &mut Request,
    mut body: Vec<u8>,
    max: usize,
) -> Result<(), u16> {
    let mut tmp = [0u8; 16 * 1024];
    if req.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        let mut out = Vec::new();
        loop {
            let line_end = loop {
                let line = &body[..body.len().min(MAX_CHUNK_LINE + 2)];
                if let Some(p) = line.windows(2).position(|w| w == b"\r\n") {
                    break p;
                }
                if body.len() > MAX_CHUNK_LINE {
                    return Err(400);
                }
                let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
                if n == 0 {
                    return Err(400);
                }
                body.extend_from_slice(&tmp[..n]);
            };
            let size_txt = std::str::from_utf8(&body[..line_end]).map_err(|_| 400u16)?;
            let size = usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| 400u16)?;
            body.drain(..line_end + 2);
            if size == 0 {
                break;
            }
            if size > max.saturating_sub(out.len()) {
                return Err(413);
            }
            while body.len() < size + 2 {
                let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
                if n == 0 {
                    return Err(400);
                }
                body.extend_from_slice(&tmp[..n]);
            }
            out.extend_from_slice(&body[..size]);
            body.drain(..size + 2);
        }
        req.body = out;
        return Ok(());
    }
    let len = match req.header("content-length") {
        Some(v) => v.parse::<usize>().map_err(|_| 400u16)?,
        None => 0,
    };
    if len > max {
        return Err(413);
    }
    if len > 0 && req.header("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        let _ = sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }
    while body.len() < len {
        let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    req.body = body;
    Ok(())
}

/// A connection of which is known who it is.
struct Caller {
    tls: TlsStream<TcpStream>,
    head: ParsedHead,
    /// The paired phone. Without one it may only ask whether PUNI is here, and
    /// pair; the body of such a request was read already.
    device: Option<String>,
}

fn is_public(req: &Request) -> bool {
    matches!((req.method.as_str(), req.path.as_str()), ("GET", "/api/v1/ping") | ("POST", "/api/v1/pair"))
}

fn is_ws(req: &Request) -> bool {
    req.method == "GET" && req.path == "/api/v1/ws" && req.header("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

async fn answer(tls: &mut TlsStream<TcpStream>, reply: Reply) {
    let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
        write_reply(tls, reply).await;
        let _ = tls.shutdown().await;
    })
    .await;
}

/// Answers a request that was not read to its end. What is still on its way is
/// taken in and dropped for a moment: closing over unread bytes resets the
/// connection, and the answer would be lost with it.
async fn refuse(tls: &mut TlsStream<TcpStream>, status: u16, error: &str) {
    answer(tls, Reply::json(status, &json!({ "error": error }))).await;
    let mut tmp = [0u8; 8 * 1024];
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        for _ in 0..32 {
            if !matches!(tls.read(&mut tmp).await, Ok(n) if n > 0) {
                break;
            }
        }
    })
    .await;
}

/// The first part of a connection, until it is known who sends the request.
/// `None`: it was answered, or is gone. A stranger is told so before anything
/// but the head was read.
async fn receive(tcp: TcpStream, acceptor: &TlsAcceptor, ctx: &ServerCtx, peer_ip: &str) -> Option<Caller> {
    let mut tls = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await.ok()?.ok()?;
    let mut head = match tokio::time::timeout(READ_TIMEOUT, read_head(&mut tls)).await {
        Ok(Ok(h)) => h,
        Ok(Err(status)) => {
            refuse(&mut tls, status, reason(status)).await;
            return None;
        }
        Err(_) => {
            refuse(&mut tls, 408, "timeout").await;
            return None;
        }
    };
    head.req.peer = peer_ip.to_string();
    if head.req.method == "OPTIONS" {
        answer(&mut tls, Reply::bytes(204, "text/plain", Vec::new())).await;
        return None;
    }
    if is_public(&head.req) {
        let rest = std::mem::take(&mut head.rest);
        return match tokio::time::timeout(READ_TIMEOUT, read_body(&mut tls, &mut head.req, rest, MAX_PAIR_BODY)).await {
            Ok(Ok(())) => Some(Caller { tls, head, device: None }),
            Ok(Err(status)) => {
                refuse(&mut tls, status, reason(status)).await;
                None
            }
            Err(_) => {
                refuse(&mut tls, 408, "timeout").await;
                None
            }
        };
    }
    // (A phone that hears 401 forgets the PC; after a 503 it tries again.)
    let Ok(device) = ctx.auth.verify_bearer_header(head.req.header("authorization"), peer_ip) else {
        refuse(&mut tls, 503, "not_ready").await;
        return None;
    };
    if device.is_none() {
        refuse(&mut tls, 401, "unauthorized").await;
        return None;
    }
    Some(Caller { tls, head, device })
}

/// Everything after [`receive`]: the request of somebody who may ask it.
async fn attend(caller: Caller, ctx: &ServerCtx, peer_ip: String) {
    let Caller { mut tls, head, device } = caller;
    let mut req = head.req;
    match device.clone() {
        Some(device_id) if is_ws(&req) => {
            handle_ws_upgrade(
                tls,
                head.raw_head,
                ctx.state.clone(),
                device_id,
                ctx.server_id.clone(),
                ctx.server_name.clone(),
                peer_ip,
                ctx.auth.clone(),
                ctx.conns.clone(),
                ctx.ending.clone(),
            )
            .await;
            return;
        }
        Some(_) => match tokio::time::timeout(READ_TIMEOUT, read_body(&mut tls, &mut req, head.rest, MAX_BODY)).await {
            Ok(Ok(())) => {}
            Ok(Err(status)) => return refuse(&mut tls, status, reason(status)).await,
            Err(_) => return refuse(&mut tls, 408, "timeout").await,
        },
        None => {}
    }
    // The body may have come long after the head: is the phone still allowed in?
    if device.as_deref().is_some_and(|id| !ctx.auth.knows(id)) {
        return refuse(&mut tls, 401, "unauthorized").await;
    }
    if matches!(*ctx.ending.borrow(), Ending::Closed | Ending::Revoked) {
        return;
    }
    let reply = route(ctx, req, &head.raw_target_path, device).await;
    answer(&mut tls, reply).await;
}

pub async fn serve_tls(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    ctx: Arc<ServerCtx>,
    shutdown: impl Future<Output = ()>,
) {
    let strangers = Arc::new(Strangers::default());
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((tcp, addr)) => {
                    let acceptor = acceptor.clone();
                    let ctx = ctx.clone();
                    let (place, gone) = strangers.enter(addr.ip());
                    tokio::spawn(async move {
                        let peer_ip = addr.ip().to_string();
                        let caller = tokio::select! {
                            _ = gone => return,
                            caller = receive(tcp, &acceptor, &ctx, &peer_ip) => caller,
                        };
                        drop(place);
                        // (Remote may have been switched off in the meantime.)
                        let over = *ctx.ending.borrow() == Ending::Closed;
                        if let Some(caller) = caller.filter(|_| !over) {
                            attend(caller, &ctx, peer_ip).await;
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            _ = &mut shutdown => return,
        }
    }
}

/// Those of these folders that are there. One on a network drive that is off
/// takes Windows many seconds: then all are named, and the phone has its answer.
async fn still_there(folders: Vec<String>) -> Vec<String> {
    let all = folders.clone();
    let look = tokio::task::spawn_blocking(move || folders.into_iter().filter(|p| Path::new(p).is_dir()).collect());
    match tokio::time::timeout(FOLDERS_WAIT, look).await {
        Ok(Ok(there)) => there,
        _ => all,
    }
}

fn waiting_kind_for(chat_id: &str) -> Option<&'static str> {
    if !crate::coding::approval::pending(chat_id).is_empty() {
        Some("approval")
    } else if !crate::ask_user::pending(chat_id).is_empty() {
        Some("question")
    } else if !crate::plan_mode::pending(chat_id).is_empty() {
        Some("plan")
    } else {
        None
    }
}

fn approval_dto(chat_id: &str, w: crate::coding::approval::Waiting) -> Value {
    json!({
        "chat_id": chat_id,
        "id": w.id,
        "tool": w.tool,
        "summary": w.summary,
        "why": w.why,
        "remember": w.remember,
        "detail": w.detail,
        "folder": w.folder,
    })
}

fn question_dto(chat_id: &str, a: crate::ask_user::Asked) -> Value {
    json!({
        "chat_id": chat_id,
        "id": a.id,
        "questions": a.questions,
    })
}

fn plan_dto(chat_id: &str, p: crate::plan_mode::Proposed) -> Value {
    json!({
        "chat_id": chat_id,
        "id": p.id,
        "title": p.title,
        "plan": p.plan,
        "path": p.path,
    })
}

fn pending_bundle(filter_chat: Option<&str>) -> Value {
    let approvals: Vec<Value> = crate::coding::approval::all_pending()
        .into_iter()
        .filter(|(cid, _)| filter_chat.is_none_or(|f| f == cid))
        .map(|(cid, w)| approval_dto(&cid, w))
        .collect();
    let questions: Vec<Value> = crate::ask_user::all_pending()
        .into_iter()
        .filter(|(cid, _)| filter_chat.is_none_or(|f| f == cid))
        .map(|(cid, a)| question_dto(&cid, a))
        .collect();
    let plans: Vec<Value> = crate::plan_mode::all_pending()
        .into_iter()
        .filter(|(cid, _)| filter_chat.is_none_or(|f| f == cid))
        .map(|(cid, p)| plan_dto(&cid, p))
        .collect();
    json!({
        "approvals": approvals,
        "questions": questions,
        "plans": plans,
    })
}

async fn session_dtos(state: &AppState, archived: bool) -> Vec<Value> {
    let list = sessions::list(state, archived).await;
    list.into_iter()
        .map(|s| {
            let external = !s.key.starts_with(LOCAL_SESSION_PREFIX);
            let waiting_kind = if external { None } else { waiting_kind_for(&s.chat_id) };
            let display_title = s.display_title();
            json!({
                "key": s.key,
                "chat_id": s.chat_id,
                "title": s.title,
                "preview": s.preview,
                "display_title": display_title,
                "activity_ms": s.activity_ms,
                "archived": s.archived,
                "pinned": s.pinned,
                "running": s.running,
                "external": external,
                "project_path": s.project_path,
                "waiting_kind": waiting_kind,
            })
        })
        .collect()
}

fn model_dtos(cfg: &crate::config::Config) -> Vec<Value> {
    model_choices(cfg)
        .into_iter()
        .map(|c| {
            let rt = resolve_model_runtime(cfg, Some(&c.name));
            let effort_levels: Vec<String> = crate::providers::effort_levels(&rt)
                .into_iter()
                .map(str::to_string)
                .collect();
            json!({
                "name": c.name,
                "model": c.model,
                "provider": c.provider,
                "effort_levels": effort_levels,
                "default_effort": rt.preset_effort,
            })
        })
        .collect()
}

fn bad_json(e: String) -> Reply {
    Reply::json(400, &json!({ "error": e }))
}

/// Gives a chat words of the user as they are: a remark that begins with `/` or
/// `!` is no command.
async fn say_in(state: &Arc<AppState>, chat_id: &str, text: String) -> Submitted {
    state.user_wrote();
    let key = local_session_key(chat_id);
    let temporary = state.temporary_chats.read().await.contains_key(chat_id);
    let scope = state.resolve_session_scope(&key, chat_id).await;
    let input = TurnInput::user(text, Vec::new(), Vec::new());
    match admit(state, TurnRequest::local(chat_id, &key, input, scope, temporary)).await {
        Admission::Started(id) => Submitted::Turn(id),
        Admission::Queued => Submitted::Queued,
    }
}

/// The plan at the end of a chat that nobody has decided on.
fn open_plan(events: &[Value]) -> Option<Proposed> {
    fn is(e: &Value, kind: &str) -> bool {
        e["event"] == kind
    }
    let shown = events.iter().rev().take_while(|e| !is(e, "user_message")).find(|e| is(e, "plan"))?;
    let text = |key: &str| shown[key].as_str().unwrap_or("").to_string();
    let plan = Proposed { id: text("id"), title: text("title"), plan: text("plan"), path: text("path") };
    let decided = events.iter().any(|e| is(e, "plan_resolved") && e["id"] == shown["id"]);
    (!decided && !plan.id.is_empty()).then_some(plan)
}

/// ... although its call is over: it waited long enough, the turn was stopped,
/// or PUNI was closed. It can still be decided (`plan_mode::decide_later`),
/// unless plan mode was switched off or the chat works on something else.
async fn undecided_plan(state: &AppState, chat_id: &str) -> Option<Proposed> {
    let key = local_session_key(chat_id);
    if sessions::is_running(state, chat_id).await || !crate::plan_mode::is_on(state, &key) {
        return None;
    }
    open_plan(&sessions::thread_events(state, &key, 400).await)
}

/// The decision on an [`undecided_plan`]: a message starts a new turn with it.
async fn decide_later(state: &Arc<AppState>, chat_id: &str, plan: &Proposed, decision: Decision, remarks: &str) -> Submitted {
    let text = crate::plan_mode::decide_later(state, chat_id, &plan.id, &plan.title, decision, remarks).await;
    say_in(state, chat_id, text).await
}

/// Whether `text` is a command that does its work without a turn.
fn is_command(text: &str) -> bool {
    let text = text.trim();
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    match name {
        "/goal" | "/plan" | "/init" | "/review" | "/theme" => false,
        "/crew" => crate::crew::is_ai_subcommand(rest).is_none(),
        _ => text.starts_with('!') || commands::COMMANDS.iter().any(|(command, _)| *command == name),
    }
}

/// Takes in what was written on the phone, and says what became of it. A command
/// that takes its time is answered before it is done (what it says comes over
/// the socket): the phone would give up and send it once more.
async fn deliver(state: &Arc<AppState>, input: UserInput) -> Value {
    let command = is_command(&input.text);
    // One of the owner's own commands may wait for his permission.
    let may_wait = input.text.trim_start().starts_with('/');
    let state = state.clone();
    let mut work = tokio::spawn(async move {
        // "ok" to a plan that still stands at the end of the chat.
        if crate::plan_mode::is_go_ahead(&input.text) {
            if let Some(plan) = undecided_plan(&state, &input.chat_id).await {
                return decide_later(&state, &input.chat_id, &plan, Decision::Start, "").await;
            }
        }
        commands::submit(&state, input).await
    });
    let done = if command {
        match tokio::time::timeout(COMMAND_WAIT, &mut work).await {
            Ok(done) => done,
            Err(_) => return json!({ "status": "command" }),
        }
    } else if may_wait {
        match tokio::time::timeout(Duration::from_secs(8), &mut work).await {
            Ok(done) => done,
            Err(_) => return json!({ "status": "queued" }),
        }
    } else {
        work.await
    };
    match done {
        Ok(Submitted::Command) => json!({ "status": "command" }),
        Ok(Submitted::Turn(turn_id)) => json!({ "status": "turn", "turn_id": turn_id }),
        Ok(Submitted::Queued) => json!({ "status": "queued" }),
        Ok(Submitted::Answered) => json!({ "status": "answered" }),
        Err(_) => json!({ "status": "failed" }),
    }
}

/// The messages of the last half hour by the id the phone gave them, with what
/// was answered. A phone that did not hear the answer sends the message again,
/// and gets the same answer, not a second turn.
static SENT: Mutex<VecDeque<(Instant, String, Arc<OnceCell<Value>>)>> = Mutex::new(VecDeque::new());

fn sent(id: String) -> Arc<OnceCell<Value>> {
    let mut all = SENT.lock().unwrap_or_else(|p| p.into_inner());
    while all.len() >= 500 || all.front().is_some_and(|(at, _, _)| at.elapsed() > SENT_KEPT) {
        all.pop_front();
    }
    if let Some((_, _, answer)) = all.iter().find(|(_, known, _)| *known == id) {
        return answer.clone();
    }
    let answer = Arc::new(OnceCell::new());
    all.push_back((Instant::now(), id, answer.clone()));
    answer
}

fn parse_bool_query(v: Option<String>, default: bool) -> bool {
    match v.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("true" | "1" | "yes") => true,
        Some("false" | "0" | "no") => false,
        _ => default,
    }
}

fn server_name(ctx: &ServerCtx) -> String {
    ctx.server_name.read().map(|g| g.clone()).unwrap_or_default()
}

/// `device`: the paired phone that asks (see [`Caller`]).
async fn route(ctx: &ServerCtx, req: Request, raw_target_path: &str, device: Option<String>) -> Reply {
    let method = req.method.as_str();
    let path = req.path.as_str();

    // Public routes
    if method == "GET" && path == "/api/v1/ping" {
        return Reply::json(
            200,
            &json!({
                "ok": true,
                "server_id": ctx.server_id,
                "name": server_name(ctx),
                "version": APP_VERSION,
                "protocol": 1,
            }),
        );
    }

    if method == "POST" && path == "/api/v1/pair" {
        let body = match req.json() {
            Ok(v) => v,
            Err(e) => return bad_json(e),
        };
        let code = body.get("code").and_then(Value::as_str).unwrap_or("");
        let device_name = body.get("device_name").and_then(Value::as_str).unwrap_or("Phone");
        let device_model = body.get("device_model").and_then(Value::as_str).unwrap_or("");
        return match ctx.auth.pair_device(code, device_name, device_model, &req.peer) {
            Ok((device_id, token)) => {
                ctx.state.broadcast_all(&json!({ "event": "remote_changed" })).await;
                Reply::json(
                    200,
                    &json!({
                        "device_id": device_id,
                        "token": token,
                        "server_id": ctx.server_id,
                        "server_name": server_name(ctx),
                        "version": APP_VERSION,
                    }),
                )
            }
            Err(PairError::RateLimited) => Reply::json(429, &json!({ "error": "rate_limited" })),
            Err(PairError::InvalidOrExpiredCode) => {
                Reply::json(401, &json!({ "error": "invalid_or_expired_code" }))
            }
            Err(PairError::Storage(e)) => Reply::json(500, &json!({ "error": e })),
        };
    }

    // Authenticated routes
    let Some(device_id) = device else {
        return Reply::json(401, &json!({ "error": "unauthorized" }));
    };

    if method == "POST" && path == "/api/v1/unpair" {
        ctx.auth.revoke_device(&device_id);
        super::keep_saving();
        ctx.conns.revoke_device(&device_id);
        ctx.state.broadcast_all(&json!({ "event": "remote_changed" })).await;
        return Reply::json(200, &json!({ "ok": true }));
    }

    if method == "GET" && path == "/api/v1/state" {
        let cfg = ctx.state.config.read().await.clone();
        let ws_state = workspaces::read_workspace_state();
        let recent_workspaces = still_there(ws_state.recent_projects).await;
        let commands: Vec<Value> = commands::command_list()
            .iter()
            .map(|(cmd, desc)| json!({ "command": cmd, "description": desc }))
            .collect();
        return Reply::json(
            200,
            &json!({
                "server": {
                    "server_id": ctx.server_id,
                    "name": server_name(ctx),
                    "version": APP_VERSION,
                    "language": if crate::island::ui_vi() { "vi" } else { "en" },
                },
                "sessions": session_dtos(&ctx.state, false).await,
                "models": model_dtos(&cfg),
                "main_model": main_model(&cfg).unwrap_or_default(),
                "default_approval": cfg.tools.coding.approval,
                "default_workspace": workspaces::clean_win_path_str(&WorkspaceScope::from_default(&cfg).project_path),
                "recent_workspaces": recent_workspaces,
                "commands": commands,
                "pending": pending_bundle(None),
            }),
        );
    }

    if method == "GET" && path == "/api/v1/sessions" {
        let archived = parse_bool_query(req.query_param("archived"), false);
        let q = req.query_param("q").unwrap_or_default();
        let q_trim = q.trim().to_string();
        let mut list = session_dtos(&ctx.state, archived).await;
        if !q_trim.is_empty() {
            let q_lc = q_trim.to_lowercase();
            let hit_keys: HashSet<String> = if q_trim.chars().count() >= 2 {
                sessions::search(&ctx.state, &q_trim, 50)
                    .await
                    .into_iter()
                    .map(|h| h.key)
                    .collect()
            } else {
                HashSet::new()
            };
            list.retain(|item| {
                let key = item["key"].as_str().unwrap_or("");
                let title = item["title"].as_str().unwrap_or("").to_lowercase();
                let preview = item["preview"].as_str().unwrap_or("").to_lowercase();
                let display = item["display_title"].as_str().unwrap_or("").to_lowercase();
                hit_keys.contains(key) || title.contains(&q_lc) || preview.contains(&q_lc) || display.contains(&q_lc)
            });
        }
        return Reply::json(200, &json!({ "sessions": list }));
    }

    if method == "POST" && path == "/api/v1/sessions" {
        let body = match req.json() {
            Ok(v) => v,
            Err(e) => return bad_json(e),
        };
        let cfg = ctx.state.config.read().await.clone();
        let proj = body
            .get("project_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let scope = match proj {
            Some(p) => {
                let restrict = body
                    .get("restrict_to_workspace")
                    .and_then(Value::as_bool)
                    .unwrap_or(cfg.tools.restrict_to_workspace);
                WorkspaceScope::new(p, restrict)
            }
            None => {
                let mut sc = WorkspaceScope::from_default(&cfg);
                if let Some(r) = body.get("restrict_to_workspace").and_then(Value::as_bool) {
                    sc = WorkspaceScope::new(&sc.project_path, r);
                }
                sc
            }
        };
        let chat_id = sessions::new_chat(&ctx.state, Some(scope.clone())).await;
        return Reply::json(
            200,
            &json!({
                "key": local_session_key(&chat_id),
                "chat_id": chat_id,
                "scope": scope,
            }),
        );
    }

    if let Some(raw_rest) = raw_target_path.strip_prefix("/api/v1/sessions/") {
        return route_session(ctx, method, raw_rest, &req).await;
    }

    if let Some(raw_id) = raw_target_path.strip_prefix("/api/v1/approvals/") {
        if method == "POST" && !raw_id.contains('/') && !raw_id.is_empty() {
            let id = decode(raw_id);
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let decision = match body.get("decision").and_then(Value::as_str).unwrap_or("") {
                "once" => crate::coding::approval::Answer::Once,
                "session" => crate::coding::approval::Answer::Session,
                "deny" => crate::coding::approval::Answer::Deny,
                _ => return Reply::json(400, &json!({ "error": "invalid decision" })),
            };
            let feedback = body
                .get("feedback")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            // Whatever was decided, what was written with it is not lost. It is
            // there before the turn goes on, so its next step knows of it.
            if let (Some(chat_id), Some(text)) = (crate::coding::approval::chat_of(&id), feedback) {
                say_in(&ctx.state, &chat_id, text).await;
            }
            let ok = crate::coding::approval::answer(&id, decision);
            return Reply::json(200, &json!({ "ok": ok }));
        }
    }

    if let Some(raw_id) = raw_target_path.strip_prefix("/api/v1/questions/") {
        if method == "POST" && !raw_id.contains('/') && !raw_id.is_empty() {
            let id = decode(raw_id);
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let dismiss = body.get("dismiss").and_then(Value::as_bool).unwrap_or(false);
            let picks = if dismiss {
                Vec::new()
            } else {
                body.get("answers")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|item| crate::ask_user::Picked {
                                options: item
                                    .get("options")
                                    .and_then(Value::as_array)
                                    .map(|opts| {
                                        opts.iter()
                                            .filter_map(|v| v.as_u64().map(|n| n as usize))
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                                own_words: item
                                    .get("own_words")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let ok = crate::ask_user::answer(&id, picks);
            return Reply::json(200, &json!({ "ok": ok }));
        }
    }

    if let Some(raw_id) = raw_target_path.strip_prefix("/api/v1/plans/") {
        if method == "POST" && !raw_id.contains('/') && !raw_id.is_empty() {
            let id = decode(raw_id);
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let decision = match body.get("decision").and_then(Value::as_str).unwrap_or("") {
                "start" => Decision::Start,
                "start_asking" => Decision::StartAsking,
                "keep_planning" => Decision::KeepPlanning,
                _ => return Reply::json(400, &json!({ "error": "invalid decision" })),
            };
            let remarks = body.get("remarks").and_then(Value::as_str).unwrap_or("");
            if crate::plan_mode::answer(&id, decision, remarks) {
                return Reply::json(200, &json!({ "ok": true }));
            }
            // Its call is over: is it still the plan at the end of its chat?
            let chat_id = body.get("chat_id").and_then(Value::as_str).unwrap_or("");
            let plan = if chat_id.is_empty() { None } else { undecided_plan(&ctx.state, chat_id).await };
            let Some(plan) = plan.filter(|p| p.id == id) else {
                return Reply::json(409, &json!({ "error": "this plan can no longer be decided" }));
            };
            decide_later(&ctx.state, chat_id, &plan, decision, remarks).await;
            return Reply::json(200, &json!({ "ok": true }));
        }
    }

    if method == "GET" && path == "/api/v1/fs/dirs" {
        return handle_fs_dirs(ctx, req.query_param("path")).await;
    }

    Reply::json(404, &json!({ "error": "not_found" }))
}

async fn route_session(ctx: &ServerCtx, method: &str, raw_rest: &str, req: &Request) -> Reply {
    let (raw_key, sub) = match raw_rest.split_once('/') {
        Some((k, s)) => (k, Some(s)),
        None => (raw_rest, None),
    };
    if raw_key.is_empty() {
        return Reply::json(404, &json!({ "error": "not_found" }));
    }
    let key = decode(raw_key);
    // Phones up to 0.7.1 put the prefix of a local chat in front of a channel's
    // whole key when they know only its id ("websocket:telegram:77").
    let key = match key.strip_prefix(LOCAL_SESSION_PREFIX) {
        Some(rest) if rest.contains(':') => rest.to_string(),
        _ => key,
    };
    let chat_id = chat_id_of(&key).to_string();
    let external = !key.starts_with(LOCAL_SESSION_PREFIX);

    match (method, sub) {
        ("PATCH", None) => {
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let Some(obj) = body.as_object() else {
                return Reply::json(400, &json!({ "error": "body must be an object" }));
            };
            if let Some(title) = obj.get("title").and_then(Value::as_str) {
                if let Err(why) = sessions::rename(&ctx.state, &key, title).await {
                    return Reply::json(500, &json!({ "error": why }));
                }
            }
            if let Some(pinned) = obj.get("pinned").and_then(Value::as_bool) {
                sessions::set_pinned(&ctx.state, &key, pinned).await;
            }
            if let Some(archived) = obj.get("archived").and_then(Value::as_bool) {
                if let Err(why) = sessions::set_archived(&ctx.state, &key, archived).await {
                    return Reply::json(500, &json!({ "error": why }));
                }
            }
            let folder = obj.get("project_path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let restrict = obj.get("restrict_to_workspace").and_then(Value::as_bool);
            if folder.is_some() || restrict.is_some() {
                sessions::change_scope(&ctx.state, &key, folder, restrict).await;
            }
            if let Some(preset_val) = obj.get("model_preset") {
                match preset_val {
                    Value::Null => {
                        crate::chat_model::set(&ctx.state, &key, None);
                        ctx.state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
                    }
                    Value::String(s) => {
                        let s = s.trim();
                        if s.is_empty() || s.eq_ignore_ascii_case("default") {
                            crate::chat_model::set(&ctx.state, &key, None);
                        } else {
                            let exists = ctx.state.config.read().await.agents.defaults.model_presets.contains_key(s);
                            if !exists {
                                return Reply::json(400, &json!({ "error": "unknown model_preset" }));
                            }
                            crate::chat_model::set(&ctx.state, &key, Some(s));
                        }
                        ctx.state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
                    }
                    _ => return Reply::json(400, &json!({ "error": "invalid model_preset" })),
                }
            }
            if let Some(effort_val) = obj.get("effort") {
                match effort_val {
                    Value::Null => crate::effort::set(&ctx.state, &key, None),
                    Value::String(s) => {
                        if let Err(e) = crate::effort::normalize(s) {
                            return Reply::json(400, &json!({ "error": e }));
                        }
                        crate::effort::set(&ctx.state, &key, Some(s));
                    }
                    _ => return Reply::json(400, &json!({ "error": "invalid effort" })),
                }
            }
            if let Some(plan_mode) = obj.get("plan_mode").and_then(Value::as_bool) {
                crate::plan_mode::set(&ctx.state, &key, plan_mode);
            }
            if let Some(approval_val) = obj.get("approval_mode") {
                match approval_val {
                    Value::Null => crate::plan_mode::set_approval_mode(&ctx.state, &key, None),
                    Value::String(s) => {
                        let norm = s.trim().to_ascii_lowercase();
                        match norm.as_str() {
                            "" | "default" => crate::plan_mode::set_approval_mode(&ctx.state, &key, None),
                            "auto" | "smart" | "ask" => crate::plan_mode::set_approval_mode(&ctx.state, &key, Some(&norm)),
                            _ => return Reply::json(400, &json!({ "error": "invalid approval_mode" })),
                        }
                    }
                    _ => return Reply::json(400, &json!({ "error": "invalid approval_mode" })),
                }
            }
            Reply::json(200, &json!({ "ok": true }))
        }
        ("DELETE", None) => {
            match sessions::delete(&ctx.state, &key).await {
                Ok(()) => Reply::json(200, &json!({ "ok": true })),
                Err(why) => Reply::json(500, &json!({ "error": why })),
            }
        }
        ("GET", Some("history")) => {
            let limit = req
                .query_param("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(400)
                .clamp(1, MAX_HISTORY);
            // First what is being written, with the number of the event it stands
            // at. Whatever happens while the rest is read has a higher one: the
            // phone lays those events over this answer, also when they are in it.
            let (seq, live_stream) = live_stream_for(&chat_id);
            let turn = ctx.state.active_turns.read().await.get(if external { &key } else { &chat_id }).map(|t| t.turn_id.clone());
            // One more than is asked for tells whether there are older ones. (Of a
            // temporary chat all of them come, whatever the limit.)
            let mut events = sessions::thread_events(&ctx.state, &key, limit + 1).await;
            let temporary = ctx.state.temporary_chats.read().await.contains_key(&chat_id);
            let left_out = if temporary { 0 } else { events.len().saturating_sub(limit) };
            events.drain(..left_out);
            let mut older = left_out > 0;
            // (A turn writes its end down just before it leaves the list.)
            let ended = |turn: &str| events.iter().rev().any(|e| e["event"] == "turn_end" && e["turn_id"] == turn);
            let running = turn.is_some_and(|t| !ended(&t));
            if external && events.is_empty() {
                let msgs = sessions::messages(&ctx.state, &key).await;
                let skip = msgs.len().saturating_sub(limit);
                older = skip > 0;
                // (Their number names them like the events of other chats: the same
                // message is known when more of the chat is read.)
                events = msgs
                    .into_iter()
                    .enumerate()
                    .skip(skip)
                    .filter_map(|(n, m)| match m.role.as_str() {
                        "user" => Some(json!({
                            "event": "user_message",
                            "projection_id": format!("msg:{n}"),
                            "text": m.content,
                            "created_at_ms": m.created_at_ms,
                        })),
                        "assistant" if !m.content.trim().is_empty() => Some(json!({
                            "event": "message",
                            "projection_id": format!("msg:{n}"),
                            "role": "assistant",
                            "text": m.content,
                            "created_at_ms": m.created_at_ms,
                        })),
                        _ => None,
                    })
                    .collect();
            }
            let queued: Vec<Value> = sessions::queued(&ctx.state, &chat_id).into_iter().map(|(id, text)| json!({ "input_id": id, "text": text })).collect();
            let todos = crate::coding::todo::read(&ctx.state, &key);
            let subagents = ctx.state.subagents.list_for_session(&key).await;
            let default_approval = ctx.state.config.read().await.tools.coding.approval.clone();
            let meta_map = crate::plan_mode::read(&ctx.state, &key);
            let model_preset = meta_map
                .get("model_preset")
                .and_then(Value::as_str)
                .map(str::to_string);
            let effort = crate::effort::of_chat(&ctx.state, &key);
            let plan_mode = crate::plan_mode::is_on(&ctx.state, &key);
            let approval_mode = crate::plan_mode::approval_mode(&ctx.state, &key, &default_approval);
            let scope = ctx.state.resolve_session_scope(&key, &chat_id).await;
            let goal = sessions::goal(&ctx.state, &key);
            let mut pending = if external { json!({ "approvals": [], "questions": [], "plans": [] }) } else { pending_bundle(Some(&chat_id)) };
            // A plan nobody decided on can still be seen and started.
            if !external && !running && plan_mode && pending["plans"].as_array().is_some_and(|p| p.is_empty()) {
                if let Some(plan) = open_plan(&events) {
                    pending["plans"] = json!([plan_dto(&chat_id, plan)]);
                }
            }

            Reply::json(
                200,
                &json!({
                    "key": key,
                    "chat_id": chat_id,
                    "seq": seq,
                    "running": running,
                    "external": external,
                    "events": events,
                    "older": older,
                    "live_stream": live_stream,
                    "queued": queued,
                    "todos": todos,
                    "subagents": subagents,
                    "meta": {
                        "model_preset": model_preset,
                        "effort": effort,
                        "plan_mode": plan_mode,
                        "approval_mode": approval_mode,
                        "scope": scope,
                        "goal": goal,
                    },
                    "pending": pending,
                }),
            )
        }
        ("POST", Some("send")) => {
            if external {
                return Reply::json(400, &json!({ "error": "external sessions are read-only" }));
            }
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.trim().is_empty() {
                return Reply::json(400, &json!({ "error": "empty text" }));
            }
            let model_preset = body
                .get("model_preset")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let input = UserInput {
                chat_id,
                text,
                attachments: Vec::new(),
                model_preset,
                voice: false,
            };
            // The phone's own id of the message.
            let id = body.get("message_id").and_then(Value::as_str).filter(|id| !id.is_empty() && id.len() <= 100);
            let done = match id {
                Some(id) => sent(format!("{key} {id}")).get_or_init(|| deliver(&ctx.state, input)).await.clone(),
                None => deliver(&ctx.state, input).await,
            };
            Reply::json(200, &done)
        }
        ("POST", Some("stop")) => {
            let runs_as = if external { key.as_str() } else { chat_id.as_str() };
            let stopped = commands::stop_turn(&ctx.state, runs_as).await;
            Reply::json(200, &json!({ "stopped": stopped }))
        }
        ("POST", Some("unqueue")) => {
            let body = match req.json() {
                Ok(v) => v,
                Err(e) => return bad_json(e),
            };
            let input_id = body.get("input_id").and_then(Value::as_str).unwrap_or("");
            if input_id.is_empty() {
                return Reply::json(400, &json!({ "error": "missing input_id" }));
            }
            let removed = unqueue(&ctx.state, &chat_id, input_id).is_some();
            Reply::json(200, &json!({ "ok": removed }))
        }
        _ => Reply::json(404, &json!({ "error": "not_found" })),
    }
}

#[cfg(windows)]
fn list_windows_drives() -> Vec<Value> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    let mask = unsafe { GetLogicalDrives() };
    let mut entries = Vec::new();
    for i in 0..26u32 {
        if (mask & (1u32 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let path = format!("{letter}:\\");
            entries.push(json!({ "name": path, "path": path }));
        }
    }
    entries
}

async fn handle_fs_dirs(ctx: &ServerCtx, raw_path: Option<String>) -> Reply {
    let trimmed = raw_path.unwrap_or_default();
    let trimmed = trimmed.trim();
    if cfg!(windows) && (trimmed.is_empty() || trimmed == "/" || trimmed == "\\" || trimmed.eq_ignore_ascii_case("drives")) {
        #[cfg(windows)]
        let entries = list_windows_drives();
        #[cfg(not(windows))]
        let entries: Vec<Value> = Vec::new();
        return Reply::json(200, &json!({ "path": "", "parent": Value::Null, "entries": entries }));
    }

    let default_ws = ctx.state.config.read().await.agents.defaults.workspace.clone();
    let query_path = if trimmed.is_empty() {
        #[cfg(windows)]
        {
            default_ws.as_str()
        }
        #[cfg(not(windows))]
        {
            "/"
        }
    } else {
        trimmed
    };

    let (path, ws) = (query_path.to_string(), default_ws.clone());
    let look = tokio::task::spawn_blocking(move || workspaces::browse_directories(&path, &ws, "", false, false));
    let Ok(Ok(found)) = tokio::time::timeout(FOLDER_WAIT, look).await else {
        return Reply::json(504, &json!({ "error": say!("This folder does not answer. Is its network drive switched off?", "Thư mục này không trả lời. Có thể ổ mạng chứa nó đang tắt.") }));
    };
    match found {
        Ok(v) => {
            let path_out = v.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let parent_out = match v.get("parent") {
                Some(Value::String(s)) if !s.is_empty() => json!(s),
                _ if cfg!(windows) => json!(""),
                _ => Value::Null,
            };
            let entries = v.get("entries").cloned().unwrap_or_else(|| json!([]));
            Reply::json(200, &json!({ "path": path_out, "parent": parent_out, "entries": entries }))
        }
        Err((status, msg)) => Reply::json(status, &json!({ "error": msg })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a chunked body somebody sends in small pieces: what the reader
    /// says, and how many bytes were sent by then.
    async fn chunked(sent: Vec<u8>, max: usize) -> (Result<Vec<u8>, u16>, usize) {
        let (mut client, mut server) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            let mut n = 0;
            for part in sent.chunks(64) {
                if client.write_all(part).await.is_err() {
                    break;
                }
                n += part.len();
            }
            n
        });
        let mut req = Request { headers: vec![("transfer-encoding".into(), "chunked".into())], ..Default::default() };
        let read = read_body(&mut server, &mut req, Vec::new(), max).await;
        drop(server);
        (read.map(|()| req.body), writer.await.unwrap())
    }

    #[tokio::test]
    async fn the_sizes_in_a_chunked_body_are_not_believed() {
        assert_eq!(chunked(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec(), 5).await.0, Ok(b"abcde".to_vec()));
        assert_eq!(chunked(b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n".to_vec(), 5).await.0, Err(413));
        // Added to what is there already these come out small again.
        for size in ["ffffffffffffffff", "fffffffffffffffe", "fffffffffffffffd", "8000000000000000"] {
            let body = format!("1\r\na\r\n{size}\r\nx");
            assert_eq!(chunked(body.into_bytes(), MAX_BODY).await.0, Err(413), "{size}");
            assert_eq!(chunked(format!("{size}\r\nx").into_bytes(), MAX_BODY).await.0, Err(413), "{size}");
        }
        for bad in ["1ffffffffffffffff\r\nx", "-1\r\nx", "zz\r\nx", "\r\nx"] {
            assert_eq!(chunked(bad.into(), MAX_BODY).await.0, Err(400), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_size_line_that_does_not_end_is_not_read_on() {
        let (read, sent) = chunked(vec![b'a'; 1_000_000], MAX_BODY).await;
        assert_eq!(read, Err(400));
        assert!(sent < 1_000, "{sent}");
        // What comes in one piece with the head counts as well.
        let mut req = Request { headers: vec![("transfer-encoding".into(), "chunked".into())], ..Default::default() };
        assert_eq!(read_body(&mut tokio::io::duplex(64).1, &mut req, vec![b'a'; 4096], MAX_BODY).await, Err(400));
    }

    /// Older phone apps know the folder only from the end of `summary`.
    #[test]
    fn a_permission_names_the_folder_twice() {
        let w = crate::coding::approval::Waiting { tool: "exec".into(), summary: "cargo test\n(D:/x)".into(), folder: "D:/x".into(), ..Default::default() };
        let v = approval_dto("c", w);
        assert_eq!((&v["folder"], &v["summary"]), (&json!("D:/x"), &json!("cargo test\n(D:/x)")));
    }

    /// The window reads folder and permission anew when it hears this event, and
    /// changes only what was clicked in it.
    #[tokio::test]
    async fn a_folder_chosen_on_the_phone_is_told_and_stays() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let (_on, ending) = watch::channel(Ending::No);
        let ctx = ServerCtx {
            state: state.clone(),
            auth: Arc::new(AuthStore::new()),
            conns: Arc::new(Connections::new()),
            server_id: "s".to_string(),
            server_name: Arc::new(RwLock::new("pc".to_string())),
            ending,
        };
        let key = local_session_key(&chat);
        let patch = |body: Value| Request { method: "PATCH".to_string(), body: body.to_string().into_bytes(), ..Default::default() };
        // What the window has in hand, and what is chosen on the phone.
        let old = state.resolve_session_scope(&key, &chat).await;
        let (a, held) = (old.project_path.as_str(), old.restrict_to_workspace);
        let b = root.join("B").to_string_lossy().to_string();
        let mut bus = state.subscribe();
        let reply = route_session(&ctx, "PATCH", &key, &patch(json!({ "project_path": b }))).await;
        assert!(matches!(reply, Reply::Full { status: 200, .. }));
        assert_eq!(bus.try_recv().unwrap().payload, json!({ "event": "sessions_changed" }));
        assert_eq!(state.resolve_session_scope(&key, &chat).await, WorkspaceScope::new(&b, held));

        // The permission menu of the window leaves the folder alone, and the phone hears of it, too.
        assert_eq!(sessions::change_scope(&state, &key, None, Some(!held)).await, WorkspaceScope::new(&b, !held));
        assert_eq!(bus.try_recv().unwrap().payload, json!({ "event": "sessions_changed" }));
        // The other way round: the permission from the phone, then a folder in the window.
        route_session(&ctx, "PATCH", &key, &patch(json!({ "restrict_to_workspace": held }))).await;
        assert_eq!(sessions::change_scope(&state, &key, Some(a), None).await, old);
        route_session(&ctx, "PATCH", &key, &patch(json!({ "title": "Tên", "project_path": null }))).await;
        assert_eq!(state.resolve_session_scope(&key, &chat).await, old);

        // A temporary chat stays restricted, and the chat of a channel keeps its folder over a restart.
        let temp = sessions::new_temporary_chat(&state).await;
        assert_eq!(sessions::change_scope(&state, &local_session_key(&temp), Some(&b), Some(false)).await, WorkspaceScope::new(&b, true));
        state.db.lock().unwrap().ensure_session("telegram:7", None, None).unwrap();
        sessions::change_scope(&state, "telegram:7", Some(&b), None).await;
        state.draft_scopes.write().await.clear();
        assert_eq!(state.resolve_session_scope("telegram:7", "telegram:7").await.project_path, b);
        assert_eq!(state.resolve_session_scope(&key, &chat).await, old);
        let _ = std::fs::remove_dir_all(root);
    }

    fn ctx_of(state: &Arc<AppState>) -> ServerCtx {
        ServerCtx {
            state: state.clone(),
            auth: Arc::new(AuthStore::new()),
            conns: Arc::new(Connections::new()),
            server_id: "s".to_string(),
            server_name: Arc::new(RwLock::new("pc".to_string())),
            ending: watch::channel(Ending::No).1,
        }
    }

    fn said(reply: Reply) -> Value {
        let Reply::Full { status: 200, body, .. } = reply else { panic!("no whole answer") };
        serde_json::from_slice(&body).unwrap()
    }

    /// The window has a card for it, too: it takes it away when it hears that.
    #[tokio::test]
    async fn a_waiting_message_taken_back_on_the_phone_is_told() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let (ctx, path) = (ctx_of(&state), format!("{}/unqueue", local_session_key(&chat)));
        let (first, second) = (TurnInput::user("thêm nữa".into(), Vec::new(), Vec::new()), TurnInput::user("và nữa".into(), Vec::new(), Vec::new()));
        let id = first.input_id.clone();
        state.pending.lock().unwrap().insert(chat.clone(), vec![first, second]);
        let mut bus = state.subscribe();
        let req = Request { method: "POST".to_string(), body: json!({ "input_id": id }).to_string().into_bytes(), ..Default::default() };
        assert_eq!(said(route_session(&ctx, "POST", &path, &req).await)["ok"], true);
        assert_eq!(bus.try_recv().unwrap().payload, json!({ "event": "input_unqueued", "chat_id": chat, "input_id": id }));
        assert_eq!(sessions::queued(&state, &chat).len(), 1);
        // Read or taken back already: that is no news.
        assert_eq!(said(route_session(&ctx, "POST", &path, &req).await)["ok"], false);
        assert!(bus.try_recv().is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The phone shows the end of a long chat, and says that there is more.
    #[tokio::test]
    async fn a_long_chat_says_that_there_are_older_events() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let ctx = ctx_of(&state);
        let read = |key: String, limit: usize| {
            let ctx = &ctx;
            async move {
                let req = Request { method: "GET".to_string(), query: format!("limit={limit}"), ..Default::default() };
                let v = said(route_session(ctx, "GET", &format!("{key}/history"), &req).await);
                let texts: Vec<String> = v["events"].as_array().unwrap().iter().map(|e| e["text"].as_str().unwrap().to_string()).collect();
                (texts.join(" "), v["older"].as_bool().unwrap(), v["events"][0]["projection_id"].as_str().unwrap_or("").to_string())
            }
        };
        let (key, channel) = (local_session_key(&chat), "telegram:7".to_string());
        {
            let db = state.db.lock().unwrap();
            db.ensure_session(&channel, None, None).unwrap();
            for n in 1..=5 {
                db.append_thread_event(&key, Some("t"), n, &json!({ "event": "user_message", "text": format!("{n}") }), n).unwrap();
                let m = crate::db::StoredMessage { role: "user".into(), content: format!("{n}"), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: n, unseen: None };
                db.append_message(&channel, &m).unwrap();
            }
        }
        for key in [key, channel] {
            let (texts, older, first) = read(key.clone(), 3).await;
            assert_eq!((texts.as_str(), older), ("3 4 5", true), "{key}");
            let (texts, older, _) = read(key.clone(), 5).await;
            assert_eq!((texts.as_str(), older), ("1 2 3 4 5", false), "{key}");
            // The same event has the same name in both.
            assert!(!first.is_empty() && read(key.clone(), 3).await.2 == first && read(key.clone(), 5).await.2 != first, "{key}");
        }
        // A temporary chat is told whole, whatever was asked for.
        let temporary = sessions::new_temporary_chat(&state).await;
        for n in 1..=3 {
            state.temporary_chats.write().await.get_mut(&temporary).unwrap().thread_events.push(json!({ "event": "user_message", "text": format!("{n}") }));
        }
        let (texts, older, _) = read(local_session_key(&temporary), 2).await;
        assert_eq!((texts.as_str(), older), ("1 2 3", false));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_plan_is_open_until_it_is_decided_or_talked_past() {
        let said = json!({ "event": "user_message", "text": "plan it" });
        let plan = |id: &str| json!({ "event": "plan", "id": id, "title": "T", "plan": "1. a", "path": "p.md" });
        let decided = json!({ "event": "plan_resolved", "id": "p1", "outcome": "keep_planning" });
        let end = json!({ "event": "turn_end", "outcome": "cancelled" });
        let open = |events: &[&Value]| open_plan(&events.iter().map(|e| (*e).clone()).collect::<Vec<_>>()).map(|p| p.id);
        assert_eq!(open(&[&said, &end]), None);
        assert_eq!(open(&[&said, &plan("p1"), &end]).as_deref(), Some("p1"));
        assert_eq!(open(&[&said, &plan("p1"), &decided, &end]), None);
        assert_eq!(open(&[&said, &plan("p1"), &decided, &plan("p2"), &end]).as_deref(), Some("p2"));
        assert_eq!(open(&[&said, &plan("p1"), &end, &said, &end]), None);
        let whole = open_plan(&[plan("p1")]).unwrap();
        assert_eq!((whole.title.as_str(), whole.plan.as_str(), whole.path.as_str()), ("T", "1. a", "p.md"));
    }

    #[test]
    fn only_commands_are_answered_before_they_are_done() {
        for text in ["!git status", " ! dir", "/status", "/compact", "/new", "/import all", "/crew list", "/model fast"] {
            assert!(is_command(text), "{text}");
        }
        for text in ["hi", "/goal ship it", "/plan add a mode", "/init", "/review the parser", "/crew run fix it", "/my-own-command", "/home/me is a folder", ""] {
            assert!(!is_command(text), "{text}");
        }
    }

    #[tokio::test]
    async fn a_message_that_comes_again_gets_the_same_answer() {
        let id = format!("chat {}", uuid::Uuid::new_v4());
        let told = std::sync::atomic::AtomicUsize::new(0);
        let deliver = || async {
            let n = told.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            json!(n)
        };
        // Also when the first is still being taken in.
        let (first, second) = (sent(id.clone()), sent(id.clone()));
        let (a, b) = tokio::join!(first.get_or_init(deliver), second.get_or_init(deliver));
        assert_eq!((a, b), (&json!(0), &json!(0)));
        assert_eq!(sent(id).get_or_init(deliver).await, &json!(0));
        assert_eq!(sent(format!("chat {}", uuid::Uuid::new_v4())).get_or_init(deliver).await, &json!(1));
        // It does not grow without end.
        for n in 0..600 {
            sent(format!("many {n}"));
        }
        assert!(SENT.lock().unwrap().len() <= 500);
    }

    #[tokio::test]
    async fn who_comes_last_gets_a_place() {
        let strangers = Arc::new(Strangers::default());
        let here = |s: &Arc<Strangers>| s.here.lock().unwrap().iter().map(|s| (s.id, s.ip)).collect::<Vec<_>>();
        let ip = |n: u8| IpAddr::from([192, 168, 1, n]);
        let mut places = vec![strangers.enter(ip(1))];
        // One address fills its places again and again: only its own oldest go.
        for _ in 0..STRANGERS_OF_ONE * 3 {
            places.push(strangers.enter(ip(66)));
        }
        assert_eq!(here(&strangers).len(), 1 + STRANGERS_OF_ONE);
        assert_eq!(here(&strangers)[0].1, ip(1));
        assert_eq!(here(&strangers).last().unwrap().0, places.last().unwrap().0.id);
        // Whoever has to go hears it, the others do not.
        assert!(places[1].1.try_recv().is_err_and(|e| e == oneshot::error::TryRecvError::Closed));
        for i in [0, places.len() - 1] {
            assert!(places[i].1.try_recv().is_err_and(|e| e == oneshot::error::TryRecvError::Empty), "{i}");
        }
        // Many addresses together: the one with the most of them makes room.
        for n in 100..=200 {
            places.push(strangers.enter(ip(n)));
        }
        let now = here(&strangers);
        assert_eq!(now.len(), STRANGERS);
        assert!(now.iter().any(|(_, at)| *at == ip(200)));
        // A connection that is over leaves its place, also one that lost it.
        drop(places);
        assert!(here(&strangers).is_empty());
    }
}
