//! The slash commands: `handle_slash_command` and the handlers it dispatches to.

use super::*;

/// A turn a slash command asks the stream to run: the text it is saved
/// under as the operator's row, and whether it is `/continue`'s. That is
/// said with the request, never through a "next message" slot of the
/// brain's: another console's message would take such a slot, and an armed
/// key step would read the row as a key.
pub(super) struct SlashTurn {
    pub(super) content: String,
    pub(super) continues: bool,
    /// `/switch`'s resume briefing, handed to the turn that runs it.
    pub(super) briefing: Option<crate::sessions::ResumeBriefing>,
}

impl SlashTurn {
    fn message(content: String) -> Self {
        Self { content, continues: false, briefing: None }
    }

    /// What the turn is handed: that it is `/continue`'s, or the briefing
    /// `/switch` asked for.
    pub(super) fn handed(&mut self) -> Handed<'static> {
        match self.briefing.take() {
            _ if self.continues => Handed::Continue,
            Some(briefing) => Handed::Briefing(briefing),
            None => Handed::Nothing,
        }
    }
}

/// The row a continued turn is saved under, in place of a message of the
/// operator's.
pub(super) const CONTINUE_ROW: &str = "[continue the turn that was cut]";

/// What `/continue` comes to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ContinueDecision {
    /// The cut turn is this session's and was made for the active model.
    Run,
    /// No turn is kept: none was cut, or a message, a restart or a deleted
    /// session ended it.
    NothingCut,
    /// No session is attached.
    NoSession,
    /// The cut turn is another session's.
    OtherSession(String),
    /// The cut turn ran on another provider or model than the active one.
    OtherModel { cut: String, active: String },
}

/// `/continue` on `provider`'s `model`, in the session the consoles are in.
pub(super) fn what_continues(sessions: &SessionManager, provider: &str, model: &str) -> ContinueDecision {
    let kept = sessions.cut_turn().map(|cut| (cut.session.as_str(), cut.provider.as_str(), cut.model.as_str()));
    continue_decision(sessions.active_session.as_deref(), kept, provider, model)
}

/// `/continue` against what is kept: the active session, the kept turn's
/// session, provider and model, and the active provider and model.
pub(super) fn continue_decision(
    active_session: Option<&str>,
    kept: Option<(&str, &str, &str)>,
    provider: &str,
    model: &str,
) -> ContinueDecision {
    let Some(session) = active_session else {
        return ContinueDecision::NoSession;
    };
    let Some((cut_session, cut_provider, cut_model)) = kept else {
        return ContinueDecision::NothingCut;
    };
    if cut_session != session {
        return ContinueDecision::OtherSession(cut_session.to_string());
    }
    if cut_provider != provider || cut_model != model {
        return ContinueDecision::OtherModel {
            cut: format!("{} {cut_model}", crate::provider::provider_label(cut_provider)),
            active: format!("{} {model}", crate::provider::provider_label(provider)),
        };
    }
    ContinueDecision::Run
}

/// What the operator reads when `/continue` does not run.
pub(super) fn continue_refusal(decision: &ContinueDecision) -> Option<String> {
    match decision {
        ContinueDecision::Run => None,
        ContinueDecision::NoSession => Some(
            "No session is attached, so there is no turn to continue. /switch <name> or /new <name> first.".to_string(),
        ),
        ContinueDecision::NothingCut => Some(
            "Nothing to continue. /continue sends the last call of a turn that was cut once more, with everything the turn held; no turn of this session is kept for it. A message of yours after the cut, a restart of the brain or a deleted session ends that: the next turn is then told what was cut.".to_string(),
        ),
        ContinueDecision::OtherSession(name) => Some(format!(
            "The turn that was cut is in session '{name}'. /switch {name}, then /continue."
        )),
        ContinueDecision::OtherModel { cut, active } => Some(format!(
            "The turn that was cut ran on {cut}; the active model is {active}. /continue sends the same call once more and needs the model it was made for. Switch back and /continue, or send a message: that turn is told what was cut."
        )),
    }
}

/// What the consoles show while a Guardian command waits for the replicant
/// check: "<name> is running replicant check (12s)...".
pub(super) const GUARDIAN_CHECK_LABEL: &str = "replicant check";

/// Whether a `/guardian` command waits for the model's replicant check:
/// `define` (the module follows on the next line), `approve`, and the
/// rebuild of one named tool.
pub(super) fn guardian_runs_the_check(args: &str) -> bool {
    let (sub, rest) = match args.split_once(char::is_whitespace) {
        Some((sub, rest)) => (sub, rest),
        None => (args, ""),
    };
    match sub.trim() {
        "define" | "approve" => true,
        "rebuild" => crate::guardian::rebuild_waits_for_its_check(rest),
        _ => false,
    }
}

/// The frame that tells a console whether something runs, and what.
pub(super) async fn send_thinking(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, on: bool, what: &str) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Thinking(ThinkingState {
                is_thinking: on,
                name: String::new(),
                current_tool: what.to_string(),
            })),
        }))
        .await;
}

/// What `/help` answers: every command the dispatcher below handles, a line
/// or more each. The console's own `/help` (`embra-console`) lists the same
/// commands with the four it answers itself.
pub(super) const BRAIN_HELP: &str = "Available commands:\n  /sessions, /switch <name>, /new <name>, /close\n  /sessions delete <name>            Guided delete: summary + reason + memories, then soft delete (7-day grace)\n  /sessions restore <name>           Undo a soft delete during its grace period\n  /stop                              Stop a stuck in-flight turn (console: Esc; mobile: the \u{25a0} button)\n  /continue                          Send the last call of a turn that was cut once more, with everything the turn held\n  /status, /soul, /identity, /mode\n  /reboot                            Say what a reboot does; /reboot now reboots embraOS through the boot menu (sessions are kept); /reboot halt stops embraOS and powers the machine off\n  /backup create [label]             Schedule a snapshot of STATE and DATA for the next boot (before the database starts; the boot then continues)\n  /backup list | delete <name>       The backups under /embra/data/backups (each with its download route), or remove one\n  /backup restore <name>             Schedule a restore for the next boot, after you type its confirmation; /backup status shows what is scheduled, /backup upload says how a backup from another machine comes in\n  /ca                                The certificate authorities this machine trusts beside the public ones: the image's and STATE's\n  /ca import <url|uploads/file>      Read a certificate and show it; with sha256:<fingerprint>, import it: the brain trusts it at once, git and the OS updater after the next boot\n  /ca remove <file>                  Remove one of STATE's certificates\n  /network                           The network cards, their links and addresses, the default route, the resolvers and the machine's name\n  /network static <card> <address>/<prefix> [<gateway>] [dns <server> ...]   That card keeps this address; /network dhcp <card> goes back to DHCP\n  /network hostname <name>|auto      The machine's name; auto takes the one a DHCP server assigns, or embraos\n  /network time <server> ...|default|off   The time servers the clock is checked against, every hour and when the network returns; blank shows the clock\n  /network wifi [join <name> --key <passphrase>|join <name> --open|forget <name>|country <CC>]   Wi-Fi: blank shows the card, its network and the ones in range\n  /network mdns [on|off]             mDNS (experimental): the machine answers to its name under .local and announces its consoles; on issues the web console's CA again once to admit the name\n  /update                            Check the release published at the update source against this one (its signature verified first)\n  /update apply | status | rollback  Write the release into the inactive slot and stage it for the next boot; show both slots; make the other slot the default again\n  /update [apply] --tag <v…>         One release of a GitHub releases source in place of the latest; apply --allow-downgrade takes an older release, or another build of this version\n  /update source [<url>|reset]       Show, set or reset the operator's own update source (default: the GitHub releases of the public mirror)\n  /update auto [on|off]              Show, or turn on or off, the check the brain runs by itself a few minutes after boot and once a day\n  /web-token                         Say what the web console's access token is; /web-token rotate makes a new one (every browser is signed out, the new URL is on the serial console and in the display console's menu)\n  /license                           The embraOS license: how it stands on this machine, and its whole text\n  /login                             The console login: whether a passphrase is set, and the idle time; /login set | passphrase | off sets, changes or turns it off (the passphrase is asked for)\n  /lock                              Lock every console now; /lock after <minutes>|never changes the idle time after which a console locks itself\n  /theme                             Show the web console's themes and the one in use; /theme <name> sets it for the whole machine (every browser, the phone's page and the display console follow); /theme reset goes back to the default\n  /font                              Show the web console's fonts, the one in use and the size of its text; /font <name> sets the font for the whole machine and /font size <12-32> the terminal's text in pixels (every browser, the phone's page and the display console follow); /font reset goes back to the default\n  /provider                          Show active provider, model, session\n  /provider <anthropic|gemini|openai|ollama|lm_studio|native>  Switch provider for future turns (native: a model on this machine, experimental)\n  /provider --setup <anthropic|gemini|openai>  Add/replace an API key, then pick the model (multi-turn)\n  /provider --setup <ollama|lm_studio>  Reconfigure endpoint, bearer, and model (multi-turn)\n  /provider --setup native           Pick a native model (experimental); its file is downloaded first when it is not installed\n  /model                             Show the model; on Ollama / LM Studio, pick one from the models the server lists; on a native model, from the catalogue\n  /model <name>                      Switch the model (next message): opus-5.6|opus-5.5|opus-5|opus-4.8|fable-5.2|fable-5.1|fable-5 on Anthropic, gemini-3.1-pro|gemini-4-carbon on Gemini, gpt-6.3-astra on OpenAI, a listed model on Ollama / LM Studio, qwen3.8-27b|qwen3.8-27b-bf16|inkling-2-mini|qwen4-35b-a3b|bonsai-2.5-27b|muse-glimmer-1.5-30b|muse-glimmer-1.5-30b-bf16 on a native model (experimental)\n  /effort                            Show the active provider's effort level and what is sent\n  /effort <low|medium|high|xhigh|max>  Set effort for the active provider (Anthropic default max; Gemini high; OpenAI max; local presets: sent verbatim, model-validated); /effort reset clears\n  /effort <on|off>                   A native model (experimental): think first, or answer without thinking; Qwen3.8 27B and Ternary Bonsai 2.5 27B also take low|medium|xhigh, Qwen4 35B-A3B low|high|xhigh, Inkling 2 Mini minimal|low|medium|high|xhigh|max and Muse Glimmer 1.5 30B low|medium|high|xhigh (neither has a switch: off is its least)\n  /model-wait                        Show how long embraOS waits while Ollama, LM Studio or a native model sends nothing (default 120 minutes)\n  /model-wait <minutes>|reset        Set that wait for the three of them, or go back to the default; Esc ends a wait\n  /native                            Native models (experimental): the models' files, what is kept loaded, the model server and the job that runs\n  /native install <model>            Download a model's two files and check them (qwen3.8-27b|qwen3.8-27b-bf16|inkling-2-mini|qwen4-35b-a3b|bonsai-2.5-27b|muse-glimmer-1.5-30b|muse-glimmer-1.5-30b-bf16); /native cancel stops the job that runs\n  /native import                     How a model's files come in through the web console, for a machine that cannot reach the source\n  /native use <model> [<tokens>] | off  Keep a model loaded, installing it first when needed (tokens: with a context window of its own), whichever provider leads the session; or free its memory (refused while a native model leads)\n  /native context [<tokens>|reset]   The context window the loaded model is given\n  /native terms [<model>]            The licence each model keeps, and the policy on its use a model comes with\n  /native accept <model>             Accept such a policy on this machine: the model is installed, imported and loaded after that\n  /native remove <model>             Delete a model's files\n  /local-ai-gateway                  Show WSDS Local AI Gateway's URL and whether requests go through it\n  /local-ai-gateway <url>|on|off|reset  Route every provider request through its unified listener (http(s)://host:4000, which must answer with its x-local-ai-gateway header); off keeps the URL, reset forgets it\n  /embeddings                        Show the local semantic-similarity layer: model, index, how many nodes are embedded\n  /embeddings <on|off>               Enable or disable semantic similarity in retrieval (default on)\n  /embeddings backfill [--force]     Embed nodes that need it (local CPU, ~55ms/node); --force re-embeds all\n  /iter-cap                          Show the per-turn tool iteration cap\n  /iter-cap <N>                      Set the cap (1..=1000, default 100)\n  /iter-cap reset                    Restore the default cap\n  /show-reasoning                    Show whether reasoning streams to the panel\n  /show-reasoning <on|off>           Toggle live reasoning in the expression panel (default on)\n  /attach <id|path>                  Attach an image, a document or a text file (uploaded id, uploads/ path or any path file_read reaches) to your next message\n  /attach list | clear               Show or drop the staged attachments\n  /download <path>                   Hand a workspace file to your browser as a download (regular files up to 12 MiB)\n  /image-provider                    Show the image-generation backend, model, and key status\n  /image-provider gemini|higgsfield  Use Gemini's or Higgsfield's image models for image_generate\n  /image-provider model <id>         gemini-nano-banana-2.1 (default) | gemini-3-pro-image | gemini-3.1-flash-image | gemini-3.1-flash-lite-image | gemini-2.5-flash-image\n                                     on Higgsfield: xai/grok-imagine-image-2.0 (default) | higgsfield-ai/soul/v2/standard | ideogram/v4.0 | z-image/turbo\n  /image-provider key <token>        Set the selected provider's image-generation key (STATE, 0600; Higgsfield's is <key id>:<key secret>); `key remove` deletes it\n  /github-token <token>              Set GitHub token\n  /git-token <host> <token>          Set a token for a self-hosted git server (remove: /git-token <host> remove)\n  /ssh-keygen                        Generate the SSH key pair (its comment: the instance's name at embraos), or show the public key\n  /ssh-keygen remove|rotate          Delete the key pair after showing its public key and fingerprint, or replace it with a new one\n  /ssh-copy-id <user@host>           Copy SSH key to host\n  /git-setup <name> | <email>        Set git user config\n  /guardian-define                   Paste a Rust module to define a dynamic tool\n  /guardian list|status <name>|show <name>|delete <name>  Manage dynamic tools\n  /guardian approve <name>|reject <name>  Approve/reject a brain-proposed tool (replicant-checked)\n  /guardian rebuild <name>|--all     Rebuild tools an OS update left unloaded, or failed builds (validated + replicant-checked again)\n  /guardian key brave <token>        Set the Brave Search API key (enables web_search tools)\n  /guardian secret <host> <header> <value>  Store a credential the host adds to every http_request and websocket handshake to that host on its port, 443 or the one in <host>:<port> (never in a tool's input); `secret` lists, `<host> remove` forgets\n  /guardian egress allow|deny <host>   The allowlist of private hosts the tools may reach (loopback is refused always); `egress` lists\n  /guardian connections [close <id>|all]   The WebSocket connections the tools hold open; close one, or all\n  /swarm                             embraOS-Epoch-Swarm (experimental): where the swarm stands on this instance; /swarm on | off switches it\n  /swarm peers | forget <machine> | open   The embraOS instances heard on the network; take a machine off the ones this one was paired with; take an invitation for five minutes\n  /swarm bound <n> | invite <machine>… | order [<machine>…] | form <name> <goal>   Form an epoch here: its bound in swarm turns an hour, its machines and the order the lead passes in, then its name and goal\n  /swarm code confirm|reject [<machine>]   The pairing code is the same on both machines' pages, or it is not\n  /swarm charter | frame | accept | decline | start   The charter before this instance and the epoch's frame; answer the charter; begin the epoch\n  /swarm pause | resume | leave      The leader: the epoch's work. A member: its own swarm turns; leave the epoch\n  /swarm promote confirm | expel <member> confirm | void confirm | dismiss   Take the lead; remove a member; end the epoch for all; put an ended epoch away\n  /swarm ledger | ledger grant <machine> [<epoch>] | ledger fetch <machine> <epoch>   The epoch's ledger: where it stands; let a paired machine read a sealed one; read one that machine granted\n  /swarm tools [read-only|all] | enrich [on|off] | judge [<provider>|none]   What a swarm turn's tools may do here; whether it is handed what memory holds of its work; who judges a charter, whichever model leads\n  /swarm roll [<turns>|auto [<share>]|off|now]  An epoch's session here goes on in a new one once it holds this many turns, as /sessions counts them, and with auto by how full the model's context window is (at 80% of it, or the share named, and when a local model server refuses a request for its size): at whichever comes first where both are set. off ends both; now moves it on at once\n  /feedback-loop                     (EXPERIMENTAL) trigger the Phase 2 Continuity Engine self-evaluation protocol\n  /help";

