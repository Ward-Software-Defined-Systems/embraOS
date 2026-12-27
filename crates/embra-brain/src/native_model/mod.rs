//! Native models (experimental) in the brain: what the operator asked to be
//! kept loaded, what embrad made of it, and the jobs on the models' files.
//!
//! - **The stored configuration decides.** `openai_compat.native_model` is
//!   the model kept loaded and `native_context_by_model` its window:
//!   `/native use` sets them and `/native off` clears the model, whichever
//!   provider leads the session. The record embrad follows
//!   (`embra_boot::native_model`, on STATE) is written from the
//!   configuration and never the other way round ([`follow`]): after a
//!   change, and at every start of the brain.
//! - **embrad looks at the record every five seconds.** Until it has, its
//!   status is about what was asked before, and the server on the port may
//!   hold another model: llama.cpp's server answers a request whatever model
//!   the request names. So every request to a native model first waits for
//!   the status to be about what the record asks ([`until_followed`]), and
//!   is told in a sentence when no server will come ([`gate`]).
//! - **The jobs on a model's file** (a download, a check, a removal) are
//!   runs of the OS's updater, one at a time, kept where every console can
//!   ask for them ([`jobs`]).
//! - **A load that takes more than the machine has free is asked for
//!   twice.** What a model takes when it is loaded is measured
//!   (`NativeModel::loaded_mib`). When that is more than the kernel says is
//!   free, the command that asks for the load is told so and changes
//!   nothing, and the same ask once more is made ([`ask`], [`Told`]).
//!   Nothing is refused on a figure.

pub(crate) mod jobs;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use embra_boot::native_model::{self as contract, ServiceState, Status, Wanted};

use crate::config::{OpenAiCompatConfig, PresetNotReady};
use crate::provider::ProviderError;
use crate::provider::openai_compat::{OpenAiCompatPreset, span_words};

/// How often the records are read again while embrad has not followed.
const FOLLOW_POLL: Duration = Duration::from_secs(1);
/// How long embrad is given to say that it let go of a server it no longer
/// starts: four of its looks.
const RELEASE_WAIT: Duration = Duration::from_secs(20);

/// Where the records are read and written, and how the updater is run. The
/// machine's is [`Env::in_force`]; a test names its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Env {
    /// What embrad is asked to keep loaded: the brain writes it.
    pub(crate) settings: PathBuf,
    /// What embrad says of the model server: the brain reads it.
    pub(crate) status: PathBuf,
    /// The models' files: the brain reads how a model's file stands.
    pub(crate) models: PathBuf,
    /// The updater's command line: the program, and in a test the arguments
    /// a stand-in needs before a command's own.
    pub(crate) updater: Vec<OsString>,
    /// The kernel's records of the machine and its processes: the brain
    /// reads the machine's memory there, what the model server holds, and
    /// who listens on its port.
    pub(crate) proc: PathBuf,
    /// The model server's key, which embrad makes at every start of the
    /// server (`contract::KEY_PATH`).
    pub(crate) key: PathBuf,
}

impl Env {
    pub(crate) fn in_force() -> Self {
        Env {
            settings: PathBuf::from(contract::SETTINGS_PATH),
            status: PathBuf::from(contract::STATUS_PATH),
            models: PathBuf::from(contract::MODELS_DIR),
            updater: vec![OsString::from(crate::grpc_service::UPDATER)],
            proc: PathBuf::from("/proc"),
            key: PathBuf::from(contract::KEY_PATH),
        }
    }

    /// The model server's key, as embrad wrote it for the server that runs
    /// now; none without the file. Read at every request: a server started
    /// again has a new one.
    pub(crate) fn key(&self) -> Option<String> {
        contract::read_key(&self.key)
    }

    /// The key a request to the model server carries: the key file's, while
    /// a request may go to the server's own address ([`Env::may_send`]).
    pub(crate) fn bearer(&self) -> Option<String> {
        self.may_send(contract::BASE_URL).ok().and_then(|()| self.key())
    }

    /// Whether a request may go to `url`. To the model server's own address
    /// it goes only while nobody listens on the server's port (the
    /// connection then fails, and the request waits as embrad's records
    /// say) or root does, as embrad's server: a process of another user
    /// that took the port while the server loads is sent neither the key
    /// nor a turn. Another address (a development host's) is not asked
    /// about. The error is the sentence the operator reads.
    pub(crate) fn may_send(&self, url: &str) -> Result<(), String> {
        let own = format!("http://{}:{}", contract::HOST, contract::PORT);
        if !(url == own || url.starts_with(&format!("{own}/"))) {
            return Ok(());
        }
        let tables: Vec<String> = ["net/tcp", "net/tcp6"].iter().filter_map(|table| std::fs::read_to_string(self.proc.join(table)).ok()).collect();
        match listener_owner(&tables, contract::PORT) {
            None | Some(0) => Ok(()),
            Some(uid) => Err(format!(
                "The model server's port {} is held by a process that is not the model server's (its user is {uid}): nothing was sent to it. embrad starts the server again; /native shows it.",
                contract::PORT
            )),
        }
    }

    /// Where the operator's acceptances of the models' terms are kept:
    /// beside the settings, on STATE (`contract::TERMS_DIR` on the machine).
    pub(crate) fn terms(&self) -> PathBuf {
        contract::terms_dir(&self.settings)
    }

    /// What is asked for, and what embrad says. A status that cannot be
    /// read is no status: a turn is never held back by a record's glitch.
    pub(crate) fn records(&self) -> (Result<Option<Wanted>, String>, Option<Status>) {
        let status = match contract::read_status(&self.status) {
            Ok(status) => status,
            Err(why) => {
                tracing::warn!(target: "native_model", "{why}");
                None
            }
        };
        (contract::read_settings(&self.settings), status)
    }

    /// Whether the model server that runs for `model` was started with the
    /// model's image file, as embrad's status says: then an image can be
    /// sent to it. A machine without a status (a development run, no
    /// embrad) says nothing, and an image is a line of text there.
    pub(crate) fn reads_images(&self, model: &str) -> bool {
        self.records().1.is_some_and(|status| status.images && status.state.runs() && status.model.is_some_and(|m| m.id == model))
    }
}

/// The user of the process that listens on `port`, from the kernel's
/// tables of TCP sockets (`/proc/net/tcp`, `/proc/net/tcp6`: a line a
/// socket, its local address and port in hexadecimal, its state, `0A` for
/// one that listens, and its user's id); `None` when nobody listens there.
pub(crate) fn listener_owner(tables: &[String], port: u16) -> Option<u32> {
    let wanted = format!("{port:04X}");
    tables.iter().flat_map(|table| table.lines().skip(1)).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (local, state, uid) = (fields.get(1)?, fields.get(3)?, fields.get(7)?);
        let (_, local_port) = local.rsplit_once(':')?;
        (local_port.eq_ignore_ascii_case(&wanted) && *state == "0A").then(|| uid.parse().ok()).flatten()
    })
}

/// A size as the updater's lines say it.
pub(crate) fn mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// How a model's file stands on this machine, for a question that offers
/// the model.
pub(crate) fn file_words(model: &contract::NativeModel, env: &Env) -> String {
    match contract::installed(model, &env.models) {
        contract::Installed::Verified => "installed".to_string(),
        contract::Installed::No => "not installed, downloaded first".to_string(),
        contract::Installed::Partial(bytes) => format!("{} of {} MB downloaded, the rest is downloaded first", mb(bytes), mb(model.bytes)),
        contract::Installed::Unverified(why) => format!("its file is checked first ({why})"),
    }
}

/// The machine's memory in MiB, as the kernel says it, and the memory of a
/// GPU with memory of its own that the model server runs a model on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MachineMemory {
    /// All of it.
    pub(crate) total: u64,
    /// What a model server could take now: what the kernel calls available,
    /// and what the model server that runs now holds of its own, since it
    /// ends when another model or another window is asked for.
    pub(crate) free: u64,
    /// What a model may take of the memory of the GPU the model server runs
    /// on now, when that GPU is a card with memory of its own: all of it but
    /// what the server leaves free there (`contract::FIT_TARGET_MIB`). The
    /// server puts what fits on the card and the rest in the machine's
    /// memory, and the next one, started in the same boot, takes the same
    /// GPU. `None` on the processor, on a GPU that shares the machine's
    /// memory, and when no model server runs: the status names a GPU of a
    /// server that runs alone.
    pub(crate) card: Option<u64>,
}

/// The figure of a line `<key>:  <n> kB` of a kernel record, in MiB.
pub(crate) fn mib_of(record: &str, key: &str) -> Option<u64> {
    record
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':')?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .map(|kib| kib / 1024)
}

/// The machine's memory now. A machine whose records cannot be read has
/// none to say, and nothing is said of memory there.
pub(crate) fn machine_memory(env: &Env) -> Option<MachineMemory> {
    let meminfo = std::fs::read_to_string(env.proc.join("meminfo")).ok()?;
    let total = mib_of(&meminfo, "MemTotal")?;
    let available = mib_of(&meminfo, "MemAvailable")?;
    let running = env.records().1.filter(|status| status.state.runs());
    // Of the model server that runs, its own memory: the pages of the
    // model's file it has mapped are in the kernel's figure already.
    let held = running
        .as_ref()
        .and_then(|status| status.pid)
        .and_then(|pid| std::fs::read_to_string(env.proc.join(pid.to_string()).join("status")).ok())
        .and_then(|status| mib_of(&status, "RssAnon"))
        .unwrap_or(0);
    // The card it runs on, which the next server takes too.
    let card = running
        .as_ref()
        .and_then(|status| status.device.as_ref())
        .filter(|device| !device.unified)
        .map(|device| device.total_mib.saturating_sub(contract::FIT_TARGET_MIB));
    Some(MachineMemory { total, free: (available + held).min(total), card })
}

/// A figure in MiB as it is said: gigabytes of 1,024 MiB with one decimal,
/// as the sizes of the files are said in megabytes of 1,024 KiB.
pub(crate) fn gb(mib: u64) -> String {
    format!("{:.1}", mib as f64 / 1024.0)
}

/// Whether the model server would be started with the model's image file:
/// when the file is there and checked, and when the model is not, since an
/// install brings both.
pub(crate) fn would_read_images(model: &contract::NativeModel, env: &Env) -> bool {
    contract::installed_part(model, contract::Part::Images, &env.models) == contract::Installed::Verified
        || contract::installed(model, &env.models) != contract::Installed::Verified
}

