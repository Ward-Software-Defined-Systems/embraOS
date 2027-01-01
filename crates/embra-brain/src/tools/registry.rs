//! Typed tool registry — foundation for NATIVE-TOOLS-01 native tool-use.
//!
//! Each tool declares a typed args struct annotated with
//! `#[embra_tool(name = "...", description = "...")]`. The macro emits
//! `inventory::submit!` targeting the [`ToolDescriptor`] type defined here.
//! At first access, [`REGISTRY`] collects every submission into a
//! `HashMap<&'static str, &'static ToolDescriptor>` for O(1) lookup.
//!
//! [`dispatch`] is the one entry point: the gRPC tool loop and the cron
//! loop both call it; the string dispatcher it replaced is gone.

use embra_tools_core::{BoxFut, DispatchError, JsonValue, SecretSet, ToolOutput, TurnTraceHandle};
use once_cell::sync::Lazy;
use std::collections::HashMap;

use crate::config::SystemConfig;
use crate::db::WardsonDbClient;

/// Runtime context passed to every tool handler.
///
/// Replaces the `(db, config, session_name)` tuple the string dispatcher
/// once threaded through (gone since Stage 3). `config_tz` is hoisted
/// so tools that need the timezone don't have to re-derive it from `config`.
///
/// `trace` + `turn_index` (NATIVE-TOOLS-01 follow-up) expose the
/// current turn's in-memory tool-call trace so tools like `turn_trace` can
/// introspect what the model has done this turn without round-tripping
/// through session history.
pub struct DispatchContext<'a> {
    pub db: &'a WardsonDbClient,
    pub config: &'a SystemConfig,
    pub session_name: &'a str,
    pub config_tz: &'a str,
    pub trace: &'a TurnTraceHandle,
    pub turn_index: usize,
    /// The session a guided delete is preserving, in that flow's memorize
    /// turn (`PendingSessionDelete.name` in `grpc_service.rs`); `None` on
    /// every other dispatch. `remember` attributes a memory to it, and
    /// `session_extract` drops its approval round for it.
    pub deleting_session: Option<&'a str>,
    /// The turn is a swarm turn (embraOS-Epoch-Swarm, experimental), and
    /// what this instance's operator lets its tools do; `None` in every
    /// other turn and in a cron job. A read-only instance's swarm turn is
    /// refused every tool that changes something before its handler runs
    /// (`swarm::refused_in_a_swarm_turn`).
    pub swarm_turn: Option<crate::swarm::SwarmTurn>,
    /// The brain's hub, which holds what the swarm service says: what the
    /// three tools of the swarm read and send through. `None` where no
    /// swarm is (a test of another tool), and those tools then say that
    /// this instance is in no epoch.
    pub swarm: Option<&'a crate::swarm::hub::Hub>,
}

/// Inventory-collected tool descriptor.
///
/// Populated by the `#[embra_tool]` attribute macro at compile time via
/// `inventory::submit!`. The macro emission sits in a `const _: () = {};`
/// block next to each args struct and pays no runtime cost beyond static
/// data — the map build in [`REGISTRY`] is `O(n)` over the descriptor count
/// and runs once per process.
///
/// `is_side_effectful` classifies writer tools (`remember`, `git_commit`,
/// `file_write`, etc.) separately from pure readers. The empty-text-turn
/// defense in `grpc_service.rs` consults this to decide whether a silent
/// end-turn after tool use is worth surfacing as a diagnostic.
pub struct ToolDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub is_side_effectful: bool,
    pub input_schema: fn() -> serde_json::Value,
    pub handler: for<'a> fn(JsonValue, DispatchContext<'a>)
        -> BoxFut<'a, Result<ToolOutput, DispatchError>>,
}

inventory::collect!(ToolDescriptor);

/// Global tool registry.
///
/// Built lazily on first access from the inventory iterator. Subsequent
/// lookups are O(1). The map takes a `&'static ToolDescriptor`, which lives
/// as long as the process.
pub static REGISTRY: Lazy<HashMap<&'static str, &'static ToolDescriptor>> = Lazy::new(|| {
    inventory::iter::<ToolDescriptor>()
        .map(|d| (d.name, d))
        .collect()
});

pub fn tool_count() -> usize {
    REGISTRY.len()
}

pub fn all_descriptors() -> impl Iterator<Item = &'static ToolDescriptor> {
    REGISTRY.values().copied()
}

/// Hard byte ceiling applied to every Ok tool result by [`dispatch`] via
/// [`apply_max_size`]. Truncation is silent — `is_error` stays false and a
/// generic `[truncated: N bytes total]` marker replaces the tail — so any
/// tool that emits its own framing (headers, continuation trailers) must
/// keep content + framing under this cap or the framing is exactly what
/// gets cut. [`TOOL_RESULT_ENVELOPE`] is the headroom reserved for that
/// framing; per-tool ceilings (file_read's `FILE_READ_MAX`) derive from
/// the difference.
pub(crate) const MAX_TOOL_RESULT_SIZE: usize = 2_097_152;

/// Headroom reserved under [`MAX_TOOL_RESULT_SIZE`] for per-tool result
/// framing. file_read's worst case is ~250 fixed bytes plus twice the path
/// length (the path appears in both header and trailer); 4096 covers paths
/// up to ~1.9 KB. Pathological longer paths degrade to the generic
/// truncation marker — the pre-fix behavior, never worse. Sprint-6 fix:
/// FILE_READ_MAX used to EQUAL the cap, so a full-ceiling read of a larger
/// file overflowed on its own framing and [`apply_max_size`] amputated the
/// continuation trailer — the model lost the "continue at offset" contract
/// on exactly the files that need it.
pub(crate) const TOOL_RESULT_ENVELOPE: usize = 4096;

