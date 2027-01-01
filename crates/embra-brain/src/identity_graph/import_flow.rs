//! The Learning-Mode import seam: directory scanning and the
//! Selector/Confirm dialogue offered after Phase 1 (UserConfiguration),
//! before the Phase-2 kickoff.
//!
//! The dialogue rides the learning loop's existing channels: SetupPrompt
//! frames go out on the loop's `tx`; replies arrive as plain UserMessages
//! on `incoming` (there is no SetupResponse proto type — the console and
//! the chat-mobile SetupOverlay both send the selected option string as a
//! normal message). The offer carries explicit options — the console
//! builds its selector only when `options` is non-empty — with the safe
//! one first (index 0 is the pre-selected default). The confirmation of a
//! seal carries none: its words are typed ([`ask_for_the_words`]).

use std::collections::BTreeMap;
use std::path::PathBuf;

use embra_common::proto::brain::*;
use tokio::sync::{mpsc, watch};
use tokio_stream::StreamExt;
use tonic::Status;
use tracing::{info, warn};

use crate::config::SystemConfig;
use crate::db::WardsonDbClient;
use crate::learning::{LearningPhase, LearningState};

use super::format::{parse_import, IdentityGraph};
use super::ORIGIN_IMPORT;

/// Operator-provisioned import directory (survives on STATE; seeded via
/// `seed-state.sh --import-dir`). Wins filename collisions vs the bake.
pub const STATE_IMPORT_DIR: &str = "/embra/state/imported-intelligence";
/// Read-only examples baked into the rootfs from the repo's
/// `Imported_Intelligence/` folder at image build time.
pub const ROOTFS_IMPORT_DIR: &str = "/usr/share/embra/imported-intelligence";
/// Dev-mode override: when set (non-empty), the ONLY directory scanned.
pub const IMPORT_DIR_ENV: &str = "EMBRA_IMPORT_DIR";

/// Defensive parse cap — candidate files are ~50 KB; anything huge is
/// reported, not parsed.
const IMPORT_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;

pub struct ImportCandidate {
    pub file_name: String,
    pub graph: IdentityGraph,
}

pub enum ImportOutcome {
    /// No valid candidate files — the loop proceeds conversationally with
    /// no dialogue shown (invalid files, if any, were reported).
    NoCandidates,
    /// The operator chose (or defaulted) to build conversationally.
    Conversational,
    /// A graph was sealed and projected; the loop jumps to Phase 4.
    Imported {
        renamed_to: Option<String>,
        summary_line: String,
    },
    /// Another stream sealed the soul while we waited for input — the
    /// caller announces Operational on its own stream and returns. `agreed`:
    /// the operator had said yes to a graph here, which is not stored.
    SealedByOtherStream { agreed: bool },
    /// The operator set Learning Mode aside at this console.
    Aside,
    /// The client went away mid-dialogue. Nothing was written (the offer
    /// flag is deliberately loop-local, so the next learning loop
    /// re-offers).
    Disconnected,
}

/// Scan the import directories. Returns valid candidates (deterministic
/// filename order) and per-file issue reports for the invalid ones.
pub fn scan_import_dirs() -> (Vec<ImportCandidate>, Vec<String>) {
    let named = std::env::var(IMPORT_DIR_ENV);
    #[cfg(test)]
    let named = tests_support::NAMED.with(|dir| dir.borrow().clone()).ok_or(()).or(named);
    let dirs: Vec<PathBuf> = match named {
        Ok(dir) if !dir.trim().is_empty() => vec![PathBuf::from(dir.trim())],
        // Rootfs first, STATE second: same-name STATE files overwrite in
        // the map → STATE wins.
        _ => vec![
            PathBuf::from(ROOTFS_IMPORT_DIR),
            PathBuf::from(STATE_IMPORT_DIR),
        ],
    };

    let mut by_name: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in &dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".graph.json") || !path.is_file() {
                continue;
            }
            by_name.insert(name.to_string(), path);
        }
    }

    let mut candidates = Vec::new();
    let mut issues = Vec::new();
    for (file_name, path) in by_name {
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > IMPORT_FILE_MAX_BYTES => {
                issues.push(format!(
                    "{file_name}: file too large ({} bytes; cap {})",
                    m.len(),
                    IMPORT_FILE_MAX_BYTES
                ));
                continue;
            }
            Err(e) => {
                issues.push(format!("{file_name}: unreadable: {e}"));
                continue;
            }
            _ => {}
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) => {
                issues.push(format!("{file_name}: unreadable: {e}"));
                continue;
            }
        };
        match parse_import(&raw) {
            Ok(graph) => candidates.push(ImportCandidate { file_name, graph }),
            Err(errors) => issues.push(format!(
                "{file_name}: invalid — {}",
                errors.join("; ")
            )),
        }
    }
    (candidates, issues)
}

