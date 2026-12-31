//! The swarm page (embraOS-Epoch-Swarm, experimental), served on a port
//! of its own at [`PATH`].
//!
//! Everything the page shows is the swarm feed (`/ws/swarm`, embra-web's
//! `swarm_feed.rs`), folded here by the reducer the web console folds it
//! with (`embra_tools_core::swarm::Feed`). Everything it asks is one
//! request, `POST /api/swarm`: `/swarm` in fields, answered with the
//! brain's sentence, which the page shows as it is. The page holds no
//! rule of the swarm: which control is drawn follows what the service
//! says may be done (`embra_tools_core::swarm_page`), and what is refused
//! is refused by the brain, in its words.
//!
//! Much of what is shown was written by other machines, some of it
//! before they were admitted to anything. It arrives cut and plain, and
//! it is put on the page as text: no view here sets markup from a field
//! of the feed, and none makes a link of one (embra-web's
//! `the_swarm_page_writes_what_other_machines_sent_as_text`).

mod epoch;
mod forming;
mod open;
mod socket;
mod stage;

use embra_tools_core::swarm::{Feed, View, view_of};
use embra_tools_core::swarm_page::{Answer, Ask, Control, Layout, Outcome, layout_for, said_of};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

/// The page's path on its door. embra-web serves the app there
/// (`embra_boot::web::SWARM_PATH`), and its
/// `the_swarm_pages_path_is_one_word_in_the_banner_the_server_and_the_page`
/// holds the two together.
pub const PATH: &str = "/embraOS_Epoch_Swarm";

/// What the page says of the last request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub outcome: Outcome,
    pub text: String,
}

/// What is typed into the form of an epoch. It is the page's and not the
/// form's own: the form is drawn again whenever the page comes back from
/// another view (the feed's socket connecting again is one), and what an
/// operator typed is not lost for that.
#[derive(Clone, Copy)]
pub struct FormFields {
    pub name: RwSignal<String>,
    pub goal: RwSignal<String>,
    pub bound: RwSignal<String>,
    /// The machines named, in their order: a machine heard by its whole
    /// id, one that is not heard by its address or by its name under
    /// `.local`.
    pub machines: RwSignal<Vec<String>>,
    pub address: RwSignal<String>,
    pub judge: RwSignal<String>,
}

/// The page's state, as every view reads it.
#[derive(Clone, Copy)]
pub struct Page {
    /// The feed, folded; none until its first message.
    pub feed: RwSignal<Option<Feed>>,
    pub said: RwSignal<Option<Said>>,
    /// A request is out: one at a time.
    pub busy: RwSignal<bool>,
    /// The control that was pressed once and asks to be pressed again.
    pub armed: RwSignal<Option<String>>,
    pub form: FormFields,
    /// The entries that arrived since the picture last drew, for it to
    /// play: the newest few, and none while no picture is there to take
    /// them. No view reads this; it tells nobody when it changes.
    pub arrivals: StoredValue<Vec<embra_tools_core::swarm::WireRow>>,
    /// The browser's clock, each second.
    tick: RwSignal<f64>,
    /// The machine's clock and the browser's at the feed's last word of
    /// the machine's.
    synced: RwSignal<(u64, f64)>,
}

impl Page {
    fn new() -> Self {
        Page {
            feed: RwSignal::new(None),
            said: RwSignal::new(None),
            busy: RwSignal::new(false),
            armed: RwSignal::new(None),
            form: FormFields {
                name: RwSignal::new(String::new()),
                goal: RwSignal::new(String::new()),
                bound: RwSignal::new(String::new()),
                machines: RwSignal::new(Vec::new()),
                address: RwSignal::new(String::new()),
                judge: RwSignal::new(String::new()),
            },
            arrivals: StoredValue::new(Vec::new()),
            tick: RwSignal::new(js_sys::Date::now()),
            synced: RwSignal::new((0, js_sys::Date::now())),
        }
    }

