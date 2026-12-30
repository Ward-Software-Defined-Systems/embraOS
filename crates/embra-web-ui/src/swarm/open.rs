//! The page while this instance is in no epoch: the swarm switched off,
//! its service coming up or not kept, and, switched on, the machines
//! heard on the network with the form an epoch is formed with.

use embra_tools_core::swarm::{Peer, This};
use embra_tools_core::swarm_page::{Ask, Control, Form, controls, form_ask, invitable, peer_word, short_id, span};
use leptos::prelude::*;

use super::{Act, Page};

/// Before the feed's first word, and while the service comes up.
#[component]
pub fn Connecting() -> impl IntoView {
    let page = expect_context::<Page>();
    let line = move || match page.with(|feed| (feed.live, feed.service.clone())) {
        None => "Connecting to the web console\u{2026}",
        Some((true, _)) => "The swarm service is starting: it has no certificate of its own yet, or no intelligence is attached to it.",
        Some((false, service)) if service == "starting" => "The swarm service is starting\u{2026}",
        Some((false, _)) => "Waiting for the swarm service\u{2026}",
    };
    view! {
        <section class="sw-card sw-center">
            <p class="sw-lead">{line}</p>
        </section>
    }
}

/// The swarm is switched off: what switching it on does, and the switch.
#[component]
pub fn Off() -> impl IntoView {
    let page = expect_context::<Page>();
    let disabled = move || page.with(|feed| feed.service == "disabled").unwrap_or(false);
    view! {
        <section class="sw-card sw-center">
            <h2>"The swarm is switched off on this instance"</h2>
            <p>
                "embraOS-Epoch-Swarm is experimental. Switched on, this instance runs the swarm service: it says on its network that it is here, \
                with its name and its release, and it takes a link from an instance it is paired with. Several instances then work on one goal, \
                one of them leading. Each keeps its own soul, its own provider, its own tools and its own memory: nothing of an instance's memory \
                or workspace reaches another except what its intelligence writes in a message or in the epoch's ledger."
            </p>
            {move || if disabled() {
                view! { <p class="sw-note">"It is off for this boot: the kernel line says embra.swarm=0."</p> }.into_any()
            } else {
                view! {
                    <div class="sw-acts">
                        <Act control=Control { word: "on", label: "Switch the swarm on", sure: None, grave: false, ask: Ask::of("on") } />
                    </div>
                }.into_any()
            }}
        </section>
    }
}

/// The service was started and cannot be kept.
#[component]
pub fn Down() -> impl IntoView {
    let page = expect_context::<Page>();
    view! {
        <section class="sw-card sw-center">
            <h2>"The swarm service is not running"</h2>
            <p class="sw-bad">
                {move || match page.with(|feed| feed.reason.clone()).filter(|reason| !reason.is_empty()) {
                    Some(reason) => format!("It was started and could not be kept: {reason}."),
                    None => "It was started and could not be kept.".to_string(),
                }}
            </p>
            <p>"Switching the swarm off and on again starts it once more. Its log is /embra/ephemeral/embra-swarmd.log, which the system_logs tool reads."</p>
            <div class="sw-acts">
                <Act control=Control { word: "off", label: "Switch the swarm off", sure: Some("Switch it off on this instance"), grave: true, ask: Ask::confirmed("off") } />
            </div>
        </section>
    }
}

/// This instance as the others see it.
#[component]
pub fn ThisCard(this: Memo<This>) -> impl IntoView {
    view! {
        <section class="sw-card sw-this">
            <h2>"This instance"</h2>
            <dl class="sw-facts">
                <dt>"Name"</dt><dd>{move || this.with(|this| this.name.clone())}</dd>
                <dt>"Id"</dt><dd class="sw-mono" title=move || this.with(|this| this.id.clone())>{move || this.with(|this| short_id(&this.id))}</dd>
                <dt>"Reached at"</dt>
                <dd class="sw-mono">{move || this.with(|this| if this.address.is_empty() { "no address on a network yet".to_string() } else { this.address.clone() })}</dd>
                // An epoch's machines all run one build.
                <dt>"Build"</dt><dd class="sw-mono">{move || this.with(|this| embra_tools_core::swarm_page::build_shown(&this.build, &this.release))}</dd>
            </dl>
            {move || this.with(|this| this.open).then(|| view! {
                <p class="sw-good">"It takes an invitation now, from a machine it is not paired with too."</p>
            })}
        </section>
    }
}

