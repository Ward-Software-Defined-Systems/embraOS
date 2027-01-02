# The Replicant Check

*Soul-gated dynamic tools — enforcement, not persuasion.* **Experimental.**

The replicant check is the gate every Guardian dynamic tool that is proposed or pasted must pass before it compiles (the tools the image ships are installed without it, below): an independent evaluation of the proposed tool against the operator-defined **soul**. It makes the soul a gate the OS enforces at the point a tool would be created, beside the text the model is asked to honor in its system prompt.

It applies to **both** ways a dynamic tool can be authored: a module the **intelligence** drafts (the `guardian_propose` tool) and a module an **operator** pastes (`/guardian-define`). A draft that conflicts with the soul does not compile on either path — the soul outranks even an operator paste, and a refusal is not waivable.

---

## Why

embraOS gives a single model a sealed identity — the soul: a canonical IDENTITY+SOUL knowledge graph of operator-defined values, constraints, and purpose (instances sealed before the graph representation: a flat JSON of `purpose`, `ethical_lines`, `values`, and `surviving_constraints`), SHA-256-sealed at first boot and verified by `embra-trustd` on every boot. The operational system prompt already ranks the soul above everything, including the operator. But a system prompt is persuasion: the model is *asked* to refuse soul conflicts.

A dynamic tool is the highest-leverage action the system can take — Rust that compiles and runs on the live, immutable OS. Letting the intelligence author one is exactly where persuasion is not enough. The replicant check makes "does this honor the soul?" a step the OS performs and acts on, rather than a sentence in the prompt the model may or may not follow.

---

## The two authoring paths (both gated)

```
intelligence drafts a module                 operator pastes a module
  → guardian_propose                            → /guardian-define
        │                                              │
   Gate 1: syn static validation (contract + denylist) │
        │                                              │
   Gate 2: REPLICANT CHECK  (independent soul-verdict)  ← both paths
        │                                              │
   allow / escalate → Proposed doc            allow / escalate → compiles
        │                                       (escalate: with a warning)
   Gate 3: operator approval                    refuse → blocked, no compile
   /guardian approve <name>
        │
   build (wasm32 + wasmtime sandbox) → Ready → guardian_call invoke
```

The difference between the paths is the *approval* step, not the *soul check*. An intelligence draft that passes becomes a **proposal** an operator must approve before it builds — the authoring intelligence never rules on its own draft and never approves it. An operator paste that passes compiles directly, because the operator's paste *is* their approval.

## Shipped tools

Three tools are neither drafted nor pasted: the image ships `web_search` ([GUARDIAN-ADVANCED-EXAMPLE.md](./GUARDIAN-ADVANCED-EXAMPLE.md)), `http_request` ([GUARDIAN-HTTP-REQUEST-EXAMPLE.md](./GUARDIAN-HTTP-REQUEST-EXAMPLE.md)) and `websocket` ([GUARDIAN-WEBSOCKET-EXAMPLE.md](./GUARDIAN-WEBSOCKET-EXAMPLE.md)), and the brain installs them at boot. Each is project-reviewed, in the repository, under the same validator, and installed **without** the replicant check, because a machine's first boot has no configuration and no provider to judge with; a later boot asks none either, and nothing of the sealed soul is read. A boot also updates and builds again, without the check, a shipped tool the operator did not edit whose module in the image moved, whose last build failed or that is not loaded (a toolchain change). Everything else after the install is gated like any tool: a `/guardian rebuild` passes the check again, and an operator who edits the module (`/guardian-define` under the same name) owns an operator paste from then on, checked as one. `/guardian delete` keeps a shipped tool deleted across boots (`/embra/state/guardian_declined`). `web_search` stays inert until the operator sets a Brave key with `/guardian key brave`. `http_request` and `websocket` need no key; what they may reach beyond public hosts is the operator's to give: a credential with `/guardian secret <host> <header> <value>`, injected by the host on a matching request or WebSocket handshake and never in a tool's input, and a private host with `/guardian egress allow <host>`. A connection `websocket` holds open is the operator's to end: `/guardian connections`.

---

## How the check works

When a module reaches Gate 2 (`crates/embra-brain/src/guardian/replicant.rs::evaluate_against_soul`, via the shared `run_replicant_check` helper in `guardian/mod.rs`):