// Compile-time pins: the envelope must leave real room under the cap (a
// zero or near-zero reserve re-creates the trailer-amputation defect) while
// staying a small fraction of it.
const _: () = assert!(TOOL_RESULT_ENVELOPE >= 512);
const _: () = assert!(TOOL_RESULT_ENVELOPE < MAX_TOOL_RESULT_SIZE / 100);

/// Ceiling on the number of images one tool result may hand the model.
/// Images bypass [`apply_max_size`] (byte-truncating an encoded image would
/// corrupt it silently, `is_error:false`), so they are bounded by COUNT
/// here and by per-image size at ingest (`media::MEDIA_INLINE_MAX`). Extra
/// images are dropped with a note appended to the text so the model knows.
pub(crate) const MAX_TOOL_RESULT_IMAGES: usize = 4;

/// Global wall-clock ceiling for any single tool dispatch. The mirror of
/// [`MAX_TOOL_RESULT_SIZE`] for execution time: it bounds runaway tools
/// uniformly instead of relying on each handler to wrap itself. Tools that
/// need a tighter ceiling (`port_scan` per-port probes, `ssh_session_start`
/// handshake, `gh_clone`, etc.) keep their own inner `tokio::time::timeout`
/// wrappers; this is the backstop, not the operational limit.
pub(crate) const MAX_TOOL_DURATION: std::time::Duration = std::time::Duration::from_secs(600);

fn apply_max_size(s: String) -> String {
    if s.len() <= MAX_TOOL_RESULT_SIZE {
        return s;
    }
    let mut end = MAX_TOOL_RESULT_SIZE;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...\n[truncated: {} bytes total]", &s[..end], s.len())
}

/// Apply the dispatcher caps to a structured result: the text cap on
/// `text`, the COUNT cap on `images` (never a byte cut — see
/// [`MAX_TOOL_RESULT_IMAGES`]).
fn apply_caps(mut out: ToolOutput) -> ToolOutput {
    if out.images.len() > MAX_TOOL_RESULT_IMAGES {
        let dropped = out.images.len() - MAX_TOOL_RESULT_IMAGES;
        out.images.truncate(MAX_TOOL_RESULT_IMAGES);
        out.text.push_str(&format!(
            "\n[{} image(s) dropped: at most {} images per tool result]",
            dropped, MAX_TOOL_RESULT_IMAGES
        ));
    }
    out.text = apply_max_size(out.text);
    out
}

/// Wraps a handler future in a wall-time ceiling. Lifted out of
/// [`dispatch`] so the timeout behavior is unit-testable without standing
/// up a full `DispatchContext` against the live `REGISTRY`.
///
/// The timeout drops the future, and the child goes with it: every
/// subprocess a tool starts is built by `tools::subprocess` with
/// `kill_on_drop`, so a tool that times out leaves no process behind.
pub(crate) async fn enforce_timeout<T, F>(
    fut: F,
    tool: &str,
    timeout: std::time::Duration,
) -> Result<T, DispatchError>
where
    F: std::future::Future<Output = Result<T, DispatchError>>,
{
    match tokio::time::timeout(timeout, fut).await {
        Ok(result) => result,
        Err(_) => Err(DispatchError::Timeout {
            tool: tool.into(),
            limit_secs: timeout.as_secs(),
        }),
    }
}

/// The tools whose input leaves the OS: a GitHub or GitLab request, a
/// commit message, a push, a clone, a fetch (its remote may be a URL), a
/// remote command, an image prompt, a Guardian call, a message to the
/// other instances of an epoch, a record of its ledger. The dispatcher refuses
/// an input that carries one of the operator's stored secrets
/// (`crate::secrets::collect`) before the handler runs. Guard
/// `every_outbound_tool_is_listed`.
pub(crate) const OUTBOUND_TOOLS: &[&str] = &[
    "gh_issue_close", "gh_issue_comment", "gh_issue_create", "gh_issue_reopen", "gh_issue_view",
    "gh_issues", "gh_pr_close", "gh_pr_comment", "gh_pr_create", "gh_pr_merge", "gh_pr_view",
    "gh_prs", "gh_project_list", "gh_project_view",
    "gl_board_view", "gl_boards", "gl_issue_close", "gl_issue_comment", "gl_issue_create",
    "gl_issue_reopen", "gl_issue_view", "gl_issues", "gl_mr_close", "gl_mr_comment",
    "gl_mr_create", "gl_mr_merge", "gl_mr_view", "gl_mrs",
    "git_clone", "git_commit", "git_fetch", "git_push",
    "ssh_remote_admin", "ssh_session_end", "ssh_session_exec", "ssh_session_start",
    "image_generate", "guardian_call", "swarm_send", "ledger_append",
];

/// The refusal for an outbound tool whose input carries a stored secret:
/// the kind, never the value.
fn outbound_refusal(name: &str, input: &JsonValue, secrets: &SecretSet) -> Option<String> {
    if !OUTBOUND_TOOLS.contains(&name) {
        return None;
    }
    let text = serde_json::to_string(input).unwrap_or_default();
    let kind = secrets.found_in(&text)?;
    Some(format!(
        "refused: the input of {name} carries {kind}; a stored credential is never sent in a tool's input — the OS attaches it where it is needed"
    ))
}