/// What is said of memory when a model is asked for on a machine that is
/// short of it, by the measured figures (`NativeModel::loaded_mib`,
/// `growth_mib`) against what the kernel says is free. Nothing is refused
/// on a figure: the operator knows, and decides ([`ask`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryNote {
    /// Whether what the model takes when it is loaded is itself more than
    /// the machine has free; else it is what its server may grow to.
    pub(crate) at_the_load: bool,
    pub(crate) text: String,
}

/// Where a note is said. It decides the remedy the note names: a command
/// that is answered there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// Before a session (the wizard): the commands that change what is
    /// loaded are not answered yet.
    BeforeASession,
    /// In a session. `kept_with` is the window the model is kept loaded
    /// with now, when it is the model kept loaded: a window the note names
    /// is another one.
    InASession { kept_with: Option<u32> },
}

impl Place {
    /// In a session, of a model that is not the one kept loaded.
    pub(crate) const IN_A_SESSION: Place = Place::InASession { kept_with: None };
}

/// The largest window below `context`, of 1,024 tokens doubled, whose load
/// the machine has free: the example a note names. `None` when not even
/// the smallest is free.
fn window_that_fits(model: &contract::NativeModel, context: u32, images: bool, free: u64) -> Option<u32> {
    std::iter::successors(Some(contract::SMALLEST_CONTEXT), |tokens| tokens.checked_mul(2))
        .take_while(|tokens| *tokens < context && *tokens <= model.largest_context && model.loaded_mib(*tokens, images) <= free)
        .last()
}

/// The note for `model` with a window of `context` tokens, when the machine
/// is short for it. `place` says which commands are answered where it is
/// said: before a session the ones that change what is loaded are not. A
/// model on a card of its own takes the machine's memory for what the card
/// does not hold, and its server's growth, the prompts it keeps, is in the
/// machine's memory wherever the model runs.
pub(crate) fn memory_note(model: &contract::NativeModel, context: u32, images: bool, machine: Option<MachineMemory>, place: Place) -> Option<MemoryNote> {
    let machine = machine?;
    let card = machine.card.unwrap_or(0);
    let loaded = model.loaded_mib(context, images);
    let growth = model.growth_mib(context, images);
    let with_images = if images { ", its image file included" } else { "" };
    let (has, whole) = match machine.card {
        Some(card) => (
            format!("this machine has {} GB free for it ({} GB in all) and its GPU {} GB of its own", gb(machine.free), gb(machine.total), gb(card)),
            "this machine and its GPU",
        ),
        None => (format!("this machine has {} GB free for it ({} GB in all)", gb(machine.free), gb(machine.total)), "this machine"),
    };
    let in_session = matches!(place, Place::InASession { .. });
    let window = if in_session { "/native context <tokens>" } else { "/native context <tokens>, once the setup is done" };
    if loaded > machine.free + card {
        // A smaller window is advice only where one is small enough: a
        // model whose file is larger than the machine's memory fits at no
        // window, and the note says that in place of the advice.
        let least = model.loaded_mib(contract::SMALLEST_CONTEXT, images);
        let smaller = if context <= contract::SMALLEST_CONTEXT {
            String::new()
        } else if least > machine.total + card {
            format!(
                " No window makes it fit {whole}: with the smallest, {} tokens, it takes about {} GB.",
                contract::SMALLEST_CONTEXT,
                gb(least)
            )
        } else if least > machine.free + card {
            format!(
                " No window makes it fit what is free: with the smallest, {} tokens, it takes about {} GB.",
                contract::SMALLEST_CONTEXT,
                gb(least)
            )
        } else {
            let rate = format!(" A smaller window takes less, about {} MB for every 1,024 tokens", model.memory.per_32768 / 32);
            // In a session a window that fits is named with the command
            // that loads the model with it, whether or not the model is the
            // one kept loaded: `/native context` is answered for that one
            // alone. The window the model has now is not named as another.
            let fits = match place {
                Place::InASession { kept_with } => window_that_fits(model, context, images, machine.free + card).filter(|fits| Some(*fits) != kept_with),
                Place::BeforeASession => None,
            };
            match fits {
                Some(fits) => format!("{rate}: with {fits} tokens about {} GB (/native use {} {fits}).", gb(model.loaded_mib(fits, images)), model.id),
                None => format!("{rate} ({window})."),
            }
        };
        return Some(MemoryNote {
            at_the_load: true,
            text: format!(
                "Memory: {} with a context window of {context} tokens takes about {} GB when it is loaded{with_images}, as measured, and {has}. Without the room the whole machine can stall while the model loads, its answers come very slowly, or the kernel ends the model server.{smaller}",
                model.label,
                gb(loaded)
            ),
        });
    }
    if loaded.saturating_sub(card) + growth > machine.free {
        let frees = if in_session { " /native off and /native use free what it kept." } else { "" };
        return Some(MemoryNote {
            at_the_load: false,
            text: format!(
                "Memory: {} with a context window of {context} tokens takes about {} GB when it is loaded{with_images}, as measured, and its model server can grow by up to {} GB as a session goes on: it keeps what it read of earlier prompts. For both {has}. When memory runs short the answers come slowly, or the kernel ends the model server and embrad starts it again.{frees} A smaller window lowers both figures ({window}).",
                model.label,
                gb(loaded),
                gb(growth)
            ),
        });
    }
    None
}

