//! The persisted result of a knowledge-base build.
//!
//! Every collection is sorted; the JSON form of a snapshot is a pure function
//! of the build inputs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::evidence::{Truncation, Watch};

pub const SNAPSHOT_FORMAT: u32 = 1;

/// First observation: a run and a frame (frames count from power-on).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FirstSeen {
    pub frame: u64,
    pub run: String,
}

impl FirstSeen {
    /// The earlier of two first observations (by frame, then run id).
    pub fn earliest(a: Option<FirstSeen>, b: FirstSeen) -> FirstSeen {
        match a {
            Some(a) if a <= b => a,
            _ => b,
        }
    }
}

/// Aggregate of observations for one item in one named state (or `any`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    /// Number of runs.
    pub runs: u32,
    /// Total frames in which it executed.
    pub frames: u64,
    pub first: FirstSeen,
}

/// An edge into an item from outside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnteredFrom {
    pub from: u64,
    pub to: u64,
    pub run: String,
    pub frame: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: String,
    pub path: String,
    /// `None` when resolved; otherwise the reason it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncation>,
    pub poked: bool,
    /// Total bytes of the run's listed files.
    pub bytes: u64,
    pub frames: u64,
    #[serde(default)]
    pub watch: Vec<Watch>,
    /// State id → state values.
    #[serde(default)]
    pub states: BTreeMap<u32, BTreeMap<String, i64>>,
    /// State id → named states its values satisfy.
    #[serde(default)]
    pub named: BTreeMap<u32, Vec<String>>,
    /// Named state → why this run cannot evaluate it.
    #[serde(default)]
    pub unevaluable: BTreeMap<String, String>,
}

impl RunSummary {
    pub fn resolved(&self) -> bool {
        self.unresolved.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub function: u64,
    pub start: u64,
    pub end: u64,
    /// True when the source had no block list and this block is a whole routine.
    #[serde(default)]
    pub pseudo: bool,
    pub reached: bool,
    /// For a static-only block: the resolved runs that were truncated, so
    /// the block may be static-only only because a run was cut short.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_runs: Vec<String>,
    /// `any` and each named state → aggregate for the block's start.
    #[serde(default)]
    pub stats: BTreeMap<String, Stat>,
    /// The reason given for the block (a `block` reason, else its routine's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<GivenReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicTag {
    pub topic: String,
    /// `fact` or `edge`.
    pub basis: String,
}

/// Why a routine is player-facing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PfBasis {
    /// `write`, `read`, `table` (a static edge to player-facing state),
    /// `fact` (the routine itself is anchored to a player-facing topic) or
    /// `callee` (called, within the propagation depth, by a player-facing
    /// routine and touching state of a player-facing topic).
    pub kind: String,
    pub topic: String,
    /// The variable, table or calling routine behind it, as an entity id.
    pub via: String,
}