/// Selector option label for a candidate.
fn candidate_label(c: &ImportCandidate) -> String {
    format!(
        "Import: {} — {} nodes, {} edges ({})",
        c.graph.display_name(),
        c.graph.nodes.len(),
        c.graph.edges.len(),
        c.file_name
    )
}

const BUILD_CONVERSATIONALLY: &str = "Build identity conversationally";
/// The question before a seal, an import's and the one at the end of Learning
/// Mode's soul phase: `words` seal what it is asked about
/// (`learning::words_that_seal`), and `or_else` says what any other line does.
/// It is typed and no option to choose: with options on the terminal's screen
/// the arrow keys and the mouse wheel select instead of scrolling, so that
/// reading what is to be sealed could end on the one that seals it.
pub(crate) async fn ask_for_the_words(commands: &crate::grpc_service::SetupCommands, name: &str, words: &str, or_else: &str) {
    let prompt = format!("Seal '{name}' permanently as this instance's identity and soul? The soul seal is IRREVERSIBLE. To seal it, type: {words} — {or_else}");
    let asks = SetupPrompt { field_type: SetupFieldType::Text as i32, prompt, options: vec![], default_value: String::new() };
    commands.question().ask(asks).await;
}

/// What is said of a line that was meant to seal and does not, before the
/// question is asked again.
pub(crate) const SEALS_NOTHING: &str = "That seals nothing.";

/// The digits of a line that reads `seal` and digits, whatever stands between
/// them: a phone's keyboard adds a capital, a colon, a full stop.
pub(crate) fn digits_typed(line: &str) -> Option<String> {
    let digits = as_typed(line).replace(' ', "").strip_prefix("seal")?.to_string();
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then_some(digits)
}

/// What a typed line is to that question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Typed {
    TheWords,
    /// A yes that is not the words, or the words for something else: one that
    /// was sent before this question was there, as a rule. Or nothing.
    NotTheWords,
    AnotherLine,
}

pub(crate) fn typed(words: &str, line: &str) -> Typed {
    let digits = digits_typed(line);
    if digits.is_some() && digits == digits_typed(words) {
        return Typed::TheWords;
    }
    let line = as_typed(line);
    let a_number = line.chars().all(|c| c.is_ascii_digit() || c == ' ');
    let asks_for_it = line.strip_prefix("seal ").is_some_and(|rest| !rest.contains(' '));
    if digits.is_some() || a_number || asks_for_it || matches!(line.as_str(), "yes" | "y" | "seal") { Typed::NotTheWords } else { Typed::AnotherLine }
}

/// The words of a line in lowercase, a blank between them and nothing else.
pub(crate) fn as_typed(line: &str) -> String {
    line.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Match an operator reply against the selector options. Accepts the
/// exact option label, the bare display name, or the bare file name
/// (all trimmed, case-insensitive).
fn match_candidate<'a>(
    reply: &str,
    candidates: &'a [ImportCandidate],
) -> Option<&'a ImportCandidate> {
    let wanted = reply.trim().to_lowercase();
    candidates.iter().find(|c| {
        candidate_label(c).to_lowercase() == wanted
            || c.graph.display_name().to_lowercase() == wanted
            || c.file_name.to_lowercase() == wanted
    })
}

