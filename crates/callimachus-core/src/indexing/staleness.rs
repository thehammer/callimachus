//! Staleness: which entities a pass would re-derive because their grounding
//! changed, without running a pass or calling an LLM.
//!
//! Every summary, purpose and contract records the hash of the grounding it
//! was made with (`grounding_hash`). An entity is stale for a pass when it has
//! artifacts but none of them was made with the entity's *current* grounding
//! (see [`Grounding::matches_artifact`](super::grounding::Grounding::matches_artifact)),
//! and has no artifact at all when the pass has never run for it. The passes
//! apply the same rule per model before they skip an entity, so a run after a
//! fact import re-derives exactly what this module lists (plus nothing else:
//! LLM-generated text is not part of the grounding, so changes never cascade).

use std::collections::HashMap;
use std::sync::Arc;

use crate::adapter::SourceAdapter;
use crate::storage::StorageBackend;
use crate::types::chunk::hash_content;
use crate::types::{Corpus, Entity, Layer2CacheKey, SummaryTargetKind};

use super::entity_filter::EntityFilter;
use super::file_shape;
use super::grounding::{Grounding, GroundingContext, GroundingMode};
use super::layer2_cache;

/// Entity kinds the purpose and contract passes cover.
const ENTITY_KINDS: &[&str] = &["function", "method", "class", "interface", "module"];

/// The only summary level that is grounded.
const SUMMARY_LEVEL: &str = "function";

/// An LLM pass whose artifacts record a grounding hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StalePass {
    Summarize,
    Purpose,
    Contract,
}

impl StalePass {
    pub const ALL: [StalePass; 3] = [
        StalePass::Summarize,
        StalePass::Purpose,
        StalePass::Contract,
    ];

    pub fn name(self) -> &'static str {
        match self {
            StalePass::Summarize => "summarize",
            StalePass::Purpose => "purpose",
            StalePass::Contract => "contract",
        }
    }

    /// Parse a pass name (`summarize`, `purpose`, `contract`).
    pub fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|p| p.name() == name.trim())
            .ok_or_else(|| {
                format!("unknown pass `{name}` (expected summarize, purpose or contract)")
            })
    }
}

/// Why an entity is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// Artifacts exist, but none was made with the current grounding.
    GroundingChanged,
    /// The pass has not produced an artifact for the entity.
    NoArtifact,
}

impl StaleReason {
    pub fn label(self) -> &'static str {
        match self {
            StaleReason::GroundingChanged => "grounding changed",
            StaleReason::NoArtifact => "no artifact",
        }
    }
}

/// One entity a pass would (re-)derive.
#[derive(Debug, Clone)]
pub struct StaleEntry {
    pub pass: StalePass,
    pub entity_id: String,
    pub entity_name: String,
    pub reason: StaleReason,
    /// Grounding hash of the newest existing artifact (`None`: none exists, or
    /// it pre-dates grounding hashes).
    pub old_hash: Option<String>,
    /// Model of that artifact.
    pub old_model: Option<String>,
    /// The chunk a summary belongs to; `None` for purpose and contract.
    pub chunk_id: Option<String>,
    /// The entity's current grounding.
    pub grounding: Grounding,
}

/// The stale entities of `corpus` for `passes`, sorted by pass then name.
///
/// `filter` must already be resolved. `requested` is the grounding mode as for
/// `calli index --grounding` (`None`: the corpus default).
pub fn find_stale(
    db: &Arc<dyn StorageBackend>,
    corpus: &Corpus,
    adapter: Arc<dyn SourceAdapter>,
    passes: &[StalePass],
    filter: &EntityFilter,
    requested: Option<GroundingMode>,
) -> anyhow::Result<Vec<StaleEntry>> {
    let ctx = GroundingContext::load(Arc::clone(db), corpus, adapter, requested)?;
    let entities = db.entity_list(&corpus.id)?;
    let mut out = Vec::new();
    for &pass in passes {
        let before = out.len();
        match pass {
            StalePass::Summarize => stale_summaries(db, corpus, &ctx, filter, &mut out)?,
            StalePass::Purpose => {
                stale_entities(db, corpus, &ctx, filter, &entities, pass, &mut out)?
            }
            StalePass::Contract => {
                stale_entities(db, corpus, &ctx, filter, &entities, pass, &mut out)?
            }
        }
        out[before..].sort_by(|a, b| a.entity_name.cmp(&b.entity_name));
    }
    Ok(out)
}

