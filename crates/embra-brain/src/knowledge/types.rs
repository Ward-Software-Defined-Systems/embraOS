//! Knowledge graph data model.

use serde::{Deserialize, Serialize};

/// The tag of the memory the brain writes when a guided delete has run
/// (`sessions/delete_record.rs`). Such a node records an event: the audit
/// never pairs two of them and never calls one an orphan (`audit.rs`).
pub(crate) const SESSION_DELETED_TAG: &str = "session-deleted";

/// The tag of the record an epoch leaves when it is over for this instance
/// (embraOS-Epoch-Swarm, experimental; `swarm/record.rs`).
pub(crate) const SWARM_EPOCH_TAG: &str = "swarm-epoch";

/// The key a declared supersession carries in its edge's `metadata`.
/// `write_link` sets it on `supersedes` edges and on nothing else, so an
/// identity or seed relation spelled `supersedes` declares nothing. It has
/// an index of its own (`idx_edge_supersession`): one query finds every
/// declaration (`supersession.rs`), and the audit reads it (`audit.rs`).
pub(crate) const SUPERSESSION_KEY: &str = "supersession";
/// `SUPERSESSION_KEY` as a filter path on `memory.edges`.
pub(crate) const SUPERSESSION_FIELD: &str = "metadata.supersession";

// No doc comments on the variants: schemars would turn the plain string
// enum of `remember`'s `category` argument into a `oneOf` of constants.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SemanticCategory {
    Fact,
    Preference,
    Decision,
    Observation,
    Pattern,
}

impl SemanticCategory {
    /// Every category, in the order the tool descriptions name them.
    pub const ALL: [SemanticCategory; 5] =
        [Self::Fact, Self::Preference, Self::Decision, Self::Observation, Self::Pattern];

    pub fn from_str(s: &str) -> Option<Self> {
        let name = s.trim().to_lowercase();
        Self::ALL.into_iter().find(|category| category.as_str() == name)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Decision => "decision",
            Self::Observation => "observation",
            Self::Pattern => "pattern",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EdgeType {
    // Auto-derived at write time
    SameSession,
    Temporal,
    TagOverlap,
    // Brain-created
    DerivedFrom,
    Enables,
    Contradicts,
    Refines,
    DependsOn,
    /// The source replaces the target, which stays as history: every read
    /// surface marks it and the audit leaves it out of its checks. Only an
    /// edge carrying `SUPERSESSION_KEY` declares it. Directional.
    Supersedes,
    /// Symmetric same-scope link. Used when two nodes concern the same topic /
    /// system area but neither enables, refines, nor contradicts the other.
    /// Still stored with a source → target direction; retrieval treats it as
    /// non-hierarchical.
    RelatedTo,
    /// Free-form relation carried through from an identity-graph
    /// projection (per-intelligence vocabularies — e.g. `has_trait`,
    /// `navigates_for`). Never mintable via `knowledge_link` — `from_str`
    /// stays strict, so the model cannot invent edge types; only the
    /// identity projection bulk-writes these strings, and read paths
    /// carry them through via `parse_lossy`. Directional, not
    /// brain-created, not symmetric. Original casing preserved.
    Other(String),
}

impl EdgeType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::SameSession => "same_session",
            Self::Temporal => "temporal",
            Self::TagOverlap => "tag_overlap",
            Self::DerivedFrom => "derived_from",
            Self::Enables => "enables",
            Self::Contradicts => "contradicts",
            Self::Refines => "refines",
            Self::DependsOn => "depends_on",
            Self::Supersedes => "supersedes",
            Self::RelatedTo => "related_to",
            Self::Other(s) => s,
        }
    }

    /// STRICT parse: the built-in types only — anything else is
    /// `None`, including free-form identity relations. This is the
    /// input-validation gate for `knowledge_link` (and the write-side
    /// vocabulary boundary generally); it must never learn to produce
    /// `Other`. Read paths that must carry free-form relations use
    /// `parse_lossy` instead.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "same_session" => Some(Self::SameSession),
            "temporal" => Some(Self::Temporal),
            "tag_overlap" => Some(Self::TagOverlap),
            "derived_from" => Some(Self::DerivedFrom),
            "enables" => Some(Self::Enables),
            "contradicts" => Some(Self::Contradicts),
            "refines" => Some(Self::Refines),
            "depends_on" => Some(Self::DependsOn),
            "supersedes" => Some(Self::Supersedes),
            "related_to" => Some(Self::RelatedTo),
            _ => None,
        }
    }

    /// TOTAL parse for READ paths (stored edge docs, operator-supplied
    /// traversal filters, dump filters): built-in tokens parse to their
    /// variants; any other non-empty token carries through as
    /// `Other` with its original (trimmed) casing so `as_str()`
    /// round-trips byte-identically to the stored doc. `None` only for
    /// empty/whitespace input. Before this existed, `parse_edge`
    /// silently DROPPED unknown-type edges from every traversal.
    pub fn parse_lossy(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(
            Self::from_str(trimmed)
                .unwrap_or_else(|| Self::Other(trimmed.to_string())),
        )
    }

    /// Brain-created edge types (allowed in `knowledge_link` tool).
    pub fn is_brain_created(&self) -> bool {
        matches!(
            self,
            Self::Enables
                | Self::Contradicts
                | Self::Refines
                | Self::DependsOn
                | Self::Supersedes
                | Self::RelatedTo
        )
    }

    /// The three write-time auto-derived types (`derive_edges`) — the flood
    /// class the type-partitioned hop windows separately (locked D3
    /// escalation, landed 2026-07-31). Deliberately NOT `is_symmetric()`
    /// (that includes `related_to`) and NOT `!is_brain_created()` (that
    /// includes `derived_from` and free-form `Other`).
    pub fn is_auto_derived(&self) -> bool {
        matches!(self, Self::SameSession | Self::Temporal | Self::TagOverlap)
    }

    /// Symmetric edge types — auto-derived edges are inserted
    /// bidirectionally (see `knowledge::edges::push_bidirectional`), and
    /// `related_to` is documented as same-scope/non-hierarchical. The
    /// remaining brain-created types (`enables`, `contradicts`, `refines`,
    /// `depends_on`, `supersedes`) plus `derived_from` (provenance from
    /// promotion) are directional and must not be deleted bidirectionally.
    pub fn is_symmetric(&self) -> bool {
        matches!(
            self,
            Self::SameSession | Self::Temporal | Self::TagOverlap | Self::RelatedTo
        )
    }
}