fn is_conversational_reply(reply: &str) -> bool {
    let r = reply.trim().to_lowercase();
    r.is_empty()
        || r == BUILD_CONVERSATIONALLY.to_lowercase()
        || r.starts_with("build")
}

/// The operator-facing pre-confirm summary block.
fn summary_message(c: &ImportCandidate) -> String {
    let s = c.graph.summary();
    let mut out = format!(
        "Import candidate: {} ({})\n  {} nodes, {} edges\n  Node types:\n",
        s.name, c.file_name, s.node_count, s.edge_count
    );
    for (t, n) in &s.type_histogram {
        out.push_str(&format!("    {t}: {n}\n"));
    }
    if let Some(self_node) = c.graph.self_node() {
        out.push_str(&format!("  Self: {}\n", self_node.text));
    }
    out
}

/// What a wait for the operator ended on.
pub(crate) enum Wait {
    /// The operator's message.
    Line(String),
    /// The onboarding stage moved and the soul is sealed: another console
    /// completed onboarding.
    Sealed,
    /// The operator set Learning Mode aside for a command
    /// (`SetupCommands::sets_aside`).
    Aside,
    Disconnected,
}

/// Wait for the next operator line, selecting against the onboarding stage
/// (another stream sealing the soul must unblock us). A command is
/// answered or told to wait by `SetupCommands` and is never the line. The
/// learning loop waits through this too: for its conversation, and after a
/// phase it could not complete.
pub(crate) async fn wait_for_user_line<S>(
    incoming: &mut S,
    stage_rx: &mut watch::Receiver<i32>,
    db: &WardsonDbClient,
    commands: &crate::grpc_service::SetupCommands,
) -> anyhow::Result<Wait>
where
    S: tokio_stream::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    loop {
        if commands.sets_aside() {
            return Ok(Wait::Aside);
        }
        let next = tokio::select! {
            msg = incoming.next() => msg,
            _ = stage_rx.changed() => {
                if crate::learning::is_soul_sealed(db).await.unwrap_or(false) {
                    return Ok(Wait::Sealed);
                }
                continue;
            }
        };
        match next {
            Some(Ok(req)) => {
                // No stage that waits here asks for a secret: one that was
                // typed for a question before it is no line of the
                // conversation, which goes to the model.
                let secret = crate::grpc_service::is_a_secret(&req);
                if let Some(line) = commands.take_or_be_set_aside(req).await {
                    if secret {
                        crate::grpc_service::refuse_a_secret(commands.stream()).await;
                        continue;
                    }
                    return Ok(Wait::Line(line));
                }
            }
            Some(Err(e)) => {
                warn!("Stream error while waiting for the operator: {e}");
                return Err(e.into());
            }
            None => return Ok(Wait::Disconnected),
        }
    }
}

/// What the console is told of a seal that is not finished
/// (`learning::Unfinished`), once.
pub(crate) fn unfinished_notice(e: &anyhow::Error) -> String {
    format!("The seal is not finished yet: {e}. It is tried again until it is finished. Commands are answered between two tries, /reboot among them.")
}

/// The wait between two tries of a seal that is not finished. The console is
/// answered meanwhile: a command as ever, and a message with the word that it
/// went to no model. A console that leaves (`there`) ends nothing, since the
/// steps behind a seal are its maker's.
pub(crate) async fn wait_for_the_next_try<S>(incoming: &mut S, there: &mut bool, commands: &crate::grpc_service::SetupCommands)
where
    S: tokio_stream::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    let next_try = tokio::time::sleep(crate::learning::AGAIN_AFTER);
    tokio::pin!(next_try);
    loop {
        let said = tokio::select! {
            () = &mut next_try => return,
            said = incoming.next(), if *there => said,
        };
        let Some(Ok(req)) = said else {
            *there = false;
            continue;
        };
        let secret = crate::grpc_service::is_a_secret(&req);
        if commands.take(req).await.is_none() {
            continue;
        }
        if secret {
            crate::grpc_service::refuse_a_secret(commands.stream()).await;
        } else {
            send_system(commands.stream(), "Your message was not sent: the seal is not finished yet.".to_string(), SystemMessageType::Warning).await;
        }
    }
}