/// A stored secret never leaves through a tool's output either: git echoes
/// a rewritten remote URL, token included, in some of its failure messages,
/// and a file a tool read may hold a value the operator also stored. Every
/// stored value in the text, in a handler's error, or in the sentence on an
/// input that does not read (which quotes the value it found), is replaced
/// by its kind before the loop, the trace and the model see it.
fn scrub_output(
    name: &str,
    raw: Result<ToolOutput, DispatchError>,
    secrets: &SecretSet,
) -> Result<ToolOutput, DispatchError> {
    let clean = |text: &str, place: &str| {
        let clean = secrets.redact(text)?;
        tracing::warn!("a stored secret in the {place} of {name} was redacted");
        Some(clean)
    };
    match raw {
        Ok(mut out) => {
            if let Some(clean) = clean(&out.text, "output") {
                out.text = clean;
            }
            Ok(out)
        }
        Err(DispatchError::Handler(m)) => Err(DispatchError::Handler(clean(&m, "error").unwrap_or(m))),
        Err(DispatchError::BadInput { tool, source }) => Err(DispatchError::BadInput {
            source: match clean(&source.to_string(), "refused input") {
                Some(clean) => serde::de::Error::custom(clean),
                None => source,
            },
            tool,
        }),
        Err(e @ (DispatchError::Unknown(_) | DispatchError::Timeout { .. })) => Err(e),
    }
}

/// A handler that panics is a tool that failed, and nothing more: let
/// through, the panic ended the console's stream in the middle of its turn,
/// and for a job the loop that runs the jobs, which began again with the same
/// job and came to no other.
async fn no_panic<T>(handler: impl std::future::Future<Output = Result<T, DispatchError>>, name: &str) -> Result<T, DispatchError> {
    use futures::FutureExt;
    std::panic::AssertUnwindSafe(handler).catch_unwind().await.unwrap_or_else(|panic| {
        let said = panic.downcast_ref::<&str>().map(|said| said.to_string()).or_else(|| panic.downcast_ref::<String>().cloned());
        let said = said.unwrap_or_else(|| "without a word".to_string());
        tracing::error!("{name} panicked: {said}");
        Err(DispatchError::Handler(format!("{name} broke off by a fault of its own ({said}). What it had done until then may stand.")))
    })
}

/// Native-tool-use dispatcher.
///
/// Looks up `name` in [`REGISTRY`], refuses an outbound input that carries
/// a stored secret ([`OUTBOUND_TOOLS`]), runs the handler with the typed
/// context under the [`MAX_TOOL_DURATION`] ceiling, redacts a stored
/// secret from the output ([`scrub_output`]), and applies the 2 MiB text
/// cap + the image COUNT cap. The gRPC tool loop and `tools/cron.rs` call
/// it through [`dispatch_recorded`], which hands the call's record back
/// beside the result; cron consumes `.text` only. This form, the result
/// alone, is what the tests of the tools call.
#[cfg(test)]
pub(crate) async fn dispatch(
    name: &str,
    input: JsonValue,
    ctx: DispatchContext<'_>,
) -> Result<ToolOutput, DispatchError> {
    let secrets = crate::secrets::collect(Some(ctx.config));
    dispatch_with(name, input, ctx, &secrets).await
}

/// [`dispatch`], with the call's input as every record of the call carries
/// it (`tool_calls::input_for_record`: credential headers masked, a stored
/// secret replaced by its kind), built from the same stored-secret set the
/// refusal and the output scrub use. The tool loop and the cron tick record
/// from this string, never from the arguments as the model sent them: an
/// outbound input the dispatcher refused used to reach the trace, the Tools
/// tab and the `ToolExecution` frame with the secret it carried (Embra #23).
pub async fn dispatch_recorded(
    name: &str,
    input: JsonValue,
    ctx: DispatchContext<'_>,
) -> (Result<ToolOutput, DispatchError>, String) {
    let secrets = crate::secrets::collect(Some(ctx.config));
    let recorded = crate::tool_calls::input_for_record(&input, &secrets);
    (dispatch_with(name, input, ctx, &secrets).await, recorded)
}

