use serde::{Deserialize, Serialize};

// ── coverage ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoverageInput {
    pub corpus_id: String,
    /// An expansion key (`routines.static-only`, `hidden`, `bytes.fill`, ...).
    /// Without it the tool returns the report JSON.
    #[serde(default)]
    pub expand: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub player_facing: Option<bool>,
    /// With `blocks.needs-reason`: only routines with one of these basis kinds.
    #[serde(default)]
    pub basis: Option<Vec<String>>,
    #[serde(default)]
    pub limit: Option<u32>,
}

// ── code_by_state ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeByStateInput {
    pub corpus_id: String,
    /// A named state (string) or an inline condition object.
    pub state: serde_json::Value,
    #[serde(default)]
    pub topic: Option<String>,
    /// An entity (name, id or alias): only routines with a static `reads`,
    /// `writes` or `uses_table` edge to it.
    #[serde(default)]
    pub touches: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

// ── fact ─────────────────────────────────────────────────────────────────────

/// `fact`: one fact or claim with its status and evidence (generator contract).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactQueryInput {
    pub corpus_id: String,
    /// A fact or claim id, or an address.
    pub fact: String,
    /// When set and the status differs: `{"refused": {"fact", "status"}}`.
    #[serde(default)]
    pub require_status: Option<String>,
}
