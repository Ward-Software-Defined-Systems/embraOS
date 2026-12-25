//! The page of an epoch: where it stands, its members, and what passes
//! between them (the entries of their logs, the tasks those tell of, the
//! frame they share); and, once it is over, how it ended.

use embra_tools_core::swarm::{BUILT_IN_KINDS, Epoch as EpochFacts, FrameView, Link, Member, Phase, Role, Task, This, WireRow, kind_classes, kind_number};
use embra_tools_core::swarm_page::{
    Control, DATES_REFUSED, Layout, card_verdict_word, clock_word, controls, doing_word, end_word, expel_ask, frame_newest_first, ledger_word, link_word, may_expel, name_of, newest_first, phase_word,
    role_word, span, taken_back_word, task_word, to_whom,
};
use leptos::prelude::*;

use super::forming::{Charter, text_of};
use super::{Act, Page};

/// The entries the Wire tab draws: the newest, the newest on top. The page
/// holds more, and says under them how many are not drawn.
const WIRE_SHOWN: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    /// The conversation, where there is no room for it beside the rest.
    Talk,
    Members,
    Wire,
    Tasks,
    Frame,
    Charter,
}

impl Tab {
    const fn label(self) -> &'static str {
        match self {
            Tab::Talk => "Talk",
            Tab::Members => "Members",
            Tab::Wire => "Wire",
            Tab::Tasks => "Tasks",
            Tab::Frame => "Frame",
            Tab::Charter => "Charter",
        }
    }
}

/// A kind's chip: its mark, in its colour, and its word. The word says
/// the kind; the mark and the colour only repeat it.
fn kind_chip(kind: &str, n: Option<u32>) -> impl IntoView + use<> {
    let (colour, mark) = kind_classes(n);
    view! {
        <span class=format!("sw-kind {colour}")>
            <i class=format!("sw-mark {mark}") aria-hidden="true"></i>
            <span class="sw-kind-word">{kind.to_string()}</span>
        </span>
    }
}

fn member_card(member: Member, this: &This, bound: u32, can: &[String], page: Page) -> impl IntoView + use<> {
    let expel = may_expel(can, this, &member).then(|| {
        let control = Control { word: "expel", label: "Remove from the epoch", sure: Some("Remove it: it does not come back"), grave: true, ask: expel_ask(&member) };
        view! { <div class="sw-acts"><Act control=control row=member.n.to_string() /></div> }
    });
    let bad = member.link == Link::Lost || member.forked;
    // How long ago a member that is not heard was heard: the one text of the card that the clock moves.
    let (lost, seen_ms) = (member.link == Link::Lost, member.seen_ms);
    let seen = move || lost.then(|| span(page.now_ms(), seen_ms)).flatten().map(|seen| format!(", last heard {seen} ago"));
    view! {
        <li class="sw-card sw-member" id=super::card_id(member.n) tabindex="-1" class:bad=bad class:out={member.link == Link::Out} class:leads={member.role == Role::Leader}>
            <div class="sw-member-head">
                <b class="sw-peer-name">{member.name.clone()}</b>
                <span class="sw-state">{role_word(member.role)}</span>
            </div>
            <dl class="sw-facts">
                <dt>"Link"</dt>
                <dd>{link_word(member.link)}{seen}</dd>
                <dt>"Intelligence"</dt><dd>{doing_word(member.doing)}</dd>
                <dt>"Swarm turns"</dt><dd>{format!("{} of {bound} this hour", member.turns_hour)}</dd>
                {member.verdict.as_ref().map(|verdict| view! { <dt>"Charter"</dt><dd>{card_verdict_word(member.link, verdict.word)}</dd> })}
            </dl>
            {(member.link == Link::Up).then(|| clock_word(member.clock_min)).flatten().map(|said| view! { <p class="sw-note">{said}</p> })}
            {member.paused.then(|| view! { <p class="sw-note">"Its operator holds its swarm turns."</p> })}
            {member.says_gone.then(|| view! { <p class="sw-note">"It says the leader is gone."</p> })}
            {member.forked.then(|| view! { <p class="sw-bad">"Its log has two histories: nothing it writes is in effect."</p> })}
            {member.dates_refused.then(|| view! { <p class="sw-bad">{DATES_REFUSED}</p> })}
            {expel}
        </li>
    }
}

