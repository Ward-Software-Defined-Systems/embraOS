# The Identity Graph

> System behavior of the KG-native identity representation: sealing,
> projection, rendering, the Learning-Mode import, and the migration
> ceremony for pre-existing instances. The **authoring contract** for
> `.graph.json` files (grammar, validation rules, crafting guidance) lives
> in [`Imported_Intelligence/README.md`](../../Imported_Intelligence/README.md).

## The documents

IDENTITY+SOUL are one **sealed graph**, and the operator profile is a graph
too. An instance sealed with the three flat JSON documents — USER
(`memory.user`), IDENTITY (`memory.identity`) and the sealed SOUL
(`soul.invariant`) — keeps them (below):

| Artifact | Where | Sealed? | Source |
|---|---|---|---|
| IDENTITY+SOUL graph | `soul.invariant`, doc `soul`, inner value `{format:"graph.v1", name, nodes, edges}` | Yes — SHA-256 over the pretty-printed inner value, verified by embra-trustd at every boot | Imported `.graph.json` file, or the deterministic transformer over the conversationally-collected flat docs |
| USER subgraph | `memory.user`, doc `user`, same `graph.v1` shape | No (profiles are mutable in principle) | Deterministic transform of the Phase-1 flat profile at the seal/import transition |
| Live KG projection | `identity.graph` collection (one doc per node, `_id` = graph node id) + `memory.edges` (one doc per edge) | Derived | Rebuilt insert-missing-only from the two docs above at every boot |

**A flat soul is read as it is.** Graph mode is detected by the sealed
inner value's `format == "graph.v1"` marker (plus a nodes array) — a flat
soul can never trip it. Every consumer is dual-mode; the flat-soul render
paths are pinned by golden-hash tests, so an instance with a flat soul
keeps its prompt byte for byte and its verification.

## Sealing

`seal_soul` pretty-prints the inner value, SHA-256s it,
writes the envelope `{_id:"soul", soul, sha256, sealed_at, sealed:true}`
and the hash to `/embra/state/soul.sha256`. embra-trustd recomputes the
same bytes at every boot and embrad HALTs on mismatch. The canonical graph
value is deterministic — nodes sorted by id, edges by (src, dst, relation),
comments stripped, the resolved display name injected — so re-serialization
is byte-stable.

Two properties are load-bearing:

- **Workspace `serde_json` must never enable `preserve_order`.** Both
  embra-brain and embra-trustd serialize maps alphabetically (the
  default); flipping that feature re-orders keys and every sealed
  instance — flat or graph — fails boot verification.
- **The display name lives OUTSIDE the seal** in `SystemConfig.name`
  (the canonical doc carries a copy for self-containedness; `set_name`
  writes the config and, where it exists, the `name` of `memory.identity`,
  and never the sealed graph — the seal never moves).

## The KG projection

Node docs align with semantic-node field names (`content`, `tags`,
`access_count`, `last_accessed`) so traversal previews, ranking, and
access-touches work unmodified. Edges land in `memory.edges` with
`source/target_collection: "identity.graph"`, weight 1.0, and provenance
under `metadata.origin` (`identity_import` for the sealed graph,
`user_profile` for the operator subgraph).

- **Free-form relations traverse.** `EdgeType::Other(String)` carries any
  non-empty relation string through `parse_edge`, traversal windows, the
  dump, and operator edge-type filters. `knowledge_link`'s strict
  validation is unchanged — the intelligence still cannot mint edge
  types; only the projection and a seed pack write them, and
  `knowledge_restore` writes no free-form relation (both write theirs
  back at boot).
- **Identity nodes are untouchable from creation.** `knowledge_update` and
  `knowledge_unlink_node` remain restricted to `memory.semantic`/
  `memory.procedural`. Memories link INTO identity nodes via the normal
  `knowledge_link` (brain-created types only).
- **The reconcile heals, and restores.** Every boot,
  `ensure_identity_projection` compares the projection against the sealed
  doc and the graph-shaped `memory.user`, node by node and edge by edge,
  and inserts what is missing — never patching existing docs (access
  counts survive). A deleted identity edge comes back at the next boot:
  the sealed doc outranks runtime mutation.
