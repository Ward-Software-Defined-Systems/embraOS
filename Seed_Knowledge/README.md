# Seed Knowledge Packs (`knowledge.v1`)

Curated packs of knowledge-graph nodes and edges that the brain loads into
the **live** knowledge collections (`memory.semantic` / `memory.procedural`
+ `memory.edges`) on every boot. Five packs ship committed: `embraos-core` is
the OS knowing itself (boot chain, the clock, the network with `/network` and
Wi-Fi, services, storage model, the two OS
slots with updates, backups and installation, trust/soul mechanics, the
constraint surface, a layered answer-questions-about-yourself procedure and
one for taking the operator through an update — stable architecture only,
volatile counters deliberately excluded in favor of live-source pointers), `embraos-kg`
teaches an instance how its own memory works, `embraos-guardian` is
the Guardian tool-authoring reference (the sandbox contract, the vendored
guest APIs, and the pitfalls where general Rust training conflicts with
the scoped `no_std` environment), `embraos-git` covers self-hosted
git servers (how a private CA becomes trusted, from the image's
certificates and the `/embra/state/ca-certificates/` drop-in that `/ca import` fills, `/git-token` per-host
auth, the `gl_*` GitLab tools, and the TLS/auth/DNS diagnosis flow), and
`embraos-swarm` covers embraOS-Epoch-Swarm (experimental: what an epoch
is, how its members speak, who may join one, and three procedures, a
member's work, the leader's, and the operator's commands in order);
operators can ship their own packs the same way. This is the `Imported_Intelligence/` pattern applied to
knowledge instead of identity — packs are **mutable knowledge**, never
sealed, and never touch `identity.graph`.

This folder's `*.knowledge.json` files are baked read-only into the OS
image (`post_build.sh` → `/usr/share/embra/seed-knowledge/`). This README
is host-side documentation and is not baked. Every `*.knowledge.json` here is
baked, tracked by git or not: a pack of your own belongs in STATE (below),
and `scripts/release-update.sh` signs no release whose image carries a pack
the tagged commit does not hold (it reads the image with `unsquashfs`; on a
host without one it signs under `--allow-imported-cas` alone, and then says
that the packs were not compared).

## Where packs load from

| Source | Path | Notes |
|---|---|---|
| Rootfs (baked) | `/usr/share/embra/seed-knowledge/` | the committed packs |
| STATE (drop-in) | `/embra/state/seed-knowledge/` | the operator's own packs. A copy of a pack the OS ships is **ignored** — the image's copy loads, and the boot journal names the copy. (Should a shipped pack fail to load, which the journal reports, a STATE copy of it loads in its place.) |
| Dev override | `EMBRA_SEED_DIR` env | when set, the **only** directory scanned |

`scripts/seed-state.sh --seed-dir /path/to/packs` copies packs into STATE
before first boot, on a raw disk image; a machine installed from the ISO or
run from a converted disk has no step for that yet. Seed your own packs there, not a copy of `Seed_Knowledge/`:
the OS's packs are in the image, and a copy in STATE would be ignored at boot
(it would otherwise pin the pack to the day it was copied, through every
later image and every restored backup). Files must end in `.knowledge.json` and stay under
4 MiB. Two files whose packs share a `name` conflate the loader's
fast-path counts — the first file in scan order wins (the image's directory
before STATE, file-name order within each) and the other is skipped with a
boot-journal warning.

## The ensure-present contract (read this before editing a live instance)

The boot reconcile inserts what is missing by node `_id` and, for the nodes
that exist, compares what the pack decides — text, category, tags, steps,
outcomes — with what is stored. Consequences:

- **Edits stick.** `knowledge_update` on a seeded node is never overwritten.
  Seeding writes `updated_at` equal to `created_at`; an edit stamps a later
  `updated_at`, and the reconcile leaves such a node alone. The boot journal
  names every edited seed node once per pack (`knowledge_seed`), and
  `knowledge_graph_stats` lists them on demand, per collection.
- **Deletions resurrect.** Deleting (or `knowledge_merge`-ing away) a node
  whose id is still listed in a pack brings it back at the next boot. To
  remove seeded knowledge permanently, revise the pack.
- **Revisions keep their ids.** A released pack that changes a node updates
  it in place at the next boot, when the operator never edited it: the node
  is stamped `seed_revised_at` and, when its text moved, embedded again. An
  edge the pack no longer lists is removed. A node the pack no longer lists
  stays until the operator removes it — so a claim is withdrawn by changing
  the node, not by dropping it. A revision that changes a node's tags
  derives its automatic edges again for the new tags; edges of tags it
  dropped stay, as automatic edges are never deleted.

Seeded nodes are otherwise **ordinary graph citizens**: retrieval,
enrichment, traversal, `knowledge_audit`, `knowledge_merge`, and
`knowledge_update` treat them exactly like promoted knowledge. Their
provenance is visible (`origin: "knowledge_seed"` + `pack` on the node;
`metadata.origin`/`metadata.pack` on edges) and counted by
`knowledge_graph_stats`.

## Format

```json
{
  "format": "knowledge.v1",
  "name": "my-pack",
  "description": "optional one-liner",
  "nodes": [
    { "_comment": "objects without an 'id' are comment markers" },
    {
      "id": "seed_example_fact",
      "kind": "semantic",
      "category": "fact",
      "content": "One self-contained claim, written to be used in conversation.",
      "tags": ["lowercase", "single-word"]
    },
    {
      "id": "seed_example_proc",
      "kind": "procedural",
      "title": "Short verb phrase",
      "description": "What this procedure achieves.",
      "steps": ["First step", "Second step"],
      "outcomes": { "success": "…", "failure": "…" },
      "tags": ["topic"]
    }
  ],
  "edges": [
    { "src": "seed_example_fact", "dst": "seed_example_proc", "relation": "enables", "weight": 0.9 }
  ]
}
```

Field rules (validation collects **every** violation at once and reports
them in the boot journal; an invalid pack is skipped, never partially
applied):

- `format` must be `"knowledge.v1"`; `name` non-empty (it namespaces the
  loader's bookkeeping — keep it stable across releases of the same pack).
- **Node ids**: non-empty, ≤ 512 bytes, no leading `_`, none of
  `/ \ ? # %`, no whitespace or control character, not `.` or `..` (a
  node is stored under its id and named by it in a URL), unique within
  the pack; the `user_` prefix is reserved for the operator profile. A `seed_<pack>_<topic>` convention is recommended (not
  enforced) — ids share the `_id` namespace with server-minted UUIDs and
  identity slugs.
- `kind: "semantic"` needs `category` (one of `fact`, `preference`,
  `decision`, `observation`, `pattern`) and non-empty `content`.
- `kind: "procedural"` needs non-empty `title` and `description`;
  optional `steps` (array of strings, written 1-based into the structured
  shape) and `outcomes` (both `success` and `failure`, or neither).
- `tags` is required on every node (an empty array is allowed). Lowercase,
  single-word, reusing the instance's established vocabulary — exact
  lowercase match is what makes seeded knowledge retrievable.
- **Both arrays are required.** A pack without edges writes `"edges": []`;
  a pack without one of the two is refused whole, with the reason in the
  brain's log.
- **Edges** start at a node of the pack that lists them (`src`). `dst` is a
  node of the same pack or of another pack that is loaded: the five
  committed packs link into one another this way. An edge whose `dst` no
  loaded pack provides is not written, and the boot journal names it at
  every boot — the pack it points into is not installed, or the id is
  misspelt. `relation` is free-form
  (the built-in vocabulary — `enables`, `contradicts`, `refines`,
  `depends_on`, `related_to` — is recommended so the edges read uniformly
  next to brain-authored ones; a pack's `supersedes` is a relation name
  only, because a declared supersession is written by `knowledge_link`
  alone); `weight` optional, default `1.0`, must be
  in `(0.0, 1.0]`; duplicate `(src, dst, relation)` triples are rejected.

## What the loader does with a pack

Per boot, per pack, on the healthy path: two filtered node counts and one
spot-probe, then the revision pass over the pack's stored nodes, the read
that retires the edges the pack no longer lists, and one edge count; on
mismatch, an insert-missing walk writes absent nodes (and gives
each **freshly inserted** node one auto-edge derivation pass, wiring its
tags into the operator's existing knowledge, where a configuration is
stored at that boot: a new instance's first boot has none yet), then
probe-inserts absent edges. A listed node that the revision pass's read does not find among the
pack's stored nodes is written back the same way, whatever the counts say:
a node the pack once listed and dropped stays, and would cover for it. The nodes of every pack come before any edge, so an edge into
another pack finds its node. An edge that already exists is left alone,
whoever made it: a link the intelligence made by hand before a pack listed
it stands in for the pack's edge. Everything is warn-don't-fail — a broken
pack never blocks boot.

Every committed pack in this folder is parsed and validated by the test
`committed_seed_packs_validate` (`crates/embra-brain/src/knowledge/seed.rs`),
so `cargo test` fails before an invalid pack can ship in an image. Two more
tests read the committed packs together:
`every_edge_of_the_committed_packs_ends_at_a_committed_node`, and
`the_committed_packs_are_one_connected_graph` — every node of the five
packs is reachable from every other through the edges the packs list, so a
fresh instance boots with its seed knowledge in one piece. A node added
without an edge to the rest fails that test. A fourth,
`the_committed_packs_name_no_person_or_private_host`, reads each committed
pack's text: every instance loads these packs, so one names no person and
no private host, and an example uses an example host.