pub(super) async fn handle_slash_command(
    command: &str,
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    _api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> Option<SlashTurn> {
    let ServiceCtx { db, session_mgr, pending_openai_compat_setup, pending_session_delete, in_turn, .. } = ctx;
    // Helper to send a system message
    let send_msg = |tx: &mpsc::Sender<Result<ConversationResponse, Status>>, content: String| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage { content, msg_type: SystemMessageType::Info as i32 }
                )),
            })).await;
        }
    };

    // Helper to send a ModeTransition with updated session name.
    // Sprint 4: includes the active model in the message so the
    // console status bar can render it without a separate event.
    let tz = config_tz.to_string();
    let send_session_update = {
        move |tx: &mpsc::Sender<Result<ConversationResponse, Status>>, session_name: &str| {
            let tx = tx.clone();
            let session = session_name.to_string();
            let tz = tz.clone();
            async move {
                // The configuration is read here, on `/new` and `/switch`
                // alone, the two commands that send this frame; every other
                // command used to pay the read for nothing (#38).
                let cfg_loaded = config::load_config(db).await.ok();
                let config_name = cfg_loaded
                    .as_ref()
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Embra".to_string());
                let active_provider = cfg_loaded
                    .as_ref()
                    .map(|c| c.api_provider.clone())
                    .unwrap_or_else(|| "anthropic".to_string());
                let model = match cfg_loaded.as_ref() {
                    Some(c) => display_model_for(&active_provider, c),
                    None => crate::provider::anthropic::DEFAULT_DISPLAY_NAME.to_string(),
                };
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::ModeChange(
                        ModeTransition {
                            from_mode: OperatingMode::Operational as i32,
                            to_mode: OperatingMode::Operational as i32,
                            message: operational_status_line(&config_name, &session, &tz, &model),
                        }
                    )),
                })).await;
            }
        }
    };

    // While this instance works in an epoch its consoles stay in the
    // epoch's session: what would take them out of it is held, with why.
    if let Some(why) = super::swarm::held(&ctx.swarm, command, args) {
        send_msg(tx, why).await;
        return None;
    }

    match command {
        "/help" => {
            send_msg(tx, BRAIN_HELP.to_string()).await;
        }
        "/feedback-loop" => {
            send_msg(tx, "\u{26A0} EXPERIMENTAL: Phase 2 Continuity Engine preview (manual trigger)\nInitiating feedback loop per feedback-loop-spec-v2.md.\nThe Brain will now begin Step 1.1 (Gather \u{2192} Introspect).\nThis is a multi-turn protocol \u{2014} expect 5+ tool invocations.".to_string()).await;
            return Some(SlashTurn::message(build_feedback_loop_prompt()));
        }
        "/provider" => {
            handle_provider_command(args, tx, ctx).await;
        }
        "/iter-cap" => {
            handle_iter_cap_command(args, tx, db).await;
        }
        "/show-reasoning" => {
            handle_show_reasoning_command(args, tx, db).await;
        }
        "/local-ai-gateway" => {
            handle_gateway_command(args, tx, db).await;
        }
        "/model" => {
            handle_model_command(args, tx, db, session_mgr, pending_openai_compat_setup, in_turn).await;
        }
        "/effort" => {
            handle_effort_command(args, tx, db).await;
        }
        "/model-wait" => {
            handle_model_wait_command(args, tx, db).await;
        }
        "/native" => {
            let hands = super::native::NativeHands::in_force(in_turn, session_mgr);
            super::native::handle_native_command(args, tx, db, &hands).await;
        }
        "/license" => {
            ctx.license.command(args, tx).await;
        }
        "/login" | "/lock" => {
            ctx.login.command(command, args, tx).await;
        }
        "/attach" => {
            handle_attach_command(args, tx, db, session_mgr).await;
        }
        "/download" => {
            handle_download_command(args, tx).await;
        }
        "/embeddings" => { handle_embeddings_command(args, tx, db).await; }
        "/image-provider" => {
            handle_image_provider_command(args, tx, db).await;
        }
        "/guardian" => {
            // Operator affordance (define/list/status/show/delete/key).
            // The body for `define` is `define\n<module>` from the
            // console's /guardian-define capture mode. Reports via
            // SystemMessage; never feeds a synthetic model turn.
            //
            // `define`, `approve` and the rebuild of one tool ask the model
            // for the replicant check, a call that can take as long as any
            // other, and nothing could stop it: the command ran outside a
            // turn. They run as one now. The mark makes the operator's stop count, and the
            // Thinking frame tells the consoles that something runs, which
            // is when Esc and the phone's stop button send a stop.
            let msg = if guardian_runs_the_check(args) {
                // The check is a model call like a turn's, and waits for
                // the gate like one: no turn runs beside it.
                if let Some(holder) = ctx.turns.gate.held_by() {
                    send_msg(tx, holder.told_to_one_who_waits().to_string()).await;
                    // Busy while it waits, so that this console's stop
                    // reaches the turn that runs.
                    send_thinking(tx, true, "").await;
                }
                let _pass = ctx.turns.gate.enter(Holder::Check).await;
                let (in_turn_guard, mut stop_check) = begin_turn(&ctx.in_turn, stop_rx, "guardian");
                send_thinking(tx, true, GUARDIAN_CHECK_LABEL).await;
                let msg = crate::guardian::handle_guardian_slash(args, db, stop_check.triggered()).await;
                drop(in_turn_guard);
                send_thinking(tx, false, "").await;
                msg
            } else {
                crate::guardian::handle_guardian_slash(args, db, std::future::pending()).await
            };
            send_msg(tx, msg).await;
        }
        "/status" => {
            let status = tools::system_status(db).await;
            send_msg(tx, serde_json::to_string_pretty(&status).unwrap_or_else(|_| "Failed to get status".to_string())).await;
        }
        "/reboot" => {
            super::update::handle_reboot_command(args, tx).await;
        }
        "/backup" => {
            super::update::handle_backup_command(args, tx, &ctx.pending_backup_restore).await;
        }
        "/ca" => {
            super::ca::handle_ca_command(args, tx).await;
        }
        "/network" => {
            super::network::handle_network_command(args, tx).await;
        }
        "/swarm" => {
            return super::swarm::handle_swarm_command(args, tx, ctx).await;
        }
        "/update" => {
            super::update::handle_update_command(args, tx).await;
        }
        "/web-token" => {
            super::web_token::handle_web_token_command(args, tx).await;
        }
        "/theme" => {
            super::theme::handle_theme_command(args, tx).await;
        }
        "/font" => {
            super::font::handle_font_command(args, tx).await;
        }
        "/continue" => {
            // The last call of a turn that a failed model call cut, once
            // more, with everything the turn held. Looked at here so that a
            // refusal is said at once, with nothing taken: the turn waits
            // for the one that runs, and decides again after it.
            let cfg = config::load_config(db).await.ok();
            let provider = cfg.as_ref().map(|c| c.api_provider.clone()).unwrap_or_default();
            let model = cfg.as_ref().map(|c| display_model_for(&provider, c)).unwrap_or_default();
            let refused = {
                let mgr = session_mgr.read().await;
                continue_refusal(&what_continues(&mgr, &provider, &model))
            };
            match refused {
                Some(why) => send_msg(tx, why).await,
                None => return Some(SlashTurn { content: CONTINUE_ROW.to_string(), continues: true, briefing: None }),
            }
        }
        "/stop" => {
            // A typed /stop is read by a stream whose own turn is not
            // running: the Converse loop is parked during one, which is why
            // a console's stop is the out-of-band StopTurn call. Another
            // stream's turn may run all the same (a reminder's or a job's on
            // the console whose stream runs it, another console's),
            // and then the stop is for that one.
            if raise_stop(in_turn, &ctx.turns.stop) {
                send_msg(tx, "Stopping the turn that is running.".to_string()).await;
            } else {
                send_msg(tx, "No turn in flight — nothing to stop. (While a turn is running, Esc on the console or the ■ button on mobile stops it.)".to_string()).await;
            }
        }
        "/sessions" => {
            // Subcommand parse (the /guardian split_once pattern): the
            // client sends the full remainder as one args string.
            let (sub, rest) = match args.trim().split_once(char::is_whitespace) {
                Some((s, r)) => (s, r.trim()),
                None => (args.trim(), ""),
            };
            match sub {
                "" => {
                    let mgr = session_mgr.read().await;
                    let is_sealed = learning::is_soul_sealed(db).await.unwrap_or(false);
                    // Configured timezone for the last-active render — fresh
                    // config wins over the threaded boot value (the SessionAttach
                    // ModeChange pattern), so a runtime timezone change shows
                    // immediately.
                    let cfg = config::load_config(db).await.ok();
                    let display_tz = cfg
                        .as_ref()
                        .map(|c| c.timezone.clone())
                        .unwrap_or_else(|| config_tz.to_string());
                    let output = match mgr.list_with_counts().await {
                        Ok(sessions) => {
                            let (deleted, live): (Vec<_>, Vec<_>) = sessions
                                .into_iter()
                                .partition(|s| s.state == SessionState::Deleted);
                            let mut out = if live.is_empty() {
                                "No sessions.".to_string()
                            } else {
                                live.iter()
                                    .map(|s| session_list_line(s, is_sealed, &display_tz))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            };
                            // Without the config the active provider is not
                            // known, and the footer says nothing.
                            if let Some(footer) = cfg.as_ref().and_then(|c| {
                                other_provider_footer(&live, &c.api_provider, mgr.active_session.is_some())
                            }) {
                                out.push('\n');
                                out.push_str(&footer);
                            }
                            if !deleted.is_empty() {
                                let names = deleted
                                    .iter()
                                    .map(|s| s.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                out.push_str(&format!(
                                    "\n  {} deleted session{} in grace period ({}) — /sessions restore <name> to recover",
                                    deleted.len(),
                                    if deleted.len() == 1 { "" } else { "s" },
                                    names,
                                ));
                            }
                            out
                        }
                        Err(e) => format!("Error listing sessions: {}", e),
                    };
                    send_msg(tx, output).await;
                }
                "delete" => {
                    if rest.is_empty() {
                        send_msg(tx, "Usage: /sessions delete <name>".to_string()).await;
                        return None;
                    }
                    // Never deletable: it is the record of how the sealed
                    // identity came to be. Refused before the flow starts.
                    if rest == "learning" {
                        send_msg(tx, "The learning session is the sealed identity record and cannot be deleted.".to_string()).await;
                        return None;
                    }
                    let (store, attached) = {
                        let mgr = session_mgr.read().await;
                        (mgr.store(), mgr.active_session.is_some())
                    };
                    let meta = match record_to_change(&store, rest, "").await {
                        Ok(meta) => meta,
                        Err(why) => {
                            send_msg(tx, why).await;
                            return None;
                        }
                    };
                    if meta.state == SessionState::Deleted {
                        send_msg(tx, format!(
                            "Session '{}' is already deleted (grace period) — /sessions restore {} to recover it.",
                            rest, rest
                        )).await;
                        return None;
                    }
                    // `held` answered above where this instance is in the
                    // epoch; with the swarm switched off the sessions'
                    // records say it.
                    match super::swarm::held_while_switched_off(&ctx.swarm, &store, rest).await {
                        Ok(None) => {}
                        Ok(Some(why)) => {
                            send_msg(tx, why).await;
                            return None;
                        }
                        Err(why) => {
                            send_msg(tx, format!("Could not check session '{rest}': {why}. Nothing was changed; try again.")).await;
                            return None;
                        }
                    }
                    if !attached {
                        send_msg(tx, "The delete flow runs as a conversation — attach a session first (/switch <name> or /new <name>).".to_string()).await;
                        return None;
                    }
                    // Arm the flow, announce, and dispatch the kickoff
                    // synthetic turn via the Some(prompt) convention. The
                    // UserMessage intercept advances AwaitingKickoff →
                    // AwaitingReason when that synthetic arrives, so the
                    // kickoff itself is never mistaken for the reason.
                    *pending_session_delete.lock().await = Some(PendingSessionDelete {
                        name: rest.to_string(),
                        phase: DeleteFlowPhase::AwaitingKickoff,
                    });
                    send_msg(tx, format!(
                        "Starting guided deletion of session '{}' — summarizing it first. (Any slash command cancels.)",
                        rest
                    )).await;
                    return Some(SlashTurn::message(build_delete_kickoff_prompt(rest)));
                }
                "restore" => {
                    if rest.is_empty() {
                        send_msg(tx, "Usage: /sessions restore <name>".to_string()).await;
                        return None;
                    }
                    let store = session_mgr.read().await.store();
                    match record_to_change(&store, rest, " (or its grace period already expired).").await {
                        Err(why) => send_msg(tx, why).await,
                        Ok(m) if m.state != SessionState::Deleted => {
                            send_msg(tx, format!("Session '{}' isn't deleted.", rest)).await;
                        }
                        Ok(_) => match store.restore(rest).await {
                            Ok(()) => {
                                send_msg(tx, format!(
                                    "Session '{}' restored (Detached) — /switch {} to attach.",
                                    rest, rest
                                )).await;
                            }
                            Err(e) => {
                                send_msg(tx, format!("Restore of '{}' failed: {}", rest, e)).await;
                            }
                        },
                    }
                }
                other => {
                    send_msg(tx, format!(
                        "Unknown /sessions subcommand '{}'. Usage: /sessions [delete <name>|restore <name>]",
                        other
                    )).await;
                }
            }
        }
        "/new" => {
            if args.is_empty() {
                send_msg(tx, "Usage: /new <session-name>".to_string()).await;
            } else {
                // Every console goes into the new session, and none under a
                // turn that runs: the change waits for it.
                let _pass = enter_for_a_session_change(&ctx.turns, tx).await;
                let store = session_mgr.read().await.store();
                // Duplicate names are refused: create() would append a
                // SECOND meta doc to the existing collection — shadowed by
                // the canonical-first read, visible only as a listing
                // ghost, and a soft-delete survivor. A soft-deleted name
                // stays reserved through its grace period (restore is the
                // recovery path). create() carries the same guard as
                // defense-in-depth; this pre-check exists for the tailored
                // messages.
                if let Some(existing) = store.get_meta(args).await.ok().flatten() {
                    let msg = if existing.state == SessionState::Deleted {
                        format!(
                            "A deleted session '{}' is in its grace period — /sessions restore {} to recover it, or pick another name.",
                            args, args
                        )
                    } else {
                        format!(
                            "Session '{}' already exists — /switch {} to attach.",
                            args, args
                        )
                    };
                    send_msg(tx, msg).await;
                    return None;
                }
                match store.create(args).await {
                    Ok(s) => {
                        session_mgr.write().await.active_session = Some(s.name.clone());
                        let name = s.name.clone();
                        // A new session is an empty transcript: the clients
                        // clear what they show before the confirmation, and
                        // hold a history of none.
                        let _whole = ctx.mirror.replaying().await;
                        replay_history(tx, &name, &[]).await;
                        send_msg(tx, format!("Created and switched to session '{}'", name)).await;
                        send_session_update(tx, &name).await;
                        let why = format!("Another console created session '{name}' and switched to it.");
                        move_the_other_consoles(ctx, config_tz, Some(&name), Vec::new(), why).await;
                    }
                    Err(e) => { send_msg(tx, format!("Error creating session: {}", e)).await; }
                }
            }
        }
        "/switch" => {
            if args.is_empty() {
                send_msg(tx, "Usage: /switch <session-name>".to_string()).await;
            } else if let Some(why) = crate::sessions::only_read(args) {
                send_msg(tx, why.to_string()).await;
            } else {
                // Every console goes into the session, and none under a
                // turn that runs: the switch waits for it.
                let _pass = enter_for_a_session_change(&ctx.turns, tx).await;
                // The round trips run on the store handle, the manager
                // written for a blink once the history is in hand (#59).
                let (store, before) = {
                    let mgr = session_mgr.read().await;
                    (mgr.store(), mgr.active_session.clone())
                };
                let exists = match store.session_exists(args).await {
                    Ok(exists) => exists,
                    Err(e) => {
                        send_msg(tx, format!("Could not check session '{}': {}. Nothing was switched; try again.", args, e)).await;
                        return None;
                    }
                };
                if exists {
                    // Soft-deleted sessions are unattachable during their
                    // grace period — reattach would silently resurrect a
                    // half-stamped session; restore is the sanctioned path.
                    let meta = store.get_meta(args).await.ok().flatten();
                    let is_deleted = meta.as_ref().is_some_and(|m| m.state == SessionState::Deleted);
                    // The start of the absence, read before `reattach`
                    // stamps `last_active` with now.
                    let away_since = meta.map(|m| m.last_active);
                    if is_deleted {
                        send_msg(tx, format!(
                            "Session '{}' is deleted (grace period) — /sessions restore {} first.",
                            args, args
                        )).await;
                        return None;
                    }
                    // Cross-provider guard — same rule as SessionAttach.
                    if let Err((session_provider, active_provider)) =
                        check_session_provider(db, args).await
                    {
                        let active_session = session_mgr.read().await.active_session.clone();
                        send_msg(
                            tx,
                            cross_provider_block_message(
                                args,
                                &session_provider,
                                &active_provider,
                                active_session.as_deref(),
                            ),
                        )
                        .await;
                        return None;
                    }
                    // One load: `reattach` marks the session active in the
                    // store and returns its history (the second
                    // `load_history` that followed read the same document
                    // again); the manager's active session moves once the
                    // history is in hand. A reattach that fails is said and
                    // leaves the active session as it was (#59): never
                    // "Switched" over a history that could not be read.
                    let whole;
                    let history_len: usize = match store.reattach(args).await {
                        Ok(history) => {
                            session_mgr.write().await.active_session = Some(args.to_string());
                            whole = Some(ctx.mirror.replaying().await);
                            replay_history(tx, args, &history).await;
                            send_msg(tx, format!("Switched to session '{}' ({} messages)", args, history.len())).await;
                            let len = history.len();
                            // The other consoles follow a switch to another
                            // session; one to the session they are in
                            // changes nothing of theirs.
                            if before.as_deref() != Some(args) {
                                move_the_other_consoles(ctx, config_tz, Some(args), history, format!("Another console switched to session '{args}'.")).await;
                            }
                            len
                        }
                        Err(e) => {
                            send_system(
                                tx,
                                format!("Could not switch to session '{}': {}. The active session is unchanged.", args, e),
                                SystemMessageType::Error,
                            )
                            .await;
                            return None;
                        }
                    };
                    send_session_update(tx, args).await;
                    drop(whole);

                    // Resume-briefing trigger — same gate as SessionAttach:
                    // existing session with prior history, Operational mode
                    // (soul sealed). The briefing is handed back with the
                    // synthetic UserMessage (this function's Some(turn)
                    // return convention): the SlashCommand arm runs it as
                    // the briefing's own turn (`Handed::Briefing`), which
                    // substitutes the `<session_resumption>` wrapper. Raw
                    // `[Session resumed]` is what the consoles read of it,
                    // and the wrapper what the model reads (`Message::sent`).
                    // A message another
                    // console sent meanwhile may get the gate first, and is
                    // no briefing.
                    // Unlike SessionAttach, /switch briefs unconditionally —
                    // it is an explicit user action, not a transport reconnect.
                    // It still records the attempt so a WS re-attach seconds
                    // later (while this briefing may still be in flight, with
                    // last_active not yet bumped) is cooldown-suppressed.
                    let is_sealed = learning::is_soul_sealed(db).await.unwrap_or(false);
                    if is_sealed && history_len > 0 {
                        session_mgr.write().await.record_briefing_attempt(args);
                        return Some(SlashTurn { content: BRIEFING_ROW.to_string(), continues: false, briefing: Some(crate::sessions::ResumeBriefing { away_since }) });
                    }
                } else {
                    send_msg(tx, format!("Session '{}' does not exist", args)).await;
                }
            }
        }
        "/close" => {
            // Every console goes into no session, and none under a turn that
            // runs: the close waits for it.
            let _pass = enter_for_a_session_change(&ctx.turns, tx).await;
            let (store, active) = {
                let mgr = session_mgr.read().await;
                (mgr.store(), mgr.active_session.clone())
            };
            if let Some(name) = active {
                let _ = store.close(&name).await;
                session_mgr.write().await.clear_active(&name);
                let _whole = ctx.mirror.replaying().await;
                send_msg(tx, format!("Closed session '{}'", name)).await;
                send_session_update(tx, "<none>").await;
                let why = format!("Another console closed session '{name}'. No session is attached now: /switch <name> or /new <name>.");
                move_the_other_consoles(ctx, config_tz, None, Vec::new(), why).await;
            } else {
                send_msg(tx, "No active session".to_string()).await;
            }
        }
        "/soul" => {
            let output = match learning::load_soul(db).await {
                Ok(Some(soul)) => {
                    if crate::identity_graph::is_graph_soul(&soul) {
                        // Graph mode: grouped prose + the seal header
                        // (sealed_at / sha256 from the envelope) instead of
                        // a ~46 KB raw JSON dump.
                        let header = match db.read("soul.invariant", "soul").await {
                            Ok(doc) => format!(
                                "Sealed identity graph — sealed_at: {} — sha256: {}\n\n",
                                doc.get("sealed_at").and_then(|v| v.as_str()).unwrap_or("?"),
                                doc.get("sha256").and_then(|v| v.as_str()).unwrap_or("?"),
                            ),
                            Err(e) => format!("Sealed identity graph — when it was sealed, and its hash, could not be read ({e})\n\n"),
                        };
                        format!("{header}{}", crate::brain::render_sealed_graph(&soul))
                    } else {
                        serde_json::to_string_pretty(&soul).unwrap_or_default()
                    }
                }
                Ok(None) => "No soul sealed yet.".to_string(),
                Err(e) => format!("Error loading soul: {}", e),
            };
            send_msg(tx, output).await;
        }
        "/identity" => {
            let output = match db.read("memory.identity", "identity").await {
                Ok(doc) => serde_json::to_string_pretty(&doc).unwrap_or_default(),
                Err(e) if !crate::db::error::is_not_found(&e) => format!("The identity could not be read: {e}"),
                Err(_) => {
                    // Graph mode (imported instances write no identity
                    // doc): identity lives in the sealed graph.
                    match learning::load_soul(db).await {
                        Ok(Some(soul)) if crate::identity_graph::is_graph_soul(&soul) => {
                            format!(
                                "Identity is part of the sealed identity graph:\n\n{}",
                                crate::brain::render_sealed_graph(&soul)
                            )
                        }
                        Err(e) => format!("The identity could not be read: {e}"),
                        _ => "No identity document found.".to_string(),
                    }
                }
            };
            send_msg(tx, output).await;
        }
        "/mode" => {
            // Three states: a seal that could not be read is said as such,
            // never reported as Learning (Embra #11, #26). `is_soul_sealed`
            // answers its last known state after the first read, so the
            // error arm is a database gone before anything was read.
            let line = match learning::is_soul_sealed(db).await {
                Ok(true) => "Operational (soul sealed)".to_string(),
                Ok(false) => "Learning (soul not sealed)".to_string(),
                Err(e) => format!("Unknown: the seal could not be read ({e}); the mode is unchanged"),
            };
            send_msg(tx, line).await;
        }
        "/github-token" => {
            if args.is_empty() {
                let line = match tools::engineering::resolve_github_token(db).await {
                    Ok(Some(_)) => "GitHub token is configured. Use /github-token <token> to update it.".to_string(),
                    Ok(None) => "Usage: /github-token <your-github-token>\nSets GITHUB_TOKEN for GitHub API access (issues, PRs, clone).".to_string(),
                    Err(why) => why,
                };
                send_msg(tx, line).await;
            } else {
                let token = args.trim().to_string();
                if !one_word(&token) {
                    send_msg(tx, format!("Not stored: {NOT_ONE_WORD} The stored token, if there is one, is as it was.")).await;
                    return None;
                }
                if !token.starts_with("ghp_") && !token.starts_with("gho_") && !token.starts_with("github_pat_") {
                    send_msg(tx, "Warning: token doesn't look like a GitHub token (expected ghp_/gho_/github_pat_ prefix). Saving anyway.".to_string()).await;
                }
                // Save to WardSONDB config.system
                match config::update(db, |cfg| cfg.github_token = Some(token.clone())).await {
                    Ok(_) => {}
                    Err(why) => {
                        send_msg(tx, token_not_stored(why)).await;
                        return None;
                    }
                }
                // Persist to STATE partition for boot propagation, its
                // owner's alone (0600) from the moment the file is made.
                let _ = config::write_credential_state("/embra/state/github_token", &token);
                // Set env var for immediate availability
                // SAFETY: single-threaded access to env at this point in the slash command handler
                unsafe { std::env::set_var("GITHUB_TOKEN", &token); }
                send_msg(tx, "GitHub token saved. GitHub tools (gh_issues, gh_prs, git_clone, etc.) are now active.".to_string()).await;
            }
        }
        "/git-token" => {
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] => {
                    let tokens = match tools::engineering::resolve_git_tokens(db).await {
                        Ok(tokens) => tokens,
                        Err(why) => {
                            send_msg(tx, why).await;
                            return None;
                        }
                    };
                    if tokens.is_empty() {
                        send_msg(tx, "No per-host git tokens configured.\nUsage: /git-token <host> <token>   (e.g. /git-token gitlab.example.com glpat-...)\n       /git-token <host> remove\nFor github.com use /github-token.".to_string()).await;
                    } else {
                        let hosts: Vec<&str> = tokens.keys().map(|h| h.as_str()).collect();
                        send_msg(tx, format!(
                            "Per-host git tokens configured for: {}\nUse /git-token <host> <token> to update, /git-token <host> remove to delete.",
                            hosts.join(", ")
                        )).await;
                    }
                }
                [host, token_or_remove] => {
                    let host = match tools::engineering::normalize_git_host(host) {
                        Ok(h) => h,
                        Err(e) => {
                            send_msg(tx, format!("Invalid host: {}", e)).await;
                            return None;
                        }
                    };
                    if host == "github.com" {
                        send_msg(tx, "Use /github-token for github.com (it uses GitHub's x-access-token convention).".to_string()).await;
                        return None;
                    }
                    let remove = *token_or_remove == "remove";
                    let stored = config::update(db, |cfg| {
                        let mut tokens = cfg.git_tokens.take().unwrap_or_default();
                        let msg = if remove {
                            if tokens.remove(&host).is_some() {
                                format!("Git token for {} removed.", host)
                            } else {
                                format!("No git token configured for {}.", host)
                            }
                        } else {
                            tokens.insert(host.clone(), token_or_remove.to_string());
                            format!("Git token for {} saved. git_clone/git_push/git_pull now authenticate to it (oauth2 over HTTPS).", host)
                        };
                        cfg.git_tokens = if tokens.is_empty() { None } else { Some(tokens) };
                        msg
                    })
                    .await;
                    send_msg(tx, stored.map_or_else(token_not_stored, |(_, msg)| msg)).await;
                }
                _ => {
                    send_msg(tx, "Usage: /git-token <host> <token>  or  /git-token <host> remove".to_string()).await;
                }
            }
        }
        "/ssh-keygen" => {
            use crate::tools::security::{
                close_ssh_session_if_open, remove_ssh_key_pair, ssh_keygen_action,
                ssh_pub_key_fingerprint, SshKeygenAction, SSH_KEY_PATH,
            };
            let action = match ssh_keygen_action(args) {
                Ok(action) => action,
                Err(usage) => {
                    send_msg(tx, usage).await;
                    return None;
                }
            };
            let key_path = std::path::Path::new(SSH_KEY_PATH);
            let pub_path = format!("{SSH_KEY_PATH}.pub");
            let mut parts: Vec<String> = Vec::new();
            if action == SshKeygenAction::ShowOrGenerate {
                if key_path.exists() {
                    match std::fs::read_to_string(&pub_path) {
                        Ok(pubkey) => {
                            send_msg(tx, format!(
                                "SSH key already exists. Public key:\n\n{}\n\nAdd this to ~/.ssh/authorized_keys on your target hosts. /ssh-keygen rotate replaces it; /ssh-keygen remove deletes it.",
                                pubkey.trim()
                            )).await;
                        }
                        Err(_) => {
                            send_msg(tx, "SSH private key exists but public key is missing. /ssh-keygen rotate replaces the pair.".to_string()).await;
                        }
                    }
                    return None;
                }
            } else {
                // The session first: a ControlMaster that authenticated
                // with the key would keep serving without the file.
                let closed = close_ssh_session_if_open().await;
                match remove_ssh_key_pair(key_path) {
                    Ok(Some(old)) => {
                        let fingerprint = ssh_pub_key_fingerprint(&old)
                            .unwrap_or_else(|| "fingerprint unavailable".to_string());
                        parts.push(format!("SSH key removed ({fingerprint})."));
                        if old.is_empty() {
                            parts.push(
                                "Its public key file was already gone, so there is no line to show."
                                    .to_string(),
                            );
                        } else {
                            parts.push(format!(
                                "Its public key was:\n\n{old}\n\nRemove that line from ~/.ssh/authorized_keys on every host that trusted it; the OS cannot do that for you."
                            ));
                        }
                        if let Some(note) = closed {
                            parts.push(note);
                        }
                    }
                    Ok(None) => {
                        if action == SshKeygenAction::Remove {
                            send_msg(tx, "No SSH key to remove.".to_string()).await;
                            return None;
                        }
                        parts.push("No SSH key to remove.".to_string());
                    }
                    Err(e) => {
                        let word = if action == SshKeygenAction::Remove { "remove" } else { "rotate" };
                        send_msg(tx, format!("/ssh-keygen {word}: {e}")).await;
                        return None;
                    }
                }
                if action == SshKeygenAction::Remove {
                    parts.push("The ssh tools have no key until /ssh-keygen generates one.".to_string());
                    send_msg(tx, parts.join("\n\n")).await;
                    return None;
                }
            }
            match generate_ssh_key(db).await {
                Ok(pubkey) => {
                    let (head, tail) = if action == SshKeygenAction::Rotate {
                        ("New SSH key generated. Public key:", ", replacing the old line")
                    } else {
                        ("SSH key generated. Public key:", "")
                    };
                    parts.push(format!(
                        "{head}\n\n{pubkey}\n\nAdd this to ~/.ssh/authorized_keys on your target hosts{tail}."
                    ));
                }
                Err(e) => parts.push(e),
            }
            send_msg(tx, parts.join("\n\n")).await;
        }
        "/ssh-copy-id" => {
            if args.is_empty() {
                send_msg(tx, "Usage: /ssh-copy-id <user@host>\nCopies the SSH public key to a remote host (a private address or loopback). It can answer no password prompt: on a host that asks for one, add the key /ssh-keygen shows to ~/.ssh/authorized_keys by hand.".to_string()).await;
                return None;
            }

            let pub_path = "/embra/workspace/.ssh/id_ed25519.pub";
            if !std::path::Path::new(pub_path).exists() {
                send_msg(tx, "No SSH key found. Run /ssh-keygen first.".to_string()).await;
                return None;
            }

            let target = args.trim();
            let host = target.rsplit('@').next().unwrap_or(target);
            if !tools::security::is_private_address(host) {
                send_msg(tx, tools::security::not_private_denial(host, "/ssh-copy-id")).await;
                return None;
            }

            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                crate::tools::subprocess("ssh-copy-id")
                    .args([
                        "-i", pub_path,
                        "-o", "StrictHostKeyChecking=accept-new",
                        "-o", "UserKnownHostsFile=/embra/workspace/.ssh/known_hosts",
                        target,
                    ])
                    .output(),
            ).await {
                Ok(Ok(out)) if out.status.success() => {
                    send_msg(tx, format!("SSH public key copied to {}.", target)).await;
                }
                Ok(Ok(out)) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    send_msg(tx, format!(
                        "ssh-copy-id failed (password auth may be required or key already present):\n{}",
                        stderr.trim()
                    )).await;
                }
                Ok(Err(e)) => {
                    send_msg(tx, format!("Failed to run ssh-copy-id: {}", e)).await;
                }
                Err(_) => {
                    send_msg(tx, "ssh-copy-id timed out after 30 seconds.".to_string()).await;
                }
            }
        }
        "/git-setup" => {
            if args.is_empty() {
                match crate::tools::engineering::git::identity().await {
                    Ok((name, email)) => {
                        let shown = |v: String| if v.is_empty() { "(not set)".to_string() } else { v };
                        send_msg(tx, format!(
                            "Git config:\n  user.name:  {}\n  user.email: {}\n\nUsage: /git-setup <name> | <email>",
                            shown(name),
                            shown(email),
                        )).await;
                    }
                    Err(e) => send_msg(tx, format!("Git config could not be read: {e}")).await,
                }
            } else {
                let parts: Vec<&str> = args.splitn(2, " | ").collect();
                if parts.len() < 2 {
                    send_msg(tx, "Usage: /git-setup <name> | <email>".to_string()).await;
                    return None;
                }
                let name = parts[0].trim();
                let email = parts[1].trim();
                // The result is reported as it is: a failed write is said,
                // never "updated" (William's live check of 2026-10-23 found
                // no trace of the command either; the change is logged).
                match crate::tools::engineering::git::set_identity(name, email).await {
                    Ok(()) => {
                        info!("git identity set by the operator: user.name='{name}', user.email='{email}'");
                        send_msg(tx, format!("Git config updated: user.name='{}', user.email='{}'", name, email)).await;
                    }
                    Err(e) => {
                        warn!("git identity not written: {e}");
                        send_msg(tx, format!("Git config not updated: {e}")).await;
                    }
                }
            }
        }
        _ => {
            send_msg(tx, format!("Unknown command: {}. Type /help for available commands.", super::said_back(command))).await;
        }
    }
    None
}