// Manual serde: `Other(String)` under a derive would serialize as
// `{"other": "..."}` — the wire format must stay a PLAIN STRING, byte-
// identical to the old `#[serde(rename_all = "snake_case")]` derive for
// the built-in variants (TraversalResult edges serialize into tool
// output). Pinned by `edge_type_wire_format_tests`.
impl Serialize for EdgeType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EdgeType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        EdgeType::parse_lossy(&raw)
            .ok_or_else(|| serde::de::Error::custom("empty edge_type"))
    }
}

#[cfg(test)]
mod edge_type_tests {
    use super::EdgeType;

    #[test]
    fn related_to_roundtrip() {
        let t = EdgeType::from_str("related_to").expect("parse");
        assert_eq!(t, EdgeType::RelatedTo);
        assert_eq!(t.as_str(), "related_to");
        assert!(t.is_brain_created());
    }

    #[test]
    fn related_to_tolerates_case_and_whitespace() {
        assert_eq!(EdgeType::from_str("  Related_To "), Some(EdgeType::RelatedTo));
        assert_eq!(EdgeType::from_str("RELATED_TO"), Some(EdgeType::RelatedTo));
    }

    #[test]
    fn existing_brain_types_still_brain_created() {
        for t in [
            EdgeType::Enables,
            EdgeType::Contradicts,
            EdgeType::Refines,
            EdgeType::DependsOn,
            EdgeType::Supersedes,
        ] {
            assert!(t.is_brain_created());
        }
    }

    #[test]
    fn auto_derived_not_brain_created() {
        for t in [EdgeType::SameSession, EdgeType::Temporal, EdgeType::TagOverlap] {
            assert!(!t.is_brain_created());
        }
    }

    #[test]
    fn directional_types_not_symmetric() {
        // Embra_Debug #63: `enables`, `contradicts`, `refines`,
        // `depends_on`, and `derived_from` are documented directional.
        // `knowledge_unlink_edge`'s triple form must not bidirectional-
        // delete them.
        for t in [
            EdgeType::Enables,
            EdgeType::Contradicts,
            EdgeType::Refines,
            EdgeType::DependsOn,
            EdgeType::Supersedes,
            EdgeType::DerivedFrom,
        ] {
            assert!(!t.is_symmetric(), "{:?} should be directional", t);
        }
    }

    #[test]
    fn auto_derived_and_related_to_are_symmetric() {
        for t in [
            EdgeType::SameSession,
            EdgeType::Temporal,
            EdgeType::TagOverlap,
            EdgeType::RelatedTo,
        ] {
            assert!(t.is_symmetric(), "{:?} should be symmetric", t);
        }
    }

    #[test]
    fn other_round_trips_with_original_casing() {
        let t = EdgeType::parse_lossy("  has_trait ").expect("non-empty");
        assert_eq!(t, EdgeType::Other("has_trait".to_string()));
        assert_eq!(t.as_str(), "has_trait");
        // Casing preserved so as_str() matches the stored doc byte-for-byte.
        let camel = EdgeType::parse_lossy("navigatesFor").expect("non-empty");
        assert_eq!(camel.as_str(), "navigatesFor");
    }

