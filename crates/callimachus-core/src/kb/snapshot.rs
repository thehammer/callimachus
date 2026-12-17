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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicTag {
    pub topic: String,
    /// `fact` or `edge`.
    pub basis: String,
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
    pub runs: u32,
    pub poked_runs: u32,
}

impl Routine {
    pub fn has_topic(&self, topic: &str) -> bool {
        self.topics.iter().any(|t| t.topic == topic)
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
}

impl Snapshot {
    /// The first 12 hex digits of the input digest.
    pub fn build_id(&self) -> &str {
        &self.input_digest[..self.input_digest.len().min(12)]
    }

    pub fn routine_by_entity(&self, entity_id: &str) -> Option<&Routine> {
        self.routines.iter().find(|r| r.entity_id == entity_id)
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
