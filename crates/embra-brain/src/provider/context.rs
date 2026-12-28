//! How much of its context window a session's conversation takes: the size
//! of the last request a model server read for the session, as that server
//! counted it, beside the window its model has, where a server says one.
//!
//! Every wire notes it where it reads what a call cost ([`note`]): the
//! whole input of the request, the part a cache served included. A call
//! that belongs to no session (the judge of a tool or of a charter, the
//! `native_ask` tool) names none and is not noted. The figure is the last
//! request's: the reply to it, the next message and a turn's tool results
//! come on top of it.
//!
//! A request a local model server refused for its size is a reading too
//! ([`note_refusal`]): the server says how large the request was and how
//! many tokens its model reads at once, in words [`refused_for_its_size`]
//! knows.
//!
//! Kept in memory, a reading for a session and a model. The web console's
//! strip shows the one the model that leads made ([`fullness`],
//! `GetSystemStatus`'s `context` rows): none after a start of the brain or a
//! change of model until that model's next call. With each saved turn the
//! last request is kept on the session's record as well ([`last_request`],
//! `SessionMeta::last_request`), and `/swarm roll auto` goes by that where
//! the model that leads has made no count ([`fullness_before_a_turn`]):
//! what it moves an epoch's session on by, and what `/swarm roll` says.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::health::{ContextWindow, ProviderProbe};

/// The last request of a session, as its model server counted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    /// The tokens of the whole request: the system text, the tool list, the
    /// conversation and the turn's own steps so far.
    pub tokens: u64,
    /// The model that read it, as the provider was asked for it: a count is
    /// a tokenizer's, and says nothing of another model's window.
    pub model: String,
    /// The server refused the request for its size and read none of it.
    pub refused: bool,
    /// The tokens of the first request this model read of the session since
    /// the brain started: for a session that began since under this model,
    /// the size it began at (a model that takes a session over finds it as
    /// it is by then: whoever goes by this knows which model the session
    /// began under). 0 where a refusal was noted before any request.
    pub first: u64,
    pub at: DateTime<Utc>,
}

/// The last request of a session's last saved turn, as the session's
/// record keeps it (`SessionMeta::last_request`): what outlives the brain
/// that read it, and says to the next model how large the session is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRequest {
    /// The tokens of the whole request ([`Reading::tokens`]).
    pub tokens: u64,
    /// The model that read it and made the count ([`Reading::model`]).
    pub model: String,
    /// That model's context window as it was known then, where one was that
    /// stands while the model is not loaded
    /// ([`ContextWindow::stands_while_unloaded`]). None for a model on LM
    /// Studio or a native one: the next load may have another, and their
    /// servers refuse a longer request in words the brain reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
    /// Its server refused the request for its size.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
}

/// The readings that are kept, and the models a stated window is kept
/// for. A brain meets a handful of each; the oldest goes when one more
/// would come.
const KEPT: usize = 64;

/// What is kept: a reading for a session and the model that read it (a
/// session whose model was switched has one for each), and for a model the
/// window its server stated when it refused a request.
#[derive(Default)]
struct Kept {
    readings: HashMap<(String, String), Reading>,
    stated: HashMap<String, (u64, DateTime<Utc>)>,
}

impl Kept {
    fn note(&mut self, session: &str, reading: Reading) {
        let key = (session.to_string(), reading.model.clone());
        if !self.readings.contains_key(&key)
            && self.readings.len() >= KEPT
            && let Some(oldest) = self.readings.iter().min_by_key(|(_, reading)| reading.at).map(|(key, _)| key.clone())
        {
            self.readings.remove(&oldest);
        }
        self.readings.insert(key, reading);
    }

    /// The reading `model` made of `session`, or with no model named the
    /// newest any model made of it.
    fn of(&self, session: &str, model: Option<&str>) -> Option<Reading> {
        match model {
            Some(model) => self.readings.get(&(session.to_string(), model.to_string())).cloned(),
            None => self.readings.iter().filter(|((of, _), _)| of == session).map(|(_, reading)| reading).max_by_key(|reading| reading.at).cloned(),
        }
    }

    fn state(&mut self, model: &str, window: u64, at: DateTime<Utc>) {
        if !self.stated.contains_key(model)
            && self.stated.len() >= KEPT
            && let Some(oldest) = self.stated.iter().min_by_key(|(_, (_, at))| *at).map(|(name, _)| name.clone())
        {
            self.stated.remove(&oldest);
        }
        self.stated.insert(model.to_string(), (window, at));
    }
}

fn kept() -> std::sync::MutexGuard<'static, Kept> {
    static KEPT_HERE: OnceLock<Mutex<Kept>> = OnceLock::new();
    KEPT_HERE.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// A model call for `session` ended and its server said how large the
/// request was. A call that names no session, and a server that counted
/// nothing, leave no reading.
pub fn note(session: &str, model: &str, tokens: u64) {
    if session.is_empty() || tokens == 0 {
        return;
    }
    let mut kept = kept();
    // The first request this model read of the session: where a refusal
    // was noted before any, none is.
    let first = kept.of(session, Some(model)).map_or(tokens, |reading| reading.first);
    kept.note(session, Reading { tokens, model: model.to_string(), refused: false, first, at: Utc::now() });
}

