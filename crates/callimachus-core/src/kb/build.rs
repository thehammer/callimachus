//! Knowledge-base build orchestration over storage: registered runs, facts,
//! the static graph, the input digest and snapshot persistence.
//!
//! The build never calls an LLM and makes no network call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::corrections::CorrectionsEngine;
use crate::corrections::address::mask_from_config;
use crate::error::{CalError, Result};
use crate::storage::StorageBackend;
use crate::storage::kb_store::KbRunCacheRow;

use super::checks::CheckContext;
use super::claims::{ClaimSet, ClaimsContext, Reason, parse_reasons};
use super::code_map::CodeMap;
use super::config::KbConfig;
use super::coverage::{FactInput, JoinInput, RunInput, StaticEdge, join};
use super::evidence::{CachedRun, RunDataCache, load_run_with, read_run_id};
use super::snapshot::{BuildInputs, Snapshot};
use super::status::{ClaimsInput, LlmArtifacts, apply};

/// Static edge kinds the build and queries use.
pub const STATIC_EDGE_KINDS: [&str; 3] = ["reads", "writes", "uses_table"];

/// Edge kinds the join reads: the static kinds plus `calls`, which spreads
/// player-facing status to callees and says which entering edges are calls.
const JOIN_EDGE_KINDS: [&str; 4] = ["reads", "writes", "uses_table", "calls"];

/// The result of `kb build`.
#[derive(Debug, Clone)]
pub struct BuildOutcome {
    pub snapshot: Snapshot,
    /// The snapshot it is compared with ("change since last build").
    pub previous: Option<Snapshot>,
    /// False when the result equals the latest stored snapshot (nothing stored).
    pub stored: bool,
    /// Runs whose data files were parsed by this build; the others came from
    /// the parsed-run cache (keyed by their file hashes).
    pub parsed_runs: usize,
    /// Runs whose parsed data could not be cached, with why (reported in the
    /// build output).
    pub uncached: Vec<String>,
}

/// Largest encoded run data stored in the cache. A bigger run is not cached
/// and is read and parsed in full on every build (the build output says so).
pub const MAX_CACHE_BODY: usize = 256 * 1024 * 1024;

/// Parsed run data persisted in the store, one row per registered run.
struct StoreCache<'a> {
    db: &'a dyn StorageBackend,
    corpus_id: &'a str,
    /// Runs that could not be cached, with why.
    uncached: Mutex<Vec<String>>,
}

impl RunDataCache for StoreCache<'_> {
    fn get(&self, run_id: &str) -> Option<CachedRun> {
        let row = self.db.kb_run_cache_get(self.corpus_id, run_id).ok()??;
        Some(CachedRun {
            key: row.data_key,
            stats: serde_json::from_str(&row.stats).ok()?,
            body: row.body,
        })
    }

    fn put(&self, run_id: &str, entry: &CachedRun) -> std::result::Result<(), String> {
        let fail = |why: String| {
            tracing::warn!("kb: run {run_id} not cached: {why}");
            if let Ok(mut u) = self.uncached.lock() {
                u.push(format!("run {run_id} not cached: {why}"));
            }
            Err(why)
        };
        if entry.body.len() > MAX_CACHE_BODY {
            return fail(format!(
                "its parsed data is {} bytes, over the {MAX_CACHE_BODY} byte limit; it is read and parsed in full on every build",
                entry.body.len()
            ));
        }
        let stats = serde_json::to_string(&entry.stats).map_err(|e| e.to_string())?;
        let row = KbRunCacheRow {
            data_key: entry.key.clone(),
            stats,
            body: entry.body.clone(),
        };
        match self.db.kb_run_cache_put(self.corpus_id, run_id, &row) {
            Ok(()) => Ok(()),
            Err(e) => fail(e.to_string()),
        }
    }
}

