# embraOS Manual

The operating manual for embraOS. The project landing page is [../README.md](../README.md). The manual is in five directories, one per subject, and the project-level documents at the top.

## Project

- [ROADMAP.md](ROADMAP.md) — Phase 0–5 delivery status, sprint by sprint, the post-Sprint-5 increments, the code-review pit stop and Phase 2.
- [CHANGE-LOG.md](CHANGE-LOG.md) — Chronological merge log for `main`, anchored on tagged releases.
- [SYSTEM-DESIGN.md](SYSTEM-DESIGN.md) — The 7-layer continuity architecture, the boot chain and disk layout, the network, trust boundaries, the six LLM providers, reasoning controls, prompt caching.
- [OPEN-PROBLEMS.md](OPEN-PROBLEMS.md) — Unresolved design questions tracked at the architecture level.
- [VALIDATION-STATUS.md](VALIDATION-STATUS.md) — Platform compatibility: the hypervisors, processors and devices embraOS runs on, for each architecture, and which of them it has been run on.

## Build — `BUILD/`

- [BUILD/QUICK-START.md](BUILD/QUICK-START.md) — Build the QEMU image from source (Ubuntu 24.04 / 26.04), the build pipeline (Buildroot's toolchain first, then the Rust programs linked with it), the Config Wizard, and operational notes (build overrides, terminal size, image search order, clean first boot, port forwarding, backup & restore).
- [BUILD/AARCH64-BUILD.md](BUILD/AARCH64-BUILD.md) — Apple Silicon hosts: the aarch64 image with `build-image-aarch64.sh`, which on a Mac hands the build to a Linux container with named volumes, HVF-accelerated QEMU, the Mac backup and seeding wrappers.
- [BUILD/INTEL-MAC-BUILD.md](BUILD/INTEL-MAC-BUILD.md) — Intel Mac hosts: the x86_64 image with `build-image.sh`, through the same container, HVF-accelerated QEMU, the Mac backup and seeding wrappers.

## Operations — `OPERATIONS/`

- [OPERATIONS/OPERATION.md](OPERATIONS/OPERATION.md) — Day-to-day use: the session model (a turn that is cut, `/continue`), keyboard shortcuts, the console login, themes, fonts and accessibility, current limitations.
- [OPERATIONS/COMMAND-REFERENCE.md](OPERATIONS/COMMAND-REFERENCE.md) — Every slash command.
- [OPERATIONS/UPDATES-AND-BACKUPS.md](OPERATIONS/UPDATES-AND-BACKUPS.md) — The two OS slots and GRUB's A/B state, the in-OS backups (`/backup`, the boot menu), restoring, the signed OS update, and disk encryption.
- [OPERATIONS/TOOL-REFERENCE.md](OPERATIONS/TOOL-REFERENCE.md) — All 127 built-in tools by category, plus workspace/GitHub/SSH safety notes.
- [OPERATIONS/LOCAL-AI-GATEWAY.md](OPERATIONS/LOCAL-AI-GATEWAY.md) — Routing every provider through WSDS Local AI Gateway with `/local-ai-gateway`: what goes through, what stays direct, what the gateway records and blocks; under evaluation as the companion of embraOS.
- [OPERATIONS/EPOCH-SWARM.md](OPERATIONS/EPOCH-SWARM.md) — embraOS-Epoch-Swarm (experimental): several instances on one network working toward one goal for the life of an epoch. What an epoch is and needs, forming one, the swarm page, the work and its messages, who may join (pairing, the soul's judgment of the charter, one build), a leader that is gone, pausing, leaving and ending, the epoch's ledger, what is kept and where, a machine whose swarm directory was lost, a machine that starts on another build, the swarm service.
- [OPERATIONS/EMBRAOS-QNM.md](OPERATIONS/EMBRAOS-QNM.md) — embraOS-QNM (experimental): a service that works from the sealed soul's graph. What it is told and what it computes, `/qnm` and the four parts an operator switches on, learning and when a model is admitted, what is kept and where, the service, and what is not grounded yet.
- [OPERATIONS/NATIVE-MODELS.md](OPERATIONS/NATIVE-MODELS.md) — Native models (experimental): a model that runs on the machine itself. The five models and what they need, a model's files, the terms a model comes with and their acceptance, `/native`, a native model as the provider, the `native_ask` tool, the model server.

## Local models — `LOCAL-MODELS/`

- [LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md](LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md) — Vetted models and server configuration for the Ollama / LM Studio backends.
- [LOCAL-MODELS/NEMOTRON-VS-QWEN3.8-BENCHMARK.md](LOCAL-MODELS/NEMOTRON-VS-QWEN3.8-BENCHMARK.md) — A long-context benchmark: Nemotron 3.5 Super against Qwen3.8 27B, and Qwen3.8 at 4, 8 and 16 bits on Ollama and at 8 and 16 bits on LM Studio.
- [LOCAL-MODELS/LOCAL_MODEL_SETTINGS/](LOCAL-MODELS/LOCAL_MODEL_SETTINGS/) — Importable server-side presets for the local backends: the LM Studio preset for Qwen3.8 27B.

## The two graphs — `MULTI-GRAPH/`

- [MULTI-GRAPH/KNOWLEDGE-GRAPH.md](MULTI-GRAPH/KNOWLEDGE-GRAPH.md) — Cross-session memory graph: auto-derived edges, density rationale, promotion at creation, link candidates, auto-enrichment, retrieval ranking, the in-OS semantic-similarity layer, the 13 `knowledge_*` tools.
- [MULTI-GRAPH/IDENTITY-GRAPH.md](MULTI-GRAPH/IDENTITY-GRAPH.md) — The KG-native identity: sealed IDENTITY+SOUL graph, projection + boot reconcile, prompt rendering, the Learning-Mode import, and the re-seal migration ceremony. Authoring contract: [`Imported_Intelligence/README.md`](../Imported_Intelligence/README.md).

## Guardian — `GUARDIAN/`

Dynamic tools and the replicant check.

- [GUARDIAN/REPLICANT-CHECK.md](GUARDIAN/REPLICANT-CHECK.md) — The soul-spec gate every proposed or pasted dynamic tool passes before it compiles: how it works, both authoring paths, how to test it, the same judgment for an epoch's charter, and its limits.
- [GUARDIAN/GUARDIAN-TOOL-EXAMPLES.md](GUARDIAN/GUARDIAN-TOOL-EXAMPLES.md) — Paste-ready dynamic-tool modules (embra-guardian-v1).
- [GUARDIAN/GUARDIAN-ADVANCED-EXAMPLE.md](GUARDIAN/GUARDIAN-ADVANCED-EXAMPLE.md) — The shipped flagship: a worked, prompt-injection-hardened end-to-end Guardian tool.
- [GUARDIAN/GUARDIAN-HTTP-REQUEST-EXAMPLE.md](GUARDIAN/GUARDIAN-HTTP-REQUEST-EXAMPLE.md) — The second shipped tool: `http_request`, a guarded curl for pages, resources and API work; credentials host-side, private hosts by allowlist, `save_to` for a file into the workspace.
- [GUARDIAN/GUARDIAN-WEBSOCKET-EXAMPLE.md](GUARDIAN/GUARDIAN-WEBSOCKET-EXAMPLE.md) — The third shipped tool: `websocket`, a client whose connections the host keeps open between calls, for a service that speaks over a socket; `reply_id` answers a command's reply alone, the stored credential rides the handshake, `/guardian connections` lists and closes.
- [GUARDIAN/M365-SHARED-MAILBOX.md](GUARDIAN/M365-SHARED-MAILBOX.md) — One Microsoft 365 shared mailbox for `http_request`: an Entra application scoped with Exchange Online RBAC for Applications, the token stored with `/guardian secret`, and what the Graph requests look like.
- [GUARDIAN/BROWSER-SERVICE.md](GUARDIAN/BROWSER-SERVICE.md) — A headless browser beside the OS: Browserless behind Caddy in Docker Compose ([`GUARDIAN/BROWSER-SERVICE/`](GUARDIAN/BROWSER-SERVICE/)), reached with `http_request` (pages as text, screenshots and PDFs into the workspace with `save_to`) and, for a session over several tool calls, with `websocket` over its DevTools endpoint.
- [GUARDIAN/GUARDIAN-KG-SCAN-EXAMPLE.md](GUARDIAN/GUARDIAN-KG-SCAN-EXAMPLE.md) — `kg_scan`, the first intelligence-proposed tool: scans a `knowledge_dump` JSONL for structural patterns, fed through `guardian_call`'s `data_file` bridge.

## Appendix

Design lineage, project provenance, and license live in [../README.md](../README.md).
