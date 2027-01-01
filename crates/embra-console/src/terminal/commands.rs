//! Slash command handling for embra-console.
//!
//! Only local commands (/help, /ml, /media, /show-tools) are handled
//! here. All other commands are forwarded to embra-brain via gRPC.

/// Returns true if this command is handled locally (not sent to brain)
pub fn is_local_command(cmd: &str) -> bool {
    matches!(cmd, "/help" | "/ml" | "/media" | "/show-tools")
}

/// Handle a local command, returning the output string
pub fn handle_local_command(cmd: &str, _args: &str, name: &str) -> Option<String> {
    match cmd {
        "/help" => Some(format!(
            r#"=== {} Help ===

Session:
  /sessions                      List all sessions
  /new <name>                    Create a new session
  /switch <name>                 Switch to a session
  /close                         Close current session
  /sessions delete <name>        Guided delete: summary + reason + memories, then 7-day-grace soft delete
  /sessions restore <name>       Undo a soft delete during its grace period

Turn:
  /ml                            Toggle multi-line mode (. on own line to send)
  /stop                          Stop a stuck in-flight turn (or press Esc while it runs)
  /continue                      Send the last call of a turn that was cut once more, with everything the turn held
  /iter-cap                      Show the per-turn tool iteration cap
  /iter-cap <N>                  Set the cap (1..=1000, default 100)
  /iter-cap reset                Restore the default cap
  /show-reasoning                Show whether reasoning streams to the panel
  /show-reasoning <on|off>       Toggle live reasoning in the expression panel (default on)
  /show-reasoning reset          Restore default (on)
  /show-tools                    Show how tool calls render here (web console default: marker; serial: full)
  /show-tools <full|marker|off>  The whole call, one marker line per call, or nothing (the web console's Tools tab keeps every call)

Model:
  /provider                              Show active provider, model, session
  /provider <anthropic|gemini|openai|ollama|lm_studio|native>
                                         Switch provider for future turns (native: a model on this machine, experimental)
  /provider --setup <anthropic|gemini|openai>
                                         Add/replace an API key, then pick the model (multi-turn)
  /provider --setup <ollama|lm_studio>   Reconfigure endpoint, bearer, model (multi-turn)
  /provider --setup native               Pick a native model (experimental); its files are downloaded first when it is not installed
  /model                                 Show the model; Ollama / LM Studio: pick from the server's list; native: from the catalogue
  /model <name>                          Switch the model (next message): opus-5.6|opus-5.5|opus-5|opus-4.8|
                                         fable-5.2|fable-5.1|fable-5, gemini-3.1-pro|gemini-4-carbon, gpt-6.3-astra,
                                         a model the Ollama / LM Studio server lists,
                                         or a native model (experimental): qwen3.8-27b|qwen3.8-27b-bf16|inkling-2-mini|qwen4-35b-a3b|bonsai-2.5-27b|muse-glimmer-1.5-30b|muse-glimmer-1.5-30b-bf16
  /effort                                Show the active provider's effort level and what is sent
  /effort <low|medium|high|xhigh|max>    Set effort for the active provider (Anthropic default max; Gemini high; OpenAI max; local presets verbatim, model-validated)
  /effort <on|off>                       A native model (experimental): think first, or answer without thinking; Qwen3.8 27B and Ternary Bonsai 2.5 27B also take low|medium|xhigh, Qwen4 35B-A3B low|high|xhigh, Inkling 2 Mini minimal|low|medium|high|xhigh|max and Muse Glimmer 1.5 30B low|medium|high|xhigh (neither has a switch: off is its least)
  /effort reset                          Clear the active provider's stored level
  /model-wait                            Show how long embraOS waits while Ollama, LM Studio or a native model sends nothing (default 120 minutes)
  /model-wait <minutes>|reset            Set that wait for the three of them, or go back to the default; Esc ends a wait
  /native                                Native models (experimental): the models' files, what is kept loaded, the model server, the job that runs
  /native install <model>                Download a model's two files and check them (qwen3.8-27b|qwen3.8-27b-bf16|inkling-2-mini|qwen4-35b-a3b|bonsai-2.5-27b|muse-glimmer-1.5-30b|muse-glimmer-1.5-30b-bf16); /native cancel stops the job that runs
  /native import                         How a model's files come in through the web console, for a machine that cannot reach the source
  /native use <model> [<tokens>] | off   Keep a model loaded, installing it first when needed (tokens: with a context window of its own), whichever provider leads; or free its memory (refused while a native model leads)
  /native context [<tokens>|reset]       The context window the loaded model is given
  /native terms [<model>]                The licence each model keeps, and the policy on its use a model comes with
  /native accept <model>                 Accept such a policy on this machine: the model is installed, imported and loaded after that
  /native remove <model>                 Delete a model's files
  /local-ai-gateway                      Show WSDS Local AI Gateway's URL and whether requests go through it
  /local-ai-gateway <url>|on|off|reset   Route every provider request through its unified listener (http(s)://host:4000,
                                         which must answer with its x-local-ai-gateway header); off keeps the URL
  /embeddings                            Show the semantic-similarity layer: model, index, nodes embedded
  /embeddings <on|off>                   Enable/disable semantic similarity in retrieval (default on)
  /embeddings backfill [--force]         Embed nodes that need it (local, ~55ms/node)

Media:
  /attach <id|path>              Attach an image, a document or a text file (uploaded id, uploads/ path or any path file_read reaches) to your next message
  /attach list | clear           Show or drop the staged attachments
  /download <path>               Hand a workspace file to your browser as a download
  /media                         Show the last image in the media pane (console-local)
  /media off | <id>              Hide the pane, or fetch a specific media id
  /image-provider                Show the image-generation backend, model, key status
  /image-provider gemini|higgsfield  Use Gemini's or Higgsfield's image models for image_generate; `clear` goes back to the defaults
  /image-provider model <id>     gemini-nano-banana-2.1 (default) | gemini-3-pro-image | …
                                 on Higgsfield: xai/grok-imagine-image-2.0 (default) | z-image/turbo | …
  /image-provider key <token>    Set the selected provider's key (STATE, 0600; Higgsfield's is <key id>:<key secret>); `key remove` deletes it

Git & SSH:
  /git-setup <name> | <email>    Set git user config
  /github-token <token>          Set GitHub token (remove: /github-token remove)
  /git-token <host> <token>      Set a token for a self-hosted git server (remove: /git-token <host> remove)
  /ssh-keygen                    Generate the SSH key pair (comment: the instance's name at embraos), or show the public key
  /ssh-keygen remove|rotate      Delete the key pair and show the public key and fingerprint it had, or replace it with a new one
  /ssh-copy-id [<user@host>]     The line to run on a host to let the SSH key in

Guardian:
  /guardian-define               Define a dynamic tool (paste a Rust module)
  /guardian list|status <n>|show <n>|delete <n>   Manage dynamic tools
  /guardian approve <n>|reject <n>   Approve/reject a tool the intelligence proposed
  /guardian rebuild <n>|--all    Rebuild tools an OS update left unloaded, or failed builds
  /guardian key brave <token>    Set the Brave Search API key (web_search tools); remove deletes it
  /guardian secret <host> <header> <value>   A credential the host adds to http_request calls and websocket handshakes to that host
  /guardian egress allow|deny <host>   Private hosts the tools may reach (loopback never)
  /guardian connections [close <id>|all]   WebSocket connections the tools hold open

Identity:
  /soul                          Display the soul document
  /identity                      Display identity document
  /mode                          Show operating mode

System:
  /help                          Show this help message
  /status                        System status
  /reboot                        Say what a reboot does; /reboot now reboots embraOS through the boot menu,
                                 /reboot halt stops embraOS and powers the machine off
  /backup                        Snapshots of STATE and DATA: create [label], list, restore <name>, delete <name>, upload, status
  /ca                            Certificate authorities beside the public ones: list, import <url|uploads/file> [sha256:<fingerprint>],
                                 remove <file>; an import is trusted by the brain at once, by git and the OS updater after the next boot
  /network                       The network cards, their addresses and the machine's name: static <card> <address>/<prefix>
                                 [<gateway>] [dns <server> ...], dhcp <card>, hostname <name>|auto, time <server> ...|default|off
                                 (the time servers the clock is checked against), wifi [join <name> --key <passphrase>|
                                 join <name> --open|forget <name>|country <CC>] (blank: the card, its network and the
                                 ones in range; the passphrase is masked while typed), mdns [on|off] (experimental: the
                                 machine's name under .local); applied within a few seconds
  /swarm                         embraOS-Epoch-Swarm (experimental): where the swarm stands here; on | off; peers, forget
                                 <machine> (one this instance was paired with); open; bound <n>, invite <machine>…|clear,
                                 order [<machine>…], form <name> <goal>; code confirm|reject [<machine>];
                                 charter, frame, accept [confirm|unjudged] (the soul was unsure, or a native model gave no
                                 usable verdict), decline, start; pause, resume, leave; promote confirm,
                                 expel <member> confirm, void confirm, dismiss; ledger, ledger grant <machine> [<epoch>],
                                 ledger fetch <machine> <epoch> (the epoch's ledger; a sealed one shared with a paired machine);
                                 tools [read-only|all], enrich [on|off], judge [<provider>|none];
                                 roll [<turns>|auto [<share>]|off|now] (an epoch's session goes on in a new one at this many
                                 turns, with auto by how full the model's context window is, at whichever comes first where
                                 both are set, or now)
  /update                        Check the published release; apply, status, rollback, source [<url>|reset];
                                 --tag <v…> names one release, apply --allow-downgrade takes an older one;
                                 auto [on|off] is the check the brain runs by itself once a day
  /web-token                     Say what the web console's access token is; /web-token rotate makes a new one:
                                 every browser is signed out, and the new URL is on the serial console and in
                                 the display console's menu
  /license                       The embraOS license: how it stands on this machine, and its whole text
  /login                         The console login: whether a passphrase is set, and the idle time; /login set,
                                 /login passphrase and /login off set, change or turn it off (the passphrase is
                                 asked for, never typed after the command)
  /lock                          Lock every console now; /lock after <minutes>|never changes the time after which a
                                 console locks itself
  /theme                         Show the web console's themes and the one in use; /theme <name> sets it for the whole
                                 machine: every browser, the phone's page and the display console follow, and the
                                 serial console keeps its terminal's colours; /theme reset goes back to the default
  /font                          Show the web console's fonts, the one in use and the size of its text; /font <name>
                                 sets the font for the whole machine and /font size <12-32> the terminal's text in
                                 pixels: every browser, the phone's page and the display console follow, and the
                                 serial console keeps its terminal's font; /font reset goes back to the default
  /qnm                           embraOS-QNM (experimental): what is switched on and how the QNM service stands;
                                 on | off switches the service, which changes nothing of a turn by itself;
                                 readout|foresight|gate|upkeep on|off switches one of its four parts (a block in
                                 front of a message, predicted memories in retrieval, the gate on tool calls,
                                 the upkeep of memories), each off until it is switched on
  /feedback-loop                 Trigger Phase 2 Continuity Engine self-evaluation (experimental)

Keyboard:
  Enter              Send message (or newline in /ml mode)
  Up/Down            Scroll history (PageUp/PageDown = 10 rows)
  Shift+Up/Down      Scroll the expression/reasoning panel (Shift+PageUp/PageDown = 5 rows)
  Esc                Stop the current turn"#, name)),
        _ => None,
    }
}
