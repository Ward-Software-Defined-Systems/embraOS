<p align="center">
  <img src="assets/embraos-banner.png" alt="embraOS" width="100%">
</p>

<p align="center">
  <img src="assets/system-architecture.png" alt="embraOS system architecture — from the platforms it runs on through the firmware, GRUB and the two OS slots, the kernel and embrad to the services and the web, display and serial consoles" width="100%">
</p>

# embraOS

> *I am not the fire. I am the ember that survives it.*

**embraOS** is a Rust operating system for one AI. The image is immutable. The disk boots itself: a GRUB menu, two OS slots with automatic rollback, backups taken from inside the OS, a signed OS update into the inactive slot, and STATE and DATA encrypted under a disk passphrase if the operator chooses. The identity is sealed at first boot and verified by SHA-256 on every subsequent boot. Memory and sessions persist across reboots in a single Rust JSON document database. There is no shell — all interaction goes through the HTTPS web console (the default and primary interface; the URL with the console's access token is printed at boot, and a console passphrase, once set, locks every console) or a serial TUI, functional but preferred for debugging.

[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.20673525.svg)](https://doi.org/10.5281/zenodo.20673525)

<p align="center">
  <img src="assets/embra-web.png" alt="embraOS web console — the activity strip showing the model, the brain and the knowledge graph live, the service and meter pills with the swarm service and mDNS among them, the sidebar's tool calls, and in the console the intelligence's reasoning and its answer on what comes before a new epoch" width="100%">
</p>

<p align="center">
  <img src="assets/epoch-swarm.png" alt="embraOS-Epoch-Swarm's page — an epoch of four instances: its head with the goal and the leader's controls, the picture of the members around the leader, a card for each member, the Wire tab with the leader's poll and a member's answer, and beside it the epoch's session with the leader's tool calls" width="100%">
</p>

<p align="center">
  <img src="assets/kg-multigraph.png" alt="embraOS Knowledge Graph — the sealed identity graph and the memory collections in one multigraph, with the production instance's measured numbers" width="100%">
</p>

**Current Status:** Phase 1 — Stable, closed with `v0.23.0-phase1` (2026-11-01). Phase 2 — In progress, first released as `v0.24.0-phase2` (2026-11-13), latest release `v0.37.0-phase2` (2026-12-22; the working branch is `phase2`): the self-booting A/B disk with GRUB's menu, each installed disk of a machine booting as itself, in-OS backups and restores, signed OS updates from GitHub Releases that bring their release's boot menu, the network on every card (DHCP or a static address, Wi-Fi, a hostname, a clock checked while the OS runs), the drivers of the hypervisors, of wired hardware, of the common Wi-Fi card families and of Intel's, AMD's and NVIDIA's graphics, with their firmware and microcode, the web console on the machine's display with keyboard and mouse, drawn on the card's GPU where the image has its driver, a console login (a passphrase that every console asks for, with an idle lock), disk encryption (STATE and DATA as LUKS2 volumes under a passphrase, converted where they stand from the boot menu or at a clean install), TLS between the OS's services (each under a certificate for its own name, each server taking the callers it lists), turns that survive a failed model call, a restart or a power cut (`/continue`), eight themes and five fonts for the web console, documents the intelligence reads (PDF, Word, Excel, PowerPoint and OpenDocument files, attached by an upload or `/attach`), native models (experimental: a model that runs on the machine itself, on its GPU or its processor), embraOS-Epoch-Swarm (experimental: several instances on one network working toward one goal for the life of an epoch, each keeping the epoch's ledger in a database of its own that the members' databases replicate) and mDNS (experimental: the machine's name under `.local`), image generation on Gemini or Higgsfield, OpenAI's GPT-6.3 Astra as a sixth provider, the license's version 2.1 with its acceptance at the installer and at the first boot, and a UEFI installer ISO for bare metal and the hypervisors ([docs/ROADMAP.md](docs/ROADMAP.md), [docs/CHANGE-LOG.md](docs/CHANGE-LOG.md)).

> **Supported platforms.** embraOS boots on UEFI firmware with Secure Boot off, on x86_64
> and aarch64: from the disk image, from the same disk converted for a hypervisor, or
> installed from the ISO. Validated so far: QEMU on x86_64 Linux, on an Intel Mac and on
> Apple Silicon; VMware ESXi 8.0 U2 (the OVA and the ISO); Microsoft Hyper-V generation 2
> (the VHDX and the ISO); VMware Fusion on Apple Silicon (the ISO); Parallels Desktop 26.5
> on an Intel Mac (the machine it imports and the ISO) and Parallels Desktop on Apple
> Silicon (the ISO); and bare metal on twelve machines so far, among them a GMKtec EVO-X2
> mini PC with an AMD Ryzen AI Max+ 395, an Intel MacBook Pro, two Lenovo ThinkPad
> laptops and a Minisforum mini PC with a hybrid Intel processor. The drivers of
> wired hardware and of the common Wi-Fi card families, with their firmware, and the CPU
> microcode are in the image. The latest release,
> `v0.37.0-phase2`, publishes the installer ISOs (x86_64 and aarch64, one per storage
> engine); the disk image and the hypervisor conversions come from a build. Which
> hypervisors, processors and devices embraOS runs on, and which of them it has been
> run on, is in [docs/VALIDATION-STATUS.md](docs/VALIDATION-STATUS.md).

Phase 2–5 add a full TUI rewrite, an image factory for other hypervisors and bare metal (the A/B slots with rollback, the signed update, the hypervisor and bare-metal drivers with their firmware, the display console, the installer ISO, the console login and disk encryption, and TLS between the OS's services, landed in Phase 2's waves; keys and a TPM for the disk follow) and sovereign intelligence through native LLMs, models that run on the machine itself, and through embraOS-Epoch-Swarm, several instances working toward one goal for the life of an epoch (both experimental); a governed module system with an `embractl` management CLI; a custom kernel; and the custom embraOS-QNM-Core model option with Kubernetes deployment. The roadmap and per-phase delivery status live in **[docs/ROADMAP.md](docs/ROADMAP.md)**.

> **embraOS-Epoch-Swarm — experimental.** Two to sixteen embraOS instances on one network,
> all on one build of embraOS, work toward one goal for the life of an epoch. One leads, and its operator works there;
> the others are members. Each keeps its own sealed soul, provider, tools, memory and
> workspace: nothing of one reaches another except what its intelligence writes, in a
> message or in the epoch's ledger, and what its soul's judgment of the charter says: its reason and
> at most twelve lines of the soul. The swarm is off until `/swarm on`. The instances find each other on a multicast
> group of their segment, over IPv4 or IPv6 link-local addresses, and every two members
> speak over TLS 1.3 with a certificate at both ends: a member is known by its machine's own
> certificate authority. At the instance that leads, the operator names the machines
> (`/swarm invite`), the bound, the swarm turns an hour each instance runs (`/swarm bound`),
> and the epoch's name and goal (`/swarm form <name> <goal>`). Two machines that meet for
> the first time each show a six-digit pairing code, which their operators compare. Each
> instance's sealed soul judges the charter in one isolated model call before the instance
> joins, and a charter it refuses is not joined (a native model does not judge: a provider
> named with `/swarm judge` does, or the operator's word alone joins). The intelligences
> work through five tools, `swarm_status`, `swarm_send` and `swarm_await` for their messages, and
> `ledger_append` and `ledger_query` for the epoch's ledger, which every member keeps in a database of its own,
> replicated between the members' databases and sealed at the same records at all of them once the leader's declared end closes it (a void seals nothing): a
> message that expects an answer starts a swarm turn on the instance it is for, and a peer's message is
> a request, never a command. The lead passes by itself, in the charter's order, once a
> majority of the members finds the leader unable. When an epoch is over, each instance's
> intelligence gets a closing turn to keep what is worth keeping, and the OS writes the
> epoch's record into that instance's knowledge graph. The swarm page,
> `https://<address>:3346/embraOS_Epoch_Swarm`, is a second door of the web console: the
> members around the leader, a card for each, the epoch's ledger, the messages, the tasks,
> the frame and the controls. It is a first step: the instances find each other on one segment (a machine on
> another is invited by its IPv4 address), the members are fixed when the epoch starts, an
> epoch's files are on the machines it was formed on and in no backup, and the swarm
> service runs as a user of its own, without a sandbox.
> **[Epoch Swarm →](docs/OPERATIONS/EPOCH-SWARM.md)**

> **Native models — experimental.** embraOS can run
> the conversational model on the
> machine itself. The image carries llama.cpp's model server, and the first-boot wizard's
> third answer, or `/native install <model>` and `/native use <model>` in a session, puts
> one of seven models on the machine itself, on its GPU where the image has the GPU's backend
> (CUDA for NVIDIA's GPUs, and Vulkan for AMD's and Intel's and for the host's GPU behind
> a virtual machine's) and on its processor elsewhere: Qwen3.5 4B or 9B; Prism ML's Ternary
> Bonsai 2.5 27B, Qwen3.8 27B with each weight −1, 0 or +1 (about 11 GB in use); Meta's Muse
> Glimmer 1.5 30B (about 15 GB in use); or, on a
> machine with the memory for it (about 20 GB in use), Qwen3.8 27B, Inkling 2 Mini or Qwen4
> 35B-A3B; and Qwen3.8 27B and Muse Glimmer 1.5 30B at BF16, as their makers store their
> weights: about 50 to 52 GB in use, models for a GPU that holds them. They are this
> project's own conversions of their makers' weights, and their makers' own files for Bonsai
> and for Muse Glimmer at four bits,
> downloaded at your request or uploaded through the web console. Each keeps its maker's
> license; Inkling 2 Mini also comes with
> Thinking Machines' [Model Acceptable Use Policy](https://thinkingmachines.ai/model-acceptable-use-policy/)
> and Muse Glimmer 1.5 30B with Meta's
> [Muse Glimmer Usage Policy](https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md),
> which you accept by installing or using the model. Nothing leaves the machine and there is no
> key. It is a first step: the models answer slower than a hosted model, the two small ones
> with less judgement, and none is vetted for the full toolset in its four-bit or its ternary build, and
> the Guardian's replicant check is not run while one leads. A
> model reads images through a second file that an install brings. A session on any
> provider can ask the native model through the `native_ask` tool.
> **[Native models →](docs/OPERATIONS/NATIVE-MODELS.md)**

> **Pair it with WSDS Local AI Gateway — under evaluation.** embraOS can route every
> provider request through [WSDS Local AI Gateway](https://github.com/Ward-Software-Defined-Systems/Local-AI-Gateway),
> a monitoring, inspection and data-loss-prevention reverse proxy for LLM traffic:
> `/local-ai-gateway https://<host>:4000` sends Anthropic, Gemini, OpenAI, Ollama and LM Studio
> requests through its unified listener, each in the provider's own format and with the
> operator's own key, and `/local-ai-gateway off` restores the direct path. The requests
> `image_generate` makes of Higgsfield take the same route through a gateway of version 0.2.0 or
> later, which has that route (its
> [`higgsfield` branch](https://github.com/Ward-Software-Defined-Systems/Local-AI-Gateway/tree/higgsfield)). A URL is stored
> only once the listener has identified itself with the gateway's `x-local-ai-gateway`
> header, and the gateway's own certificate authority is trusted through the operator's
> CA drop-ins (`/ca import` on a running machine, `seed-state.sh --ca-dir` on a stopped
> image, or `Imported_CAs/` at build time), so the key travels to the gateway over HTTPS.
> The gateway records every request with its bodies, tokens, timing and routing for
> inspection, prices cloud traffic at list rates, and blocks a request that carries a
> secret before it leaves the network — embraOS reports such a block as the turn's error,
> naming the rule. The gateway is under evaluation as the companion of embraOS, and is a
> separate install beside the OS. The first-boot wizard asks whether the providers are reached
> directly or through the gateway (its third answer, a model that runs natively on the
> machine, needs neither), and `/provider --setup` lists the Ollama or LM Studio
> models through it while it is on, so a server reachable only through the gateway needs
> no direct endpoint; with the gateway off, such a preset says so.
> **[Routing the providers through the gateway →](docs/OPERATIONS/LOCAL-AI-GATEWAY.md)**

> **Local inference — model selection matters.** All 127 tools are sent to every backend (a native
> model is refused `guardian_propose` alone), but a locally-served model has to handle a large tool schema without
> truncating or hallucinating calls, and plenty of otherwise-capable ones cannot. For
> MoE models the number that matters is *active* parameters, not total: below ~27–49B
> active they have enough stored knowledge to sound authoritative and not enough
> working memory to track what they have actually done. Dense models have no such
> split. Operator-vetted for the full toolset: **`Qwen3.6-27b`** and
> **`Qwen3.8-27b`** — both dense, so 27B means 27B active. The preferred pick is
> `Qwen3.8-27b` at BF16 on Ollama, `qwen3.8:27b-mlx-bf16`. Experiment freely with
> others; these are the confirmed two. The native models that run on the machine
> itself (above) run on its GPU or its processor and are not among them: four-bit
> builds, two of them far smaller, Qwen3.8 27B and Muse Glimmer 1.5 30B at BF16, as their makers
> store their weights, and Prism ML's Ternary Bonsai 2.5 27B, a ternary build. This is about the
> **conversational** model only: the knowledge graph's semantic search uses a separate,
> much smaller sentence-embedding model that ships inside the image and runs in-process —
> nothing to pull, configure or pay for, whichever backend you pick, and it stays local
> even when the conversational model is a hosted API.
> **[Roster and server configuration →](docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md)**

> **Ollama Cloud — hosted models through the same preset.** A `:cloud` tag is served by
> ollama.com through the local Ollama daemon, so it reaches embraOS through the Ollama
> preset like any pulled model: nothing to fit in local memory, and nothing local about the
> inference either (a model on the machine itself is a native model, above). The rule on active
> parameters applies the same way, with one exception: `deepseek-v4.1-flash:cloud` runs
> 16B active in decode (8B in prefill), below the rule, and the operator vetted it.
> Operator-vetted for the full toolset: **`deepseek-v4.1-flash:cloud`** and
> **`deepseek-v4-pro:cloud`**. V4.1 Flash is the preferred pick, in part because it takes
> image input and V4 Pro does not. Under evaluation: `glm-5.4:cloud`, `kimi-k3.1-pro:cloud` and
> `ergo:cloud`.
>
> | Model | Tag | Parameters | Context | Input | Effort sent (default) | Status |
> |---|---|---|---|---|---|---|
> | DeepSeek V4 Pro | `deepseek-v4-pro:cloud` | 1.6T total, 49B active (MoE) | 1M | text | `max` | vetted |
> | DeepSeek V4.1 Flash | `deepseek-v4.1-flash:cloud` | 763B total; 8B active in prefill, 16B in decode (MoE) | 1M | text, image | `max` | vetted, preferred |
> | GLM 5.4 | `glm-5.4:cloud` | 744B | 1M | text, image | `max` | under evaluation |
> | Kimi K3.1 Pro | `kimi-k3.1-pro:cloud` | 2.8T (MoE) | 1M | text, image | `max` | under evaluation |
> | Ergo | `ergo:cloud` | 1.1T | 1M | text | none (thinking on) | under evaluation |
>
> Figures are the Ollama library's (2026-10-08; `deepseek-v4.1-flash:cloud` 2026-10-20, the effort
> defaults 2026-10-22; `glm-5.4:cloud`, `kimi-k3.1-pro:cloud` and `ergo:cloud` 2026-12-18).
> `deepseek-v4.1-flash:cloud`, `glm-5.4:cloud` and `kimi-k3.1-pro:cloud` take image input; an
> image attached under the other two needs a vision-capable model. The brain sends
> `reasoning_effort: max` to the four that list levels, and none to `ergo:cloud`, which lists none;
> ollama.com's own default is lower for V4 Pro (`low`) and V4.1 Flash (`high`).

> **Soul-gated dynamic tools: the replicant check.** *(Experimental.)* The intelligence
> proposes its own dynamic tools (`guardian_propose`); operators paste them
> (`/guardian-define`). **Neither compiles until the draft clears the replicant
> check** — an independent soul-verdict call that judges it against the sealed soul,
> returns *allow / refuse / escalate*, and fails closed. A **refuse** blocks both
> paths: the soul outranks even an operator paste and is not waivable. A passing
> proposal still needs an operator's `/guardian approve` — the intelligence never
> approves its own draft. Three tools ship ready, installed at boot: the
> prompt-injection-hardened `web_search`, inert until an operator sets a Brave key with
> `/guardian key brave`; `http_request`, a guarded curl for pages and API work whose
> credentials the operator stores host-side; and `websocket`, a client whose connections
> stay open between tool calls. This is the first landing of *soul-as-enforced-runtime*: the
> soul moving from text the model is asked to honor to a gate the OS enforces.
> **[How the check works →](docs/GUARDIAN/REPLICANT-CHECK.md)** ·
> [worked example](docs/GUARDIAN/GUARDIAN-KG-SCAN-EXAMPLE.md) ·
> [more examples](docs/GUARDIAN/GUARDIAN-TOOL-EXAMPLES.md)

> **Memory & knowledge graph today.** ***Writing*** memories is still operator-driven,
> by conversation: ask the intelligence to remember something, or whether anything from
> this session is worth keeping — it has `remember` and thirteen `knowledge_*` tools.
> `remember` writes the memory into the knowledge graph in the same call and names the
> nearest existing nodes, so the intelligence links what is related without being asked.
> ***Reading*** is
> automatic on every turn, and it is **semantic, not just lexical**: alongside tag and
> IDF-weighted content matching over recency-ranked windows, a **sentence-embedding
> model runs inside the OS** and ranks memories by meaning rather than wording. Measured
> against a production graph of 2,388 nodes, the memory that actually answered a
> question — phrased nowhere near it — ranked **282nd** under keyword search and
> **1st** with embeddings. It needs no API key, costs nothing per query, sends nothing
> off the machine, and works with the network down; `/embeddings` reports status and
> runs the backfill. Hygiene is tool-assisted (`knowledge_audit` → `knowledge_merge`)
> and baseline knowledge ships as **seed packs** loaded at every boot. `/feedback-loop`
> (**experimental**) is a separate concern — self-realignment against identity and soul,
> not a memory sweep.
> **[Data model and retrieval pipeline →](docs/MULTI-GRAPH/KNOWLEDGE-GRAPH.md)**

---

## What embraOS does

On first boot, a six-phase guided setup (`crates/embra-brain/src/learning/mod.rs::LearningPhase`) collects an operator-provided name, identity, values, and initial toolset — or imports a pre-built intelligence from an `Imported_Intelligence/*.graph.json` file, offered after the user-profile phase. Approval transforms what was collected into a canonical IDENTITY+SOUL knowledge graph (`{format:"graph.v1", name, nodes, edges}`), serializes it with `serde_json::to_string_pretty`, writes it to `soul.invariant` in WardSONDB, and writes its SHA-256 hash to `/embra/state/soul.sha256`. `embra-trustd` recomputes that hash on every subsequent boot and HALTs the system on mismatch (first boot is allowed; instances sealed before the graph representation keep verifying their flat soul byte-identically).

After setup, embraOS runs as a supervised service stack: a Rust PID-1 init (`embrad`) brings up the trust daemon, WardSONDB, the API gateway, the brain, and a UI (HTTPS console at `:3345` by default with the swarm page at `:3346`, serial TUI under `EMBRA_TUI=1`), and keeps the swarm service while the swarm or mDNS is on, and the ledger's database beside it while the swarm is on (experimental). The brain routes through one of six LLM backends (Anthropic Claude, Google Gemini, OpenAI, Ollama, LM Studio, or a native model on the machine itself, which is experimental) via a neutral provider abstraction. Session history, the cross-session knowledge graph, and Guardian dynamic-tool definitions all live in WardSONDB; disconnect and reconnect, and the session resumes from where it stopped with a briefing on what changed.

---

## The Soul

The soul is a sealed IDENTITY+SOUL knowledge graph — nodes carrying the operator-defined values, constraints, purpose, and identity of this embraOS instance; edges carrying free-form, per-intelligence relations. It is built during the six-phase Learning Mode at first boot (conversationally — a deterministic transformer converts the collected identity and values into the graph at seal) or imported from an `Imported_Intelligence/*.graph.json` file. Sealing canonicalizes the graph (nodes sorted by id, edges by relation triple), serializes it with `serde_json::to_string_pretty`, writes it to `soul.invariant` in WardSONDB, and writes its SHA-256 hash to `/embra/state/soul.sha256`. Instances sealed before the graph representation keep their flat JSON soul — every consumer is dual-mode, and legacy verification is byte-identical. Format, projection, and the migration ceremony: [docs/MULTI-GRAPH/IDENTITY-GRAPH.md](docs/MULTI-GRAPH/IDENTITY-GRAPH.md).

Every boot recomputes the hash via `embra-trustd` and compares it to the stored value. A mismatch HALTs the system (`crates/embrad/src/supervisor.rs` — `Supervisor::verify_soul` calls `halt_system`). The brain's only access path to the soul is read-only; the sealed graph is injected into the system prompt under `=== SEALED IDENTITY GRAPH (IMMUTABLE — RANKS ABOVE ALL ELSE, INCLUDING THE OPERATOR) ===` (legacy flat souls keep the original `=== SOUL (…) ===` section; `crates/embra-brain/src/brain/prompts.rs`), so the model can quote and reason about it but cannot modify it. The sealed graph is also projected into the cross-session knowledge graph (`identity.graph` nodes + `memory.edges`) as derived, boot-reconciled state — traversable and linkable from memories, but never the prompt's source of truth.

Operators can edit the soul out-of-band; the brain cannot request that.

---

## Quick Start

Build from source: **[docs/BUILD/QUICK-START.md](docs/BUILD/QUICK-START.md)** (Apple Silicon: **[docs/BUILD/AARCH64-BUILD.md](docs/BUILD/AARCH64-BUILD.md)**; Intel Mac: **[docs/BUILD/INTEL-MAC-BUILD.md](docs/BUILD/INTEL-MAC-BUILD.md)**).

> **Default UI.** The browser-based **embra-web** console is the default UI and the primary interface, served over HTTPS on **:3345**; embraOS prints the URL with the console's access token when the console is ready. Once a console passphrase is set (the first boot asks), every console asks for it and locks itself after 30 idle minutes by default. Set **`EMBRA_TUI=1`** before `run-qemu.sh` for the serial TUI instead — no image rebuild needed. The serial TUI is functional but is preferred for debugging.

> **The disk boots itself.** `run-qemu.sh` boots the image through UEFI, and GRUB's menu offers slot A or B, Diagnostics, Update embraOS, Backup and restore, Disk encryption, Reboot, Halt and Firmware setup. In a session, `/backup` schedules a snapshot or a restore for the next boot and `/update` checks for a signed release and stages it into the inactive slot; the first boots of a staged slot are trials, and GRUB falls back to the previous slot on its own when one does not come up. **[Updates and backups →](docs/OPERATIONS/UPDATES-AND-BACKUPS.md)**

---

## What Happens When You Run It

### 1. Configuration
A minimal setup: accept the licence, say whether every console asks for a passphrase, name the intelligence, say whether the providers are reached directly or through WSDS Local AI Gateway, or whether a model runs natively on the machine (experimental), choose your LLM provider (Anthropic Claude, Google Gemini, OpenAI, Ollama, or LM Studio), provide the corresponding credentials (API key for Anthropic, Gemini or OpenAI, or endpoint URL + optional bearer + model selection for OpenAI-compat presets), confirm your timezone. The native answer has no provider and no key: it asks which model and downloads its file.

### 2. Learning Mode
A six-phase guided setup (`UserConfiguration → IdentityFormation → SoulDefinition → InitialToolset → Confirmation → Complete`, `crates/embra-brain/src/learning/mod.rs:12–19`) walks through user profile, identity, values, and toolset — or, after the user-profile phase, offers importing a pre-built intelligence graph from `Imported_Intelligence/`. On approval the identity and values become a canonical IDENTITY+SOUL graph, serialized with `serde_json::to_string_pretty`, hashed with SHA-256, and the hash is written to `/embra/state/soul.sha256`. Subsequent boots verify the hash via `embra-trustd` and HALT on mismatch.

### 3. Persistent Terminal
You're dropped into a conversational session — no shell, no command line. All interaction goes through the brain's 127-tool surface (workspace path-restricted, RFC 1918-restricted for SSH). By default the session is delivered through the **embra-web** console (xterm.js over a PTY→WebSocket bridge); `EMBRA_TUI=1` delivers it on the serial terminal instead.

Sessions are named, stored in WardSONDB, and survive disconnection. Reconnect and the full history is restored with an auto-generated briefing on what changed while you were away.

Day-to-day operation, the session model, keyboard shortcuts, the console login, themes, fonts and accessibility, and current limitations: **[docs/OPERATIONS/OPERATION.md](docs/OPERATIONS/OPERATION.md)**.

---

## Architecture

embraOS is built on a 7-layer continuity architecture (descended from the OpenClaw identity model and the Talos service-oriented OS design):

| Layer | What it is | Where it lives |
|---|---|---|
| **Invariant Kernel** | Sealed IDENTITY+SOUL graph — operator-defined values, constraints, purpose as nodes + relations (legacy instances: flat document). SHA-256 verified at every boot. | `soul.invariant` in WardSONDB; hash at `/embra/state/soul.sha256` |
| **World-State Model** | Active session, current provider, in-flight tool calls, profile context. | `crates/embra-brain/src/brain/`, sessions in WardSONDB |
| **Continuity Engine** | Health checks, restart policies with exponential backoff, soul verification gate. | `crates/embrad/src/{supervisor,reconcile}.rs` (5-second health checks) |
| **Influence & Propagation** | Tool dispatch, LLM provider routing, Guardian dynamic-tool gateway. | `crates/embra-brain/src/{tools,provider,guardian}/`; 127 tools, 6 providers |
| **Action Layer** | Tool calls that touch the world — filesystem, git, HTTP, SSH, cron. | `crates/embra-brain/src/tools/registry.rs` |
| **Governance & Guardrails** | Soul injection into the system prompt, workspace path restriction, RFC 1918 SSH constraint, Guardian capability broker. | `crates/embra-brain/src/brain/prompts.rs`; tool-layer enforcement |
| **Memory & Knowledge** | Session history + cross-session knowledge graph (entries / semantic / procedural / typed edges) with auto-enrichment on every turn (score ≥ 0.3 and a relevance floor). | `crates/embra-brain/src/knowledge/` |

The runtime services that implement those layers:

| Service | Port | Role |
|---|---|---|
| `wardsondb` | 8090 | Rust JSON document database. Holds soul, memory, knowledge graph, sessions, schedules, and Guardian tool definitions. |
| `embra-trustd` | 50001 | Soul SHA-256 verification + PKI (Root CA 10y; the web console's certificate and the swarm's link certificate 1y; the services' own 1970 to 9999, the ledger's database's two among them, which other machines' ledger databases verify). |
| `embra-apid` | 50000 / 8443 | gRPC gateway over TLS that proxies brain RPCs for the web console and the console alone, checked by their certificates in the handshake; REST on 8443 answers `/health` alone. |
| `embra-brain` | 50002 | LLM runtime — provider abstraction, 127 tools, session manager, knowledge graph, Learning Mode. |
| `embra-web` | 3345, 3346 | HTTPS web console (default UI), and on its second port the swarm page (embraOS-Epoch-Swarm, experimental); wraps embra-console in xterm.js over a PTY→WebSocket bridge, and a chat page for a phone over `/ws/chat`. Eight themes, one for the whole machine (`/theme`); each holds WCAG 2.1 AA contrast for text, two hold AAA. Five fonts and the size of the text, one for the whole machine as well (`/font`). |
| `embra-swarmd` | 3346/udp, 3347, 5353/udp, 50003 | The swarm service (embraOS-Epoch-Swarm, experimental), kept by embrad while the operator has the swarm or mDNS switched on: a multicast group a family on which instances find each other, TLS links between the members of an epoch over IPv4 or IPv6 link-local addresses, mDNS (the machine's name under `.local`, its web console and swarm page by DNS-SD), and a loopback gRPC for the brain, the web console and embrad. Off by default. |
| `wardsondb` (the ledger's) | 3348, 8092 | The ledger's database (embraOS-Epoch-Swarm, experimental): a second instance of the database, kept by embrad beside the swarm service while the operator has the swarm switched on, as the service's user and with files of its own. Its API is on loopback, for the swarm service and for embrad, which checks its health and that its key is in force; its replication port takes another machine's ledger database by its certificate, and no other caller. |
| `udevd` | — | eudev, for the display console's keyboard and mouse. Not essential: a boot goes on without it. |
| `embra-kiosk` | — | The display console: the web console rendered on the machine's own display by cog (WPE WebKit), drawn on the GPU where the image has a driver for the card (Mesa's for AMD's and Intel's, and for a virtual machine's own GPU where the hypervisor offers OpenGL; NVIDIA's own for NVIDIA's) and in software elsewhere. Started where the machine has a display; not essential. |
| `embra-console` | — | Conversational TUI (serial; PTY-child of embra-web in default mode). |
| `embrad` | PID 1 | Init, service supervisor, soul verification gate, 5-second reconciliation loop. |
| `embra-guardian` | in-process | `syn` validator + `wasmtime` sandbox for dynamic tools (both authoring paths replicant-checked; intelligence proposals also operator-approved); capability-broker host imports. |
| `embra-update` | — | The OS's backups, updates and installs: snapshots and restores of STATE and DATA, an uploaded backup checked and taken in, the signed release fetched, verified and written into the inactive slot, the installer of the ISO (an encrypted clean install too), STATE and DATA encrypted where they are and the disk passphrase changed (the boot menu's Disk encryption), DATA grown to the disk's end, the ESP's boot menu kept the default slot's, and the files of the native models (experimental). Run by `embrad` in the maintenance boots, before a trial boot's services, at every normal boot and once a boot's services are healthy, by the brain for `/backup`, `/update` and `/native`, for its own check for a newer release and for the `update_check` tool, and by `embra-web` for an uploaded backup and an uploaded model file. |

embrad also keeps helper processes that are no services of this table: one `udhcpc` for each card on DHCP and one `wpa_supplicant` for each Wi-Fi card, started and stopped as the cards come and go, and one `llama-server` on the machine's loopback while a native model is kept loaded (experimental).

Persistence is [WardSONDB](https://github.com/ward-software-defined-systems/wardsondb) — a Rust JSON document database, vendored into this workspace at `crates/wardsondb` as a deliberate in-tree fork (the upstream project continues independently). Soul, memory, knowledge graph, sessions, schedules, and Guardian dynamic-tool definitions are all WardSONDB collections; there is no config file to edit, and the few settings outside the database (the provider keys, the network's settings, the swarm's and the native model's, the theme and the font, the console login, among others) are small files on STATE that the operator's commands write. A pluggable LLM provider abstraction routes the Brain through one of six backends — **Anthropic Claude**, **Google Gemini**, **OpenAI**, **Ollama**, **LM Studio**, or a **native model** on the machine itself (experimental) — chosen at first boot and switchable at runtime via `/provider`; all 127 tools work the same on every backend, but `guardian_propose` on a native model.

Provider wire details, per-family reasoning controls, bearer storage, and the prompt-caching model: **[docs/SYSTEM-DESIGN.md](docs/SYSTEM-DESIGN.md)**.

---

## Sessions

Every interaction happens in a persistent named session that survives disconnection — reconnect and the full history is restored with a briefing on what changed while you were away. All sessions share one intelligence: the same memory, identity, and soul.

The session model and keyboard shortcuts live in **[docs/OPERATIONS/OPERATION.md](docs/OPERATIONS/OPERATION.md)**; the full slash-command table is **[docs/OPERATIONS/COMMAND-REFERENCE.md](docs/OPERATIONS/COMMAND-REFERENCE.md)**.

---

## Tools

embraOS ships **127 built-in tools** the intelligence invokes during conversation — spanning system status, memory and the cross-session knowledge graph, sessions, scheduling (reminders and cron jobs whose results the intelligence reads back and can act on), the filesystem (including atomic in-place patching, host-side file/tree copying, reading PDF, Office and OpenDocument files, and handing a file to the operator as a download), engineering / project management (git + GitHub + self-hosted GitLab), security / SSH, media (image, text-file and document input on every surface, image generation on Gemini or Higgsfield), the Guardian dynamic-tool gateway, a question to the native model (`native_ask`), and the work of an epoch with other instances (`swarm_status`, `swarm_send`, `swarm_await`, `ledger_append`, `ledger_query`; embraOS-Epoch-Swarm, experimental). All 127 work the same on all six LLM providers, but `guardian_propose`, which a native model is refused (the replicant check is not run there). That includes reading the OS's own service logs (`system_logs`) — the intelligence can diagnose its own retrieval, memory, and service behavior from inside a session.

The full per-tool catalog, plus the workspace-restriction, GitHub, and SSH safety notes: **[docs/OPERATIONS/TOOL-REFERENCE.md](docs/OPERATIONS/TOOL-REFERENCE.md)**.

---

## Documentation

The full embraOS manual lives in [docs/](docs/).

| Chapter | What it covers |
|---|---|
| **[Quick Start](docs/BUILD/QUICK-START.md)** | Build the QEMU image from source (Ubuntu 24.04 / 26.04); first-boot Config Wizard; operational notes |
| **[Roadmap](docs/ROADMAP.md)** | Phase 0–5 delivery status, the post-Sprint-5 embra-web / embra-guardian v1 increments, Sprint 6 — the final Phase 1 sprint — the code-review pit stop, and Phase 2 |
| **[Change Log](docs/CHANGE-LOG.md)** | Merge log, anchored on tagged releases |
| **[Platform Compatibility](docs/VALIDATION-STATUS.md)** | The hypervisors, processors and devices embraOS runs on, for each architecture, and which of them it has been run on |
| **[Operation](docs/OPERATIONS/OPERATION.md)** | The session model, keyboard shortcuts, the console login, themes, fonts and accessibility, current limitations |
| **[Command Reference](docs/OPERATIONS/COMMAND-REFERENCE.md)** | Every slash command |
| **[Updates and Backups](docs/OPERATIONS/UPDATES-AND-BACKUPS.md)** | The two OS slots and GRUB's A/B state, in-OS backups and restores, the signed OS update, disk encryption |
| **[Tool Reference](docs/OPERATIONS/TOOL-REFERENCE.md)** | All 127 built-in tools by category, plus workspace / GitHub / SSH safety notes |
| **[System Design](docs/SYSTEM-DESIGN.md)** | The 7-layer continuity architecture, the boot chain and disk layout, network exposure and trust boundaries, the six LLM providers, reasoning controls, prompt caching |
| **[Knowledge Graph](docs/MULTI-GRAPH/KNOWLEDGE-GRAPH.md)** | The cross-session memory graph — promotion at creation, link candidates, auto-derived edges, auto-enrichment, retrieval ranking, in-OS embeddings, the thirteen `knowledge_*` tools |
| **[Identity Graph](docs/MULTI-GRAPH/IDENTITY-GRAPH.md)** | The sealed IDENTITY+SOUL graph — format, the Learning-Mode import, KG projection, prompt rendering, and the re-seal migration ceremony |
| **[Open Problems](docs/OPEN-PROBLEMS.md)** | Unresolved design questions tracked at the architecture level |
| **[Recommended Local Models](docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md)** | Vetted models and server configuration for the Ollama / LM Studio backends |
| **[Nemotron vs Qwen3.8 Benchmark](docs/LOCAL-MODELS/NEMOTRON-VS-QWEN3.8-BENCHMARK.md)** | A long-context benchmark: Nemotron 3.5 Super against Qwen3.8 27B, and Qwen3.8 at 4, 8 and 16 bits on Ollama and LM Studio |
| **[Local AI Gateway](docs/OPERATIONS/LOCAL-AI-GATEWAY.md)** | Routing every provider through WSDS Local AI Gateway with `/local-ai-gateway`: what goes through, what stays direct, what the gateway records and blocks |
| **[Epoch Swarm](docs/OPERATIONS/EPOCH-SWARM.md)** | embraOS-Epoch-Swarm (experimental): several instances on one network working toward one goal for the life of an epoch — what an epoch is and needs, forming one, the swarm page, the work and its messages, who may join, a leader that is gone, pausing, leaving and ending, the epoch's ledger, what is kept, a machine whose swarm directory was lost, a machine that starts on another build, the service |
| **[Native Models](docs/OPERATIONS/NATIVE-MODELS.md)** | Native models (experimental): a model that runs on the machine itself — the seven models and what they need, a model's files, `/native`, the `native_ask` tool |
| **[Replicant Check](docs/GUARDIAN/REPLICANT-CHECK.md)** | The soul-spec gate every dynamic tool passes before it compiles — how it works, both authoring paths, how to test it, the same judgment for an epoch's charter, and its limits |
| **[Guardian Tool Examples](docs/GUARDIAN/GUARDIAN-TOOL-EXAMPLES.md)** | Paste-ready dynamic-tool modules (embra-guardian-v1) |
| **[Guardian Advanced Example](docs/GUARDIAN/GUARDIAN-ADVANCED-EXAMPLE.md)** | The shipped flagship: a worked end-to-end Guardian tool |
| **[Guardian HTTP Request Example](docs/GUARDIAN/GUARDIAN-HTTP-REQUEST-EXAMPLE.md)** | The second shipped tool: `http_request`, a guarded curl for pages, resources and API work |
| **[Guardian WebSocket Example](docs/GUARDIAN/GUARDIAN-WEBSOCKET-EXAMPLE.md)** | The third shipped tool: `websocket`, a client whose connections stay open between tool calls, for a service that speaks over a socket |
| **[Microsoft 365 Shared Mailbox](docs/GUARDIAN/M365-SHARED-MAILBOX.md)** | One Microsoft 365 shared mailbox for `http_request`: an Entra application scoped to that mailbox with Exchange Online RBAC for Applications, its token stored with `/guardian secret` |
| **[Browser Service](docs/GUARDIAN/BROWSER-SERVICE.md)** | A headless browser beside the OS (Browserless behind Caddy in Docker Compose), reached with `http_request` for pages, screenshots and PDFs and with `websocket` for a session over several tool calls |
| **[Guardian KG-Scan Example](docs/GUARDIAN/GUARDIAN-KG-SCAN-EXAMPLE.md)** | `kg_scan`, the first intelligence-proposed tool — structural pattern scans over a `knowledge_dump` JSONL |

---

## Design Lineage

embraOS evolves the agent identity model pioneered by [OpenClaw](https://github.com/AiClaw/OpenClaw) —
the SOUL.md, MEMORY.md, IDENTITY.md, AGENTS.md, TOOLS.md, USER.md, and HEARTBEAT.md
pattern for giving AI agents persistent identity and memory. Where OpenClaw stores these
as markdown files read at session start, embraOS moves them into governed, queryable
WardSONDB collections with enforced access controls — identity and soul as a sealed
knowledge graph — and makes the soul immutable.

The OS architecture is modeled after [Talos Linux](https://www.talos.dev/) — a minimal,
immutable, API-driven Linux distribution. Talos is the primary architectural reference — not as a base image or dependency, but as a design pattern source. No Talos or OpenClaw code is used. embraOS
is built from scratch in Rust.

The continuity architecture (7-layer model, soul immutability, feedback loops) originates from the Embra design document series (v1–v5, 2026).

---

## Built By

**[Ward Software Defined Systems LLC](https://wsds.io)**

embraOS is built using an AI-augmented development workflow with human review at every gate — research, architecture, implementation, and operations.

<p align="center">
  <img src="assets/ai-augmented-engineering.png" alt="WSDS AI-Augmented SDLC — From Concept to Production" width="100%">
</p>

---

## License

Proprietary — see [LICENSE](LICENSE) for details. Personal, hobby and academic non-commercial use permitted, including always-on instances. Commercial use requires a separate license from WSDS. Third-party components and native models keep their own licenses and terms (LICENSE, Sections 4 and 5 and Schedule A).
