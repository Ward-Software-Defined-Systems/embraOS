//! The page while an epoch is formed: on the instance that forms it, a
//! row for each machine it called; on an invited instance, the invitation,
//! the code both operators compare, and what its own soul made of the
//! charter.

use embra_tools_core::swarm::{Epoch, InviteStanding, Invitation, Phase, REASON_MAX, Role, Text, VerdictView, VerdictWord};
use embra_tools_core::swarm_page::{
    Control, accept_controls, code_ask, controls, judgment_line, judgment_word, leader_judgment_line, opening, short_id, shortened, spelled, standing_word, start_waits_for, verdict_word,
};
use leptos::prelude::*;

use super::{Act, Page};

/// The pairing code, large, with the two answers when this side's
/// operator is the one to compare it.
fn code_block(row: &Invitation) -> impl IntoView + use<> {
    if row.code.is_empty() {
        return None;
    }
    let asks = row.asks_code;
    let key = if row.peer.is_empty() { row.address.clone() } else { row.peer.clone() };
    let (same, differ) = (code_ask(row, true), code_ask(row, false));
    Some(view! {
        <div class="sw-code-box">
            <span class="sw-code-label">"Pairing code"</span>
            // Spelled for a reader of the screen, so that six digits are not read as one number.
            <span class="sw-code" aria-label=spelled(&row.code)>{row.code.clone()}</span>
            {asks.then(|| view! {
                <p class="sw-note">"The other machine's page shows a code too. They are the same only when nobody stands between the two machines."</p>
                <div class="sw-acts">
                    <Act control=Control { word: "code", label: "The two codes are the same", sure: None, grave: false, ask: same } row=format!("same:{key}") />
                    <Act control=Control { word: "code", label: "They differ", sure: Some("They differ: end this invitation"), grave: true, ask: differ } row=format!("differ:{key}") />
                </div>
            })}
        </div>
    })
}

/// A soul's judgment: its word, said in words, the reason, the lines of
/// the soul it touched, and who judged. `joined` is whether the instance
/// whose soul it is joined with it: a member's, or an invited machine's
/// that accepted, is said as how it joined; one not answered yet, and a
/// decline (its operator's, whose words open the reason, or the soul's
/// refusal), as what its soul made of the charter.
pub fn verdict_block(verdict: &VerdictView, joined: bool) -> impl IntoView + use<> {
    let class = match verdict.word {
        VerdictWord::Allow => "sw-verdict allow",
        VerdictWord::Escalate | VerdictWord::Unjudged | VerdictWord::NotHad | VerdictWord::NotAsked => "sw-verdict unsure",
        VerdictWord::Refuse => "sw-verdict refuse",
    };
    let judge = if verdict.judge.is_empty() { "No model judged.".to_string() } else { format!("Judged by {}.", verdict.judge) };
    view! {
        <div class=class>
            <b class="sw-verdict-word">{if joined { verdict_word(verdict.word) } else { judgment_word(verdict.word) }}</b>
            {(!verdict.reason.text.is_empty()).then(|| reason_block(&verdict.reason))}
            {(!verdict.lines.is_empty()).then(|| view! {
                <div class="sw-verdict-lines">
                    <span class="sw-dim">"The lines of the soul it touched:"</span>
                    <ul>{verdict.lines.iter().map(|line| view! { <li>{text_of(line)}</li> }).collect_view()}</ul>
                </div>
            })}
            <span class="sw-dim">{judge}</span>
        </div>
    }
}

/// A text of the feed, with a word where less of it is shown than there
/// was.
pub fn text_of(text: &Text) -> String {
    shortened(text)
}

/// A soul's reason: whole when it is short; a long one opens with its
/// first characters, and the whole is a press away.
fn reason_block(reason: &Text) -> impl IntoView + use<> {
    let whole = StoredValue::new(text_of(reason));
    match opening(&reason.text, REASON_MAX) {
        None => view! { <p class="sw-verdict-reason">{whole.get_value()}</p> }.into_any(),
        Some(start) => {
            let open = RwSignal::new(false);
            let start = StoredValue::new(format!("{start} \u{2026}"));
            view! {
                <p class="sw-verdict-reason">{move || if open.get() { whole.get_value() } else { start.get_value() }}</p>
                <button type="button" class="btn ghost sw-more" aria-expanded=move || open.get().to_string() on:click=move |_| open.update(|open| *open = !*open)>
                    {move || if open.get() { "Show less of the reason" } else { "Show the whole reason" }}
                </button>
            }
            .into_any()
        }
    }
}

