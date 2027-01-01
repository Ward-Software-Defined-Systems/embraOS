//! The enterprise web shell: top bar (brand, the activity strip, role +
//! takeover), left command nav, a per-command parameter modal, the live
//! xterm.js console, and a ⌘K palette. The status pills sit on the strip
//! above the terminal; guided provider setup is a Model-group entry.
//!
//! Every chrome action injects into the PTY — the embedded TUI stays
//! authoritative (parity-safe). Commands that need a value open a modal
//! first; the brain-driven multi-step setup is launched with its entry
//! parameter and then continues in the console (operator answers there).

use leptos::prelude::*;
use wasm_bindgen::prelude::*;

use crate::status::use_status;
use crate::term;
use crate::tools::{self, ToolCall, ToolSheet, ToolsTab};

/// Sidebar command groups: (title, [(command, hint)]) in CURATED order —
/// rendered as-is (no re-sort), so each group leads with its entry point
/// (`/guardian-define`; `/provider --setup` beside `/provider`). The
/// chat-mobile picker (`chat.rs::SLASH_GROUPS`), the console `/help`
/// headers and `docs/OPERATIONS/COMMAND-REFERENCE.md` mirror these titles — a change
/// here is a change there. Every command is a `SPECS` key, one of the two
/// editor strings, or a plain injection (see `dispatch`).
const GROUPS: &[(&str, &[(&str, &str)])] = &[
    ("Session", &[
        ("/sessions", "list"), ("/new", "new"), ("/switch", "switch"),
        ("/close", "close"), ("/sessions delete", "delete"),
        ("/sessions restore", "restore"),
    ]),
    ("Turn", &[
        ("/ml", "multiline"), ("/stop", "stop turn"), ("/continue", "continue cut turn"),
        ("/iter-cap", "tool cap"), ("/show-reasoning", "reasoning"),
        ("/show-tools", "tool rows"),
    ]),
    ("Model", &[
        ("/provider", "switch"), ("/provider --setup", "guided setup"),
        ("/model", "model"), ("/effort", "effort"), ("/model-wait", "model wait"),
        ("/native", "native models"),
        ("/local-ai-gateway", "provider gateway"),
        ("/embeddings", "embeddings"), ("/embeddings backfill", "embed backfill"),
    ]),
    ("Media", &[
        ("/attach", "attach file"), ("/attach list", "staged attachments"),
        ("/attach clear", "drop staged"), ("/download", "download file"),
        ("/media", "media pane"), ("/media off", "hide pane"),
        ("/image-provider", "image gen"), ("/image-provider model", "image model"),
        ("/image-provider key", "image key"),
    ]),
    ("Git & SSH", &[
        ("/git-setup", "git"), ("/github-token", "gh token"),
        ("/git-token", "host token"), ("/ssh-keygen", "ssh key"),
        ("/ssh-copy-id", "ssh copy"),
    ]),
    ("Guardian", &[
        ("/guardian-define", "define"), ("/guardian list", "list"),
        ("/guardian status", "status"), ("/guardian show", "show"),
        ("/guardian approve", "approve"), ("/guardian reject", "reject"),
        ("/guardian rebuild", "rebuild"), ("/guardian delete", "delete"),
        ("/guardian key brave", "brave key"), ("/guardian secret", "api secret"),
        ("/guardian egress", "egress allowlist"), ("/guardian connections", "connections"),
    ]),
    ("Identity", &[
        ("/soul", "soul"), ("/identity", "identity"), ("/mode", "mode + seal"),
    ]),
    ("System", &[
        ("/status", "overview"), ("/help", "help"), ("/reboot", "reboot"), ("/backup", "backups"),
        ("/ca", "CA certificates"), ("/network", "network"), ("/swarm", "swarm (experimental)"), ("/qnm", "QNM (experimental)"), ("/update", "OS update"),
        ("/web-token", "access token"), ("/theme", "theme"), ("/font", "font"), ("/license", "license"), ("/login", "console login"), ("/lock", "lock consoles"), ("/feedback-loop", "experimental"),
    ]),
];

/// localStorage key: the EXPANDED sidebar groups, comma-joined titles.
/// Groups start collapsed (William's call after the wave's E2E); the
/// operator expands what they use and the browser remembers it — so a
/// group added later also starts collapsed instead of springing open.
const NAV_OPEN_KEY: &str = "embra-nav-open";

/// localStorage key: the sidebar tab the operator left open.
const NAV_TAB_KEY: &str = "embra-nav-tab";

/// The sidebar's two tabs: the command list, and the tool calls.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NavTab {
    Commands,
    Tools,
}

fn load_tab() -> NavTab {
    let stored = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(NAV_TAB_KEY).ok().flatten());
    match stored.as_deref() {
        Some("tools") => NavTab::Tools,
        _ => NavTab::Commands,
    }
}

fn save_tab(tab: NavTab) {
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.set_item(NAV_TAB_KEY, if tab == NavTab::Tools { "tools" } else { "commands" });
    }
}

/// A field in a command's parameter modal.
struct Field {
    label: &'static str,
    ph: &'static str,
    req: bool,
    secret: bool,
    /// Non-empty → render a `<select>` of these; empty → text input.
    choices: &'static [&'static str],
}

/// A command that needs input before it can be submitted.
struct Spec {
    cmd: &'static str,
    title: &'static str,
    note: &'static str,
    /// Separator between multiple field values on the command line.
    join: &'static str,
    /// Guided: after injecting, focus the console + show the banner so
    /// the operator answers the brain's follow-up prompts there.
    guided: bool,
    fields: &'static [Field],
}