fn wire_row(row: WireRow, members: &[Member]) -> impl IntoView + use<> {
    let refused = !row.refused.is_empty();
    // A record of the epoch's own (a key, a pause, the end) is its author's, and for nobody.
    let route = if row.work { format!("{} to {}", name_of(members, row.from), to_whom(members, &row.to)) } else { format!("{}: a record of the epoch's own", name_of(members, row.from)) };
    view! {
        <li class="sw-wire-row" class:refused=refused class:own={!row.work}>
            <div class="sw-wire-head">
                <span class="sw-mono sw-dim">{row.id.clone()}</span>
                {kind_chip(&row.kind, row.n)}
                <span class="sw-route">{route}</span>
                {(!row.re.is_empty()).then(|| view! { <span class="sw-dim">"answers "<span class="sw-mono">{row.re.clone()}</span></span> })}
            </div>
            {(!row.text.is_empty()).then(|| view! { <p class="sw-wire-text">{row.text.clone()}</p> })}
            {row.cut.then(|| view! { <span class="sw-dim">{format!("Its first lines: {} bytes in all.", row.bytes)}</span> })}
            {refused.then(|| view! { <p class="sw-bad">"Not in effect: "{row.refused.clone()}</p> })}
        </li>
    }
}

fn task_row(task: Task, members: &[Member]) -> impl IntoView + use<> {
    let state = match task.state {
        embra_tools_core::swarm::TaskState::Open => "sw-state open",
        embra_tools_core::swarm::TaskState::Reported | embra_tools_core::swarm::TaskState::Answered => "sw-state good",
        embra_tools_core::swarm::TaskState::Declined => "sw-state warn",
    };
    // What became of it with each member it was given to, where that is
    // more than its state says.
    let by_member = embra_tools_core::swarm_page::task_answers_line(&task, members);
    view! {
        <li class="sw-task">
            <span class="sw-mono sw-dim">{task.id.clone()}</span>
            <span class="sw-task-title">{task.title.clone()}</span>
            <span class="sw-dim">"for "{to_whom(members, &task.to)}</span>
            <span class=state>{task_word(task.state)}</span>
            {by_member.map(|line| view! { <span class="sw-dim sw-task-answers">{line}</span> })}
        </li>
    }
}

/// The frame as its tab shows it, newest first (`frame_newest_first`):
/// the kinds of message the frame added, then the built-in ones every
/// epoch has from its start; the shared terms.
fn frame_view(frame: &FrameView, members: &[Member]) -> impl IntoView + use<> {
    view! {
        <div class="sw-frame">
            <p class="sw-dim">{format!("Version {}", frame.version)}</p>
            <h3>"Kinds of message"</h3>
            <ul class="sw-list">
                {frame.kinds.iter().map(|kind| view! {
                    <li class="sw-frame-row">
                        {kind_chip(&kind.name, Some(kind.n))}
                        <span>{kind.meaning.clone()}</span>
                        <span class="sw-dim">
                            {format!(
                                "from {}; {}; at most {} bytes; proposed by {}",
                                if kind.leader_only { "the leader" } else { "anyone" },
                                if kind.answered { "answered" } else { "not answered" },
                                kind.max_bytes,
                                name_of(members, kind.by)
                            )}
                        </span>
                    </li>
                }).collect_view()}
                <li class="sw-frame-row">
                    <span class="sw-kinds">{BUILT_IN_KINDS.iter().map(|kind| kind_chip(kind, kind_number(kind, None))).collect_view()}</span>
                    <span class="sw-dim">"Every epoch has these."</span>
                </li>
            </ul>
            <h3>"Shared terms"</h3>
            {if frame.terms.is_empty() {
                view! { <p class="sw-note">"None yet."</p> }.into_any()
            } else {
                view! {
                    <dl class="sw-terms">
                        {frame.terms.iter().map(|term| view! {
                            <dt>{term.name.clone()}</dt>
                            <dd>{term.meaning.clone()}" "<span class="sw-dim">{format!("(proposed by {})", name_of(members, term.by))}</span></dd>
                        }).collect_view()}
                    </dl>
                }.into_any()
            }}
        </div>
    }
}

