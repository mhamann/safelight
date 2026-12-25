//! Paired computers running `safelight agent` (see `safelight_protocol::agent`).
//!
//! - Pairing: an agent opens `/agent/pair` and is given a short code to show. Someone
//!   signed in (an editor) enters it under Devices → Add a computer; the agent is then
//!   stored (token hashed, like sessions) and handed its token over the same socket.
//!   Codes expire after 10 minutes and live only in memory.
//! - Control: a paired agent keeps `/agent/ws` open. The server calls it (list a folder,
//!   later: survey and send files) and relays the answers to the app. One connection per
//!   agent; a new one replaces the old.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use futures_util::{SinkExt, StreamExt};
use safelight_protocol::agent::{
    AGENT_PROTOCOL, AgentCall, AgentDown, AgentHello, AgentInfo, AgentReply, AgentUp, PairReply,
    PairRequest, normalize_code,
};
use safelight_protocol::{Event, Response, decode, encode};
use tokio::sync::{mpsc, oneshot};

use crate::AppState;
use crate::auth::{AuthUser, token_hash};

const CODE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_PENDING: usize = 16;
/// No look-alikes (0/O, 1/I/L) and no U (so codes don't spell much).
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 8;
/// Wrong codes allowed per window before pairing is refused for a while.
const MAX_WRONG_CODES: u32 = 10;
const PING_EVERY: Duration = Duration::from_secs(20);
/// An agent silent this long (no frame, not even a pong) is taken to be gone.
const SILENCE: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

struct Pending {
    code: String,
    request: PairRequest,
    created: Instant,
    serial: u64,
    approve: oneshot::Sender<PairReply>,
}

/// Reports a call's progress: `(done, total)`.
pub(crate) type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

struct Call {
    reply: oneshot::Sender<Result<AgentReply, String>>,
    progress: Option<Progress>,
}

struct Conn {
    serial: u64,
    name: String,
    hello: AgentHello,
    out: mpsc::Sender<Message>,
    calls: Mutex<HashMap<u32, Call>>,
    next_call: AtomicU32,
}