const fn t(label: &'static str, ph: &'static str, req: bool) -> Field {
    Field { label, ph, req, secret: false, choices: &[] }
}
const fn sel(label: &'static str, choices: &'static [&'static str], req: bool) -> Field {
    Field { label, ph: "", req, secret: false, choices }
}

// Choices beginning with '(' are sentinels → treated as "no argument"
// (e.g. show current status) rather than a literal value.
/// What the pickers offer: images, text by type, the text extensions
/// browsers leave untyped (`.md` comes with an empty type), and the
/// documents the brain reads (and the two it refuses by name, `.doc` and
/// `.ppt`, so that its sentence reaches the operator). Mirrored by
/// `embra-term.js` for drops and pastes and by the chat composer.
pub const ACCEPT: &str = "image/*,text/*,application/json,.md,.markdown,.txt,.csv,.json,.jsonl,.yaml,.yml,.toml,.pdf,.docx,.docm,.dotx,.dotm,.xlsx,.xlsm,.xltx,.xltm,.xlsb,.xls,.pptx,.pptm,.ppsx,.ppsm,.potx,.potm,.odt,.ott,.ods,.ots,.odp,.otp,.doc,.ppt,.pem,.crt";

/// What an uploaded certificate file asks for: not an attachment to a
/// message, but the `/ca import` of the file where it landed, which shows
/// the certificate and writes nothing. `None` for any other file. The path
/// is the one the upload answered with, shown from the workspace's root.
/// `embra-term.js` has the same rule for a drop on the terminal
/// (`embraCertificateCommand`).
pub fn certificate_import_command(file_name: &str, stored_path: &str) -> Option<String> {
    let lower = file_name.to_ascii_lowercase();
    if !(lower.ends_with(".pem") || lower.ends_with(".crt")) || stored_path.is_empty() {
        return None;
    }
    let shown = stored_path.strip_prefix("/embra/workspace/").unwrap_or(stored_path);
    Some(format!("/ca import {shown}"))
}

/// The `/backup` form's action that is the page's own: it opens the file
/// picker and streams the file to `PUT /api/backups/<name>`. Nothing is
/// typed into the console: the upload needs neither the console nor the
/// brain, so it works whatever stage the machine is in, the first-boot
/// wizard and Learning Mode among them.
const BACKUP_UPLOAD: &str = "upload";
/// What the backup picker offers: a download of `GET /api/backups/<name>`
/// is `<name>.tar.gz`.
const BACKUP_ACCEPT: &str = ".gz,.tgz,application/gzip,application/x-gzip";
/// The `/native` form's action that is the page's own (experimental): it
/// opens the file picker and streams one of a model's two files (the model,
/// or what it reads images through) to `PUT /api/models/<id>`, for a machine
/// that cannot reach the catalogue's source. Nothing is typed into the
/// console, so it works whatever stage the machine is in, the first-boot
/// wizard among them.
const NATIVE_IMPORT: &str = "import";
/// What the model picker offers: the catalogue's files are GGUF.
const MODEL_ACCEPT: &str = ".gguf";

/// The name a backup is uploaded under: the one the operator typed, or the
/// file's own without its `.tar.gz`, without the ` (1)` a browser adds to a
/// second download, and with every character a backup's name cannot hold
/// (anything but letters, digits, `_`, `.` and `-`) turned into a `-`. The
/// machine checks the name again and refuses what it does not take.
pub fn backup_name_for(file_name: &str, typed: &str) -> String {
    let typed = typed.trim();
    if !typed.is_empty() {
        return typed.to_string();
    }
    let lower = file_name.to_ascii_lowercase();
    let stem_len = [".tar.gz", ".tgz", ".gz"]
        .iter()
        .find(|ext| lower.ends_with(**ext))
        .map_or(file_name.len(), |ext| file_name.len() - ext.len());
    let mut stem = file_name[..stem_len].trim();
    // "name (1)": the copy mark of a second download.
    if let Some((before, mark)) = stem.rsplit_once(" (")
        && mark.strip_suffix(')').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        stem = before.trim_end();
    }
    let mut name = String::new();
    for c in stem.chars() {
        let keep = c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
        if name.is_empty() && !c.is_ascii_alphanumeric() {
            continue; // a name starts with a letter or a digit
        }
        if keep {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name: String = name.chars().take(80).collect();
    let name = name.trim_end_matches('-');
    let name = name.strip_suffix(".partial").unwrap_or(name);
    if name.is_empty() { "upload".to_string() } else { name.to_string() }
}

const SPECS: &[Spec] = &[
    Spec { cmd: "/new", title: "New session", note: "Creates and switches to it.",
        join: " ", guided: false,
        fields: &[t("Session name", "my-session", true)] },
    Spec { cmd: "/switch", title: "Switch session", note: "Attach to an existing session.",
        join: " ", guided: false,
        fields: &[t("Session name", "existing-session", true)] },
    Spec { cmd: "/iter-cap", title: "Tool iteration cap",
        note: "Blank = show current. 'reset' = restore default.",
        join: " ", guided: false,
        fields: &[t("Max iterations (1–1000) / reset", "blank = show current", false)] },
    Spec { cmd: "/backup", title: "Backups of STATE and DATA",
        note: "A snapshot or a restore runs at the next boot, before the database starts. Blank = what is scheduled and how many backups there are; create schedules a snapshot; restore asks for a typed confirmation in the console. upload takes a backup's .tar.gz from this browser (one downloaded from this machine or another): it is checked as it arrives, then listed and restored like any other.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(status)", "create", "list", "restore", "delete", BACKUP_UPLOAD], false),
            t("Label (create) or name (restore, delete, upload)", "blank = manual; for an upload, the file's name", false)] },
    Spec { cmd: "/ca", title: "Certificate authorities",
        note: "Blank = the certificate authorities this machine trusts beside the public ones: the image's and the ones on its STATE. import reads a certificate from a URL, or from a file uploaded here (drop a .pem or .crt on the terminal), and shows it; nothing is written. Given its SHA-256 as well, it imports that certificate: the brain trusts it at once, git and the OS updater after the next boot. Compare the SHA-256 with the one the certificate's owner shows before you give it. remove takes one of STATE's files. Works before the first session too, so a provider gateway's authority goes in ahead of the provider's setup.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(list)", "import", "remove"], false),
            t("Source (import): a URL or uploads/<file>; file (remove)", "https://gateway.example:8787/ca.pem · uploads/ca.pem", false),
            t("SHA-256 (import, to write it)", "sha256:AB:CD:… as the owner shows it", false)] },
    Spec { cmd: "/network", title: "Network",
        note: "Blank = the network cards with their links and addresses, the default route, the resolvers and the machine's name. static gives a card an address of its own, for a network without DHCP: the card, then the address with its prefix, a gateway and resolvers; dhcp puts the card back on DHCP. hostname names the machine (auto = the name a DHCP server assigns, or embraos). time names the time servers the clock is checked against every hour and when the network returns: your own, default (a DHCP lease's, then time.cloudflare.com) or off. wifi shows the Wi-Fi card, the network it is on and the ones in range; 'join <name> --key' with the passphrase in the last field stores a network ('join <name> --open' for one without), 'forget <name>' takes one away, 'country US' sets the regulatory domain. mdns on (experimental) makes the machine answer to its name under .local and announces its consoles: the web console's CA is issued again once to admit the name, so a browser that imported it imports it once more. A setting is applied within a few seconds; one made for the card this console is open through moves the console to the new address.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(show)", "static", "dhcp", "hostname", "time", "wifi", "mdns"], false),
            t("Card (static, dhcp), name (hostname), servers (time), Wi-Fi's words (wifi) or on|off (mdns)", "eth0 · orrery · auto · 192.0.2.1 · default · off · join Home Net --key · forget Home Net · country US · on", false),
            t("Address/prefix [gateway] [dns server ...] (static)", "192.168.1.50/24 192.168.1.1 dns 192.168.1.1", false),
            Field { label: "Wi-Fi passphrase (wifi: after 'join <name> --key' above)", ph: "8 to 63 characters",
                req: false, secret: true, choices: &[] }] },
    Spec { cmd: "/update", title: "OS update",
        note: "Blank = check the release published at the update source against this one (the manifest's signature is verified first). apply writes it into the inactive slot and stages it for the next boot; status shows both slots; rollback makes the other slot the default; source shows, sets or resets your own source; auto shows, or turns on or off, the check the brain runs by itself a few minutes after boot and once a day. A check and an apply take --tag <v…>, one release of a GitHub releases source in place of the latest; apply takes --allow-downgrade for an older release or another build of this version.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(check)", "apply", "status", "rollback", "source", "auto"], false),
            t("Source URL or 'reset' (source); on or off (auto); options (check, apply)", "https://… · on · off · --tag v… · --allow-downgrade", false)] },
    Spec { cmd: "/show-reasoning", title: "Reasoning panel",
        note: "Toggle the live-reasoning panel.", join: " ", guided: false,
        fields: &[sel("State", &["(show current)", "on", "off", "reset"], false)] },
    Spec { cmd: "/show-tools", title: "Tool rows in the terminal",
        note: "Console-local: how a tool call renders in the terminal — one marker line per call (the web default), the whole call, or nothing. The Tools tab lists every call whatever you pick.",
        join: " ", guided: false,
        fields: &[sel("Mode", &["(show current)", "marker", "full", "off"], false)] },
    Spec { cmd: "/github-token", title: "GitHub token",
        note: "Blank = show status; token 'remove' deletes it. Stored to STATE.", join: " ", guided: false,
        fields: &[Field { label: "Token", ph: "ghp_… or 'remove' (blank = status)",
            req: false, secret: true, choices: &[] }] },
    Spec { cmd: "/git-token", title: "Self-hosted git token",
        note: "Per-host token (GitLab/Gitea). Blank = list hosts; token 'remove' deletes.", join: " ", guided: false,
        fields: &[t("Host", "gitlab.example.com (blank = list)", false),
            Field { label: "Token", ph: "glpat-… or 'remove'",
                req: false, secret: true, choices: &[] }] },
    Spec { cmd: "/ssh-keygen", title: "SSH key pair",
        note: "Blank = generate the ed25519 pair (its comment is the instance's name at embraos), or show the public key when one exists. 'remove' deletes the pair and shows the public key and fingerprint it had; 'rotate' removes it and generates a new one.",
        join: " ", guided: false,
        fields: &[t("(blank) / remove / rotate", "blank = generate or show", false)] },
    Spec { cmd: "/ssh-copy-id", title: "Let the SSH key in on a host",
        note: "Shows the one line to run on the host, as the user the ssh tools are to log in as.", join: " ", guided: false,
        fields: &[t("user@host", "root@<its address> (blank = any host)", false)] },
    Spec { cmd: "/git-setup", title: "Git identity",
        note: "Both blank = show current config.", join: " | ", guided: false,
        fields: &[t("Name", "Ada Lovelace", false), t("Email", "ada@example.com", false)] },
    Spec { cmd: "/provider", title: "Provider",
        note: "Switch the active provider, or show status. native is a model on this machine (experimental): load one first, with /provider --setup native.", join: " ", guided: false,
        fields: &[sel("Action",
            &["(show status)", "anthropic", "gemini", "openai", "ollama", "lm_studio", "native"], false)] },
    Spec { cmd: "/model", title: "Model",
        note: "Anthropic, Gemini or OpenAI: pick a model. Ollama / LM Studio: keep the first choice to pick from the models the server lists. A native model (experimental): pick one, or keep the first choice for the catalogue; a model that is not installed is downloaded first. Inkling 2 Mini and Muse Glimmer 1.5 30B each come with their maker's policy on their use, which is accepted on this machine first (/native terms shows it). Takes effect on your next message.",
        join: " ", guided: false,
        fields: &[sel("Model",
            &["(show, or pick from a list)", "opus-5.6", "opus-5.5", "opus-5", "opus-4.8", "fable-5.2", "fable-5.1", "fable-5",
              "gemini-3.1-pro", "gemini-4-carbon", "gpt-6.3-astra", "qwen3.8-27b", "qwen3.8-27b-bf16", "inkling-2-mini", "qwen4-35b-a3b", "bonsai-2.5-27b", "muse-glimmer-1.5-30b", "muse-glimmer-1.5-30b-bf16"], false)] },
    Spec { cmd: "/local-ai-gateway", title: "Provider gateway",
        note: "Route every provider request through WSDS Local AI Gateway's unified listener. Blank = show. A URL is stored and turned on once the listener answers with its x-local-ai-gateway header; 'on' (checked the same way), 'off' (keeps the URL), 'reset'.",
        join: " ", guided: false,
        fields: &[t("URL / on / off / reset", "http(s)://host:4000 (blank = show)", false)] },
    Spec { cmd: "/attach", title: "Attach an image, a document or a text file",
        note: "Stage an image, a document or a text file for your next message: an uploaded media id or uploads/ path (the Attach button, a drop or a paste does this for you), or any path file_read reaches. Blank = list staged; 'clear' = drop them.",
        join: " ", guided: false,
        fields: &[t("Id or path", "att-… | uploads/notes.md | /embra/workspace/repos/x/shot.png | list | clear", false)] },
    Spec { cmd: "/download", title: "Download a workspace file",
        note: "Hand a workspace file to your browser as a download: absolute under /embra/workspace, or relative to it; regular files up to 12 MiB. The intelligence does the same with file_offer.",
        join: " ", guided: false,
        fields: &[t("Path", "uploads/notes.md | /embra/workspace/reports/weekly.md", false)] },
    Spec { cmd: "/media", title: "Media pane",
        note: "Console-local: show the last image in the TUI media pane, or hide it.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(show last)", "off"], false)] },
    Spec { cmd: "/image-provider", title: "Image generation backend",
        note: "image_generate's backend. Blank = show provider, model and key status; 'gemini' or 'higgsfield' selects that provider's image models (Higgsfield's API is an account of its own at open.higgsfield.ai); 'clear' resets to the defaults.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(show status)", "gemini", "higgsfield", "clear"], false)] },
    Spec { cmd: "/image-provider model", title: "Image model",
        note: "A model of the selected provider. gemini-nano-banana-2.1 is Gemini's default (1K, 2K, 4K; gemini-3-pro-image renders the same sizes); gemini-3.1-flash-image also renders 512; Flash-Lite and 2.5 Flash render 1K only. xai/grok-imagine-image-2.0 is Higgsfield's default (1K, 2K); higgsfield-ai/soul/v2/standard renders 720p and 1080p; ideogram/v4.0 its own size; z-image/turbo 1K and 2K.",
        join: " ", guided: false,
        fields: &[sel("Model", &["gemini-nano-banana-2.1", "gemini-3-pro-image", "gemini-3.1-flash-image", "gemini-3.1-flash-lite-image", "gemini-2.5-flash-image", "xai/grok-imagine-image-2.0", "higgsfield-ai/soul/v2/standard", "ideogram/v4.0", "z-image/turbo"], true)] },
    Spec { cmd: "/image-provider key", title: "Image-generation API key",
        note: "The selected provider's key for image_generate, stored to STATE (0600), never echoed: Gemini's API key, or Higgsfield's key id and key secret joined by a colon. Blank = status; 'remove' deletes it. Without one, Gemini falls back to its LLM key when configured.",
        join: " ", guided: false,
        fields: &[Field { label: "API key", ph: "AIza… or <key id>:<key secret> (blank = status, 'remove' = delete)",
            req: false, secret: true, choices: &[] }] },
    Spec { cmd: "/effort", title: "Effort",
        note: "Set the active provider's effort (next message), or show current. Anthropic default max; Gemini high; OpenAI max; local presets send the value verbatim (Qwen3.8: low/medium/xhigh). A native model (experimental): off answers without thinking first and reset thinks first; Qwen3.8 27B and Ternary Bonsai 2.5 27B take low, medium and xhigh; Qwen4 35B-A3B takes low, high and xhigh; Inkling 2 Mini takes minimal, low, medium, high, xhigh and max, and Muse Glimmer 1.5 30B low, medium, high and xhigh; neither has a switch: off is its least level, at which it still thinks a little.",
        join: " ", guided: false,
        fields: &[sel("Effort",
            &["(show current)", "minimal", "low", "medium", "high", "xhigh", "max", "off", "reset"], false)] },
    Spec { cmd: "/model-wait", title: "Model wait",
        note: "How long embraOS waits while Ollama, LM Studio or a native model sends nothing: before an answer begins, and again between the pieces of it. Blank = show current; a number of minutes sets it for the three of them; 'reset' = the default, 120 minutes. Esc ends a wait.",
        join: " ", guided: false,
        fields: &[t("Minutes / reset", "blank = show current", false)] },
    Spec { cmd: "/native", title: "Native models (experimental)",
        note: "A model that runs on this machine. Blank = the models' files, what is kept loaded, the model server and the job that runs. install downloads a model's two files (the model, and what it reads images through) and checks them; import uploads one of them from this browser, for a machine that cannot reach the source (the machine tells which model's which file it is and checks it); use loads a model, whichever provider leads the session (installing it first when needed; a number of tokens after the model is the context window it is loaded with), and off frees its memory, which is refused while a native model leads; context is the loaded model's window, a number of tokens or reset; a load that takes more memory than the machine has free is told so and made when it is asked for once more; terms shows the licence each model keeps and the policy on its use a model comes with (blank = every model), and accept accepts such a policy on this machine: a model that comes with one is installed, imported and loaded after that; remove deletes a model's files; cancel stops the job that runs.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(show)", "install", NATIVE_IMPORT, "use", "off", "context", "terms", "accept", "remove", "cancel"], false),
            t("Model (install, use, terms, accept, remove), model and tokens (use) or tokens (context)", "qwen3.8-27b · qwen3.8-27b-bf16 · inkling-2-mini · qwen4-35b-a3b · bonsai-2.5-27b · muse-glimmer-1.5-30b · muse-glimmer-1.5-30b-bf16 · qwen3.8-27b 16384 · 32768 · reset", false)] },
    Spec { cmd: "/provider --setup", title: "Provider setup (guided)",
        note: "Pick a provider, then answer the prompts in the console below. native (experimental) asks which model to load.",
        join: " ", guided: true,
        fields: &[sel("Provider",
            &["anthropic", "gemini", "openai", "ollama", "lm_studio", "native"], true)] },
    Spec { cmd: "/sessions delete", title: "Delete a session (guided)",
        note: "The intelligence summarizes it, asks your reason and preserves memories to the KG; then it is soft-deleted (7-day grace) and the deletion recorded as a memory.",
        join: " ", guided: false,
        fields: &[t("Session name", "old-project", true)] },
    Spec { cmd: "/sessions restore", title: "Restore a deleted session",
        note: "Undo a soft delete during its grace period.", join: " ", guided: false,
        fields: &[t("Session name", "old-project", true)] },
    Spec { cmd: "/guardian status", title: "Guardian tool status",
        note: "Build status + log tail for a dynamic tool.", join: " ", guided: false,
        fields: &[t("Tool name", "web_search", true)] },
    Spec { cmd: "/guardian show", title: "Show Guardian tool source",
        note: "Print the stored module source.", join: " ", guided: false,
        fields: &[t("Tool name", "web_search", true)] },
    Spec { cmd: "/guardian approve", title: "Approve a proposed tool",
        note: "Build + enable a tool the intelligence proposed (passed the replicant check).",
        join: " ", guided: false,
        fields: &[t("Tool name", "example_tool", true)] },
    Spec { cmd: "/guardian reject", title: "Reject a proposed tool",
        note: "Discard a pending proposal.", join: " ", guided: false,
        fields: &[t("Tool name", "example_tool", true)] },
    Spec { cmd: "/guardian rebuild", title: "Rebuild Guardian tools",
        note: "For tools an OS update left unloaded, and failed builds. Each is validated and replicant-checked again before it compiles.",
        join: " ", guided: false,
        fields: &[t("Tool name, or --all", "web_search", true)] },
    Spec { cmd: "/guardian delete", title: "Delete Guardian tool",
        note: "Removes manifest, overlay, project, and artifact.", join: " ", guided: false,
        fields: &[t("Tool name", "web_search", true)] },
    Spec { cmd: "/guardian secret", title: "Per-host API secret",
        note: "A header the host adds to every http_request and every websocket handshake to that host on its port (443, or the one in host:port) and to no other port; a tool never sees it. Host blank = list; header 'remove' = forget the host's secrets.",
        join: " ", guided: false,
        fields: &[t("Host", "api.example.com (blank = list)", false),
            t("Header", "Authorization | X-API-Key | remove", false),
            Field { label: "Value", ph: "Bearer … (never echoed)",
                req: false, secret: true, choices: &[] }] },
    Spec { cmd: "/guardian egress", title: "Private hosts the tools may reach",
        note: "The egress allowlist for private addresses; loopback is refused always. Blank = list.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(list)", "allow", "deny"], false),
            t("Host", "gitlab.example.com | 10.0.0.5", false)] },
    Spec { cmd: "/guardian connections", title: "WebSocket connections the tools hold open",
        note: "Blank = the open connections: its id, the tool, the host, how long it has been open and unused. close ends one by its id, or all. A connection is also closed when its host leaves the egress allowlist, its secret is removed or replaced, or its tool is deleted or built again.",
        join: " ", guided: false,
        fields: &[sel("Action", &["(list)", "close"], false),
            t("Id (close)", "ws-3f9a1c2e | all", false)] },
    Spec { cmd: "/guardian key brave", title: "Brave Search API key",
        note: "Enables web_search-capable tools. Blank = show status. Stored to STATE (0600).",
        join: " ", guided: false,
        fields: &[Field { label: "API key", ph: "brave key (blank = status, 'remove' = delete)",
            req: false, secret: true, choices: &[] }] },
];