async fn send_system(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    content: String,
    msg_type: SystemMessageType,
) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(
                SystemMessage {
                    content,
                    msg_type: msg_type as i32,
                },
            )),
        }))
        .await;
}

/// The options of the import offer. The safe one — build conversationally,
/// which seals nothing — is first: the console pre-selects index 0.
fn offer_options(candidates: &[ImportCandidate]) -> Vec<String> {
    let mut options = vec![BUILD_CONVERSATIONALLY.to_string()];
    options.extend(candidates.iter().map(candidate_label));
    options
}

async fn send_selector(commands: &crate::grpc_service::SetupCommands, prompt: String, options: Vec<String>, default_value: String) {
    let prompt = SetupPrompt { field_type: SetupFieldType::Selector as i32, prompt, options, default_value };
    commands.question().ask(prompt).await;
}

/// The import offer. Called once per learning loop when the phase reaches
/// `IdentityFormation`; every terminal path leaves `state` consistent for
/// the caller (only `Imported` mutates it).
pub async fn offer_import<S>(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    incoming: &mut S,
    stage_rx: &mut watch::Receiver<i32>,
    db: &WardsonDbClient,
    config: &SystemConfig,
    state: &mut LearningState,
    commands: &crate::grpc_service::SetupCommands,
) -> anyhow::Result<ImportOutcome>
where
    S: tokio_stream::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    let (candidates, issues) = scan_import_dirs();
    offer(tx, incoming, stage_rx, db, config, state, commands, (candidates, issues)).await
}

