//! `knowledge_restore`: the records of a dump or removal file back into the
//! graph, by id.
//!
//! A removal record (`knowledge/removal.rs`) and a `knowledge_dump` file
//! share one format, so what a sweep, an unlink or a `forget` took out can
//! be put back, and a snapshot taken before a change can be replayed. The
//! restore is additive: a record whose id is present is skipped, nodes go
//! before edges, an edge is inserted only when both of its ends exist,
//! `identity.graph` records and the projection's edges are refused (the
//! projection is rebuilt from the sealed soul at boot), and a slim node
//! record (no `data`) cannot be restored.
//!
//! The file is any file of the workspace, where the file tools write, so
//! a record is held to what the graph's own writers write, whoever wrote
//! it. An edge has a built-in relation, spelt as the graph spells it (a
//! free-form one is a seed pack's or the projection's alone, and both
//! write theirs back at boot: an edge of a pack this instance loads is
//! left out, any other free-form one is refused), a weight above 0 and at
//! most 1, and two different ends, each a node of the collection the
//! record names for it; one of `knowledge_link`'s six relations passes
//! that tool's checks, no second edge of the same source, target and
//! relation and, for a declared supersession, two knowledge nodes and no
//! reverse declaration (`unwritable`, `Pass::edge`, `Pass::link`). A
//! node's vector is computed again from its text by this instance's
//! model, once the edges are placed, and one the file carries is not
//! taken: the index is filled from what is stored, and a vector says
//! where a node ranks. A node record's other fields are written as the
//! file gives them.
//!
//! The set is read twice, a line at a time (`tools.rs::SetLines`): once
//! for its nodes and once for its edges. What a run holds of it is the
//! ids it placed, never the documents.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::config::SystemConfig;
use crate::db::client::{segment_ok, Segment};
use crate::db::WardsonDbClient;
use crate::embedding::write::embed_node;
use crate::tools::jail;

use super::seed::ORIGIN_SEED;
use super::tools::{node_homes, resolve_dump_collections, resolve_dump_set, SetLines, DUMP_COLLECTIONS, RECORD_LINE_MAX, SUPERSESSION_COLLECTIONS};
use super::types::{EdgeType, SUPERSESSION_KEY};

/// The fields the server sets on an insert, stripped from a record before
/// it is written: the intent is explicit, and `_created_at` is not
/// restorable (the server stamps now; the stored `created_at` is the
/// record's own).
const SERVER_FIELDS: [&str; 4] = ["_rev", "_created_at", "_updated_at", "_received_at"];

/// The provenance of an identity projection's edges, rebuilt at boot.
const PROJECTION_ORIGINS: [&str; 2] = ["identity_import", "user_profile"];

const IDENTITY_COLLECTION: &str = crate::identity_graph::IDENTITY_COLLECTION;

/// What `embed_node` patches onto a node: never taken from a record.
const VECTOR_FIELDS: [&str; 3] = ["embedding", "embedding_model", "embedding_updated_at"];

/// What became of one record.
#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Inserted,
    Present,
    Slim,
    EndMissing,
    IdentityRefused,
    /// An edge of a seed pack this instance loads: the pack writes it
    /// back at boot.
    SeedLeftOut,
    /// No writer of the graph writes this record, and why.
    Refused(String),
    NotSelected,
    Malformed(String),
    Failed(String),
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Tally {
    inserted: usize,
    present: usize,
    slim: usize,
    end_missing: usize,
}

/// The report of one run, rendered by `render`.
#[derive(Debug, Default)]
struct Report {
    source: Option<String>,
    /// Per collection, in dump order (`DUMP_COLLECTIONS`).
    tallies: Vec<(&'static str, Tally)>,
    identity_refused: usize,
    seed_left_out: usize,
    refused: usize,
    refused_first: Option<String>,
    not_selected: usize,
    malformed: usize,
    malformed_first: Option<String>,
    failed: usize,
    failed_first: Option<String>,
    /// Restored nodes whose vector was computed again, and those that
    /// were left without one (no model on the instance, or a failure).
    embedded: usize,
    unembedded: usize,
    records: usize,
}

impl Report {
    fn inserted(&self) -> usize {
        self.tallies.iter().map(|(_, t)| t.inserted).sum()
    }

    fn tally(&mut self, collection: &'static str) -> &mut Tally {
        if let Some(i) = self.tallies.iter().position(|(c, _)| *c == collection) {
            return &mut self.tallies[i].1;
        }
        self.tallies.push((collection, Tally::default()));
        &mut self.tallies.last_mut().expect("just pushed").1
    }

    fn count(&mut self, collection: Option<&'static str>, line: &str, outcome: Outcome) {
        self.records += 1;
        match outcome {
            Outcome::Inserted => self.tally(collection.unwrap_or("?")).inserted += 1,
            Outcome::Present => self.tally(collection.unwrap_or("?")).present += 1,
            Outcome::Slim => self.tally(collection.unwrap_or("?")).slim += 1,
            Outcome::EndMissing => self.tally("memory.edges").end_missing += 1,
            Outcome::IdentityRefused => self.identity_refused += 1,
            Outcome::SeedLeftOut => self.seed_left_out += 1,
            Outcome::Refused(why) => {
                self.refused += 1;
                self.refused_first.get_or_insert(format!("{line}: {why}"));
            }
            Outcome::NotSelected => self.not_selected += 1,
            Outcome::Malformed(why) => {
                self.malformed += 1;
                self.malformed_first.get_or_insert(format!("{line}: {why}"));
            }
            Outcome::Failed(why) => {
                self.failed += 1;
                self.failed_first.get_or_insert(format!("{line}: {why}"));
            }
        }
    }
}

/// The canonical name of a dump collection, from the record's.
fn canonical(collection: &str) -> Option<&'static str> {
    DUMP_COLLECTIONS.iter().map(|(_, full)| *full).find(|full| *full == collection)
}

/// A record's document as written: the server's fields and the dump's
/// `type` discriminator stripped, the record's `_id` kept.
fn stripped(data: &Value, id: &str) -> Value {
    let mut doc = data.clone();
    if let Some(obj) = doc.as_object_mut() {
        for field in SERVER_FIELDS {
            obj.remove(field);
        }
        obj.remove("type");
        obj.insert("_id".into(), Value::String(id.to_string()));
    }
    doc
}

/// An edge record's relation, when it is one of the built-in ones as the
/// graph's writers spell it (`knowledge_link`'s six, the three automatic
/// ones, `derived_from`). `EdgeType::from_str` reads a name in any case and
/// with white space around it, and the record is written as the file
/// spells it: a relation spelt otherwise would be stored as one no reader
/// filters on (`"Supersedes"` with the mark declares, and no reverse check
/// finds it).
fn relation(record: &Value) -> Option<EdgeType> {
    let name = record.get("edge_type").and_then(|v| v.as_str())?;
    EdgeType::from_str(name).filter(|relation| relation.as_str() == name)
}

/// Why no writer of the graph writes this edge record, when none does.
/// The relation is a built-in one: a free-form relation is a seed pack's
/// or the identity projection's, both name their origin and both write
/// their edges back at boot. The weight is above 0 and at most 1, as
/// `knowledge_link` takes one and `derive_edges` computes one, and the two
/// ends differ. The record's own words are not repeated in the refusal:
/// they are a file's, and the reply is read by a model.
fn unwritable(record: &Value, source: &str, target: &str) -> Option<&'static str> {
    if record.get("edge_type").and_then(|v| v.as_str()).is_none() {
        return Some("it names no relation");
    }
    if relation(record).is_none() {
        return Some("its relation is not a built-in one as the graph spells it: a seed pack and the identity projection alone write another, and both write their edges back at boot");
    }
    if !record.get("weight").and_then(|v| v.as_f64()).is_some_and(|weight| weight > 0.0 && weight <= 1.0) {
        return Some("its weight is not a number above 0 and at most 1");
    }
    if source == target {
        return Some("it runs from a node to itself");
    }
    None
}