/// The grounding block recorded when the existing artifact was made.
///
/// `Some("")` when it is known to have had no verified context; `None` when
/// the block was not recorded (an artifact from before grounding hashes, or a
/// Layer-2 cache entry that no longer exists).
pub fn previous_block(
    db: &dyn StorageBackend,
    corpus_id: &str,
    entry: &StaleEntry,
) -> Option<String> {
    let old_hash = entry.old_hash.as_deref()?;
    if old_hash.is_empty() {
        return Some(String::new());
    }
    let model = entry.old_model.clone()?;
    let entity = db.entity_get_by_id(&entry.entity_id).ok().flatten()?;
    let (entity_id, content_hash, file_shape_hash) = match &entry.chunk_id {
        Some(chunk_id) => {
            let chunk = db
                .chunk_get_by_uri(&entity.first_location.as_ref()?.uri())
                .ok()
                .flatten()?;
            (
                format!("{SUMMARY_LEVEL}:{chunk_id}"),
                hash_content(&format!("{}{old_hash}", chunk.content)),
                String::new(),
            )
        }
        None => {
            let entities = db.entity_list(corpus_id).ok()?;
            let shape = entity
                .first_location
                .as_ref()
                .and_then(|l| {
                    file_shape::file_shapes_by_uri(&entities)
                        .get(&l.uri())
                        .cloned()
                })
                .unwrap_or_default();
            (entity.id.clone(), old_hash.to_string(), shape)
        }
    };
    let artifact_kind = match entry.pass {
        StalePass::Summarize => "summary",
        StalePass::Purpose => "purpose",
        StalePass::Contract => "contract",
    };
    [false, true].into_iter().find_map(|stable_sampling| {
        let key = Layer2CacheKey {
            artifact_kind: artifact_kind.to_string(),
            entity_id: Some(entity_id.clone()),
            content_hash: content_hash.clone(),
            file_shape_hash: file_shape_hash.clone(),
            model: model.clone(),
            stable_sampling,
        };
        layer2_cache::cached_grounding_block(db, &key)
    })
}

/// What an entity's existing artifacts say about its grounding.
struct Existing {
    hash: Option<String>,
    model: String,
    generated_at: String,
}

fn classify(
    grounding: &Grounding,
    existing: &[Existing],
) -> Option<(StaleReason, Option<String>, Option<String>)> {
    let newest = existing
        .iter()
        .max_by(|a, b| a.generated_at.cmp(&b.generated_at));
    if existing
        .iter()
        .any(|a| grounding.matches_artifact(a.hash.as_deref()))
    {
        return None;
    }
    Some(match newest {
        Some(a) => (
            StaleReason::GroundingChanged,
            a.hash.clone(),
            Some(a.model.clone()),
        ),
        None => (StaleReason::NoArtifact, None, None),
    })
}

fn stale_entities(
    db: &Arc<dyn StorageBackend>,
    corpus: &Corpus,
    ctx: &GroundingContext,
    filter: &EntityFilter,
    entities: &[Entity],
    pass: StalePass,
    out: &mut Vec<StaleEntry>,
) -> anyhow::Result<()> {
    let mut by_entity: HashMap<String, Vec<Existing>> = HashMap::new();
    match pass {
        StalePass::Purpose => {
            for p in db.purpose_list(&corpus.id)? {
                by_entity.entry(p.entity_id).or_default().push(Existing {
                    hash: p.grounding_hash,
                    model: p.model,
                    generated_at: p.generated_at,
                });
            }
        }
        _ => {
            for c in db.contract_list(&corpus.id)? {
                by_entity.entry(c.entity_id).or_default().push(Existing {
                    hash: c.grounding_hash,
                    model: c.model,
                    generated_at: c.generated_at,
                });
            }
        }
    }
    for entity in entities
        .iter()
        .filter(|e| ENTITY_KINDS.contains(&e.kind.as_str()))
        .filter(|e| filter.matches(e, db.as_ref()))
    {
        // The passes skip entities without source.
        let Some(content) = entity
            .first_location
            .as_ref()
            .and_then(|l| db.chunk_get_by_uri(&l.uri()).ok().flatten())
            .map(|c| c.content)
        else {
            continue;
        };
        let grounding = ctx.build_for(entity, &content)?;
        let existing = by_entity.get(&entity.id).map(Vec::as_slice).unwrap_or(&[]);
        if let Some((reason, old_hash, old_model)) = classify(&grounding, existing) {
            out.push(StaleEntry {
                pass,
                entity_id: entity.id.clone(),
                entity_name: entity.canonical_name.clone(),
                reason,
                old_hash,
                old_model,
                chunk_id: None,
                grounding,
            });
        }
    }
    Ok(())
}

fn stale_summaries(
    db: &Arc<dyn StorageBackend>,
    corpus: &Corpus,
    ctx: &GroundingContext,
    filter: &EntityFilter,
    out: &mut Vec<StaleEntry>,
) -> anyhow::Result<()> {
    for chunk in db
        .chunk_list(&corpus.id)?
        .into_iter()
        .filter(|c| c.kind == SUMMARY_LEVEL)
        .filter(|c| {
            filter.is_all() || filter.matches_location(&corpus.id, &c.location.uri(), db.as_ref())
        })
    {
        let Some(entity) = db
            .entities_at_location(&corpus.id, &chunk.location.uri())?
            .into_iter()
            .find(|e| e.kind == "function")
        else {
            continue;
        };
        let grounding = ctx.build_for(&entity, &chunk.content)?;
        // Like the pass, any existing summary of the chunk counts.
        let existing: Vec<Existing> = db
            .summary_get(&corpus.id, &SummaryTargetKind::Chunk, &chunk.id)?
            .into_iter()
            .map(|s| Existing {
                hash: s.grounding_hash,
                model: s.model,
                generated_at: s.generated_at,
            })
            .collect();
        if let Some((reason, old_hash, old_model)) = classify(&grounding, &existing) {
            out.push(StaleEntry {
                pass: StalePass::Summarize,
                entity_id: entity.id.clone(),
                entity_name: entity.canonical_name.clone(),
                reason,
                old_hash,
                old_model,
                chunk_id: Some(chunk.id.clone()),
                grounding,
            });
        }
    }
    Ok(())
}