    /// The machine's clock now: its last word of it, and the time the
    /// browser counted since. A length of time on the page is told by
    /// the machine's clock, which the entries and the members' rows were
    /// stamped with; the browser only counts on from it. Whatever reads
    /// this is drawn again each second, so it is read by the one text
    /// that says a length of time and by nothing around it.
    pub fn now_ms(self) -> u64 {
        let (machine, browser) = self.synced.get();
        let since = (self.tick.get() - browser).max(0.0);
        machine + since as u64
    }

    /// Ask the brain one form. Its sentence is shown; while it is out
    /// nothing else is asked.
    pub fn ask(self, ask: Ask) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.armed.set(None);
        spawn_local(async move {
            let (outcome, text) = send(&ask).await;
            self.said.set(Some(Said { outcome, text }));
            self.busy.set(false);
        });
    }

    /// What a view reads of the folded state, tracked.
    pub fn with<T>(self, read: impl Fn(&Feed) -> T) -> Option<T> {
        self.feed.with(|feed| feed.as_ref().map(read))
    }
}

async fn send(ask: &Ask) -> (Outcome, String) {
    let request = match gloo_net::http::Request::post("/api/swarm").json(ask) {
        Ok(request) => request,
        Err(e) => return (Outcome::Failed, format!("Not sent: the request could not be built ({e}).")),
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => return (Outcome::Failed, format!("Not sent: the web console did not answer ({e}).")),
    };
    let status = response.status();
    // The console login ended this browser's session: the page shows the login.
    if status == 423 {
        crate::login::reload();
    }
    let answer = response.json::<Answer>().await.ok();
    said_of(status, answer.as_ref())
}

/// The window's width over the page's scale, as a layout.
fn layout_now() -> Layout {
    let width = web_sys::window().and_then(|win| win.inner_width().ok()).and_then(|width| width.as_f64()).unwrap_or(1280.0);
    layout_for(width, embra_tools_core::font::page_scale(crate::font::shown().size))
}

/// A page of this machine's other door: the same host, that door's port
/// as the browser reaches it (`other_door_port`: `here` and `there` are
/// the ports the OS listens on, and this page's own URL says how far a
/// forwarded port is from them). No token is in it: the cookie the web
/// console set is this host's, whatever the port. The host is the one
/// this page was reached at, and the path is the web console's own:
/// nothing of the feed is in the URL.
fn other_door(here: u16, there: u16, path: &str) -> Option<String> {
    let location = web_sys::window()?.location();
    let host = location.hostname().ok()?;
    let port = embra_tools_core::swarm_page::other_door_port(here, there, &location.port().ok()?)?;
    if host.is_empty() {
        return None;
    }
    // An IPv6 literal keeps its brackets in a URL; `hostname` has them.
    Some(format!("https://{host}:{port}{path}"))
}

/// The console's page, for the swarm page's link back to it.
fn console_url(status: &crate::status::StatusData) -> Option<String> {
    other_door(status.swarm_page.as_ref()?.port, status.console_page.as_ref()?.port, "/embraOS")
}

/// The swarm page, for a console page's link to it. None where the web
/// console names no such door, or says that the door is shut.
pub fn url_from_console(status: &crate::status::StatusData) -> Option<String> {
    let door = status.swarm_page.as_ref().filter(|door| door.open)?;
    other_door(status.console_page.as_ref()?.port, door.port, PATH)
}

/// A button for one control. One that asks twice shows what it will do
/// after the first press, with a way back beside it.
/// The id of member `n`'s card: what a click on its node in the picture
/// moves the focus to.
pub(super) fn card_id(n: u32) -> String {
    format!("sw-member-{n}")
}

