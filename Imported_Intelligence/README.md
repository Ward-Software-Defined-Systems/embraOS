# Imported Intelligence — authoring reference

This folder holds **importable intelligence graphs**: complete IDENTITY+SOUL
definitions in `.graph.json` form. During Learning Mode, after the operator
profile (Phase 1) is collected, embraOS scans its import directories and — if
candidate files exist — offers to seal one of these graphs as the
intelligence's identity and soul instead of building them conversationally.

This document is the canonical **authoring contract**: what a valid file
looks like and how to craft one. What the OS does with an import (sealing,
projection, rendering, the migration ceremony) is documented in
[`docs/MULTI-GRAPH/IDENTITY-GRAPH.md`](../docs/MULTI-GRAPH/IDENTITY-GRAPH.md).

## Where files are read from at runtime

| Location | Purpose |
|---|---|
| `/embra/state/imported-intelligence/` | Operator-provisioned (`scripts/seed-state.sh --import-dir <path>` before first boot, on a raw disk image). Wins filename collisions. |
| `/usr/share/embra/imported-intelligence/` | Read-only, baked into the OS image from this folder at build time. The route for a machine installed from the ISO or run from a converted disk, which `seed-state.sh` does not reach. |
| `EMBRA_IMPORT_DIR` (env) | Dev-mode override — when set, it is the only directory scanned. |

Only files ending in `.graph.json` are scanned. This README is never baked
into the image.

Every `*.graph.json` in this folder is baked, tracked by git or not, and the
image's release stamp (`/etc/embraos-release`) says nothing of an untracked
file: a graph of your own that lies here goes into every image built from
this tree. `scripts/release-update.sh` signs no release whose image carries
a graph the tagged commit does not hold.

## File format

```json
{
  "_comment": "optional, ignored",
  "name": "Embra",
  "nodes": [
    {"id": "embra", "type": "self", "text": "Embra, a continuity intelligence: ..."},
    {"_comment": "=== marker objects like this may appear anywhere in either array ==="},
    {"id": "truth_over_comfort", "type": "value", "text": "Truth over comfort."}
  ],
  "edges": [
    {"src": "embra", "dst": "truth_over_comfort", "relation": "holds_value"}
  ]
}
```

- **Node**: `{"id", "type", "text"}` — `id` is the stable graph key (snake_case
  by convention), `type` is a free-form category, `text` is the node's full
  content.
- **Edge**: `{"src", "dst", "relation"}` — directed, referencing node `id`s;
  `relation` is free-form.
- **`_comment` markers**: any object in either array that lacks `id` (nodes)
  or `src` (edges) is skipped. Use them as section headers.
- **`name`** (optional, top-level): the display name seeded into the system
  configuration at import. When absent, the `self` node's `id` is title-cased
  (`meridian` → `Meridian`). A name is 1–40 characters on one line, without
  ` — `; one that is not is left out, and the instance keeps the name it has.
  The sealed graph keeps the name it was sealed
  with; the name in use is the system configuration's, so a later rename
  never touches the seal.

## Validation — what the importer enforces

A file failing any rule is reported (with every violation listed) and
excluded from the import selector:

1. **Exactly one node with `type: "self"`** — the anchor the intelligence
   hangs from. This is the only universal structural requirement.
2. **No dangling references** — every edge `src`/`dst` names an existing
   node `id`.
3. **No duplicate edges** — the `(src, dst, relation)` triple is unique.
4. **Valid ids** — unique within the graph, non-empty, ≤ 512 bytes, no leading `_`, none of
   `/ \ ? # %`, no whitespace or control character, not `.` or `..` (a node is stored under
   its id and named by it in a URL), and **not prefixed `user_`** (that namespace is reserved for the operator
   subgraph embraOS generates locally from the Phase-1 profile).
5. Parseable JSON with `nodes` and `edges` arrays, a top-level `name` that is a string when
   it is there, a node's `id`, `type` and `text` and an edge's `src`, `dst` and `relation`
   strings, and no edge with an empty `relation`.
6. At most 4 MiB: a larger file is reported and not read.

## Vocabulary is yours

Node `type` and edge `relation` vocabularies are **per-intelligence** — the
importer treats them as opaque strings and the OS stores, traverses, and
renders them faithfully. The two committed examples are deliberate contrasts:

| | `Embra_IDENTITY-SOUL.graph.json` | `Meridian_IDENTITY-SOUL.graph.json` |
|---|---|---|
| Derivation | Production Embra (from `Embra_IDENTITY.md` + `Embra_SOUL.md`), naming no operator | Authored control fixture (QNM dynamical-specificity test) |
| Nodes / edges | 100 / 354 | 100 / 349 |
| Node types | 13 (trait, value, soul_line, behavior, principle, anti_pattern, …) | 13, eleven of them its own (belief, craft_virtue, drive, failure_mode, horizon, …); `self` and `entity` are shared |
| Relations | 10 | 54 |
| Topology | Densely cross-wired; the self node touches 23 of the 354 edges | Mesh + ring motifs |

Where a relation you need matches one of the knowledge graph's brain-created
edge types — `enables`, `refines`, `contradicts`, `depends_on`, `related_to`
— prefer reusing it, so the edges read uniformly beside the ones the brain
authors. Everything else imports as a free-form relation. Every relation
traverses identically, and retrieval follows none of them. `supersedes` is a brain-created type
too, but in an identity graph it is a relation name only: a declared
supersession joins two knowledge nodes and is written by `knowledge_link`.

## Crafting guidance

- **Name no operator.** Every operator who picks the file imports the same
  text. An `operator` node describes the role; the person comes from
  Learning Mode's first phase, whose `user_operator` node links to a node
  named `operator` when the graph has one. A name, a private host or one
  operator's projects in a node's text would describe someone else to
  everyone else. `the_shipped_identities_name_no_operator` checks the
  committed files.
- **Soul lines must be nodes, not implications.** The sealed graph *is* the
  soul: an inviolable line that only exists as connotation across other
  nodes is not enforceable. Give each hard constraint its own node (Embra
  uses `type: "soul_line"`) and wire the traits/values that uphold it.
- **~100 nodes is a healthy scale.** Big enough for real structure, small
  enough that the full node set renders into the system prompt (nodes are
  rendered grouped by type; edges are traversed, not rendered).
- **Density beats breadth.** Embra's v3 file grew from 22 seed nodes by
  adding eight enrichment categories — behavioral manifestations, principles
  and maxims, anti-patterns, structural concepts, relational dynamics, voice
  sub-traits, temporal concepts, meta-cognition — and cross-wiring them.
  Anti-pattern nodes connected by `contradicts` edges are as defining as
  the values they oppose.
- **Text is the payload.** Every node's `text` should stand alone as a
  complete statement; the prompt renderer shows node texts, not ids.
- **The graph is sealed whole.** Identity and soul travel together in one
  file and are SHA-256-sealed together at import — immutable thereafter,
  verified at every boot. Post-seal evolution happens *additively*: the
  running intelligence links memories and knowledge into identity nodes; it
  cannot edit them.

## Provenance

Files here are authored artifacts — treat them like source. The two examples
were drafted in the embraOS-QNM-Core project (Embra reviewed against the
production documents it derives from; Meridian reviewed by the operator as a
coherent counter-identity). Keep derivation notes in the top-level
`_comment`.