/// A request for `session` failed with `said`. Where that is a model
/// server's refusal of the request for its size, the session's reading is
/// the size the server named, and the window it named is kept for the
/// model ([`stated_window`]). Any other failure changes nothing. Returns
/// what was read.
pub fn note_refusal(session: &str, model: &str, said: &str) -> Option<Refused> {
    let refused = refused_for_its_size(said)?;
    let now = Utc::now();
    let mut kept = kept();
    if let Some(window) = refused.window.filter(|window| *window > 0) {
        kept.state(model, window, now);
    }
    if !session.is_empty()
        && let Some(tokens) = refused.tokens.filter(|tokens| *tokens > 0)
    {
        let first = kept.of(session, Some(model)).map_or(0, |reading| reading.first);
        kept.note(session, Reading { tokens, model: model.to_string(), refused: true, first, at: now });
    }
    Some(refused)
}

/// A probe read `model`'s window: what its server stated in a refusal is
/// no longer the word on it. A stated window stands in where no probe
/// reads one, and a model loaded with another window since would be
/// measured against the one it was refused at. Not called for the maximum
/// of an MLX build or a cloud model, which is the model's metadata as its
/// server gives it and not a window a server loaded the model with: there
/// the stated window stays and stands first ([`fullness`]).
pub fn window_read(model: &str) {
    kept().stated.remove(model);
}

/// The last request noted for `session`, whichever model read it.
#[cfg(test)]
pub fn of(session: &str) -> Option<Reading> {
    kept().of(session, None)
}

/// The last request `model` read of `session`.
#[cfg(test)]
pub fn read_by(session: &str, model: &str) -> Option<Reading> {
    kept().of(session, Some(model))
}

/// The context window `model`'s server stated when it refused a request.
pub fn stated_window(model: &str) -> Option<u64> {
    kept().stated.get(model).map(|(window, _)| *window)
}

/// A session is gone: its readings with it.
#[cfg(test)]
pub fn forget(session: &str) {
    kept().readings.retain(|(of, _), _| of != session);
}

/// The brain starts again, as far as `model` goes: what it read of any
/// session and the window its server stated are gone.
#[cfg(test)]
pub fn started_again(model: &str) {
    let mut kept = kept();
    kept.readings.retain(|(_, by), _| by != model);
    kept.stated.remove(model);
}

/// A model server's refusal of a request for its size: how many tokens the
/// request was and how many the model reads at once, where the server
/// named them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub tokens: Option<u64>,
    pub window: Option<u64>,
}

/// Whether `said`, the text of a failed model call, is a model server's
/// refusal of the request for its size, in the words of the servers that
/// were seen to refuse one:
///
/// - llama.cpp's server, which runs the native models, HTTP 400:
///   `request (6010 tokens) exceeds the available context size (2048
///   tokens), try increasing it`, type `exceed_context_size_error`; and
///   the brain's own sentence for it (`openai_compat::native::over_the_window`).
/// - LM Studio on that engine, inside its stream: the same error, quoted
///   in `Engine protocol predict request returned 400: …`.
/// - LM Studio on its MLX engine, inside its stream: `Input does not fit in
///   context length. The input has 359277 tokens, but the context length
///   only supports 262144 tokens.`
/// - Ollama for an MLX build, HTTP 400: `input length (268939 tokens)
///   exceeds the model's maximum context length (262144 tokens)`.
/// - Ollama for a GGUF build, HTTP 400, when the system text, the tool
///   list and the latest message do not fit by themselves: `the prompt is
///   longer than the context length currently available to the model; …`,
///   with no figure (Ollama 0.40.25). Earlier messages that do not fit it
///   drops without a word: that is no refusal, and its count of such a
///   request is of what it kept.
///
/// A hosted provider's refusal is not among them.
pub fn refused_for_its_size(said: &str) -> Option<Refused> {
    // The two figures each wording names, by the words that stand before
    // each: (the mark of the wording, before the request's size, before
    // the window).
    const WORDINGS: [(&str, &str, &str); 4] = [
        ("exceeds the available context size", "request (", "context size ("),
        ("exceeds the model's maximum context length", "input length (", "maximum context length ("),
        ("does not fit in context length", "The input has ", "only supports "),
        ("the native model is loaded with a context window of", "the request is ", "context window of "),
    ];
    for (mark, before_tokens, before_window) in WORDINGS {
        if said.contains(mark) {
            return Some(Refused { tokens: figure_after(said, before_tokens), window: figure_after(said, before_window) });
        }
    }
    // The wordings that name no figure: Ollama's for a GGUF build, and the
    // brain's sentence for a native model's refusal without its two.
    const BARE: [&str; 3] = [
        "the prompt is longer than the context length currently available to the model",
        "exceed_context_size_error",
        "longer than the context window the native model is loaded with",
    ];
    BARE.iter().any(|mark| said.contains(mark)).then_some(Refused { tokens: None, window: None })
}

/// The whole number that stands right after the first `before` in `text`.
fn figure_after(text: &str, before: &str) -> Option<u64> {
    let rest = &text[text.find(before)? + before.len()..];
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..digits].parse().ok()
}

