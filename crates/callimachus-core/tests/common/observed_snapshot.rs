//! Test helper: hand-built knowledge-base snapshots for the observed-grounding
//! tests, so each test controls exactly what the "recorded runs" showed.
//! Fictional platform `toy16`; routine names and addresses are made up.
//!
//! Included with `#[path]` by core test targets.
#![allow(dead_code)]

use std::collections::BTreeMap;

use callimachus_core::kb::snapshot::{
    Block, Bytes, DispatchObservation, EnteredFrom, PfBasis, Routine, RunSummary, Snapshot, Status,
    TopicTag,
};
use callimachus_core::storage::StorageBackend;

/// One routine of a hand-built snapshot.
#[derive(Clone)]
pub struct R {
    pub name: String,
    pub address: u64,
    pub ranges: Vec<(u64, u64)>,
    /// `(start, end, reached)`
    pub blocks: Vec<(u64, u64, bool)>,
    pub pseudo: bool,
    pub states: Vec<String>,
    pub topics: Vec<(String, String)>,
    /// `from` pcs of the edges entering the routine.
    pub entered_from: Vec<u64>,
    pub reached: Option<bool>,
    pub player_facing: bool,
    /// `(kind, topic, via)` of the routine's player-facing basis.
    pub pf_basis: Vec<(String, String, String)>,
}

impl R {
    pub fn new(name: &str, address: u64) -> Self {
        R {
            name: name.into(),
            address,
            ranges: vec![],
            blocks: vec![],
            pseudo: false,
            states: vec![],
            topics: vec![],
            entered_from: vec![],
            reached: None,
            player_facing: false,
            pf_basis: vec![],
        }
    }

    pub fn ranges(mut self, r: &[(u64, u64)]) -> Self {
        self.ranges = r.to_vec();
        self
    }

    /// Blocks `(start, end, reached)`.
    pub fn blocks(mut self, b: &[(u64, u64, bool)]) -> Self {
        self.blocks = b.to_vec();
        self
    }

    /// The blocks are pseudo-blocks (the source had no block list).
    pub fn pseudo(mut self) -> Self {
        self.pseudo = true;
        self
    }

    pub fn states(mut self, s: &[&str]) -> Self {
        self.states = s.iter().map(|s| s.to_string()).collect();
        self
    }

    pub fn topics(mut self, t: &[(&str, &str)]) -> Self {
        self.topics = t
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        self
    }

    pub fn entered_from(mut self, pcs: &[u64]) -> Self {
        self.entered_from = pcs.to_vec();
        self
    }

    /// Force the routine's `reached` flag (default: any block reached).
    pub fn reached(mut self, r: bool) -> Self {
        self.reached = Some(r);
        self
    }

    pub fn player_facing(mut self) -> Self {
        self.player_facing = true;
        self
    }

    /// Player-facing by `kind` (read, write, ...) of state of `topic`, via `via`.
    pub fn player_facing_by(mut self, kind: &str, topic: &str, via: &str) -> Self {
        self.player_facing = true;
        self.pf_basis.push((kind.into(), topic.into(), via.into()));
        self
    }

    /// `n` consecutive 0x10-byte blocks from `base`; block `i` is reached when
    /// `reached(i)`.
    pub fn run_of_blocks(mut self, base: u64, n: u64, reached: impl Fn(u64) -> bool) -> Self {
        self.blocks = (0..n)
            .map(|i| (base + i * 0x10, base + i * 0x10 + 0x0f, reached(i)))
            .collect();
        self
    }
}

/// A snapshot under construction.
pub struct Snap {
    pub snapshot: Snapshot,
}

pub fn resolved_run(id: &str) -> RunSummary {
    RunSummary {
        id: id.into(),
        path: format!("/runs/{id}"),
        unresolved: None,
        truncated: None,
        poked: false,
        bytes: 0,
        frames: 600,
        watch: vec![],
        states: BTreeMap::new(),
        named: BTreeMap::new(),
        unevaluable: BTreeMap::new(),
    }
}

pub fn unresolved_run(id: &str) -> RunSummary {
    RunSummary {
        unresolved: Some("missing: coverage.jsonl".into()),
        ..resolved_run(id)
    }
}

impl Snap {
    /// A snapshot with one resolved run and the named states `states`.
    pub fn new(corpus: &str, states: &[&str]) -> Self {
        Snap {
            snapshot: Snapshot {
                format: 1,
                corpus_id: corpus.into(),
                input_digest: "digest0123456789abcdef".into(),
                blocks_in_bundle: true,
                states: states.iter().map(|s| s.to_string()).collect(),
                player_facing_topics: vec![],
                player_facing_exempt: vec![],
                variables: BTreeMap::new(),
                address_mask: None,
                runs: vec![resolved_run("r1")],
                routines: vec![],
                blocks: vec![],
                hidden: vec![],
                outside_image: vec![],
                mid_block: vec![],
                dispatch: vec![],
                bytes: Bytes::default(),
                executed_in_data: vec![],
                observations: vec![],
                claims: vec![],
                llm_artifacts: 0,
                value_changes: BTreeMap::new(),
                state_sources: BTreeMap::new(),
                review: vec![],
                warnings: vec![],
                inputs: None,
            },
        }
    }