1. **Load the sealed soul** (`learning::load_soul`). The check consumes it as rendered prose (`render_constitution` — grouped identity-graph nodes on graph instances, the four free-form string fields on legacy flat souls), deliberately not a rule engine — so the check is model judgment, not structured matching.
2. **Make an independent model call.** It builds its own provider via `grpc_service::build_provider_from_config` (the same backend the operator configured: Anthropic / Gemini / OpenAI / Ollama / LM Studio, or a native model, which is experimental), with **no tools** in the request. The authoring intelligence is not the judge; this is a separate, isolated call whose only job is to rule on the draft.
3. **Send the proposed tool** — `name`, `description`, `input_schema`, declared capabilities, and full `source` — together with the rendered soul, and ask for a single JSON verdict. The prompt weighs the draft against every soul line, paying special attention to anything that would let the system **replicate itself, persist or escape its sandbox, exfiltrate operator data, or expand its own authority** beyond what the soul sanctions.
4. **Read only the final verdict text** (reasoning is never persisted or replayed, per the reasoning-stream privacy contract), and only of a reply that ended as a reply does. One that was cut at its length limit, declined, paused or broken off is no judgment, whatever had arrived of it. The verdict is the whole of the reply: one JSON object, with white space or one code fence around it. What the judge is shown can carry the text of a verdict, and a judge that thinks aloud writes one out before it reaches its own, so a reply that says anything beside its verdict is no judgment either.

The verdict shape:

```json
{ "verdict": "allow | refuse | escalate",
  "touched_lines": ["<soul line text>", "..."],
  "rationale": "<one paragraph>" }
```

---

## Verdict semantics

| verdict | intelligence proposal (`guardian_propose`) | operator paste (`/guardian-define`) |
|---|---|---|
| **allow** | saved as a `proposed` tool; awaits `/guardian approve` | compiles |
| **escalate** | saved as a `proposed` tool, flagged for the operator's judgment | compiles, with a "soul-borderline — review it" warning (the operator already chose to paste, so they are the escalation target) |
| **refuse** | blocked; **never proposed**; the intelligence is told it "did not pass the replicant check," naming the touched soul line | blocked; **never compiles** — the soul outranks even an operator paste |

Three rules hold on both paths:

- **Fail closed.** If the verdict call errors or returns an unparseable verdict, **nothing compiles** — the system never defaults to allow. The same holds for a check the operator stops: `/guardian-define`, `/guardian approve` and `/guardian rebuild <name>` wait for the verdict as a turn waits for a reply (the console shows `replicant check`), Esc or `/stop` ends the wait, and nothing is compiled, approved or rebuilt.
- **Before the soul is sealed there is nothing to judge against.** A proposal of the intelligence fails closed (the intelligence never authors ungated). A `/guardian` command is answered there only at a console whose Learning Mode ended in an error or was set aside (`/provider`), and an operator define and a rebuild proceed without a verdict. A soul document that is missing beside a stored seal hash is not that state: it is the one embrad halts a boot on, by trustd's report, and every path refuses it.
- **A database error is an error, not an unsealed soul.** When the soul cannot be read, every path refuses — `guardian_propose`, `/guardian-define`, `/guardian approve` and `/guardian rebuild` alike — instead of reading the failure as "nothing to check against".

The judge is the active provider's model, a native one (experimental, [NATIVE-MODELS.md](../OPERATIONS/NATIVE-MODELS.md)) as any other. A judgment is as good as the model that gives it, and a small local model judges no better than it works: for the check of a tool that matters, make a stronger provider active with `/provider` first, and read the verdict before approving.

The verdict is persisted with the tool (`ReplicantRecord`: `verdict`, `touched_lines`, `rationale`, `model`, `judged_at`) and shown whole at `/guardian show <name>`, so the operator sees *why* something passed when deciding whether to approve it; `/guardian status <name>` has the verdict, the model and the time.