    #[test]
    fn parse_lossy_prefers_builtins_and_rejects_empty() {
        assert_eq!(EdgeType::parse_lossy("enables"), Some(EdgeType::Enables));
        assert_eq!(
            EdgeType::parse_lossy(" Related_To "),
            Some(EdgeType::RelatedTo)
        );
        assert_eq!(EdgeType::parse_lossy(""), None);
        assert_eq!(EdgeType::parse_lossy("   "), None);
    }

    #[test]
    fn from_str_stays_strict_on_free_form() {
        // The knowledge_link validation gate: free-form relations must
        // never parse strictly, or the model could mint arbitrary types.
        assert_eq!(EdgeType::from_str("has_trait"), None);
        assert_eq!(EdgeType::from_str("navigates_for"), None);
    }

    #[test]
    fn the_supersession_field_is_the_key_under_metadata() {
        assert_eq!(super::SUPERSESSION_FIELD, format!("metadata.{}", super::SUPERSESSION_KEY));
    }

    #[test]
    fn other_is_neither_brain_created_nor_symmetric() {
        let t = EdgeType::Other("holds_value".to_string());
        assert!(!t.is_brain_created());
        assert!(!t.is_symmetric());
    }
}

#[cfg(test)]
mod edge_type_wire_format_tests {
    //! Pins the manual Serialize/Deserialize impls to the byte format the
    //! old `#[serde(rename_all = "snake_case")]` derive produced: a PLAIN
    //! string. TraversalResult edges serialize into tool output — a shape
    //! change here would corrupt every consumer.
    use super::EdgeType;

    #[test]
    fn all_builtin_variants_serialize_as_plain_snake_case_strings() {
        for (t, expect) in [
            (EdgeType::SameSession, "same_session"),
            (EdgeType::Temporal, "temporal"),
            (EdgeType::TagOverlap, "tag_overlap"),
            (EdgeType::DerivedFrom, "derived_from"),
            (EdgeType::Enables, "enables"),
            (EdgeType::Contradicts, "contradicts"),
            (EdgeType::Refines, "refines"),
            (EdgeType::DependsOn, "depends_on"),
            (EdgeType::Supersedes, "supersedes"),
            (EdgeType::RelatedTo, "related_to"),
        ] {
            assert_eq!(
                serde_json::to_value(&t).unwrap(),
                serde_json::Value::String(expect.to_string())
            );
            let back: EdgeType =
                serde_json::from_value(serde_json::json!(expect)).unwrap();
            assert_eq!(back, t);
        }
    }

    #[test]
    fn other_serializes_as_its_plain_string() {
        let t = EdgeType::Other("has_trait".to_string());
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            serde_json::Value::String("has_trait".to_string())
        );
        let back: EdgeType =
            serde_json::from_value(serde_json::json!("has_trait")).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn empty_edge_type_fails_deserialization() {
        assert!(serde_json::from_value::<EdgeType>(serde_json::json!("")).is_err());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeEdge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _id: Option<String>,
    pub source_id: String,
    pub source_collection: String,
    pub target_id: String,
    pub target_collection: String,
    pub edge_type: EdgeType,
    pub weight: f64,
    pub metadata: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NodeType {
    Episodic,
    Semantic { category: SemanticCategory },
    Procedural { title: String },
    /// Identity-graph node (`identity.graph` collection). `node_type` is
    /// the graph's free-form per-intelligence type string (e.g. `trait`,
    /// `soul_line`, `craft_virtue`).
    Identity { node_type: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub collection: String,
    pub content_preview: String,
    pub node_type: NodeType,
    pub depth: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraversalResult {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<KnowledgeEdge>,
    pub depth_reached: u32,
    pub nodes_visited: usize,
    /// True when the BFS stopped at `kg_traversal_node_budget` before
    /// exhausting the frontier (FIX-7). Serde-additive default.
    #[serde(default)]
    pub truncated: bool,
    /// The nodes whose edges could not be read, and the nodes an edge led to
    /// that could not be read themselves: the walk went on without them.
    #[serde(default)]
    pub unread_hops: usize,
    #[serde(default)]
    pub unread_nodes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedNode {
    pub node: GraphNode,
    pub score: f64,
    pub source: String,
    /// The relevance term the score was built from, in [0, 1]: the best of
    /// the tag match, the rescaled cosine and the lexical strength
    /// (`retrieval::relevance_one`). Enrichment requires
    /// `enrichment::MIN_RELEVANCE` of it besides the score.
    #[serde(default)]
    pub relevance: f64,
}

/// Truncate a string to at most `max_chars` Unicode scalar values, appending
/// an ellipsis if truncation occurred.
pub fn content_preview(s: &str, max_chars: usize) -> String {
    let trimmed: String = s.chars().take(max_chars).collect();
    if trimmed.chars().count() < s.chars().count() {
        format!("{}…", trimmed)
    } else {
        trimmed
    }
}
