//! Knowledge-base build orchestration over storage: registered runs, facts,
//! the static graph, the input digest and snapshot persistence.
//!
//! The build never calls an LLM and makes no network call.

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::corrections::CorrectionsEngine;
use crate::corrections::address::mask_from_config;
use crate::error::{CalError, Result};
use crate::storage::StorageBackend;

use super::code_map::CodeMap;
use super::config::KbConfig;
use super::coverage::{FactInput, JoinInput, RunInput, StaticEdge, join};
use super::evidence::{load_run, read_run_id};
use super::snapshot::Snapshot;

/// Static edge kinds the build and queries use.
pub const STATIC_EDGE_KINDS: [&str; 3] = ["reads", "writes", "uses_table"];

/// The result of `kb build`.
#[derive(Debug, Clone)]
pub struct BuildOutcome {
    pub snapshot: Snapshot,
    /// The snapshot it is compared with ("change since last build").
    pub previous: Option<Snapshot>,
    /// False when the result equals the latest stored snapshot (nothing stored).
    pub stored: bool,
}

/// The corpus's evidence root (`evidence_root` in the corpus config), when set.
fn evidence_root(config: &serde_json::Value) -> Option<std::path::PathBuf> {
    config
        .get("evidence_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

/// Register a run folder: stores the id from its `run.json` and the folder's
/// path, relative to the corpus's evidence root when the folder is under it
/// (absolute otherwise). Returns the run id.
pub fn register_run(db: &dyn StorageBackend, corpus_id: &str, dir: &Path) -> Result<String> {
    let corpus = db.corpus_require(corpus_id)?;
    let abs = std::fs::canonicalize(dir)
        .map_err(|e| CalError::Other(format!("{}: {e}", dir.display())))?;
    let id = read_run_id(&abs).map_err(|e| CalError::Other(format!("{}: {e}", abs.display())))?;
    let stored = evidence_root(&corpus.config)
        .and_then(|root| std::fs::canonicalize(root).ok())
        .and_then(|root| abs.strip_prefix(&root).ok().map(Path::to_path_buf))
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| {
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_else(|| abs.display().to_string());
    db.kb_run_add(corpus_id, &id, &stored)?;
    Ok(id)
}

/// The corpus's current non-retracted facts with anchors, sorted by id.
pub fn load_facts(db: &dyn StorageBackend, corpus_id: &str) -> Result<Vec<FactInput>> {
    let engine = CorrectionsEngine::load(db, corpus_id)?;
    let mut facts: Vec<FactInput> = engine
        .facts_in_corpus(corpus_id)
        .into_iter()
        .map(|(f, a)| {
            let mut anchors = a.to_vec();
            anchors.sort();
            FactInput {
                fact: f.clone(),
                anchors,
            }
        })
        .collect();
    facts.sort_by(|a, b| a.fact.id.cmp(&b.fact.id));
    Ok(facts)
}

/// `reads`, `writes` and `uses_table` edges of the corpus, sorted.
pub fn static_edges(db: &dyn StorageBackend, corpus_id: &str) -> Result<Vec<StaticEdge>> {
    let mut edges: Vec<StaticEdge> = db
        .edge_list(corpus_id)?
        .into_iter()
        .filter(|e| STATIC_EDGE_KINDS.contains(&e.kind.as_str()))
        .map(|e| StaticEdge {
            from: e.from_entity_id,
            kind: e.kind,
            to: e.to_entity_id,
        })
        .collect();
    edges.sort();
    edges.dedup();
    Ok(edges)
}

/// Load every registered run, verified against the corpus's program hash.
pub fn load_runs(db: &dyn StorageBackend, corpus_id: &str) -> Result<Vec<RunInput>> {
    let corpus = db.corpus_require(corpus_id)?;
    let cartridge = corpus
        .config
        .get("cartridge_sha256")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut out = Vec::new();
    let root = evidence_root(&corpus.config);
    for (id, stored) in db.kb_run_list(corpus_id)? {
        let relative = Path::new(&stored).is_relative();
        let path = match (&root, relative) {
            (Some(root), true) => root.join(&stored).display().to_string(),
            _ => stored.clone(),
        };
        let unresolved = |reason: String| RunInput::Unresolved {
            id: id.clone(),
            path: path.clone(),
            reason,
        };
        if relative && root.is_none() {
            out.push(unresolved(
                "run path is relative to the evidence root, which is not configured".into(),
            ));
            continue;
        }
        out.push(match load_run(Path::new(&path), cartridge.as_deref()) {
            Ok(run) if run.id != id => {
                unresolved(format!("id differs: run.json says {:?}", run.id))
            }
            Ok(run) => RunInput::Resolved(Box::new(run)),
            Err(reason) => unresolved(reason),
        });
    }
    Ok(out)
}

/// sha256 over the code map's source digest, each run's id and file hashes
/// (unresolved runs by id and reason), the canonical JSON of the facts sorted
/// by id, the static edges, the address mask and the config bytes.
pub fn input_digest(
    code: &CodeMap,
    runs: &[RunInput],
    facts: &[FactInput],
    edges: &[StaticEdge],
    address_mask: Option<u64>,
    config_bytes: &[u8],
) -> String {
    let mut h = Sha256::new();
    h.update(b"code\0");
    h.update(code.source_digest.as_bytes());
    let mut sorted: Vec<&RunInput> = runs.iter().collect();
    sorted.sort_by(|a, b| a.id().cmp(b.id()));
    for r in sorted {
        match r {
            RunInput::Resolved(run) => {
                h.update(b"\0run\0");
                h.update(run.id.as_bytes());
                for (name, f) in &run.files {
                    h.update(b"\0");
                    h.update(name.as_bytes());
                    h.update(b"\0");
                    h.update(f.sha256.as_bytes());
                }
            }
            RunInput::Unresolved { id, reason, .. } => {
                h.update(b"\0unresolved\0");
                h.update(id.as_bytes());
                h.update(b"\0");
                h.update(reason.as_bytes());
            }
        }
    }
    let mut sorted_facts: Vec<&FactInput> = facts.iter().collect();
    sorted_facts.sort_by(|a, b| a.fact.id.cmp(&b.fact.id));
    h.update(b"\0facts\0");
    for f in sorted_facts {
        h.update(
            serde_json::to_string(&f.fact)
                .unwrap_or_default()
                .as_bytes(),
        );
        h.update(b"\n");
    }
    h.update(b"\0edges\0");
    for e in edges {
        h.update(e.from.as_bytes());
        h.update(b"\0");
        h.update(e.kind.as_bytes());
        h.update(b"\0");
        h.update(e.to.as_bytes());
        h.update(b"\n");
    }
    h.update(b"\0mask\0");
    h.update(format!("{address_mask:?}").as_bytes());
    h.update(b"\0config\0");
    h.update(config_bytes);
    hex::encode(h.finalize())
}

/// Compute the snapshot for a corpus without storing it.
pub fn compute(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    config_bytes: &[u8],
    config_file: &str,
) -> Result<Snapshot> {
    code.validate()
        .map_err(|e| CalError::Other(format!("invalid code map: {e}")))?;
    let corpus = db.corpus_require(corpus_id)?;
    let mask = mask_from_config(&corpus.config);
    let facts = load_facts(db, corpus_id)?;
    let is_variable = |id: &str| {
        facts
            .iter()
            .any(|f| f.fact.id == id && f.fact.kind == "variable")
    };
    let config = KbConfig::parse(config_bytes, config_file, &is_variable)
        .map_err(|e| CalError::Other(e.to_string()))?;
    let runs = load_runs(db, corpus_id)?;
    let edges = static_edges(db, corpus_id)?;
    let digest = input_digest(code, &runs, &facts, &edges, mask, config_bytes);
    Ok(join(&JoinInput {
        corpus_id,
        code,
        facts: &facts,
        edges: &edges,
        config: &config,
        runs: &runs,
        address_mask: mask,
        input_digest: digest,
    }))
}

/// `kb build`: compute and store the snapshot. When the result equals the
/// latest stored snapshot nothing is stored, and the comparison is with
/// that same snapshot.
pub fn build(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    config_bytes: &[u8],
    config_file: &str,
) -> Result<BuildOutcome> {
    let snapshot = compute(db, corpus_id, code, config_bytes, config_file)?;
    let body = serde_json::to_string(&snapshot)?;
    let latest = db.kb_snapshot_latest(corpus_id, 1)?.into_iter().next();
    if let Some(row) = &latest
        && row.body == body
    {
        return Ok(BuildOutcome {
            previous: Some(serde_json::from_str(&row.body)?),
            snapshot,
            stored: false,
        });
    }
    db.kb_snapshot_put(corpus_id, &snapshot.input_digest, &body)?;
    let previous = match latest {
        Some(row) => Some(serde_json::from_str(&row.body)?),
        None => None,
    };
    Ok(BuildOutcome {
        snapshot,
        previous,
        stored: true,
    })
}

/// The latest stored snapshot and the one before it.
pub fn latest(
    db: &dyn StorageBackend,
    corpus_id: &str,
) -> Result<Option<(Snapshot, Option<Snapshot>)>> {
    let mut rows = db.kb_snapshot_latest(corpus_id, 2)?.into_iter();
    let Some(head) = rows.next() else {
        return Ok(None);
    };
    let prev = match rows.next() {
        Some(r) => Some(serde_json::from_str(&r.body)?),
        None => None,
    };
    Ok(Some((serde_json::from_str(&head.body)?, prev)))
}