/// What is said of a token with something behind it.
pub(crate) const NOT_ONE_WORD: &str = "a token has no blank and no line break in it, and what was sent has. Send the command with the token alone.";

/// Whether `token` is one word. A paste can bring more than the token (a
/// password manager's whole entry, a request on the next line): stored as it
/// came, it would take the place of a token that works.
pub(crate) fn one_word(token: &str) -> bool {
    !token.contains(|c: char| c.is_whitespace() || c.is_control())
}

/// The record that `/sessions delete` and `/sessions restore` go by, or what
/// the operator is told instead: `gone` ends the sentence of a session that
/// is not there, and a look that failed is no absence.
async fn record_to_change(store: &crate::sessions::SessionStore, name: &str, gone: &str) -> Result<crate::sessions::SessionMeta, String> {
    let unseen = |e: anyhow::Error| format!("Could not check session '{name}': {e}. Nothing was changed; try again.");
    if !store.session_exists(name).await.map_err(unseen)? {
        return Err(format!("Session '{name}' does not exist{gone}"));
    }
    store.get_meta(name).await.map_err(unseen)?.ok_or_else(|| format!("The record of session '{name}' cannot be read. Nothing was changed."))
}

/// `/iter-cap [<N> | reset]` — show, set, or reset the per-turn tool
/// iteration cap. Persisted via `SystemConfig.max_tool_iterations`;
/// the loop driver reads `loaded_config.max_tool_iterations` fresh
/// each turn so changes take effect on the next user message
/// (Embra_Debug #80 follow-up).
pub(super) async fn handle_iter_cap_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    let send_msg = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content,
                            msg_type: kind as i32,
                        },
                    )),
                }))
                .await;
        }
    };

    let cfg = match config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            send_msg(
                format!("/iter-cap: failed to load config: {e}"),
                SystemMessageType::Error,
            )
            .await;
            return;
        }
    };

    let trimmed = args.trim();

    // No args → status
    if trimmed.is_empty() {
        let current = cfg
            .max_tool_iterations
            .unwrap_or(DEFAULT_MAX_TOOL_ITERATIONS);
        let suffix = if cfg.max_tool_iterations.is_some() {
            "set"
        } else {
            "default"
        };
        send_msg(
            format!(
                "Tool iteration cap: {current} ({suffix}). Default {DEFAULT_MAX_TOOL_ITERATIONS}. \
                 Use `/iter-cap <N>` (1..=1000) to change, `/iter-cap reset` to restore default."
            ),
            SystemMessageType::Info,
        )
        .await;
        return;
    }

    // Reset / default → clear the override
    if trimmed.eq_ignore_ascii_case("reset") || trimmed.eq_ignore_ascii_case("default") {
        if let Err(e) = config::update(db, |cfg| cfg.max_tool_iterations = None).await {
            send_msg(format!("/iter-cap: {e}"), SystemMessageType::Error).await;
            return;
        }
        send_msg(
            format!(
                "Tool iteration cap reset to default ({DEFAULT_MAX_TOOL_ITERATIONS}). \
                 Takes effect on the next user message."
            ),
            SystemMessageType::Info,
        )
        .await;
        return;
    }

    // Numeric set
    match parse_iter_cap_value(trimmed) {
        Ok(n) => {
            if let Err(e) = config::update(db, |cfg| cfg.max_tool_iterations = Some(n)).await {
                send_msg(format!("/iter-cap: {e}"), SystemMessageType::Error).await;
                return;
            }
            send_msg(
                format!(
                    "Tool iteration cap set to {n}. Takes effect on the next user message."
                ),
                SystemMessageType::Info,
            )
            .await;
        }
        Err(msg) => {
            let current = cfg
                .max_tool_iterations
                .unwrap_or(DEFAULT_MAX_TOOL_ITERATIONS);
            send_msg(
                format!(
                    "/iter-cap: {msg}. Usage: `/iter-cap [<N> | reset]` (current: {current})."
                ),
                SystemMessageType::Error,
            )
            .await;
        }
    }
}