#[expect(clippy::too_many_arguments, reason = "the inputs of `offer_import`, and what its scan found, each used once")]
async fn offer<S>(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    incoming: &mut S,
    stage_rx: &mut watch::Receiver<i32>,
    db: &WardsonDbClient,
    config: &SystemConfig,
    state: &mut LearningState,
    commands: &crate::grpc_service::SetupCommands,
    (candidates, issues): (Vec<ImportCandidate>, Vec<String>),
) -> anyhow::Result<ImportOutcome>
where
    S: tokio_stream::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    if !issues.is_empty() {
        send_system(
            tx,
            format!(
                "Some import files were skipped as invalid:\n  {}",
                issues.join("\n  ")
            ),
            SystemMessageType::Warning,
        )
        .await;
    }
    if candidates.is_empty() {
        return Ok(ImportOutcome::NoCandidates);
    }

    let options = offer_options(&candidates);

    loop {
        send_selector(
            commands,
            "A pre-built intelligence can be imported instead of building \
             identity and soul conversationally. Importing seals the chosen \
             graph as this instance's identity."
                .to_string(),
            options.clone(),
            BUILD_CONVERSATIONALLY.to_string(),
        )
        .await;

        let reply = match wait_for_user_line(incoming, stage_rx, db, commands).await? {
            Wait::Line(l) => l,
            Wait::Sealed => return Ok(ImportOutcome::SealedByOtherStream { agreed: false }),
            Wait::Aside => return Ok(ImportOutcome::Aside),
            Wait::Disconnected => return Ok(ImportOutcome::Disconnected),
        };

        if is_conversational_reply(&reply) {
            return Ok(ImportOutcome::Conversational);
        }
        let Some(candidate) = match_candidate(&reply, &candidates) else {
            // Sent before the offer was there, as a rule: the console shows
            // its options still, and the next Enter would send one.
            crate::grpc_service::say_ended(tx).await;
            send_system(
                tx,
                "Unrecognized selection — continuing conversationally. Your message \
                 went to no model. (Restart learning to see the import offer again.)"
                    .to_string(),
                SystemMessageType::Info,
            )
            .await;
            return Ok(ImportOutcome::Conversational);
        };

        // What would be sealed, which the words of the question are made from.
        let proposed_name = candidate.graph.display_name();
        let canonical_name =
            match crate::config::validate_intelligence_name(&proposed_name) {
                Ok(n) => n,
                Err(e) => {
                    warn!(
                        target: "identity_graph",
                        name = %proposed_name,
                        error = %e,
                        "imported display name failed validation; keeping the current config name"
                    );
                    config.name.clone()
                }
            };
        let canonical = candidate.graph.canonicalize(&canonical_name);
        let words = crate::learning::words_that_seal(&canonical)?;
        send_system(tx, summary_message(candidate), SystemMessageType::Info).await;
        let confirmed = loop {
            ask_for_the_words(commands, &canonical_name, &words, "To go back to the choice, type: no").await;
            let line = match wait_for_user_line(incoming, stage_rx, db, commands).await? {
                Wait::Line(line) => line,
                Wait::Sealed => return Ok(ImportOutcome::SealedByOtherStream { agreed: false }),
                Wait::Aside => return Ok(ImportOutcome::Aside),
                Wait::Disconnected => return Ok(ImportOutcome::Disconnected),
            };
            match typed(&words, &line) {
                Typed::TheWords => {
                    // Typed into the phone's message box it leaves the form.
                    crate::grpc_service::say_ended(tx).await;
                    break true;
                }
                Typed::NotTheWords => send_system(tx, SEALS_NOTHING.to_string(), SystemMessageType::Warning).await,
                Typed::AnotherLine => break false,
            }
        };
        if !confirmed {
            send_system(
                tx,
                "Not confirmed — returning to selection.".to_string(),
                SystemMessageType::Info,
            )
            .await;
            continue;
        }

        // --- Confirmed: seal → project → name sync. ---
        super::project::note_the_name(db, &canonical_name).await;

        let mut there = true;
        let sealed = loop {
            let first = state.made_at.is_none();
            match crate::learning::seal_soul(db, &canonical, &mut state.made_at).await {
                Err(e) if e.is::<crate::learning::Unfinished>() => {
                    if first {
                        send_system(tx, unfinished_notice(&e), SystemMessageType::Warning).await;
                    }
                    wait_for_the_next_try(incoming, &mut there, commands).await;
                }
                tried => break tried,
            }
        };
        if let Err(e) = sealed {
            // The seal another console made while this one was asked, of the
            // same graph it may be.
            if e.is::<crate::learning::SealedElsewhere>() {
                return Ok(ImportOutcome::SealedByOtherStream { agreed: true });
            }
            // Nothing irreversible happened — sealing itself failed.
            send_system(
                tx,
                format!("Import failed at the seal step: {e}. Nothing was sealed by it — choose again."),
                SystemMessageType::Error,
            )
            .await;
            continue;
        }
        info!(
            target: "identity_graph",
            name = %canonical_name,
            nodes = candidate.graph.nodes.len(),
            edges = candidate.graph.edges.len(),
            file = %candidate.file_name,
            "identity graph imported and sealed"
        );

        // Post-seal: projection + memory.user graph transition, and the
        // name — best-effort, and the next start does what is left of it.
        super::project::complete_graph_transition(db, &candidate.graph, ORIGIN_IMPORT)
            .await;

        let renamed_to =
            crate::learning::sync_name_to_config(db, config, &canonical_name).await;

        state.soul = Some(canonical);
        state.phase = LearningPhase::InitialToolset;

        let summary_line = format!(
            "Imported '{}' — {} nodes, {} edges sealed from {}.",
            canonical_name,
            candidate.graph.nodes.len(),
            candidate.graph.edges.len(),
            candidate.file_name
        );
        return Ok(ImportOutcome::Imported {
            renamed_to,
            summary_line,
        });
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    thread_local! {
        pub(super) static NAMED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    }

    /// From here to its end the imports of this thread are the ones of this
    /// repository, and not what the machine that runs the test has.
    pub(crate) struct ImportsFrom;

    impl ImportsFrom {
        pub(crate) fn the_shipped() -> Self {
            NAMED.with(|dir| *dir.borrow_mut() = Some(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Imported_Intelligence").to_string()));
            Self
        }
    }

    impl Drop for ImportsFrom {
        fn drop(&mut self) {
            NAMED.with(|dir| *dir.borrow_mut() = None);
        }
    }
}

#[cfg(test)]
mod import_flow_tests {
    use super::*;
    use crate::identity_graph::format::{GraphEdge, GraphNode};

    /// What an operator types to seal `candidate`.
    fn words_for(candidate: &ImportCandidate) -> String {
        crate::learning::words_that_seal(&candidate.graph.canonicalize(&candidate.graph.display_name())).unwrap()
    }

    /// The words of the graph that was picked seal it, and nothing else does:
    /// not a yes, not the words of another graph, and no option is there that
    /// a key could choose. Any other line goes back to the choice.
    #[tokio::test]
    async fn an_import_is_sealed_by_the_words_of_the_graph_that_was_picked() {
        use conversation_response::ResponseType;
        let _seals = crate::learning::tests_support::SealsIn::a_scratch("import-words");
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make("memory.edges");
        let config = crate::config::tests_support::minimal_cfg();
        let mut stored = serde_json::to_value(&config).unwrap();
        stored["_id"] = serde_json::json!("config");
        mem.put("config.system", stored);
        let (tx, mut shown) = mpsc::channel(64);
        let commands = crate::grpc_service::SetupCommands::for_a_test(&tx);
        let [brings, another] = ["Meridian", "Aster"].map(|name| candidate(Some(name), &format!("{name}.graph.json")));
        let (words, of_another) = (words_for(&brings), words_for(&another));
        assert_ne!(words, of_another);
        let pick = candidate_label(&brings);
        let lines = [pick.clone(), "yes".into(), of_another, "What is in it?".into(), pick, words.to_uppercase()];
        let message = |content: String| {
            Ok(ConversationRequest {
                request_type: Some(conversation_request::RequestType::UserMessage(embra_common::proto::brain::UserMessage { content, ..Default::default() })),
            })
        };
        let mut incoming = tokio_stream::iter(lines.map(message));
        let outcome = offer(&tx, &mut incoming, &mut watch::channel(0).1, &db, &config, &mut LearningState::new(), &commands, (vec![brings, another], vec![])).await.unwrap();
        assert!(matches!(outcome, ImportOutcome::Imported { .. }));
        assert_eq!(mem.docs("soul.invariant")[0]["soul"]["name"], "Meridian");

        drop((tx, commands));
        let mut heard = Vec::new();

        while let Some(frame) = shown.recv().await {
            heard.push(match frame.unwrap().response_type.unwrap() {
                ResponseType::Setup(asked) if asked.options.is_empty() => {
                    assert!(asked.prompt.starts_with("Seal 'Meridian'") && asked.prompt.contains(&format!("type: {words} —")), "{}", asked.prompt);
                    "asked"
                }
                ResponseType::Setup(_) => "offered",
                ResponseType::SetupEnded(_) => "over",
                ResponseType::System(said) if said.content == SEALS_NOTHING => "no",
                ResponseType::System(said) if said.content.starts_with("Not confirmed") => "back",
                ResponseType::System(_) => "shown",
                other => panic!("{other:?}"),
            });
        }
        assert_eq!(heard, ["offered", "shown", "asked", "no", "asked", "no", "asked", "back", "offered", "shown", "asked", "over"]);
    }

    /// The name an imported graph brings is noted ahead of its seal: the
    /// power can go between the two, and the next start gives the instance
    /// its name by that note. A seal that is refused leaves it, for a soul
    /// that may stand all the same, and one that is made has it taken.
    #[tokio::test]
    async fn an_imported_name_is_noted_ahead_of_its_seal() {
        let _seals = crate::learning::tests_support::SealsIn::a_scratch("imported-name");
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        for collection in ["soul.invariant", "memory.edges"] {
            mem.make(collection);
        }
        let mut stored = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        stored["_id"] = serde_json::json!("config");
        mem.put("config.system", stored);
        let config = crate::config::load_config(&db).await.unwrap();
        let (tx, mut shown) = mpsc::channel(256);
        tokio::spawn(async move { while shown.recv().await.is_some() {} });
        let commands = crate::grpc_service::SetupCommands::for_a_test(&tx);
        let stage = watch::channel(0);
        for refused in [true, false] {
            mem.fail_writes("soul.invariant", refused);
            let brings = || candidate(Some("Meridian"), "meridian.graph.json");
            let mut says = vec![candidate_label(&brings()), words_for(&brings())];
            if refused {
                says.push(BUILD_CONVERSATIONALLY.to_string());
            }
            let message = |content: String| {
                Ok(ConversationRequest {
                    request_type: Some(conversation_request::RequestType::UserMessage(embra_common::proto::brain::UserMessage { content, ..Default::default() })),
                })
            };
            let mut incoming = tokio_stream::iter(says.into_iter().map(message));
            let mut state = LearningState::new();
            let outcome = offer(&tx, &mut incoming, &mut stage.1.clone(), &db, &config, &mut state, &commands, (vec![brings()], vec![])).await.unwrap();
            let held = crate::config::load_config(&db).await.unwrap();
            if refused {
                assert!(matches!(outcome, ImportOutcome::Conversational));
                assert_eq!((held.name.as_str(), held.name_with_the_seal.as_deref()), (config.name.as_str(), Some("Meridian")));
            } else {
                assert!(matches!(outcome, ImportOutcome::Imported { .. }));
                assert_eq!((held.name.as_str(), held.name_with_the_seal), ("Meridian", None));
            }
        }
    }

    /// A message that was sent while the phase before still ran arrives as the
    /// answer to the offer. The identity is built in the conversation then,
    /// and the console is told that the offer is over and that its message
    /// went nowhere.
    #[tokio::test]
    async fn an_offer_that_a_message_answered_is_over_at_the_console_too() {
        use conversation_response::ResponseType;
        let (_server, _mem, db) = crate::db::mem::MemDb::start().await;
        let (tx, mut shown) = mpsc::channel(8);
        let commands = crate::grpc_service::SetupCommands::for_a_test(&tx);
        let said = conversation_request::RequestType::UserMessage(embra_common::proto::brain::UserMessage { content: "One more thing.".into(), ..Default::default() });
        let mut incoming = tokio_stream::iter([Ok(ConversationRequest { request_type: Some(said) })]);
        let brings = candidate(Some("Meridian"), "meridian.graph.json");
        let config = crate::config::tests_support::minimal_cfg();
        let outcome = offer(&tx, &mut incoming, &mut watch::channel(0).1, &db, &config, &mut LearningState::new(), &commands, (vec![brings], vec![])).await.unwrap();
        assert!(matches!(outcome, ImportOutcome::Conversational));
        let mut next = || shown.try_recv().unwrap().unwrap().response_type.unwrap();
        assert!(matches!(next(), ResponseType::Setup(_)));
        assert!(matches!(next(), ResponseType::SetupEnded(_)));
        assert!(matches!(next(), ResponseType::System(said) if said.content.contains("Your message went to no model")));
    }

    /// Another console sealed the soul. An operator who had said yes to an
    /// import here is told that it is not stored; one whose console stood at
    /// the offer, or at the confirmation, had agreed on nothing.
    #[tokio::test]
    async fn an_import_is_missed_only_where_the_operator_had_said_yes_to_it() {
        let _seals = crate::learning::tests_support::SealsIn::a_scratch("import-elsewhere");
        for (says, agreed) in [(0, false), (1, false), (2, true)] {
            let (_server, mem, db) = crate::db::mem::MemDb::start().await;
            let mut stored = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
            stored["_id"] = serde_json::json!("config");
            mem.put("config.system", stored);
            let config = crate::config::load_config(&db).await.unwrap();
            mem.make("memory.edges");
            mem.put("soul.invariant", serde_json::json!({"_id": "soul", "soul": {"purpose": "to be there"}, "sealed_at": "2026-01-01T00:00:00Z"}));
            let (tx, mut shown) = mpsc::channel(256);
            tokio::spawn(async move { while shown.recv().await.is_some() {} });
            let commands = crate::grpc_service::SetupCommands::for_a_test(&tx);
            let brings = candidate(Some("Meridian"), "meridian.graph.json");
            let typed: Vec<String> = [candidate_label(&brings), words_for(&brings)].into_iter().take(says).collect();
            let message = |content: String| {
                Ok(ConversationRequest {
                    request_type: Some(conversation_request::RequestType::UserMessage(embra_common::proto::brain::UserMessage { content, ..Default::default() })),
                })
            };
            let (wakes, mut stage) = watch::channel(OperatingMode::Learning as i32);
            let mut incoming = tokio_stream::iter(typed.into_iter().map(message)).chain(tokio_stream::pending());
            let mut state = LearningState::new();
            // The other console wakes this one once it has taken what its operator typed.
            let woken = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = wakes.send(OperatingMode::Operational as i32);
                std::future::pending::<()>().await;
            };
            let outcome = tokio::select! {
                outcome = offer(&tx, &mut incoming, &mut stage, &db, &config, &mut state, &commands, (vec![brings], vec![])) => outcome.unwrap(),
                () = woken => unreachable!(),
            };
            assert!(matches!(outcome, ImportOutcome::SealedByOtherStream { agreed: said } if said == agreed), "{says} answers");
        }
    }

    fn candidate(name: Option<&str>, file: &str) -> ImportCandidate {
        ImportCandidate {
            file_name: file.to_string(),
            graph: IdentityGraph {
                name: name.map(|n| n.to_string()),
                nodes: vec![GraphNode {
                    id: "meridian".into(),
                    node_type: "self".into(),
                    text: "Meridian, a wayfinding intelligence.".into(),
                }],
                edges: vec![GraphEdge {
                    src: "meridian".into(),
                    dst: "meridian".into(),
                    relation: "reflects".into(),
                }],
            },
        }
    }

    #[test]
    fn candidate_labels_and_matching() {
        let c = candidate(None, "Meridian_IDENTITY-SOUL.graph.json");
        let label = candidate_label(&c);
        assert_eq!(
            label,
            "Import: Meridian — 1 nodes, 1 edges (Meridian_IDENTITY-SOUL.graph.json)"
        );
        let list = [c];
        assert!(match_candidate(&label, &list).is_some());
        assert!(match_candidate(" meridian ", &list).is_some());
        assert!(match_candidate("Meridian_IDENTITY-SOUL.graph.json", &list).is_some());
        assert!(match_candidate("something else", &list).is_none());
    }

    #[test]
    fn a_line_is_matched_as_it_was_meant() {
        assert!(is_conversational_reply(""));
        assert!(is_conversational_reply("  "));
        assert!(is_conversational_reply(BUILD_CONVERSATIONALLY));
        assert!(is_conversational_reply("build it with me"));
        assert!(!is_conversational_reply("meridian"));

        for (line, is) in [
            ("seal 0427", Typed::TheWords),
            (" Seal  0427 ", Typed::TheWords),
            ("Seal: 04 27.", Typed::TheWords),
            ("0427", Typed::NotTheWords),
            ("yes", Typed::NotTheWords),
            (" Y ", Typed::NotTheWords),
            ("seal", Typed::NotTheWords),
            ("seal 427", Typed::NotTheWords),
            ("seal it", Typed::NotTheWords),
            ("no", Typed::AnotherLine),
            ("seal 0427, but with patience", Typed::AnotherLine),
            ("sealing it is fine", Typed::AnotherLine),
            ("", Typed::NotTheWords),
        ] {
            assert_eq!(typed("seal 0427", line), is, "{line}");
        }
    }

    #[test]
    fn summary_message_lists_histogram_and_self() {
        let c = candidate(Some("Custom"), "x.graph.json");
        let s = summary_message(&c);
        assert!(s.contains("Import candidate: Custom (x.graph.json)"));
        assert!(s.contains("1 nodes, 1 edges"));
        assert!(s.contains("self: 1"));
        assert!(s.contains("Self: Meridian, a wayfinding intelligence."));
    }

    #[test]
    fn the_offer_leads_with_the_choice_that_seals_nothing() {
        // The console pre-selects index 0 — the safe option must be first.
        let offered = offer_options(&[candidate(Some("Meridian"), "meridian.graph.json")]);
        assert_eq!(offered.len(), 2);
        assert_eq!(offered[0], BUILD_CONVERSATIONALLY);
    }
}
