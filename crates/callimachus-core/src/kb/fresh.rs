//! Freshness: is a stored status still true of the facts and run folders it
//! was computed from? A status that is not is **stale**: never served as its
//! recorded value and never passes `--require` / `require_status`.
//!
//! A build records, per fact claim, a hash of the fact record
//! ([`fact_hash`]). Later queries compare it with the fact as it is now, and
//! check that the evidence runs behind a counted status still resolve.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::corrections::CorrectionsEngine;
use crate::corrections::facts::FactRecord;
use crate::error::Result;
use crate::storage::StorageBackend;

use super::build::evidence_root;
use super::snapshot::{ClaimEntry, Snapshot, Status};

/// The word shown for a stale status.
pub const STALE: &str = "stale";

/// A status as shown to a caller: one of the four, or `stale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShownStatus {
    Contradicted,
    Verified,
    Inferred,
    Open,
    /// The build no longer matches the facts or run folders: rebuild.
    Stale,
}

impl From<Status> for ShownStatus {
    fn from(s: Status) -> Self {
        match s {
            Status::Contradicted => ShownStatus::Contradicted,
            Status::Verified => ShownStatus::Verified,
            Status::Inferred => ShownStatus::Inferred,
            Status::Open => ShownStatus::Open,
        }
    }
}

impl ShownStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShownStatus::Contradicted => "contradicted",
            ShownStatus::Verified => "verified",
            ShownStatus::Inferred => "inferred",
            ShownStatus::Open => "open",
            ShownStatus::Stale => STALE,
        }
    }
}

impl std::fmt::Display for ShownStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Hash of the parts of a fact record a status depends on (everything but
/// `notes`) and its anchors.
pub fn fact_hash(fact: &FactRecord, anchors: &[String]) -> String {
    let mut anchors = anchors.to_vec();
    anchors.sort();
    let body = serde_json::json!([
        fact.id,
        fact.kind,
        fact.topic,
        fact.summary,
        fact.data,
        fact.confidence,
        fact.evidence,
        anchors
    ]);
    hex::encode(Sha256::digest(body.to_string().as_bytes()))
}

/// Claim id → why its status is stale; claims not listed are current.
#[derive(Debug, Clone, Default)]
pub struct Staleness {
    reasons: BTreeMap<String, String>,
}

impl Staleness {
    pub fn reason(&self, id: &str) -> Option<&str> {
        self.reasons.get(id).map(String::as_str)
    }

    /// The status to show and, when stale, the reason.
    pub fn shown(&self, c: &ClaimEntry) -> (ShownStatus, Option<&str>) {
        match self.reason(&c.id) {
            Some(r) => (ShownStatus::Stale, Some(r)),
            None => (c.status.into(), None),
        }
    }
}

/// The one-line text for a stale status.
pub fn stale_line(id: &str, reason: &str) -> String {
    format!("{id} is stale: {reason}; stale build: rebuild")
}

/// Compare the build with the facts and run folders as they are now.
pub fn staleness(db: &dyn StorageBackend, corpus_id: &str, s: &Snapshot) -> Result<Staleness> {
    let engine = CorrectionsEngine::load(db, corpus_id)?;
    let live: BTreeMap<String, String> = engine
        .facts_in_corpus(corpus_id)
        .into_iter()
        .map(|(f, a)| (f.id.clone(), fact_hash(f, a)))
        .collect();
    let corpus = db.corpus_require(corpus_id)?;
    let root = evidence_root(&corpus.config);
    let registered: BTreeMap<String, String> = db.kb_run_list(corpus_id)?.into_iter().collect();
    let run_dir = |id: &str| -> Option<std::path::PathBuf> {
        let stored = registered.get(id)?;
        let p = Path::new(stored);
        Some(match (&root, p.is_relative()) {
            (Some(root), true) => root.join(p),
            _ => p.to_path_buf(),
        })
    };

    let mut reasons = BTreeMap::new();
    for c in &s.claims {
        if c.origin == "fact" {
            match (live.get(&c.id), &c.fact_hash) {
                (None, _) => {
                    reasons.insert(
                        c.id.clone(),
                        "the fact was retracted after the build".into(),
                    );
                    continue;
                }
                (Some(now), Some(then)) if now != then => {
                    reasons.insert(c.id.clone(), "the fact was edited after the build".into());
                    continue;
                }
                (Some(_), None) => {
                    reasons.insert(c.id.clone(), "the build recorded no fact hash".into());
                    continue;
                }
                _ => {}
            }
        }
        // A status that rests on counted observations needs their runs.
        if matches!(c.status, Status::Verified | Status::Contradicted) {
            for r in c.evidence.iter().filter(|r| !r.perturbed) {
                let ok = run_dir(&r.run)
                    .is_some_and(|d| d.join("run.json").is_file() && d.join(&r.file).is_file());
                if !ok {
                    reasons.insert(
                        c.id.clone(),
                        format!("evidence run {} no longer resolves", r.run),
                    );
                    break;
                }
            }
        }
    }
    Ok(Staleness { reasons })
}