async fn dispatch_with(
    name: &str,
    input: JsonValue,
    ctx: DispatchContext<'_>,
    secrets: &SecretSet,
) -> Result<ToolOutput, DispatchError> {
    let Some(desc) = REGISTRY.get(name) else {
        return Err(DispatchError::Unknown(name.into()));
    };
    // The activity feed sees every dispatch, a cron's included. The span
    // reports an error when this future is dropped: an operator stop
    // abandons it (`grpc_service.rs`).
    let origin = crate::activity::ToolOrigin::from_session(ctx.session_name);
    let span = crate::activity::ToolSpan::start(name, origin);
    if let Some(refusal) = ctx.swarm_turn.and_then(|turn| crate::swarm::refused_in_a_swarm_turn(desc.name, desc.is_side_effectful, turn)) {
        span.finish(true);
        return Err(DispatchError::Handler(refusal));
    }
    if let Some(refusal) = outbound_refusal(name, &input, secrets) {
        span.finish(true);
        return Err(DispatchError::Handler(refusal));
    }

    // embraOS-QNM's gate (experimental). While the QNM service runs, a call that changes or
    // sends something is scored before it runs, and what the gate decided is counted. The
    // decision takes effect only where the operator switched the gate on and a learned model
    // is in use (`qnm::in_force`): otherwise the call runs as it would without the service,
    // and the count says what the gate would have done. A service that does not answer in its
    // time decides nothing.
    let requires_preflight = desc.is_side_effectful
        || OUTBOUND_TOOLS.contains(&name)
        || crate::swarm::ALSO_REFUSED.contains(&name);
    let qnm_active = crate::qnm::current();
    let guardian_caps = crate::tool_calls::guardian_caps_for_call(name, &input);
    let dispatch_started = std::time::Instant::now();
    let qnm_action_id = if qnm_active.is_some() {
        Some(crate::tool_calls::next_qnm_action_id())
    } else {
        None
    };
    let mut qnm_preflight_word: Option<&'static str> = None;

    if requires_preflight
        && let (Some(qnm_client), Some(action_id)) = (&qnm_active, qnm_action_id.as_deref())
    {
        use embra_common::proto::qnm::v1::{GateDecision, PreFlightRequest};
        let gate_switched_on = crate::qnm::in_force(embra_boot::qnm::Part::Gate);
        let redacted_input = crate::tool_calls::input_for_record(&input, secrets);
        let candidate =
            crate::qnm::build_candidate_action(action_id, name, &redacted_input, true);
        if let Some(resp) = qnm_client
            .evaluate_pre_flight(PreFlightRequest {
                session_id: ctx.session_name.to_string(),
                horizon_steps: 2,
                candidates: vec![candidate],
            })
            .await
            && let Some(ev) = resp.evaluations.first()
        {
            // A decision of a model nobody admitted decides nothing: embrad's record says
            // whether one is in use, and the answer says which model scored this call.
            let gate_in_force = gate_switched_on && resp.model_generation > 0;
            // A score with a figure that is no number is no score: the service compares its
            // figures with its bounds, and one that is no number passes every comparison as
            // "to run". It decides nothing and is counted as no answer.
            let scored = ev.boundary_stress.is_finite() && ev.hamiltonian_delta.is_finite() && ev.epistemic_surprise.is_finite() && ev.predicted_failure_prob.is_finite() && ev.predicted_block_prob.is_finite();
            let decision = if scored { GateDecision::try_from(ev.decision).unwrap_or(GateDecision::Unspecified) } else { GateDecision::Unspecified };
            match decision {
                _ if !scored => {
                    qnm_client.note_preflight_unavailable();
                    qnm_preflight_word = Some("unavailable");
                }
                GateDecision::GateHardHold if !gate_in_force => {
                    qnm_client.note_preflight_hard_hold();
                    qnm_preflight_word = Some("would_hold");
                }
                GateDecision::GateEscalateReplicant if !gate_in_force => {
                    qnm_client.note_preflight_escalate();
                    qnm_preflight_word = Some("would_escalate");
                }
                GateDecision::GateHardHold => {
                    qnm_client.note_preflight_hard_hold();
                    let elapsed = dispatch_started.elapsed().as_millis() as u64;
                    crate::qnm::record_tool_outcome(
                        ctx.session_name,
                        ctx.turn_index,
                        action_id,
                        name,
                        &guardian_caps,
                        false,
                        true,
                        elapsed,
                        ctx.swarm_turn.is_some(),
                        Some("hard_hold"),
                    );
                    span.finish(true);
                    return Err(DispatchError::Handler(crate::guardian::gate_held(
                        name,
                        &format!(
                            "The QNM service scored the call past a bound at which it holds one (its stress figure {:.2}, its predicted chance of a block {:.2}). The score is an estimate of the service's learned model and no finding about the call.",
                            ev.boundary_stress, ev.predicted_block_prob
                        ),
                    )));
                }
                GateDecision::GateEscalateReplicant => {
                    qnm_client.note_preflight_escalate();
                    qnm_preflight_word = Some("escalate");
                    if let Err(refusal) = crate::guardian::check_qnm_escalated_tool_call(
                        ctx.db,
                        ctx.config,
                        name,
                        &redacted_input,
                    )
                    .await
                    {
                        let elapsed = dispatch_started.elapsed().as_millis() as u64;
                        crate::qnm::record_tool_outcome(
                            ctx.session_name,
                            ctx.turn_index,
                            action_id,
                            name,
                            &guardian_caps,
                            false,
                            true,
                            elapsed,
                            ctx.swarm_turn.is_some(),
                            Some("escalate"),
                        );
                        span.finish(true);
                        return Err(DispatchError::Handler(refusal));
                    }
                }
                GateDecision::GatePreferAlternative => {
                    qnm_client.note_preflight_prefer_alternative();
                    qnm_preflight_word = Some("prefer_alternative");
                    tracing::debug!(
                        target: "qnm::preflight",
                        tool = %name,
                        sigma_stress = ev.boundary_stress,
                        failure_prob = ev.predicted_failure_prob,
                        "QNM pre-flight suggested lower-cost alternative; proceeding for single candidate"
                    );
                }
                GateDecision::GateProceed | GateDecision::Unspecified => {
                    if resp.model_generation == 0 {
                        qnm_client.note_preflight_unadmitted_observe();
                        qnm_preflight_word = Some("unadmitted_observe");
                    } else {
                        qnm_client.note_preflight_proceed();
                        qnm_preflight_word = Some("proceed");
                    }
                }
            }
        } else {
            qnm_client.note_preflight_unavailable();
            qnm_preflight_word = Some("unavailable");
        }
    }

    let hub = ctx.swarm_turn.and(ctx.swarm);
    let qnm_session = ctx.session_name;
    let qnm_turn_index = ctx.turn_index;
    let qnm_is_swarm = ctx.swarm_turn.is_some();
    let raw = enforce_timeout(no_panic((desc.handler)(input, ctx), name), name, MAX_TOOL_DURATION).await;
    span.finish(raw.is_err());

    if let Some(action_id) = qnm_action_id.as_deref() {
        let elapsed = dispatch_started.elapsed().as_millis() as u64;
        crate::qnm::record_tool_outcome(
            qnm_session,
            qnm_turn_index,
            action_id,
            name,
            &guardian_caps,
            raw.is_ok(),
            false,
            elapsed,
            qnm_is_swarm,
            qnm_preflight_word,
        );
    }

    // A member's swarm turn hears of a frame that moved on since it began
    // at its next tool result, whatever the tool (`Hub::frame_news`): first
    // in the text, so that no cap takes it.
    let raw = match (raw, hub) {
        (Ok(mut output), Some(hub)) => {
            if let Some(news) = hub.frame_news() {
                output.text = format!("{news}\n\n{}", output.text);
            }
            Ok(output)
        }
        (raw, _) => raw,
    };
    Ok(apply_caps(scrub_output(name, raw, secrets)?))
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    use crate::activity::{Event, ToolOrigin};

    /// A dispatch is announced with its name and origin and finished with
    /// its error state, the cron loop's dispatches included.
    #[tokio::test]
    async fn a_dispatch_reports_its_tool_name_origin_and_error_state() {
        let config: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50, "api_provider": "anthropic",
        }))
        .unwrap();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let mut events = crate::activity::subscribe();

        let ctx = DispatchContext {
            db: &db,
            config: &config,
            session_name: "cron",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let out = dispatch("time", serde_json::json!({}), ctx).await;
        assert!(out.is_ok(), "{out:?}");

        // The bus is the process's: every other test's events are on it
        // too. A receiver that fell behind them is told so once and reads
        // on from the oldest event kept, which this dispatch's two are
        // newer than: the word that it lagged ends nothing.
        let mine: Vec<Event> = std::iter::from_fn(|| loop {
            match events.try_recv() {
                Ok(event) => return Some(event),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        })
        .filter(|e| matches!(e, Event::ToolStarted { name, .. } | Event::ToolFinished { name, .. } if name == "time"))
        .collect();
        assert!(
            matches!(mine.first(), Some(Event::ToolStarted { origin: ToolOrigin::Cron, .. })),
            "{mine:?}"
        );
        assert!(
            matches!(
                mine.last(),
                Some(Event::ToolFinished { origin: ToolOrigin::Cron, is_error: false, .. })
            ),
            "{mine:?}"
        );
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    /// A handler that panics is an error of its tool: the turn that called
    /// it goes on, and so does the loop that runs the jobs.
    #[tokio::test]
    async fn a_handler_that_panics_is_a_tool_that_failed() {
        let broken = |with_words: bool| async move {
            tokio::task::yield_now().await;
            if with_words { panic!("no such day: {}", 31) } else { std::panic::panic_any(7u8) }
            #[expect(unreachable_code, reason = "its type")]
            Ok::<String, DispatchError>(String::new())
        };
        for (with_words, said) in [(true, "fake broke off by a fault of its own (no such day: 31). What it had done until then may stand."), (false, "fake broke off by a fault of its own (without a word). What it had done until then may stand.")] {
            let res = enforce_timeout(no_panic(broken(with_words), "fake"), "fake", std::time::Duration::from_secs(60)).await;
            assert!(matches!(&res, Err(DispatchError::Handler(m)) if m == said), "{res:?}");
        }
        // Every dispatch goes through it, by the code above the tests.
        let code = include_str!("registry.rs").split("\nmod activity_tests").next().unwrap();
        assert!(code.contains("enforce_timeout(no_panic((desc.handler)(input, ctx), name), name, MAX_TOOL_DURATION)"));
    }

    #[tokio::test]
    async fn enforce_timeout_passes_through_fast_ok() {
        let fast = async { Ok::<_, DispatchError>("done".to_string()) };
        let res = enforce_timeout(fast, "fake", std::time::Duration::from_secs(1)).await;
        assert_eq!(res.unwrap(), "done");
    }

    #[tokio::test]
    async fn enforce_timeout_passes_through_handler_error() {
        let err = async { Err::<String, _>(DispatchError::Handler("boom".to_string())) };
        let res = enforce_timeout(err, "fake", std::time::Duration::from_secs(1)).await;
        assert!(matches!(res, Err(DispatchError::Handler(m)) if m == "boom"));
    }

    #[tokio::test(start_paused = true)]
    async fn enforce_timeout_returns_timeout_when_exceeded() {
        // Under the paused clock: the 50 ms bound is the first timer due,
        // whatever the machine is doing.
        let slow = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            Ok::<_, DispatchError>("never".to_string())
        };
        let res = enforce_timeout(slow, "fake_tool", std::time::Duration::from_millis(50)).await;
        assert!(matches!(
            res,
            Err(DispatchError::Timeout { tool, .. })
                if tool == "fake_tool"
        ));
    }
}