#[derive(Default)]
pub(crate) struct Agents {
    pending: Mutex<Vec<Pending>>,
    conns: Mutex<HashMap<i64, Arc<Conn>>>,
    serial: AtomicU64,
    wrong_codes: Mutex<(u32, Option<Instant>)>,
    /// Imports waiting for files on `/agent/upload`, by job token.
    pub(crate) uploads: Mutex<HashMap<String, Arc<crate::remote_import::Upload>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_code() -> String {
    let mut bytes = [0u8; CODE_LEN];
    getrandom::fill(&mut bytes).expect("OS random number generator");
    // (256 isn't a multiple of 30; the bias is irrelevant for a 10-minute code.)
    bytes
        .iter()
        .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

/// `K7QMX4PD` → `K7QM-X4PD`.
fn show_code(code: &str) -> String {
    format!("{}-{}", &code[..CODE_LEN / 2], &code[CODE_LEN / 2..])
}

impl Agents {
    fn online(&self, id: i64) -> Option<Arc<Conn>> {
        lock(&self.conns).get(&id).cloned()
    }

    /// The connected computers.
    pub(crate) fn all_online(&self) -> Vec<i64> {
        lock(&self.conns).keys().copied().collect()
    }

    pub(crate) fn is_online(&self, id: i64) -> bool {
        lock(&self.conns).contains_key(&id)
    }

    /// A connected computer's name.
    pub(crate) fn name_of(&self, id: i64) -> Option<String> {
        lock(&self.conns).get(&id).map(|c| c.name.clone())
    }
}

impl AppState {
    /// Paired computers, with which are connected now.
    pub(crate) async fn agent_list(self: &Arc<Self>) -> Result<Vec<AgentInfo>, String> {
        let records = self.read(|c| c.agents()).await?;
        Ok(records
            .into_iter()
            .map(|r| {
                let conn = self.agents.online(r.id);
                AgentInfo {
                    id: r.id,
                    online: conn.is_some(),
                    shared: conn.map(|c| c.hello.shared.clone()).unwrap_or_default(),
                    name: r.name,
                    platform: r.platform,
                    version: r.version,
                    last_seen_at: r.last_seen_at,
                }
            })
            .collect())
    }

    /// Ask a connected agent something, and wait (up to 30 s) for its answer.
    pub(crate) async fn call_agent(
        self: &Arc<Self>,
        id: i64,
        call: AgentCall,
    ) -> Result<AgentReply, String> {
        self.call_agent_with(id, call, CALL_TIMEOUT, None).await
    }

    /// [`Self::call_agent`], waiting up to `timeout`, with progress reports.
    pub(crate) async fn call_agent_with(
        self: &Arc<Self>,
        id: i64,
        call: AgentCall,
        timeout: Duration,
        progress: Option<Progress>,
    ) -> Result<AgentReply, String> {
        let conn = self
            .agents
            .online(id)
            .ok_or("that computer isn't connected")?;
        let call_id = conn.next_call.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&conn.calls).insert(
            call_id,
            Call {
                reply: tx,
                progress,
            },
        );
        let frame = encode(&AgentDown::Call { id: call_id, call });
        if conn.out.send(Message::Binary(frame.into())).await.is_err() {
            lock(&conn.calls).remove(&call_id);
            return Err("that computer disconnected".into());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err("that computer disconnected".into()),
            Err(_) => {
                lock(&conn.calls).remove(&call_id);
                Err("that computer didn't answer in time".into())
            }
        }
    }

    /// `PairAgent`: approve the computer showing `code`, as `user`.
    pub(crate) async fn pair_agent(
        self: &Arc<Self>,
        user: &AuthUser,
        code: &str,
    ) -> Result<Response, String> {
        {
            let mut wrong = lock(&self.agents.wrong_codes);
            if wrong.1.is_some_and(|t| t.elapsed() > CODE_TTL) {
                *wrong = (0, None);
            }
            if wrong.0 >= MAX_WRONG_CODES {
                return Err("Too many wrong codes; try again in a few minutes.".into());
            }
        }
        let code = normalize_code(code);
        let found = {
            let mut pending = lock(&self.agents.pending);
            pending.retain(|p| p.created.elapsed() < CODE_TTL && !p.approve.is_closed());
            pending
                .iter()
                .position(|p| p.code == code)
                .map(|i| pending.swap_remove(i))
        };
        let Some(found) = found else {
            let mut wrong = lock(&self.agents.wrong_codes);
            wrong.0 += 1;
            wrong.1.get_or_insert_with(Instant::now);
            return Err("No computer is waiting with that code. Check it, or run `safelight agent pair` again.".into());
        };
        let token = crate::auth::new_token();
        let hash = token_hash(&token);
        let (name, user_id) = (found.request.name.clone(), user.user_id);
        let (platform, version) = (
            found.request.platform.clone(),
            found.request.version.clone(),
        );
        let id = self
            .write(move |c| c.create_agent(&name, &hash, user_id, Some(&platform), Some(&version)))
            .await?;
        let name = found.request.name.clone();
        let paired = PairReply::Paired {
            agent_id: id,
            name: name.clone(),
            token,
        };
        if found.approve.send(paired).is_err() {
            // It stopped waiting in the meantime: don't keep a token nobody has.
            let _ = self.write(move |c| c.delete_agent(id)).await;
            return Err("That computer stopped waiting; run `safelight agent pair` again.".into());
        }
        tracing::info!(
            "paired computer {name:?} (agent {id}) for {}",
            user.username
        );
        self.emit(Event::AgentsChanged);
        Ok(Response::AgentPaired { id, name })
    }

    /// `ForgetAgent`: unpair, and hang up on it if connected.
    pub(crate) async fn forget_agent(self: &Arc<Self>, id: i64) -> Result<Response, String> {
        let deleted = self.write(move |c| c.delete_agent(id)).await?;
        if let Some(conn) = lock(&self.agents.conns).remove(&id) {
            let bye = encode(&AgentDown::Refused(
                "This computer was removed from Safelight; pair it again to reconnect.".into(),
            ));
            let _ = conn.out.try_send(Message::Binary(bye.into()));
            let _ = conn.out.try_send(Message::Close(None));
        }
        self.emit(Event::AgentsChanged);
        Ok(Response::Changed {
            count: deleted as u64,
        })
    }
}

// ---------------------------------------------------------------------------------------
// Pairing socket

pub(crate) async fn pair_socket(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> HttpResponse {
    // Agents aren't browsers; a page elsewhere has no business here.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(64 << 10)
        .on_upgrade(move |socket| pair_session(socket, state))
        .into_response()
}

async fn send(socket: &mut WebSocket, frame: &impl serde::Serialize) -> bool {
    socket
        .send(Message::Binary(encode(frame).into()))
        .await
        .is_ok()
}

async fn pair_session(mut socket: WebSocket, state: Arc<AppState>) {
    let request = match tokio::time::timeout(Duration::from_secs(10), socket.recv()).await {
        Ok(Some(Ok(Message::Binary(b)))) => decode::<PairRequest>(&b).ok(),
        _ => None,
    };
    let Some(mut request) = request else { return };
    if request.protocol != AGENT_PROTOCOL {
        let msg = format!(
            "This agent speaks a different version of Safelight (agent protocol {}, server {AGENT_PROTOCOL}); install the same release on both.",
            request.protocol
        );
        send(&mut socket, &PairReply::Refused(msg)).await;
        return;
    }
    request.name = request.name.trim().chars().take(64).collect();
    if request.name.is_empty() {
        request.name = "Computer".into();
    }
    let (approve, approved) = oneshot::channel();
    let serial = state.agents.serial.fetch_add(1, Ordering::Relaxed);
    let code = {
        let mut pending = lock(&state.agents.pending);
        pending.retain(|p| p.created.elapsed() < CODE_TTL && !p.approve.is_closed());
        if pending.len() >= MAX_PENDING {
            None
        } else {
            let code = loop {
                let c = new_code();
                if !pending.iter().any(|p| p.code == c) {
                    break c;
                }
            };
            pending.push(Pending {
                code: code.clone(),
                request,
                created: Instant::now(),
                serial,
                approve,
            });
            Some(code)
        }
    };
    let Some(code) = code else {
        send(
            &mut socket,
            &PairReply::Refused("Too many computers are waiting to pair; try again later.".into()),
        )
        .await;
        return;
    };
    let shown = PairReply::Code {
        code: show_code(&code),
        expires_s: CODE_TTL.as_secs() as u32,
    };
    if !send(&mut socket, &shown).await {
        forget_pending(&state, serial);
        return;
    }
    // Wait for approval, the code to expire, or the agent to give up.
    let mut approved = approved;
    let deadline = tokio::time::sleep(CODE_TTL);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            reply = &mut approved => {
                if let Ok(reply) = reply {
                    send(&mut socket, &reply).await;
                    let _ = socket.send(Message::Close(None)).await;
                }
                return;
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
            _ = &mut deadline => {
                send(&mut socket, &PairReply::Refused("The code expired; run `safelight agent pair` again.".into())).await;
                break;
            }
        }
    }
    forget_pending(&state, serial);
}

fn forget_pending(state: &AppState, serial: u64) {
    lock(&state.agents.pending).retain(|p| p.serial != serial);
}

// ---------------------------------------------------------------------------------------
// Control socket

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) async fn agent_socket(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> HttpResponse {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let hash = token_hash(token);
    let agent = match state.read(move |c| c.agent_by_token(&hash)).await {
        Ok(Some(a)) => a,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    ws.max_message_size(64 << 20)
        .on_upgrade(move |socket| agent_session(socket, state, agent))
        .into_response()
}

async fn agent_session(
    mut socket: WebSocket,
    state: Arc<AppState>,
    agent: safelight_catalog::agents::AgentRecord,
) {
    let hello = match tokio::time::timeout(Duration::from_secs(10), socket.recv()).await {
        Ok(Some(Ok(Message::Binary(b)))) => match decode::<AgentUp>(&b) {
            Ok(AgentUp::Hello(h)) => Some(h),
            _ => None,
        },
        _ => None,
    };
    let Some(hello) = hello else { return };
    if hello.protocol != AGENT_PROTOCOL {
        let msg = format!(
            "This agent runs Safelight {} (agent protocol {}); the server runs {} (protocol {AGENT_PROTOCOL}). Install the same release on both.",
            hello.version,
            hello.protocol,
            env!("CARGO_PKG_VERSION")
        );
        send(&mut socket, &AgentDown::Refused(msg)).await;
        return;
    }
    let id = agent.id;
    let (platform, version) = (hello.platform.clone(), hello.version.clone());
    let _ = state
        .write(move |c| c.agent_seen(id, &platform, &version))
        .await;
    if !send(
        &mut socket,
        &AgentDown::Welcome {
            agent_id: id,
            name: agent.name.clone(),
        },
    )
    .await
    {
        return;
    }

    let (out, mut out_rx) = mpsc::channel::<Message>(64);
    let serial = state.agents.serial.fetch_add(1, Ordering::Relaxed);
    let conn = Arc::new(Conn {
        serial,
        name: agent.name.clone(),
        hello,
        out,
        calls: Mutex::new(HashMap::new()),
        next_call: AtomicU32::new(1),
    });
    if let Some(old) = lock(&state.agents.conns).insert(id, conn.clone()) {
        // Reconnected (e.g. after a network change): the old socket is dead or dying.
        let _ = old.out.try_send(Message::Close(None));
    }
    tracing::info!("computer {:?} (agent {id}) connected", agent.name);
    state.emit(Event::AgentsChanged);
    // Catch up on its folders kept in the library (once it has said hello).
    let catch_up = state.clone();
    tokio::spawn(async move {
        catch_up.write_waiting_sidecars(id).await;
        catch_up.rescan_agent_roots(id).await;
    });

    let (mut sink, mut stream) = socket.split();
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        loop {
            let msg = tokio::select! {
                msg = out_rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                },
                _ = ping.tick() => Message::Ping(Default::default()),
            };
            let closing = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() || closing {
                break;
            }
        }
    });
    loop {
        let next = tokio::time::timeout(SILENCE, stream.next()).await;
        let msg = match next {
            Ok(Some(Ok(m))) => m,
            Ok(_) => break,
            Err(_) => {
                tracing::info!("computer {:?} (agent {id}) went silent", agent.name);
                break;
            }
        };
        match msg {
            Message::Binary(b) => match decode::<AgentUp>(&b) {
                Ok(AgentUp::Reply { id: call, body }) => {
                    if let Some(call) = lock(&conn.calls).remove(&call) {
                        let _ = call.reply.send(body);
                    }
                }
                Ok(AgentUp::Progress {
                    id: call,
                    done,
                    total,
                }) => {
                    let progress = lock(&conn.calls)
                        .get(&call)
                        .and_then(|c| c.progress.clone());
                    if let Some(p) = progress {
                        p(done, total);
                    }
                }
                Ok(AgentUp::Changed { root }) => {
                    let state = state.clone();
                    tokio::spawn(async move { state.agent_folder_changed(id, &root).await });
                }
                Ok(AgentUp::Hello(_)) => {}
                Err(e) => tracing::warn!("agent {id}: undecodable frame: {e}"),
            },
            Message::Close(_) => break,
            _ => {}
        }
        // Replaced or unpaired meanwhile: stop.
        if lock(&state.agents.conns)
            .get(&id)
            .is_none_or(|c| c.serial != serial)
        {
            break;
        }
    }
    writer.abort();
    let current = {
        let mut conns = lock(&state.agents.conns);
        let current = conns.get(&id).is_some_and(|c| c.serial == serial);
        if current {
            conns.remove(&id);
        }
        current
    };
    // Callers waiting on this connection get "disconnected".
    lock(&conn.calls).clear();
    if current {
        tracing::info!("computer {:?} (agent {id}) disconnected", agent.name);
        let (platform, version) = (conn.hello.platform.clone(), conn.hello.version.clone());
        let _ = state
            .write(move |c| c.agent_seen(id, &platform, &version))
            .await;
        state.emit(Event::AgentsChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_typeable() {
        for _ in 0..100 {
            let code = new_code();
            assert_eq!(code.len(), CODE_LEN);
            assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)));
            assert_eq!(normalize_code(&show_code(&code)), code);
        }
    }

    #[test]
    fn bearer_tokens_are_checked_for_shape() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer(&h), None);
        let token = "a".repeat(64);
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&h), Some(token.as_str()));
    }
}
