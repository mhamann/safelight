//! WebSocket client for the Safelight server.
//!
//! One connection per page. Requests get a numeric id and resolve when the matching
//! response arrives; events are handed to a single listener. The connection reconnects
//! by itself (with backoff) and tells the app so it can refresh its views.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use futures_channel::oneshot;
use safelight_protocol::{
    ClientMessage, Event, PROTOCOL_VERSION, Request, Response, ServerMessage, decode, encode,
};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{BinaryType, MessageEvent, WebSocket};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    Disconnected,
}

type Pending = oneshot::Sender<Result<Response, String>>;

struct Conn {
    ws: Option<WebSocket>,
    open: bool,
    queue: Vec<Vec<u8>>,
    pending: HashMap<u32, Pending>,
    next_id: u32,
    retry_ms: i32,
    /// False after `stop()`: no reconnecting, no callbacks.
    active: bool,
    /// Identifies the current socket so handlers of an old one can't clobber state.
    generation: u32,
    on_event: Option<Rc<dyn Fn(Event)>>,
    on_status: Option<Rc<dyn Fn(Status)>>,
}

thread_local! {
    static CONN: RefCell<Conn> = RefCell::new(Conn {
        ws: None,
        open: false,
        queue: Vec::new(),
        pending: HashMap::new(),
        next_id: 1,
        retry_ms: 250,
        active: false,
        generation: 0,
        on_event: None,
        on_status: None,
    });
}

thread_local! {
    /// Whether this account may change things (from the handshake; view-only
    /// accounts may not).
    static CAN_EDIT: leptos::prelude::ArcRwSignal<bool> = leptos::prelude::ArcRwSignal::new(true);
}

/// Track this to know whether the signed-in account can edit.
pub fn can_edit() -> leptos::prelude::ArcRwSignal<bool> {
    CAN_EDIT.with(Clone::clone)
}

/// Install listeners and open the connection.
pub fn start(on_event: impl Fn(Event) + 'static, on_status: impl Fn(Status) + 'static) {
    CONN.with(|c| {
        let mut c = c.borrow_mut();
        c.on_event = Some(Rc::new(on_event));
        c.on_status = Some(Rc::new(on_status));
        c.active = true;
        c.retry_ms = 250;
    });
    connect();
}

/// Close the connection for good (e.g. after signing out) and fail pending requests.
pub fn stop() {
    let (ws, pending) = CONN.with(|c| {
        let mut c = c.borrow_mut();
        c.active = false;
        c.open = false;
        c.generation = c.generation.wrapping_add(1);
        c.on_event = None;
        c.on_status = None;
        c.queue.clear();
        (c.ws.take(), std::mem::take(&mut c.pending))
    });
    if let Some(ws) = ws {
        let _ = ws.close();
    }
    for (_, tx) in pending {
        let _ = tx.send(Err("signed out".into()));
    }
}

fn is_current(generation: u32) -> bool {
    CONN.with(|c| {
        let c = c.borrow();
        c.active && c.generation == generation
    })
}

fn status(s: Status) {
    let cb = CONN.with(|c| c.borrow().on_status.clone());
    if let Some(cb) = cb {
        cb(s);
    }
}

fn ws_url() -> String {
    let location = web_sys::window().expect("window").location();
    let scheme = if location.protocol().unwrap_or_default() == "https:" {
        "wss"
    } else {
        "ws"
    };
    format!("{scheme}://{}/ws", location.host().unwrap_or_default())
}

fn connect() {
    let generation = CONN.with(|c| {
        let mut c = c.borrow_mut();
        c.generation = c.generation.wrapping_add(1);
        c.active.then_some(c.generation)
    });
    let Some(generation) = generation else { return };
    status(Status::Connecting);
    let ws = match WebSocket::new(&ws_url()) {
        Ok(ws) => ws,
        Err(_) => {
            schedule_reconnect();
            return;
        }
    };
    ws.set_binary_type(BinaryType::Arraybuffer);

    let onopen = Closure::<dyn FnMut()>::new(move || {
        if !is_current(generation) {
            return;
        }
        let ready = CONN.with(|c| {
            let mut c = c.borrow_mut();
            c.open = true;
            c.retry_ms = 250;
            let ws = c.ws.clone();
            (ws, std::mem::take(&mut c.queue))
        });
        if let (Some(ws), queued) = ready {
            // Hello first, then anything requested while we were offline.
            let hello = encode(&ClientMessage {
                id: 0,
                request: Request::Hello {
                    protocol: PROTOCOL_VERSION,
                },
            });
            let _ = ws.send_with_u8_array(&hello);
            for bytes in queued {
                let _ = ws.send_with_u8_array(&bytes);
            }
        }
        status(Status::Connected);
    });
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();

    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if !is_current(generation) {
            return;
        }
        let bytes = js_sys::Uint8Array::new(&ev.data()).to_vec();
        match decode::<ServerMessage>(&bytes) {
            Ok(ServerMessage::Response {
                id: 0,
                body: Err(e),
            }) => {
                leptos::logging::error!("server rejected handshake: {e}");
            }
            Ok(ServerMessage::Response {
                id: 0,
                body: Ok(safelight_protocol::Response::Welcome { can_edit, .. }),
            }) => {
                use leptos::prelude::Set;
                CAN_EDIT.with(|c| c.set(can_edit));
            }
            Ok(ServerMessage::Response { id, body }) => {
                let tx = CONN.with(|c| c.borrow_mut().pending.remove(&id));
                if let Some(tx) = tx {
                    let _ = tx.send(body);
                }
            }
            Ok(ServerMessage::Event(event)) => {
                let cb = CONN.with(|c| c.borrow().on_event.clone());
                if let Some(cb) = cb {
                    cb(event);
                }
            }
            Err(e) => leptos::logging::error!("bad message from server: {e}"),
        }
    });
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    let onclose = Closure::<dyn FnMut()>::new(move || {
        if !is_current(generation) {
            return;
        }
        let pending = CONN.with(|c| {
            let mut c = c.borrow_mut();
            c.open = false;
            c.ws = None;
            std::mem::take(&mut c.pending)
        });
        for (_, tx) in pending {
            let _ = tx.send(Err("disconnected".into()));
        }
        status(Status::Disconnected);
        schedule_reconnect();
    });
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();

    CONN.with(|c| c.borrow_mut().ws = Some(ws));
}

fn schedule_reconnect() {
    if !CONN.with(|c| c.borrow().active) {
        return;
    }
    let delay = CONN.with(|c| {
        let mut c = c.borrow_mut();
        let d = c.retry_ms;
        c.retry_ms = (c.retry_ms * 2).min(5000);
        d
    });
    crate::util::set_timeout(delay, connect);
}

/// Send a request and wait for its response.
pub async fn request(request: Request) -> Result<Response, String> {
    let (tx, rx) = oneshot::channel();
    CONN.with(|c| {
        let mut c = c.borrow_mut();
        let id = c.next_id;
        c.next_id = c.next_id.wrapping_add(1).max(1);
        c.pending.insert(id, tx);
        let bytes = encode(&ClientMessage { id, request });
        match (&c.ws, c.open) {
            (Some(ws), true) => {
                let _ = ws.send_with_u8_array(&bytes);
            }
            _ => c.queue.push(bytes),
        }
    });
    rx.await.unwrap_or_else(|_| Err("disconnected".into()))
}

/// Fire-and-forget: send a request, log failures.
pub fn fire(req: Request) {
    leptos::task::spawn_local(async move {
        if let Err(e) = request(req).await {
            leptos::logging::error!("request failed: {e}");
        }
    });
}
