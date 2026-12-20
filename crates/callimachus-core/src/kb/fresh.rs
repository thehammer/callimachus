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

use super::build::{CONFIG_PATH_KEY, evidence_root};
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

/// Claim id → why its status is stale; claims not listed are current. When
/// the build as a whole no longer matches its inputs, every status is stale.
#[derive(Debug, Clone, Default)]
pub struct Staleness {
    /// Why the whole build is stale (a run added or removed, an edited config
    /// or claims file, a build that recorded no inputs).
    build: Option<String>,
    reasons: BTreeMap<String, String>,
}

impl Staleness {
    /// Every status stale for one reason (the check itself could not be made).
    pub fn all_stale(reason: String) -> Staleness {
        Staleness {
            build: Some(reason),
            reasons: BTreeMap::new(),
        }
    }

    /// Why the claim `id` is stale; `None` when it is current.
    pub fn reason(&self, id: &str) -> Option<&str> {
        self.build
            .as_deref()
            .or_else(|| self.reasons.get(id).map(String::as_str))
    }

    /// Why the whole build is stale, if it is.
    pub fn build_reason(&self) -> Option<&str> {
        self.build.as_deref()
    }

    /// The status to show and, when stale, the reason.
    pub fn shown(&self, c: &ClaimEntry) -> (ShownStatus, Option<&str>) {
        match self.reason(&c.id) {
            Some(r) => (ShownStatus::Stale, Some(r)),
            None => (c.status.into(), None),
        }
    }
}

impl Staleness {
    /// The status to show for a routine's role: stale when the build is, or
    /// when its role claim is; otherwise `status` as built.
    pub fn shown_routine(&self, r: &super::snapshot::Routine) -> (ShownStatus, Option<&str>) {
        match self.reason(r.role.as_deref().unwrap_or(&r.entity_id)) {
            Some(reason) => (ShownStatus::Stale, Some(reason)),
            None => (r.status.into(), None),
        }
    }
}

/// The one-line text for a stale status.
pub fn stale_line(id: &str, reason: &str) -> String {
    format!("{id} is stale: {reason}; stale build: rebuild")
}

/// Why the build as a whole is out of date, comparing what it recorded with
/// what is registered and on disk now: a run registered after the build, a
/// run removed, an edited config or an edited (or missing) claims, checks,
/// reasons, external-mechanics or survey file.
fn build_staleness(
    db: &dyn StorageBackend,
    corpus_id: &str,
    s: &Snapshot,
) -> Result<Option<String>> {
    let Some(inputs) = &s.inputs else {
        return Ok(Some(
            "the build recorded no inputs to compare (it predates staleness checks)".into(),
        ));
    };
    let now: Vec<String> = db
        .kb_run_list(corpus_id)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if let Some(id) = now.iter().find(|id| !inputs.runs.contains(id)) {
        return Ok(Some(format!("run {id} was registered after the build")));
    }
    if let Some(id) = inputs.runs.iter().find(|id| !now.contains(id)) {
        return Ok(Some(format!("run {id} was removed after the build")));
    }
    let Some(config_hash) = &inputs.config else {
        return Ok(None);
    };
    let corpus = db.corpus_require(corpus_id)?;
    let Some(path) = corpus
        .config
        .get(CONFIG_PATH_KEY)
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from)
    else {
        return Ok(Some("the build's config file is no longer recorded".into()));
    };
    let read = |p: &Path| std::fs::read(p).map(|b| hex::encode(Sha256::digest(b)));
    match read(&path) {
        Ok(h) if &h == config_hash => {}
        Ok(_) => {
            return Ok(Some(format!(
                "the config {} was edited after the build",
                path.display()
            )));
        }
        Err(_) => {
            return Ok(Some(format!(
                "the config {} is missing since the build",
                path.display()
            )));
        }
    }
    let base = path.parent().unwrap_or(Path::new(""));
    for (name, then) in &inputs.files {
        match read(&base.join(name)) {
            Ok(h) if &h == then => {}
            Ok(_) => {
                return Ok(Some(format!("{name} was edited after the build")));
            }
            Err(_) => {
                return Ok(Some(format!("{name} is missing since the build")));
            }
        }
    }
    Ok(None)
}

/// What [`staleness`] depends on, cheaply: the snapshot, the corrections (every
/// fact edit is one), the registered runs with the modification times of each
/// run folder and its `run.json`, and the modification times of the config and
/// the claims files. Two calls with the same key give the same staleness, short
/// of an evidence file inside a run folder changing without touching either
/// mtime. Callers cache by it, so a query does not re-hash every fact and
/// re-read every file.
pub fn staleness_key(db: &dyn StorageBackend, corpus_id: &str, s: &Snapshot) -> Result<String> {
    let mtime = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
    };
    let mut h = Sha256::new();
    let mut put = |part: String| {
        h.update(part.as_bytes());
        h.update(b"\0");
    };
    put(s.input_digest.clone());
    for c in db.correction_list(corpus_id)? {
        put(c.id.to_string());
    }
    let corpus = db.corpus_require(corpus_id)?;
    let root = evidence_root(&corpus.config);
    put(format!("{:?}", corpus.config.get("address_mask")));
    for (id, stored) in db.kb_run_list(corpus_id)? {
        let p = Path::new(&stored);
        let dir = match (&root, p.is_relative()) {
            (Some(root), true) => root.join(p),
            _ => p.to_path_buf(),
        };
        put(format!(
            "{id}\0{stored}\0{:?}\0{:?}",
            mtime(&dir),
            mtime(&dir.join("run.json"))
        ));
    }
    if let Some(path) = corpus.config.get(CONFIG_PATH_KEY).and_then(|v| v.as_str()) {
        let path = std::path::PathBuf::from(path);
        put(format!("{}\0{:?}", path.display(), mtime(&path)));
        let base = path.parent().unwrap_or(Path::new(""));
        for name in s.inputs.iter().flat_map(|i| i.files.keys()) {
            put(format!("{name}\0{:?}", mtime(&base.join(name))));
        }
    }
    Ok(hex::encode(h.finalize()))
}

/// Compare the build with the facts, run folders, config and claims files as
/// they are now.
pub fn staleness(db: &dyn StorageBackend, corpus_id: &str, s: &Snapshot) -> Result<Staleness> {
    let build = build_staleness(db, corpus_id, s)?;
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
    Ok(Staleness { build, reasons })
}