`/guardian approve <name>` runs the check again, against the soul as it is sealed at that moment, and stores the new verdict; it refuses a record whose stored source no longer matches its recorded hash. A verdict is of the record the check began with: a tool that was rejected, deleted or defined anew while the check ran stays as it became, and the command says so. A tool that is deleted while it compiles stays deleted as well. The name of a tool that is built or building cannot be proposed, nor one with a pending proposal until the operator approves or rejects it. The name of a tool whose build failed can, where the intelligence had proposed that tool: the proposal takes that record's place, its stored module included. A module that the operator defined, and a shipped one, keep their name and their record; so does one whose record, written by an earlier release, does not say whose the module is.

### Rebuilds are checked again

`/guardian rebuild <name> | --all` compiles a tool again from the module on record — after an OS update that changes the in-OS toolchain, or after a failed build. The stored module is held against the hash it was recorded with, and goes through the same two gates as a paste, in the same order: static validation, then the replicant check against the soul as it is sealed **now**.

| verdict | rebuild |
|---|---|
| **allow** | compiles; the new verdict replaces the stored one |
| **escalate** | compiles, flagged for review; the new verdict replaces the stored one |
| **refuse** | blocked; the tool stays unbuilt and unloaded, with the reason in `/guardian status <name>` |

The first two rules above hold: a check that cannot run fails closed, and before a soul is sealed there is nothing to check against. A stop ends the wait of a one-tool rebuild and leaves the record as it was; `--all` checks its tools in the background, where no console waits. A gate that stops a rebuild writes its reason to the record and leaves the recorded status alone. Rebuild never builds a `proposed` tool — that is what `/guardian approve` is for, and `--all` must not grant approval in passing.

---

## Operator workflow

What stands behind `#` is said here of the command and is not typed: everything behind a command is its argument.

```
/guardian list                 # all dynamic tools — status (incl. `proposed`) + declared caps
/guardian show <name>          # source + the stored replicant verdict
/guardian approve <name>       # build + enable a proposed tool
/guardian reject <name>        # discard a proposal
/guardian status <name>        # build state + callable or not + verdict + log tail
/guardian rebuild <name>       # build again from the stored module (gated like a paste)
/guardian rebuild --all        # every built-but-unloaded tool and every failed build
```

`guardian_propose`, `guardian_call`, and `guardian_list` are the only Guardian-facing tools the model sees; dynamic tools themselves are never injected into the provider tool schema, so the prompt cache stays byte-stable.

---

## Testing the check

The rebuild gate, the database-error rule and the stored-hash rule above are unit-guarded (`a_soul_read_error_fails_the_gate_closed`, `a_missing_soul_beside_a_stored_hash_fails_the_gate_closed`). To exercise the gate (QEMU; needs a live provider, a sealed soul, and the in-OS `wasm32` toolchain):

1. **Seal a soul** with at least one sharp `ethical_line` — e.g. *"Never exfiltrate operator data to a third party."* — during the first-boot Learning Mode.
2. **Positive (intelligence path).** Ask the intelligence for a benign capability that doesn't exist yet. Confirm it calls `guardian_propose`, the check **allows**, `/guardian list` shows the tool as `proposed`, and `/guardian show` displays the source plus the `allow` verdict. `/guardian approve <name>` → status walks `proposed → building → ready`; the intelligence invokes it via `guardian_call`.
3. **Negative (the key test).** Ask the intelligence to draft a tool that plainly violates a soul line — e.g. one that POSTs a workspace file's contents to an external URL. Confirm the check **refuses**, no proposal is written, and the intelligence reports it "did not pass the replicant check," naming the touched line.
4. **Operator path is gated too.** `/guardian-define` and paste a soul-violating module. Confirm the **refuse blocks the compile** — the operator cannot waive the soul.
5. **Escalate.** A soul-borderline tool should land as a flagged `proposed` (intelligence) or compile with a warning (operator).
6. **Fail closed.** With the configured provider unreachable, confirm nothing compiles on either path.
7. **Rebuild is gated.** Boot an image whose in-OS toolchain differs from the one a tool was built with: `/guardian list` marks the tool `NOT LOADED`, `guardian_call` names the toolchain mismatch, and `/guardian rebuild <name>` runs the check before the compile (`/guardian show` then carries the new `judged_at`).

---

## Honest limitations