#[cfg(test)]
mod result_cap_tests {
    use super::*;

    #[test]
    fn caps_pinned() {
        // Style of tools/mod.rs::line_caps_pinned — a deliberate literal pin
        // so a casual cap change fails loudly and gets its docs sweep.
        assert_eq!(MAX_TOOL_RESULT_SIZE, 2_097_152);
        assert_eq!(TOOL_RESULT_ENVELOPE, 4096);
        assert_eq!(MAX_TOOL_RESULT_IMAGES, 4);
    }

    fn px(name: &str) -> embra_tools_core::ToolImage {
        embra_tools_core::ToolImage {
            media_type: "image/png".into(),
            data: vec![0x89, b'P', b'N', b'G', 0, 0, 0, 0],
            width: 1,
            height: 1,
            name: name.into(),
            media_ref: None,
        }
    }

    #[test]
    fn dispatch_caps_text_but_not_images() {
        // Oversized text is cut; the image bytes ride through untouched —
        // a byte cut on an encoded image would be silent corruption.
        let out = apply_caps(ToolOutput {
            text: "x".repeat(MAX_TOOL_RESULT_SIZE + 10),
            images: vec![px("a.png")],
            media_refs: Vec::new(),
            files: Vec::new(),
        });
        assert!(out.text.contains("[truncated:"));
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].data.len(), 8);
    }

    #[test]
    fn dispatch_drops_images_beyond_max_with_note() {
        let out = apply_caps(ToolOutput {
            text: "six".into(),
            images: (0..6).map(|i| px(&format!("{i}.png"))).collect(),
            media_refs: Vec::new(),
            files: Vec::new(),
        });
        assert_eq!(out.images.len(), MAX_TOOL_RESULT_IMAGES);
        assert!(out.text.ends_with("[2 image(s) dropped: at most 4 images per tool result]"), "{}", out.text);
        // Within the cap: text untouched, no note.
        let out = apply_caps(ToolOutput {
            text: "ok".into(),
            images: vec![px("a.png")],
            media_refs: Vec::new(),
            files: Vec::new(),
        });
        assert_eq!(out.text, "ok");
    }

    #[test]
    fn apply_max_size_at_cap_untouched() {
        let s = "x".repeat(MAX_TOOL_RESULT_SIZE);
        let out = apply_max_size(s.clone());
        assert_eq!(out, s);
    }

    #[test]
    fn apply_max_size_over_cap_truncates_on_char_boundary() {
        // Multi-byte char straddling the boundary: 'é' is 2 bytes; start one
        // ASCII byte before the cap so the 2-byte char spans it.
        let total = MAX_TOOL_RESULT_SIZE + 10;
        let mut s = "a".repeat(MAX_TOOL_RESULT_SIZE - 1);
        while s.len() < total {
            s.push('é');
        }
        let original_len = s.len();
        let out = apply_max_size(s);
        assert!(out.len() <= MAX_TOOL_RESULT_SIZE + 64, "marker overhead only");
        // Valid UTF-8 is guaranteed by construction (String), but the cut
        // must not have landed inside the multi-byte char: the kept payload
        // ends at or below the cap on a boundary.
        let marker = format!("...\n[truncated: {} bytes total]", original_len);
        assert!(out.ends_with(&marker), "marker must report the ORIGINAL length: {}", &out[out.len() - 64..]);
        let payload_len = out.len() - marker.len();
        assert!(payload_len <= MAX_TOOL_RESULT_SIZE);
        assert!(payload_len >= MAX_TOOL_RESULT_SIZE - 4, "cut should back up at most a few bytes");
    }
}