fn spec_idx(cmd: &str) -> Option<usize> {
    SPECS.iter().position(|s| s.cmd == cmd)
}

fn defaults(spec: &Spec) -> Vec<String> {
    spec.fields.iter()
        .map(|f| f.choices.first().copied().unwrap_or("").to_string())
        .collect()
}

/// Build the command line from a spec + field values. `None` = a required
/// field is empty (caller should reject).
fn build(spec: &Spec, vals: &[String]) -> Option<String> {
    for (f, v) in spec.fields.iter().zip(vals) {
        if f.req && v.trim().is_empty() {
            return None;
        }
    }
    let parts: Vec<String> = spec.fields.iter().zip(vals)
        .map(|(_, v)| {
            let v = v.trim();
            if v.starts_with('(') { String::new() } else { v.to_string() }
        })
        .filter(|v| !v.is_empty())
        .collect();
    Some(if parts.is_empty() {
        spec.cmd.to_string()
    } else {
        format!("{} {}", spec.cmd, parts.join(spec.join))
    })
}

/// Every command as (group, command, hint), globally sorted by command —
/// the ⌘K palette's list.
fn flat() -> Vec<(&'static str, &'static str, &'static str)> {
    let mut v: Vec<(&'static str, &'static str, &'static str)> = GROUPS
        .iter()
        .flat_map(|(g, cs)| cs.iter().map(move |(c, d)| (*g, *c, *d)))
        .collect();
    v.sort_by_key(|(_, c, _)| *c);
    v
}

/// Shared sidebar + palette match rule. `f_lc` is the filter, trimmed and
/// lowercased: empty matches everything, otherwise a case-insensitive
/// substring of the command, its hint, or its group title.
fn cmd_matches(f_lc: &str, group: &str, cmd: &str, hint: &str) -> bool {
    f_lc.is_empty()
        || cmd.to_lowercase().contains(f_lc)
        || hint.to_lowercase().contains(f_lc)
        || group.to_lowercase().contains(f_lc)
}

/// Expanded sidebar groups remembered per browser. Unknown names (a
/// renamed or removed group) are dropped; a first visit or blocked
/// storage (a private window) reads as "all collapsed" with no error.
fn load_expanded() -> Vec<&'static str> {
    let Some(raw) = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(NAV_OPEN_KEY).ok().flatten())
    else {
        return Vec::new();
    };
    raw.split(',')
        .filter_map(|name| GROUPS.iter().map(|(t, _)| *t).find(|t| *t == name.trim()))
        .collect()
}