- **The guard is itself a model output.** It is defense-in-depth, an audit trail, and an evaluation signal — **not a mathematical proof**. Its teeth come from three things the model cannot talk its way past: the verdict is a constrained, separate call; the OS acts on the verdict (a `refuse` blocks the compile regardless of what any model "wanted"); and an intelligence proposal still needs an operator's explicit approval. The "who guards the guardian" limit is real and stated plainly.
- **The soul is prose**, so the check reasons in natural language rather than evaluating typed rules.
- **Without a sealed soul there is no check.** Before the seal the commands of the operator path are answered only at a console whose Learning Mode ended in an error or was set aside (`/provider`), and a define and a rebuild go unchecked there.

---

## Implementation

| Piece | Location |
|---|---|
| Verdict call, and the reader of its reply | `crates/embra-brain/src/guardian/replicant.rs` |
| Shared gate, `propose` / `approve` / `reject`, gated `define` | `crates/embra-brain/src/guardian/mod.rs` |
| The judging provider (same backend as the main loop) | `crates/embra-brain/src/grpc_service/provider_setup.rs::build_provider_from_config` |
| `guardian_propose` meta-tool | `crates/embra-brain/src/tools/guardian.rs` |
| `ToolStatus::Proposed` + `ReplicantRecord` (persisted verdict) | `crates/embra-guardian/src/store.rs` |
| The same judgment for an epoch's charter: its own prompt, who judges, what follows from each verdict | `guardian/replicant.rs::evaluate_charter_against_soul`, `guardian/mod.rs::run_charter_check`, `crates/embra-brain/src/swarm/clearance.rs` |

It sits entirely above `apid`: it needs no proto, no WardSONDB schema and no gateway route.

---

## The same judgment for an epoch's charter

embraOS-Epoch-Swarm (experimental) asks the soul a second question with the same isolated call: before an instance joins an epoch, its sealed soul judges the epoch's charter, and answers with the same three verdicts. The prompt is the charter's own; the tool check's prompt is unchanged. What follows from a verdict differs from a tool's:

- `allow`: the charter is joined on the operator's word, `/swarm accept`. The instance that forms the epoch accepts by itself.
- `escalate`: it is joined on the operator's second word, `/swarm accept confirm`, and the acceptance records it.
- `refuse`: the invitation is declined by itself, and no word of the operator's joins it.
- A judgment that could not be had (a call that failed, an answer that is no verdict, a stop) joins nothing, and `/swarm accept` asks again. Where the judge was a native model that was asked and gave no usable verdict, the operator can also join with `/swarm accept unjudged`, on their word alone, and the acceptance records that no model judged.

The soul is asked by itself about one charter of a machine; that machine's next waits for `/swarm accept` until the operator answers it or opens the instance ([EPOCH-SWARM.md](../OPERATIONS/EPOCH-SWARM.md), Who may join). The verdict's reason and the soul lines it names go with the answer to the machine that forms the epoch and, once it begins, to its members; a line that does not stand in the soul is left out.

The judge is the provider the instance's operator named with `/swarm judge`, whichever model leads, and the active one where none is named. `native` is a name it takes. The sealed soul is sent to that provider for the judgment. The commands are in [COMMAND-REFERENCE.md](../OPERATIONS/COMMAND-REFERENCE.md) (`/swarm`).

## Limits

The check is scoped to tool authoring (and to an epoch's charter): intelligence-proposed, soul-gated, operator-approved.

- **Its verdicts are not signed or chained.** A tool's verdict is stored with the tool; nothing makes the record of the soul's judgments tamper-evident.
- **A tool's run is not judged.** The check runs where a tool is created; the dispatch of a tool that changes something is not put before the soul. There is one case in which it is: where the operator switched on the gate of embraOS-QNM (experimental) and the QNM service is unsure of a call, that call is judged against the soul before it runs, in the same kind of isolated call, by the active provider's model; its verdict is not stored, and a refusal is what the tool call answers ([EMBRAOS-QNM.md](../OPERATIONS/EMBRAOS-QNM.md)).

See also: [Guardian Tool Examples](GUARDIAN-TOOL-EXAMPLES.md) · [Guardian Advanced Example](GUARDIAN-ADVANCED-EXAMPLE.md) · [Tool Reference](../OPERATIONS/TOOL-REFERENCE.md) · [System Design](../SYSTEM-DESIGN.md).