/// How full a session's context window is: its last request beside the
/// window of the model that leads now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fullness {
    pub tokens: u64,
    /// The model's context window, where its server or its provider's API
    /// says one ([`super::health::ContextWindow::tokens`]), or its server
    /// stated one when it refused a request ([`stated_window`]).
    pub window: Option<u64>,
    pub model: String,
    /// The request was refused for its size ([`Reading::refused`]).
    pub refused: bool,
    /// The first request the model read of the session since the brain
    /// started ([`Reading::first`]); none where it is not known.
    pub first: Option<u64>,
    /// The model that made the count, where that is another than the one
    /// that leads ([`fullness_before_a_turn`]).
    pub counted_by: Option<String>,
}

impl Fullness {
    /// The request as a share of the window, in hundredths: 100 and more
    /// for a request the window does not hold. `None` without a window.
    pub fn percent(&self) -> Option<u64> {
        let window = self.window.filter(|window| *window > 0)?;
        Some(self.tokens.saturating_mul(100) / window)
    }

    /// The same of the first request read of the session.
    pub fn first_percent(&self) -> Option<u64> {
        let window = self.window.filter(|window| *window > 0)?;
        Some(self.first?.saturating_mul(100) / window)
    }

    /// The rows `GetSystemStatus` carries for the strip's meter: the
    /// figures as text, and a sentence for the meter's tooltip.
    pub fn status_rows(&self, session: &str) -> [(String, String); 3] {
        let request = if self.refused { "The last request, which the model server refused for its size," } else { "The last request" };
        let detail = match (self.window, self.percent()) {
            (Some(window), Some(percent)) => format!(
                "{request} of session '{session}' was {} of the {} tokens {} reads at once ({percent}%).",
                self.tokens, window, self.model
            ),
            _ => format!("{request} of session '{session}' was {} tokens. How many {} reads at once is not reported.", self.tokens, self.model),
        };
        [
            ("context.tokens".to_string(), self.tokens.to_string()),
            ("context.window".to_string(), self.window.map(|window| window.to_string()).unwrap_or_default()),
            ("context.detail".to_string(), detail),
        ]
    }

    /// The reading in one line, as `/swarm roll` says it.
    pub fn line(&self) -> String {
        let request = if self.refused { "the last request, refused for its size" } else { "the last request" };
        let by = self.counted_by.as_ref().map(|model| format!(" as {model} counted it")).unwrap_or_default();
        match (self.window, self.percent()) {
            (Some(window), Some(percent)) => format!("{} of {} tokens ({percent}%), {request}{by}", self.tokens, window),
            _ => format!("{} tokens, {request}{by} (the model's context window is not reported)", self.tokens),
        }
    }
}

/// The fullness of `session` under the model that leads now, as the
/// provider's last probe names it: the reading that model made of the
/// session, and that model's window, the one the probe read for it or
/// else the one its server stated in a refusal; for an MLX build or a cloud
/// model on Ollama the stated one first, and else the model's own maximum,
/// which the probe read from its metadata. A reading another model
/// made is no measure of this one's window, and none is given until this
/// model has read a request of the session. Before the first probe the
/// model that read the session last is taken to lead.
pub fn fullness(session: &str, probe: Option<&ProviderProbe>) -> Option<Fullness> {
    let probe = probe.filter(|probe| probe.configured);
    let reading = kept().of(session, probe.map(|probe| probe.model.as_str()))?;
    Some(own(reading, probe))
}

/// A reading beside the window of the model that made it.
fn own(reading: Reading, probe: Option<&ProviderProbe>) -> Fullness {
    let window = window_of(&reading.model, probe);
    Fullness { tokens: reading.tokens, window, model: reading.model, refused: reading.refused, first: Some(reading.first).filter(|first| *first > 0), counted_by: None }
}

/// The context window of `model`, as far as one is known: `probe`'s, where
/// that is a probe of this model, or the one its server stated.
fn window_of(model: &str, probe: Option<&ProviderProbe>) -> Option<u64> {
    match probe.filter(|probe| probe.configured && probe.model == model).and_then(|probe| probe.context_window.as_ref()) {
        // The maximum of an MLX build or a cloud model is read from the
        // model's metadata: what its server stated when it refused a
        // request stands before it.
        Some(own) if own.is_the_models_own_by_its_metadata() => stated_window(model).or(own.tokens()),
        read => read.and_then(|window| window.tokens()).or_else(|| stated_window(model)),
    }
}

/// What a session's record is given of the turn that is being saved, which
/// `model` led and whose run began at `began` (a continued turn's own
/// beginning, not the cut one's): the last request it read of the session
/// in that run. `None` where it made no count in it: a model that leads
/// again, and whose call failed, does not put its count of an earlier
/// turn over another model's later one. A local server says the count after
/// the reply, so whoever saves the turn asks for it as late as it can.
pub fn last_request(session: &str, model: &str, began: DateTime<Utc>) -> Option<LastRequest> {
    let reading = kept().of(session, Some(model)).filter(|reading| reading.at >= began)?;
    Some(to_keep(reading, super::health::latest().as_ref()))
}