/// Whether an edge record declares a supersession: a `supersedes` edge
/// that carries the mark (`supersession.rs::superseders_from` reads no
/// other as one).
fn declares(record: &Value) -> bool {
    let marked = record.get("metadata").and_then(|m| m.get(SUPERSESSION_KEY)).and_then(|v| v.as_bool()).unwrap_or(false);
    marked && relation(record) == Some(EdgeType::Supersedes)
}

/// What a restore asks of the instance beside its database: its embedding
/// model, which gives a restored node its vector by the node's own text,
/// and the seed packs it loads, which write their edges back at boot. A
/// test stands in for both.
trait Instance {
    /// Whether the instance has an embedding model.
    async fn embeds(&self) -> bool;
    /// Embeds one node that was just written, by what the database holds of
    /// it; whether its vector is stored.
    async fn embed(&self, collection: &str, id: &str) -> bool;
    /// The names of the seed packs the instance loads.
    fn seed_packs(&self) -> HashSet<String>;
}

/// The instance itself: its model (`embedding::write::embed_node`) and the
/// packs of the image and of the operator's drop-ins
/// (`seed::scan_seed_dirs`, as the boot reads them).
struct This<'a> {
    db: &'a WardsonDbClient,
    config: &'a SystemConfig,
}

impl Instance for This<'_> {
    async fn embeds(&self) -> bool {
        crate::embedding::provider(self.config).await.is_some()
    }

    async fn embed(&self, collection: &str, id: &str) -> bool {
        match self.db.read(collection, id).await {
            // Placed some time ago, by now: it can have been edited since.
            Ok(doc) => embed_node(self.db, self.config, collection, id, &doc, false).await,
            Err(e) => {
                tracing::warn!(target: "kg::restore", "{collection}:{id} was not read back for its vector (the backfill computes it): {e}");
                false
            }
        }
    }

    fn seed_packs(&self) -> HashSet<String> {
        super::seed::scan_seed_dirs().0.into_iter().map(|file| file.pack.name).collect()
    }
}

/// Insert, or in a dry run look, by id: present ids are skipped.
async fn place(db: &WardsonDbClient, dry_run: bool, collection: &str, id: &str, doc: &Value) -> Outcome {
    if dry_run {
        return match db.read(collection, id).await {
            Ok(_) => Outcome::Present,
            Err(e) if crate::db::error::is_not_found(&e) => Outcome::Inserted,
            Err(e) => Outcome::Failed(format!("{collection}:{id} could not be read: {e}")),
        };
    }
    match db.write(collection, doc).await {
        Ok(_) => Outcome::Inserted,
        Err(e) if crate::db::error::is_conflict(&e) => Outcome::Present,
        Err(e) => Outcome::Failed(format!("{collection}:{id} could not be written: {e}")),
    }
}

/// The source line of the reply, from the file's meta record.
fn source_line(meta: &Value) -> String {
    let generated = meta.get("generated_at").and_then(|v| v.as_str()).unwrap_or("?");
    match meta.get("source") {
        Some(source) if source.get("tool").is_some() => {
            let tool = source.get("tool").and_then(|v| v.as_str()).unwrap_or("?");
            let target = source.get("target").and_then(|v| v.as_str()).unwrap_or("the graph");
            format!("removed by {tool} of {target} (generated {generated})")
        }
        Some(source) if source.get("file").is_some() => {
            format!("reshaped from {} (generated {generated})", source.get("file").and_then(|v| v.as_str()).unwrap_or("?"))
        }
        _ => format!("dump generated {generated}"),
    }
}

/// Where the nodes of the graph and of the file are: an id, and each
/// collection that holds it.
type Homes = HashMap<String, Vec<&'static str>>;

struct Pass<'a, I: Instance> {
    db: &'a WardsonDbClient,
    instance: &'a I,
    dry_run: bool,
    selected: HashSet<&'static str>,
    /// The seed packs this instance loads, by name, read when the first
    /// edge of a pack is met.
    packs: std::sync::OnceLock<HashSet<String>>,
}

/// What pass two keeps of its run: the declared supersessions and the
/// links it placed, for the checks a dry run cannot read back.
#[derive(Default)]
struct Placed {
    supersessions: HashSet<(String, String)>,
    links: HashSet<(String, String, String)>,
}