fn save_expanded(expanded: &[&'static str]) {
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.set_item(NAV_OPEN_KEY, &expanded.join(","));
    }
}

/// Severity-color class for a 0..100 utilization percent.
fn severity_pct(pct: f64) -> &'static str {
    if pct >= 90.0 {
        "danger"
    } else if pct >= 70.0 {
        "warn"
    } else {
        "good"
    }
}

/// Severity for load average — graded relative to logical core count.
fn severity_load(load1: f64, cpu_count: Option<u32>) -> &'static str {
    match cpu_count {
        Some(n) if n > 0 => {
            let n = n as f64;
            if load1 >= 2.0 * n {
                "danger"
            } else if load1 >= n {
                "warn"
            } else {
                "good"
            }
        }
        _ => "good",
    }
}

/// The word a service pill carries beside its dot: nothing while the
/// service is up, and its state otherwise, so that the state is not told by
/// the dot's colour alone.
fn pill_state_word(state: &str) -> &'static str {
    match state {
        "up" => "",
        "off" => "off",
        "fault" => "fault",
        _ => "down",
    }
}

/// Bar+number meter pill — used for CPU and memory utilization.
fn meter_pill(label: impl Into<String>, pct: f64, tooltip: String) -> impl IntoView {
    let label = label.into();
    let sev = severity_pct(pct);
    view! {
        <span class=format!("pill meter {sev}") title=tooltip>
            <span class="meter-name">{label}</span>
            <span class="meter-bar">
                <span class="meter-fill" style=format!("width: {:.0}%", pct.clamp(0.0, 100.0))></span>
            </span>
            <span class="meter-num">{format!("{pct:.0}%")}</span>
        </span>
    }
}

/// The open session's context as a pill: the meter of how much of the
/// model's context window its last request took, or, where the model's
/// server reports no window, its name and the tokens in the meter's own
/// classes.
fn context_pill(context: &crate::status::ContextMeter) -> AnyView {
    let tooltip = context.detail.clone();
    match context.pct() {
        Some(pct) => meter_pill("CTX", pct, tooltip).into_any(),
        None => view! {
            <span class="pill meter" title=tooltip>
                <span class="meter-name">"CTX"</span>
                <span class="meter-num">{context.short()}</span>
            </span>
        }
        .into_any(),
    }
}

/// Compact human-readable byte formatter — picks GB or MB so STATE
/// (typically tens of MB) doesn't render as "0.0 GB".
fn fmt_compact_bytes(b: u64) -> String {
    let gb = b as f64 / 1_073_741_824.0;
    let mb = b as f64 / 1_048_576.0;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else if mb >= 1.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{b} B")
    }
}

/// Tooltip for a filesystem pill — matches the MEM pill's
/// "X / Y used on /path" shape.
fn fs_tooltip(used: Option<u64>, total: Option<u64>, mount: &str) -> String {
    let used = used.unwrap_or(0);
    let total = total.unwrap_or(0);
    format!(
        "{} / {} used on {mount}",
        fmt_compact_bytes(used),
        fmt_compact_bytes(total)
    )
}

/// A GPU's pill's name: `GPU` on a machine with one, `GPU0`, `GPU1`… on a
/// machine with several, in the order the meter sends them (PCI order).
fn gpu_label(index: usize, count: usize) -> String {
    if count == 1 { "GPU".to_string() } else { format!("GPU{index}") }
}

/// A GPU's pill's tooltip: its name where the driver gives one, the driver
/// and the PCI address, its memory where the driver says, and the word
/// `asleep` for one that was not read.
fn gpu_tooltip(gpu: &crate::status::GpuMetric) -> String {
    let mut parts = Vec::new();
    if let Some(name) = gpu.name.as_deref().filter(|n| !n.is_empty()) {
        parts.push(name.to_string());
    }
    parts.push(format!("{} at {}", gpu.driver, gpu.id));
    if gpu.asleep {
        parts.push("asleep (not read, so as not to wake it)".to_string());
    }
    if let (Some(used), Some(total)) = (gpu.vram_used_bytes, gpu.vram_total_bytes) {
        parts.push(format!("VRAM {} / {}", fmt_compact_bytes(used), fmt_compact_bytes(total)));
    }
    if let (Some(used), Some(total)) = (gpu.gtt_used_bytes, gpu.gtt_total_bytes) {
        parts.push(format!("GTT {} / {}", fmt_compact_bytes(used), fmt_compact_bytes(total)));
    }
    parts.join(" · ")
}

/// A GPU's pill: the meter of how busy it is, or, for a GPU asleep or not
/// yet read twice, its name and a word in the meter's own classes.
fn gpu_pill(label: String, gpu: &crate::status::GpuMetric) -> AnyView {
    let tooltip = gpu_tooltip(gpu);
    match (gpu.asleep, gpu.busy_pct) {
        (false, Some(pct)) => meter_pill(label, pct, tooltip).into_any(),
        (asleep, _) => {
            let word = if asleep { "asleep" } else { "…" };
            view! {
                <span class="pill meter" title=tooltip>
                    <span class="meter-name">{label}</span>
                    <span class="meter-num">{word}</span>
                </span>
            }
            .into_any()
        }
    }
}

/// Dot pill for load average — no bar (load has no natural ceiling),
/// just the 1-minute value with severity color relative to core count.
fn load_pill(load1: f64, load5: f64, load15: f64, cpu_count: Option<u32>) -> impl IntoView {
    let sev = severity_load(load1, cpu_count);
    let tooltip = match cpu_count {
        Some(n) => format!("1m {load1:.2}  5m {load5:.2}  15m {load15:.2}  ({n} cores)"),
        None => format!("1m {load1:.2}  5m {load5:.2}  15m {load15:.2}"),
    };
    view! {
        <span class=format!("pill load {sev}") title=tooltip>
            <span class="dot"></span>
            <span class="meter-num">{format!("LOAD {load1:.2}")}</span>
        </span>
    }
}

/// Whether a standing is a member's whose console takes no message.
fn member_in_epoch(standing: &embra_tools_core::swarm_page::Standing) -> bool {
    embra_tools_core::swarm_page::console_is_the_swarms(standing)
}