/// The load that was last asked for and not made, because it takes more
/// than the machine had free: the model and its window. One for the brain
/// ([`Told::shared`]), kept in memory: asked for once more the load is
/// made, whichever console asks, and a restart of the brain forgets it, so
/// the next ask is told again.
#[derive(Clone, Debug, Default)]
pub(crate) struct Told(Arc<Mutex<Option<(&'static str, u32)>>>);

impl Told {
    /// The brain's own: every console asks the same one.
    pub(crate) fn shared() -> &'static Told {
        static SHARED: OnceLock<Told> = OnceLock::new();
        SHARED.get_or_init(Told::default)
    }

    fn lock(&self) -> MutexGuard<'_, Option<(&'static str, u32)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What becomes of a load that is asked for in a session ([`ask`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// It is made. The note, when there is one, is of what the model's
    /// server may grow to, and is said after the load's own sentence.
    Made(Option<String>),
    /// It takes more than the machine has free, the console was told so,
    /// and this is the same ask once more: it is made, and nothing more is
    /// said of memory.
    MadeWhenAskedAgain,
    /// It takes more than the machine has free and is not made: the note,
    /// which ends with how it is made all the same ([`HELD`]).
    Held(String),
}

/// What a load that is not made is told after its note.
pub(crate) const HELD: &str = "Nothing was changed. Ask once more to load it all the same.";

/// A load of `model` with a window of `context` tokens is asked for in a
/// session. One that takes more when it is loaded than the machine has free
/// is not made the first time: the console is told so, with the figures and
/// a window that fits when one does, and the same ask once more is made.
/// With little memory the kernel first takes back the pages it can read
/// again from a file, every program's and the model's own, and ends a
/// process only when none is left to take. Until then the whole machine
/// waits for its disk, and the mark embrad gives the model server
/// (`oom_score_adj`: the first process the kernel ends) has nothing to act
/// on. Nothing is refused on a figure, and a machine whose memory the
/// kernel does not say is asked nothing twice.
pub(crate) fn ask(told: &Told, model: &contract::NativeModel, context: u32, images: bool, machine: Option<MachineMemory>, place: Place) -> Asked {
    let this = (model.id, context);
    let mut last = told.lock();
    match memory_note(model, context, images, machine, place) {
        Some(note) if note.at_the_load && *last == Some(this) => {
            *last = None;
            Asked::MadeWhenAskedAgain
        }
        Some(note) if note.at_the_load => {
            *last = Some(this);
            Asked::Held(format!("{} {HELD}", note.text))
        }
        // A load that is made ends what was told of another: the machine
        // is not as it was, and that one is told again when it is asked for.
        note => {
            *last = None;
            Asked::Made(note.map(|note| note.text))
        }
    }
}

/// Whether asking for `model` with a window of `context` tokens asks embrad
/// for anything the record does not ask already: another model, another
/// window, or a model server embrad no longer starts, which the ask starts
/// again ([`ask_again_if_halted`]). An ask that changes nothing loads
/// nothing.
pub(crate) fn asks_for_a_load(env: &Env, model: &contract::NativeModel, context: u32) -> bool {
    let (wanted, status) = env.records();
    let asked_already = wanted.is_ok_and(|wanted| wanted.is_some_and(|wanted| wanted.model.id == model.id && wanted.context == context));
    let halted =
        status.is_some_and(|status| status.state == ServiceState::Halted && status.model.is_some_and(|of| of.id == model.id) && status.context == Some(context));
    !asked_already || halted
}

/// The question that offers the catalogue's models, and its options: the
/// ids, with `current` (the model kept loaded) first, since a console's
/// selector starts on the first option whatever the default. `/model`,
/// `/provider --setup native` and the wizard ask it. Each model is said
/// with what it takes when it is loaded with the window `window_of` gives
/// it, and the machine with what it has: the choice is made here, and at
/// the first boot it is not taken back before Learning Mode is over.
pub(crate) fn catalogue_question(current: Option<&str>, env: &Env, window_of: &dyn Fn(&contract::NativeModel) -> u32) -> (String, Vec<String>) {
    let mut ids: Vec<String> = contract::CATALOGUE.iter().map(|m| m.id.to_string()).collect();
    if let Some(at) = current.and_then(|current| ids.iter().position(|id| id == current)) {
        let kept = ids.remove(at);
        ids.insert(0, kept);
    }
    let stands: Vec<String> = contract::CATALOGUE
        .iter()
        .map(|m| {
            // A policy on a model's use is named where the model is
            // offered; the pick asks for its acceptance (`terms_question`).
            let policy = m.use_policy.map(|policy| format!(", with its maker's {}", policy.name)).unwrap_or_default();
            format!(
                "{} is {} ({}, {} MB{policy}): {}, about {} GB of memory when loaded",
                m.id,
                m.label,
                m.quantisation,
                mb(m.bytes),
                file_words(m, env),
                gb(m.loaded_mib(window_of(m), would_read_images(m, env)))
            )
        })
        .collect();
    let machine = machine_memory(env)
        .map(|machine| {
            let card = machine.card.map(|card| format!(", and its GPU {} GB of its own", gb(card))).unwrap_or_default();
            format!(" This machine has {} GB of memory, {} GB of it free for a model now{card}.", gb(machine.total), gb(machine.free))
        })
        .unwrap_or_default();
    (format!("Select a native model (experimental). {}.{machine}", stands.join("; ")), ids)
}

// ── A model's terms ──────────────────────────────────────────────────────
//
// A model that comes with a policy on its use (`contract::UsePolicy`) is
// installed, imported and loaded on a machine only after the operator
// accepted that policy there. The updater and embrad hold the rule for
// every way in (`model-install`, `model-import`, the keeper's start); here
// are the words the brain says and the record it writes.

/// The answer to the question about a model's terms that accepts nothing.
/// It is the question's first option: a console's selector stands on its
/// first option, so Enter alone accepts nothing.
pub(crate) const TERMS_DECLINE: &str = "I do not accept";

/// Where an acceptance was given, as its record says: a `/native accept`.
pub(crate) const ACCEPTED_BY_COMMAND: &str = "command";
/// The model question of `/model` and of `/provider --setup native`.
pub(crate) const ACCEPTED_AT_THE_QUESTION: &str = "question";
/// The first boot's model question.
pub(crate) const ACCEPTED_AT_THE_WIZARD: &str = "wizard";

/// The answer that accepts `policy`.
pub(crate) fn terms_accept_option(policy: &contract::UsePolicy) -> String {
    format!("I accept the {}", policy.name)
}

/// The question about the terms `model` comes with, when it comes with a
/// policy that is not accepted on this machine: the policy's notice word
/// for word, then the question, and the two answers, the refusing one
/// first. `None` when nothing is open: the model comes with its licence
/// alone, or its policy is accepted here.
pub(crate) fn terms_question(model: &contract::NativeModel, env: &Env) -> Option<(String, Vec<String>)> {
    let policy = model.use_policy?;
    if contract::terms_settled(model, &env.terms()) {
        return None;
    }
    Some((
        format!("{}\n\nDo you accept the {} for {} on this machine?", policy.notice, policy.name, model.label),
        vec![TERMS_DECLINE.to_string(), terms_accept_option(&policy)],
    ))
}

/// Whether `answer` to [`terms_question`] accepts: the accepting option's
/// own words and nothing else. An empty answer, a word of the operator's
/// own and the refusing option all accept nothing.
pub(crate) fn terms_answer_accepts(model: &contract::NativeModel, answer: &str) -> bool {
    model.use_policy.is_some_and(|policy| answer.trim().eq_ignore_ascii_case(&terms_accept_option(&policy)))
}

/// Record the operator's acceptance of `model`'s terms, given now on the
/// surface `by`. `Ok(None)` for a model that comes with its licence alone.
pub(crate) fn accept_terms(model: &contract::NativeModel, env: &Env, by: &str) -> Result<Option<contract::Accepted>, String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    contract::accept_terms(model, &env.terms(), now, by)
        .map_err(|e| format!("the acceptance could not be written to {} ({e})", contract::terms_path(&env.terms(), model).display()))
}

/// What a command that would install or load `model` answers while its
/// terms are open: the policy's notice word for word, then what was not
/// done (`not_done`: "installed", "loaded") with the two commands. `None`
/// when nothing is open.
pub(crate) fn terms_refusal(model: &contract::NativeModel, env: &Env, not_done: &str) -> Option<String> {
    let policy = model.use_policy?;
    let contract::Terms::Open(why) = contract::terms_of(model, &env.terms()) else { return None };
    let open = contract::terms_open_words(model)?;
    // A record that is there and does not count is said: one of another
    // date of the policy, or one that is not valid.
    let record = if why == contract::NO_ACCEPTANCE { String::new() } else { format!(" Its record: {why}.") };
    Some(format!("{}\n\nNot {not_done}: {open}.{record} Nothing was changed.", policy.notice))
}

/// When an acceptance was given, for a line that shows it.
fn accepted_when(accepted: &contract::Accepted) -> String {
    match chrono::DateTime::from_timestamp(i64::try_from(accepted.at).unwrap_or(i64::MAX), 0) {
        Some(at) => at.format("%Y-%m-%d %H:%M UTC").to_string(),
        None => format!("{} s after 1970", accepted.at),
    }
}

/// Where an acceptance was given, in words: the record's own word when it
/// is none of the brain's.
fn accepted_where(accepted: &contract::Accepted) -> String {
    match accepted.by.as_str() {
        ACCEPTED_BY_COMMAND => "with /native accept".to_string(),
        ACCEPTED_AT_THE_QUESTION => "at the model question".to_string(),
        ACCEPTED_AT_THE_WIZARD => "at the first boot's model question".to_string(),
        other => format!("by {other}"),
    }
}

/// `/native terms <model>`: the terms `model` comes with and how they stand
/// on this machine. A policy's notice is shown word for word.
pub(crate) fn terms_of_one(model: &contract::NativeModel, env: &Env) -> String {
    let Some(policy) = model.use_policy else {
        return format!("{} ({}) comes with its licence alone, {}: there is nothing to accept.", model.id, model.label, model.licence);
    };
    let stands = match contract::terms_of(model, &env.terms()) {
        contract::Terms::Accepted(accepted) => format!("accepted ({}, {})", accepted_when(&accepted), accepted_where(&accepted)),
        contract::Terms::Open(why) => {
            let record = if why == contract::NO_ACCEPTANCE { String::new() } else { format!(" ({why})") };
            format!(
                "not accepted{record}: /native accept {} accepts it, and until then {} is neither installed, imported nor loaded here",
                model.id, model.id
            )
        }
        contract::Terms::None => "nothing to accept".to_string(),
    };
    format!("{}\n\nOn this machine the {} of {} is {stands}.", policy.notice, policy.name, policy.reviewed)
}

/// `/native terms`: a line a model of the catalogue, its licence with the
/// policy on its use and how that stands on this machine.
pub(crate) fn terms_of_all(env: &Env) -> String {
    let mut lines = vec!["The licences and terms of the native models (experimental):".to_string()];
    for model in &contract::CATALOGUE {
        let stands = match (model.use_policy, contract::terms_of(model, &env.terms())) {
            (None, _) | (_, contract::Terms::None) => "; nothing beside its licence".to_string(),
            (Some(policy), contract::Terms::Accepted(accepted)) => {
                format!(" ({}, of {}): accepted on this machine ({})", policy.url, policy.reviewed, accepted_when(&accepted))
            }
            (Some(policy), contract::Terms::Open(_)) => format!(
                " ({}, of {}): not accepted on this machine. /native terms {} shows it, and /native accept {} accepts it",
                policy.url, policy.reviewed, model.id, model.id
            ),
        };
        lines.push(format!("  {}  {}: {}{stands}.", model.id, model.label, model.licence_words()));
    }
    lines.join("\n")
}

/// `/native accept <model>`: the acceptance recorded, and what is said.
/// `Err` is why nothing was recorded.
pub(crate) fn accept_by_command(model: &contract::NativeModel, env: &Env) -> Result<String, String> {
    let Some(policy) = model.use_policy else {
        return Ok(format!("{} ({}) comes with its licence alone, {}: there is nothing to accept.", model.id, model.label, model.licence));
    };
    if let contract::Terms::Accepted(accepted) = contract::terms_of(model, &env.terms()) {
        return Ok(format!(
            "The {} that {} comes with is accepted on this machine already ({}, {}). Nothing was changed.",
            policy.name,
            model.id,
            accepted_when(&accepted),
            accepted_where(&accepted)
        ));
    }
    accept_terms(model, env, ACCEPTED_BY_COMMAND)?;
    Ok(format!(
        "{}\n\nAccepted on this machine and recorded: the {} of {}, which {} comes with. /native install {} downloads the model, /native use {} loads it, and an upload of its files is taken.",
        policy.notice, policy.name, policy.reviewed, model.label, model.id, model.id
    ))
}

/// Ask for no model, when the record asks for one: the wizard's way back
/// from the native answer. `true` when the record was written.
pub(crate) fn ask_for_none(env: &Env) -> bool {
    match contract::read_settings(&env.settings) {
        Ok(None) => false,
        Ok(Some(_)) | Err(_) => contract::write_settings(&env.settings, None).is_ok(),
    }
}

/// What the stored configuration asks embrad for: the model kept loaded
/// with its window, or none. A stored window the model cannot be given (a
/// catalogue that changed under it) is the model's default.
pub(crate) fn wanted_by(oc: &OpenAiCompatConfig) -> Result<Option<Wanted>, String> {
    if oc.native_model.is_empty() {
        return Ok(None);
    }
    let Some(model) = oc.chosen_native_model() else {
        return Err(format!("the stored native model '{}' is not one this release knows", oc.native_model));
    };
    Ok(Some(Wanted { model, context: oc.native_context(model) }))
}

/// What [`follow`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Followed {
    /// The record said it already; nothing was written.
    AsItWas,
    /// The record was written: the model now asked for, or none.
    Written(Option<Wanted>),
}

/// Make the record say what the stored configuration asks. The provider is
/// no part of it: a model stays loaded while another provider leads.
pub(crate) fn follow(env: &Env, oc: &OpenAiCompatConfig) -> Result<Followed, String> {
    let wanted = wanted_by(oc)?;
    // A record that cannot be read says nothing, and is written anew.
    if contract::read_settings(&env.settings).is_ok_and(|stored| stored == wanted) {
        return Ok(Followed::AsItWas);
    }
    contract::write_settings(&env.settings, wanted.as_ref())
        .map_err(|e| format!("the native model's settings could not be written to {}: {e}", env.settings.display()))?;
    Ok(Followed::Written(wanted))
}

/// What a request to a native model does, by the two records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// The server stands behind the model asked for, loading or ready; or
    /// the machine has no status (no embrad: a development host).
    Go,
    /// embrad has not looked at the record since it changed.
    Wait,
    /// No server will come, and why.
    No(Refusal),
}

/// Why no server will come for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// The reason, as a phrase that stands after a colon.
    pub(crate) why: String,
    /// The reason is the model server's state, of which `/native` shows
    /// more. A request's sentence names the command; the health probe's
    /// notice names it itself.
    see_native: bool,
}

impl Refusal {
    fn of(why: String) -> Gate {
        Gate::No(Refusal { why, see_native: false })
    }

    /// What a request is told.
    pub(crate) fn sentence(&self) -> String {
        if self.see_native {
            format!("{}. /native shows what the model server is doing", self.why)
        } else {
            self.why.clone()
        }
    }
}

/// The model that settings another release wrote ask for, where that is why
/// the record is refused: its name out of the record's own refusal
/// (`model=<name>: not a native model this release knows`).
pub(crate) fn stale_model(why: &str) -> Option<&str> {
    why.strip_suffix(contract::NOT_A_MODEL)?.strip_suffix(": ")?.strip_prefix("model=")
}