impl<I: Instance> Pass<'_, I> {
    /// `known`: the nodes of the file that are in the graph after this
    /// pass (inserted, or present), each with its collection. `to_embed`:
    /// the nodes it inserted that take a vector.
    async fn node(&self, record: &Value, known: &mut HashMap<String, &'static str>, to_embed: &mut Vec<(&'static str, String)>, report: &mut Report, line: &str) {
        let collection = record.get("collection").and_then(|v| v.as_str());
        let id = record.get("_id").and_then(|v| v.as_str());
        let (Some(collection), Some(id)) = (collection, id) else {
            report.count(None, line, Outcome::Malformed("a node record without collection or _id".into()));
            return;
        };
        if collection == IDENTITY_COLLECTION {
            report.count(None, line, Outcome::IdentityRefused);
            return;
        }
        let Some(collection) = canonical(collection) else {
            report.count(None, line, Outcome::Malformed(format!("unknown collection '{collection}'")));
            return;
        };
        if !self.selected.contains(collection) {
            report.count(None, line, Outcome::NotSelected);
            return;
        }
        if let Err(e) = segment_ok(Segment::Id(id)) {
            report.count(None, line, Outcome::Malformed(format!("id refused: {e}")));
            return;
        }
        let Some(data) = record.get("data").filter(|d| d.is_object()) else {
            report.count(Some(collection), line, Outcome::Slim);
            return;
        };
        // A vector is computed from the text it stands for, by this
        // instance's model: the record is written without the one it
        // carries, and embedded once the edges are placed.
        let mut doc = stripped(data, id);
        if let Some(obj) = doc.as_object_mut() {
            for field in VECTOR_FIELDS {
                obj.remove(field);
            }
        }
        let outcome = place(self.db, self.dry_run, collection, id, &doc).await;
        if matches!(outcome, Outcome::Inserted | Outcome::Present) {
            known.insert(id.to_string(), collection);
        }
        if !self.dry_run && outcome == Outcome::Inserted && crate::embedding::cache::EMBEDDED_COLLECTIONS.contains(&collection) {
            to_embed.push((collection, id.to_string()));
        }
        report.count(Some(collection), line, outcome);
    }

    /// Both reads of the set: its nodes, then its edges, each end a node of
    /// the graph (`ends`) or of the first read. A record is placed as it is
    /// read, so an error leaves what was placed before it.
    async fn set(&self, paths: &[std::path::PathBuf], mut ends: Homes, to_embed: &mut Vec<(&'static str, String)>, report: &mut Report) -> Result<(), String> {
        let mut known: HashMap<String, &'static str> = HashMap::new();
        let mut lines = SetLines::over(paths, RECORD_LINE_MAX);
        while let Some(read) = lines.next().await? {
            let line = read.place.as_str();
            let record = match read.record() {
                Ok(r) => r,
                Err(why) => {
                    report.count(None, line, Outcome::Malformed(why));
                    continue;
                }
            };
            match record.get("type").and_then(|v| v.as_str()) {
                // One source line, from the first meta: a set's parts share it.
                Some("meta") => {
                    if report.source.is_none() {
                        report.source = Some(source_line(&record));
                    }
                }
                Some("node") => self.node(&record, &mut known, to_embed, report, line).await,
                Some("edge") => {}
                Some(other) => report.count(None, line, Outcome::Malformed(format!("unknown record type '{other}'"))),
                None => report.count(None, line, Outcome::Malformed("a record without a type".into())),
            }
        }
        let first = lines.seen();
        for (id, home) in known {
            let homes = ends.entry(id).or_default();
            if !homes.contains(&home) {
                homes.push(home);
            }
        }
        let mut placed = Placed::default();
        let mut lines = SetLines::over(paths, RECORD_LINE_MAX);
        while let Some(read) = lines.next().await? {
            if let Ok(record) = read.record()
                && record.get("type").and_then(|v| v.as_str()) == Some("edge")
            {
                self.edge(&record, &ends, &mut placed, report, &read.place).await;
            }
        }
        // A tool of another call may have written a file of the set meanwhile.
        if lines.seen() == first { Ok(()) } else { Err("the set was changed while it was read".to_string()) }
    }

    /// Whether `pack` is a seed pack this instance loads: one that writes
    /// its edges back at boot.
    fn loads(&self, pack: Option<&str>) -> bool {
        let packs = self.packs.get_or_init(|| self.instance.seed_packs());
        pack.is_some_and(|name| packs.contains(name))
    }

    /// `knowledge_link`'s checks beyond the ends (`tools.rs::write_link`),
    /// for a record of one of its six relations: no edge of the same
    /// source, target and relation is there yet, under whatever id, and a
    /// declared supersession joins two knowledge nodes of which the target
    /// does not supersede the source already. Both are asked of the graph
    /// and of what this run placed (`placed`).
    async fn link(&self, record: &Value, relation: &EdgeType, (source, target): (&str, &str), placed: &Placed) -> Result<(), Outcome> {
        let triple = |from: &str, to: &str| serde_json::json!({ "filter": { "source_id": from, "target_id": to, "edge_type": relation.as_str() }, "limit": 1 });
        let there = |found: Result<Vec<Value>, _>, what: &str| match found {
            Ok(found) => Ok(!found.is_empty()),
            Err(e) => Err(Outcome::Failed(format!("{what} could not be checked: {e}"))),
        };
        // The same link under another id: it is there.
        if placed.links.contains(&(source.to_string(), target.to_string(), relation.as_str().to_string()))
            || there(self.db.query("memory.edges", &triple(source, target)).await, "an edge of the same source, target and relation")?
        {
            return Err(Outcome::Present);
        }
        if !declares(record) {
            return Ok(());
        }
        let home = |key: &str| record.get(key).and_then(|v| v.as_str()).unwrap_or("");
        let (source_home, target_home) = (home("source_collection"), home("target_collection"));
        if !(SUPERSESSION_COLLECTIONS.contains(&source_home) && SUPERSESSION_COLLECTIONS.contains(&target_home)) {
            return Err(Outcome::Refused(format!(
                "a declared supersession joins two knowledge nodes ({}), and the record names another collection for an end",
                SUPERSESSION_COLLECTIONS.join(" or ")
            )));
        }
        if placed.supersessions.contains(&(target.to_string(), source.to_string())) || there(self.db.query("memory.edges", &triple(target, source)).await, "the reverse supersedes edge")? {
            return Err(Outcome::Refused(format!("{target_home}:{target} already supersedes {source_home}:{source}: a node cannot supersede what supersedes it")));
        }
        Ok(())
    }

    /// `ends`: where the nodes of the graph and of the file are.
    async fn edge(&self, record: &Value, ends: &Homes, placed: &mut Placed, report: &mut Report, line: &str) {
        if !self.selected.contains("memory.edges") {
            report.count(None, line, Outcome::NotSelected);
            return;
        }
        let field = |key: &str| record.get(key).and_then(|v| v.as_str());
        let (Some(id), Some(source), Some(target)) = (field("_id"), field("source_id"), field("target_id")) else {
            report.count(None, line, Outcome::Malformed("an edge record without _id, source_id or target_id".into()));
            return;
        };
        if let Err(e) = segment_ok(Segment::Id(id)) {
            report.count(None, line, Outcome::Malformed(format!("id refused: {e}")));
            return;
        }
        let metadata = |key: &str| record.get("metadata").and_then(|m| m.get(key)).and_then(|v| v.as_str());
        let origin = metadata("origin");
        if origin.is_some_and(|o| PROJECTION_ORIGINS.contains(&o)) {
            report.count(None, line, Outcome::IdentityRefused);
            return;
        }
        // A pack this instance loads writes its edges back at boot. An
        // edge of a pack that is not loaded any more (a drop-in taken
        // away, a pack the image no longer carries) has no such writer:
        // it is held to the rules below like any other record.
        if origin == Some(ORIGIN_SEED) && self.loads(metadata("pack")) {
            report.count(None, line, Outcome::SeedLeftOut);
            return;
        }
        if let Some(why) = unwritable(record, source, target) {
            report.count(None, line, Outcome::Refused(why.to_string()));
            return;
        }
        // Each end is a node of the collection the record names for it:
        // a hop reads an edge by its end's id and collection together.
        let holds = |id: &str, home: Option<&str>| ends.get(id).map(|homes| home.is_some_and(|home| homes.contains(&home)));
        match (holds(source, field("source_collection")), holds(target, field("target_collection"))) {
            (None, _) | (_, None) => {
                report.count(None, line, Outcome::EndMissing);
                return;
            }
            (Some(true), Some(true)) => {}
            _ => {
                report.count(None, line, Outcome::Refused("it names a collection for an end that does not hold that node".to_string()));
                return;
            }
        }
        let relation = relation(record).expect("unwritable let it through");
        if relation.is_brain_created() && let Err(outcome) = self.link(record, &relation, (source, target), placed).await {
            report.count(Some("memory.edges"), line, outcome);
            return;
        }
        let doc = stripped(record, id);
        let outcome = place(self.db, self.dry_run, "memory.edges", id, &doc).await;
        if relation.is_brain_created() && outcome == Outcome::Inserted {
            placed.links.insert((source.to_string(), target.to_string(), relation.as_str().to_string()));
            if declares(record) {
                placed.supersessions.insert((source.to_string(), target.to_string()));
            }
        }
        report.count(Some("memory.edges"), line, outcome);
    }
}

/// Why a restore ended before the end of its set, with what it had placed:
/// a record is placed as it is read.
fn cut_short(report: &Report, dry_run: bool, why: String) -> String {
    let left = match report.unembedded {
        0 => String::new(),
        n => format!("; {n} node(s) are left without a vector (/embeddings backfill computes them)"),
    };
    match report.inserted() {
        _ if dry_run => format!("{why}; nothing was written (dry_run)"),
        0 => format!("{why}; nothing was restored"),
        n => format!("{why}; {n} records were placed before that, and a restore of the set again skips them{left}"),
    }
}

/// The tool: see the module comment. `root` is the workspace root (a
/// temporary one in tests).
pub(crate) async fn run_knowledge_restore(
    db: &WardsonDbClient,
    config: &SystemConfig,
    file: &str,
    collections: Option<Vec<String>>,
    dry_run: bool,
    root: &str,
) -> Result<String, String> {
    restore_with(db, &This { db, config }, file, collections, dry_run, root).await
}