/// A reading as a session's record keeps it, with the window `probe` says
/// its model has where that one stands while the model is not loaded.
fn to_keep(reading: Reading, probe: Option<&ProviderProbe>) -> LastRequest {
    let stands = probe.filter(|probe| probe.configured && probe.model == reading.model).and_then(|probe| probe.context_window.as_ref()).is_some_and(ContextWindow::stands_while_unloaded);
    let window = if stands { window_of(&reading.model, probe) } else { None };
    LastRequest { tokens: reading.tokens, model: reading.model, window, refused: reading.refused }
}

/// How full a session's window is before its next turn, for whoever moves
/// the session on by it: [`fullness`], and where the model that leads has
/// made no count of what the session has grown to, the request its record
/// keeps (`saved`).
///
/// The model that read that request leads: its own count of this run, and
/// after a start of the brain the saved one. The window kept with it stands
/// in while none is known: before the first probe, and while an Ollama
/// model is not loaded.
///
/// Another model leads now (`/model`): the saved count is held against the
/// window of the one that leads, until a turn of that one is saved or it
/// has read a request as large (a session's requests grow, so the larger of
/// two counts is taken for the later one). A tokenizer's count is near
/// another's and not the same, so whose it was is said
/// ([`Fullness::counted_by`]), and a refusal by the other model's server is
/// none of this one's.
///
/// `configured` is the model the stored configuration has lead, which
/// stands in for the probe's before the first one.
pub fn fullness_before_a_turn(session: &str, probe: Option<&ProviderProbe>, configured: Option<&str>, saved: Option<&LastRequest>) -> Option<Fullness> {
    let probe = probe.filter(|probe| probe.configured);
    let leads = probe.map(|probe| probe.model.as_str()).or(configured);
    let read = kept().of(session, leads);
    let Some(saved) = saved else { return read.map(|reading| own(reading, probe)) };
    let leads = leads.unwrap_or(&saved.model);
    if leads == saved.model {
        let mut full = match read {
            Some(reading) => own(reading, probe),
            None => Fullness { tokens: saved.tokens, window: window_of(leads, probe), model: saved.model.clone(), refused: saved.refused, first: None, counted_by: None },
        };
        full.window = full.window.or(saved.window);
        return Some(full);
    }
    match read.filter(|reading| reading.tokens >= saved.tokens) {
        Some(reading) => Some(own(reading, probe)),
        None => Some(Fullness { tokens: saved.tokens, window: window_of(leads, probe), model: leads.to_string(), refused: false, first: None, counted_by: Some(saved.model.clone()) }),
    }
}