/// What `/model-wait` was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ModelWaitAction {
    Show,
    Set(u64),
    Reset,
}

/// `/model-wait`'s argument as an action, or the sentence that says why
/// not. A wait is whole minutes, 1 or more: 0 would end every request
/// before the server could answer. There is no upper end; the operator
/// knows the machine the model runs on.
pub(super) fn parse_model_wait(args: &str) -> Result<ModelWaitAction, String> {
    let arg = args.trim();
    if arg.is_empty() {
        return Ok(ModelWaitAction::Show);
    }
    if arg.eq_ignore_ascii_case("reset") || arg.eq_ignore_ascii_case("default") {
        return Ok(ModelWaitAction::Reset);
    }
    match arg.parse::<u64>() {
        Ok(0) => Err("0 minutes would end every request before the server can answer. Give 1 or more.".to_string()),
        Ok(minutes) => Ok(ModelWaitAction::Set(minutes)),
        Err(_) => {
            let shown: String = arg.chars().take(40).collect();
            Err(format!("'{shown}' is not a whole number of minutes. Give a number, or reset."))
        }
    }
}

/// The wait in force, as the operator reads it.
pub(super) fn model_wait_words(presets: &config::OpenAiCompatConfig) -> String {
    let minutes = presets.model_wait().as_secs() / 60;
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    if presets.model_wait_minutes.is_some_and(|set| set > 0) {
        format!("{minutes} {unit}")
    } else {
        format!("{minutes} {unit} (the default)")
    }
}

/// What `/model-wait` does to the stored presets and says: the change, if
/// any, is made in `presets`; `true` when there is one to save. The wait is
/// the presets' (Ollama, LM Studio, a native model); on Anthropic or Gemini
/// the reply says so and the value is kept for a later switch.
pub(super) fn apply_model_wait(
    action: ModelWaitAction,
    presets: &mut config::OpenAiCompatConfig,
    active: ProviderKind,
) -> (bool, String) {
    let scope = match active.wire() {
        crate::provider::Wire::OpenAiCompat(_) => String::new(),
        crate::provider::Wire::Anthropic | crate::provider::Wire::Gemini | crate::provider::Wire::OpenAi => format!(
            " It applies to Ollama, LM Studio and a native model; the active provider is {}, whose waits are fixed.",
            active.label()
        ),
    };
    match action {
        ModelWaitAction::Show => (
            false,
            format!(
                "Model wait: {}. embraOS waits that long while Ollama, LM Studio or a native model sends nothing: before an answer begins, and again between the pieces of it. Esc ends a wait. /model-wait <minutes> sets it; /model-wait reset goes back to the default.{scope}",
                model_wait_words(presets)
            ),
        ),
        ModelWaitAction::Set(minutes) => {
            presets.model_wait_minutes = Some(minutes);
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            (true, format!("Model wait set to {minutes} {unit}. It applies from the next message.{scope}"))
        }
        ModelWaitAction::Reset => {
            presets.model_wait_minutes = None;
            (
                true,
                format!(
                    "Model wait back to the default, {} minutes. It applies from the next message.{scope}",
                    crate::provider::openai_compat::DEFAULT_MODEL_WAIT_MINUTES
                ),
            )
        }
    }
}

/// `/model-wait [<minutes>|reset]`: show or set how long a call waits while
/// a local model server sends nothing (`OpenAiCompatConfig::model_wait`).
/// The provider is built from the configuration at each turn, so a change
/// applies from the next message.
pub(super) async fn handle_model_wait_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    let action = match parse_model_wait(args) {
        Ok(action) => action,
        Err(why) => {
            send_system(tx, format!("/model-wait: {why} Nothing was changed."), SystemMessageType::Error).await;
            return;
        }
    };
    let stored = config::update(db, |cfg| {
        let active = ProviderKind::from_str(&cfg.api_provider).unwrap_or(ProviderKind::Anthropic);
        apply_model_wait(action, &mut cfg.openai_compat, active)
    })
    .await;
    match stored {
        Ok((_, (_, said))) => send_system(tx, said, SystemMessageType::Info).await,
        Err(e) => send_system(tx, format!("/model-wait: {e}"), SystemMessageType::Error).await,
    }
}

/// `/show-reasoning [on|off]` — show, set, or reset whether reasoning
/// streams to the expression panel. Persisted via
/// `SystemConfig.show_reasoning`; the loop driver reads it fresh each
/// turn through `LlmRequestOptions.include_reasoning`, so changes
/// take effect on the next user message. Default-on with opt-out:
/// unset (`None`) and `Some(true)` both mean *show*; `Some(false)`
/// suppresses panel reasoning and strips the request-body opt-ins so
/// providers don't spend tokens on summaries.
pub(super) async fn handle_show_reasoning_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    let send_msg = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content,
                            msg_type: kind as i32,
                        },
                    )),
                }))
                .await;
        }
    };

    let cfg = match config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            send_msg(
                format!("/show-reasoning: failed to load config: {e}"),
                SystemMessageType::Error,
            )
            .await;
            return;
        }
    };

    let trimmed = args.trim();

    if trimmed.is_empty() {
        let on = cfg.show_reasoning();
        let suffix = match cfg.show_reasoning {
            Some(true) => "set on",
            Some(false) => "set off",
            None => "default on",
        };
        send_msg(
            format!(
                "Live reasoning to expression panel: {} ({}). \
                 Use `/show-reasoning on` or `/show-reasoning off` to change. \
                 When off, the model still reasons at its effort and none of it is shown.",
                if on { "on" } else { "off" },
                suffix,
            ),
            SystemMessageType::Info,
        )
        .await;
        return;
    }

    let new_value = match trimmed.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        "reset" | "default" => None,
        _ => {
            send_msg(
                format!(
                    "/show-reasoning: '{trimmed}' is not a valid value. Use `on`, `off`, or `reset`."
                ),
                SystemMessageType::Error,
            )
            .await;
            return;
        }
    };

    if let Err(e) = config::update(db, |cfg| cfg.show_reasoning = new_value).await {
        send_msg(format!("/show-reasoning: {e}"), SystemMessageType::Error).await;
        return;
    }

    let label = match new_value {
        Some(true) => "on (explicit)",
        Some(false) => "off",
        None => "default (on)",
    };
    send_msg(
        format!(
            "Live reasoning panel set to {label}. Takes effect on the next user message."
        ),
        SystemMessageType::Info,
    )
    .await;
}

/// Parse a positive integer in the inclusive range 1..=1000. Pure
/// free-fn so the parser can be unit-tested without spinning up a
/// gRPC channel.
pub(super) fn parse_iter_cap_value(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("'{s}' is not a positive integer"))?;
    if !(1..=1000).contains(&n) {
        return Err(format!("value {n} out of range (expected 1..=1000)"));
    }
    Ok(n)
}

/// `/ssh-keygen`'s generation: the ed25519 pair at `SSH_KEY_PATH`, its
/// directory created `0700`, the comment the instance's name
/// (`security::ssh_key_comment`; the default when the configuration cannot
/// be read, so a label never holds up the key). Returns the public key
/// line.
pub(super) async fn generate_ssh_key(db: &Arc<WardsonDbClient>) -> Result<String, String> {
    use crate::tools::security::{ssh_key_comment, SSH_KEY_PATH};
    let pub_path = format!("{SSH_KEY_PATH}.pub");
    let ssh_dir = std::path::Path::new(SSH_KEY_PATH)
        .parent()
        .ok_or_else(|| "the key path has no directory".to_string())?;
    std::fs::create_dir_all(ssh_dir)
        .map_err(|e| format!("could not create {}: {e}", ssh_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(ssh_dir, std::fs::Permissions::from_mode(0o700));
    }
    let comment = match config::load_config(db).await {
        Ok(cfg) => ssh_key_comment(&cfg.name),
        Err(_) => ssh_key_comment(""),
    };
    let out = crate::tools::subprocess("ssh-keygen")
        .args(["-t", "ed25519", "-f", SSH_KEY_PATH, "-N", "", "-C", &comment])
        .output()
        .await
        .map_err(|e| format!("Failed to run ssh-keygen: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    std::fs::read_to_string(&pub_path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("Key generated but could not read public key: {e}"))
}

/// `/local-ai-gateway`: show the provider gateway, store a URL and turn it on, turn
/// it on or off, or forget it (`provider::gateway::parse_action` and
/// `apply`). Before a URL is stored or turned on, the listener behind it
/// identifies itself (`gateway::identify`: the `x-local-ai-gateway` header
/// on `GET {url}/v1/models`); a listener that does not, or does not answer,
/// is refused and nothing is saved. A change is saved and followed by a
/// health probe through the new route. It takes effect on the next message,
/// because the provider is rebuilt from the configuration at every turn
/// start; a turn in flight keeps the route it was built with, so the probe
/// that runs now may disagree with that one turn.
pub(super) async fn handle_gateway_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    use crate::provider::gateway::{self, GatewayAction};
    let send_msg = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content,
                            msg_type: kind as i32,
                        },
                    )),
                }))
                .await;
        }
    };

    let action = match gateway::parse_action(args) {
        Ok(action) => action,
        Err(msg) => {
            send_msg(msg, SystemMessageType::Error).await;
            return;
        }
    };
    let cfg = match config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            send_msg(format!("/local-ai-gateway: failed to load config: {e}"), SystemMessageType::Error)
                .await;
            return;
        }
    };
    let asked = gateway::url_to_identify(&cfg, &action);
    let version = match &asked {
        Some(url) => match gateway::identify(url).await {
            Ok(version) => Some(version),
            Err(reason) => {
                send_msg(gateway::refusal(&reason), SystemMessageType::Error).await;
                return;
            }
        },
        None => None,
    };
    // Asking the listener took its time: the change is made in what is
    // stored now, and `on` turns on the gateway that was asked, no other.
    let applied = config::update(db, |cfg| {
        if gateway::url_to_identify(cfg, &action) != asked {
            return Err("/local-ai-gateway: Another gateway was stored while this one was asked. Nothing was turned on; /local-ai-gateway on asks the one that is stored now.".to_string());
        }
        gateway::apply(cfg, &action, version.as_deref())
    })
    .await;
    let message = match applied {
        Ok((_, Ok(message))) => message,
        Ok((_, Err(msg))) => return send_msg(msg, SystemMessageType::Error).await,
        Err(e) => return send_msg(format!("/local-ai-gateway: {e}"), SystemMessageType::Error).await,
    };
    if action != GatewayAction::Show {
        crate::provider::health::request_probe();
    }
    send_msg(message, SystemMessageType::Info).await;
}

