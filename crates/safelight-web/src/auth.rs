//! Sign-in, first-run account setup, and sign-out. These talk plain HTTP (`/auth/*`)
//! because the session cookie has to be set by an HTTP response; everything else uses
//! the WebSocket, which the browser then opens with that cookie.

use js_sys::{JSON, Object, Reflect};
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Request, RequestInit};

/// Where the app is in the sign-in flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Checking,
    /// No accounts exist; this browser may create the first one.
    Setup,
    /// No accounts exist, but setup must happen on the server's own machine.
    SetupElsewhere,
    Login,
    SignedIn(String),
    /// The server couldn't be reached.
    Offline(String),
}

pub struct Status {
    pub authenticated: bool,
    pub username: Option<String>,
    pub setup_required: bool,
    pub setup_allowed: bool,
}

async fn fetch_json(
    method: &str,
    path: &str,
    body: Option<&JsValue>,
) -> Result<(u16, JsValue), String> {
    let err = |e: JsValue| e.as_string().unwrap_or_else(|| format!("{e:?}"));
    let init = RequestInit::new();
    init.set_method(method);
    if let Some(body) = body {
        init.set_body(&JSON::stringify(body).map_err(err)?.into());
    }
    let request = Request::new_with_str_and_init(path, &init).map_err(err)?;
    if body.is_some() {
        request
            .headers()
            .set("Content-Type", "application/json")
            .map_err(err)?;
    }
    let window = web_sys::window().ok_or("no window")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(err)?
        .dyn_into()
        .map_err(err)?;
    let status = response.status();
    let json = match response.json() {
        Ok(promise) if status != 204 => JsFuture::from(promise).await.unwrap_or(JsValue::NULL),
        _ => JsValue::NULL,
    };
    Ok((status, json))
}

fn field(v: &JsValue, key: &str) -> JsValue {
    Reflect::get(v, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED)
}

fn error_message(v: &JsValue, fallback: &str) -> String {
    field(v, "error")
        .as_string()
        .unwrap_or_else(|| fallback.to_owned())
}

pub async fn status() -> Result<Status, String> {
    let (code, v) = fetch_json("GET", "/auth/status", None).await?;
    if code != 200 {
        return Err(format!("server returned {code}"));
    }
    Ok(Status {
        authenticated: field(&v, "authenticated").as_bool().unwrap_or(false),
        username: field(&v, "username").as_string(),
        setup_required: field(&v, "setup_required").as_bool().unwrap_or(false),
        setup_allowed: field(&v, "setup_allowed").as_bool().unwrap_or(false),
    })
}

pub fn phase_for(s: &Status) -> Phase {
    match (s.authenticated, s.setup_required, s.setup_allowed) {
        (true, _, _) => Phase::SignedIn(s.username.clone().unwrap_or_default()),
        (false, true, true) => Phase::Setup,
        (false, true, false) => Phase::SetupElsewhere,
        (false, false, _) => Phase::Login,
    }
}

/// POST credentials to `/auth/login` or `/auth/setup`; returns the username on success.
async fn submit(path: &str, username: &str, password: &str) -> Result<String, String> {
    let body = Object::new();
    let _ = Reflect::set(&body, &"username".into(), &username.into());
    let _ = Reflect::set(&body, &"password".into(), &password.into());
    let (code, v) = fetch_json("POST", path, Some(&body)).await?;
    if code == 200 {
        Ok(field(&v, "username")
            .as_string()
            .unwrap_or_else(|| username.to_owned()))
    } else {
        Err(error_message(&v, &format!("Sign-in failed ({code}).")))
    }
}

pub async fn logout() {
    let _ = fetch_json("POST", "/auth/logout", None).await;
}

#[component]
pub fn AuthScreen(phase: RwSignal<Phase>) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let confirm = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let is_setup = move || phase.get() == Phase::Setup;

    let on_submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        let (user, pw) = (
            username.get_untracked().trim().to_owned(),
            password.get_untracked(),
        );
        let setup = phase.get_untracked() == Phase::Setup;
        if setup && pw != confirm.get_untracked() {
            error.set(Some("Passwords don't match.".into()));
            return;
        }
        busy.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let path = if setup { "/auth/setup" } else { "/auth/login" };
            match submit(path, &user, &pw).await {
                Ok(name) => {
                    password.set(String::new());
                    confirm.set(String::new());
                    phase.set(Phase::SignedIn(name));
                }
                Err(e) => {
                    error.set(Some(e));
                    password.set(String::new());
                }
            }
            busy.set(false);
        });
    };

    let text_input = |value: RwSignal<String>,
                      kind: &'static str,
                      placeholder: &'static str,
                      autocomplete: &'static str| {
        view! {
            <input
                type=kind
                placeholder=placeholder
                autocomplete=autocomplete
                required
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
            />
        }
    };

    view! {
        <div class="auth-screen">
            <div class="auth-card">
                <div class="brand">"Safelight"</div>
                {move || match phase.get() {
                    Phase::SetupElsewhere => view! {
                        <p class="auth-note">
                            "This library doesn't have an account yet. Create one on the computer running "
                            "Safelight (open it there in a browser), or run "
                            <code>"safelight user add <name>"</code> " on that machine."
                        </p>
                    }.into_any(),
                    Phase::Offline(_) => view! {
                        <p class="auth-note">"Can't reach the Safelight server right now. Trying again…"</p>
                    }.into_any(),
                    _ => view! {
                        <form on:submit=on_submit>
                            <p class="auth-note">
                                {move || if is_setup() {
                                    "Welcome! Create the account you'll use to sign in to this library."
                                } else {
                                    "Sign in to your library."
                                }}
                            </p>
                            {text_input(username, "text", "Username", "username")}
                            {text_input(password, "password", "Password",
                                if phase.get_untracked() == Phase::Setup { "new-password" } else { "current-password" })}
                            <Show when=is_setup>
                                {text_input(confirm, "password", "Repeat password", "new-password")}
                                <p class="auth-hint">"At least 8 characters."</p>
                            </Show>
                            <div class="auth-error">{move || error.get()}</div>
                            <button type="submit" class="primary" disabled=move || busy.get()>
                                {move || match (busy.get(), is_setup()) {
                                    (true, _) => "Working…",
                                    (false, true) => "Create account",
                                    (false, false) => "Sign in",
                                }}
                            </button>
                        </form>
                    }.into_any(),
                }}
            </div>
        </div>
    }
}