/// The rows `GetSystemStatus` carries for the session the consoles are in
/// (`open`), under the model `probe` names: none while no session is open
/// and until that model has read a request of it.
pub fn status_rows(open: Option<&str>, probe: &ProviderProbe) -> Vec<(String, String)> {
    open.and_then(|session| fullness(session, Some(probe)).map(|full| full.status_rows(session).to_vec())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(model: &str, window: Option<ContextWindow>) -> ProviderProbe {
        let mut probe = ProviderProbe::unconfigured();
        probe.configured = true;
        probe.model = model.to_string();
        probe.context_window = window;
        probe
    }

    /// A session's reading is its last request's, by the model that read
    /// it; a call without a session or without a count leaves none, and a
    /// session that is forgotten has none.
    #[test]
    fn a_sessions_reading_is_its_last_request() {
        let session = "context-test-last-request";
        assert_eq!(of(session), None);
        note(session, "scripted", 1_200);
        note(session, "scripted", 48_000);
        assert_eq!(of(session).map(|reading| (reading.tokens, reading.first, reading.model, reading.refused)), Some((48_000, 1_200, "scripted".to_string(), false)), "its last request, and the first it began at");
        note("", "scripted", 9);
        assert_eq!(of(""), None, "a call of no session");
        note(session, "scripted", 0);
        assert_eq!(of(session).map(|reading| reading.tokens), Some(48_000), "a server that counted nothing changes nothing");
        forget(session);
        assert_eq!(of(session), None);
    }

    /// The share is the request's of the window the probe read for the same
    /// model; without a window the tokens stand alone, and a reading another
    /// model made is none for the model that leads now.
    #[test]
    fn fullness_is_the_last_request_beside_the_window_of_the_model_that_made_it() {
        let session = "context-test-fullness";
        let model = "context-test-model-a";
        note(session, model, 209_716);
        let loaded = probe(model, Some(ContextWindow::Loaded { tokens: 262_144, seen_at: Utc::now() }));
        let full = fullness(session, Some(&loaded)).expect("a reading and a window");
        assert_eq!((full.tokens, full.window, full.percent(), full.refused), (209_716, Some(262_144), Some(80), false));
        assert_eq!((full.first, full.first_percent()), (Some(209_716), Some(80)), "the one request so far is the first");
        assert_eq!(full.line(), "209716 of 262144 tokens (80%), the last request");
        let rows = full.status_rows(session);
        assert_eq!(rows[0], ("context.tokens".to_string(), "209716".to_string()));
        assert_eq!(rows[1], ("context.window".to_string(), "262144".to_string()));
        assert_eq!(
            rows[2].1,
"The last request of session 'context-test-fullness' was 209716 of the 262144 tokens context-test-model-a reads at once (80%)."
        );
        // A share is the floor of the hundredths, and a request past the window is more than all of it.
        note(session, model, 209_715);
        assert_eq!(fullness(session, Some(&loaded)).and_then(|full| full.percent()), Some(79));
        note(session, model, 268_939);
        assert_eq!(fullness(session, Some(&loaded)).and_then(|full| full.percent()), Some(102));

        // No window: the tokens alone, and no share of one.
        for unknown in [
            None,
            Some(ProviderProbe::unconfigured()),
            Some(probe(model, None)),
            Some(probe(model, Some(ContextWindow::Unavailable { reason: "HTTP 404 from /api/ps".into() }))),
            Some(probe(model, Some(ContextWindow::ModelMaximum { tokens: None, seen_at: Utc::now() }))),
        ] {
            let full = fullness(session, unknown.as_ref()).expect("a reading");
            assert_eq!((full.window, full.percent()), (None, None));
            assert_eq!(full.line(), "268939 tokens, the last request (the model's context window is not reported)");
            assert_eq!(full.status_rows(session)[1].1, "");
            assert_eq!(
                full.status_rows(session)[2].1,
"The last request of session 'context-test-fullness' was 268939 tokens. How many context-test-model-a reads at once is not reported."
            );
        }
        // Another model leads now: its tokenizer made no count of this session yet.
        let other = probe("context-test-model-b", Some(ContextWindow::Loaded { tokens: 1_048_576, seen_at: Utc::now() }));
        assert_eq!(fullness(session, Some(&other)), None);
        // Once it has, each model's reading is measured against its own window, and the newest stands where no probe names one.
        // Its first request of the session is the size it found the session at, which is not where the session began.
        note(session, "context-test-model-b", 104_857);
        assert_eq!(fullness(session, Some(&other)).map(|full| (full.tokens, full.percent(), full.first)), Some((104_857, Some(9), Some(104_857))));
        assert_eq!(fullness(session, Some(&loaded)).map(|full| full.tokens), Some(268_939));
        assert_eq!(of(session).map(|reading| reading.model), Some("context-test-model-b".to_string()));
        forget(session);
    }

    /// The status carries the open session's context under the model that
    /// leads: three rows, and none where there is nothing to say.
    #[test]
    fn the_status_rows_are_the_open_sessions_under_the_model_that_leads() {
        let (session, model) = ("context-test-status", "context-test-model-status");
        let leads = probe(model, Some(ContextWindow::ModelsOwn { tokens: 1_000_000, seen_at: Utc::now() }));
        assert_eq!(status_rows(Some(session), &leads), [], "no request read yet");
        note(session, model, 412_000);
        let rows = status_rows(Some(session), &leads);
        assert_eq!(
            rows,
            [
                ("context.tokens".to_string(), "412000".to_string()),
                ("context.window".to_string(), "1000000".to_string()),
                ("context.detail".to_string(), "The last request of session 'context-test-status' was 412000 of the 1000000 tokens context-test-model-status reads at once (41%).".to_string()),
            ]
        );
        assert_eq!(status_rows(None, &leads), [], "no session is open");
        assert_eq!(status_rows(Some("context-test-status-other"), &leads), [], "another session's reading is not this one's");
        assert_eq!(status_rows(Some(session), &probe("context-test-model-status-b", None)), [], "another model leads");
        // Before the first probe the session's newest reading stands, with no window to measure it against.
        let before = status_rows(Some(session), &ProviderProbe::unconfigured());
        assert_eq!((before[0].1.as_str(), before[1].1.as_str()), ("412000", ""));
        forget(session);
    }

    /// What a session's record keeps of its last request: the count, whose
    /// it was, and the window where it is one that stands while the model
    /// is not loaded. What is unset is not written, and a record with the
    /// two alone reads.
    #[test]
    fn a_sessions_record_keeps_the_last_request_and_a_window_only_where_it_stands() {
        let (session, model) = ("context-test-kept", "context-test-model-kept");
        let began = Utc::now();
        let last_request = |model: &str| super::last_request(session, model, began);
        assert_eq!(last_request(model), None, "nothing was read");
        note(session, model, 41_312);
        let bare = LastRequest { tokens: 41_312, model: model.to_string(), window: None, refused: false };
        assert_eq!(last_request(model), Some(bare.clone()), "no probe is of this model");
        assert_eq!(last_request("context-test-model-kept-b"), None, "another model read nothing of it");
        assert_eq!(serde_json::to_value(&bare).unwrap(), serde_json::json!({"tokens": 41_312, "model": model}));
        assert_eq!(serde_json::from_value::<LastRequest>(serde_json::json!({"tokens": 41_312, "model": model})).unwrap(), bare);

        let reading = of(session).unwrap();
        let seen_at = Utc::now();
        let under = |window: Option<ContextWindow>| to_keep(reading.clone(), Some(&probe(model, window))).window;
        assert_eq!(under(Some(ContextWindow::ModelsOwn { tokens: 1_000_000, seen_at })), Some(1_000_000), "a hosted model's");
        assert_eq!(under(Some(ContextWindow::Window { tokens: 131_072, below_floor: false, seen_at })), Some(131_072), "Ollama's");
        assert_eq!(under(Some(ContextWindow::ModelMaximum { tokens: Some(262_144), seen_at })), Some(262_144), "an MLX build's maximum");
        assert_eq!(under(Some(ContextWindow::Loaded { tokens: 32_768, seen_at })), None, "the next load may have another");
        assert_eq!(under(Some(ContextWindow::Unavailable { reason: "HTTP 404 from /api/ps".into() })), None);
        assert_eq!(under(None), None);
        let other = probe("context-test-model-kept-b", Some(ContextWindow::ModelsOwn { tokens: 1_000_000, seen_at }));
        assert_eq!(to_keep(reading, Some(&other)).window, None, "another model's window is not this one's");

        // A refused one is kept as one, at the size its server named.
        note_refusal(session, model, "request (50000 tokens) exceeds the available context size (32768 tokens), try increasing it");
        let refused = last_request(model).unwrap();
        assert_eq!(serde_json::to_value(&refused).unwrap(), serde_json::json!({"tokens": 50_000, "model": model, "refused": true}));
        started_again(model);
        assert_eq!((last_request(model), stated_window(model)), (None, None));
    }

    /// A session's record is given what was counted in the turn it takes
    /// and nothing older: where a model that made a count leads again and
    /// its call fails, the count another model made since is what the
    /// record keeps, also when the turn of the first was never saved.
    #[test]
    fn a_sessions_record_is_given_no_count_of_an_earlier_turn() {
        let session = "context-test-kept-order";
        let (a, b) = ("context-test-kept-order-a", "context-test-kept-order-b");
        let tokens = |model: &str, began| last_request(session, model, began).map(|kept| kept.tokens);
        // The turn of this one is not saved.
        note(session, a, 41_312);
        let second = Utc::now();
        note(session, b, 96_000);
        assert_eq!(tokens(b, second), Some(96_000));
        let third = Utc::now();
        assert_eq!((tokens(a, third), tokens(b, third)), (None, None), "it leads again and its call fails");
        note(session, a, 97_500);
        assert_eq!(tokens(a, third), Some(97_500), "what it reads in the turn");
        forget(session);
    }

    /// What a session is measured by before its next turn: the count of the
    /// model that leads, and where that one has made none of what the
    /// session has grown to, the last request its record keeps, held
    /// against the window of the model that leads. Whose count it is is
    /// said where it is another's.
    #[test]
    fn before_a_turn_the_last_request_is_measured_whichever_model_read_it() {
        let session = "context-test-before-a-turn";
        let (a, b) = ("context-test-before-a", "context-test-before-b");
        let loaded = |model: &str, tokens| probe(model, Some(ContextWindow::Loaded { tokens, seen_at: Utc::now() }));
        let kept = |tokens, window, refused| LastRequest { tokens, model: a.to_string(), window, refused };
        // (tokens, window, percent, refused, first, counted by), under the model that leads.
        let stands = |probe: Option<&ProviderProbe>, configured, saved: Option<&LastRequest>| {
            fullness_before_a_turn(session, probe, configured, saved).map(|full| (full.model.clone(), full.tokens, full.window, full.percent(), full.refused, full.first, full.counted_by.clone()))
        };
        assert_eq!(stands(Some(&loaded(a, 1000)), Some(a), None), None, "nothing read and nothing kept");

        // After a start of the brain, by the record alone.
        let saved = kept(850, Some(1000), false);
        assert_eq!(stands(None, Some(a), Some(&saved)), Some((a.to_string(), 850, Some(1000), Some(85), false, None, None)), "before the first probe: the window kept with it");
        assert_eq!(stands(None, None, Some(&saved)).map(|now| (now.0, now.3)), Some((a.to_string(), Some(85))));
        assert_eq!(stands(Some(&probe(a, None)), Some(a), Some(&saved)).map(|now| now.3), Some(Some(85)), "the model is not loaded");
        assert_eq!(stands(Some(&loaded(a, 4000)), Some(a), Some(&saved)).map(|now| (now.2, now.3)), Some((Some(4000), Some(21))), "the window a probe reads now is the word on it");
        assert_eq!(stands(None, Some(a), Some(&kept(850, None, false))).map(|now| now.3), Some(None), "no window, no share of one");
        assert_eq!(stands(Some(&loaded(a, 1000)), Some(a), Some(&kept(1200, None, true))), Some((a.to_string(), 1200, Some(1000), Some(120), true, None, None)), "refused by the same model's server");

        // Another model leads: the count is held against its window, and says whose it is.
        let another = Some((b.to_string(), 850, Some(900), Some(94), false, None, Some(a.to_string())));
        assert_eq!(stands(Some(&loaded(b, 900)), Some(b), Some(&saved)), another);
        assert_eq!(stands(Some(&loaded(b, 900)), Some(b), Some(&kept(850, Some(1000), true))), another, "a refusal by the other model's server is none of this one's");
        assert_eq!(stands(None, Some(b), Some(&saved)).map(|now| (now.0, now.2)), Some((b.to_string(), None)), "the kept window is the other model's");
        let line = |saved: &LastRequest, probe: &ProviderProbe| fullness_before_a_turn(session, Some(probe), None, Some(saved)).unwrap().line();
        assert_eq!(line(&saved, &loaded(b, 900)), format!("850 of 900 tokens (94%), the last request as {a} counted it"));
        assert_eq!(line(&saved, &probe(b, None)), format!("850 tokens, the last request as {a} counted it (the model's context window is not reported)"));
        // The meter goes by the leading model's own count alone.
        assert_eq!(status_rows(Some(session), &loaded(b, 900)), []);

        // The model that leads read the session long ago, before the other one took it further: the later count stands.
        note(session, b, 300);
        assert_eq!(stands(Some(&loaded(b, 900)), Some(b), Some(&saved)), another);
        // It has read as much itself since: its own count, and the size it found the session at.
        note(session, b, 860);
        assert_eq!(stands(Some(&loaded(b, 900)), Some(b), Some(&saved)), Some((b.to_string(), 860, Some(900), Some(95), false, Some(300), None)));

        // The model of the record leads and has read a request in this run: its own count.
        note(session, a, 910);
        assert_eq!(stands(Some(&loaded(a, 1000)), Some(a), Some(&saved)), Some((a.to_string(), 910, Some(1000), Some(91), false, Some(910), None)));
        // Before the first probe the configured model leads, and not the one that read the session last.
        assert_eq!(stands(None, Some(b), None).map(|now| (now.0, now.1)), Some((b.to_string(), 860)));
        assert_eq!(stands(None, None, None).map(|now| now.1), Some(910), "no model is named: the newest count");
        started_again(a);
        started_again(b);
    }

    /// The oldest reading goes when one more session would come, and the
    /// oldest stated window when one more model would.
    #[test]
    fn what_is_kept_is_bounded() {
        let mut kept = Kept::default();
        let start = Utc::now();
        for n in 0..KEPT + 8 {
            let at = start + chrono::Duration::seconds(n as i64);
            kept.note(&format!("session-{n}"), Reading { tokens: 1, model: "scripted".into(), refused: false, first: 1, at });
            kept.state(&format!("model-{n}"), 4096, at);
        }
        assert_eq!((kept.readings.len(), kept.stated.len()), (KEPT, KEPT));
        assert!(kept.of(&format!("session-{}", KEPT + 7), None).is_some() && kept.of("session-0", None).is_none(), "the newest is kept and the oldest went");
        assert!(kept.stated.contains_key(&format!("model-{}", KEPT + 7)) && !kept.stated.contains_key("model-7"));
        // A session that is kept is noted again in its place.
        kept.note("session-20", Reading { tokens: 2, model: "scripted".into(), refused: false, first: 1, at: start });
        assert_eq!(kept.readings.len(), KEPT);
    }

    /// The refusals of the servers that were seen to refuse a request for
    /// its size, each in the server's own words, and the brain's sentence
    /// for a native model's; no other failure reads as one.
    #[test]
    fn a_refusal_for_size_is_read_in_each_servers_own_words() {
        let both = |tokens, window| Some(Refused { tokens: Some(tokens), window: Some(window) });
        // llama.cpp's server, the body of its 400.
        let llama = r#"HTTP 400: {"error":{"code":400,"message":"request (6010 tokens) exceeds the available context size (2048 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":6010,"n_ctx":2048}}"#;
        assert_eq!(refused_for_its_size(llama), both(6010, 2048));
        // The brain's sentence for it, with the figures and without.
        assert_eq!(
            refused_for_its_size("HTTP 400: the request is 6010 tokens and the native model is loaded with a context window of 2048. /native context <tokens> loads it with a larger one, which takes more memory; or continue in a new session (/new <name>)"),
            both(6010, 2048)
        );
        assert_eq!(
            refused_for_its_size("HTTP 400: the request is longer than the context window the native model is loaded with. /native context <tokens> loads it with a larger one"),
            Some(Refused { tokens: None, window: None })
        );
        // LM Studio on llama.cpp's engine, inside its stream.
        let lm_studio = r#"the model server answered with an error: Engine protocol predict request returned 400: {"error":{"code":400,"message":"request (12714 tokens) exceeds the available context size (8192 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":12714,"n_ctx":8192}}"#;
        assert_eq!(refused_for_its_size(lm_studio), both(12714, 8192));
        // LM Studio on its MLX engine.
        assert_eq!(
            refused_for_its_size("the model server answered with an error: Input does not fit in context length. The input has 359277 tokens, but the context length only supports 262144 tokens."),
            both(359_277, 262_144)
        );
        // Ollama, an MLX build.
        assert_eq!(
            refused_for_its_size(r#"HTTP 400: {"error":{"message":"input length (268939 tokens) exceeds the model's maximum context length (262144 tokens)","type":"invalid_request_error","param":null,"code":null}}"#),
            both(268_939, 262_144)
        );
        // Ollama, a GGUF build whose window does not hold the latest message with the system text and the tools: no figure.
        assert_eq!(
            refused_for_its_size(r#"HTTP 400: {"error":{"message":"the prompt is longer than the context length currently available to the model; shorten the prompt, adjust the context length in settings, or use a model with a longer context length","type":"invalid_request_error","param":null,"code":null}}"#),
            Some(Refused { tokens: None, window: None })
        );
        // A wording with a figure that is none: the refusal is one all the same.
        assert_eq!(refused_for_its_size("request (many tokens) exceeds the available context size (8192 tokens)"), Some(Refused { tokens: None, window: Some(8192) }));
        for other in [
            "",
            "HTTP 400: {\"error\":{\"message\":\"model 'm' not found\"}}",
            "HTTP 500: Internal Server Error",
            "the model server answered with an error: out of memory",
            "error sending request: connection refused",
            "HTTP 429: rate limit exceeded: the request exceeds the tokens per minute of this key",
            "the native model was still loading after 5 minutes; the request was dropped",
        ] {
            assert_eq!(refused_for_its_size(other), None, "{other}");
        }
    }

    /// A refusal is the session's reading, at the size the server named,
    /// and the window it named is the model's where no probe reads one; a
    /// later request the server read is the reading again.
    #[test]
    fn a_refused_request_is_a_reading_and_states_the_models_window() {
        let (session, model) = ("context-test-refusal", "context-test-model-mlx");
        assert_eq!(note_refusal(session, model, "HTTP 500: Internal Server Error"), None);
        assert_eq!((of(session), stated_window(model)), (None, None));

        let said = r#"HTTP 400: {"error":{"message":"input length (268939 tokens) exceeds the model's maximum context length (262144 tokens)"}}"#;
        assert_eq!(note_refusal(session, model, said), Some(Refused { tokens: Some(268_939), window: Some(262_144) }));
        assert_eq!(of(session).map(|reading| (reading.tokens, reading.refused, reading.first)), Some((268_939, true, 0)), "a refusal is no first request");
        assert_eq!(stated_window(model), Some(262_144));
        // An MLX build on Ollama whose server names no maximum: the stated one stands in.
        let mlx = probe(model, Some(ContextWindow::ModelMaximum { tokens: None, seen_at: Utc::now() }));
        let full = fullness(session, Some(&mlx)).expect("a reading");
        assert_eq!((full.window, full.percent(), full.refused), (Some(262_144), Some(102), true));
        assert_eq!(full.line(), "268939 of 262144 tokens (102%), the last request, refused for its size");
        assert_eq!(
            full.status_rows(session)[2].1,
"The last request, which the model server refused for its size, of session 'context-test-refusal' was 268939 of the 262144 tokens context-test-model-mlx reads at once (102%)."
        );
        // A window the probe reads of a loaded model stands before a stated one.
        let loaded = probe(model, Some(ContextWindow::Loaded { tokens: 131_072, seen_at: Utc::now() }));
        assert_eq!(fullness(session, Some(&loaded)).map(|full| full.window), Some(Some(131_072)));
        // An MLX build's maximum as its metadata says it does not: the server's own word at a
        // refusal stands before it, and the maximum is the window where the server stated none.
        let by_metadata = |of: &str| probe(of, Some(ContextWindow::ModelMaximum { tokens: Some(1_048_576), seen_at: Utc::now() }));
        assert_eq!(fullness(session, Some(&by_metadata(model))).map(|full| full.window), Some(Some(262_144)));
        let unrefused = "context-test-model-mlx-never-refused";
        note("context-test-mlx-first", unrefused, 104_858);
        let full = fullness("context-test-mlx-first", Some(&by_metadata(unrefused))).expect("a reading");
        assert_eq!((full.window, full.percent()), (Some(1_048_576), Some(10)));
        assert_eq!(full.line(), "104858 of 1048576 tokens (10%), the last request");
        // The session goes on in another, and its first request is read: the stated window measures it.
        note("context-test-refusal-2", model, 30_000);
        let next = fullness("context-test-refusal-2", Some(&mlx)).expect("a reading");
        assert_eq!((next.percent(), next.refused, next.first_percent()), (Some(11), false, Some(11)));
        // A later request, and one that is refused: the session still began at its first.
        note("context-test-refusal-2", model, 90_000);
        note_refusal("context-test-refusal-2", model, said);
        let later = fullness("context-test-refusal-2", Some(&mlx)).expect("a reading");
        assert_eq!((later.percent(), later.refused, later.first, later.first_percent()), (Some(102), true, Some(30_000), Some(11)));
        note("context-test-refusal-2", model, 30_000);
        // A session whose first request was refused: no request read after it is the size it began at.
        note_refusal("context-test-refusal-3", model, said);
        note("context-test-refusal-3", model, 40_000);
        assert_eq!(fullness("context-test-refusal-3", Some(&mlx)).map(|full| (full.tokens, full.first)), Some((40_000, None)));
        forget("context-test-refusal-3");
        // A refusal that names no figure is one, and leaves the reading and the window as they were.
        let bare = r#"HTTP 400: {"error":{"message":"the prompt is longer than the context length currently available to the model; shorten the prompt"}}"#;
        assert_eq!(note_refusal("context-test-refusal-2", model, bare), Some(Refused { tokens: None, window: None }));
        assert_eq!(fullness("context-test-refusal-2", Some(&mlx)).map(|full| (full.tokens, full.window, full.refused)), Some((30_000, Some(262_144), false)));
        // A refusal of a call that names no session states the window and leaves no reading.
        assert!(note_refusal("", "context-test-model-mlx-2", said).is_some());
        assert_eq!((of(""), stated_window("context-test-model-mlx-2")), (None, Some(262_144)));
        // A window a probe read since is the word on the model: the stated one stands in no more.
        window_read("context-test-model-mlx-2");
        assert_eq!(stated_window("context-test-model-mlx-2"), None);
        assert_eq!(stated_window(model), Some(262_144), "another model's stands");
        forget(session);
        forget("context-test-refusal-2");
    }
}
