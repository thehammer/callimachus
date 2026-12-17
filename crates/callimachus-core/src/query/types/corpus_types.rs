use crate::types::{Edge, Theme};
use serde::{Deserialize, Serialize};

// ── corpus_list ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CorpusListInput {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusListEntry {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub last_indexed: Option<String>,
    pub chunk_count: u64,
    pub entity_count: u64,
}

// ── corpus_overview ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusOverviewInput {
    pub corpus_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusOverviewOutput {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub chunk_count: u64,
    pub entity_count: u64,
    pub last_indexed: Option<String>,
    pub top_entities: Vec<crate::types::Entity>,
    pub summary: Option<String>,
    /// The `platform` fact's data, when the corpus has one; otherwise the platform
    /// record from the corpus config (binary-export corpora).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<serde_json::Value>,
    /// Binary-export corpora: routine count from the bundle manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routines: Option<u64>,
    /// Binary-export corpora: routines without usable C (`decompile_ok: false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routines_without_c: Option<u64>,
}

// ── list_facts ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFactsInput {
    pub corpus_id: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    /// Generator contract: a fact whose status (latest knowledge-base build)
    /// differs is returned as `{"refused": {"fact", "status"}}` instead.
    #[serde(default)]
    pub require_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFactsOutput {
    pub facts: Vec<FactItem>,
}

/// A listed fact, or a refusal under `require_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FactItem {
    Refused { refused: RefusedFact },
    Listed(Box<ListedFact>),
}

impl FactItem {
    /// The fact, unless it was refused.
    pub fn listed(&self) -> Option<&ListedFact> {
        match self {
            FactItem::Listed(f) => Some(f.as_ref()),
            FactItem::Refused { .. } => None,
        }
    }
}

/// `{"fact": id, "status": s}`: the fact's status is not the required one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefusedFact {
    pub fact: String,
    /// The fact's status, or `stale` when the build no longer matches.
    pub status: crate::kb::fresh::ShownStatus,
    /// For a stale status: why, and that a rebuild is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListedFact {
    #[serde(flatten)]
    pub fact: crate::corrections::FactRecord,
    pub anchors: Vec<String>,
    /// Status in the latest knowledge-base build (`None` without a build).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::kb::fresh::ShownStatus>,
    /// Why the status is `stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<crate::kb::snapshot::EvidenceRecord>,
}

// ── corpus_themes ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusThemesInput {
    pub corpus_id: String,
    pub include_edges: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusThemesOutput {
    pub themes: Vec<Theme>,
    pub upheld_by: Vec<Edge>,
    pub violated_by: Vec<Edge>,
}