/// Refresh the status bar after a model switch. Reaching a slash command
/// implies the soul is sealed (Operational) — the learning loop ignores
/// slash commands — so an Operational→Operational ModeChange with the new
/// Brain is correct.
pub(super) async fn send_brain_status(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    cfg: &config::SystemConfig,
    session_mgr: &Arc<RwLock<SessionManager>>,
    brain: &str,
) {
    let session = session_mgr
        .read()
        .await
        .active_session
        .clone()
        .unwrap_or_else(|| "<none>".to_string());
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::ModeChange(
                ModeTransition {
                    from_mode: OperatingMode::Operational as i32,
                    to_mode: OperatingMode::Operational as i32,
                    message: operational_status_line(&cfg.name, &session, &cfg.timezone, brain),
                },
            )),
        }))
        .await;
}

/// `/download <path>` — offer a workspace file to the operator's browser:
/// the same jail as `file_offer`, a `File` frame (`origin: offered`) and
/// an Info note. The web console renders the card with its download link,
/// the terminal a file line. No session and no seal are involved.
pub(super) async fn handle_download_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage { content, msg_type: kind as i32 }
                )),
            })).await;
        }
    };
    let path = args.trim();
    if path.is_empty() || path == "help" {
        send(
            "Usage: /download <path> — a workspace file, absolute under /embra/workspace or relative to it (regular files up to 12 MiB).".to_string(),
            SystemMessageType::Info,
        )
        .await;
        return;
    }
    match media::offer::resolve_offer(path).await {
        Ok(f) => {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::File(
                    media::offer::file_ref_frame(&f, false, "", ""),
                )),
            })).await;
            info!(target: "media", path = %f.shown.display(), bytes = f.bytes, "file offered via /download");
            send(
                format!("Offered {} ({} KB) for download: {}", f.name, f.bytes / 1024, f.shown.display()),
                SystemMessageType::Info,
            )
            .await;
        }
        Err(e) => {
            send(format!("download failed: {}", e), SystemMessageType::Error).await;
        }
    }
}

/// What `/attach` answers when it staged a file: its name and size, and
/// what it is: a document as its reader says it (`caption`, "PDF, 34
/// pages"), a text file by its media type.
fn attached_line(upload: &media::text::TextUpload, caption: &str, staged: usize) -> String {
    let kind = if caption.is_empty() { upload.media_type.as_str() } else { caption };
    format!(
        "Attached {} ({} KB, {}) — {} attachment(s) will be sent with your next message. /attach list · /attach clear",
        upload.name,
        upload.bytes / 1024,
        kind,
        staged
    )
}

/// `/attach <id|path>` — stage an image, a document or a text file for the
/// session's next message;
/// `/attach` / `/attach list` — show the staging + store usage;
/// `/attach clear` — drop the staging. Refused pre-seal (learning mode
/// dispatches no tools and runs its own loop). Uploaded ids come from
/// PutMedia (embra-web's PUT /api/media); paths import through the store
/// (`file_read`'s read jail, then normalize + copy into MEDIA).
pub(super) async fn handle_attach_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    session_mgr: &Arc<RwLock<SessionManager>>,
) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage { content, msg_type: kind as i32 }
                )),
            })).await;
        }
    };
    if !matches!(learning::is_soul_sealed(db).await, Ok(true)) {
        send(
            "Attachments are available once Learning Mode completes (the soul is not sealed yet).".to_string(),
            SystemMessageType::Warning,
        )
        .await;
        return;
    }
    let session = match session_mgr.read().await.active_session.clone() {
        Some(s) => s,
        None => {
            send("No active session — /new <name> or /switch <name> first.".to_string(), SystemMessageType::Error).await;
            return;
        }
    };
    let store = media::MediaStore::default_store();
    let trimmed = args.trim();
    match trimmed {
        "" | "list" => {
            let mgr = session_mgr.read().await;
            let staged = mgr.staged_media(&session);
            let staged_files = mgr.staged_files(&session);
            let (files, bytes) = store.usage().await.unwrap_or((0, 0));
            let mut out = if staged.is_empty() && staged_files.is_empty() {
                format!("No attachments staged for session '{}'.", session)
            } else {
                let mut lines = vec![format!(
                    "{} attachment(s) staged for session '{}' (sent with your next message):",
                    staged.len() + staged_files.len(),
                    session
                )];
                for m in staged {
                    lines.push(format!("  {}  {} ({}×{}, {} KB)", m.id, m.name, m.width, m.height, m.byte_size / 1024));
                }
                for u in staged_files {
                    lines.push(format!("  {}  ({} KB, {})", u.path.display(), u.bytes / 1024, u.media_type));
                }
                lines.join("\n")
            };
            out.push_str(&format!(
                "\nMEDIA store: {} file(s), {:.1} MB at {}\nUsage: /attach <id|path> · /attach clear",
                files,
                bytes as f64 / 1_048_576.0,
                store.dir().display()
            ));
            send(out, SystemMessageType::Info).await;
        }
        "clear" => {
            let (images, files) = {
                let mut mgr = session_mgr.write().await;
                (mgr.take_staged_media(&session).len(), mgr.take_staged_files(&session).len())
            };
            send(
                format!("Dropped {} staged image(s) and {} file(s) for session '{}'.", images, files, session),
                SystemMessageType::Info,
            )
            .await;
        }
        arg => {
            let is_id = media::store::parse_media_id(arg).is_ok();
            // A path that does not start like an image is a document (its
            // reader probes it) or a text file: staged by its path, read
            // again when the turn is sent. The path may lie outside the
            // workspace; both reads go through `file_read`'s read jail, as an
            // image's does.
            if !is_id {
                let resolved = media::store::resolve_read_path(arg);
                if !media::text::looks_like_an_image(&resolved).await {
                    match media::text::read_attached_described(&resolved).await {
                        Ok((upload, _, caption)) => {
                            let (count, images) = {
                                let mut mgr = session_mgr.write().await;
                                let n = mgr.stage_file(&session, upload.clone());
                                (n, mgr.staged_media(&session).len())
                            };
                            let _ = tx.send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::File(
                                    media::text::file_ref_frame(&upload, "attached", false, "", &caption),
                                )),
                            })).await;
                            info!(target: "media", session = %session, path = %upload.path.display(), staged = count, "file staged via /attach");
                            send(attached_line(&upload, &caption, count + images), SystemMessageType::Info).await;
                        }
                        Err(e) => {
                            send(format!("attach failed: {}", e), SystemMessageType::Error).await;
                        }
                    }
                    return;
                }
            }
            let result = if is_id {
                store.staged_in(arg, &session).await
            } else {
                store.import_path(arg, &session).await
            };
            match result {
                Ok(meta) => {
                    let count = session_mgr.write().await.stage_media(&session, meta.clone());
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Media(
                            media::media_ref_frame(&meta, store.dir(), false, "", ""),
                        )),
                    })).await;
                    let mut note = format!(
                        "Attached {} ({}×{}, {} KB) — {} image(s) will be sent with your next message. /attach list · /attach clear",
                        meta.name,
                        meta.width,
                        meta.height,
                        meta.byte_size / 1024,
                        count
                    );
                    if let Ok(cfg) = config::load_config(db).await {
                        note.push_str(&image_note(&cfg, &crate::native_model::Env::in_force()));
                    }
                    info!(target: "media", session = %session, id = %meta.id, staged = count, "media staged via /attach");
                    send(note, SystemMessageType::Info).await;
                }
                Err(e) => {
                    send(format!("attach failed: {}", e), SystemMessageType::Error).await;
                }
            }
        }
    }
}

/// What an attached image's note adds, by the active provider: on a server
/// preset the loaded model decides whether it reads images, and a native
/// model (experimental) reads them through its image file, when that file
/// is on the machine and checked: embrad starts the model server with it.
/// Without the file the image is not sent, and the note says how the file
/// is got.
pub(super) fn image_note(cfg: &config::SystemConfig, env: &crate::native_model::Env) -> String {
    use crate::provider::openai_compat::OpenAiCompatPreset;
    use embra_boot::native_model::{self as contract, Installed, Part};
    let provider = cfg.api_provider.as_str();
    match ProviderKind::from_str(provider).and_then(OpenAiCompatPreset::of) {
        Some(OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio) => {
            format!("\nNote: the active provider is {provider} — image input works only if the loaded model is vision-capable.")
        }
        Some(OpenAiCompatPreset::Native) => match cfg.openai_compat.chosen_native_model() {
            Some(model) if contract::installed_part(model, Part::Images, &env.models) == Installed::Verified => {
                "\nNote: the active provider is a native model (experimental), which reads the image through its image file, as about a thousand tokens.".to_string()
            }
            Some(model) => format!(
                "\nNote: the active provider is a native model (experimental) that stands without its image file and reads text alone — the image is not sent; the model is told that one was attached. /native install {} brings the file.",
                model.id
            ),
            None => "\nNote: the active provider is a native model (experimental), and none is chosen: /native use <model> loads one.".to_string(),
        },
        None => String::new(),
    }
}

/// `/embeddings` — the local semantic-similarity layer (KG-02). Status (no
/// args), `on`, `off`, `backfill [--force]`. Modeled on
/// `/image-provider` (config load → validate → save) with no key subcommand:
/// inference is in-OS, so there is no secret to hold.
pub(super) async fn handle_embeddings_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage { content, msg_type: kind as i32 },
                    )),
                }))
                .await;
        }
    };

    let cfg = match config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            send(format!("Failed to load config: {}", e), SystemMessageType::Error).await;
            return;
        }
    };

    let usage = "Usage: /embeddings | /embeddings on | /embeddings off | /embeddings backfill [--force]";
    let parts: Vec<&str> = args.split_whitespace().collect();

    match parts.as_slice() {
        [] => {
            let enabled = crate::embedding::embedding_enabled(&cfg);
            let model = crate::embedding::model_id(&cfg);
            let mut out = String::from("Embeddings (local semantic similarity)\n");
            out.push_str(&format!("  enabled:  {}\n", if enabled { "yes" } else { "no" }));
            out.push_str(&format!("  model:    {}\n", model));
            match crate::embedding::resolve_model_dir(&cfg) {
                Some((dir, source)) => {
                    out.push_str(&format!("  model at: {} ({})\n", dir.display(), source))
                }
                None => out.push_str("  model at: NOT FOUND — retrieval is lexical-only\n"),
            }
            if enabled {
                if let Some(provider) = crate::embedding::provider(&cfg).await {
                    // `stats` brings the index current first, so a fresh boot
                    // that has not yet run a retrieval never misreports an
                    // empty in-memory index as a lost backfill.
                    let (vectors, m) = crate::embedding::cache::stats(db, provider.as_ref()).await;
                    // The loaded provider's id, not the config field: they can only
                    // drift if config changes after load, and then the index is the truth.
                    let survey = crate::embedding::backfill::survey(db, provider.model_id()).await;
                    let nodes = match &survey {
                        Ok(cov) => format!("{}/{} embedded", cov.embedded(), cov.total()),
                        Err(why) => format!("unknown ({why})"),
                    };
                    let cov = survey.unwrap_or_default();
                    out.push_str(&format!(
                        "  loaded:   yes ({} dims)\n  index:    {} vectors in memory{}\n  nodes:    {nodes}",
                        crate::embedding::EMBEDDING_DIM,
                        vectors,
                        if m.is_empty() { String::new() } else { format!(" [{m}]") },
                    ));
                    let per: Vec<String> = cov
                        .per_collection
                        .iter()
                        .map(|(c, e, t)| format!("{c} {e}/{t}"))
                        .collect();
                    if !per.is_empty() {
                        out.push_str(&format!(" — {}", per.join(", ")));
                    }
                    let needed = cov.needed();
                    if needed > 0 {
                        out.push_str(&format!(
                            "\n  {} node(s) need embedding — run /embeddings backfill",
                            needed
                        ));
                    }
                } else {
                    out.push_str("  loaded:   no — retrieval is lexical-only");
                }
            }
            // Failures never fail a write and were WARN lines only; this is
            // where a broken model or missing weights shows (Embra#16).
            let failures = crate::embedding::cache::failures().await;
            out.push_str(&format!(
                "\n  failures: {} write, {} query since boot",
                failures.write, failures.query
            ));
            if let Some(last) = failures.last {
                out.push_str(&format!(" — last {} at {}: {}", last.subject, last.at, last.reason));
            }
            send(out, SystemMessageType::Info).await;
        }
        ["on"] | ["off"] => {
            let on = parts[0] == "on";
            match config::update(db, |cfg| cfg.embedding_enabled = Some(on)).await {
                Ok(_) => {
                    send(
                        format!(
                            "Embeddings {}.{}",
                            if on { "enabled" } else { "disabled" },
                            if on { " Takes effect on the next message." } else { "" }
                        ),
                        SystemMessageType::Info,
                    )
                    .await
                }
                Err(e) => send(format!("/embeddings: {e}"), SystemMessageType::Error).await,
            }
        }
        ["backfill"] | ["backfill", "--force"] => {
            let force = parts.len() == 2;
            if !crate::embedding::embedding_enabled(&cfg) {
                send(
                    "Embeddings are disabled — run /embeddings on first.".to_string(),
                    SystemMessageType::Error,
                )
                .await;
                return;
            }
            let Some(provider) = crate::embedding::provider(&cfg).await else {
                send("No embedding model available — see /embeddings".to_string(), SystemMessageType::Error).await;
                return;
            };
            let model = provider.model_id().to_string();
            let cov = match crate::embedding::backfill::survey(db, &model).await {
                Ok(cov) => cov,
                Err(why) => {
                    send(format!("The backfill did not start: {why}"), SystemMessageType::Error).await;
                    return;
                }
            };
            let total = cov.total();
            let needed = if force { total } else { cov.needed() };
            if needed == 0 {
                send(
                    format!("Nothing to do — all {total} node(s) are embedded with {model}."),
                    SystemMessageType::Info,
                )
                .await;
                return;
            }
            send(
                format!(
                    "Backfilling {needed} of {total} node(s) with {model}. This runs locally and \
                     takes roughly {} — the session is busy until it finishes.",
                    humanize_secs((needed as f64 * 0.055) as u64)
                ),
                SystemMessageType::Info,
            )
            .await;
            let started = std::time::Instant::now();
            let report = crate::embedding::backfill::run(db, &cfg, force, |line| {
                let tx = tx.clone();
                async move {
                    let _ = tx
                        .send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(
                                SystemMessage {
                                    content: line,
                                    msg_type: SystemMessageType::Info as i32,
                                },
                            )),
                        }))
                        .await;
                }
            })
            .await;
            match report {
                Ok(r) => {
                    let mut out = format!(
                        "Backfill complete in {}: {} embedded",
                        humanize_secs(started.elapsed().as_secs()),
                        r.embedded
                    );
                    if r.already_current > 0 {
                        out.push_str(&format!(", {} already current", r.already_current));
                    }
                    if r.skipped_empty > 0 {
                        out.push_str(&format!(", {} skipped (no text)", r.skipped_empty));
                    }
                    if r.failed > 0 {
                        out.push_str(&format!(", {} FAILED (see system_logs)", r.failed));
                    }
                    send(
                        out,
                        if r.failed > 0 { SystemMessageType::Warning } else { SystemMessageType::Info },
                    )
                    .await;
                }
                Err(e) => send(format!("Backfill failed: {e}"), SystemMessageType::Error).await,
            }
        }
        _ => send(usage.to_string(), SystemMessageType::Error).await,
    }
}