#[component]
pub fn Act(control: Control, #[prop(optional, into)] row: String) -> impl IntoView {
    let page = expect_context::<Page>();
    let id = StoredValue::new(format!("{}:{row}", control.word));
    let ask = StoredValue::new(control.ask);
    let (label, sure, grave) = (control.label, control.sure, control.grave);
    let armed = move || page.armed.with(|armed| id.with_value(|id| armed.as_deref() == Some(id.as_str())));
    let press = move |_| {
        if sure.is_some() && !armed() {
            page.armed.set(Some(id.get_value()));
        } else {
            page.ask(ask.get_value());
        }
    };
    view! {
        <span class="sw-act" class:armed=armed>
            <button type="button" class="btn" class:danger=grave prop:disabled=move || page.busy.get() on:click=press>
                {move || if armed() { sure.unwrap_or(label) } else { label }}
            </button>
            {move || armed().then(|| view! {
                <button type="button" class="btn ghost" on:click=move |_| page.armed.set(None)>"Not now"</button>
            })}
        </span>
    }
}

/// The line that says how the last request ended.
#[component]
fn SaidLine() -> impl IntoView {
    let page = expect_context::<Page>();
    view! {
        <div class="sw-said" role="status" aria-live="polite">
            {move || page.said.get().map(|said| {
                let (class, lead) = match said.outcome {
                    Outcome::Done => ("sw-said-line done", ""),
                    Outcome::Refused => ("sw-said-line refused", "Not done. "),
                    Outcome::Failed => ("sw-said-line failed", "Not done. "),
                };
                view! {
                    <div class=class>
                        <span class="sw-said-text">{lead}{said.text}</span>
                        <button type="button" class="btn ghost" on:click=move |_| page.said.set(None)>"Dismiss"</button>
                    </div>
                }
            })}
            {move || page.busy.get().then(|| view! { <div class="sw-said-line asking">"Asking the intelligence\u{2026}"</div> })}
        </div>
    }
}

/// The swarm service's own word while it cannot store what it is handed:
/// over every view, since none of them shows that what this instance writes
/// waits here.
#[component]
fn StoreFault() -> impl IntoView {
    let page = expect_context::<Page>();
    let why = Memo::new(move |_| page.feed.with(|feed| feed.as_ref().filter(|feed| feed.live).map(|feed| feed.state.this.store_fault.text.clone()).unwrap_or_default()));
    view! {
        <div class="sw-said" role="status" aria-live="polite">
            {move || why.with(|why| (!why.is_empty()).then(|| embra_tools_core::swarm_page::store_fault_word(why))).map(|said| view! {
                <div class="sw-said-line failed"><span class="sw-said-text">{said}</span></div>
            })}
        </div>
    }
}

/// The swarm page on the machine's own display (`?kiosk=1`).
fn display_console(page: Page) {
    use embra_tools_core::swarm_page::{Go, came_by_itself, display_extra, swarm_display_goes};
    let by_itself = came_by_itself(&crate::search());
    let going = StoredValue::new(false);
    Effect::new(move |_| {
        let goes = page.feed.with(|feed| match feed {
            Some(feed) => swarm_display_goes(by_itself, feed.live, &embra_tools_core::swarm_page::Standing::of(&feed.state)),
            None => Go::Stay,
        });
        if goes == Go::ToConsole && !going.get_value() {
            going.set_value(true);
            crate::login::kiosk_go("console", "");
        }
    });
    // "Back to the console" in the display's menu: by hand, for this epoch.
    let back = Closure::<dyn Fn()>::new(move || {
        let epoch = page.feed.with_untracked(|feed| feed.as_ref().and_then(|feed| feed.state.epoch.as_ref().map(|epoch| epoch.id.clone()))).unwrap_or_default();
        crate::login::kiosk_go("console", &display_extra(false, &epoch));
    });
    if let Some(win) = web_sys::window() {
        let _ = js_sys::Reflect::set(&win, &JsValue::from_str("embraKioskOther"), back.as_ref());
    }
    back.forget();
}