/// One machine that is heard. `held`: an epoch is being formed, and the
/// form takes nothing more.
fn peer_row(peer: Peer, machines: RwSignal<Vec<String>>, held: Signal<bool>) -> impl IntoView {
    let id = StoredValue::new(peer.id.clone());
    let named = move || machines.with(|machines| id.with_value(|id| machines.contains(id)));
    let may = invitable(peer.standing);
    let toggle = move |_| {
        machines.update(|machines| {
            let id = id.get_value();
            match machines.iter().position(|held| *held == id) {
                Some(at) => {
                    machines.remove(at);
                }
                None => machines.push(id),
            }
        });
    };
    view! {
        <li class="sw-peer">
            <div class="sw-peer-main">
                <b class="sw-peer-name">{peer.name}</b>
                <span class="sw-mono sw-dim" title=peer.id.clone()>{short_id(&peer.id)}</span>
                <span class="sw-mono sw-dim">{peer.address}</span>
                <span class="sw-mono sw-dim">{if peer.build.is_empty() { peer.release } else { peer.build }}</span>
            </div>
            <div class="sw-peer-state">
                <span class="sw-state">{peer_word(peer.standing)}</span>
                <button type="button" class="btn" prop:disabled=move || !may || held.get() aria-pressed=move || named().to_string() on:click=toggle>
                    {move || if named() { "Named for the epoch" } else { "Name for the epoch" }}
                </button>
            </div>
        </li>
    }
}