impl PfBasis {
    pub fn text(&self) -> String {
        format!("{} {} ({})", self.kind, self.via, self.topic)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Routine {
    pub entity_id: String,
    pub name: String,
    pub address: u64,
    pub ranges: Vec<(u64, u64)>,
    pub has_c: bool,
    pub reached: bool,
    /// Indexes into `Snapshot::blocks`, ascending.
    pub blocks: Vec<usize>,
    pub topics: Vec<TopicTag>,
    pub player_facing: bool,
    /// Why the routine is player-facing (empty when it is not).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub player_facing_basis: Vec<PfBasis>,
    /// Named states in which any block was observed.
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<FirstSeen>,
    /// Edges into the entry from outside the routine, earliest first (≤ 8).
    pub entered_from: Vec<EnteredFrom>,
    /// Addresses of every distinct other routine holding the `from` of an
    /// entering edge, ascending, uncapped. Independent of frames and run
    /// order, so a new run changes it only by adding a calling routine.
    #[serde(default)]
    pub entered_by: Vec<u64>,
    /// True when the only edges into the entry are interrupts (an interrupted
    /// instruction is not a call, so `entered_from` and `entered_by` are empty).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub entered_by_interrupt: bool,
    pub runs: u32,
    pub poked_runs: u32,
    /// The claim giving the routine's role: an anchored `routine` fact, else
    /// a claims-file claim about it; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The role claim's status; `inferred` with only an LLM purpose, `open`
    /// with nothing.
    #[serde(default)]
    pub status: Status,
    /// True when the routine has an LLM purpose (always `inferred`).
    #[serde(default)]
    pub llm_purpose: bool,
    /// Reasons whose target is the routine or one of its blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<GivenReason>,
    /// Static-only with a reason: counted as unreached, not static-only.
    #[serde(default)]
    pub unreached: bool,
}

impl Routine {
    /// True when the routine is anchored to `topic` or is player-facing by
    /// reads, writes, tables or calls of state of that topic.
    pub fn has_topic(&self, topic: &str) -> bool {
        self.topics.iter().any(|t| t.topic == topic)
            || self.player_facing_basis.iter().any(|b| b.topic == topic)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HiddenRegion {
    pub lowest: u64,
    pub highest: u64,
    pub pcs: u32,
    pub runs: Vec<String>,
    pub first: FirstSeen,
    /// Edges into the region from outside it, earliest first (≤ 8).
    pub entered_from: Vec<EnteredFrom>,
    /// The routine whose range holds the region, or `None` (outside every routine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inside: Option<RoutineRef>,
    /// Seed address: the target of the earliest entering edge, else `lowest`.
    pub entry: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineRef {
    pub address: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutsidePc {
    pub pc: u64,
    pub runs: Vec<String>,
    pub first: FirstSeen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MidBlock {
    pub function: u64,
    pub block_start: u64,
    pub block_end: u64,
    /// The earliest-entered pc inside the block.
    pub pc: u64,
    pub run: String,
    pub frame: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DispatchObservation {
    pub address: u64,
    pub name: String,
    pub count: u64,
    pub observed: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest: Option<u32>,
    /// Decoded entry targets in index order (`None` = undecodable entry), so a
    /// routine can tell at which indices of the table it is the target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<Option<u64>>,
    /// Indices a reader may have dispatched to, but whose target repeats in
    /// the table or is also entered directly: never counted as observed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous: Vec<u32>,
    /// Per resolved run that dispatched through the table: its highest index
    /// and the first frame it dispatched to that index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_run: Vec<DispatchRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRun {
    pub run: String,
    pub highest: u32,
    pub frame: u64,
}

/// Byte classes, in precedence order.
pub const BYTE_CLASSES: [&str; 6] = [
    "code",
    "data-table",
    "asset",
    "fill",
    "unreached",
    "unclassified",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    /// Inclusive.
    pub end: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimant: Option<String>,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    pub fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overlap {
    pub start: u64,
    pub end: u64,
    pub first: String,
    pub second: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutedInData {
    pub pc: u64,
    pub class: String,
    pub claimant: String,
    pub run: String,
    pub frame: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Bytes {
    /// Program image size, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Class → byte count. `unclassified` is absent when the size is unknown.
    pub counts: BTreeMap<String, u64>,
    /// Class → disjoint ranges after precedence, by start.
    pub ranges: BTreeMap<String, Vec<ByteRange>>,
    pub overlaps: Vec<Overlap>,
}

/// Block observations of one run: `(block index, state id, frames, first frame)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunObservations {
    pub run: String,
    pub rows: Vec<(u32, u32, u64, u64)>,
}

/// What a build was computed from, kept so a later query can tell that the
/// build no longer matches its inputs (see `kb::fresh`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BuildInputs {
    /// Every registered run id (resolved or not), sorted.
    pub runs: Vec<String>,
    /// sha256 of the config file's bytes; `None` when the build was given
    /// the config as bytes rather than a file, so it cannot be re-read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    /// sha256 of the claims files and the reasons file the config names (the
    /// checks, external mechanics and survey claims), by file name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    pub corpus_id: String,
    pub input_digest: String,
    /// False when the source had no block list.
    pub blocks_in_bundle: bool,
    /// Named states, in config order.
    pub states: Vec<String>,
    pub player_facing_topics: Vec<String>,
    /// Variable fact ids exempted from the player-facing rule by the config.
    #[serde(default)]
    pub player_facing_exempt: Vec<String>,
    /// Masked addresses of the `variable` facts as of the build, by fact id,
    /// so inline conditions resolve against the build, not live facts.
    #[serde(default)]
    pub variables: BTreeMap<String, u64>,
    /// The address mask in effect at the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address_mask: Option<u64>,
    /// Runs sorted by id.
    pub runs: Vec<RunSummary>,
    /// Routines sorted by address.
    pub routines: Vec<Routine>,
    /// Blocks sorted by start.
    pub blocks: Vec<Block>,
    pub hidden: Vec<HiddenRegion>,
    pub outside_image: Vec<OutsidePc>,
    pub mid_block: Vec<MidBlock>,
    pub dispatch: Vec<DispatchObservation>,
    pub bytes: Bytes,
    pub executed_in_data: Vec<ExecutedInData>,
    /// Per resolved run, sorted by run id.
    pub observations: Vec<RunObservations>,
    /// Every claim (current facts and claims-file records), sorted by id.
    #[serde(default)]
    pub claims: Vec<ClaimEntry>,
    /// LLM artifacts (summaries, purposes, contracts) in the corpus. They are
    /// not claims and are always `inferred`.
    #[serde(default)]
    pub llm_artifacts: u64,
    /// Value changes of every watched variable fact, by fact id.
    #[serde(default)]
    pub value_changes: BTreeMap<String, Vec<RunValueChanges>>,
    /// Named state → its condition as written in the config.
    #[serde(default)]
    pub state_sources: BTreeMap<String, serde_json::Value>,
    /// Claim and reason review items, sorted.
    #[serde(default)]
    pub review: Vec<ReviewItem>,
    /// Build warnings (an `about` entry that does not resolve, ...).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// What the build was computed from; `None` on a build made before inputs
    /// were recorded, which is then always stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<BuildInputs>,
}

/// The status of a statement about the program.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Contradicted by at least one counted observation. Sorted first.
    Contradicted,
    /// Supported by a counted observation, contradicted by none.
    Verified,
    /// Supported only by static reading, deduction or an LLM.
    Inferred,
    /// Something exists, but its meaning is not claimed.
    #[default]
    Open,
}

impl Status {
    pub const ALL: [Status; 4] = [
        Status::Verified,
        Status::Inferred,
        Status::Contradicted,
        Status::Open,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Verified => "verified",
            Status::Inferred => "inferred",
            Status::Contradicted => "contradicted",
            Status::Open => "open",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        Status::ALL.into_iter().find(|x| x.as_str() == s)
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether an observation supports or contradicts a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Contradicts,
    Supports,
}

/// One observation behind a status.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub effect: Effect,
    /// True when the run's pokes touch a variable the claim depends on: shown,
    /// never counted.
    pub perturbed: bool,
    pub run: String,
    /// First and last frame of the matching coverage rows, timeline segments
    /// or edges.
    pub first: u64,
    pub last: u64,
    /// The artifact file the observation comes from, with its sha256 from
    /// `run.json`.
    pub file: String,
    pub sha256: String,
    /// Named states involved.
    pub states: Vec<String>,
    /// One line, e.g. `executed at 0x002158 in state {input:0}, frames 1200-1300`.
    pub detail: String,
}

/// A run that could not evaluate a claim's check, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotEvaluable {
    pub run: String,
    pub reason: String,
}

/// A statement about the program: a current fact or a claims-file claim.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimEntry {
    pub id: String,
    /// `fact` for a dossier fact; otherwise the claims-file origin
    /// (`survey`, `external`, `owner`, `other`).
    pub origin: String,
    /// The fact's kind (facts only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The outside source of an `external` claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The claims file the claim (or its check) came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// The fact's summary or the claim's text.
    pub text: String,
    /// Hash of the fact record at the build (facts only); see `kb::fresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_hash: Option<String>,
    /// The fact's confidence label (facts only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    /// Entity ids the claim is anchored to.
    #[serde(default)]
    pub anchors: Vec<String>,
    /// Masked addresses the claim names: a fact's `data.address`, a claim's
    /// `about` addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<u64>,
    /// `about` entries that resolve to nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_about: Vec<String>,
    /// The check as written (or the automatic `table_count`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<serde_json::Value>,
    /// True when the check was applied automatically.
    #[serde(default)]
    pub check_auto: bool,
    /// The check's variables plus `depends_on`.
    #[serde(default)]
    pub variables: Vec<String>,
    /// Status without any observation.
    pub base: Status,
    pub status: Status,
    /// Counted and perturbed observations, contradicting first (JSON key
    /// `observations`, as on every query surface).
    #[serde(default, rename = "observations")]
    pub evidence: Vec<EvidenceRecord>,
    /// Distinct runs with a counted supporting observation.
    #[serde(default)]
    pub supporting_runs: u32,
    /// Named states those supporting observations covered.
    #[serde(default)]
    pub supporting_states: Vec<String>,
    /// Runs whose observations were perturbed for this claim.
    #[serde(default)]
    pub perturbed_runs: Vec<String>,
    /// Resolved runs that could not evaluate the check.
    #[serde(default)]
    pub not_evaluable: Vec<NotEvaluable>,
}

impl ClaimEntry {
    /// True when any `anchors` entry is `entity_id`.
    pub fn is_about(&self, entity_id: &str) -> bool {
        self.anchors.iter().any(|a| a == entity_id)
    }
}

/// A reason given for code that is not reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenReason {
    pub target: u64,
    /// `block` or `routine`.
    pub kind: String,
    /// `shown`, `waiver` or `inferred`.
    pub basis: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// A review item: not a contradiction, but something to look at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReviewItem {
    /// `confirmed-no-observation`, `table-count-below`, `table-count-above`, `not-evaluable`,
    /// `no-observation`, `perturbed-only`, `ambiguous-index`, `unanchored`, `reason-for-running-code`
    /// or `reason-target-unknown`.
    pub kind: String,
    /// The claim id or address the item is about.
    pub subject: String,
    pub detail: String,
}

/// One change of a watched variable's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueChange {
    pub frame: u64,
    pub old: i64,
    pub new: i64,
    /// Named states of the segment the new value starts.
    pub states: Vec<String>,
}

/// A run's value changes of one variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunValueChanges {
    pub run: String,
    /// Total number of changes.
    pub changes: u64,
    /// The first [`MAX_VALUE_CHANGES`] changes.
    pub first: Vec<ValueChange>,
}

/// Value changes kept per run and variable.
pub const MAX_VALUE_CHANGES: usize = 20;

impl Snapshot {
    /// The first 12 hex digits of the input digest.
    pub fn build_id(&self) -> &str {
        &self.input_digest[..self.input_digest.len().min(12)]
    }

    pub fn routine_by_entity(&self, entity_id: &str) -> Option<&Routine> {
        self.routines.iter().find(|r| r.entity_id == entity_id)
    }

    pub fn claim(&self, id: &str) -> Option<&ClaimEntry> {
        self.claims
            .binary_search_by(|c| c.id.as_str().cmp(id))
            .ok()
            .map(|i| &self.claims[i])
    }

    pub fn routine_at(&self, address: u64) -> Option<&Routine> {
        self.routines
            .binary_search_by_key(&address, |r| r.address)
            .ok()
            .map(|i| &self.routines[i])
    }
}

/// Address display: `0x` + six hex digits, eight above 24 bits.
pub fn fmt_addr(a: u64) -> String {
    if a > 0xff_ffff {
        format!("0x{a:08x}")
    } else {
        format!("0x{a:06x}")
    }
}