/// Whether the model server is the one a request for `model` is meant for.
pub(crate) fn gate(wanted: &Result<Option<Wanted>, String>, status: Option<&Status>, model: &str) -> Gate {
    let Some(status) = status else { return Gate::Go };
    if status.state == ServiceState::Disabled {
        return Refusal::of(said(status));
    }
    let wanted = match wanted {
        // Settings for a model this release's catalogue does not have: no
        // server will come for it, and the two ways on are said. Neither is
        // run before a session: a first boot that stopped in Learning Mode
        // before its soul was sealed, on a release that had the model, gets
        // no model's answer under this one (a limitation the manual states;
        // the setup is not run again over a configuration that is stored,
        // and only the import of an identity graph, offered again where it
        // stopped in the identity phase, seals a soul without a model).
        Err(why) => {
            return Refusal::of(match stale_model(why) {
                Some(model) => format!(
                    "{model} is no model of this release's catalogue, so no model server runs for it: /native use <model> asks for a model the catalogue has, or /provider <name>, with no session open, switches to another provider (both once setup is complete)"
                ),
                None => format!("the native model's settings cannot be read ({why})"),
            });
        }
        Ok(None) => return Refusal::of(PresetNotReady::NoModel(OpenAiCompatPreset::Native).to_string()),
        Ok(Some(wanted)) => wanted,
    };
    if wanted.model.id != model {
        return Refusal::of(format!("the model server is asked for {} and the request is for {model}", wanted.model.id));
    }
    if status.model != Some(wanted.model) || status.context != Some(wanted.context) {
        return Gate::Wait;
    }
    match status.state {
        ServiceState::Loading | ServiceState::Ready => Gate::Go,
        ServiceState::Unavailable | ServiceState::Halted => {
            Gate::No(Refusal { why: format!("the native model is not loaded: {}", said(status)), see_native: true })
        }
        // embrad starts the server at its next look or two.
        ServiceState::Starting => Gate::Wait,
        // Neither names a model, so neither is about what is asked.
        ServiceState::Off | ServiceState::Disabled => Gate::Wait,
    }
}

/// embrad's reason, or the state's word when it gave none.
fn said(status: &Status) -> String {
    if status.reason.is_empty() { format!("the model server is {}", status.state.as_str()) } else { status.reason.clone() }
}

/// Wait until the model server is the one a request for `model` is meant
/// for. A server that will not come ends the request at once; an embrad that
/// has not followed is waited for a second at a time, as long as the model
/// wait allows.
pub(crate) async fn until_followed(env: &Env, model: &str, wait: Duration) -> Result<(), ProviderError> {
    let started = tokio::time::Instant::now();
    loop {
        let (wanted, status) = env.records();
        match gate(&wanted, status.as_ref(), model) {
            Gate::Go => return Ok(()),
            Gate::No(refusal) => return Err(ProviderError::Connect(refusal.sentence())),
            Gate::Wait if started.elapsed() >= wait => {
                let state = status.map_or("not there", |s| s.state.as_str());
                return Err(ProviderError::NotLoaded(format!(
                    "embrad has not started the native model after {}: its status is {state}; the request was dropped. /native shows what the model server is doing, and /model-wait sets how long embraOS waits",
                    span_words(wait)
                )));
            }
            Gate::Wait => tokio::time::sleep(FOLLOW_POLL).await,
        }
    }
}

/// A model server that ended three times before it answered is no longer
/// started until the record changes, and asking for the same model again
/// changes nothing in it. So when embrad's status is halted on what the
/// record asks: the record asks for none, embrad is waited for until it
/// says so, and the record asks again, which begins its counts anew.
/// `Ok(false)` when nothing is halted, and nothing was touched.
pub(crate) async fn ask_again_if_halted(env: &Env) -> Result<bool, String> {
    let (wanted, status) = env.records();
    let (Ok(Some(wanted)), Some(status)) = (wanted, status) else { return Ok(false) };
    if status.state != ServiceState::Halted || status.model != Some(wanted.model) || status.context != Some(wanted.context) {
        return Ok(false);
    }
    let write = |wanted: Option<&Wanted>| {
        contract::write_settings(&env.settings, wanted)
            .map_err(|e| format!("the native model's settings could not be written to {}: {e}", env.settings.display()))
    };
    write(None)?;
    let started = tokio::time::Instant::now();
    let let_go = loop {
        tokio::time::sleep(FOLLOW_POLL).await;
        match env.records().1 {
            Some(status) if status.state == ServiceState::Off => break true,
            _ if started.elapsed() >= RELEASE_WAIT => break false,
            _ => {}
        }
    };
    // Asked for again either way: the record never stays without the model
    // the configuration keeps.
    write(Some(&wanted))?;
    if let_go {
        Ok(true)
    } else {
        Err(format!("embrad did not let go of the model server within {} seconds", RELEASE_WAIT.as_secs()))
    }
}

/// The model server in a few words for a status line, by the two records;
/// `None` on a machine without embrad's status.
pub(crate) fn server_words(env: &Env) -> Option<String> {
    server_said(env, false)
}

/// The same for `/native`, which says more: with the CPU backend the
/// server's loader takes on this processor, once embrad has asked the
/// server's program and the status names it.
pub(crate) fn server_words_with_backend(env: &Env) -> Option<String> {
    server_said(env, true)
}

fn server_said(env: &Env, with_backend: bool) -> Option<String> {
    let (wanted, status) = env.records();
    Some(said_of_server(wanted.as_ref().ok().and_then(|wanted| wanted.as_ref()), &status?, with_backend))
}

/// The model that is asked for and its server, for `system_status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AskedModel {
    /// The model the record asks for.
    pub(crate) model: &'static str,
    /// Its server in `/native`'s words ([`server_words_with_backend`]).
    pub(crate) server: String,
    /// The GPU the server runs the model on: while a server runs for what
    /// is asked and embrad's status names one, which is when the words do.
    pub(crate) device: Option<contract::Device>,
}

/// What the two records say of the model that is asked for, read once;
/// `None` while the record asks for none, and on a machine without embrad's
/// status.
pub(crate) fn asked_model(env: &Env) -> Option<AskedModel> {
    let (wanted, status) = env.records();
    let (wanted, status) = (wanted.ok().flatten()?, status?);
    let follows = status.model == Some(wanted.model) && status.context == Some(wanted.context);
    Some(AskedModel {
        model: wanted.model.id,
        server: said_of_server(Some(&wanted), &status, true),
        device: status.device.clone().filter(|_| follows && status.state.runs()),
    })
}

/// What `status` says of the server, beside what the record asks.
fn said_of_server(asked: Option<&Wanted>, status: &Status, with_backend: bool) -> String {
    // Whether the status is about what the record asks now.
    let follows = asked.is_some_and(|wanted| status.model == Some(wanted.model) && status.context == Some(wanted.context));
    // Said of a server that runs for what is asked, and of no other state.
    let backend = status.backend.as_deref().filter(|_| with_backend).map(|name| format!(", processor backend {name}")).unwrap_or_default();
    // The GPU it runs on, when it runs on one.
    let backend = match &status.device {
        Some(device) => format!(", on {} ({}){backend}", device.name, device.description),
        None => backend,
    };
    match (status.state, asked) {
        (ServiceState::Disabled, _) => said(status),
        (_, None) => "off".to_string(),
        (_, Some(wanted)) if !follows => format!("embrad is about to start it for {}", wanted.model.id),
        // Whether it reads images is the server's own matter: it was
        // started with the model's image file, or without.
        (ServiceState::Ready, Some(wanted)) if status.images => format!("ready, context window {}, reads images{backend}", wanted.context),
        (ServiceState::Ready, Some(wanted)) => {
            format!("ready, context window {}, reads text alone (its image file is not installed){backend}", wanted.context)
        }
        (ServiceState::Loading, Some(wanted)) => format!("loading {}, context window {}{backend}", wanted.model.id, wanted.context),
        (ServiceState::Starting, Some(wanted)) => format!("starting {}: {}", wanted.model.id, said(status)),
        (ServiceState::Unavailable | ServiceState::Halted | ServiceState::Off, Some(_)) => format!("not loaded: {}", said(status)),
    }
}

/// What the records say of a model server that does not answer on its port.
/// The provider probe asks it, and a request that found nobody listening
/// (`openai_compat::native::until_loaded`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoAnswer {
    /// One is coming: embrad has not followed the record yet, or it started
    /// the server and the server does not listen yet (it opens its port once
    /// its backends have started).
    Starting,
    /// None will come, and why: the probe says its reason (`why`), a
    /// request its sentence.
    NotLoaded(Refusal),
    /// The records do not say: no status, or one that says the server
    /// answers.
    Unknown,
}

