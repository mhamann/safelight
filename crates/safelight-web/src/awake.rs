//! Keeping the screen on: a phone that locks itself stops the page, and an upload with it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use js_sys::{Function, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::touch_slider::Listener;

type Lock = Rc<RefCell<Option<JsValue>>>;

/// The screen stays on while this is kept, where the browser can do that (over HTTPS).
/// Make it right in the tap that starts the work: iPhones only agree then.
pub struct Awake {
    lock: Lock,
    wanted: Rc<Cell<bool>>,
    _listener: Option<Listener<web_sys::Event>>,
}

/// Call `object.name(args)`.
fn call(object: &JsValue, name: &str, arg: Option<&str>) -> Option<JsValue> {
    let f: Function = Reflect::get(object, &name.into()).ok()?.dyn_into().ok()?;
    match arg {
        Some(a) => f.call1(object, &a.into()),
        None => f.call0(object),
    }
    .ok()
}

fn release(lock: &JsValue) {
    if let Some(p) = call(lock, "release", None).and_then(|p| p.dyn_into::<Promise>().ok()) {
        wasm_bindgen_futures::spawn_local(async move {
            let _ = JsFuture::from(p).await;
        });
    }
}

fn ask(lock: &Lock, wanted: &Rc<Cell<bool>>) {
    let promise = web_sys::window()
        .and_then(|w| Reflect::get(&w.navigator(), &"wakeLock".into()).ok())
        .filter(|l| !l.is_undefined())
        .and_then(|l| call(&l, "request", Some("screen")))
        .and_then(|p| p.dyn_into::<Promise>().ok());
    let Some(promise) = promise else { return };
    let (lock, wanted) = (lock.clone(), wanted.clone());
    wasm_bindgen_futures::spawn_local(async move {
        // (Refused on a low battery, for one: the work goes on without.)
        let Ok(got) = JsFuture::from(promise).await else {
            return;
        };
        if !wanted.get() {
            release(&got);
        } else if let Some(old) = lock.borrow_mut().replace(got) {
            release(&old);
        }
    });
}

impl Awake {
    pub fn new() -> Self {
        let (lock, wanted) = (Lock::default(), Rc::new(Cell::new(true)));
        ask(&lock, &wanted);
        // The browser lets go when the page is hidden; ask again when it's back.
        let document = web_sys::window().and_then(|w| w.document());
        let listener = document.map(|d| {
            let (lock, wanted, doc) = (lock.clone(), wanted.clone(), d.clone());
            Listener::new(
                &d,
                "visibilitychange",
                false,
                Box::new(move |_: web_sys::Event| {
                    if !doc.hidden() {
                        ask(&lock, &wanted);
                    }
                }),
            )
        });
        Self {
            lock,
            wanted,
            _listener: listener,
        }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.wanted.set(false);
        if let Some(lock) = self.lock.borrow_mut().take() {
            release(&lock);
        }
    }
}