- **Deliberately absent from bulk retrieval.** Identity nodes are not in
  enrichment's prefetch — the full sealed graph already rides the system
  prompt. Retrieval does no graph expansion, so they do not surface
  there at all, which is the intended state: they
  also carry `tags: []`, so they could never produce a tag hit, and they
  are not embedded. They remain reachable through `knowledge_traverse` /
  `knowledge_dump` (`identity` collection) and through the projected
  `memory.edges`.

## Prompt rendering

Graph-mode instances get `operational_mode_graph`: the legacy SOUL and
IDENTITY precedence tiers collapse into one `SEALED IDENTITY GRAPH` tier
(immutable, outranks all), rendered as **all node texts grouped by type**
(anchor type first, others alphabetical with counts). Edges are counted,
not listed — they are traversal territory. The render comes from the
sealed doc, never the live projection, so the prompt is byte-stable per
seal and the provider cache stays warm. `/soul`, `introspect`, `/identity` where
there is no identity document (an imported identity has none), and the
guardian replicant check all render through the same seam
(`render_sealed_graph`; the replicant check reaches it through
`render_constitution`'s graph arm, the others call it directly), so a graph soul reads as prose
everywhere.

The `USER PROFILE` section renders the graph-shaped `memory.user` through
the same grouped renderer (operator anchor first).

## Learning-Mode import

After Phase 1 (the operator profile) completes, embraOS scans:

1. `EMBRA_IMPORT_DIR` (env; dev-mode override — when set, the only dir),
2. else `/embra/state/imported-intelligence/` (operator-provisioned via
   `seed-state.sh --import-dir`, which writes to a raw disk image) ∪
   `/usr/share/embra/imported-intelligence/` (baked from the repo's
   `Imported_Intelligence/` at image build: the route for a machine installed
   from the ISO or run from a converted disk) — STATE wins filename
   collisions.

Valid `.graph.json` candidates appear in a selector ("Build identity
conversationally" is the default); invalid files are reported with every
violation listed. Picking a candidate shows a summary (name, counts, node-
type histogram, the self node's text) and asks before the seal, which is
irreversible: the operator types `seal` and the four digits that the question
shows, made from the graph that would be sealed. A "yes" or other digits seal
nothing, and the question is asked again; any other line returns to the
selector. At the selector a reply that names none of the options goes on
conversationally and to no model, and a console that attaches again before the
identity phase ends is offered the import again. On confirmation: canonicalize → seal → project → operator
profile graph-ified → display name synced to config → Learning jumps to
Phase 4 (toolset) and completes normally. Phase 5 (Confirmation) uses an
import-aware prompt: the sealed graph renders as grouped prose in place of
the separate identity/soul documents, presented as already sealed — the
model neither reports the identity as "unpopulated" nor re-warns about a
seal that happened at import confirm. Declining continues the
conversational flow, where the same graph machinery runs at Phase-3 seal
time via the deterministic transformer.

A disconnect mid-dialogue writes nothing and re-offers on the next
learning loop.

### A soul built in the conversation

embraOS asks the operator itself before it seals one: the model's word that they
agreed seals nothing. Once the model calls the soul phase complete, the console
shows what would be sealed, the identity and the soul in one, under the headings
that `/soul` has for it afterwards, and asks as it does at an import. The answer
is typed:

- **`seal` and four digits** seals it. The question shows the digits, and they
  are made from what would be sealed: those of another version, or of an identity
  that has changed since, do not fit, and the question is asked again.
- **`back to identity`** opens the identity phase again, since the identity is
  sealed with the soul. The model is handed the stored one, which stays until
  this phase ends with another. The soul phase follows, and the question at its
  end.
- **A message** goes on in the conversation, and the phase stays open. The digits
  stay good at that console as long as no newer version of the soul is written,
  whether or not a model answers meanwhile.

A "yes" seals nothing and goes to no model, since it can have been sent before
the question was there: the question is asked again. So it is where the database
refuses the seal.

From its first question on, the conversation of the soul phase stays while the
brain runs. A console that comes into Learning Mode goes on with it: it shows the
last reply, and asks about the newest version of the soul where that is whole,
also one that the model has only proposed. A phone that is locked while its owner
reads, or while a reply is still being written, loses nothing, and `/provider`
changes the model under the conversation. Where an answer was cut for what the
conversation holds, the phase begins anew behind that command, as the console
says there.

### Consoles that leave, and two at once

A console that leaves Learning Mode (a tab closed, a phone that locks) ends
nothing that is under way: a reply that is being written is read to its end, and
what it completes is stored. A console that comes meanwhile begins behind that
reply. The phases that had
completed are stored, and the next console takes up after them; the phase that
was in progress starts again, but for a soul phase whose question was asked.
Behind the seal none does: a console that leaves in the confirmation ends
Learning Mode. A
model call that fails ends no phase: the phase stays open and the operator's
next message is one more turn of it. An answer that was not finished (declined
by the provider, cut at a limit of its length) ends no phase either, whatever
stands in it. Nor does a phase end that the model calls
complete without having written the phase's own document in it (the operator's
profile, the identity, the soul): a document from an earlier phase does not
stand in for it, nor an earlier version for one that was cut in its middle or
is no JSON. The console says what is missing, nothing is stored, and the
model is told in front of the operator's next message.

Two consoles can be in Learning Mode at once: the web console keeps a
console of its own attached beside a chat client's, and each runs its own
conversation. The first to complete a phase stores its document; a console
that completes the same phase afterwards adopts the stored one and writes
nothing over it. An identity phase that the operator went back to replaces the
stored one, and the first console to complete it does so. A console still in a phase before the seal when another
one seals writes nothing, announces the sealed soul and follows it. A
phase whose completion fails (the database refused the write) says so and
stays open: the operator's next message is the next turn, and no turn is
run without one (`grpc_service/learning_loop.rs::complete_phase`). A soul the
database refuses can be sealed again.

A boot halts on a soul without its hash and on a hash without its soul, so a
seal is made in an order that a boot can take wherever it is cut. The hash goes
to STATE first, as a line of the mark of the seals that are being made
(`soul.sealing`), then the soul into the database; once DATA is written out the
hash is stored as `soul.sha256`, and the mark goes. embra-trustd takes a soul
whose hash is not stored yet by its line of the mark, and the brain stores the
hash at its next look. A mark without a soul is no seal, and Learning Mode goes
on (`embra-boot/src/seal.rs`, `learning/soul.rs`).

Where the database does not say whether it took the soul, the console is told
so, and the same seal is tried again until that is known. Commands are answered
between two tries, `/reboot` among them, and a message goes to no model. A
machine that starts again in that time is sealed if the soul had reached the
disk, and goes on with Learning Mode if it had not. What a console does behind
its seal and did not get to, the next start does: the graph's projection, the
operator's profile as a graph, and an imported graph's name, which is noted in
the configuration ahead of the seal
(`identity_graph/project.rs::ensure_identity_projection`).

No turn runs on a machine without a soul, and a console that attaches there
makes no session. Where Learning Mode cannot begin, since no provider can be
built from the stored configuration (no model, no address) or what was learned
before could not be read, the console says why
and answers commands alone: `/provider --setup` names a provider that works, and
the next message goes on with Learning Mode. A provider that is there and
refuses a request (a revoked key, a model that is gone, a server that is off)
fails that message alone: the phase stays open, and goes on once the provider
answers. `/provider` changes the provider meanwhile: it sets Learning Mode aside
at that console, where every command is answered and no message goes to a model,
and the next message takes Learning Mode up again at the beginning of the phase
it was in, or in the conversation about the soul once its question was asked. Where
another console seals the soul meanwhile, that message goes to
no model: the console says so and goes into the session. Behind the seal, in the
confirmation phase, `/provider` ends Learning Mode and is answered in the
session. While a seal is being finished it is not run, like every command that is
not answered before a session: the console says so, and it is typed again
afterwards.

## Migration ceremony — re-sealing a pre-existing instance

Moves a production text-soul instance onto a graph identity (e.g.
`Embra_IDENTITY-SOUL.graph.json`, derived from the production documents)
**with all memories preserved and no re-answered questions**. The
operator profile survives and is graph-ified during the import. The
shipped graphs name no operator (`the_shipped_identities_name_no_operator`):
Embra's has an `operator` node that describes the role, and the profile's
`user_operator` node links to it; Meridian's has none, and no such link is
written.

The steps are for a text soul. An instance whose soul is already a graph
keeps, after these steps, the nodes and edges of its former graph in
`identity.graph` and `memory.edges` beside the new ones, and a node whose id both graphs have keeps its former text
there: the projection adds nodes and changes none. The system
prompt is rendered from the sealed document and has the new text alone.

Do a **dry-run on a copy of DATA first**. The QEMU port forwards do not
include WardSONDB and the OS has no shell, so the edits happen offline
from the host, using the workspace's own `wardsondb` binary against the
loop-mounted partition. The steps are written for a raw disk image
(`embraos.img`) on the build host. A machine installed from the ISO and a
disk converted for a hypervisor have no image file to loop-mount: these
steps do not cover them. Nor do they cover an image whose STATE and DATA are
encrypted: a LUKS2 partition is not mounted from the host.

1. Stop the instance.
2. **Back up** (`scripts/embraos-backup.sh`, which refuses while the VM runs, or a
   raw image copy).
3. Loop-mount DATA by byte offset, found by its GPT name (the `seed-state.sh`
   pattern; the offset form works on both layouts — a Phase 1 image's GPT
   starts at sector 34, which `losetup --partscan` mishandles):
   ```bash
   read -r start sectors < <(partx -g -o START,SECTORS,NAME embraos.img | awk '$3 == "data" { print $1, $2 }')
   sudo mount -o loop,nosuid,nodev,noexec,offset=$((start * 512)),sizelimit=$((sectors * 512)) \
        embraos.img /mnt/embra-data
   ```
   DATA is the partition named `data` (the fifth on the Phase 2 layout, the
   fourth on a Phase 1 image). On macOS, do this inside a privileged container —
   `./scripts/seed-state-mac.sh` shows the pattern.
4. Run the vendored server against it. The files on DATA are root's, so it is
   built first and started with `sudo`:
   `cargo build -p wardsondb`, then
   `sudo ./target/debug/wardsondb --data-dir <mount>/wardsondb --bind 127.0.0.1 --port 8099 --storage-engine <fjall|rocksdb> --log-file /tmp/wardsondb-ceremony.log`
   — `--bind 127.0.0.1` keeps the copy off the network (the server's default
   is every interface, and this run has no key);
   `--storage-engine` is REQUIRED (no default) and must match the
   engine the instance was built with; the data dir's `.engine` marker
   locks it and the server errors on a mismatch, so a wrong pick fails
   loudly rather than corrupting anything. No `--api-key` → no auth
   headers needed on the curl calls below.
5. Delete the two learning anchors — note the asymmetry:
   - `curl -X DELETE http://127.0.0.1:8099/soul.invariant` — the whole
     **collection** (the soul of an early release stands in it under another id);
   - `curl -X DELETE http://127.0.0.1:8099/memory.identity/docs/identity`
     — the **doc** only (the resume-seed reads it by id).
   - `memory.user` — **deliberately untouched.**
6. Stop wardsondb cleanly; unmount DATA.
7. Mount STATE the same way (the partition named `state`: the fourth on the
   Phase 2 layout, the third on a Phase 1 image): `rm soul.sha256` — this step is not
   optional. A stored hash with no soul document is what trustd reports
   as tamper or data loss (`Soul document missing but a sealed hash is
   stored`), and embrad halts on it; the two deletions belong to the same
   stopped window. Place the graph file in `imported-intelligence/`
   (create the dir if absent). Unmount.
8. Boot. trustd reports "no soul exists" → embrad allows the learning
   boot (no HALT). If the machine halts instead, the hash was left in
   place: read `/embra/state/halt_reason` (QUICK-START, "Halted boot"),
   remove `soul.sha256` and boot again. The resume-seed finds
   `memory.user` intact, skips Phase 1, and lands directly on the import
   selector. Import → confirm → Phase 4/5 → Operational.
9. Verify: `/soul` shows the grouped graph; `introspect` shows all three
   sections graph-aware; `knowledge_graph_stats` counts the identity
   nodes and edges alongside the pre-existing graph; reboot once more and
   confirm trustd verification passes and the reconcile logs no healing.

End state: a fully graph-native instance — sealed IDENTITY+SOUL graph,
graph-shaped operator profile, complete KG projection — with every
memory, session, and knowledge node it had before.

## Schema & invariants summary

- Schema **v13**: the `identity.graph` collection (collection-create only;
  harmless-empty on legacy instances). Projection data is derived by the
  every-boot reconcile, never by the versioned ladder.
- Proto unchanged (the import dialogue reuses `SetupPrompt`/`UserMessage`).
- Graph-mode instances get exactly one prompt-cache reset at seal time
  (by design); legacy instances get none.