/// The corpus's evidence root (`evidence_root` in the corpus config), when set.
pub(crate) fn evidence_root(config: &serde_json::Value) -> Option<std::path::PathBuf> {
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

/// `reads`, `writes`, `uses_table` and `calls` edges of the corpus, sorted.
pub fn static_edges(db: &dyn StorageBackend, corpus_id: &str) -> Result<Vec<StaticEdge>> {
    let mut edges: Vec<StaticEdge> = db
        .edge_list(corpus_id)?
        .into_iter()
        .filter(|e| JOIN_EDGE_KINDS.contains(&e.kind.as_str()))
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
    load_runs_with(db, corpus_id, &super::evidence::NoCache, false).map(|(runs, _)| runs)
}

/// [`load_runs`] with a parse cache; also returns how many runs were parsed.
/// Run paths stay as registered (relative to the evidence root when the
/// folder is under it), so moving the evidence root changes no snapshot.
/// With `verify`, every listed file of every run is re-hashed (the cache's
/// size and mtime shortcut is ignored).
pub fn load_runs_with(
    db: &dyn StorageBackend,
    corpus_id: &str,
    cache: &dyn RunDataCache,
    verify: bool,
) -> Result<(Vec<RunInput>, usize)> {
    let corpus = db.corpus_require(corpus_id)?;
    let cartridge = corpus
        .config
        .get("cartridge_sha256")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut out = Vec::new();
    let mut parsed = 0;
    let root = evidence_root(&corpus.config);
    for (id, stored) in db.kb_run_list(corpus_id)? {
        let relative = Path::new(&stored).is_relative();
        let path = match (&root, relative) {
            (Some(root), true) => root.join(&stored).display().to_string(),
            _ => stored.clone(),
        };
        let unresolved = |reason: String| RunInput::Unresolved {
            id: id.clone(),
            path: stored.clone(),
            reason,
        };
        if relative && root.is_none() {
            out.push(unresolved(
                "run path is relative to the evidence root, which is not configured".into(),
            ));
            continue;
        }
        out.push(
            match load_run_with(Path::new(&path), cartridge.as_deref(), cache, verify) {
                Ok((run, _)) if run.id != id => {
                    unresolved(format!("id differs: run.json says {:?}", run.id))
                }
                Ok((mut run, was_parsed)) => {
                    parsed += usize::from(was_parsed);
                    run.location = stored.clone();
                    RunInput::Resolved(Box::new(run))
                }
                Err(reason) => unresolved(reason),
            },
        );
    }
    Ok((out, parsed))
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
    input_digest_with(
        code,
        runs,
        facts,
        edges,
        address_mask,
        config_bytes,
        &ClaimsInputs::default(),
    )
}

/// The claims-side inputs of a build: claims files, reasons and the LLM
/// artifacts (counted, never claims).
#[derive(Debug, Clone, Default)]
pub struct ClaimsInputs {
    pub claims: ClaimSet,
    pub reasons: Vec<Reason>,
    pub llm: LlmArtifacts,
}

/// [`input_digest`] plus the claims (canonical and order-independent),
/// the reasons and the LLM artifacts.
pub fn input_digest_with(
    code: &CodeMap,
    runs: &[RunInput],
    facts: &[FactInput],
    edges: &[StaticEdge],
    address_mask: Option<u64>,
    config_bytes: &[u8],
    claims: &ClaimsInputs,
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
    h.update(b"\0claims\0");
    h.update(claims.claims.digest_text().as_bytes());
    h.update(b"\0reasons\0");
    for r in &claims.reasons {
        h.update(format!("{r:?}\n").as_bytes());
    }
    h.update(b"\0llm\0");
    h.update(claims.llm.count.to_string().as_bytes());
    for p in &claims.llm.purposes {
        h.update(b"\0");
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())
}

/// Read a file named by the config, relative to the config file's folder.
pub(crate) fn read_relative(config_file: &str, name: &str) -> Result<(String, Vec<u8>)> {
    let base = Path::new(config_file).parent().unwrap_or(Path::new(""));
    let path = base.join(name);
    let bytes =
        std::fs::read(&path).map_err(|e| CalError::Other(format!("{config_file}: {name}: {e}")))?;
    Ok((name.to_string(), bytes))
}

/// Read and validate the claims files and the reasons file the config names.
pub fn load_claims(
    config: &KbConfig,
    config_file: &str,
    facts: &[FactInput],
) -> Result<(ClaimSet, Vec<Reason>)> {
    load_claims_hashed(config, config_file, facts).map(|(set, reasons, _)| (set, reasons))
}

/// sha256 (hex) of bytes.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// [`load_claims`], also returning the sha256 of every file read, by the name
/// the config gives it. The hashes are of the bytes that were parsed.
pub fn load_claims_hashed(
    config: &KbConfig,
    config_file: &str,
    facts: &[FactInput],
) -> Result<(ClaimSet, Vec<Reason>, BTreeMap<String, String>)> {
    let has = |id: &str, kind: Option<&str>| {
        facts
            .iter()
            .any(|f| f.fact.id == id && kind.is_none_or(|k| f.fact.kind == k))
    };
    let is_variable = |id: &str| has(id, Some("variable"));
    let is_table = |id: &str| has(id, Some("table"));
    let is_fact = |id: &str| has(id, None);
    let ctx = ClaimsContext {
        check: CheckContext {
            config,
            is_variable: &is_variable,
            is_table: &is_table,
        },
        is_fact: &is_fact,
    };
    let mut set = ClaimSet::default();
    let mut hashes = BTreeMap::new();
    for name in &config.claims {
        let (name, bytes) = read_relative(config_file, name)?;
        hashes.insert(name.clone(), sha256_hex(&bytes));
        set.add_file(&bytes, &name, &ctx)
            .map_err(|e| CalError::Other(e.to_string()))?;
    }
    let reasons = match &config.reasons {
        None => vec![],
        Some(name) => {
            let (name, bytes) = read_relative(config_file, name)?;
            hashes.insert(name.clone(), sha256_hex(&bytes));
            parse_reasons(&bytes, &name).map_err(|e| CalError::Other(e.to_string()))?
        }
    };
    Ok((set, reasons, hashes))
}

/// The corpus's LLM artifacts: summaries, purposes and contracts (counted
/// once per target and kind), and the entities with a purpose.
pub fn llm_artifacts(db: &dyn StorageBackend, corpus_id: &str) -> Result<LlmArtifacts> {
    let summaries: BTreeSet<String> = db
        .summary_list(corpus_id)?
        .into_iter()
        .map(|s| s.target_id)
        .collect();
    let purposes: BTreeSet<String> = db
        .purpose_list(corpus_id)?
        .into_iter()
        .map(|p| p.entity_id)
        .collect();
    let contracts: BTreeSet<String> = db
        .contract_list(corpus_id)?
        .into_iter()
        .map(|c| c.entity_id)
        .collect();
    Ok(LlmArtifacts {
        count: (summaries.len() + purposes.len() + contracts.len()) as u64,
        purposes,
    })
}

/// Resolve a claim's `about` entry to entity ids: an address (a routine of
/// the code map, else entities with that canonical address), a fact id (its
/// anchors, else its materialised entity) or an entity name or id.
fn resolve_about(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    facts: &[FactInput],
    about: &str,
) -> Vec<String> {
    use crate::corrections::address::{canonical, parse_address};
    let mut out = BTreeSet::new();
    if let Some(a) = parse_address(about).filter(|_| about.starts_with("0x")) {
        // An address inside a routine names that routine, not only its entry.
        if let Some(f) = code
            .functions
            .iter()
            .find(|f| f.address == a)
            .or_else(|| code.functions.iter().find(|f| f.contains(a)))
        {
            out.insert(format!("{corpus_id}:{}", f.entity_key));
        } else {
            let name = canonical(a);
            for e in db.entity_find_by_name(corpus_id, &name).unwrap_or_default() {
                if e.canonical_name.eq_ignore_ascii_case(&name)
                    || e.aliases.iter().any(|x| x.eq_ignore_ascii_case(&name))
                {
                    out.insert(e.id);
                }
            }
        }
        return out.into_iter().collect();
    }
    if let Some(f) = facts.iter().find(|f| f.fact.id == about) {
        if f.anchors.is_empty() {
            let id = format!("{corpus_id}:fact.{about}");
            if db.entity_get_by_id(&id).ok().flatten().is_some() {
                out.insert(id);
            }
        } else {
            out.extend(f.anchors.iter().cloned());
        }
        return out.into_iter().collect();
    }
    if let Ok(Some(e)) = db.entity_get_by_id(about) {
        out.insert(e.id);
        return out.into_iter().collect();
    }
    for e in db.entity_find_by_name(corpus_id, about).unwrap_or_default() {
        if e.canonical_name == about || e.aliases.iter().any(|x| x == about) {
            out.insert(e.id);
        }
    }
    out.into_iter().collect()
}

/// Compute the snapshot for a corpus without storing it.
pub fn compute(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    config_bytes: &[u8],
    config_file: &str,
) -> Result<Snapshot> {
    compute_with(
        db,
        corpus_id,
        code,
        config_bytes,
        config_file,
        &super::evidence::NoCache,
        false,
    )
    .map(|(s, _)| s)
}

/// [`compute`] with a parse cache; also returns how many runs were parsed.
fn compute_with(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    config_bytes: &[u8],
    config_file: &str,
    cache: &dyn RunDataCache,
    verify: bool,
) -> Result<(Snapshot, usize)> {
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
    let (claims, reasons, file_hashes) = load_claims_hashed(&config, config_file, &facts)?;
    let claims = ClaimsInputs {
        claims,
        reasons,
        llm: llm_artifacts(db, corpus_id)?,
    };
    let (runs, parsed) = load_runs_with(db, corpus_id, cache, verify)?;
    let edges = static_edges(db, corpus_id)?;
    let digest = input_digest_with(code, &runs, &facts, &edges, mask, config_bytes, &claims);
    let mut snapshot = join(&JoinInput {
        corpus_id,
        code,
        facts: &facts,
        edges: &edges,
        config: &config,
        runs: &runs,
        address_mask: mask,
        input_digest: digest,
    });
    // What staleness checks later: the registered runs, the config file and
    // the claims and reasons files, as read now. A config that is not a file
    // (bytes handed in by a caller) cannot be re-read, so it is not tracked.
    let tracked = Path::new(config_file).is_file();
    let registered: Vec<String> = db
        .kb_run_list(corpus_id)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    snapshot.inputs = Some(BuildInputs {
        runs: registered,
        config: tracked.then(|| sha256_hex(config_bytes)),
        files: if tracked {
            file_hashes
        } else {
            BTreeMap::new()
        },
    });
    let resolve = |about: &str| resolve_about(db, corpus_id, code, &facts, about);
    apply(
        &mut snapshot,
        &ClaimsInput {
            facts: &facts,
            claims: &claims.claims,
            reasons: &claims.reasons,
            config: &config,
            runs: &runs,
            resolve_about: &resolve,
            llm: &claims.llm,
        },
    );
    Ok((snapshot, parsed))
}

/// The corpus-config key that records where the config file of the latest
/// build lives, so a later query can tell whether it changed.
pub const CONFIG_PATH_KEY: &str = "kb_config_path";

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
    build_with(
        db,
        corpus_id,
        code,
        config_bytes,
        config_file,
        &BuildOptions::default(),
    )
}