/// Rough human duration for operator-facing estimates.
pub(super) fn humanize_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// `/image-provider` — the image_generate backend. Status (no args),
/// `gemini` or `higgsfield`, `model <id>`, `key [<token>|remove]`, `clear`.
/// Modeled on `/effort` (config load → validate → save) and `/guardian key
/// brave` (STATE-only secret via `write_credential_state`, never echoed).
/// What it does is decided by `image_provider_step`, apart from the
/// database and the key files.
pub(super) async fn handle_image_provider_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    use crate::provider::image::{resolve_image_key, ImageProviderKind};
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage { content, msg_type: kind as i32 },
                    )),
                }))
                .await;
        }
    };
    let decided = config::update(db, |cfg| {
        let sources: Vec<(ImageProviderKind, Option<&'static str>)> =
            ImageProviderKind::ALL.iter().map(|kind| (*kind, resolve_image_key(cfg, *kind).map(|(_, source)| source))).collect();
        let source = |kind: ImageProviderKind| sources.iter().find(|(k, _)| *k == kind).and_then(|(_, s)| *s);
        let stored = |kind: ImageProviderKind| {
            std::fs::read_to_string(kind.key_path()).map(|s| !s.trim().is_empty()).unwrap_or(false)
        };
        image_provider_step(cfg, args, &ImageKeyFacts { source: &source, stored: &stored })
    })
    .await;
    let step = match decided {
        Ok((_, step)) => step,
        Err(e) => return send(format!("/image-provider: {e}"), SystemMessageType::Error).await,
    };
    match step {
        ImageProviderStep::Say { text, error } => {
            send(text, if error { SystemMessageType::Error } else { SystemMessageType::Info }).await
        }
        ImageProviderStep::Save { text } => send(text, SystemMessageType::Info).await,
        ImageProviderStep::WriteKey { kind, key } => match config::write_credential_state(kind.key_path(), &key) {
            Ok(()) => {
                info!(target: "media", provider = kind.as_str(), "image-generation key saved to STATE");
                send(
                    format!("{}'s image-generation key saved (STATE, 0600). It is never echoed; image_generate uses it on its next call.", kind.label()),
                    SystemMessageType::Info,
                )
                .await
            }
            Err(e) => send(format!("/image-provider: failed to save the key: {e}"), SystemMessageType::Error).await,
        },
        ImageProviderStep::RemoveKey { kind } => match std::fs::remove_file(kind.key_path()) {
            Ok(()) => send(format!("{}'s image-generation key removed.", kind.label()), SystemMessageType::Info).await,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                send(format!("No image-generation key of {} was set.", kind.label()), SystemMessageType::Info).await
            }
            Err(e) => send(format!("/image-provider: failed to remove the key: {e}"), SystemMessageType::Error).await,
        },
    }
}

/// Why a git host's token was not stored.
fn token_not_stored(why: config::UpdateError) -> String {
    match why {
        config::UpdateError::Read(_) => "No system config found. Run config wizard first.".to_string(),
        config::UpdateError::Write(e) => format!("Failed to save token: {e}"),
    }
}

/// What `image_provider_step` reads of the keys, given by the caller.
pub(super) struct ImageKeyFacts<'a> {
    /// Where the provider's key would come from now: `env`, `state`,
    /// `gemini-llm-key`, or nowhere.
    pub(super) source: &'a dyn Fn(crate::provider::image::ImageProviderKind) -> Option<&'static str>,
    /// Whether the provider's STATE file holds a key.
    pub(super) stored: &'a dyn Fn(crate::provider::image::ImageProviderKind) -> bool,
}

/// What `/image-provider <args>` comes to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImageProviderStep {
    /// An answer; nothing is stored.
    Say { text: String, error: bool },
    /// The configuration was changed in place: once it is stored, say this.
    Save { text: String },
    /// Store this key in the provider's STATE file.
    WriteKey { kind: crate::provider::image::ImageProviderKind, key: String },
    /// Remove the provider's STATE file.
    RemoveKey { kind: crate::provider::image::ImageProviderKind },
}

const IMAGE_PROVIDER_USAGE: &str = "Usage: /image-provider | /image-provider gemini|higgsfield | /image-provider model <id> | /image-provider key <token> | /image-provider key remove | /image-provider clear";

/// `/image-provider`'s decision on `cfg` (changed in place for a `Save`).
/// A key is never in what it says.
pub(super) fn image_provider_step(cfg: &mut config::SystemConfig, args: &str, keys: &ImageKeyFacts<'_>) -> ImageProviderStep {
    use crate::provider::image::{key_shape_ok, resolve_image_choice, ImageProviderKind};
    let say = |text: String| ImageProviderStep::Say { text, error: false };
    let refuse = |text: String| ImageProviderStep::Say { text, error: true };
    let selected = cfg.image_provider.as_deref().and_then(ImageProviderKind::parse).unwrap_or(ImageProviderKind::Gemini);
    let gateway_on = crate::provider::gateway::in_force(cfg.provider_gateway.as_ref()).is_some();
    // Gemini's image endpoint goes through the gateway as its chat does.
    // Higgsfield's route there came with a later gateway, which is worth
    // its sentence: an older one is sent nothing.
    let direct = |kind: ImageProviderKind| {
        if kind == ImageProviderKind::Higgsfield && gateway_on {
            " Higgsfield is reached through the provider gateway, at its /higgsfield route: a gateway from 0.2.0 on has it, and an older one is sent nothing. The picture itself, and a reference image, go between this machine and the hosts Higgsfield names."
        } else {
            ""
        }
    };
    let key_words = |kind: ImageProviderKind| match (keys.source)(kind) {
        Some("env") => format!("SET ({})", kind.key_env()),
        Some("state") => "SET (dedicated image key on STATE)".to_string(),
        Some("gemini-llm-key") => "SET (falling back to the Gemini LLM key)".to_string(),
        _ => match kind {
            ImageProviderKind::Gemini => "NOT set — /image-provider key <token> (or configure Gemini as the LLM provider)".to_string(),
            ImageProviderKind::Higgsfield => "NOT set — /image-provider key <key id>:<key secret>, a key of Higgsfield's API console at open.higgsfield.ai (an account and balance of its own, apart from a higgsfield.ai plan)".to_string(),
        },
    };
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.as_slice() {
        [] => match resolve_image_choice(cfg) {
            Ok(c) => {
                let lists: Vec<String> = ImageProviderKind::ALL
                    .iter()
                    .map(|kind| format!("{}'s models: {}", kind.label(), kind.models().join(" | ")))
                    .collect();
                say(format!(
                    "Image generation: provider {} ({}), model {}, key {}.{}\n{}\n{IMAGE_PROVIDER_USAGE}",
                    c.kind.as_str(),
                    if cfg.image_provider.is_some() { "explicit" } else { "default" },
                    c.model,
                    key_words(c.kind),
                    direct(c.kind),
                    lists.join("\n")
                ))
            }
            Err(e) => say(format!("Image generation: misconfigured — {e}\n{IMAGE_PROVIDER_USAGE}")),
        },
        [name] if ImageProviderKind::parse(name).is_some() => {
            let kind = ImageProviderKind::parse(name).expect("parsed just now");
            cfg.image_provider = Some(kind.as_str().to_string());
            let cleared = match cfg.image_model.take() {
                Some(model) if !kind.models().contains(&model.as_str()) => {
                    format!(" The model {model} is not one of {}'s and is cleared.", kind.label())
                }
                kept => {
                    cfg.image_model = kept;
                    String::new()
                }
            };
            let model = cfg.image_model.clone().unwrap_or_else(|| kind.default_model().to_string());
            let key = if (keys.source)(kind).is_none() { format!(" Its key: {}.", key_words(kind)) } else { String::new() };
            ImageProviderStep::Save {
                text: format!(
                    "Image provider set to {} (model {model}). image_generate uses it on its next call.{cleared}{key}{}",
                    kind.as_str(),
                    direct(kind)
                ),
            }
        }
        ["model", id] => {
            if !selected.models().contains(id) {
                let other = ImageProviderKind::ALL.iter().find(|kind| kind.models().contains(id));
                return refuse(match other {
                    Some(other) => format!(
                        "{id} is one of {}'s image models, and the provider is {}: /image-provider {} first, then /image-provider model {id}.",
                        other.label(),
                        selected.as_str(),
                        other.as_str()
                    ),
                    None => format!("Unknown image model '{}'. Options: {}", id, selected.models().join(" | ")),
                });
            }
            cfg.image_model = Some((*id).to_string());
            ImageProviderStep::Save { text: format!("Image model set to {id}. Takes effect on the next image_generate call.") }
        }
        ["key"] => say(format!(
            "Dedicated image-generation key of {}: {}. Set with /image-provider key {}; remove with /image-provider key remove.{}",
            selected.label(),
            if (keys.stored)(selected) { "SET" } else { "NOT set" },
            match selected {
                ImageProviderKind::Gemini => "<token>",
                ImageProviderKind::Higgsfield => "<key id>:<key secret>",
            },
            match selected {
                ImageProviderKind::Gemini => " Without it image_generate falls back to the Gemini LLM key when one is configured.",
                ImageProviderKind::Higgsfield => "",
            }
        )),
        ["key", "remove"] => ImageProviderStep::RemoveKey { kind: selected },
        ["key", token] => {
            let token = token.trim();
            if key_shape_ok(selected, token) {
                return ImageProviderStep::WriteKey { kind: selected, key: token.to_string() };
            }
            refuse(match selected {
                ImageProviderKind::Gemini => "That is not a Gemini key: a Gemini API key has no colon, and a key id and a key secret joined by one are Higgsfield's (/image-provider higgsfield first). Nothing was stored.".to_string(),
                ImageProviderKind::Higgsfield => "That is not a Higgsfield key: Higgsfield's is the key id and the key secret of its API console at open.higgsfield.ai, joined by one colon (<key id>:<key secret>). Nothing was stored.".to_string(),
            })
        }
        ["clear"] => {
            cfg.image_provider = None;
            cfg.image_model = None;
            ImageProviderStep::Save {
                text: format!(
                    "Image provider settings cleared (back to the defaults: gemini / {}; the key files are untouched).",
                    ImageProviderKind::Gemini.default_model()
                ),
            }
        }
        _ => refuse(IMAGE_PROVIDER_USAGE.to_string()),
    }
}