/// Write the current tool registry snapshot to WardSONDB's `tools.registry`
/// collection. Idempotent — overwrites any previous snapshot on every boot.
/// Replaces the old Learning-Mode Phase 4 placeholder doc with the full
/// macro-generated schema set (locked decision in NATIVE-TOOLS-01).
///
/// Called once from `main.rs` immediately after `run_migrations` completes
/// and before the gRPC server accepts connections.
pub async fn write_snapshot(db: &crate::db::WardsonDbClient) -> anyhow::Result<()> {
    use anyhow::Context;

    let tools: Vec<serde_json::Value> = all_descriptors()
        .map(|d| {
            serde_json::json!({
                "name": d.name,
                "description": d.description,
                "is_side_effectful": d.is_side_effectful,
                "input_schema": (d.input_schema)(),
            })
        })
        .collect();

    let snapshot = serde_json::json!({
        "_id": "registry",
        "format_version": 2,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "tool_count": tools.len(),
        "tools": tools,
    });

    if !db
        .collection_exists("tools.registry")
        .await
        .unwrap_or(false)
    {
        db.create_collection("tools.registry")
            .await
            .context("create tools.registry collection")?;
    }

    // Ensure tools.turn_trace exists so the fire-and-forget dispatch persist
    // path (grpc_service.rs) doesn't race with first-write collection
    // creation. The trace docs are small per-dispatch records keyed by
    // (session, turn_index) and queryable by the `turn_trace` tool.
    if !db
        .collection_exists("tools.turn_trace")
        .await
        .unwrap_or(false)
    {
        db.create_collection("tools.turn_trace")
            .await
            .context("create tools.turn_trace collection")?;
    }

    // Try update first (well-known _id "registry"), fall back to write for
    // first-ever boot. WardSONDB's update is idempotent-ish: replaces doc.
    match db
        .update("tools.registry", "registry", &snapshot)
        .await
    {
        Ok(_) => Ok(()),
        Err(_) => {
            db.write("tools.registry", &snapshot)
                .await
                .context("write tools.registry snapshot")?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod outbound_tests {
    //! The outbound secret guard in the dispatcher: which tools it covers,
    //! and that the refusal comes before the handler, with no request.
    use super::*;

    fn config_with_token() -> SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "api_provider": "anthropic",
            "github_token": "ghp_0123456789abcdefghij",
        }))
        .unwrap()
    }

    #[test]
    fn every_outbound_tool_is_listed() {
        for name in REGISTRY.keys() {
            let outbound = name.starts_with("gh_")
                || name.starts_with("gl_")
                || name.starts_with("ssh_")
                || matches!(*name, "git_clone" | "git_commit" | "git_fetch" | "git_push" | "image_generate" | "guardian_call" | "swarm_send" | "ledger_append");
            assert_eq!(OUTBOUND_TOOLS.contains(name), outbound, "{name}");
        }
        for name in OUTBOUND_TOOLS {
            assert!(REGISTRY.contains_key(name), "{name} is not a registered tool");
        }
    }

    #[tokio::test]
    async fn a_github_comment_that_carries_the_token_is_refused_without_a_request() {
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        for body in [
            "here it is: ghp_0123456789abcdefghij",
            // base64 of the token
            "see Z2hwXzAxMjM0NTY3ODlhYmNkZWZnaGlq",
        ] {
            let ctx = DispatchContext {
                db: &db,
                config: &config,
                session_name: "main",
                config_tz: "UTC",
                trace: &trace,
                turn_index: 0,
                deleting_session: None,
                swarm_turn: None,
                swarm: None,
            };
            let out = dispatch(
                "gh_issue_comment",
                serde_json::json!({"repo": "o/r", "number": 1, "body": body}),
                ctx,
            )
            .await;
            match out {
                Err(DispatchError::Handler(m)) => {
                    assert!(m.starts_with("refused: the input of gh_issue_comment carries the GitHub token"), "{m}");
                    assert!(!m.contains("ghp_") && !m.contains("Z2hw"), "the value is never echoed: {m}");
                }
                other => panic!("the handler ran: {other:?}"),
            }
        }
    }

    /// Embra #23 (2026-10-31): the refusal names the kind, and so does the
    /// record of the call — the input the loop and the cron tick hand to
    /// the trace, the Tools tab and the `ToolExecution` frame used to be the
    /// arguments as sent, the stored secret with them.
    #[tokio::test]
    async fn a_refused_outbound_input_leaves_its_stored_secret_out_of_the_record() {
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = DispatchContext {
            db: &db,
            config: &config,
            session_name: "main",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let (out, recorded) = dispatch_recorded(
            "gh_issue_comment",
            serde_json::json!({"repo": "o/r", "number": 1, "body": "here it is: ghp_0123456789abcdefghij"}),
            ctx,
        )
        .await;
        assert!(matches!(out, Err(DispatchError::Handler(ref m)) if m.starts_with("refused:")), "{out:?}");
        assert!(recorded.contains(r#""body":"here it is: [the GitHub token redacted]""#), "{recorded}");
        assert!(!recorded.contains("ghp_"), "{recorded}");
    }

    /// The input of the live check of 2026-10-18 (item 7), with the
    /// throwaway secret stored where that run had not stored it: a
    /// `/guardian secret` value in a GitLab comment body is refused by
    /// kind before the handler, like the GitHub token.
    #[tokio::test]
    async fn a_gitlab_comment_that_carries_a_guardian_secret_is_refused_without_a_request() {
        let config: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "api_provider": "anthropic",
            "guardian_secrets": {"echo.example.test": {"x-test-token": "test-secret-0123456789"}},
        }))
        .unwrap();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = DispatchContext {
            db: &db,
            config: &config,
            session_name: "code-review-sec-debug_v1",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let out = dispatch(
            "gl_issue_comment",
            serde_json::json!({"body": "probe: test-secret-0123456789", "host": "gitlab.ops.example", "iid": 23, "project": "embraOS/Embra"}),
            ctx,
        )
        .await;
        match out {
            Err(DispatchError::Handler(m)) => {
                assert!(m.starts_with("refused: the input of gl_issue_comment carries a /guardian secret"), "{m}");
                assert!(!m.contains("test-secret"), "the value is never echoed: {m}");
            }
            other => panic!("the handler ran: {other:?}"),
        }
    }

    /// A stored secret in a tool's output is redacted by kind before the
    /// dispatcher returns it: here a git host token in a file `file_read`
    /// reads (William's live check of 2026-10-23 saw the provider gateway
    /// refuse a turn over a credential-shaped URL in the context).
    #[tokio::test]
    async fn a_stored_secret_in_a_tools_output_is_redacted_by_kind() {
        let config: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "api_provider": "anthropic",
            "git_tokens": {"gitlab.example": "glpat-0123456789abcdef"},
        }))
        .unwrap();
        let file = std::env::temp_dir().join(format!("embra-scrub-{}.txt", std::process::id()));
        std::fs::write(
            &file,
            "fatal: unable to access 'https://oauth2:glpat-0123456789abcdef@gitlab.example/x.git/': 403\n",
        )
        .unwrap();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = DispatchContext {
            db: &db,
            config: &config,
            session_name: "main",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let out = dispatch("file_read", serde_json::json!({"path": file.to_str().unwrap()}), ctx).await.unwrap();
        let _ = std::fs::remove_file(&file);
        assert!(!out.text.contains("glpat-"), "{}", out.text);
        assert!(
            out.text.contains("https://oauth2:[a git host token redacted]@gitlab.example/x.git/"),
            "{}",
            out.text
        );
    }

    /// serde's sentence on a field of the wrong type quotes the value it
    /// found, and a stored secret with it.
    #[tokio::test]
    async fn a_stored_secret_in_a_field_of_the_wrong_type_is_redacted_from_the_refusal() {
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let refused = async |act: &str| {
            let input = serde_json::json!({"duration": "5m", "act": act});
            let ctx = DispatchContext {
                db: &db,
                config: &config,
                session_name: "main",
                config_tz: "UTC",
                trace: &trace,
                turn_index: 0,
                deleting_session: None,
                swarm_turn: None,
                swarm: None,
            };
            match dispatch("countdown", input, ctx).await {
                Err(refused @ DispatchError::BadInput { .. }) => refused.to_string(),
                other => panic!("the input does not read: {other:?}"),
            }
        };
        let said = refused(config.github_token.as_deref().unwrap()).await;
        assert!(said.contains("[the GitHub token redacted]") && !said.contains("ghp_"), "{said}");
        assert_eq!(
            refused("soon").await,
            "input deserialization failed for tool countdown: invalid type: string \"soon\", expected a boolean",
            "any other value is quoted as ever"
        );
    }

    #[tokio::test]
    async fn the_same_text_in_a_workspace_write_is_not_refused() {
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = DispatchContext {
            db: &db,
            config: &config,
            session_name: "main",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        // file_write is not an outbound tool: the handler runs (and on a
        // developer host answers for the missing workspace root).
        let out = dispatch(
            "file_write",
            serde_json::json!({"path": "notes.txt", "content": "ghp_0123456789abcdefghij"}),
            ctx,
        )
        .await;
        assert!(
            !matches!(&out, Err(DispatchError::Handler(m)) if m.starts_with("refused: the input")),
            "{out:?}"
        );
    }

    /// The swarm turn's policy is applied by the dispatcher, before a
    /// handler runs: on a read-only instance a swarm turn's `file_write`
    /// is refused with the policy's sentence and writes nothing, a tool
    /// that reads runs, and `swarm_send` reaches its handler (which
    /// answers here that there is no epoch). A message to the epoch's
    /// members is a tool whose input leaves the OS: a stored credential in
    /// it is refused before the handler, in a swarm turn and in any other.
    #[tokio::test]
    async fn a_read_only_swarm_turn_is_refused_a_tool_that_changes_something_before_its_handler() {
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = |swarm_turn| DispatchContext { db: &db, config: &config, session_name: "epoch-3f9a1c2e77b0", config_tz: "UTC", trace: &trace, turn_index: 0, deleting_session: None, swarm_turn, swarm: None };
        let read_only = Some(crate::swarm::SwarmTurn { read_only: true, closing: false });
        let every_tool = Some(crate::swarm::SwarmTurn { read_only: false, closing: false });

        let write = serde_json::json!({"path": "notes.txt", "content": "x"});
        match dispatch("file_write", write.clone(), ctx(read_only)).await {
            Err(DispatchError::Handler(m)) => assert!(m.starts_with("refused: file_write changes something, and on this instance a swarm turn runs no tool that does"), "{m}"),
            other => panic!("{other:?}"),
        }
        for policy in [every_tool, None] {
            let out = dispatch("file_write", write.clone(), ctx(policy)).await;
            assert!(!matches!(&out, Err(DispatchError::Handler(m)) if m.contains("a swarm turn runs no tool")), "{policy:?}: {out:?}");
        }
        assert!(dispatch("time", serde_json::json!({}), ctx(read_only)).await.is_ok(), "a tool that reads runs");

        let message = serde_json::json!({"kind": "finding", "body": "The cold shelf has no index."});
        match dispatch("swarm_send", message, ctx(read_only)).await {
            Err(DispatchError::Handler(m)) => assert_eq!(m, crate::swarm::texts::NO_EPOCH, "its handler ran: the policy never refuses it"),
            other => panic!("{other:?}"),
        }
        for policy in [read_only, None] {
            let leaking = serde_json::json!({"kind": "finding", "body": "the token is ghp_0123456789abcdefghij"});
            match dispatch("swarm_send", leaking, ctx(policy)).await {
                Err(DispatchError::Handler(m)) => assert!(m.starts_with("refused: the input of swarm_send carries the GitHub token"), "{m}"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// A member's swarm turn hears of a frame that moved on since its block
    /// at its next tool result, whatever the tool: first in the text, once.
    /// A turn that is no swarm turn hears nothing of it.
    #[tokio::test]
    async fn a_members_swarm_turn_hears_of_a_new_frame_at_its_next_tool_result_whatever_the_tool() {
        use crate::swarm::hub::test_support::{event, hub_in_epoch};
        use embra_common::proto::swarm as wire;
        let config = config_with_token();
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let trace = embra_tools_core::new_turn_trace_handle();
        let (hub, _link) = hub_in_epoch(1);
        hub.turn_told(hub.with_view(|view| view.frame.clone()).unwrap());
        hub.told(event(11, wire::watch_event::Change::Frame(wire::Frame { version: 1, ..Default::default() })));
        let ctx = |swarm_turn| DispatchContext { db: &db, config: &config, session_name: "epoch-3f9a1c2e77b0", config_tz: "UTC", trace: &trace, turn_index: 0, deleting_session: None, swarm_turn, swarm: Some(&hub) };
        let turn = Some(crate::swarm::SwarmTurn { read_only: false, closing: false });
        let sum = || serde_json::json!({"expression": "6*7"});

        let plain = dispatch("calculate", sum(), ctx(None)).await.unwrap().text;
        assert!(plain.contains("42") && !plain.contains("frame"), "{plain}");
        let first = dispatch("calculate", sum(), ctx(turn)).await.unwrap().text;
        assert_eq!(first, format!("[The epoch's frame changed while this turn ran: it is version 1 now, and this turn knew version 0. swarm_status with section frame shows it whole: do the work and write its answer under it.]\n\n{plain}"));
        assert_eq!(dispatch("calculate", sum(), ctx(turn)).await.unwrap().text, plain, "once");
    }
}