/// Options of [`build_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOptions {
    /// Re-hash every evidence file, ignoring the cache's (size, mtime)
    /// shortcut. Use for final and acceptance builds.
    pub verify: bool,
}

/// [`build`] with options.
pub fn build_with(
    db: &dyn StorageBackend,
    corpus_id: &str,
    code: &CodeMap,
    config_bytes: &[u8],
    config_file: &str,
    options: &BuildOptions,
) -> Result<BuildOutcome> {
    let cache = StoreCache {
        db,
        corpus_id,
        uncached: Mutex::new(Vec::new()),
    };
    let (snapshot, parsed_runs) = compute_with(
        db,
        corpus_id,
        code,
        config_bytes,
        config_file,
        &cache,
        options.verify,
    )?;
    record_config_path(db, corpus_id, config_file)?;
    // Keep the cache of every registered run, resolved or not: a run whose
    // folder is only temporarily unavailable keeps its row.
    let keep: Vec<String> = db
        .kb_run_list(corpus_id)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    db.kb_run_cache_retain(corpus_id, &keep)?;
    let uncached = cache.uncached.lock().map(|u| u.clone()).unwrap_or_default();
    let body = serde_json::to_string(&snapshot)?;
    let latest = db.kb_snapshot_latest(corpus_id, 1)?.into_iter().next();
    if let Some(row) = &latest
        && row.body == body
    {
        return Ok(BuildOutcome {
            previous: Some(serde_json::from_str(&row.body)?),
            snapshot,
            stored: false,
            parsed_runs,
            uncached,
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
        parsed_runs,
        uncached,
    })
}

/// The corpus-config key holding the config file's canonical path, recorded
/// beside [`CONFIG_PATH_KEY`] for display and for a config that has moved.
pub const CONFIG_REAL_PATH_KEY: &str = "kb_config_real_path";

/// Record where the config file is, so staleness can re-read it: the absolute
/// path as it was given (not resolved through symlinks, because the claims
/// files are read relative to it exactly as given) and, apart, its canonical
/// path. Drops both keys when the config is not a file.
fn record_config_path(db: &dyn StorageBackend, corpus_id: &str, config_file: &str) -> Result<()> {
    let corpus = db.corpus_require(corpus_id)?;
    let given = std::fs::canonicalize(config_file)
        .ok()
        .and_then(|_| std::path::absolute(config_file).ok())
        .map(|p| p.display().to_string());
    let real = std::fs::canonicalize(config_file)
        .ok()
        .map(|p| p.display().to_string());
    let mut config = corpus.config.clone();
    let same = |key: &str, now: &Option<String>| {
        config.get(key).and_then(|v| v.as_str()) == now.as_deref()
    };
    if same(CONFIG_PATH_KEY, &given) && same(CONFIG_REAL_PATH_KEY, &real) {
        return Ok(());
    }
    let Some(obj) = config.as_object_mut() else {
        return Ok(());
    };
    for (key, value) in [(CONFIG_PATH_KEY, given), (CONFIG_REAL_PATH_KEY, real)] {
        match value {
            Some(p) => obj.insert(key.into(), p.into()),
            None => obj.remove(key),
        };
    }
    db.corpus_set_config(corpus_id, &config)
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