/// `/effort [<low|medium|high|xhigh|max> | reset]` — show or set the effort
/// level of the ACTIVE provider. Each provider has its own field
/// (`anthropic_effort`, `gemini_effort`; on the OpenAI-compatible presets one
/// level per model, `openai_compat.ollama_effort_by_model` /
/// `lm_studio_effort_by_model`), and its own wire form: Anthropic sends the
/// level as `output_config.effort`, Gemini clamps it to a `thinkingLevel`,
/// the OpenAI-compatible presets send it verbatim as `reasoning_effort` —
/// the accepted set is the model's, so nothing is clamped there. `reset`
/// clears the active provider's field (the active model's level).
///
/// The loop driver rebuilds the provider from config every turn, so a
/// change takes effect on the next user message. No ModeChange is emitted:
/// the status pill shows the model's display name, which effort does not
/// change.
pub(super) async fn handle_effort_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
) {
    use crate::provider::gemini::{thinking_level_for, THINKING_LEVEL};
    use crate::provider::openai_compat::{
        known_effort_ladder, reasoning_effort_for_model, OpenAiCompatPreset,
    };
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content,
                            msg_type: kind as i32,
                        },
                    )),
                }))
                .await;
        }
    };

    let cfg = match config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            send(
                format!("/effort: failed to load config: {e}"),
                SystemMessageType::Error,
            )
            .await;
            return;
        }
    };

    let kind = ProviderKind::from_str(&cfg.api_provider).unwrap_or(ProviderKind::Anthropic);
    // A native model thinks or it does not: it has no levels, and nothing
    // of the forms below is sent to it (experimental).
    if kind == ProviderKind::Native {
        match config::update(db, |cfg| super::native::apply_native_effort(args, &mut cfg.openai_compat)).await {
            Ok((_, (_, said, how))) => send(said, how).await,
            Err(e) => send(format!("/effort: {e}"), SystemMessageType::Error).await,
        }
        return;
    }
    let label = kind.label();
    let preset = OpenAiCompatPreset::of(kind);
    let local_model: Option<String> = preset.and_then(|p| non_empty(cfg.openai_compat.fields(p).1));
    let trimmed = args.trim();

    // No args → show the ACTIVE provider's posture, its default, and the
    // wire value it maps to.
    if trimmed.is_empty() {
        let msg = match kind {
            ProviderKind::Anthropic => {
                let current = resolve_anthropic_effort(&cfg);
                format!(
                    "Anthropic effort: {current}. Options: low, medium, high, xhigh, max \
                     (default max). Use `/effort high` to switch (takes effect on your \
                     next message); `/effort reset` restores the default."
                )
            }
            ProviderKind::OpenAi => {
                let current = resolve_provider_effort(kind, &cfg)
                    .unwrap_or_else(|| crate::provider::openai::DEFAULT_EFFORT.to_string());
                format!(
                    "OpenAI effort: {current} — sent as reasoning.effort={current}. Options: low, \
                     medium, high, xhigh, max (default max, the top of the model's levels). Use \
                     `/effort high` to switch (takes effect on your next message); `/effort reset` \
                     restores the default."
                )
            }
            ProviderKind::Gemini => {
                let level = resolve_provider_effort(kind, &cfg);
                let wire = level
                    .as_deref()
                    .map(thinking_level_for)
                    .unwrap_or(THINKING_LEVEL);
                let shown = level
                    .clone()
                    .unwrap_or_else(|| format!("not set (default {THINKING_LEVEL})"));
                format!(
                    "Gemini effort: {shown} — sent as thinkingLevel={wire}. Options: low, \
                     medium, high, xhigh, max (xhigh and max send high, Gemini's \
                     ceiling). `/effort <level>` takes effect on your next message; \
                     `/effort reset` restores the default."
                )
            }
            ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => {
                // The level is the active model's: each model keeps its own.
                let level = resolve_provider_effort(kind, &cfg);
                let sent = match (&level, &local_model) {
                    (Some(l), _) => format!("sent as reasoning_effort={l}"),
                    (None, Some(m)) => automatic_effort_phrase(m),
                    (None, None) => "no model configured".to_string(),
                };
                let hint = local_model
                    .as_deref()
                    .and_then(|m| known_effort_ladder(m).map(|l| (m, l)))
                    .map(|(m, l)| format!(" {m} documents: {}.", l.join(", ")))
                    .unwrap_or_default();
                let shown = level.clone().unwrap_or_else(|| "not set".to_string());
                let whose = local_model.as_deref().map(|m| format!(" for {m}")).unwrap_or_default();
                format!(
                    "{label} effort{whose}: {shown} — {sent}.{hint} Options: low, medium, high, \
                     xhigh, max — sent verbatim; the server validates. `/effort <level>` \
                     sets this model's level and takes effect on your next message; \
                     `/effort reset` clears it."
                )
            }
        };
        send(msg, SystemMessageType::Info).await;
        return;
    }

    // The model whose level it is, as the configuration names it then.
    let set = |cfg: &mut config::SystemConfig, level: Option<&str>| {
        set_effort_field(cfg, kind, level.map(str::to_string));
        preset.and_then(|p| non_empty(cfg.openai_compat.fields(p).1))
    };

    if trimmed.eq_ignore_ascii_case("reset") {
        let local_model = match config::update(db, |cfg| set(cfg, None)).await {
            Ok((_, model)) => model,
            Err(e) => {
                send(format!("/effort: {e}"), SystemMessageType::Error).await;
                return;
            }
        };
        // On Ollama and LM Studio only the active model's level goes.
        let msg = match local_model.as_deref() {
            Some(m) => format!(
                "{label} effort for {m} cleared — {}. Takes effect on your next message.",
                automatic_effort_phrase(m)
            ),
            None => format!("{label} effort reset to the default. Takes effect on your next message."),
        };
        send(msg, SystemMessageType::Info).await;
        return;
    }

    let Some(level) = parse_effort_choice(trimmed) else {
        send(
            format!(
                "'{trimmed}' is not a recognized effort level. Options: low, medium, \
                 high, xhigh, max."
            ),
            SystemMessageType::Error,
        )
        .await;
        return;
    };

    let local_model = match config::update(db, |cfg| set(cfg, Some(level))).await {
        Ok((_, model)) => model,
        Err(e) => {
            send(format!("/effort: {e}"), SystemMessageType::Error).await;
            return;
        }
    };

    match kind {
        ProviderKind::Anthropic => {
            send(
                format!("Anthropic effort set to {level}. Takes effect on your next message."),
                SystemMessageType::Info,
            )
            .await;
        }
        ProviderKind::OpenAi => {
            send(
                format!("OpenAI effort set to {level} (sent as reasoning.effort={level}). Takes effect on your next message."),
                SystemMessageType::Info,
            )
            .await;
        }
        ProviderKind::Gemini => {
            let wire = thinking_level_for(level);
            send(
                format!(
                    "Gemini effort set to {level} (sent as thinkingLevel={wire}). Takes \
                     effect on your next message."
                ),
                SystemMessageType::Info,
            )
            .await;
        }
        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => {
            let whose = local_model
                .as_deref()
                .map(|m| format!(" for {m}"))
                .unwrap_or_default();
            send(
                format!(
                    "{label} effort{whose} set to {level} (sent as reasoning_effort={level}). \
                     Takes effect on your next message."
                ),
                SystemMessageType::Info,
            )
            .await;
            // The level is sent regardless (operator intent wins); say so
            // when the model's documented set does not include it, or when
            // embraOS does not know the model as reasoning-effort-aware.
            if let Some(m) = local_model.as_deref() {
                match known_effort_ladder(m) {
                    Some(ladder) if !ladder.contains(&level) => {
                        send(
                            format!(
                                "Note: {m} documents reasoning_effort values {}; '{level}' is \
                                 outside that set and the server may reject or ignore it.",
                                ladder.join(", ")
                            ),
                            SystemMessageType::Warning,
                        )
                        .await;
                    }
                    None if reasoning_effort_for_model(m).is_none() => {
                        send(
                            format!(
                                "Note: embraOS does not know {m} as a reasoning-effort model; \
                                 the value is sent anyway — LM Studio and Ollama ignore it for \
                                 models without the field."
                            ),
                            SystemMessageType::Warning,
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Embedded feedback-loop protocol spec (Phase 2 preview, v2).
/// Read-only: baked into the binary at compile time.
pub(super) const FEEDBACK_LOOP_SPEC_V2: &str = include_str!("../brain/feedback_loop_spec_v2.md");

/// Build the synthetic user message that kicks off the feedback-loop protocol.
/// Fed through `handle_request` as if the user had typed it.
pub(super) fn build_feedback_loop_prompt() -> String {
    format!(
        "MANUAL FEEDBACK LOOP TRIGGER \u{2014} EXPERIMENTAL (Phase 2 Continuity Engine preview)\n\
\n\
Will has invoked /feedback-loop. Work through the embedded spec sequentially,\n\
starting at Step 1.1. Governance boundary: S0/S1 actions auto-execute; S2/S3\n\
actions pause at Step 4.2 for Will's approval.\n\
\n\
=== FEEDBACK LOOP SPEC v2.3 (read-only, embedded in binary) ===\n\
\n\
{}\n\
\n\
=== END SPEC ===\n\
\n\
Acknowledge, then execute Step 1.1.",
        FEEDBACK_LOOP_SPEC_V2
    )
}

#[cfg(test)]
mod slash_catalogue_tests {
    //! The mobile chat's command picker (`embra-web-ui/src/chat.rs`,
    //! `SLASH_GROUPS`) lists every command this dispatcher handles and only
    //! those. The console's `/help` lists the same commands plus the four
    //! console-local ones, which the picker leaves out by design: the chat
    //! view has a multi-line composer (`/ml`, `/guardian-define`), renders
    //! images inline (`/media`) and draws tool calls as its own cards
    //! (`/show-tools`). The picker's groups carry the desktop sidebar's
    //! titles in the sidebar's order. A command added here without a picker
    //! row, or a picker row for a command the brain does not handle, fails
    //! here.
    use std::collections::BTreeSet;
    use std::path::Path;

    /// The commands the console handles itself; the brain answers
    /// "Unknown command" to each.
    const CONSOLE_LOCAL: [&str; 4] = ["/ml", "/guardian-define", "/media", "/show-tools"];

    fn sibling(rel: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// The quoted literals at the head of a match arm: `"/x" => …`, or
    /// `"/x" | "/y" => …`.
    fn dispatcher_commands() -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for line in include_str!("slash.rs").lines() {
            let t = line.trim_start();
            if !t.starts_with("\"/") {
                continue;
            }
            let Some((head, _)) = t.split_once("=>") else { continue };
            for literal in head.split('"').skip(1).step_by(2) {
                if literal.starts_with('/') {
                    out.insert(literal.to_string());
                }
            }
        }
        out
    }

    /// The block of a `const NAME: … = &[ … ];` table: its lines up to the
    /// first `];` at column zero.
    fn table<'a>(src: &'a str, name: &str) -> &'a str {
        let start = src
            .find(&format!("const {name}"))
            .unwrap_or_else(|| panic!("no `const {name}` in the file"));
        let rest = &src[start..];
        let end = rest.find("\n];").expect("the table ends at `];`");
        &rest[..end]
    }

    /// Of a `(title, &[(command, hint), …])` table: the titles in order and
    /// the commands' first tokens (`/provider --setup` is `/provider`).
    fn titles_and_commands(block: &str) -> (Vec<String>, BTreeSet<String>) {
        let mut titles = Vec::new();
        let mut commands = BTreeSet::new();
        for line in block.lines() {
            let t = line.trim_start();
            let Some(after) = t.strip_prefix("(\"") else { continue };
            let Some((literal, _)) = after.split_once('"') else { continue };
            if let Some(command) = literal.split_whitespace().next()
                && command.starts_with('/')
            {
                commands.insert(command.to_string());
            } else {
                titles.push(literal.to_string());
            }
        }
        (titles, commands)
    }

    /// The console's `/help` text: one command per line, two spaces in.
    fn console_help_commands() -> BTreeSet<String> {
        sibling("embra-console/src/terminal/commands.rs")
            .lines()
            .filter_map(|l| l.strip_prefix("  /"))
            .filter_map(|l| l.split_whitespace().next())
            .map(|c| format!("/{c}"))
            .collect()
    }

    fn diff(a: &BTreeSet<String>, b: &BTreeSet<String>) -> Vec<String> {
        a.difference(b).cloned().collect()
    }

    /// Whether a list of a command's forms names `form`, its whitespace
    /// taken as one space: the form follows the command, a separator of the
    /// list or its colon, and ends where a word does.
    fn names_form(text: &str, form: &str) -> bool {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        ["/swarm ", "/network ", "| ", "; ", ", ", ": "].iter().any(|before| {
            let needle = format!("{before}{form}");
            text.match_indices(&needle)
                .any(|(at, _)| text[at + needle.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-')))
        })
    }

    /// The paragraph of the serial console's help that begins with `command`.
    fn console_paragraph(command: &str) -> String {
        let help = sibling("embra-console/src/terminal/commands.rs");
        let start = help.find(&format!("\n  {command} ")).unwrap_or_else(|| panic!("the console's help has {command}")) + 1;
        let rest = &help[start..];
        let end = rest[1..].find("\n  /").map_or(rest.len(), |at| at + 1);
        rest[..end].to_string()
    }

    /// The line of the phone page's list of commands for `command`.
    fn phone_line(command: &str) -> String {
        sibling("embra-web-ui/src/chat.rs")
            .lines()
            .find(|l| l.contains(&format!("(\"{command}\", ")))
            .unwrap_or_else(|| panic!("the phone page lists {command}"))
            .to_string()
    }

    /// Every form of `/network` is named by its usage and by each surface
    /// that lists the command's forms: the brain's `/help`, the serial
    /// console's help and the phone page's list of commands.
    #[test]
    fn the_brains_help_names_every_form_of_the_network_command() {
        let (console, phone) = (console_paragraph("/network"), phone_line("/network"));
        for form in ["static", "dhcp", "hostname", "time", "wifi", "mdns"] {
            assert!(super::BRAIN_HELP.contains(&format!("/network {form}")), "the brain's /help does not name /network {form}");
            assert!(crate::network::USAGE.contains(&format!("/network {form}")), "the usage does not name /network {form}");
            assert!(names_form(&console, form), "the console's help does not name /network {form}");
            assert!(names_form(&phone, form), "the phone page does not name /network {form}");
        }
    }

    /// Every form of `/swarm` its usage names is on each surface that lists
    /// the command's forms: the brain's `/help`, the serial console's help
    /// and the phone page's list of commands.
    #[test]
    fn every_form_of_the_swarm_command_is_on_each_surface_that_lists_them() {
        let forms: Vec<&str> = crate::swarm::command::USAGE
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("/swarm "))
            .flat_map(|rest| rest.split("  ").next().unwrap_or_default().split(" | "))
            .filter_map(|alternative| alternative.split_whitespace().next())
            .collect();
        assert_eq!(forms.len(), 29, "{forms:?}");
        let brain = super::BRAIN_HELP.lines().filter(|l| l.contains("/swarm")).collect::<Vec<_>>().join("\n");
        let (console, phone) = (console_paragraph("/swarm"), phone_line("/swarm"));
        for form in forms {
            for (surface, text) in [("the brain's /help", &brain), ("the console's help", &console), ("the phone page", &phone)] {
                assert!(names_form(text, form), "{surface} does not name /swarm {form}");
            }
        }
    }

    /// A model added to the native catalogue, or a provider added to the
    /// set, is named on every surface that names its kind: the brain's
    /// `/help`, the serial
    /// console's help, the web console's command sheet (the `/model` and
    /// `/provider` selectors), the phone's provider label and the command
    /// reference. The selector `/model` and `/provider --setup native` show
    /// is the catalogue itself (`native::native_model_selection`).
    #[test]
    fn every_native_model_and_every_provider_is_named_on_each_surface() {
        use crate::provider::ProviderKind;
        let help = sibling("embra-console/src/terminal/commands.rs");
        let sheet = sibling("embra-web-ui/src/app.rs");
        let chat = sibling("embra-web-ui/src/chat.rs");
        let reference = sibling("../docs/OPERATIONS/COMMAND-REFERENCE.md");
        for model in &embra_boot::native_model::CATALOGUE {
            assert!(super::BRAIN_HELP.contains(model.id), "the brain's /help does not name {}", model.id);
            assert!(help.contains(model.id), "the console's help does not name {}", model.id);
            assert!(sheet.contains(&format!("\"{}\"", model.id)), "the command sheet's /model selector does not offer {}", model.id);
            assert!(reference.contains(&format!("`{}`", model.id)), "the command reference does not name {}", model.id);
        }
        // A surface lists the catalogue in two places, for the model's
        // command and for the install's: each list is the whole catalogue in
        // its order, so that a model on one of them alone does not pass.
        let ids: Vec<&str> = embra_boot::native_model::CATALOGUE.iter().map(|model| model.id).collect();
        let listed = ids.join("|");
        assert_eq!(super::BRAIN_HELP.matches(&listed).count(), 2, "the brain's /help lists the catalogue for /model and for /native install: {listed}");
        assert_eq!(help.matches(&listed).count(), 2, "the console's help lists the catalogue for /model and for /native install: {listed}");
        assert_eq!(reference.matches(&ids.join("\\|")).count(), 2, "the command reference lists the catalogue in /model's row and in /native install's: {listed}");
        // The provider lists, as each surface writes them.
        let stored: Vec<&str> = ProviderKind::ALL.iter().map(|kind| kind.as_str()).collect();
        assert!(super::BRAIN_HELP.contains(&format!("/provider <{}>", stored.join("|"))), "the brain's /help: {stored:?}");
        assert!(help.contains(&format!("/provider <{}>", stored.join("|"))), "the console's help: {stored:?}");
        assert!(reference.contains(&format!("`/provider <{}>`", stored.join("\\|"))), "the command reference: {stored:?}");
        let quoted = stored.iter().map(|kind| format!("\"{kind}\"")).collect::<Vec<_>>().join(", ");
        assert!(sheet.contains(&format!("&[\"(show status)\", {quoted}]")), "the command sheet's /provider selector: {quoted}");
        assert!(sheet.contains(&format!("&[{quoted}]")), "the command sheet's /provider --setup selector: {quoted}");
        for kind in ProviderKind::ALL {
            let row = format!("\"{}\" => \"{}\",", kind.as_str(), kind.label());
            assert!(chat.contains(&row), "the phone's label for {}: {row}", kind.as_str());
        }
    }

    /// A model added to the Anthropic, the Gemini or the OpenAI line-up is
    /// named on every surface that names the line-up: the brain's `/help`, the serial
    /// console's help, the web console's command sheet (its `/model`
    /// selector) and the command reference, each in the line-up's order. And
    /// every model `/model` takes is a label of the first boot's wizard and
    /// of the model step that ends `/provider --setup`, as every label is a
    /// model `/model` takes (`wizard_seeded_aliases_are_selectable`).
    #[test]
    fn every_cloud_model_is_named_on_each_surface_and_offered_by_the_wizard() {
        use crate::grpc_service::{ANTHROPIC_MODEL_CHOICES, GEMINI_MODEL_CHOICES, OPENAI_MODEL_CHOICES};
        // The console's help wraps its line: whitespace is no part of a list.
        let help: String = sibling("embra-console/src/terminal/commands.rs").split_whitespace().collect();
        let sheet = sibling("embra-web-ui/src/app.rs");
        let reference = sibling("../docs/OPERATIONS/COMMAND-REFERENCE.md");
        for choices in [&ANTHROPIC_MODEL_CHOICES[..], &GEMINI_MODEL_CHOICES[..], &OPENAI_MODEL_CHOICES[..]] {
            let listed = choices.join("|");
            assert!(super::BRAIN_HELP.contains(&listed), "the brain's /help does not list {listed}");
            assert!(help.contains(&listed), "the console's help does not list {listed}");
            let quoted = choices.iter().map(|choice| format!("\"{choice}\"")).collect::<Vec<_>>().join(", ");
            assert!(sheet.contains(&quoted), "the command sheet's /model selector does not offer {quoted}");
            assert!(reference.contains(&format!("`/model <{}>`", choices.join("\\|"))), "the command reference does not list {listed}");
        }
        let sorted = |mut models: Vec<String>| {
            models.sort();
            models
        };
        let wizard = |labels: &[&str], seeds: fn(&str) -> Option<String>| sorted(labels.iter().filter_map(|label| seeds(label)).collect());
        let taken = |choices: &[&str]| sorted(choices.iter().map(|choice| choice.to_string()).collect());
        assert_eq!(
            wizard(&crate::config::ANTHROPIC_WIZARD_LABELS, crate::config::anthropic_model_from_label),
            taken(&ANTHROPIC_MODEL_CHOICES),
            "the wizard's Anthropic labels and the models /model takes"
        );
        assert_eq!(
            wizard(&crate::config::GEMINI_WIZARD_LABELS, crate::config::gemini_model_from_label),
            taken(&GEMINI_MODEL_CHOICES),
            "the wizard's Gemini labels and the models /model takes"
        );
        assert_eq!(
            wizard(&crate::config::OPENAI_WIZARD_LABELS, crate::config::openai_model_from_label),
            taken(&OPENAI_MODEL_CHOICES),
            "the wizard's OpenAI labels and the models /model takes"
        );
    }

    /// A font added to the list, or a bound of the size that moves, is named
    /// on every surface that names them: the brain's `/help` and the serial
    /// console's help (the size's bounds), and the command reference (every
    /// font in the row of `/font <name>`, the default marked, and the size's
    /// row with its bounds and its default). `/font` itself lists the fonts
    /// as they are, and the phone's command list has its row by the
    /// catalogue's guard.
    #[test]
    fn every_font_and_the_size_bounds_are_named_on_each_surface() {
        use embra_tools_core::font::{DEFAULT, DEFAULT_SIZE, FONTS, SIZE_MAX, SIZE_MIN};
        let help = sibling("embra-console/src/terminal/commands.rs");
        let reference = sibling("../docs/OPERATIONS/COMMAND-REFERENCE.md");
        let bounds = format!("/font size <{SIZE_MIN}-{SIZE_MAX}>");
        assert!(super::BRAIN_HELP.contains(&bounds), "the brain's /help: {bounds}");
        assert!(help.contains(&bounds), "the console's help: {bounds}");
        let row = |head: &str| {
            reference
                .lines()
                .find(|l| l.starts_with(&format!("| `{head}` |")))
                .unwrap_or_else(|| panic!("the command reference has no row for {head}"))
                .to_string()
        };
        let names = row("/font <name>");
        for font in FONTS {
            assert!(names.contains(&format!("`{}`", font.name)), "the command reference does not name {}", font.name);
        }
        assert!(names.contains(&format!("`{DEFAULT}` (the default")), "the command reference marks the default: {names}");
        let size = row(&format!("/font size [<{SIZE_MIN}-{SIZE_MAX}>]"));
        assert!(size.contains(&format!("(the default is {DEFAULT_SIZE})")), "the command reference's default size: {size}");
    }

    /// An image model added to a provider's list, or a default that moves,
    /// is named on every surface that names the image models: the brain's
    /// `/help` (each provider's list on a row of its own, its default
    /// marked), the serial console's help (both defaults marked), the web
    /// console's command sheet (the selector of `/image-provider model`,
    /// every model in the table's order, and each default in its note) and
    /// the command reference. `/image-provider` itself prints the lists as
    /// they are.
    #[test]
    fn every_image_model_is_named_on_each_surface_and_the_default_is_marked() {
        use crate::provider::image::{ImageProviderKind, IMAGE_MODELS};
        let help = sibling("embra-console/src/terminal/commands.rs");
        let sheet = sibling("embra-web-ui/src/app.rs");
        let reference = sibling("../docs/OPERATIONS/COMMAND-REFERENCE.md");
        for kind in ImageProviderKind::ALL {
            let marked: Vec<String> = kind
                .models()
                .iter()
                .map(|m| if *m == kind.default_model() { format!("{m} (default)") } else { m.to_string() })
                .collect();
            let row = match kind {
                ImageProviderKind::Gemini => format!("/image-provider model <id>         {}", marked.join(" | ")),
                ImageProviderKind::Higgsfield => format!("on Higgsfield: {}", marked.join(" | ")),
            };
            assert!(super::BRAIN_HELP.contains(&row), "the brain's /help: {row}");
            assert!(help.contains(&format!("{} (default)", kind.default_model())), "the console's help does not mark {}", kind.default_model());
            assert!(sheet.contains(&format!("{} is {}'s default", kind.default_model(), kind.label())), "the command sheet's note for {}", kind.label());
            for model in kind.models() {
                assert!(reference.contains(&format!("`{model}`")), "the command reference does not name {model}");
            }
            assert!(reference.contains(&format!("`{}` ({}'s default", kind.default_model(), kind.label())), "the command reference's default of {}", kind.label());
        }
        assert!(super::BRAIN_HELP.contains("/image-provider gemini|higgsfield"), "the brain's /help names both providers");
        let quoted = IMAGE_MODELS.iter().map(|m| format!("\"{}\"", m.id)).collect::<Vec<_>>().join(", ");
        assert!(sheet.contains(&format!("sel(\"Model\", &[{quoted}], true)")), "the command sheet's selector: {quoted}");
        let providers = ImageProviderKind::ALL.iter().map(|k| format!("\"{}\"", k.as_str())).collect::<Vec<_>>().join(", ");
        assert!(sheet.contains(&format!("sel(\"Action\", &[\"(show status)\", {providers}, \"clear\"], false)")), "the command sheet's providers");
        // One default on a row of the brain's help and of the console's.
        for (surface, text) in [("the brain's /help", super::BRAIN_HELP), ("the console's help", help.as_str())] {
            for row in text.lines().filter(|l| l.contains("/image-provider model <id>") || l.contains("on Higgsfield: ")) {
                assert_eq!(row.matches("(default)").count(), 1, "{surface}: {row}");
            }
        }
    }

    /// What `/image-provider` does, decided apart from the database and
    /// the key files: a switch that clears the other provider's model, a
    /// model of the other provider refused with the way, each key refused
    /// in the other's shape and never said back, the gateway's note.
    #[test]
    fn the_image_provider_command_switches_checks_models_and_keys_and_never_says_a_key() {
        use super::{image_provider_step, ImageKeyFacts, ImageProviderStep};
        use crate::provider::image::ImageProviderKind::{self, Gemini, Higgsfield};
        let none = |_: ImageProviderKind| None;
        let not_stored = |_: ImageProviderKind| false;
        let keys = ImageKeyFacts { source: &none, stored: &not_stored };
        let mut cfg = crate::config::tests_support::minimal_cfg();
        let say = |step: ImageProviderStep| match step {
            ImageProviderStep::Say { text, .. } | ImageProviderStep::Save { text } => text,
            other => panic!("{other:?}"),
        };
        let status = say(image_provider_step(&mut cfg, "", &keys));
        assert!(status.starts_with("Image generation: provider gemini (default), model gemini-nano-banana-2.1, key NOT set — /image-provider key <token>"), "{status}");
        assert!(status.contains("\nGemini's models: gemini-nano-banana-2.1 | gemini-3-pro-image"), "{status}");
        assert!(status.contains("\nHiggsfield's models: xai/grok-imagine-image-2.0 | higgsfield-ai/soul/v2/standard | ideogram/v4.0 | z-image/turbo"), "{status}");
        // The switch clears the other provider's model and names the key's way.
        cfg.image_model = Some("gemini-3-pro-image".into());
        let step = image_provider_step(&mut cfg, "higgsfield", &keys);
        let text = match step {
            ImageProviderStep::Save { text } => text,
            other => panic!("{other:?}"),
        };
        assert_eq!((cfg.image_provider.as_deref(), cfg.image_model.as_deref()), (Some("higgsfield"), None));
        assert!(text.starts_with("Image provider set to higgsfield (model xai/grok-imagine-image-2.0). image_generate uses it on its next call. The model gemini-3-pro-image is not one of Higgsfield's and is cleared. Its key: NOT set — /image-provider key <key id>:<key secret>"), "{text}");
        assert!(!text.contains("provider gateway"), "no gateway, no note: {text}");
        // A model of the other provider is refused with the way; one of its own is kept.
        let refused = image_provider_step(&mut cfg, "model gemini-3-pro-image", &keys);
        assert_eq!(
            refused,
            ImageProviderStep::Say {
                text: "gemini-3-pro-image is one of Gemini's image models, and the provider is higgsfield: /image-provider gemini first, then /image-provider model gemini-3-pro-image.".into(),
                error: true
            }
        );
        assert_eq!(cfg.image_model, None);
        assert!(matches!(image_provider_step(&mut cfg, "model z-image/turbo", &keys), ImageProviderStep::Save { .. }));
        assert_eq!(cfg.image_model.as_deref(), Some("z-image/turbo"));
        let unknown = say(image_provider_step(&mut cfg, "model dall-e", &keys));
        assert_eq!(unknown, "Unknown image model 'dall-e'. Options: xai/grok-imagine-image-2.0 | higgsfield-ai/soul/v2/standard | ideogram/v4.0 | z-image/turbo");
        // The provider's own key shape, and no key is said back.
        let pair = "hf-id-1:hf-secret-1";
        assert_eq!(image_provider_step(&mut cfg, &format!("key {pair}"), &keys), ImageProviderStep::WriteKey { kind: Higgsfield, key: pair.into() });
        let refused = image_provider_step(&mut cfg, "key AIzaSy-0123456789", &keys);
        assert!(matches!(&refused, ImageProviderStep::Say { text, error: true } if text.starts_with("That is not a Higgsfield key") && !text.contains("AIzaSy")), "{refused:?}");
        assert_eq!(image_provider_step(&mut cfg, "key remove", &keys), ImageProviderStep::RemoveKey { kind: Higgsfield });
        let stored = |kind: ImageProviderKind| kind == Higgsfield;
        let held = ImageKeyFacts { source: &none, stored: &stored };
        assert!(say(image_provider_step(&mut cfg, "key", &held)).starts_with("Dedicated image-generation key of Higgsfield: SET. Set with /image-provider key <key id>:<key secret>"));
        // With the gateway on, Higgsfield is said to go through it.
        cfg.provider_gateway = Some(crate::config::ProviderGateway { url: "http://gw:4000".into(), enabled: true });
        let from_state = |kind: ImageProviderKind| (kind == Higgsfield).then_some("state");
        let held = ImageKeyFacts { source: &from_state, stored: &stored };
        let status = say(image_provider_step(&mut cfg, "", &held));
        assert!(status.contains("model z-image/turbo, key SET (dedicated image key on STATE). Higgsfield is reached through the provider gateway, at its /higgsfield route: a gateway from 0.2.0 on has it"), "{status}");
        // Back to Gemini: Higgsfield's model is cleared, Gemini's key shape is asked.
        assert!(matches!(image_provider_step(&mut cfg, "gemini", &keys), ImageProviderStep::Save { .. }));
        assert_eq!((cfg.image_provider.as_deref(), cfg.image_model.as_deref()), (Some("gemini"), None));
        let refused = image_provider_step(&mut cfg, &format!("key {pair}"), &keys);
        assert!(matches!(&refused, ImageProviderStep::Say { text, error: true } if text.starts_with("That is not a Gemini key") && !text.contains("hf-secret-1")), "{refused:?}");
        assert_eq!(image_provider_step(&mut cfg, "key AIzaSy-0123456789", &keys), ImageProviderStep::WriteKey { kind: Gemini, key: "AIzaSy-0123456789".into() });
        assert!(!say(image_provider_step(&mut cfg, "", &held)).contains("/higgsfield route"), "the sentence is Higgsfield's");
        let cleared = image_provider_step(&mut cfg, "clear", &keys);
        assert_eq!(cleared, ImageProviderStep::Save { text: "Image provider settings cleared (back to the defaults: gemini / gemini-nano-banana-2.1; the key files are untouched).".into() });
        assert_eq!((cfg.image_provider.as_deref(), cfg.image_model.as_deref()), (None, None));
        assert!(matches!(image_provider_step(&mut cfg, "openai", &keys), ImageProviderStep::Say { error: true, .. }));
    }

    #[test]
    fn the_mobile_picker_lists_every_brain_command_and_only_those() {
        let brain = dispatcher_commands();
        assert!(brain.len() >= 20, "the dispatcher's arms were not read: {brain:?}");
        let chat = sibling("embra-web-ui/src/chat.rs");
        let (_, picker) = titles_and_commands(table(&chat, "SLASH_GROUPS"));
        assert!(
            diff(&brain, &picker).is_empty(),
            "brain commands without a picker row in chat.rs SLASH_GROUPS: {:?}",
            diff(&brain, &picker)
        );
        assert!(
            diff(&picker, &brain).is_empty(),
            "picker rows for commands the brain does not handle: {:?}",
            diff(&picker, &brain)
        );
    }

    #[test]
    fn the_console_help_is_the_brain_commands_plus_the_four_console_local_ones() {
        let brain = dispatcher_commands();
        let help = console_help_commands();
        let local: BTreeSet<String> = CONSOLE_LOCAL.iter().map(|c| c.to_string()).collect();
        for c in &local {
            assert!(help.contains(c), "{c} is console-local and must be in the console's /help");
            assert!(!brain.contains(c), "{c} is console-local and must not be a dispatcher arm");
        }
        let expected: BTreeSet<String> = brain.union(&local).cloned().collect();
        assert!(
            diff(&expected, &help).is_empty() && diff(&help, &expected).is_empty(),
            "console /help differs from the brain's commands plus the four: missing {:?}, extra {:?}",
            diff(&expected, &help),
            diff(&help, &expected)
        );
    }

    #[test]
    fn the_picker_groups_carry_the_sidebar_titles_in_order() {
        let chat = sibling("embra-web-ui/src/chat.rs");
        let app = sibling("embra-web-ui/src/app.rs");
        let (picker_titles, _) = titles_and_commands(table(&chat, "SLASH_GROUPS"));
        let (sidebar_titles, _) = titles_and_commands(table(&app, "GROUPS"));
        assert!(!sidebar_titles.is_empty(), "the sidebar's GROUPS were not read");
        assert_eq!(picker_titles, sidebar_titles, "the picker mirrors the sidebar's group titles in order");
    }
}

#[cfg(test)]
mod attach_line_tests {
    use super::attached_line;
    use crate::media::text::TextUpload;

    /// `/attach` says what it staged: a document as its reader says it,
    /// with the count of its pages, slides or sheets, and a text file by
    /// its media type.
    #[test]
    fn the_attach_line_names_a_documents_count_and_a_text_files_type() {
        let upload = |name: &str, media_type: &str| TextUpload {
            name: name.into(),
            path: std::path::PathBuf::from(format!("/embra/workspace/uploads/{name}")),
            bytes: 40 * 1024,
            media_type: media_type.into(),
        };
        assert_eq!(
            attached_line(&upload("paper.pdf", "application/pdf"), "PDF, 34 pages", 1),
            "Attached paper.pdf (40 KB, PDF, 34 pages) — 1 attachment(s) will be sent with your next message. /attach list · /attach clear"
        );
        assert_eq!(
            attached_line(&upload("notes.md", "text/markdown"), "", 2),
            "Attached notes.md (40 KB, text/markdown) — 2 attachment(s) will be sent with your next message. /attach list · /attach clear"
        );
    }
}
