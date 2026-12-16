//! The greeter: the login screen in front of the desktop.
//!
//! The lock is the server's, not this screen's: nothing behind it answers
//! without the session cookie a login sets, and the desktop is not even built
//! until there is one, so no socket is opened and no key is forwarded.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::shell::Desktop;

/// The page: the greeter until the browser is logged in, then the desktop.
#[component]
pub fn Root() -> impl IntoView {
    // `None` while asking the server whether this browser is already in.
    let logged_in = RwSignal::new(None::<bool>);
    spawn_local(async move {
        // Only a refusal means the greeter. A backend that is down is the
        // desktop's to report, and it reloads once the backend is back.
        let response = fetch("/api/session", None).await.ok();
        // Behind a proxy with a home page, the panel offers the way there.
        if response
            .as_ref()
            .and_then(|r| r.headers().get("x-webland-home").ok().flatten())
            .is_some()
        {
            crate::scene::set_home();
        }
        let status = response.map(|r| r.status());
        logged_in.set(Some(status != Some(401)));
    });
    move || match logged_in.get() {
        None => ().into_any(),
        Some(true) => view! { <Desktop /> }.into_any(),
        Some(false) => view! { <Greeter logged_in=logged_in /> }.into_any(),
    }
}

#[component]
fn Greeter(logged_in: RwSignal<Option<bool>>) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let message = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);

    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        message.set(None);
        spawn_local(async move {
            let refused = log_in(&username.get_untracked(), &password.get_untracked()).await;
            if let Err(refused) = refused {
                message.set(Some(refused));
                password.set(String::new());
                busy.set(false);
            } else {
                logged_in.set(Some(true));
            }
        });
    };

    view! {
        <form class="greeter" on:submit=submit>
            <i class="fa-solid fa-lock greeter-icon"></i>
            <input type="text" placeholder="Username" autocomplete="username"
                   autofocus required bind:value=username prop:disabled=busy />
            <input type="password" placeholder="Password" autocomplete="current-password"
                   required bind:value=password prop:disabled=busy />
            <button type="submit" prop:disabled=busy>
                {move || if busy.get() { "Checking..." } else { "Log in" }}
            </button>
            <p class="greeter-message">{move || message.get()}</p>
        </form>
    }
}

/// Ask the server for a session. The cookie it sets is the browser's to keep;
/// all this sees is whether it was given.
async fn log_in(username: &str, password: &str) -> Result<(), String> {
    const DOWN: &str = "The server is not answering.";
    let form = web_sys::UrlSearchParams::new().map_err(|_| DOWN.to_owned())?;
    form.append("username", username);
    form.append("password", password);
    let response = fetch("/api/login", Some(&form))
        .await
        .map_err(|()| DOWN.to_owned())?;
    match response.status() {
        204 => Ok(()),
        401 => Err(String::from("Wrong username or password.")),
        429 => {
            let seconds = response
                .headers()
                .get("retry-after")
                .ok()
                .flatten()
                .unwrap_or_default();
            Err(format!(
                "Too many attempts. Try again in {seconds} seconds."
            ))
        }
        _ => Err(DOWN.to_owned()),
    }
}

/// A GET, or a form POST when there is a form.
async fn fetch(
    url: &str,
    form: Option<&web_sys::UrlSearchParams>,
) -> Result<web_sys::Response, ()> {
    let window = web_sys::window().ok_or(())?;
    let init = web_sys::RequestInit::new();
    if let Some(form) = form {
        init.set_method("POST");
        init.set_body(form);
    }
    JsFuture::from(window.fetch_with_str_and_init(url, &init))
        .await
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())
}