/// On, and in no epoch: this instance, the machines heard, the form.
#[component]
pub fn Open() -> impl IntoView {
    let page = expect_context::<Page>();
    let this = Memo::new(move |_| page.with(|feed| feed.state.this.clone()).unwrap_or_default());
    let peers = Memo::new(move |_| page.with(|feed| feed.state.peers.clone()).unwrap_or_default());
    let can = Memo::new(move |_| page.with(|feed| feed.state.can.clone()).unwrap_or_default());
    let note = Memo::new(move |_| page.with(|feed| feed.state.note.text.clone()).unwrap_or_default());

    let super::FormFields { name, goal, bound, machines, address, judge } = page.form;
    let lacks = RwSignal::new(None::<&'static str>);
    // Since when the brain forms an epoch and drafts its frame (0: none):
    // the form takes nothing then, and gives way to what is being done.
    let since = Memo::new(move |_| page.with(|feed| feed.state.this.forming_since_ms).unwrap_or(0));
    let drafting = move || since.get() > 0;
    let held = Signal::derive(move || page.busy.get() || drafting());

    // A machine that is named and heard no longer keeps its place: the
    // brain says so if it is still away when the epoch is formed.
    let shown_as = move |machine: &str| {
        peers.with(|peers| peers.iter().find(|peer| peer.id == machine).map(|peer| format!("{} ({})", peer.name, short_id(&peer.id)))).unwrap_or_else(|| {
            if machine.len() == 64 { format!("{} (not heard now)", short_id(machine)) } else { machine.to_string() }
        })
    };
    let add_address = move || {
        let typed = address.get_untracked().trim().to_string();
        if typed.is_empty() || typed.contains(char::is_whitespace) {
            return;
        }
        machines.update(|machines| {
            if !machines.contains(&typed) {
                machines.push(typed);
            }
        });
        address.set(String::new());
    };
    let step = move |by: i64| {
        let now = bound.get_untracked().trim().parse::<i64>().unwrap_or(0);
        bound.set((now + by).max(1).to_string());
    };
    let submit = move || {
        let form = Form { name: name.get_untracked(), goal: goal.get_untracked(), bound: bound.get_untracked(), machines: machines.get_untracked() };
        match form_ask(&form) {
            Ok(ask) => {
                lacks.set(None);
                page.ask(ask);
            }
            Err(what) => lacks.set(Some(what)),
        }
    };

    view! {
        <div class:sw-epoch=drafting>
        <div class="sw-cols">
            <div class="sw-col">
                <ThisCard this=this />
                // The epoch the brain says goes on, when nothing of it is on this machine.
                {move || this.with(|this| (!this.lost.is_empty()).then(|| embra_tools_core::swarm_page::lost_word(&this.lost))).map(|said| view! {
                    <section class="sw-card"><p class="sw-note">{said}</p></section>
                })}
                // The epoch the service holds apart (another build's), in its own words.
                {move || this.with(|this| (!this.not_taken_up.text.is_empty()).then(|| this.not_taken_up.text.clone())).map(|said| view! {
                    <section class="sw-card"><p class="sw-note">{said}</p></section>
                })}
                {move || embra_tools_core::swarm_page::note_shown(&note.get(), since.get()).then(|| view! {
                    <section class="sw-card"><p class="sw-note">{embra_tools_core::swarm_page::NOTE_LEAD}" "{note.get()}</p></section>
                })}
                <section class="sw-card">
                    <h2>"Instances heard on this network"</h2>
                    {move || if peers.with(Vec::is_empty) {
                        view! {
                            <p class="sw-note">
                                "None yet. An instance is heard when its swarm is switched on and it is on this network segment. \
                                One that is not heard can be named by its address, or by its name under .local, below."
                            </p>
                        }.into_any()
                    } else {
                        view! { <ul class="sw-list">{peers.get().into_iter().map(|peer| peer_row(peer, machines, held)).collect_view()}</ul> }.into_any()
                    }}
                    <div class="sw-acts">
                        {move || controls(&can.get(), embra_tools_core::swarm::Phase::Idle, embra_tools_core::swarm::Role::None).into_iter().map(|control| view! { <Act control=control /> }).collect_view()}
                    </div>
                </section>
            </div>
            <div class="sw-col">
                // While the frame is drafted: what is being done, and for how long.
                {move || drafting().then(|| view! {
                    <section class="sw-card sw-drafting" role="status">
                        <h2>"This instance forms an epoch"</h2>
                        <p class="sw-lead">"Its intelligence drafts the epoch's frame, in a turn shown in the conversation beside this and on every console."</p>
                        // Its own text: the clock moves this line and nothing beside it.
                        <p class="sw-standing">"Drafting for "{move || span(page.now_ms(), since.get()).unwrap_or_else(|| "a moment".to_string())}"."</p>
                        <p class="sw-hint">"When the turn ends, the machines named are called and this instance's soul judges the charter. Stopping the turn forms nothing: the stop in the conversation, or Esc or /stop at a console."</p>
                    </section>
                })}
                <form class="sw-card sw-form" class:sw-hidden=drafting on:submit=move |e: leptos::ev::SubmitEvent| {
                    e.prevent_default();
                    submit();
                }>
                    <h2>"Form an epoch"</h2>
                    <p class="sw-note">"This instance leads it. Its intelligence drafts the epoch's first frame, each machine named is called, and each joins only after its own soul's judgment of the charter."</p>
                    <label class="sw-field">
                        <span>"Name (one word)"</span>
                        <input type="text" autocomplete="off" spellcheck="false" maxlength="64" prop:disabled=held prop:value=move || name.get() on:input=move |e| name.set(event_target_value(&e)) />
                    </label>
                    <label class="sw-field">
                        <span>"Goal"</span>
                        <textarea rows="4" maxlength="2000" prop:disabled=held prop:value=move || goal.get() on:input=move |e| goal.set(event_target_value(&e))></textarea>
                    </label>
                    <div class="sw-field">
                        <span id="sw-bound-label">"Bound: swarm turns an hour, for each instance"</span>
                        <div class="sw-stepper">
                            <button type="button" class="btn" aria-label="One fewer" prop:disabled=held on:click=move |_| step(-1)>"\u{2212}"</button>
                            <input type="text" inputmode="numeric" autocomplete="off" aria-labelledby="sw-bound-label" maxlength="6"
                                prop:disabled=held prop:value=move || bound.get() on:input=move |e| bound.set(event_target_value(&e)) />
                            <button type="button" class="btn" aria-label="One more" prop:disabled=held on:click=move |_| step(1)>"+"</button>
                        </div>
                        <p class="sw-hint">"Nothing is filled in: the number is yours. Work past it waits for the next free slot."</p>
                    </div>
                    <div class="sw-field">
                        <span>"Machines, in the order the lead passes in after this instance"</span>
                        {move || if machines.with(Vec::is_empty) {
                            view! { <p class="sw-hint">"None named yet: name one from the list, by its address or by its name under .local."</p> }.into_any()
                        } else {
                            let count = machines.with(Vec::len);
                            view! {
                                <ol class="sw-order">
                                    {machines.get().into_iter().enumerate().map(|(at, machine)| {
                                        let label = shown_as(&machine);
                                        let swap = move |with: usize| machines.update(|machines| machines.swap(at, with));
                                        view! {
                                            <li>
                                                <span class="sw-order-name">{label}</span>
                                                <button type="button" class="btn ghost" prop:disabled=move || at == 0 || held.get() on:click=move |_| swap(at.saturating_sub(1))>"Earlier"</button>
                                                <button type="button" class="btn ghost" prop:disabled=move || at + 1 == count || held.get() on:click=move |_| swap((at + 1).min(count - 1))>"Later"</button>
                                                <button type="button" class="btn ghost" prop:disabled=held on:click=move |_| machines.update(|machines| { machines.remove(at); })>"Remove"</button>
                                            </li>
                                        }
                                    }).collect_view()}
                                </ol>
                            }.into_any()
                        }}
                        <div class="sw-inline">
                            <input type="text" autocomplete="off" spellcheck="false" maxlength="64" placeholder="192.0.2.17, 192.0.2.17:3400, 2001:db8::17, fe80::…%eth1 or orrery.local"
                                aria-label="The address, or the name under .local, of a machine that is not heard"
                                prop:disabled=held prop:value=move || address.get() on:input=move |e| address.set(event_target_value(&e))
                                on:keydown=move |e: leptos::ev::KeyboardEvent| {
                                    if e.key() == "Enter" {
                                        e.prevent_default();
                                        add_address();
                                    }
                                } />
                            <button type="button" class="btn" prop:disabled=held on:click=move |_| add_address()>"Name it"</button>
                        </div>
                    </div>
                    {move || lacks.get().map(|what| view! { <p class="sw-bad" role="alert">{what}</p> })}
                    <div class="sw-acts">
                        <button type="submit" class="btn" prop:disabled=held>"Form the epoch"</button>
                    </div>
                </form>
                <section class="sw-card sw-settings">
                    <h2>"This instance in a swarm"</h2>
                    <div class="sw-field">
                        <span>"Tools in a swarm turn"</span>
                        <div class="sw-acts">
                            <Act control=Control { word: "tools", label: "Read-only tools", sure: None, grave: false, ask: Ask::with_text("tools", "read-only") } row="read-only" />
                            <Act control=Control { word: "tools", label: "All tools", sure: None, grave: false, ask: Ask::with_text("tools", "all") } row="all" />
                            <Act control=Control { word: "tools", label: "What is set", sure: None, grave: false, ask: Ask::of("tools") } row="show" />
                        </div>
                    </div>
                    <div class="sw-field">
                        <span>"Memory in a swarm turn: what this instance's memory holds of the work, put before it"</span>
                        <div class="sw-acts">
                            <Act control=Control { word: "enrich", label: "On", sure: None, grave: false, ask: Ask::with_text("enrich", "on") } row="on" />
                            <Act control=Control { word: "enrich", label: "Off", sure: None, grave: false, ask: Ask::with_text("enrich", "off") } row="off" />
                            <Act control=Control { word: "enrich", label: "What is set", sure: None, grave: false, ask: Ask::of("enrich") } row="show" />
                        </div>
                    </div>
                    <div class="sw-field">
                        <span id="sw-judge-label">"The provider that judges a charter for this instance's soul, whichever model leads (none: the active one)"</span>
                        <div class="sw-inline">
                            <input type="text" autocomplete="off" spellcheck="false" maxlength="64" aria-labelledby="sw-judge-label"
                                prop:value=move || judge.get() on:input=move |e| judge.set(event_target_value(&e)) />
                            <button type="button" class="btn" prop:disabled=move || page.busy.get()
                                on:click=move |_| {
                                    let name = judge.get_untracked().trim().to_string();
                                    if !name.is_empty() && name != "none" {
                                        page.ask(Ask::with_text("judge", &name));
                                    }
                                }>
                                "Name it"
                            </button>
                        </div>
                        <div class="sw-acts">
                            <Act control=Control { word: "judge", label: "Name none", sure: None, grave: false, ask: Ask::with_text("judge", "none") } row="none" />
                            <Act control=Control { word: "judge", label: "What is set", sure: None, grave: false, ask: Ask::of("judge") } row="show" />
                        </div>
                    </div>
                    <div class="sw-acts">
                        <Act control=Control { word: "off", label: "Switch the swarm off", sure: Some("Switch it off on this instance"), grave: true, ask: Ask::confirmed("off") } />
                    </div>
                </section>
            </div>
        </div>
        // The turn that drafts the frame, as every console shows it.
        {move || drafting().then(|| view! { <div class="sw-col sw-col-pane"><crate::chat::ChatPane reading=false /></div> })}
        </div>
    }
}