/// [`run_knowledge_restore`], with what stands for the instance.
async fn restore_with(
    db: &WardsonDbClient,
    instance: &impl Instance,
    file: &str,
    collections: Option<Vec<String>>,
    dry_run: bool,
    root: &str,
) -> Result<String, String> {
    let started = std::time::Instant::now();
    if collections.as_deref().is_some_and(|c| c.iter().any(|name| name == "identity")) {
        return Err("identity is not restorable: the projection is rebuilt from the sealed soul at boot".into());
    }
    let selected: HashSet<&'static str> = resolve_dump_collections(collections.as_deref())?
        .into_iter()
        .filter(|c| *c != IDENTITY_COLLECTION)
        .collect();
    let set = resolve_dump_set(root, file).await?;
    // Where the graph's nodes are first, when edges are to be placed: an
    // end check that cannot be made places no edge, and that is known
    // before a node is written.
    let ends: Homes = if selected.contains("memory.edges") {
        node_homes(db).await.map_err(|e| format!("the graph's node ids could not be listed ({e}); nothing was restored"))?
    } else {
        Homes::new()
    };
    let pass = Pass { db, instance, dry_run, selected, packs: std::sync::OnceLock::new() };
    let mut report = Report::default();
    let mut to_embed: Vec<(&'static str, String)> = Vec::new();
    let read = pass.set(&set.paths, ends, &mut to_embed, &mut report).await;
    // Last, the vectors of the nodes that were inserted, of a set that
    // could not be read to its end too: a restore again finds the nodes
    // there and computes none. Inference takes its time (about 55 ms a
    // node), and a call the dispatcher ends during it has placed every
    // record already. A node left without a vector is said by a call that
    // answers, and `/embeddings backfill` computes it.
    if !to_embed.is_empty() {
        if instance.embeds().await {
            for (collection, id) in &to_embed {
                if instance.embed(collection, id).await {
                    report.embedded += 1;
                } else {
                    report.unembedded += 1;
                }
            }
        } else {
            report.unembedded = to_embed.len();
        }
    }
    if let Err(why) = read {
        return Err(cut_short(&report, dry_run, why));
    }
    let inserted = report.inserted();
    tracing::info!(
        target: "kg::restore",
        file = %set.describe(),
        inserted,
        present = report.tallies.iter().map(|(_, t)| t.present).sum::<usize>(),
        end_missing = report.tallies.iter().map(|(_, t)| t.end_missing).sum::<usize>(),
        refused = report.identity_refused + report.refused,
        seed_left_out = report.seed_left_out,
        embedded = report.embedded,
        unembedded = report.unembedded,
        malformed = report.malformed,
        failed = report.failed,
        dry_run,
        "knowledge records restored"
    );
    Ok(render(&report, &set.describe(), dry_run, started.elapsed().as_secs_f64()))
}

fn render(report: &Report, label: &str, dry_run: bool, seconds: f64) -> String {
    let mut out = format!("knowledge_restore ← {}{}\n", label, if dry_run { " (dry_run)" } else { "" });
    if let Some(source) = &report.source {
        out.push_str(&format!("  source: {source}\n"));
    }
    for (_, full) in DUMP_COLLECTIONS {
        let Some((_, tally)) = report.tallies.iter().find(|(c, _)| c == full) else { continue };
        if *full == "memory.edges" {
            out.push_str(&format!(
                "  {full}: {} inserted, {} present, {} end missing\n",
                tally.inserted, tally.present, tally.end_missing
            ));
        } else {
            out.push_str(&format!("  {full}: {} inserted, {} present, {} slim\n", tally.inserted, tally.present, tally.slim));
        }
    }
    if report.identity_refused > 0 {
        out.push_str(&format!(
            "  identity.graph: {} refused (the projection is rebuilt from the sealed soul)\n",
            report.identity_refused
        ));
    }
    if report.seed_left_out > 0 {
        out.push_str(&format!("  seed packs: {} left out (a loaded pack writes its edges back at the next boot)\n", report.seed_left_out));
    }
    if report.refused > 0 {
        out.push_str(&format!("  refused: {} (first: {})\n", report.refused, report.refused_first.as_deref().unwrap_or("?")));
    }
    if report.not_selected > 0 {
        out.push_str(&format!("  not selected: {}\n", report.not_selected));
    }
    if report.malformed > 0 {
        out.push_str(&format!(
            "  malformed: {} (first: {})\n",
            report.malformed,
            report.malformed_first.as_deref().unwrap_or("?")
        ));
    }
    if report.embedded + report.unembedded > 0 {
        out.push_str(&format!(
            "  vectors: {} computed again from the restored text, {} left without one (a vector the file carries is not taken; /embeddings backfill computes what is left)\n",
            report.embedded, report.unembedded
        ));
    }
    if report.failed > 0 {
        out.push_str(&format!("  failed: {} (first: {})\n", report.failed, report.failed_first.as_deref().unwrap_or("?")));
    }
    let inserted = report.inserted();
    out.push_str(&format!(
        "  total: {inserted} {} of {} records, {seconds:.2}s",
        if dry_run { "to insert" } else { "inserted" },
        report.records
    ));
    let nodes_inserted: usize = report
        .tallies
        .iter()
        .filter(|(c, _)| *c != "memory.edges")
        .map(|(_, t)| t.inserted)
        .sum();
    if nodes_inserted > 0 && !dry_run {
        out.push_str("\n  note: a restored node whose entry's pointer is missing is healed or adopted by knowledge_sweep_orphans");
    }
    out
}

// ── the tool ────────────────────────────────────────────────────────────

use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::registry::DispatchContext;

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "knowledge_restore",
    is_side_effectful = true,
    description = "Put the records of a knowledge_dump set or a removal record (the files under /embra/workspace/KG_DUMPS that forget, knowledge_unlink_node and knowledge_sweep_orphans write before they delete) back into the knowledge graph by id. file is one file, or a stem whose -partNNNN.jsonl parts are read in order. Additive: a record whose id is present is skipped, nodes go before edges, an edge is inserted only when both of its ends exist, identity.graph records and the identity projection's edges are refused (the projection is rebuilt from the sealed soul at boot), and a slim node record (no payload) cannot be restored. An edge record is held to rules, whoever wrote the file: a built-in relation spelt as the graph spells it, a weight above 0 and at most 1, two different ends that are nodes of the collections the record names; an edge of one of knowledge_link's relations is skipped when one of the same source, target and relation is there, and a declared supersedes edge joins two knowledge nodes of which the target does not supersede the source; an edge of a seed pack this instance loads is left out (the pack writes its edges back at boot). A restored node's vector is computed again from its text once the edges are placed; one the file carries is not taken, and the reply says how many nodes were left without one. dry_run=true counts what would be inserted and writes nothing."
)]
pub struct KnowledgeRestoreArgs {
    /// A file name or a stem under /embra/workspace/KG_DUMPS, or a path
    /// inside the workspace; a stem's parts are read in order.
    pub file: String,
    /// Short names of the collections to restore: entries, semantic,
    /// procedural, edges. Omit for all of them.
    #[serde(default)]
    pub collections: Option<Vec<String>>,
    /// Count what would be inserted, skipped or refused; write nothing.
    #[serde(default)]
    pub dry_run: bool,
}