#[component]
pub fn App() -> impl IntoView {
    let status = use_status();
    // The display console of a member goes to the swarm page by itself,
    // once for an epoch: its operator's own way back (the display's menu
    // there) is kept for that epoch.
    if crate::kiosk() {
        let held = embra_tools_core::swarm_page::held_epoch(&crate::search());
        let going = StoredValue::new(false);
        Effect::new(move |_| {
            use embra_tools_core::swarm_page::{Go, console_display_goes, display_extra};
            let goes = status.with(|status| console_display_goes(status.swarm.as_ref(), held.as_deref()));
            if goes == Go::ToSwarm && !going.get_value() {
                going.set_value(true);
                crate::login::kiosk_go("swarm", &display_extra(true, ""));
            }
        });
    }
    let role = RwSignal::new(("observer".to_string(), "none".to_string()));
    let palette_open = RwSignal::new(false);
    // Hidden file input behind the 📎 topbar button (media wave).
    let attach_input = NodeRef::<leptos::html::Input>::new();
    // Hidden file input behind the /backup form's upload action, and the
    // name typed in the form for the file it picks (blank = the file's own).
    let backup_input = NodeRef::<leptos::html::Input>::new();
    let backup_as = RwSignal::new(String::new());
    // Hidden file input behind the /native form's import action.
    let model_input = NodeRef::<leptos::html::Input>::new();
    let filter = RwSignal::new(String::new());
    // Parameter modal: Some(spec index) when open.
    let modal = RwSignal::new(None::<usize>);
    let vals = RwSignal::new(Vec::<String>::new());
    // Guidance banner after launching a guided (brain-driven) flow.
    let guide = RwSignal::new(false);
    // Multi-line editor (/ml): a textarea overlay, mutually exclusive
    // with the parameter modal.
    let editor_open = RwSignal::new(false);
    let editor_text = RwSignal::new(String::new());
    // True when the editor was opened by /guardian-define: submit routes
    // to the brain's `/guardian define` path instead of a user message.
    let editor_guardian = RwSignal::new(false);
    // Takeover confirmation. Replaces the native `window.confirm()` with
    // an in-app sheet (centred modal on desktop; mobile work picks up
    // the bottom-sheet variant in the chat UI branch).
    let takeover_open = RwSignal::new(false);
    let theme_open = RwSignal::new(false);
    let font_open = RwSignal::new(false);
    // Sidebar: expanded groups (remembered per browser; everything starts
    // collapsed) + the filter box.
    let expanded = RwSignal::new(load_expanded());
    let nav_filter = RwSignal::new(String::new());
    // The sidebar's tabs and the Tools tab's state: the calls (`/ws/tools`
    // plus the record), the feed's state, whether the record has more,
    // the tool the brain is running (from the activity strip's feed), and
    // the call open in the sheet, by its key.
    let tab = RwSignal::new(load_tab());
    let tool_calls = RwSignal::new(Vec::<ToolCall>::new());
    let tools_online = RwSignal::new(false);
    let more_available = RwSignal::new(false);
    let running_tool = RwSignal::new(None::<String>);
    let tool_open = RwSignal::new(None::<String>);

    let open_modal = move |i: usize| {
        vals.set(defaults(&SPECS[i]));
        modal.set(Some(i));
    };
    // Click handler shared by nav + palette: /ml opens the multi-line
    // editor; a command that needs a value opens its modal; everything
    // else injects straight away.
    let dispatch = move |c: &'static str| {
        if c == "/ml" || c == "/guardian-define" {
            editor_guardian.set(c == "/guardian-define");
            editor_text.set(String::new());
            modal.set(None); // mutual exclusivity
            editor_open.set(true);
            return;
        }
        // The theme is chosen in a picker, which stores it through the web
        // console and types nothing: it works for a browser that observes,
        // while a turn runs and before the first session.
        if c == "/theme" {
            modal.set(None);
            theme_open.set(true);
            return;
        }
        // The font and the size the same way.
        if c == "/font" {
            modal.set(None);
            font_open.set(true);
            return;
        }
        match spec_idx(c) {
            Some(i) => open_modal(i),
            None => term::run_command(c),
        }
    };
    // Editor submit: send the body verbatim as one message (trailing
    // newlines stripped, matching the embra-desktop structured editor),
    // then reset + close. Empty / all-newline → close, send nothing.
    let submit_editor = move || {
        let body = editor_text.get();
        let trimmed = body.trim_end_matches('\n');
        if !trimmed.is_empty() {
            if editor_guardian.get() {
                term::send_guardian_define(trimmed);
            } else {
                term::send_multiline(trimmed);
            }
        }
        editor_text.set(String::new());
        editor_open.set(false);
        editor_guardian.set(false);
    };

    Effect::new(move |_| {
        term::init("embra-term");
        term::on_role(move |r, o| role.set((r, o)));
        tools::start_ws(tool_calls, tools_online, more_available);
        // A `⚙ #n` marker clicked in the terminal: show the Tools tab and
        // open the newest call with that number (a number is per boot, so
        // an older boot's read-back record loses to the live call).
        tools::on_marker_click(move |seq| {
            let key = tool_calls.with_untracked(|l| {
                l.iter().filter(|c| c.seq == seq).max_by_key(|c| c.started_at_ms).map(ToolCall::key)
            });
            if let Some(key) = key {
                tab.set(NavTab::Tools);
                save_tab(NavTab::Tools);
                tool_open.set(Some(key));
            }
        });

        if let Some(win) = web_sys::window() {
            let cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
                move |ev: web_sys::KeyboardEvent| {
                    let k = ev.key();
                    if (ev.ctrl_key() || ev.meta_key()) && k == "k" {
                        ev.prevent_default();
                        palette_open.update(|b| *b = !*b);
                    } else if k == "Escape" {
                        palette_open.set(false);
                        modal.set(None);
                        editor_open.set(false);
                        takeover_open.set(false);
                        theme_open.set(false);
                        font_open.set(false);
                        tool_open.set(None);
                    }
                },
            );
            let _ = win.add_event_listener_with_callback(
                "keydown",
                cb.as_ref().unchecked_ref(),
            );
            cb.forget();
        }
    });

    // Return focus to the xterm pane on the any-modal-open → all-closed
    // transition, so the user can start typing immediately after closing
    // a modal (submit, Cancel, Escape, or backdrop click). prev=None on
    // initial mount → no steal on first paint.
    Effect::new(move |prev: Option<bool>| {
        let any_open = palette_open.get()
            || modal.get().is_some()
            || editor_open.get()
            || takeover_open.get()
            || theme_open.get()
            || font_open.get()
            || tool_open.get().is_some();
        if prev == Some(true) && !any_open {
            term::focus();
        }
        any_open
    });

    view! {
        <div class="shell">
            <div class="topbar">
                <div class="brand">
                    <img class="logo" src="/assets/embra-logo.png" alt="embraOS" />
                    <span class="wordmark">"embraOS"</span>
                    <span class="ver">
                        {move || status.get().version
                            .map(|v| format!("v{v}"))
                            .unwrap_or_else(|| "console".into())}
                    </span>
                </div>
                // The activity strip owns the flexible middle; `.role`
                // stays right-aligned. Guided provider setup is in the
                // sidebar's Model group and the ⌘K palette.
                <crate::activity::ActivityStrip running=running_tool />
                <div class="role">
                    {move || {
                        let (r, o) = role.get();
                        if r == "writer" {
                            view! { <span class="badge writer">"● Writer"</span> }
                                .into_any()
                        } else {
                            view! {
                                <>
                                    <span class="badge observer">
                                        {format!("○ Read-only · operator {o}")}
                                    </span>
                                    <button class="btn"
                                        on:click=move |_| takeover_open.set(true)>
                                        "Take control"
                                    </button>
                                </>
                            }.into_any()
                        }
                    }}
                    <button class="btn ghost"
                        on:click=move |_| palette_open.update(|b| *b = !*b)>
                        "⌘ Commands"
                    </button>
                    // The swarm page (embraOS-Epoch-Swarm, experimental), on
                    // its own port of this machine. The display console
                    // follows no link to another port: the stylesheet takes
                    // this one away there.
                    {move || status.with(crate::swarm::url_from_console).map(|url| view! {
                        <a class="btn ghost to-swarm" href=url title="The Epoch Swarm page (experimental), on its own port of this machine">"Epoch Swarm"</a>
                    })}
                    // The console login's Lock: every console locks, this
                    // one included, at a question too and with the brain
                    // away (it is embra-web's `POST /api/lock`).
                    {use_context::<crate::login::LoginSet>().is_some_and(|s| s.0).then(|| view! {
                        <button class="btn ghost" title="Lock every console now: each asks for the console passphrase"
                            on:click=move |_| crate::login::lock_now()>
                            "Lock"
                        </button>
                    })}
                    // Media wave: pick an image, a document or a text file → upload →
                    // `/attach <id|path>` typed into the console. Drop/paste
                    // on the terminal do the same (embra-term.js).
                    <button class="btn ghost"
                        title="Attach an image, a document or a text file (or drop / paste one on the terminal)"
                        on:click=move |_| {
                            if let Some(el) = attach_input.get() {
                                el.click();
                            }
                        }>
                        // The paperclip in a span of its own: the display
                        // console has no font that draws it and hides it.
                        <span class="emoji">"📎"</span>" Attach"
                    </button>
                    <input node_ref=attach_input type="file" accept=ACCEPT multiple
                        style="display:none"
                        on:change=move |_| {
                            if let Some(el) = attach_input.get() {
                                let input_el: &web_sys::HtmlInputElement = &el;
                                if let Some(files) = input_el.files() {
                                    term::upload_files(&files);
                                }
                                input_el.set_value("");
                            }
                        } />
                    // A backup's way back: picked through the /backup form's
                    // upload action, streamed by embra-term.js.
                    <input node_ref=backup_input type="file" accept=BACKUP_ACCEPT
                        style="display:none"
                        on:change=move |_| {
                            if let Some(el) = backup_input.get() {
                                let input_el: &web_sys::HtmlInputElement = &el;
                                if let Some(file) = input_el.files().and_then(|f| f.get(0)) {
                                    let name = backup_name_for(&file.name(), &backup_as.get_untracked());
                                    term::upload_backup(&file, &name);
                                }
                                input_el.set_value("");
                            }
                        } />
                    // A native model's file (experimental): picked through the
                    // /native form's import action, streamed by embra-term.js.
                    <input node_ref=model_input type="file" accept=MODEL_ACCEPT
                        style="display:none"
                        on:change=move |_| {
                            if let Some(el) = model_input.get() {
                                let input_el: &web_sys::HtmlInputElement = &el;
                                if let Some(file) = input_el.files().and_then(|f| f.get(0)) {
                                    term::upload_model(&file);
                                }
                                input_el.set_value("");
                            }
                        } />
                    <button class="btn ghost mobile-toggle"
                        title="Switch to mobile chat view"
                        on:click=move |_| {
                            if let Some(win) = web_sys::window() {
                                if let Ok(Some(ls)) = win.local_storage() {
                                    let _ = ls.set_item("embra-mode", "chat");
                                }
                                let _ = win.location().reload();
                            }
                        }>
                        "↗ mobile"
                    </button>
                </div>
            </div>

            <div class="nav">
                // Two tabs in the fixed column (248 px times the page's
                // scale, `/font size`): the command list and the tool calls.
                // Switching never changes the column's width, so the
                // terminal never resizes.
                <div class="nav-tabs" role="tablist">
                    <button class="nav-tab" role="tab"
                        class:active=move || tab.get() == NavTab::Commands
                        on:click=move |_| { tab.set(NavTab::Commands); save_tab(NavTab::Commands); }>
                        "Commands"
                    </button>
                    <button class="nav-tab" role="tab"
                        class:active=move || tab.get() == NavTab::Tools
                        on:click=move |_| { tab.set(NavTab::Tools); save_tab(NavTab::Tools); }>
                        "Tools"
                        // This boot's calls: the highest live call number, which
                        // is the brain's per-boot counter and the newest `⚙ #n`
                        // marker. The record rows are history and count for nothing;
                        // the list's length read 100 at every boot.
                        {move || {
                            let n = tool_calls.with(|l| tools::calls_this_boot(l));
                            (n > 0).then(|| view! { <span class="count">{n}</span> })
                        }}
                        {move || running_tool.get().is_some().then(|| view! { <span class="run-dot"></span> })}
                    </button>
                </div>
                {move || (tab.get() == NavTab::Tools).then(|| view! {
                    <ToolsTab calls=tool_calls online=tools_online more=more_available
                        running=running_tool tool_open=tool_open />
                })}
                {move || (tab.get() == NavTab::Commands).then(|| view! {
                <input class="nav-filter" type="text" placeholder="Filter commands…"
                    prop:value=move || nav_filter.get()
                    on:input=move |e| nav_filter.set(event_target_value(&e))
                    on:keydown=move |e: leptos::ev::KeyboardEvent| {
                        if e.key() == "Escape" { nav_filter.set(String::new()); }
                    } />
                // Groups in curated order, collapsed by default. Each is a
                // native <details>; its `open` FOLLOWS the signal (a filter
                // force-opens every group that has a match without touching
                // the remembered state)
                // and the summary click is intercepted below — no `toggle`
                // listener, because `toggle` also fires for script-driven
                // `open` changes and would clobber what the operator chose.
                {move || {
                    let f = nav_filter.get().trim().to_lowercase();
                    let filtering = !f.is_empty();
                    GROUPS.iter().filter_map(|(title, cmds)| {
                        let title: &'static str = title;
                        let rows: Vec<(&'static str, &'static str)> = cmds.iter().copied()
                            .filter(|(c, d)| cmd_matches(&f, title, c, d))
                            .collect();
                        (!rows.is_empty()).then(|| view! {
                            <details class="nav-group"
                                open=move || filtering || expanded.with(|v| v.contains(&title))>
                                <summary on:click=move |ev: leptos::ev::MouseEvent| {
                                    ev.prevent_default(); // cancel the native toggle
                                    if filtering {
                                        return;
                                    }
                                    expanded.update(|v| {
                                        if let Some(i) = v.iter().position(|t| *t == title) {
                                            v.remove(i);
                                        } else {
                                            v.push(title);
                                        }
                                    });
                                    save_expanded(&expanded.get_untracked());
                                }>{title}</summary>
                                {rows.into_iter().map(|(c, d)| view! {
                                    <button class="cmd" on:click=move |_| dispatch(c)>
                                        {c}" "<code>{d}</code>
                                    </button>
                                }).collect_view()}
                            </details>
                        })
                    }).collect_view()
                }}
                })}
            </div>

            <div class="main">
                // The call the operator opened from the Tools tab or a
                // terminal marker: a sheet over the left part of the
                // terminal, which keeps its size.
                <ToolSheet calls=tool_calls tool_open=tool_open />
                // Service + meter pills own this full-width strip (moved out
                // of the 52 px top bar 2026-09-17 — they need the room, and
                // the guided-setup control needed none). Rendered from the
                // same 5-s /api/status poll; a `provider` pill appears once
                // the brain has probed the active LLM endpoint, and a
                // `local-ai-gateway` pill while a provider gateway is stored
                // (`off` is a choice, shown grey, never red).
                <div class="pills status-strip">
                    {move || status.get().services.into_iter().map(|s| {
                        let cls = match s.state.as_str() {
                            "up" => "pill up",
                            "off" => "pill off",
                            _ => "pill down",
                        };
                        // The dot's colour says the state, and so does a word
                        // for a state that is not `up`.
                        let word = pill_state_word(&s.state);
                        view! {
                            <span class=cls title=s.detail.clone()>
                                <span class="dot"></span>{s.name}
                                {(!word.is_empty()).then(|| view! { <span class="pill-state">{word}</span> })}
                            </span>
                        }
                    }).collect_view()}
                    // The open session's context, first of the meters: it
                    // is there whether or not the machine's own are.
                    {move || status.with(|status| status.context.as_ref().map(context_pill))}
                    {move || {
                        let sys = status.get().system?;
                        let cpu = sys.cpu_pct.map(|pct| meter_pill(
                            "CPU", pct,
                            "CPU across all cores (5 s average)".to_string(),
                        ));
                        let mem = sys.mem_pct.map(|pct| {
                            let used = sys.mem_used_bytes.unwrap_or(0);
                            let total = sys.mem_total_bytes.unwrap_or(0);
                            meter_pill("MEM", pct, format!(
                                "{:.1} GB / {:.1} GB used",
                                used as f64 / 1_073_741_824.0,
                                total as f64 / 1_073_741_824.0,
                            ))
                        });
                        let data = sys.data_pct.map(|pct| meter_pill(
                            "DATA", pct,
                            fs_tooltip(sys.data_used_bytes, sys.data_total_bytes, "/embra/data"),
                        ));
                        let state_fs = sys.state_pct.map(|pct| meter_pill(
                            "STATE", pct,
                            fs_tooltip(sys.state_used_bytes, sys.state_total_bytes, "/embra/state"),
                        ));
                        let load = sys.load1.map(|l1| load_pill(
                            l1,
                            sys.load5.unwrap_or(0.0),
                            sys.load15.unwrap_or(0.0),
                            sys.cpu_count,
                        ));
                        let count = sys.gpus.len();
                        let gpus = sys.gpus.iter().enumerate()
                            .map(|(i, gpu)| gpu_pill(gpu_label(i, count), gpu))
                            .collect_view();
                        Some(view! { <>{cpu}{mem}{gpus}{data}{state_fs}{load}</> })
                    }}
                                </div>
                // This instance is a member of an epoch whose work goes on
                // here: its conversation is the swarm's, and the console
                // takes no message. Said here, where a message would be
                // typed, and only while the brain holds one: not while the
                // epoch is paused or this instance's swarm turns are held.
                {move || status.with(|status| status.swarm.as_ref().is_some_and(member_in_epoch)).then(|| view! {
                    <div class="banner">
                        <span>
                            "This instance is a member of an epoch (embraOS-Epoch-Swarm, experimental): its conversation is the epoch's and                              the swarm writes it. A message typed here is not taken while the epoch's work goes on here; commands still run.                              /swarm pause holds this instance's swarm turns, and the Epoch Swarm page shows the epoch."
                        </span>
                    </div>
                })}
                {move || guide.get().then(|| view! {
                    <div class="banner">
                        <span>
                            "→ Setup started — answer the prompts in the console below \
                             (arrow keys + Enter for selectors)."
                        </span>
                        <button class="btn ghost" on:click=move |_| guide.set(false)>
                            "Dismiss"
                        </button>
                    </div>
                })}
                <div class="term-wrap"><div id="embra-term"></div></div>
                <div class="term-hint">
                    "Live embraOS console. Buttons inject commands; the console is authoritative."
                </div>
            </div>

            // ── Multi-line editor (/ml) ───────────────────────────────
            {move || editor_open.get().then(|| {
                // Fresh NodeRef per render so .focus() fires on each open.
                // `autofocus` alone is unreliable for dynamically-mounted nodes.
                let textarea_ref = NodeRef::<leptos::html::Textarea>::new();
                textarea_ref.on_load(|el| { let _ = el.focus(); });
                view! {
                <div class="palette-bg" on:click=move |_| editor_open.set(false)>
                    <div class="modal editor"
                        on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                        <div class="m-head">
                            <b>{move || if editor_guardian.get() { "Define Guardian tool" } else { "Multi-line message" }}</b>
                            <code>{move || if editor_guardian.get() { "/guardian-define" } else { "/ml" }}</code>
                        </div>
                        <div class="m-note">
                            {move || if editor_guardian.get() {
                                "Paste a Guardian tool module (// guardian-tool: marker + GUARDIAN_* + fn run). Validated, then built in the background."
                            } else {
                                "Sent as one message. With a line break in it, a leading / or a lone . line is literal; a single line is sent as if typed."
                            }}
                        </div>
                        <div class="m-body">
                            <textarea
                                node_ref=textarea_ref
                                class="ml-input"
                                placeholder="Type or paste a multi-line message…"
                                prop:value=move || editor_text.get()
                                on:input=move |e| editor_text.set(event_target_value(&e))
                                on:keydown=move |e: leptos::ev::KeyboardEvent| {
                                    let k = e.key();
                                    if k == "Enter" && (e.ctrl_key() || e.meta_key()) {
                                        e.prevent_default();
                                        submit_editor();
                                    } else if k == "Escape" {
                                        e.prevent_default();
                                        editor_open.set(false);
                                    }
                                } />
                        </div>
                        <div class="m-actions">
                            <span class="m-hint">
                                "Ctrl+Enter (⌘+Enter) to send · Esc to cancel"
                            </span>
                            <button class="btn ghost"
                                on:click=move |_| editor_open.set(false)>"Cancel"</button>
                            <button class="btn"
                                on:click=move |_| submit_editor()>"Send"</button>
                        </div>
                    </div>
                </div>
                }
            })}

            // ── Parameter modal ───────────────────────────────────────
            {move || modal.get().map(|i| {
                let spec = &SPECS[i];
                // Shared submit path: Run button + Enter on any input/select.
                let submit_modal = move || {
                    // The upload is the page's own action: the picker opens
                    // on this click and the file goes to the machine by
                    // HTTP; the console is not typed into. The form's other
                    // actions are typed, and the brain answers `/backup`
                    // before a session too.
                    if SPECS[i].cmd == "/backup"
                        && vals.with(|v| v.first().map(String::as_str) == Some(BACKUP_UPLOAD))
                    {
                        backup_as.set(vals.with(|v| v.get(1).cloned().unwrap_or_default()));
                        modal.set(None);
                        if term::backup_upload_allowed()
                            && let Some(el) = backup_input.get()
                        {
                            el.click();
                        }
                        return;
                    }
                    // A model's file the same way: the picker, then HTTP.
                    if SPECS[i].cmd == "/native"
                        && vals.with(|v| v.first().map(String::as_str) == Some(NATIVE_IMPORT))
                    {
                        modal.set(None);
                        if term::model_upload_allowed()
                            && let Some(el) = model_input.get()
                        {
                            el.click();
                        }
                        return;
                    }
                    let line = build(&SPECS[i], &vals.get());
                    match line {
                        Some(l) => {
                            term::run_command(&l);
                            if SPECS[i].guided {
                                term::focus();
                                guide.set(true);
                            }
                            modal.set(None);
                        }
                        None => {
                            if let Some(w) = web_sys::window() {
                                let _ = w.alert_with_message(
                                    "Please fill the required field(s).");
                            }
                        }
                    }
                };
                view! {
                    <div class="palette-bg" on:click=move |_| modal.set(None)>
                        <div class="modal"
                            on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                            <div class="m-head">
                                <b>{spec.title}</b>
                                <code>{spec.cmd}</code>
                            </div>
                            <div class="m-note">{spec.note}</div>
                            <div class="m-body">
                                {spec.fields.iter().enumerate().map(|(fi, f)| {
                                    // Fresh refs per render; only fi == 0 wires
                                    // .focus() on mount so the first field grabs
                                    // focus when the modal opens.
                                    let input_ref = NodeRef::<leptos::html::Input>::new();
                                    let select_ref = NodeRef::<leptos::html::Select>::new();
                                    if fi == 0 {
                                        input_ref.on_load(|el| { let _ = el.focus(); });
                                        select_ref.on_load(|el| { let _ = el.focus(); });
                                    }
                                    let label = if f.req {
                                        format!("{} *", f.label)
                                    } else { f.label.to_string() };
                                    let input = if f.choices.is_empty() {
                                        let itype = if f.secret { "password" } else { "text" };
                                        view! {
                                            <input
                                                node_ref=input_ref
                                                type=itype
                                                placeholder=f.ph
                                                prop:value=move || vals.with(|v|
                                                    v.get(fi).cloned().unwrap_or_default())
                                                on:input=move |e| {
                                                    let nv = event_target_value(&e);
                                                    vals.update(|v| if fi < v.len() { v[fi] = nv });
                                                }
                                                on:keydown=move |e: leptos::ev::KeyboardEvent| {
                                                    if e.key() == "Enter" && !e.shift_key() {
                                                        e.prevent_default();
                                                        submit_modal();
                                                    }
                                                } />
                                        }.into_any()
                                    } else {
                                        view! {
                                            <select
                                                node_ref=select_ref
                                                prop:value=move || vals.with(|v|
                                                    v.get(fi).cloned().unwrap_or_default())
                                                on:change=move |e| {
                                                    let nv = event_target_value(&e);
                                                    vals.update(|v| if fi < v.len() { v[fi] = nv });
                                                }
                                                on:keydown=move |e: leptos::ev::KeyboardEvent| {
                                                    if e.key() == "Enter" && !e.shift_key() {
                                                        e.prevent_default();
                                                        submit_modal();
                                                    }
                                                }>
                                                {f.choices.iter().map(|c| view! {
                                                    <option value=*c>{*c}</option>
                                                }).collect_view()}
                                            </select>
                                        }.into_any()
                                    };
                                    view! {
                                        <label class="field">
                                            <span>{label}</span>{input}
                                        </label>
                                    }
                                }).collect_view()}
                            </div>
                            <div class="m-actions">
                                <button class="btn ghost"
                                    on:click=move |_| modal.set(None)>"Cancel"</button>
                                <button class="btn"
                                    on:click=move |_| submit_modal()>"Run"</button>
                            </div>
                        </div>
                    </div>
                }
            })}

            // ── Takeover confirmation sheet ───────────────────────────
            {move || theme_open.get().then(|| view! { <crate::theme::ThemePicker open=theme_open /> })}
            {move || font_open.get().then(|| view! { <crate::font::FontPicker open=font_open /> })}
            {move || takeover_open.get().then(|| view! {
                <div class="palette-bg"
                    on:click=move |_| takeover_open.set(false)>
                    <div class="modal confirm"
                        on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                        <div class="m-head">
                            <b>"Take control of the console?"</b>
                        </div>
                        <div class="m-note">
                            "The current operator becomes read-only."
                        </div>
                        <div class="m-actions">
                            <button class="btn ghost"
                                on:click=move |_| takeover_open.set(false)>"Cancel"</button>
                            <button class="btn"
                                on:click=move |_| {
                                    term::takeover();
                                    takeover_open.set(false);
                                    // The dialog's button held the focus; the
                                    // keyboard goes back to the terminal (on the
                                    // display console nothing else would click it).
                                    term::focus();
                                }>"Take control"</button>
                        </div>
                    </div>
                </div>
            })}

            // ── Command palette ───────────────────────────────────────
            {move || palette_open.get().then(|| {
                // Fresh NodeRef per open; on_load focuses the filter input
                // so the operator can type immediately.
                let palette_input_ref = NodeRef::<leptos::html::Input>::new();
                palette_input_ref.on_load(|el| { let _ = el.focus(); });
                view! {
                    <div class="palette-bg" on:click=move |_| palette_open.set(false)>
                        <div class="palette"
                            on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                            <input
                                node_ref=palette_input_ref
                                placeholder="Type a command…  (Esc to close)"
                                prop:value=move || filter.get()
                                on:input=move |e| filter.set(event_target_value(&e)) />
                            <div class="list">
                                {move || {
                                    let f = filter.get().trim().to_lowercase();
                                    flat().into_iter()
                                        .filter(move |(g, c, d)| cmd_matches(&f, g, c, d))
                                        .map(|(_, c, d)| view! {
                                            <div class="row" on:click=move |_| {
                                                palette_open.set(false);
                                                dispatch(c);
                                            }>
                                                <span>{c}</span><span class="d">{d}</span>
                                            </div>
                                        }).collect_view()
                                }}
                            </div>
                        </div>
                    </div>
                }
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GPU pill is `GPU` on a machine with one and numbered on one with
    /// several.
    #[test]
    fn a_gpu_pill_is_named_gpu_alone_and_numbered_among_several() {
        assert_eq!(gpu_label(0, 1), "GPU");
        assert_eq!((gpu_label(0, 2), gpu_label(1, 2)), ("GPU0".to_string(), "GPU1".to_string()));
    }

    /// The tooltip names the GPU, its driver and PCI address, its memory
    /// where the driver says, and says a sleeping GPU was not read.
    #[test]
    fn a_gpu_pills_tooltip_names_the_gpu_its_memory_and_its_sleep() {
        let amd = crate::status::GpuMetric {
            id: "0000:c5:00.0".into(),
            driver: "amdgpu".into(),
            name: Some("AMD Radeon 8060S".into()),
            busy_pct: Some(12.0),
            vram_used_bytes: Some(1 << 30),
            vram_total_bytes: Some(16 << 30),
            gtt_used_bytes: Some(256 << 20),
            gtt_total_bytes: Some(64 << 30),
            ..Default::default()
        };
        assert_eq!(gpu_tooltip(&amd), "AMD Radeon 8060S · amdgpu at 0000:c5:00.0 · VRAM 1.0 GB / 16.0 GB · GTT 256 MB / 64.0 GB");
        let intel = crate::status::GpuMetric { id: "0000:00:02.0".into(), driver: "i915".into(), busy_pct: Some(3.0), ..Default::default() };
        assert_eq!(gpu_tooltip(&intel), "i915 at 0000:00:02.0", "no memory figures: none said");
        let asleep = crate::status::GpuMetric { id: "0000:03:00.0".into(), driver: "amdgpu".into(), asleep: true, ..Default::default() };
        assert!(gpu_tooltip(&asleep).contains("asleep"));
    }

    /// The `CTX` meter's figures, read from the shape `/api/status` sends:
    /// the share of the model's context window the session's last request
    /// took, and where no window is reported the tokens in a few
    /// characters. A status that names no context has no meter.
    #[test]
    fn the_context_meter_is_a_share_of_the_window_or_the_tokens_alone() {
        use crate::status::{ContextMeter, StatusData};
        let sent = r#"{"tokens":209716,"window":262144,"detail":"The last request of session 'main' was 209716 of the 262144 tokens qwen3.8-27b reads at once (80%)."}"#;
        let meter: ContextMeter = serde_json::from_str(sent).unwrap();
        assert_eq!(meter.pct(), Some(80.0));
        // One token under 80 hundredths is 79, as the tooltip says it and as the roll reads it.
        assert_eq!(ContextMeter { tokens: 209_715, window: Some(262_144), detail: String::new() }.pct(), Some(79.0));
        assert!(meter.detail.starts_with("The last request of session 'main'"));
        // A request the server refused for its size is more than the whole window.
        let over = ContextMeter { tokens: 268_939, window: Some(262_144), detail: String::new() };
        assert_eq!(over.pct(), Some(102.0));
        assert_eq!(severity_pct(over.pct().unwrap()), "danger");
        assert_eq!((severity_pct(69.9), severity_pct(80.0)), ("good", "warn"));

        let bare: ContextMeter = serde_json::from_str(r#"{"tokens":41000,"window":null,"detail":"x"}"#).unwrap();
        assert_eq!((bare.pct(), bare.short()), (None, "41k".to_string()));
        assert_eq!(ContextMeter { tokens: 812, ..Default::default() }.short(), "812");
        assert_eq!(ContextMeter { tokens: 1_240_000, ..Default::default() }.short(), "1.2M");
        assert_eq!(ContextMeter { tokens: 5, window: Some(0), ..Default::default() }.pct(), None, "a window of nothing is none");

        let with: StatusData = serde_json::from_str(&format!(r#"{{"services":[],"context":{sent}}}"#)).unwrap();
        assert_eq!(with.context, Some(meter));
        for without in [r#"{"services":[]}"#, r#"{"services":[],"context":null}"#] {
            assert_eq!(serde_json::from_str::<StatusData>(without).unwrap().context, None, "{without}");
        }
    }

    /// A name the machine takes (embra-web's `valid_backup_name`, and never
    /// an unfinished entry's).
    fn takes(name: &str) -> bool {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && name.len() <= 80
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            && !name.ends_with(".partial")
    }

    #[test]
    fn an_uploaded_backup_is_named_after_its_file_unless_a_name_was_typed() {
        for (file, typed, name) in [
            ("2026-11-12_101200_manual.tar.gz", "", "2026-11-12_101200_manual"),
            ("2026-11-12_101200_manual (1).tar.gz", "", "2026-11-12_101200_manual"),
            ("2026-11-12_101200_pre-v0.24.0-phase2 (12).TAR.GZ", "", "2026-11-12_101200_pre-v0.24.0-phase2"),
            ("board.tgz", "", "board"),
            ("board.gz", "", "board"),
            ("My board, before the re-install.tar.gz", "", "My-board-before-the-re-install"),
            ("  .hidden.tar.gz", "", "hidden"),
            ("crashed.partial.tar.gz", "", "crashed"),
            ("(1).tar.gz", "", "1"),
            ("—.tar.gz", "", "upload"),
            (".tar.gz", "", "upload"),
            ("no-extension", "", "no-extension"),
            ("2026-11-12_101200_manual.tar.gz", "  the-board  ", "the-board"),
            ("whatever.tar.gz", "as typed/even so", "as typed/even so"),
        ] {
            assert_eq!(backup_name_for(file, typed), name, "{file:?} typed {typed:?}");
            if typed.is_empty() {
                assert!(takes(&backup_name_for(file, typed)), "{file:?} gives a name the machine refuses");
            }
        }
        // 80 characters at most, and the cut never ends on the dash of a replaced character.
        let long = backup_name_for(&format!("{} x.tar.gz", "a".repeat(79)), "");
        assert_eq!(long, "a".repeat(79));
        assert!(takes(&backup_name_for(&format!("{}.tar.gz", "b".repeat(200)), "")));
    }

    /// The upload is an action of the `/backup` form, and the page's own:
    /// `build` never sees it (`submit_modal` takes it first), so no
    /// `/backup upload …` line with a file's name is typed into the console.
    /// An uploaded certificate is not attached to a message: the composer
    /// and the terminal are given the command that shows it, which writes
    /// nothing. The picker offers the two extensions.
    #[test]
    fn a_certificate_upload_asks_for_the_import_and_not_the_attach() {
        for (name, path, command) in [
            ("ca.pem", "/embra/workspace/uploads/ca.pem", Some("/ca import uploads/ca.pem")),
            ("Local AI Gateway CA.CRT", "/embra/workspace/uploads/Local AI Gateway CA.CRT", Some("/ca import uploads/Local AI Gateway CA.CRT")),
            ("ca.pem", "uploads/ca-2.pem", Some("/ca import uploads/ca-2.pem")),
            ("notes.md", "/embra/workspace/uploads/notes.md", None),
            ("pem", "/embra/workspace/uploads/pem", None),
            ("ca.pem.txt", "/embra/workspace/uploads/ca.pem.txt", None),
            ("ca.pem", "", None),
        ] {
            assert_eq!(certificate_import_command(name, path).as_deref(), command, "{name}");
        }
        assert!(ACCEPT.ends_with(",.pem,.crt"), "{ACCEPT}");
        let form = &SPECS[spec_idx("/ca").expect("the /ca form")];
        assert_eq!(form.fields[0].choices, &["(list)", "import", "remove"]);
        assert_eq!(build(form, &["(list)".into(), String::new(), String::new()]).as_deref(), Some("/ca"));
        assert_eq!(
            build(form, &["import".into(), "uploads/ca.pem".into(), "sha256:AB:CD".into()]).as_deref(),
            Some("/ca import uploads/ca.pem sha256:AB:CD")
        );
        assert_eq!(build(form, &["remove".into(), "gateway-ca-14312f40.pem".into(), String::new()]).as_deref(), Some("/ca remove gateway-ca-14312f40.pem"));
    }

    /// The import is an action of the `/native` form and the page's own, as
    /// the backup's upload is: the form opens on the status.
    #[test]
    fn the_native_form_offers_the_import_among_its_actions() {
        let spec = SPECS.iter().find(|s| s.cmd == "/native").expect("the /native form");
        assert!(spec.fields[0].choices.contains(&NATIVE_IMPORT));
        assert_eq!(spec.fields[0].choices[0], "(show)", "the form opens on the status, not on the upload");
        assert!(spec.note.contains("import uploads one of them from this browser"), "{}", spec.note);
        // The terms a model comes with are shown and accepted from the form
        // too: an upload of such a model's file is refused until then.
        for action in ["terms", "accept"] {
            assert!(spec.fields[0].choices.contains(&action), "{action}");
            assert_eq!(build(spec, &[action.to_string(), "inkling-2-mini".to_string()]).as_deref(), Some(format!("/native {action} inkling-2-mini").as_str()));
        }
        assert_eq!(build(spec, &["terms".to_string(), String::new()]).as_deref(), Some("/native terms"), "blank = every model");
        assert!(spec.note.contains("accept accepts such a policy on this machine"), "{}", spec.note);
        assert!(spec.note.contains("a model's two files (the model, and what it reads images through)"), "{}", spec.note);
        assert!(spec.title.contains("experimental"));
    }

    #[test]
    fn the_backup_form_offers_the_upload_among_its_actions() {
        let spec = &SPECS[spec_idx("/backup").expect("the /backup form")];
        assert!(spec.fields[0].choices.contains(&BACKUP_UPLOAD));
        assert_eq!(spec.fields[0].choices[0], "(status)", "the form opens on the status, not on the upload");
        assert!(spec.note.contains("upload"));
        assert!(BACKUP_ACCEPT.split(',').any(|ext| ext == ".gz"), "a download is <name>.tar.gz");
    }
}