/// What the head says of the epoch's standing, under its name.
fn standing_line(epoch: &EpochFacts, this: &This, phase: Phase, now_ms: u64) -> String {
    let mut parts = vec![
        format!("This instance: {}", role_word(this.role)),
        phase_word(phase).to_string(),
        format!("term {}", epoch.term),
        format!("{} swarm turns an hour for each instance", epoch.bound),
    ];
    if let Some(running) = span(now_ms, epoch.started_ms) {
        parts.push(format!("formed {running} ago"));
    }
    parts.join(" \u{00b7} ")
}

/// The epoch runs, is paused, or this instance takes no swarm turn in it.
#[component]
pub fn Epoch(layout: RwSignal<Layout>) -> impl IntoView {
    let page = expect_context::<Page>();
    let epoch = Memo::new(move |_| page.with(|feed| feed.state.epoch.clone()).flatten());
    let this = Memo::new(move |_| page.with(|feed| feed.state.this.clone()).unwrap_or_default());
    let phase = Memo::new(move |_| page.with(|feed| feed.state.phase).unwrap_or_default());
    let members = Memo::new(move |_| page.with(|feed| feed.state.members.clone()).unwrap_or_default());
    let can = Memo::new(move |_| page.with(|feed| feed.state.can.clone()).unwrap_or_default());
    let wire = Memo::new(move |_| page.with(|feed| (feed.state.wire.clone(), feed.state.wire_dropped)).unwrap_or_default());
    let tasks = Memo::new(move |_| page.with(|feed| (feed.state.tasks.clone(), feed.state.tasks_dropped)).unwrap_or_default());
    let frame = Memo::new(move |_| page.with(|feed| feed.state.frame.clone()).unwrap_or_default());
    let tab = RwSignal::new(Tab::Wire);
    let narrow = move || layout.get() == Layout::Narrow;
    // The members and the conversation each have a column of their own
    // where there is room for one, and are tabs where there is not.
    let shown = move || match (tab.get(), narrow()) {
        (Tab::Members | Tab::Talk, false) => Tab::Wire,
        (tab, _) => tab,
    };
    // A member's conversation is the epoch's, written by the swarm: it is read here.
    let reading = Signal::derive(move || this.with(|this| this.role != Role::Leader));
    let tabs = move || {
        let all = [Tab::Talk, Tab::Members, Tab::Wire, Tab::Tasks, Tab::Frame, Tab::Charter];
        all.into_iter()
            .filter(|tab| narrow() || !matches!(tab, Tab::Members | Tab::Talk))
            .map(|each| {
                view! {
                    <button type="button" class="sw-tab" role="tab" aria-selected=move || (shown() == each).to_string() on:click=move |_| tab.set(each)>
                        {each.label()}
                        {move || match each {
                            Tab::Members => Some(members.with(|members| embra_tools_core::swarm_page::members_in(members))),
                            Tab::Tasks => Some(tasks.with(|tasks| tasks.0.iter().filter(|task| task.state == embra_tools_core::swarm::TaskState::Open).count())),
                            _ => None,
                        }
                        .map(|count| view! { <span class="count">{count}</span> })}
                    </button>
                }
            })
            .collect_view()
    };
    let member_cards = move || {
        let (this, can, bound) = (this.get(), can.get(), epoch.with(|epoch| epoch.as_ref().map_or(0, |epoch| epoch.bound)));
        view! { <ul class="sw-members">{members.get().into_iter().map(|member| member_card(member, &this, bound, &can, page)).collect_view()}</ul> }
    };

    view! {
        <div class="sw-epoch">
            <div class="sw-epoch-main">
            <section class="sw-card sw-head">
                {move || epoch.get().map(|epoch| view! {
                    <h2>{epoch.name.clone()}" "<span class="sw-mono sw-dim">{epoch.id.clone()}</span></h2>
                })}
                // Its own text: the clock moves this line and nothing beside it.
                <p class="sw-standing">{move || epoch.with(|epoch| epoch.as_ref().map(|epoch| standing_line(epoch, &this.get(), phase.get(), page.now_ms())))}</p>
                {move || epoch.get().map(|epoch| view! { <p class="sw-goal">{text_of(&epoch.goal)}</p> })}
                {move || match phase.get() {
                    Phase::Paused => Some("The leader paused the epoch's work: no swarm turn is taken on any instance until it is resumed."),
                    Phase::Suspended => Some("This instance takes no swarm turn now: its operator holds them, or no intelligence is attached to its swarm service. Work for it waits."),
                    _ => None,
                }
                .map(|line| view! { <p class="sw-note">{line}</p> })}
                // An epoch taken back after this machine's swarm directory was lost, from whom.
                {move || epoch.get().and_then(|epoch| epoch.taken_from.map(|from| (from, epoch.reading_log))).map(|(from, reading)| {
                    let said = members.with(|members| taken_back_word(&name_of(members, from), reading));
                    view! { <p class="sw-note">{said}</p> }
                })}
                // The epoch's ledger, in a line; and why the end this instance asked for was not written.
                {move || epoch.get().and_then(|epoch| epoch.ledger).map(|ledger| view! {
                    <p class="sw-note">{ledger_word(&ledger)}</p>
                    {(!ledger.refused.text.is_empty()).then(|| view! { <p class="sw-bad">{text_of(&ledger.refused)}</p> })}
                })}
                {move || this.with(|this| this.held).then(|| view! {
                    <p class="sw-bad">"This instance leads and no majority of the members follows it: it sends nothing a leader alone may send until one does."</p>
                })}
                <div class="sw-acts">
                    {move || controls(&can.get(), phase.get(), this.with(|this| this.role)).into_iter().map(|control| view! { <Act control=control /> }).collect_view()}
                </div>
            </section>
            <div class="sw-cols">
                {move || (!narrow()).then(|| view! { <div class="sw-col sw-col-members"><super::stage::Stage />{member_cards}</div> })}
                <div class="sw-col sw-col-tabs">
                    <div class="sw-tabs" role="tablist">{tabs}</div>
                    <section class="sw-card sw-tab-body" role="tabpanel" class:sw-hidden=move || shown() == Tab::Talk>
                        {move || match shown() {
                            // The conversation is drawn beside this, once, and shown in this tab's place.
                            Tab::Talk => ().into_any(),
                            Tab::Members => view! { <super::stage::Stage />{member_cards} }.into_any(),
                            // Newest first, each list: a row that arrives goes on top, and what is not drawn is counted under the list.
                            Tab::Wire => {
                                let (rows, dropped) = wire.get();
                                let members = members.get();
                                if rows.is_empty() {
                                    view! { <p class="sw-note">"Nothing has passed between the members yet."</p> }.into_any()
                                } else {
                                    let (rows, hidden) = newest_first(rows, WIRE_SHOWN, dropped);
                                    view! {
                                        <ol class="sw-list sw-wire">{rows.into_iter().map(|row| wire_row(row, &members)).collect_view()}</ol>
                                        {(hidden > 0).then(|| view! { <p class="sw-dim">{format!("{hidden} earlier entries are not shown here. The intelligence reads all of them with swarm_status.")}</p> })}
                                    }.into_any()
                                }
                            }
                            Tab::Tasks => {
                                let (list, dropped) = tasks.get();
                                let members = members.get();
                                if list.is_empty() {
                                    view! { <p class="sw-note">"The leader has handed out no task that these entries tell of."</p> }.into_any()
                                } else {
                                    let (list, hidden) = newest_first(list, usize::MAX, dropped);
                                    view! {
                                        <ul class="sw-list">{list.into_iter().map(|task| task_row(task, &members)).collect_view()}</ul>
                                        {(hidden > 0).then(|| view! { <p class="sw-dim">{format!("{hidden} earlier tasks are not listed.")}</p> })}
                                    }.into_any()
                                }
                            }
                            Tab::Frame => frame_view(&frame_newest_first(&frame.get()), &members.get()).into_any(),
                            Tab::Charter => view! { <Charter open=true /> }.into_any(),
                        }}
                    </section>
                </div>
            </div>
            </div>
            // The conversation, beside all of the above for the window's whole
            // height: mounted once for the epoch's view, so that its timeline
            // lives while another tab is shown.
            <div class="sw-col sw-col-pane" class:sw-hidden=move || narrow() && shown() != Tab::Talk>
                <crate::chat::ChatPane reading=reading />
            </div>
        </div>
    }
}