impl KnowledgeRestoreArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        run_knowledge_restore(ctx.db, ctx.config, &self.file, self.collections, self.dry_run, jail::WORKSPACE_ROOT)
            .await
            .map_err(DispatchError::Handler)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::removal::tests::{edge, TempDir};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn test_config() -> SystemConfig {
        serde_json::from_value(json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "embedding_enabled": false
        }))
        .expect("minimal config deserializes")
    }

    fn data(v: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": v, "meta": {}}))
    }

    fn body(req: &Request) -> Value {
        serde_json::from_slice(&req.body).unwrap_or(Value::Null)
    }

    /// The graph's node collections: `memory.semantic` holds `ids`, the
    /// other three nothing; and no edge is in it yet.
    async fn graph_holds(server: &MockServer, ids: &[&str]) {
        Mock::given(method("POST")).and(path("/memory.edges/query")).respond_with(data(json!([]))).mount(server).await;
        for collection in super::super::tools::ENDPOINT_COLLECTIONS {
            let held: Vec<&str> = if collection == "memory.semantic" { ids.to_vec() } else { vec![] };
            Mock::given(method("POST"))
                .and(path(format!("/{collection}/query")))
                .respond_with(data(json!({"count": held.len()})))
                .mount(server)
                .await;
            let rows: Vec<Value> = held.iter().map(|id| json!({"_id": id, "count": 1})).collect();
            Mock::given(method("POST"))
                .and(path(format!("/{collection}/aggregate")))
                .respond_with(data(json!(rows)))
                .mount(server)
                .await;
        }
    }

    /// Every write, in order: "METHOD /path" with its body.
    async fn writes_seen(server: &MockServer) -> Vec<(String, Value)> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/docs"))
            .map(|r| (format!("{} {}", r.method, r.url.path()), body(r)))
            .collect()
    }

    /// A workspace root with a `KG_DUMPS` directory holding `name`.
    fn workspace_with(name: &str, lines: &[Value]) -> TempDir {
        let root = TempDir::new("restore");
        let dir = root.0.join("KG_DUMPS");
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        std::fs::write(dir.join(name), text).unwrap();
        root
    }

    fn node(collection: &str, id: &str, content: &str) -> Value {
        json!({"type": "node", "_id": id, "collection": collection, "data": {
            "_id": id, "_rev": 7, "_created_at": "2026-05-01T00:00:00Z", "_updated_at": "2026-05-02T00:00:00Z",
            "_received_at": "2026-05-01T00:00:00Z", "content": content, "created_at": "2026-05-01T00:00:00Z",
        }})
    }

    fn edge_record(id: &str, kind: &str, src: &str, tgt: &str) -> Value {
        let mut e = edge(id, kind, src, tgt, 0.8);
        e["type"] = json!("edge");
        e["_rev"] = json!(3);
        e
    }

    async fn server_accepting_writes(known: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        graph_holds(&server, known).await;
        Mock::given(method("POST")).and(path("/memory.entries/docs")).respond_with(data(json!({"_id": "x"}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.semantic/docs")).respond_with(data(json!({"_id": "x"}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.procedural/docs")).respond_with(data(json!({"_id": "x"}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.edges/docs")).respond_with(data(json!({"_id": "x"}))).mount(&server).await;
        server
    }

    #[tokio::test]
    async fn nodes_are_inserted_before_edges_and_a_present_id_is_skipped() {
        // The edge comes first in the file; `n1` is already there (409);
        // `n2` is a node of the graph the file does not carry.
        let root = workspace_with(
            "r.jsonl",
            &[
                json!({"type": "meta", "generated_at": "2026-10-30T12:00:00Z", "collections": ["memory.entries", "memory.semantic", "memory.edges"], "edge_types": null, "include_payload": true, "source": {"tool": "forget", "target": "memory.entries:e1", "node": "memory.semantic:n1"}}),
                edge_record("c1", "related_to", "n1", "n2"),
                node("memory.entries", "e1", "one"),
                node("memory.semantic", "n1", "one"),
                node("memory.semantic", "n3", "three"),
            ],
        );
        let server = server_accepting_writes(&["n2"]).await;
        Mock::given(method("POST"))
            .and(path("/memory.semantic/docs"))
            .and(|req: &Request| body(req)["_id"] == "n1")
            .respond_with(ResponseTemplate::new(409).set_body_string("DOCUMENT_CONFLICT"))
            .with_priority(1)
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());

        let out = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("restored");
        assert!(out.starts_with(&format!("knowledge_restore ← {}/KG_DUMPS/r.jsonl\n  source: removed by forget of memory.entries:e1 (generated 2026-10-30T12:00:00Z)\n  memory.entries: 1 inserted, 0 present, 0 slim\n  memory.semantic: 1 inserted, 1 present, 0 slim\n  memory.edges: 1 inserted, 0 present, 0 end missing\n  vectors: 0 computed again from the restored text, 1 left without one (a vector the file carries is not taken; /embeddings backfill computes what is left)\n  total: 3 inserted of 4 records, ", root.path())), "{out}");
        assert!(out.ends_with("\n  note: a restored node whose entry's pointer is missing is healed or adopted by knowledge_sweep_orphans"), "{out}");
        let writes = writes_seen(&server).await;
        let order: Vec<&str> = writes.iter().map(|w| w.0.as_str()).collect();
        assert_eq!(order, ["POST /memory.entries/docs", "POST /memory.semantic/docs", "POST /memory.semantic/docs", "POST /memory.edges/docs"]);
        assert_eq!(writes[3].1["_id"], "c1", "the edge goes last, its present end n1 and its graph end n2 both known");
    }

    #[tokio::test]
    async fn the_system_fields_are_stripped_and_the_id_kept() {
        let root = workspace_with("r.jsonl", &[node("memory.semantic", "n1", "one"), edge_record("c1", "refines", "n1", "n2")]);
        let server = server_accepting_writes(&["n2"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("restored");
        let writes = writes_seen(&server).await;
        assert_eq!(writes[0].1, json!({"_id": "n1", "content": "one", "created_at": "2026-05-01T00:00:00Z"}));
        let edge = &writes[1].1;
        assert!(edge.get("type").is_none() && edge.get("_rev").is_none(), "{edge}");
        assert_eq!((edge["_id"].as_str(), edge["edge_type"].as_str(), edge["weight"].as_f64()), (Some("c1"), Some("refines"), Some(0.8)));
    }

    #[tokio::test]
    async fn an_edge_whose_end_is_missing_is_not_inserted() {
        let root = workspace_with("r.jsonl", &[edge_record("c1", "refines", "n1", "ghost")]);
        let server = server_accepting_writes(&["n1"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("ran");
        assert!(out.contains("\n  memory.edges: 0 inserted, 0 present, 1 end missing\n  total: 0 inserted of 1 records, "), "{out}");
        assert!(writes_seen(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_identity_record_and_a_projection_edge_are_refused_and_counted() {
        let mut projection = edge_record("p1", "has_trait", "i1", "i2");
        projection["metadata"] = json!({"origin": "identity_import"});
        let root = workspace_with("r.jsonl", &[node("identity.graph", "i1", "self"), projection, edge_record("c1", "related_to", "n1", "i9")]);
        let server = server_accepting_writes(&["n1", "i9"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("ran");
        assert!(out.contains("\n  memory.edges: 1 inserted, 0 present, 0 end missing\n  identity.graph: 2 refused (the projection is rebuilt from the sealed soul)\n"), "{out}");
        assert_eq!(writes_seen(&server).await.len(), 1, "the link into an identity node is restorable; the projection is not");
        let why = run_knowledge_restore(&db, &test_config(), "r.jsonl", Some(vec!["identity".into()]), false, root.path()).await.expect_err("refused");
        assert_eq!(why, "identity is not restorable: the projection is rebuilt from the sealed soul at boot");
    }

    #[tokio::test]
    async fn a_slim_record_a_malformed_line_and_an_unselected_collection_are_counted_and_the_rest_restored() {
        let root = TempDir::new("restore-mixed");
        let dir = root.0.join("KG_DUMPS");
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            json!({"type": "node", "_id": "s1", "collection": "memory.semantic"}).to_string(),
            "not json".to_string(),
            json!({"type": "node", "collection": "memory.semantic", "data": {}}).to_string(),
            json!({"type": "node", "_id": "bad/id", "collection": "memory.semantic", "data": {"content": "x"}}).to_string(),
            json!({"type": "what", "_id": "w1"}).to_string(),
            node("memory.procedural", "p1", "a procedure").to_string(),
            node("memory.semantic", "n1", "one").to_string(),
        ];
        std::fs::write(dir.join("m.jsonl"), lines.join("\n") + "\n").unwrap();
        let server = server_accepting_writes(&[]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "m.jsonl", Some(vec!["semantic".into()]), false, root.path()).await.expect("ran");
        assert!(out.contains("\n  memory.semantic: 1 inserted, 0 present, 1 slim\n  not selected: 1\n  malformed: 4 (first: m.jsonl:2: not JSON: "), "{out}");
        assert!(out.contains("\n  total: 1 inserted of 7 records, "), "{out}");
        let writes = writes_seen(&server).await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1["_id"], "n1");
    }

    #[tokio::test]
    async fn a_dry_run_writes_nothing_and_counts_by_reading() {
        let root = workspace_with("r.jsonl", &[node("memory.semantic", "n1", "one"), node("memory.semantic", "n2", "two"), edge_record("c1", "refines", "n1", "n2")]);
        let server = MockServer::start().await;
        graph_holds(&server, &[]).await;
        Mock::given(method("GET")).and(path("/memory.semantic/docs/n2")).respond_with(data(json!({"_id": "n2"}))).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, true, root.path()).await.expect("ran");
        assert!(out.contains(" (dry_run)\n  memory.semantic: 1 inserted, 1 present, 0 slim\n  memory.edges: 1 inserted, 0 present, 0 end missing\n  total: 2 to insert of 3 records, "), "{out}");
        assert!(!out.contains("note:"), "{out}");
        assert!(writes_seen(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_file_outside_the_workspace_or_under_a_refused_place_is_refused() {
        let root = workspace_with("r.jsonl", &[]);
        let server = MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        for file in ["../r.jsonl", "/etc/hosts", "KG_DUMPS/../../r.jsonl"] {
            let why = run_knowledge_restore(&db, &test_config(), file, None, true, root.path()).await.expect_err(file);
            assert!(why.starts_with("Denied:") || why.contains("outside"), "{file}: {why}");
        }
        let why = run_knowledge_restore(&db, &test_config(), "missing.jsonl", None, true, root.path()).await.expect_err("missing");
        assert!(why.starts_with("no dump or removal file named 'missing.jsonl'"), "{why}");
        assert!(server.received_requests().await.unwrap_or_default().is_empty(), "a refused file reads nothing");
    }

    /// What stands for the instance in these tests: an embedding model that
    /// stores a vector for every node but the ones it is told to fail on,
    /// and the seed packs it loads. Each embedding notes how many records
    /// the database had been sent by then.
    struct Stand<'a> {
        server: &'a MockServer,
        has_model: bool,
        fails_on: &'a [&'a str],
        packs: &'a [&'a str],
        embedded: std::sync::Mutex<Vec<(String, usize)>>,
    }

    impl<'a> Stand<'a> {
        fn new(server: &'a MockServer) -> Self {
            Stand { server, has_model: true, fails_on: &[], packs: &[], embedded: std::sync::Mutex::new(Vec::new()) }
        }
    }

    impl Instance for Stand<'_> {
        async fn embeds(&self) -> bool {
            self.has_model
        }

        async fn embed(&self, collection: &str, id: &str) -> bool {
            let written = writes_seen(self.server).await.len();
            self.embedded.lock().unwrap().push((format!("{collection}:{id}"), written));
            !self.fails_on.contains(&id)
        }

        fn seed_packs(&self) -> HashSet<String> {
            self.packs.iter().map(|name| name.to_string()).collect()
        }
    }

    /// A set that cannot be read to its end says what was placed before:
    /// the records are placed as they are read, and a restore again skips
    /// what is there. So the nodes it placed get their vectors in this call.
    /// A dry run placed nothing.
    #[tokio::test]
    async fn a_set_that_cannot_be_read_to_its_end_says_what_was_placed() {
        let root = workspace_with("s-part0001.jsonl", &[node("memory.semantic", "n1", "one"), node("memory.semantic", "n2", "two")]);
        // A second part that is no file: it opens, and a read of it fails.
        let whole = resolve_dump_set(root.path(), "s").await.unwrap();
        std::fs::create_dir(root.0.join("KG_DUMPS/s-part0002.jsonl")).unwrap();
        let server = server_accepting_writes(&[]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let instance = Stand::new(&server);
        let refused = restore_with(&db, &instance, "s", None, false, root.path()).await.unwrap_err();
        assert!(refused.contains("s-part0002.jsonl"), "{refused}");
        assert!(refused.ends_with("2 records were placed before that, and a restore of the set again skips them"), "{refused}");
        let embedded: Vec<String> = instance.embedded.lock().unwrap().iter().map(|(node, _)| node.clone()).collect();
        assert_eq!(embedded, ["memory.semantic:n1", "memory.semantic:n2"]);
        let without = Stand { fails_on: &["n2"], ..Stand::new(&server) };
        let refused = restore_with(&db, &without, "s", None, false, root.path()).await.unwrap_err();
        assert!(refused.ends_with("skips them; 1 node(s) are left without a vector (/embeddings backfill computes them)"), "{refused}");
        let refused = restore_with(&db, &instance, "s", None, true, root.path()).await.unwrap_err();
        assert!(refused.contains("s-part0002.jsonl") && refused.ends_with("; nothing was written (dry_run)"), "{refused}");
        assert_eq!(whole.paths.len(), 1);
    }

    /// The nodes are read first and the edges in a second read, and a set
    /// that another call writes in between is not said to be restored.
    #[tokio::test]
    async fn a_set_that_changes_between_its_two_reads_is_said_to_have_changed() {
        let written = |edge: &str| [node("memory.semantic", "n1", "one"), edge_record(edge, "related_to", "n1", "n2")];
        let root = workspace_with("r.jsonl", &written("e1"));
        let server = server_accepting_writes(&["n2"]).await;
        let file = root.0.join("KG_DUMPS/r.jsonl");
        // As many records, of the same length, by the time the node is placed.
        let other: String = written("e2").iter().map(|line| line.to_string() + "\n").collect();
        assert_eq!(other.len() as u64, std::fs::metadata(&file).unwrap().len());
        Mock::given(method("POST"))
            .and(path("/memory.semantic/docs"))
            .respond_with(move |_: &Request| {
                std::fs::write(&file, &other).unwrap();
                data(json!({"_id": "x"}))
            })
            .with_priority(1)
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        let changed = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.unwrap_err();
        assert!(changed.starts_with("the set was changed while it was read; 2 records were placed before that, and a restore of the set again skips them"), "{changed}");
        run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("the same from its first read to its second");
    }

    /// An edge record is held to what the graph's own writers write,
    /// whoever wrote the file (it is any file of the workspace, where the
    /// file tools write). Its relation is a built-in one, spelt as the
    /// graph spells it: a free-form one is a seed pack's or the identity
    /// projection's alone, and both write theirs back at boot. Its weight
    /// is above 0 and at most 1, it does not run from a node to itself,
    /// and each end is a node of the collection the record names for it.
    /// One of `knowledge_link`'s relations passes that tool's checks: no
    /// second edge of the same source, target and relation, and a declared
    /// supersession joins two knowledge nodes of which the target does not
    /// supersede the source, in the graph or earlier in the file.
    #[tokio::test]
    async fn an_edge_record_is_held_to_what_the_graphs_writers_write() {
        let marked = |mut e: Value| {
            e["metadata"] = json!({"supersession": true});
            e
        };
        let with = |mut e: Value, key: &str, value: Value| {
            e[key] = value;
            e
        };
        let without = |mut e: Value, key: &str| {
            e.as_object_mut().unwrap().remove(key);
            e
        };
        let root = workspace_with(
            "r.jsonl",
            &[
                // Refused: no built-in relation, or one the graph spells otherwise.
                edge_record("f1", "has_trait", "n1", "n2"),
                marked(edge_record("f2", "Supersedes", "n1", "n3")),
                edge_record("f3", " related_to", "n1", "n2"),
                without(edge_record("u1", "related_to", "n1", "n2"), "edge_type"),
                // Refused: no weight a writer gives, a node to itself, an end in another collection than the one named.
                with(edge_record("w1", "related_to", "n1", "n2"), "weight", json!(9.0)),
                without(edge_record("w2", "related_to", "n1", "n2"), "weight"),
                edge_record("l1", "related_to", "n1", "n1"),
                with(edge_record("h1", "enables", "n1", "n2"), "target_collection", json!("memory.procedural")),
                // Refused: a supersession that names an entry, and one whose target supersedes its source already.
                with(marked(edge_record("d3", "supersedes", "n1", "n2")), "source_collection", json!("memory.entries")),
                marked(edge_record("d2", "supersedes", "n2", "n3")),
                // Placed: a supersession knowledge_link would take. Then its reverse: refused.
                marked(edge_record("d1", "supersedes", "n1", "n2")),
                marked(edge_record("d4", "supersedes", "n2", "n1")),
                // Placed: a link as knowledge_link writes one. Then the same link under another id: it is there.
                edge_record("c1", "refines", "n1", "n2"),
                edge_record("c2", "refines", "n1", "n2"),
                // Present: the graph holds this link under another id.
                edge_record("c3", "depends_on", "n2", "n3"),
                // Placed: an automatic edge.
                edge_record("a1", "same_session", "n1", "n2"),
            ],
        );
        let server = server_accepting_writes(&["n1", "n2", "n3"]).await;
        // In the graph n3 supersedes n2 already, and n2 depends on n3.
        for (from, to) in [("n3", "n2"), ("n2", "n3")] {
            let kind = if from == "n3" { "supersedes" } else { "depends_on" };
            Mock::given(method("POST"))
                .and(path("/memory.edges/query"))
                .and(move |req: &Request| body(req)["filter"]["source_id"] == from && body(req)["filter"]["target_id"] == to && body(req)["filter"]["edge_type"] == kind)
                .respond_with(data(json!([{"_id": "x1"}])))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let db = WardsonDbClient::from_url(&server.uri());

        let out = run_knowledge_restore(&db, &test_config(), "r.jsonl", None, false, root.path()).await.expect("ran");
        let written: Vec<String> = writes_seen(&server).await.iter().map(|w| w.1["_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(written, ["d1", "c1", "a1"], "{out}");
        assert!(out.contains("\n  memory.edges: 3 inserted, 2 present, 0 end missing\n"), "{out}");
        assert!(out.contains("\n  refused: 11 (first: r.jsonl:1: its relation is not a built-in one as the graph spells it: a seed pack and the identity projection alone write another, and both write their edges back at boot)\n"), "{out}");
        assert!(out.contains("\n  total: 3 inserted of 16 records, "), "{out}");

        // Each rule by itself, in a dry run: what is refused is said for the first record.
        for (record, why) in [
            (marked(edge_record("f2", "Supersedes", "n1", "n3")), "its relation is not a built-in one as the graph spells it: a seed pack and the identity projection alone write another, and both write their edges back at boot"),
            (with(edge_record("w1", "related_to", "n1", "n2"), "weight", json!(0.0)), "its weight is not a number above 0 and at most 1"),
            (edge_record("l1", "related_to", "n1", "n1"), "it runs from a node to itself"),
            (with(edge_record("h1", "enables", "n1", "n2"), "target_collection", json!("memory.procedural")), "it names a collection for an end that does not hold that node"),
            (without(edge_record("h2", "enables", "n1", "n2"), "source_collection"), "it names a collection for an end that does not hold that node"),
            (marked(edge_record("d2", "supersedes", "n2", "n3")), "memory.semantic:n3 already supersedes memory.semantic:n2: a node cannot supersede what supersedes it"),
        ] {
            let root = workspace_with("one.jsonl", &[record]);
            let out = run_knowledge_restore(&db, &test_config(), "one.jsonl", None, true, root.path()).await.expect("ran");
            assert!(out.contains(&format!("\n  refused: 1 (first: one.jsonl:1: {why})\n")), "{out}");
        }
        // A declared supersession between a knowledge node and one of another collection: the graph's nodes say where each is.
        let server = server_accepting_writes(&["n1"]).await;
        Mock::given(method("POST")).and(path("/memory.entries/aggregate")).respond_with(data(json!([{"_id": "e1", "count": 1}]))).with_priority(1).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.entries/query")).respond_with(data(json!({"count": 1}))).with_priority(1).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let root = workspace_with("one.jsonl", &[with(marked(edge_record("d3", "supersedes", "n1", "e1")), "target_collection", json!("memory.entries"))]);
        let out = run_knowledge_restore(&db, &test_config(), "one.jsonl", None, true, root.path()).await.expect("ran");
        assert!(out.contains("\n  refused: 1 (first: one.jsonl:1: a declared supersession joins two knowledge nodes (memory.semantic or memory.procedural), and the record names another collection for an end)\n"), "{out}");
        // The same two in a dry run: the reverse of a supersession the run would place is refused all the same.
        let root = workspace_with("two.jsonl", &[marked(edge_record("d1", "supersedes", "n1", "n2")), marked(edge_record("d4", "supersedes", "n2", "n1")), edge_record("c1", "refines", "n1", "n2"), edge_record("c2", "refines", "n1", "n2")]);
        let server = server_accepting_writes(&["n1", "n2"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "two.jsonl", None, true, root.path()).await.expect("ran");
        assert!(out.contains("\n  memory.edges: 2 inserted, 1 present, 0 end missing\n") && out.contains("\n  refused: 1 (first: two.jsonl:2: memory.semantic:n1 already supersedes memory.semantic:n2"), "{out}");
        assert!(writes_seen(&server).await.is_empty());
    }

    /// An edge of a seed pack this instance loads is left out: the pack
    /// writes its edges back at boot. An edge of a pack that is not loaded
    /// any more has no such writer, and is held to the rules like any
    /// other: one of a built-in relation is restored, a free-form one is
    /// refused.
    #[tokio::test]
    async fn a_seed_packs_edge_is_left_to_the_pack_only_where_the_pack_is_loaded() {
        let of_pack = |id: &str, relation: &str, pack: &str| {
            let mut e = edge_record(id, relation, "n1", "n2");
            e["metadata"] = json!({"origin": "knowledge_seed", "pack": pack});
            e
        };
        let root = workspace_with(
            "r.jsonl",
            &[of_pack("s1", "related_to", "a-pack"), of_pack("s2", "explains", "a-pack"), of_pack("s3", "related_to", "a-pack-that-left"), of_pack("s4", "explains", "a-pack-that-left")],
        );
        let server = server_accepting_writes(&["n1", "n2"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let instance = Stand { packs: &["a-pack"], ..Stand::new(&server) };
        let out = restore_with(&db, &instance, "r.jsonl", None, false, root.path()).await.expect("ran");
        let written: Vec<String> = writes_seen(&server).await.iter().map(|w| w.1["_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(written, ["s3"], "{out}");
        assert!(out.contains("\n  memory.edges: 1 inserted, 0 present, 0 end missing\n  seed packs: 2 left out (a loaded pack writes its edges back at the next boot)\n  refused: 1 (first: r.jsonl:4: its relation is not a built-in one as the graph spells it"), "{out}");
    }

    /// A node's vector is computed from the text it stands for, by this
    /// instance's embedding model: one a file carries is not taken, so the
    /// record is written without it (the index is filled from what is
    /// stored). The inserted nodes are embedded once every record is
    /// placed, a present one is not, and the reply says how many have a
    /// vector and how many were left without one: all of them where the
    /// instance has no embedding model.
    #[tokio::test]
    async fn a_restored_nodes_vector_is_computed_again_after_the_edges_and_never_taken_from_the_file() {
        let carries_one = |id: &str, collection: &str| {
            let mut record = node(collection, id, "one");
            record["data"]["embedding"] = json!("AAAAPwAAAD8=");
            record["data"]["embedding_model"] = json!("some-model");
            record["data"]["embedding_updated_at"] = json!("2026-05-01T00:00:00Z");
            record
        };
        let lines = [carries_one("n1", "memory.semantic"), carries_one("n2", "memory.semantic"), carries_one("p1", "memory.procedural"), carries_one("e1", "memory.entries"), carries_one("n9", "memory.semantic"), edge_record("c1", "refines", "n1", "n2")];
        let root = workspace_with("r.jsonl", &lines);
        let server = server_accepting_writes(&[]).await;
        // n9 is in the graph already.
        Mock::given(method("POST"))
            .and(path("/memory.semantic/docs"))
            .and(|req: &Request| body(req)["_id"] == "n9")
            .respond_with(ResponseTemplate::new(409).set_body_string("DOCUMENT_CONFLICT"))
            .with_priority(1)
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        let instance = Stand { fails_on: &["n2"], ..Stand::new(&server) };
        let out = restore_with(&db, &instance, "r.jsonl", None, false, root.path()).await.expect("restored");
        let writes = writes_seen(&server).await;
        assert_eq!(writes[0].1, json!({"_id": "n1", "content": "one", "created_at": "2026-05-01T00:00:00Z"}), "the record is written without the file's vector");
        assert!(writes.iter().all(|w| w.1.get("embedding").is_none() && w.1.get("embedding_model").is_none()), "{writes:?}");
        // The three inserted nodes that take a vector, each after all six records were sent: no entry, no present node.
        assert_eq!(*instance.embedded.lock().unwrap(), [("memory.semantic:n1".to_string(), 6), ("memory.semantic:n2".to_string(), 6), ("memory.procedural:p1".to_string(), 6)]);
        assert!(out.contains("\n  vectors: 2 computed again from the restored text, 1 left without one (a vector the file carries is not taken; /embeddings backfill computes what is left)\n"), "{out}");

        // No embedding model on the instance: every inserted node is left without one, and said.
        let server = server_accepting_writes(&[]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let instance = Stand { has_model: false, ..Stand::new(&server) };
        let out = restore_with(&db, &instance, "r.jsonl", None, false, root.path()).await.expect("restored");
        assert!(instance.embedded.lock().unwrap().is_empty());
        assert!(out.contains("\n  vectors: 0 computed again from the restored text, 4 left without one "), "{out}");
        // A dry run writes nothing and embeds nothing.
        let instance = Stand::new(&server);
        let out = restore_with(&db, &instance, "r.jsonl", None, true, root.path()).await.expect("ran");
        assert!(instance.embedded.lock().unwrap().is_empty() && !out.contains("vectors:"), "{out}");
    }

    /// A removal record of the sweep restores what the sweep removed: the
    /// POST bodies are the edge documents, the server's fields and the
    /// dump's discriminator aside.
    #[tokio::test]
    async fn a_removal_record_restores_what_the_sweep_removed() {
        let root = TempDir::new("restore-round-trip");
        let dir = root.0.join("KG_DUMPS");
        std::fs::create_dir_all(&dir).unwrap();
        let edges = vec![edge("c1", "related_to", "n1", "n5", 0.8), edge("a1", "same_session", "n1", "n2", 0.5)];
        let source = json!({"tool": "knowledge_sweep_orphans", "target": null, "dangling": ["n5"]});
        let record = crate::knowledge::removal::write_removal_record(dir.to_str().unwrap(), "knowledge_sweep_orphans", source, &[], &edges)
            .await
            .expect("record");
        let name = record.first().file_name().unwrap().to_str().unwrap().to_string();
        let server = server_accepting_writes(&["n1", "n2", "n5"]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), &name, None, false, root.path()).await.expect("restored");
        assert!(out.contains("\n  source: removed by knowledge_sweep_orphans of the graph (generated "), "{out}");
        assert!(out.contains("\n  memory.edges: 2 inserted, 0 present, 0 end missing\n  total: 2 inserted of 2 records, "), "{out}");
        let writes = writes_seen(&server).await;
        let restored: Vec<Value> = writes.into_iter().map(|w| w.1).collect();
        assert_eq!(restored, edges, "the edges come back as they were");
    }

    /// A set restores by its stem, the parts in order: the nodes of part
    /// one and two, then the edge of part three.
    #[tokio::test]
    async fn a_stem_restores_every_part_in_order() {
        let root = TempDir::new("restore-stem");
        let dir = root.0.join("KG_DUMPS");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = |part: u64| json!({"type": "meta", "generated_at": "2026-10-30T12:00:00Z", "collections": ["memory.semantic", "memory.edges"], "edge_types": null, "include_payload": true, "stem": "removed-forget-x", "part": part, "source": {"tool": "forget", "target": "memory.entries:e1"}});
        std::fs::write(dir.join("removed-forget-x-part0001.jsonl"), format!("{}\n{}\n", meta(1), node("memory.semantic", "n1", "one"))).unwrap();
        std::fs::write(dir.join("removed-forget-x-part0002.jsonl"), format!("{}\n{}\n", meta(2), node("memory.semantic", "n2", "two"))).unwrap();
        std::fs::write(dir.join("removed-forget-x-part0003.jsonl"), format!("{}\n{}\n", meta(3), edge_record("c1", "refines", "n1", "n2"))).unwrap();
        let server = server_accepting_writes(&[]).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let out = run_knowledge_restore(&db, &test_config(), "removed-forget-x", None, false, root.path()).await.expect("restored");
        assert!(out.starts_with(&format!("knowledge_restore ← {}/KG_DUMPS/removed-forget-x (3 parts)\n  source: removed by forget of memory.entries:e1 (generated 2026-10-30T12:00:00Z)\n  memory.semantic: 2 inserted, 0 present, 0 slim\n  memory.edges: 1 inserted, 0 present, 0 end missing\n", root.path())), "{out}");
        let writes = writes_seen(&server).await;
        let order: Vec<&str> = writes.iter().map(|w| w.1["_id"].as_str().unwrap()).collect();
        assert_eq!(order, ["n1", "n2", "c1"]);
    }

    #[test]
    fn knowledge_restore_args_defaults_and_schema() {
        let a: KnowledgeRestoreArgs = serde_json::from_str(r#"{"file": "r.jsonl"}"#).unwrap();
        assert!(a.collections.is_none() && !a.dry_run);
        let schema = serde_json::to_value(schemars::schema_for!(KnowledgeRestoreArgs)).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["file"]));
    }
}