/// The page.
#[component]
pub fn SwarmApp() -> impl IntoView {
    let status = crate::status::use_status();
    let page = Page::new();
    provide_context(page);
    socket::start(page);

    // The clock, each second; and the machine's, whenever the feed tells it.
    spawn_local(async move {
        loop {
            gloo_timers::future::TimeoutFuture::new(1_000).await;
            page.tick.set(js_sys::Date::now());
        }
    });
    Effect::new(move |_| {
        let machine = page.with(|feed| feed.state.now_ms).unwrap_or(0);
        if machine != page.synced.get_untracked().0 {
            page.synced.set((machine, js_sys::Date::now()));
        }
    });

    // The layout follows the window and the size of the page's text.
    let layout = RwSignal::new(layout_now());
    let on_resize = Closure::<dyn Fn()>::new(move || {
        let now = layout_now();
        if layout.get_untracked() != now {
            layout.set(now);
        }
    });
    if let Some(win) = web_sys::window() {
        let _ = win.add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref());
    }
    on_resize.forget();
    // A new size of the text arrives with a status answer.
    Effect::new(move |_| {
        let _ = status.with(|status| status.font_size);
        let now = layout_now();
        if layout.get_untracked() != now {
            layout.set(now);
        }
    });

    let theme_open = RwSignal::new(false);
    let font_open = RwSignal::new(false);
    let view_now = Memo::new(move |_| page.feed.with(|feed| view_of(feed.as_ref())));

    // The display console. A member's display came here by itself and goes
    // back by itself when this instance is no member of an epoch any more;
    // its operator's own way back, the display's menu, is kept for the
    // epoch it leaves.
    if crate::kiosk() {
        display_console(page);
    }

    view! {
        <div class="swarm" class:narrow=move || layout.get() == Layout::Narrow class:broad=move || layout.get() == Layout::Broad>
            <header class="sw-top">
                <div class="brand">
                    <img class="logo" src="/assets/embra-logo.png" alt="embraOS" />
                    <span class="wordmark">"embraOS"</span>
                    <span class="ver">{move || status.get().version.map(|v| format!("v{v}")).unwrap_or_default()}</span>
                </div>
                <h1 class="sw-title">"Epoch Swarm"<span class="sw-chip">"experimental"</span></h1>
                <div class="sw-top-acts">
                    {move || status.with(console_url).map(|url| view! {
                        <a class="btn ghost to-console" href=url>"The console"</a>
                    })}
                    <button type="button" class="btn ghost" on:click=move |_| theme_open.set(true)>"Theme"</button>
                    <button type="button" class="btn ghost" on:click=move |_| font_open.set(true)>"Font"</button>
                    {use_context::<crate::login::LoginSet>().is_some_and(|set| set.0).then(|| view! {
                        <button type="button" class="btn ghost" title="Lock every console now: each asks for the console passphrase"
                            on:click=move |_| crate::login::lock_now()>
                            "Lock"
                        </button>
                    })}
                </div>
            </header>
            <StoreFault />
            <SaidLine />
            <main class="sw-main">
                {move || match view_now.get() {
                    View::Connecting => view! { <open::Connecting /> }.into_any(),
                    View::Off => view! { <open::Off /> }.into_any(),
                    View::Down => view! { <open::Down /> }.into_any(),
                    View::Open => view! { <open::Open /> }.into_any(),
                    View::Forming => view! { <forming::Forming /> }.into_any(),
                    View::Invited => view! { <forming::Invited /> }.into_any(),
                    View::Epoch => view! { <epoch::Epoch layout=layout /> }.into_any(),
                    View::Ended => view! { <epoch::Ended /> }.into_any(),
                }}
            </main>
            {move || theme_open.get().then(|| view! { <crate::theme::ThemePicker open=theme_open /> })}
            {move || font_open.get().then(|| view! { <crate::font::FontPicker open=font_open /> })}
        </div>
    }
}