/// The charter as an operator reads it before joining.
#[component]
pub fn Charter(#[prop(optional)] open: bool) -> impl IntoView {
    let page = expect_context::<Page>();
    let charter = Memo::new(move |_| page.with(|feed| feed.state.charter.clone()).unwrap_or_default());
    view! {
        {move || (!charter.with(|charter| charter.text.is_empty())).then(|| view! {
            <details class="sw-charter" open=open>
                <summary>"The charter"</summary>
                <pre class="sw-pre">{charter.with(text_of)}</pre>
            </details>
        })}
    }
}

/// What the charter proposes, in a few lines above its whole text.
fn proposal(epoch: &Epoch) -> impl IntoView + use<> {
    view! {
        <dl class="sw-facts">
            <dt>"Epoch"</dt><dd>{epoch.name.clone()}" "<span class="sw-mono sw-dim">{epoch.id.clone()}</span></dd>
            <dt>"Goal"</dt><dd class="sw-goal">{text_of(&epoch.goal)}</dd>
            <dt>"Bound"</dt><dd>{format!("{} swarm turns an hour for each instance; work past it waits", epoch.bound)}</dd>
        </dl>
    }
}

fn invitation_row(row: Invitation) -> impl IntoView {
    // A machine that was called by its address has no name until it answers: its address is its name then.
    let (who, address) = if row.name.is_empty() { (row.address.clone(), String::new()) } else { (row.name.clone(), row.address.clone()) };
    let failed = row.standing == InviteStanding::Failed;
    view! {
        <li class="sw-invitee" class:bad=failed>
            <div class="sw-peer-main">
                <b class="sw-peer-name">{who}</b>
                {(!row.peer.is_empty()).then(|| view! { <span class="sw-mono sw-dim" title=row.peer.clone()>{short_id(&row.peer)}</span> })}
                <span class="sw-mono sw-dim">{address}</span>
                <span class="sw-state">{standing_word(row.standing)}</span>
            </div>
            {(!row.why.is_empty()).then(|| view! { <p class="sw-bad">{row.why.clone()}</p> })}
            {code_block(&row)}
            {row.verdict.as_ref().map(|verdict| verdict_block(verdict, row.standing == InviteStanding::Accepted))}
        </li>
    }
}

/// This instance forms an epoch: its own soul's judgment of the charter,
/// with the answer its operator gives where the soul was unsure or no
/// model judged, and the machines it called.
#[component]
pub fn Forming() -> impl IntoView {
    let page = expect_context::<Page>();
    let rows = Memo::new(move |_| page.with(|feed| feed.state.invitations.clone()).unwrap_or_default());
    let epoch = Memo::new(move |_| page.with(|feed| feed.state.epoch.clone()).flatten());
    let can = Memo::new(move |_| page.with(|feed| feed.state.can.clone()).unwrap_or_default());
    let judgment = Memo::new(move |_| page.with(|feed| feed.state.this.judgment.as_deref().cloned()).flatten());
    // What the start waits for, by state; nothing once it can be pressed.
    let waits = move || {
        let any_accepted = rows.with(|rows| rows.iter().any(|row| row.standing == InviteStanding::Accepted));
        start_waits_for(&can.get(), judgment.get().as_ref(), epoch.with(Option::is_some), any_accepted)
    };
    view! {
        <div class="sw-epoch">
        <div class="sw-epoch-main">
        <div class="sw-cols">
            <div class="sw-col">
                <section class="sw-card">
                    <h2>"This instance forms an epoch"</h2>
                    {move || epoch.get().map(|epoch| proposal(&epoch))}
                    <div class="sw-acts">
                        {move || controls(&can.get(), Phase::Forming, Role::None).into_iter().map(|control| view! { <Act control=control /> }).collect_view()}
                    </div>
                    {move || waits().map(|line| view! { <p class="sw-hint">{line}</p> })}
                </section>
                // Its own soul's judgment of the charter, once there is a charter to judge.
                {move || epoch.with(Option::is_some).then(|| view! {
                    <section class="sw-card">
                        <h2>"This instance's soul and the charter"</h2>
                        <p>{move || leader_judgment_line(&can.get(), judgment.get().as_ref())}</p>
                        {move || judgment.get().as_ref().map(|verdict| verdict_block(verdict, false))}
                        <div class="sw-acts">
                            {move || accept_controls(&can.get(), judgment.get().as_ref(), true).into_iter().map(|control| { let row = control.label; view! { <Act control=control row=row /> } }).collect_view()}
                        </div>
                    </section>
                })}
                <Charter open=false />
            </div>
            <div class="sw-col">
                <section class="sw-card">
                    <h2>"The machines that were called"</h2>
                    {move || if rows.with(Vec::is_empty) {
                        view! { <p class="sw-note">"None is called yet."</p> }.into_any()
                    } else {
                        view! { <ul class="sw-list">{rows.get().into_iter().map(invitation_row).collect_view()}</ul> }.into_any()
                    }}
                </section>
            </div>
        </div>
        </div>
        // The conversation, where the soul's judgment of the charter is
        // shown as it is asked, and the operator's word is typed.
        <div class="sw-col sw-col-pane"><crate::chat::ChatPane reading=false /></div>
        </div>
    }
}