pub(crate) fn no_answer(env: &Env, model: &str) -> NoAnswer {
    let (wanted, status) = env.records();
    match gate(&wanted, status.as_ref(), model) {
        Gate::Wait => NoAnswer::Starting,
        Gate::No(refusal) => NoAnswer::NotLoaded(refusal),
        Gate::Go => match status.map(|s| s.state) {
            Some(ServiceState::Loading | ServiceState::Starting) => NoAnswer::Starting,
            Some(ServiceState::Ready | ServiceState::Off | ServiceState::Disabled | ServiceState::Unavailable | ServiceState::Halted) | None => {
                NoAnswer::Unknown
            }
        },
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A machine in a directory of its own, with no record in it.
    pub(crate) fn machine(tag: &str) -> (PathBuf, Env) {
        let root = std::env::temp_dir().join(format!("embra-brain-native-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("run")).unwrap();
        let env = Env {
            settings: root.join("state").join("native-model").join("settings"),
            status: root.join("run").join("native-model-status"),
            models: root.join("data").join("models"),
            updater: vec![OsString::from("/nonexistent/embra-update")],
            // No record of the machine's memory: nothing is said of it
            // unless a test writes one (`memory`).
            proc: root.join("proc"),
            key: root.join("run").join("keys").join("model-server.key"),
        };
        (root, env)
    }

    /// The machine's memory as the kernel would say it, in MiB.
    pub(crate) fn memory(env: &Env, total_mib: u64, available_mib: u64) {
        std::fs::create_dir_all(&env.proc).unwrap();
        std::fs::write(
            env.proc.join("meminfo"),
            format!("MemTotal:       {} kB\nMemFree:          1024 kB\nMemAvailable:   {} kB\nBuffers:            0 kB\n", total_mib * 1024, available_mib * 1024),
        )
        .unwrap();
    }

    /// A model's file as the updater leaves it: of the catalogue's size
    /// (sparse: no byte is written) with the record that vouches for it.
    pub(crate) fn install(model: &'static contract::NativeModel, env: &Env) {
        std::fs::create_dir_all(model.dir(&env.models)).unwrap();
        let file = std::fs::File::create(model.file_path(&env.models)).unwrap();
        file.set_len(model.bytes).unwrap();
        let meta = std::fs::metadata(model.file_path(&env.models)).unwrap();
        contract::write_verified(&model.verified_path(&env.models), &contract::Verified::of(model, &meta)).unwrap();
        assert_eq!(contract::installed(model, &env.models), contract::Installed::Verified);
    }

    /// A stand-in for the updater: a shell script, run as `/bin/sh <script>`
    /// so that no test executes a file it has just written.
    pub(crate) fn stand_in(root: &std::path::Path, body: &str) -> Vec<OsString> {
        let script = root.join("updater.sh");
        std::fs::write(&script, format!("{body}\n")).unwrap();
        vec![OsString::from("/bin/sh"), script.into_os_string()]
    }

    /// embrad's status for what is asked: `state` about `wanted`.
    pub(crate) fn status(state: ServiceState, wanted: Option<Wanted>, reason: &str) -> Status {
        let mut status = Status::of(state, 100);
        status.model = wanted.map(|w| w.model);
        status.context = wanted.map(|w| w.context);
        status.pid = state.runs().then_some(4242);
        status.reason = reason.to_string();
        status
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{install, machine, memory, status};
    use super::*;
    use embra_boot::native_model::by_id;

    /// A request and the key go to the model server's port only while
    /// nobody listens there or root does, as embrad's server: a process of
    /// another user that took the port is sent neither. The kernel's tables
    /// say who listens: a line a socket, the local address and port in
    /// hexadecimal, the state (`0A` listens), the user's id.
    #[test]
    fn the_key_is_sent_to_a_listener_that_is_roots_and_to_no_other() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";
        let line = |local: &str, state: &str, uid: u32| format!("   0: {local} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000 {uid:>5}        0 4242 1 0000000000000000 100 0 0 10 0");
        let table = |lines: &[String]| format!("{header}\n{}\n", lines.join("\n"));
        assert_eq!(listener_owner(&[table(&[line("0100007F:1F9B", "0A", 0)])], 8091), Some(0));
        assert_eq!(listener_owner(&[table(&[line("0100007F:1F9B", "0A", 65534)])], 8091), Some(65534));
        assert_eq!(listener_owner(&[table(&[line("0100007F:1F9B", "01", 65534), line("0100007F:1F9A", "0A", 65534)])], 8091), None, "a connection is no listener, nor another port's");
        let v6 = table(&[line("00000000000000000000000000000000:1F9B", "0A", 3346)]);
        assert_eq!(listener_owner(&[table(&[]), v6], 8091), Some(3346), "over IPv6, on any address");

        let (root, env) = test_support::machine("listener");
        std::fs::create_dir_all(env.proc.join("net")).unwrap();
        std::fs::create_dir_all(env.key.parent().unwrap()).unwrap();
        std::fs::write(&env.key, "stand-in-key\n").unwrap();
        let own = format!("{}/v1/chat/completions", contract::BASE_URL);
        assert_eq!(env.may_send(&own), Ok(()), "nobody listens: the connection fails, and the request waits as embrad's records say");
        std::fs::write(env.proc.join("net/tcp"), table(&[line("0100007F:1F9B", "0A", 0)])).unwrap();
        assert_eq!((env.may_send(&own), env.bearer().as_deref()), (Ok(()), Some("stand-in-key")), "root's: embrad's server, and its key");
        std::fs::write(env.proc.join("net/tcp"), table(&[line("0100007F:1F9B", "0A", 65534)])).unwrap();
        let refused = env.may_send(&own).unwrap_err();
        assert!(refused.starts_with("The model server's port 8091 is held by a process that is not the model server's (its user is 65534): nothing was sent to it."), "{refused}");
        assert_eq!(env.bearer(), None, "and no key");
        assert_eq!(env.may_send(contract::BASE_URL), Err(refused));
        assert_eq!(env.may_send("http://127.0.0.1:49152/v1/chat/completions"), Ok(()), "another address is not asked about");
        let code = include_str!("../provider/openai_compat/mod.rs");
        assert!(code.contains("self.native_env.may_send(url).map_err(ProviderError::Connect)?;\n                    self.post_once(url, body).await"), "every native send asks first");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn q27() -> Wanted {
        Wanted::new(by_id("qwen3.8-27b").unwrap())
    }

    fn q4() -> Wanted {
        Wanted::new(by_id("qwen4-35b-a3b").unwrap())
    }

    fn config(provider: &str, native_model: &str) -> crate::config::SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase2",
            "created_at": "", "version": "test", "api_provider": provider,
            "openai_compat": {"native_model": native_model}
        }))
        .expect("a configuration")
    }

    #[test]
    fn the_record_is_written_from_the_stored_configuration_and_left_when_it_says_the_same() {
        let (_root, env) = machine("follow");
        // No model, and no record: nothing is written, not even the directory.
        let mut cfg = config("anthropic", "");
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::AsItWas));
        assert!(!env.settings.parent().unwrap().exists());

        // A model: the record names it with its default window.
        cfg.openai_compat.set_model(OpenAiCompatPreset::Native, "qwen3.8-27b");
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::Written(Some(q27()))));
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(q27())));
        assert_eq!(q27().context, 65_536);
        let written = std::fs::metadata(&env.settings).unwrap().modified().unwrap();
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::AsItWas));
        assert_eq!(std::fs::metadata(&env.settings).unwrap().modified().unwrap(), written, "the file was not written again");

        // Its window, as the operator set it for this model.
        cfg.openai_compat.native_context_by_model.insert("qwen3.8-27b".into(), 32_768);
        let narrower = Wanted { context: 32_768, ..q27() };
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::Written(Some(narrower))));
        // Another model has its own window, the default here.
        cfg.openai_compat.set_model(OpenAiCompatPreset::Native, "qwen4-35b-a3b");
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::Written(Some(q4()))));
        // A stored window the model cannot be given is its default.
        cfg.openai_compat.native_context_by_model.insert("qwen4-35b-a3b".into(), 12);
        assert_eq!(wanted_by(&cfg.openai_compat), Ok(Some(q4())));

        // None: the record names none, and embrad ends the server.
        cfg.openai_compat.native_model.clear();
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::Written(None)));
        assert_eq!(contract::read_settings(&env.settings), Ok(None));
        assert_eq!(follow(&env, &cfg.openai_compat), Ok(Followed::AsItWas));

        // A record nobody can read says nothing and is written anew.
        std::fs::write(&env.settings, "model=qwen3.8-27b\nthreads=8\n").unwrap();
        cfg.openai_compat.set_model(OpenAiCompatPreset::Native, "qwen3.8-27b");
        assert!(matches!(follow(&env, &cfg.openai_compat), Ok(Followed::Written(Some(_)))));
        assert!(contract::read_settings(&env.settings).is_ok());

        // A model this release does not know is said, and the record stays.
        cfg.openai_compat.native_model = "qwen9-1t".into();
        assert_eq!(follow(&env, &cfg.openai_compat), Err("the stored native model 'qwen9-1t' is not one this release knows".into()));
        assert!(matches!(contract::read_settings(&env.settings), Ok(Some(_))));
    }

    /// `/native use` and `/native off` decide what is loaded; `/provider`
    /// does not. The same model is asked for under every provider, and
    /// leaving Native asks for nothing else.
    #[test]
    fn the_record_follows_the_model_kept_loaded_and_not_the_provider() {
        for provider in crate::provider::ProviderKind::ALL {
            let loaded = config(provider.as_str(), "qwen3.8-27b");
            assert_eq!(wanted_by(&loaded.openai_compat), Ok(Some(q27())), "{provider:?}");
            let none = config(provider.as_str(), "");
            assert_eq!(wanted_by(&none.openai_compat), Ok(None), "{provider:?}");
        }
    }

    #[test]
    fn a_request_goes_waits_or_is_told_why_by_the_two_records() {
        let asked = |wanted: Wanted| Ok(Some(wanted));
        let go = |state| gate(&asked(q27()), Some(&status(state, Some(q27()), "")), "qwen3.8-27b");
        assert_eq!(go(ServiceState::Ready), Gate::Go);
        assert_eq!(go(ServiceState::Loading), Gate::Go, "the request waits for the load at the server");
        // No status at all: no embrad on this machine, nothing to ask.
        assert_eq!(gate(&asked(q27()), None, "qwen3.8-27b"), Gate::Go);
        assert_eq!(gate(&Ok(None), None, "qwen3.8-27b"), Gate::Go);

        // embrad has not looked since the record changed: the status is about
        // nothing, about another model, or about another window.
        for stale in [
            status(ServiceState::Off, None, ""),
            status(ServiceState::Ready, Some(q4()), ""),
            status(ServiceState::Loading, Some(q4()), ""),
            status(ServiceState::Ready, Some(Wanted { context: 32_768, ..q27() }), ""),
            status(ServiceState::Halted, Some(q4()), "the model server ended 3 times before it answered"),
            status(ServiceState::Unavailable, None, "the settings were not taken (threads=8: not a setting this release knows)"),
        ] {
            assert_eq!(gate(&asked(q27()), Some(&stale), "qwen3.8-27b"), Gate::Wait, "{stale:?}");
        }

        // No server will come, and why.
        let no = |wanted: &Result<Option<Wanted>, String>, status: Status| match gate(wanted, Some(&status), "qwen3.8-27b") {
            Gate::No(refusal) => refusal.sentence(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            no(&Ok(None), status(ServiceState::Off, None, "")),
            "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental)."
        );
        assert_eq!(
            no(&asked(q27()), status(ServiceState::Unavailable, Some(q27()), "qwen3.8-27b is not installed")),
            "the native model is not loaded: qwen3.8-27b is not installed. /native shows what the model server is doing"
        );
        assert_eq!(
            no(&asked(q27()), status(ServiceState::Halted, Some(q27()), "the model server ended 3 times before it answered (signal 9: killed); nothing more is tried until the settings change")),
            "the native model is not loaded: the model server ended 3 times before it answered (signal 9: killed); nothing more is tried until the settings change. /native shows what the model server is doing"
        );
        assert_eq!(
            no(&asked(q27()), status(ServiceState::Halted, Some(q27()), "")),
            "the native model is not loaded: the model server is halted. /native shows what the model server is doing"
        );
        assert_eq!(
            no(&asked(q27()), status(ServiceState::Disabled, None, "native models are switched off on the kernel line (embra.native=0)")),
            "native models are switched off on the kernel line (embra.native=0)"
        );
        assert_eq!(
            no(&asked(q4()), status(ServiceState::Ready, Some(q4()), "")),
            "the model server is asked for qwen4-35b-a3b and the request is for qwen3.8-27b"
        );
        // Settings another release wrote for a model this catalogue does
        // not have: which model, and the two ways on. Any other record that
        // cannot be read says its own reason.
        assert_eq!(
            no(&Err("model=qwen3.5-4b: not a native model this release knows".into()), status(ServiceState::Unavailable, None, "")),
            "qwen3.5-4b is no model of this release's catalogue, so no model server runs for it: /native use <model> asks for a model the catalogue has, or /provider <name>, with no session open, switches to another provider (both once setup is complete)"
        );
        assert_eq!(
            no(&Err("context=many: not a number of tokens".into()), status(ServiceState::Off, None, "")),
            "the native model's settings cannot be read (context=many: not a number of tokens)"
        );
        assert_eq!(stale_model("model=qwen3.5-4b: not a native model this release knows"), Some("qwen3.5-4b"));
        for other in ["context=many: not a number of tokens", "not a native model this release knows", "state=off: not a native model this release knows", ""] {
            assert_eq!(stale_model(other), None, "{other:?}");
        }
    }

    /// A day on the paused clock around a wait under test: a wait that has
    /// lost its bound is at this deadline at once, where it would never end.
    async fn within_a_day<T>(wait: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(24 * 3600), wait).await.expect("the wait ends by its own bound")
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waits_until_embrad_has_followed_the_record() {
        let (_root, env) = machine("until-followed");
        contract::write_settings(&env.settings, Some(&q27())).unwrap();
        // embrad still says what it kept before: the larger model, ready.
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(q4()), "")).unwrap();

        let start = tokio::time::Instant::now();
        let embrad = {
            let path = env.status.clone();
            async move {
                // Between two of the request's looks, which fall on whole seconds.
                tokio::time::sleep(Duration::from_millis(3500)).await;
                contract::write_status(&path, &status(ServiceState::Loading, Some(q27()), "")).unwrap();
            }
        };
        let (went, ()) = within_a_day(async { tokio::join!(until_followed(&env, "qwen3.8-27b", Duration::from_secs(300)), embrad) }).await;
        assert!(went.is_ok(), "{went:?}");
        assert_eq!(start.elapsed(), Duration::from_secs(4), "at its first look after embrad's");

        // Already followed: no wait at all.
        let start = tokio::time::Instant::now();
        within_a_day(until_followed(&env, "qwen3.8-27b", Duration::from_secs(300))).await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_is_told_at_once_when_no_server_will_come_and_after_the_wait_when_embrad_never_follows() {
        let (_root, env) = machine("no-server");
        // Nothing is asked for.
        contract::write_status(&env.status, &status(ServiceState::Off, None, "")).unwrap();
        let start = tokio::time::Instant::now();
        let err = within_a_day(until_followed(&env, "qwen3.8-27b", Duration::from_secs(300))).await.unwrap_err();
        assert!(matches!(&err, ProviderError::Connect(text) if text.starts_with("No native model is chosen.")), "{err:?}");
        assert_eq!(start.elapsed(), Duration::ZERO, "nothing to wait for");

        // The file is not there.
        contract::write_settings(&env.settings, Some(&q27())).unwrap();
        contract::write_status(&env.status, &status(ServiceState::Unavailable, Some(q27()), "qwen3.8-27b is not installed")).unwrap();
        let err = within_a_day(until_followed(&env, "qwen3.8-27b", Duration::from_secs(300))).await.unwrap_err();
        assert_eq!(err.to_string(), "the native model is not loaded: qwen3.8-27b is not installed. /native shows what the model server is doing");

        // An embrad that never looks: the model wait ends it.
        contract::write_status(&env.status, &status(ServiceState::Off, None, "")).unwrap();
        let start = tokio::time::Instant::now();
        let err = within_a_day(until_followed(&env, "qwen3.8-27b", Duration::from_secs(300))).await.unwrap_err();
        let ProviderError::NotLoaded(text) = &err else { panic!("{err:?}") };
        assert_eq!(
            text,
            "embrad has not started the native model after 5 minutes: its status is off; the request was dropped. /native shows what the model server is doing, and /model-wait sets how long embraOS waits"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(300));
    }

    #[tokio::test(start_paused = true)]
    async fn a_halted_server_is_asked_for_again_with_nothing_asked_in_between() {
        let (_root, env) = machine("ask-again");
        contract::write_settings(&env.settings, Some(&q27())).unwrap();
        let halted = status(ServiceState::Halted, Some(q27()), "the model server ended 3 times before it answered");
        contract::write_status(&env.status, &halted).unwrap();

        // embrad, as far as this needs it: at a look it sees the record that
        // names none, and says off.
        let embrad = {
            let (settings, status_path) = (env.settings.clone(), env.status.clone());
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    if contract::read_settings(&settings) == Ok(None) {
                        contract::write_status(&status_path, &status(ServiceState::Off, None, "")).unwrap();
                        return;
                    }
                }
            }
        };
        let start = tokio::time::Instant::now();
        let (asked, ()) = within_a_day(async { tokio::join!(ask_again_if_halted(&env), embrad) }).await;
        assert_eq!(asked, Ok(true));
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(q27())), "the model is asked for again");
        assert_eq!(start.elapsed(), Duration::from_secs(3), "at the first look after embrad's");

        // Nothing is halted: nothing is written, and there is no wait.
        for fine in [
            status(ServiceState::Ready, Some(q27()), ""),
            status(ServiceState::Loading, Some(q27()), ""),
            status(ServiceState::Unavailable, Some(q27()), "qwen3.8-27b is not installed"),
            // Halted on what was asked before: embrad has not looked at this record yet.
            status(ServiceState::Halted, Some(q4()), "ended"),
        ] {
            contract::write_status(&env.status, &fine).unwrap();
            let written = std::fs::metadata(&env.settings).unwrap().modified().unwrap();
            let start = tokio::time::Instant::now();
            assert_eq!(within_a_day(ask_again_if_halted(&env)).await, Ok(false), "{fine:?}");
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert_eq!(std::fs::metadata(&env.settings).unwrap().modified().unwrap(), written);
        }
        std::fs::remove_file(&env.status).unwrap();
        assert_eq!(within_a_day(ask_again_if_halted(&env)).await, Ok(false), "no embrad on this machine");

        // An embrad that never lets go: said after its four looks, and the
        // record asks for the model all the same.
        contract::write_status(&env.status, &halted).unwrap();
        let start = tokio::time::Instant::now();
        assert_eq!(
            within_a_day(ask_again_if_halted(&env)).await,
            Err("embrad did not let go of the model server within 20 seconds".to_string())
        );
        assert_eq!(start.elapsed(), Duration::from_secs(20));
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(q27())));
    }

    /// The machine's memory is the kernel's two figures, and what the model
    /// server that runs holds of its own counts as free for the next one.
    #[test]
    fn the_machines_memory_is_the_kernels_with_what_the_running_model_server_holds() {
        let (_root, env) = machine("memory-read");
        assert_eq!(machine_memory(&env), None, "no record, nothing to say");
        memory(&env, 7_700, 3_000);
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 7_700, free: 3_000, card: None }));
        // A model server runs: its own memory is the next one's.
        let mut ready = status(ServiceState::Ready, Some(q27()), "");
        ready.pid = Some(4_242);
        contract::write_status(&env.status, &ready).unwrap();
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 7_700, free: 3_000, card: None }), "a process the kernel does not show adds nothing");
        std::fs::create_dir_all(env.proc.join("4242")).unwrap();
        std::fs::write(env.proc.join("4242").join("status"), "Name:\tllama-server\nVmRSS:\t 6258688 kB\nRssAnon:\t 3575808 kB\nRssFile:\t 2681856 kB\n").unwrap();
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 7_700, free: 3_000 + 3_492, card: None }));
        // Never more than the machine has.
        memory(&env, 7_700, 7_000);
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 7_700, free: 7_700, card: None }));
        // A server embrad no longer runs holds nothing, whatever pid its record still names.
        let mut halted = status(ServiceState::Halted, Some(q27()), "ended three times");
        halted.pid = Some(4_242);
        contract::write_status(&env.status, &halted).unwrap();
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 7_700, free: 7_000, card: None }));
        // A record that is not the kernel's says nothing.
        for broken in ["", "MemTotal: many kB\nMemAvailable: 12 kB\n", "MemTotal:  8000000 kB\n", "MemAvailable:  8000000 kB\n"] {
            std::fs::write(env.proc.join("meminfo"), broken).unwrap();
            assert_eq!(machine_memory(&env), None, "{broken:?}");
        }
        assert_eq!((gb(6_112), gb(1_024), gb(51)), ("6.0".to_string(), "1.0".to_string(), "0.0".to_string()));
    }

    /// A model server that runs on a card with memory of its own: the card's
    /// memory, less what the server leaves free there, counts beside the
    /// machine's, and the notes and the catalogue say both. A GPU that
    /// shares the machine's memory adds none, and nor does a server that
    /// does not run. What the server grows to is the machine's to hold
    /// wherever the model runs.
    #[test]
    fn a_card_of_its_own_holds_what_it_can_of_a_model_and_the_machine_the_rest() {
        const IN: Place = Place::IN_A_SESSION;
        let (_root, env) = machine("memory-card");
        memory(&env, 15_798, 13_700);
        let gpu = |unified| contract::Device {
            name: "CUDA0".to_string(),
            description: "NVIDIA GeForce RTX 3080 Ti".to_string(),
            total_mib: 12_288,
            free_mib: 0,
            unified,
        };
        let card = 12_288 - contract::FIT_TARGET_MIB;
        let mut ready = status(ServiceState::Ready, Some(q27()), "");
        ready.pid = Some(4_242);
        ready.device = Some(gpu(false));
        contract::write_status(&env.status, &ready).unwrap();
        assert_eq!(machine_memory(&env), Some(MachineMemory { total: 15_798, free: 13_700, card: Some(card) }));
        let (offered, _) = catalogue_question(None, &env, &|m| m.default_context);
        assert!(offered.ends_with("This machine has 15.4 GB of memory, 13.4 GB of it free for a model now, and its GPU 11.0 GB of its own."), "{offered}");
        ready.device = Some(gpu(true));
        contract::write_status(&env.status, &ready).unwrap();
        assert_eq!(machine_memory(&env).map(|m| m.card), Some(None), "a GPU that shares the machine's memory");
        let mut halted = status(ServiceState::Halted, Some(q27()), "ended three times");
        halted.device = Some(gpu(false));
        contract::write_status(&env.status, &halted).unwrap();
        assert_eq!(machine_memory(&env).map(|m| m.card), Some(None), "no server runs");

        // The 27B, which this machine alone cannot hold (the note's own
        // test), with the card beside it: at the load when the card and
        // what is free are short of it, else of its growth, which is the
        // machine's, else nothing.
        let big = contract::by_id("qwen3.8-27b").unwrap();
        let (loaded, growth) = (big.loaded_mib(65_536, true), big.growth_mib(65_536, true));
        assert!(loaded > card && loaded > 13_700, "the 27B takes {loaded} MiB");
        let with = |total, free| Some(MachineMemory { total, free, card: Some(card) });
        let note = memory_note(big, 65_536, true, with(15_798, loaded - card - 1), IN).unwrap();
        assert!(note.at_the_load, "{}", note.text);
        assert!(note.text.contains("and its GPU 11.0 GB of its own."), "{}", note.text);
        let note = memory_note(big, 65_536, true, with(15_798, loaded - card), IN).unwrap();
        assert!(!note.at_the_load && note.text.contains("can grow by up to"), "{}", note.text);
        assert_eq!(memory_note(big, 65_536, true, with(64_000, loaded - card + growth - 1), IN).map(|n| n.at_the_load), Some(false));
        assert_eq!(memory_note(big, 65_536, true, with(64_000, loaded - card + growth), IN), None);
        // A model the card holds whole (Ternary Bonsai 2.5 27B with a
        // window of 32,768 tokens): only its growth is the machine's.
        let small = contract::by_id("bonsai-2.5-27b").unwrap();
        let (held, small_growth) = (small.loaded_mib(32_768, false), small.growth_mib(32_768, false));
        assert!(held <= card);
        assert!(memory_note(small, 32_768, false, with(64_000, small_growth - 1), IN).is_some_and(|n| !n.at_the_load));
        assert_eq!(memory_note(small, 32_768, false, with(64_000, small_growth), IN), None);
        // The window a note names fits the card and what is free.
        let fits = window_that_fits(big, 65_536, true, 4_000 + 13_000).expect("a window fits");
        let text = memory_note(big, 65_536, true, Some(MachineMemory { total: 23_900, free: 4_000, card: Some(13_000) }), IN).unwrap().text;
        assert!(text.ends_with(&format!("tokens about {} GB (/native use qwen3.8-27b {fits}).", gb(big.loaded_mib(fits, true)))), "{text}");
        // No window fits a machine and a card that are small for the model's file.
        let text = memory_note(big, 65_536, true, with(2_000, 1_500), IN).unwrap().text;
        assert!(text.contains("No window makes it fit this machine and its GPU: with the smallest, 1024 tokens"), "{text}");
    }

    /// The note of memory: at the load when the model itself does not fit
    /// what is free, of its growth when it fits and what its server may
    /// grow to does not, and none with the room or without the kernel's
    /// figures. In a session it names a window whose load is free, with the
    /// command that loads the model with it; before a session it names no
    /// command that is not answered there.
    #[test]
    fn a_machine_short_of_memory_for_a_model_is_told_at_its_load_or_of_its_growth() {
        const IN: Place = Place::IN_A_SESSION;
        const EARLY: Place = Place::BeforeASession;
        let big = contract::by_id("qwen3.8-27b").unwrap();
        let machine = |total, free| Some(MachineMemory { total, free, card: None });
        // The 27B on 31 GB: it loads, and its server may grow past what is free.
        let note = memory_note(big, 65_536, true, machine(31_900, 30_000), IN).expect("a note");
        assert!(!note.at_the_load);
        assert_eq!(
            note.text,
            "Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 20.0 GB when it is loaded, its image file included, as measured, and its model server can grow by up to 14.2 GB as a session goes on: it keeps what it read of earlier prompts. For both this machine has 29.3 GB free for it (31.2 GB in all). When memory runs short the answers come slowly, or the kernel ends the model server and embrad starts it again. /native off and /native use free what it kept. A smaller window lowers both figures (/native context <tokens>)."
        );
        // The same on 23 GB: the load itself is more than is free, and the
        // note names a window whose load is free.
        let note = memory_note(big, 65_536, true, machine(23_900, 19_000), IN).expect("a note");
        assert!(note.at_the_load);
        assert_eq!(
            note.text,
            "Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 20.0 GB when it is loaded, its image file included, as measured, and this machine has 18.6 GB free for it (23.3 GB in all). Without the room the whole machine can stall while the model loads, its answers come very slowly, or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens: with 32768 tokens about 18.0 GB (/native use qwen3.8-27b 32768)."
        );
        // The window named is the largest below the one asked for, of 1,024
        // tokens doubled, whose load is free.
        for free in [16_490, 16_600, 17_449, 17_450, 18_474, 18_475, 20_524] {
            let text = memory_note(big, 65_536, true, machine(23_900, free), IN).unwrap().text;
            let fits = window_that_fits(big, 65_536, true, free).expect("the smallest is free");
            assert!(fits.is_power_of_two() && fits < 65_536 && big.loaded_mib(fits, true) <= free, "{free}: {fits}");
            assert!(fits == 32_768 || big.loaded_mib(fits * 2, true) > free, "{free}: {fits} is the largest");
            assert!(text.ends_with(&format!("tokens about {} GB (/native use qwen3.8-27b {fits}).", gb(big.loaded_mib(fits, true)))), "{free}: {text}");
        }
        assert_eq!(
            [16_490, 17_449, 17_450, 18_475].map(|free| window_that_fits(big, 65_536, true, free)),
            [Some(1_024), Some(8_192), Some(16_384), Some(32_768)]
        );
        assert_eq!(window_that_fits(big, 65_536, true, 16_489), None, "not even the smallest is free");
        assert_eq!(window_that_fits(big, contract::SMALLEST_CONTEXT, true, 64_000), None, "none is below the smallest");
        assert_eq!(window_that_fits(big, u32::MAX, false, u64::MAX), Some(big.largest_context), "none is above the model's largest");
        // The window the model is kept loaded with now is not named as
        // another one: a larger was asked for, and the rate alone is said.
        let raised = |kept_with| memory_note(big, 131_072, false, machine(23_900, 21_000), Place::InASession { kept_with }).unwrap().text;
        assert!(raised(None).ends_with("about 64 MB for every 1,024 tokens: with 65536 tokens about 19.2 GB (/native use qwen3.8-27b 65536)."), "{}", raised(None));
        assert!(raised(Some(32_768)).ends_with("(/native use qwen3.8-27b 65536)."), "{}", raised(Some(32_768)));
        assert!(raised(Some(65_536)).ends_with("or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens (/native context <tokens>)."), "{}", raised(Some(65_536)));
        // Before a session the window's command is for later, no window is named, and off and use are not named.
        let early = memory_note(big, 65_536, true, machine(23_900, 19_000), EARLY).unwrap().text;
        assert!(
            early.ends_with("or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens (/native context <tokens>, once the setup is done)."),
            "{early}"
        );
        assert!(!early.contains("/native use"), "{early}");
        let early = memory_note(big, 65_536, false, machine(31_900, 30_000), EARLY).unwrap().text;
        assert!(!early.contains("/native off") && early.ends_with("A smaller window lowers both figures (/native context <tokens>, once the setup is done)."), "{early}");
        // The smallest window has no smaller one to name.
        let smallest = memory_note(big, contract::SMALLEST_CONTEXT, false, machine(15_798, 13_700), IN).unwrap();
        assert!(smallest.at_the_load && smallest.text.ends_with("or the kernel ends the model server."), "{}", smallest.text);
        // A smaller window is named only where one is small enough. The 27B
        // on a machine of 16 GB, as one was asked: its file alone is more
        // than the machine's memory, so no window makes it fit the machine.
        let least = big.loaded_mib(contract::SMALLEST_CONTEXT, true);
        assert!(least > 15_798, "the 27B at its smallest window takes {least} MiB");
        let note = memory_note(big, 65_536, true, machine(15_798, 13_700), IN).unwrap();
        assert!(note.at_the_load);
        assert!(
            note.text.ends_with(&format!(
                "or the kernel ends the model server. No window makes it fit this machine: with the smallest, 1024 tokens, it takes about {} GB.",
                gb(least)
            )),
            "{}",
            note.text
        );
        assert!(!note.text.contains("A smaller window"), "{}", note.text);
        // The same model on a machine that could hold it, with too little
        // of its memory free now: no window fits what is free.
        let note = memory_note(big, 65_536, true, machine(64_000, least - 1), IN).unwrap();
        assert!(
            note.text.ends_with(&format!("No window makes it fit what is free: with the smallest, 1024 tokens, it takes about {} GB.", gb(least))),
            "{}",
            note.text
        );
        // One megabyte more free, and the smallest window fits: the advice is back, with that window.
        let note = memory_note(big, 65_536, true, machine(64_000, least), IN).unwrap();
        assert!(note.at_the_load && note.text.contains(" A smaller window takes less, about ") && note.text.ends_with("(/native use qwen3.8-27b 1024)."), "{}", note.text);
        // Before a session too: the sentence names no command.
        let early = memory_note(big, 65_536, true, machine(15_798, 13_700), EARLY).unwrap().text;
        assert!(early.contains("No window makes it fit this machine") && !early.contains("/native"), "{early}");
        // The edges: what is free is exactly the load, then exactly the load and its growth.
        let (loaded, growth) = (big.loaded_mib(65_536, false), big.growth_mib(65_536, false));
        assert!(memory_note(big, 65_536, false, machine(64_000, loaded - 1), IN).unwrap().at_the_load);
        assert!(!memory_note(big, 65_536, false, machine(64_000, loaded), IN).unwrap().at_the_load);
        assert!(memory_note(big, 65_536, false, machine(64_000, loaded + growth - 1), IN).is_some());
        assert_eq!(memory_note(big, 65_536, false, machine(64_000, loaded + growth), IN), None);
        // No figures of the machine, nothing said.
        assert_eq!(memory_note(big, 65_536, true, None, IN), None);
    }

    /// A load that takes more than the machine has free is not made the
    /// first time it is asked for: the console is told, with how it is made
    /// all the same, and the same ask once more is made. A load with the
    /// room, and one on a machine whose memory the kernel does not say, is
    /// made at once.
    #[test]
    fn a_load_that_takes_more_than_is_free_is_made_when_it_is_asked_for_once_more() {
        const IN: Place = Place::IN_A_SESSION;
        let (big, second) = (contract::by_id("qwen3.8-27b").unwrap(), contract::by_id("qwen4-35b-a3b").unwrap());
        let held = |asked: Asked| matches!(asked, Asked::Held(note) if note.ends_with(HELD));
        let told = Told::default();
        // 19 GB: the 27B at its default window takes more than is free.
        let short = Some(MachineMemory { total: 19_900, free: 17_000, card: None });
        let Asked::Held(note) = ask(&told, big, 65_536, false, short, IN) else { panic!("not made the first time") };
        assert_eq!(
            note,
            "Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 19.2 GB when it is loaded, as measured, and this machine has 16.6 GB free for it (19.4 GB in all). Without the room the whole machine can stall while the model loads, its answers come very slowly, or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens: with 16384 tokens about 16.2 GB (/native use qwen3.8-27b 16384). Nothing was changed. Ask once more to load it all the same."
        );
        // The same ask once more is made, and that ends it: a third is told again.
        assert_eq!(ask(&told, big, 65_536, false, short, IN), Asked::MadeWhenAskedAgain);
        assert!(held(ask(&told, big, 65_536, false, short, IN)));
        // Another window and another model are other asks: each is told once itself.
        assert!(held(ask(&told, big, 32_768, false, short, IN)));
        assert!(held(ask(&told, big, 65_536, false, short, IN)), "the one told last was another window");
        assert!(held(ask(&told, second, 65_536, false, short, IN)), "and then another model");
        assert_eq!(ask(&told, second, 65_536, false, short, IN), Asked::MadeWhenAskedAgain);
        // A load whose model fits is made at once, with the note on what its
        // server may grow to, which holds nothing.
        assert!(held(ask(&told, big, 65_536, false, short, IN)));
        let Asked::Made(Some(growth)) = ask(&told, big, 16_384, false, short, IN) else { panic!("the window that was named is made at once") };
        assert!(
            growth.starts_with("Memory: Qwen3.8 27B with a context window of 16384 tokens takes about 16.2 GB when it is loaded, as measured, and its model server can grow by up to "),
            "{growth}"
        );
        assert!(!growth.contains(HELD), "{growth}");
        // It ends what was told of the other load, which is told again.
        assert!(held(ask(&told, big, 65_536, false, short, IN)), "another load was made in between");
        // With the room, and without the kernel's figures: made, and nothing is said.
        assert_eq!(ask(&told, big, 65_536, false, Some(MachineMemory { total: 64_000, free: 60_000, card: None }), IN), Asked::Made(None));
        assert_eq!(ask(&told, big, 65_536, false, None, IN), Asked::Made(None));
        // Every console asks the same one: told on one, made on another.
        let other = told.clone();
        assert!(held(ask(&told, big, 65_536, false, short, IN)));
        assert_eq!(ask(&other, big, 65_536, false, short, IN), Asked::MadeWhenAskedAgain);
        // The brain's own is one.
        assert!(Arc::ptr_eq(&Told::shared().0, &Told::shared().clone().0));
    }

    /// An ask the record makes already loads nothing. Another model, another
    /// window, a record that was lost and a model server embrad no longer
    /// starts each make a load of it.
    #[test]
    fn an_ask_the_record_makes_already_is_no_load() {
        let (_root, env) = machine("asks-for-a-load");
        let (first, second) = (contract::by_id("qwen3.8-27b").unwrap(), contract::by_id("qwen4-35b-a3b").unwrap());
        assert!(asks_for_a_load(&env, first, 65_536), "no record asks for it");
        contract::write_settings(&env.settings, Some(&Wanted::new(first))).unwrap();
        assert!(!asks_for_a_load(&env, first, 65_536), "asked already, and embrad has not said anything yet");
        assert!(asks_for_a_load(&env, first, 32_768), "another window");
        assert!(asks_for_a_load(&env, second, 65_536), "another model");
        for (state, load) in [
            (ServiceState::Loading, false),
            (ServiceState::Ready, false),
            (ServiceState::Unavailable, false),
            (ServiceState::Off, false),
            (ServiceState::Halted, true),
        ] {
            contract::write_status(&env.status, &status(state, Some(Wanted::new(first)), "")).unwrap();
            assert_eq!(asks_for_a_load(&env, first, 65_536), load, "{state:?}");
        }
        // Halted on what was asked before: the record asks for another window now.
        contract::write_settings(&env.settings, Some(&Wanted { context: 32_768, ..Wanted::new(first) })).unwrap();
        assert!(!asks_for_a_load(&env, first, 32_768), "the halted server was another window's");
        std::fs::remove_file(&env.settings).unwrap();
        assert!(asks_for_a_load(&env, first, 32_768), "the record was lost");
    }

    /// An install brings both files, so a model that is not installed is
    /// counted with its image file, and one that stands without it is not.
    #[test]
    fn a_model_is_counted_with_its_image_file_when_it_has_it_or_an_install_brings_it() {
        let (_root, env) = machine("memory-images");
        let model = contract::by_id("qwen3.8-27b").unwrap();
        assert!(would_read_images(model, &env), "not installed: the install brings both");
        install(model, &env);
        assert!(!would_read_images(model, &env), "the model file alone");
        std::fs::File::create(model.path_of(contract::Part::Images, &env.models)).unwrap().set_len(model.images.bytes).unwrap();
        let meta = std::fs::metadata(model.path_of(contract::Part::Images, &env.models)).unwrap();
        contract::write_verified(&model.verified_of(contract::Part::Images, &env.models), &contract::Verified::of_part(model, contract::Part::Images, &meta)).unwrap();
        assert!(would_read_images(model, &env));
    }

    #[test]
    fn the_model_server_is_said_in_a_few_words_for_a_status_line() {
        let (_root, env) = machine("server-words");
        assert_eq!(server_words(&env), None, "no embrad on this machine");
        let words = |said: Status| {
            contract::write_status(&env.status, &said).unwrap();
            server_words(&env).unwrap()
        };
        assert_eq!(words(status(ServiceState::Off, None, "")), "off");
        contract::write_settings(&env.settings, Some(&q27())).unwrap();
        assert_eq!(words(status(ServiceState::Off, None, "")), "embrad is about to start it for qwen3.8-27b");
        assert_eq!(words(status(ServiceState::Ready, Some(q4()), "")), "embrad is about to start it for qwen3.8-27b");
        assert_eq!(words(status(ServiceState::Loading, Some(q27()), "")), "loading qwen3.8-27b, context window 65536");
        assert_eq!(
            words(status(ServiceState::Ready, Some(q27()), "")),
            "ready, context window 65536, reads text alone (its image file is not installed)"
        );
        let mut seeing = status(ServiceState::Ready, Some(q27()), "");
        seeing.images = true;
        assert_eq!(words(seeing.clone()), "ready, context window 65536, reads images");

        // The backend its processor is given, once embrad's status names it:
        // said by `/native`'s words, and by the provider's line never.
        assert_eq!(server_words_with_backend(&env).as_deref(), Some("ready, context window 65536, reads images"), "nobody has named it yet");
        let named = |state: ServiceState, wanted: Option<Wanted>, images: bool| {
            let mut said = status(state, wanted, "");
            (said.images, said.backend) = (images, Some("armv8.2_2".to_string()));
            contract::write_status(&env.status, &said).unwrap();
            (server_words(&env).unwrap(), server_words_with_backend(&env).unwrap())
        };
        assert_eq!(
            named(ServiceState::Ready, Some(q27()), true),
            ("ready, context window 65536, reads images".to_string(), "ready, context window 65536, reads images, processor backend armv8.2_2".to_string())
        );
        assert_eq!(
            named(ServiceState::Ready, Some(q27()), false).1,
            "ready, context window 65536, reads text alone (its image file is not installed), processor backend armv8.2_2"
        );
        assert_eq!(named(ServiceState::Loading, Some(q27()), false).1, "loading qwen3.8-27b, context window 65536, processor backend armv8.2_2");
        // A status about another model, and a state without a server: the
        // words say nothing of a backend.
        assert_eq!(named(ServiceState::Ready, Some(q4()), true).1, "embrad is about to start it for qwen3.8-27b");
        assert_eq!(named(ServiceState::Halted, Some(q27()), false).1, "not loaded: the model server is halted");
        assert_eq!(words(status(ServiceState::Unavailable, Some(q27()), "qwen3.8-27b is not installed")), "not loaded: qwen3.8-27b is not installed");
        assert_eq!(words(status(ServiceState::Halted, Some(q27()), "")), "not loaded: the model server is halted");
        assert_eq!(
            words(status(ServiceState::Disabled, None, "native models are switched off on the kernel line (embra.native=0)")),
            "native models are switched off on the kernel line (embra.native=0)"
        );
    }

    #[test]
    fn a_server_that_does_not_answer_is_starting_not_loaded_or_unknown_by_the_records() {
        let (_root, env) = machine("no-answer");
        // No status: the records say nothing.
        assert_eq!(no_answer(&env, "qwen3.8-27b"), NoAnswer::Unknown);
        contract::write_settings(&env.settings, Some(&q27())).unwrap();
        for (said, expected) in [
            // embrad has not looked yet.
            (status(ServiceState::Off, None, ""), NoAnswer::Starting),
            // It started the server, which does not listen yet.
            (status(ServiceState::Loading, Some(q27()), ""), NoAnswer::Starting),
            // It says the server answers, and it does not: the records do not say.
            (status(ServiceState::Ready, Some(q27()), ""), NoAnswer::Unknown),
            (
                status(ServiceState::Halted, Some(q27()), "the model server ended 3 times before it answered"),
                NoAnswer::NotLoaded(Refusal { why: "the native model is not loaded: the model server ended 3 times before it answered".into(), see_native: true }),
            ),
        ] {
            contract::write_status(&env.status, &said).unwrap();
            assert_eq!(no_answer(&env, "qwen3.8-27b"), expected, "{said:?}");
        }
        // The probe says the reason alone, since its notice names `/native`
        // itself; a request says the sentence that names it.
        let NoAnswer::NotLoaded(refusal) = no_answer(&env, "qwen3.8-27b") else { panic!("halted") };
        assert_eq!(refusal.why, "the native model is not loaded: the model server ended 3 times before it answered");
        assert_eq!(refusal.sentence(), "the native model is not loaded: the model server ended 3 times before it answered. /native shows what the model server is doing");
        // A status nobody can read is no status.
        std::fs::write(&env.status, "state=asleep\n").unwrap();
        assert_eq!(no_answer(&env, "qwen3.8-27b"), NoAnswer::Unknown);
    }
}