/// The epoch is over and not put away yet.
#[component]
pub fn Ended() -> impl IntoView {
    let page = expect_context::<Page>();
    let epoch = Memo::new(move |_| page.with(|feed| feed.state.epoch.clone()).flatten());
    let this = Memo::new(move |_| page.with(|feed| feed.state.this.clone()).unwrap_or_default());
    let members = Memo::new(move |_| page.with(|feed| feed.state.members.clone()).unwrap_or_default());
    let can = Memo::new(move |_| page.with(|feed| feed.state.can.clone()).unwrap_or_default());
    let tasks = Memo::new(move |_| page.with(|feed| feed.state.tasks.clone()).unwrap_or_default());
    let frame = Memo::new(move |_| page.with(|feed| feed.state.frame.clone()).unwrap_or_default());
    view! {
        <div class="sw-cols">
            <div class="sw-col">
                <section class="sw-card">
                    {move || match epoch.get() {
                        Some(epoch) => {
                            let lasted = (epoch.ended_ms > 0).then(|| span(epoch.ended_ms, epoch.started_ms)).flatten();
                            let left = epoch.end == embra_tools_core::swarm::End::None;
                            view! {
                                <h2>{format!("The epoch {} is over for this instance", epoch.name)}</h2>
                                <dl class="sw-facts">
                                    <dt>"How"</dt>
                                    <dd>{if left { "this instance is no member of it any more".to_string() } else { end_word(epoch.end).to_string() }}</dd>
                                    {(!epoch.reason.text.is_empty()).then(|| view! { <dt>"What was said"</dt><dd>{text_of(&epoch.reason)}</dd> })}
                                    {lasted.map(|lasted| view! { <dt>"It lasted"</dt><dd>{lasted}</dd> })}
                                    {epoch.ledger.as_ref().map(|ledger| view! { <dt>"Ledger"</dt><dd>{ledger_word(ledger)}</dd> })}
                                    <dt>"Goal"</dt><dd class="sw-goal">{text_of(&epoch.goal)}</dd>
                                    <dt>"This instance"</dt><dd>{this.with(|this| role_word(this.role))}</dd>
                                </dl>
                            }.into_any()
                        }
                        None => view! { <h2>"The epoch is over"</h2> }.into_any(),
                    }}
                    <p class="sw-note">"Putting the epoch away frees this instance for the next one. Its logs stay on this machine."</p>
                    <div class="sw-acts">
                        {move || controls(&can.get(), Phase::Ended, this.with(|this| this.role)).into_iter().map(|control| view! { <Act control=control /> }).collect_view()}
                        // On the machine's own display: the way back to the console, which is a page of its own there.
                        {crate::kiosk().then(|| view! {
                            <button type="button" class="btn ghost" on:click=move |_| crate::login::kiosk_go("console", "")>"Back to the console"</button>
                        })}
                    </div>
                </section>
            </div>
            <div class="sw-col">
                <section class="sw-card">
                    <h2>"As it stood"</h2>
                    <dl class="sw-facts">
                        <dt>"Members"</dt>
                        <dd>{move || members.with(|members| embra_tools_core::swarm_page::members_line(members))}</dd>
                        <dt>"Tasks"</dt>
                        <dd>
                            {move || tasks.with(|tasks| embra_tools_core::swarm_page::tasks_line(tasks))}
                        </dd>
                        <dt>"Frame"</dt>
                        <dd>{move || frame.with(|frame| format!("version {}: {} shared terms, {} kinds of message beyond the built-in ones", frame.version, frame.terms.len(), frame.kinds.len()))}</dd>
                    </dl>
                </section>
                <Charter open=false />
            </div>
        </div>
    }
}