    /// Replace the runs.
    pub fn runs(mut self, runs: Vec<RunSummary>) -> Self {
        self.snapshot.runs = runs;
        self
    }

    pub fn player_facing_topics(mut self, t: &[&str]) -> Self {
        self.snapshot.player_facing_topics = t.iter().map(|s| s.to_string()).collect();
        self
    }

    /// Add a routine; its entity id is `{corpus}:{lowercased name}`.
    pub fn routine(mut self, r: R) -> Self {
        let s = &mut self.snapshot;
        let first_block = s.blocks.len();
        for &(start, end, reached) in &r.blocks {
            s.blocks.push(Block {
                function: r.address,
                start,
                end,
                pseudo: r.pseudo,
                reached,
                truncated_runs: vec![],
                stats: BTreeMap::new(),
                reason: None,
            });
        }
        let ranges = if r.ranges.is_empty() {
            let lo = r.blocks.iter().map(|b| b.0).min().unwrap_or(r.address);
            let hi = r.blocks.iter().map(|b| b.1).max().unwrap_or(r.address);
            vec![(lo, hi)]
        } else {
            r.ranges.clone()
        };
        let reached = r.reached.unwrap_or_else(|| r.blocks.iter().any(|b| b.2));
        s.routines.push(Routine {
            entity_id: format!("{}:{}", s.corpus_id, r.name.to_lowercase()),
            name: r.name.clone(),
            address: r.address,
            ranges,
            has_c: true,
            reached,
            blocks: (first_block..s.blocks.len()).collect(),
            topics: r
                .topics
                .iter()
                .map(|(t, b)| TopicTag {
                    topic: t.clone(),
                    basis: b.clone(),
                })
                .collect(),
            player_facing: r.player_facing,
            player_facing_basis: r
                .pf_basis
                .iter()
                .map(|(k, t, v)| PfBasis {
                    kind: k.clone(),
                    topic: t.clone(),
                    via: v.clone(),
                })
                .collect(),
            states: r.states.clone(),
            first: None,
            entered_from: r
                .entered_from
                .iter()
                .enumerate()
                .map(|(i, &from)| EnteredFrom {
                    from,
                    to: r.address,
                    run: "r1".into(),
                    frame: 10 + i as u64,
                })
                .collect(),
            entered_by: vec![],
            entered_by_interrupt: false,
            runs: 1,
            poked_runs: 0,
            role: None,
            status: Status::Open,
            llm_purpose: false,
            reasons: vec![],
            unreached: false,
        });
        self
    }

    /// Add a code table: `targets[i]` is the routine address entry `i` points
    /// at; `observed` are the indices seen dispatched.
    pub fn table(mut self, address: u64, targets: &[Option<u64>], observed: &[u32]) -> Self {
        self.snapshot.dispatch.push(DispatchObservation {
            address,
            name: format!("TBL_{address:04x}"),
            count: targets.len() as u64,
            observed: observed.to_vec(),
            highest: observed.iter().max().copied(),
            targets: targets.to_vec(),
            ambiguous: vec![],
            per_run: vec![],
        });
        self
    }

    pub fn build(mut self) -> Snapshot {
        self.resolve_callers();
        self.snapshot
    }

    /// Fill each routine's `entered_by` from its entering pcs: the other
    /// routines whose ranges (or, failing that, blocks) hold them.
    fn resolve_callers(&mut self) {
        let s = &mut self.snapshot;
        let holder = |pc: u64| -> Option<u64> {
            let by_range = s
                .routines
                .iter()
                .find(|r| r.ranges.iter().any(|&(a, b)| a <= pc && pc <= b));
            let by_block = || {
                s.routines.iter().find(|r| {
                    r.blocks
                        .iter()
                        .any(|&b| s.blocks[b].start <= pc && pc <= s.blocks[b].end)
                })
            };
            by_range.or_else(by_block).map(|r| r.address)
        };
        let by: Vec<Vec<u64>> = s
            .routines
            .iter()
            .map(|r| {
                let mut v: Vec<u64> = r
                    .entered_from
                    .iter()
                    .filter_map(|e| holder(e.from))
                    .filter(|&a| a != r.address)
                    .collect();
                v.sort();
                v.dedup();
                v
            })
            .collect();
        for (r, v) in s.routines.iter_mut().zip(by) {
            r.entered_by = v;
        }
    }

    /// Store as the corpus's newest snapshot.
    pub fn store(mut self, db: &dyn StorageBackend) -> Snapshot {
        self.resolve_callers();
        store_snapshot(db, &self.snapshot);
        self.snapshot
    }
}

pub fn store_snapshot(db: &dyn StorageBackend, s: &Snapshot) {
    let body = serde_json::to_string(s).unwrap();
    db.kb_snapshot_put(&s.corpus_id, &s.input_digest, &body)
        .unwrap();
}