/// Another instance invited this one.
#[component]
pub fn Invited() -> impl IntoView {
    let page = expect_context::<Page>();
    let row = Memo::new(move |_| page.with(|feed| feed.state.invitations.first().cloned()).flatten());
    let epoch = Memo::new(move |_| page.with(|feed| feed.state.epoch.clone()).flatten());
    let can = Memo::new(move |_| page.with(|feed| feed.state.can.clone()).unwrap_or_default());
    let verdict = Memo::new(move |_| row.with(|row| row.as_ref().and_then(|row| row.verdict.clone())));
    let answered = move || can.with(|can| !can.iter().any(|word| word == "accept" || word == "decline"));
    view! {
        <div class="sw-cols">
            <div class="sw-col">
                <section class="sw-card">
                    <h2>
                        {move || match row.get() {
                            Some(row) if !row.name.is_empty() => format!("{} invites this instance to an epoch", row.name),
                            _ => "Another instance invites this one to an epoch".to_string(),
                        }}
                    </h2>
                    {move || row.get().map(|row| view! {
                        <p class="sw-dim">
                            <span class="sw-mono" title=row.peer.clone()>{short_id(&row.peer)}</span>" "
                            <span class="sw-mono">{row.address.clone()}</span>" \u{00b7} "{standing_word(row.standing)}
                        </p>
                        {(!row.why.is_empty()).then(|| view! { <p class="sw-bad">{row.why.clone()}</p> })}
                        {code_block(&row)}
                    })}
                    {move || match epoch.get() {
                        Some(epoch) => proposal(&epoch).into_any(),
                        None => view! { <p class="sw-note">"Its charter comes once the two machines are paired."</p> }.into_any(),
                    }}
                </section>
                <Charter open=true />
            </div>
            <div class="sw-col">
                <section class="sw-card">
                    <h2>"This instance's soul and the charter"</h2>
                    {move || epoch.get().is_some().then(|| view! { <p>{judgment_line(verdict.get().as_ref())}</p> })}
                    {move || verdict.get().as_ref().map(|verdict| verdict_block(verdict, answered()))}
                    {move || answered().then(|| view! { <p class="sw-note">"This instance answered. The epoch begins when its leader starts it."</p> })}
                    <div class="sw-acts">
                        {move || accept_controls(&can.get(), verdict.get().as_ref(), false).into_iter().map(|control| { let row = control.label; view! { <Act control=control row=row /> } }).collect_view()}
                        {move || controls(&can.get(), Phase::Invited, Role::None).into_iter().map(|control| view! { <Act control=control /> }).collect_view()}
                    </div>
                    <p class="sw-hint">
                        "A reason to decline can be given at the console: /swarm decline <reason>. \
                        A member keeps its own soul, provider, tools and memory; it may decline any piece of work, and its operator may hold its swarm turns or leave."
                    </p>
                </section>
            </div>
        </div>
    }
}
