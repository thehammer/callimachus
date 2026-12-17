use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use callimachus_llm::{LlmProvider, model_tier};
use uuid::Uuid;

use crate::{
    adapter::SourceAdapter,
    indexing::model_tier::{ModelTier, ModelTierRouter, RoutingInputs},
    storage::{StorageBackend, run_log::PassStats},
    types::provenance::Provenance,
    types::{Corpus, Layer2CacheKey, Summary, SummaryTargetKind, chunk::hash_content},
};

use super::{
    grounding::{Grounding, GroundingContext, GroundingMode},
    layer2_cache,
    pipeline::IndexOptions,
    quota::quota_reason,
};

pub async fn run(
    db: Arc<dyn StorageBackend>,
    corpus: &Corpus,
    adapter: Arc<dyn SourceAdapter>,
    llm_haiku: Arc<dyn LlmProvider>,
    llm_sonnet: Arc<dyn LlmProvider>,
    llm_opus: Arc<dyn LlmProvider>,
    opts: &IndexOptions,
) -> anyhow::Result<PassStats> {
    let mut stats = PassStats::default();
    let router = ModelTierRouter::new(&opts.tier_config);
    let mut tier_counts = [0u64; 3]; // [haiku, sonnet, opus]

    let mut all_chunks = db.chunk_list(&corpus.id)?;

    let grounding_ctx = GroundingContext::load(
        Arc::clone(&db),
        corpus,
        Arc::clone(&adapter),
        opts.grounding,
    )?;
    let grounded = grounding_ctx.mode != GroundingMode::None;

    // Skip chunks whose source file is unchanged according to the manifest.
    if let Some(m) = opts.change_manifest.as_ref() {
        // Also keep chunks with no summary yet (left over from a stopped run),
        // and, with grounding on, function chunks: a changed fact makes their
        // summary stale without touching the file.
        all_chunks.retain(|c| {
            m.is_dirty_for_chunk(c)
                || (grounded && c.kind == "function")
                || db
                    .summary_get(&corpus.id, &SummaryTargetKind::Chunk, &c.id)
                    .ok()
                    .flatten()
                    .is_none()
        });
    }

    let levels = adapter.summary_levels();
    let filter = opts
        .entity_filter
        .clone()
        .resolved(&corpus.id, db.as_ref())?;
    // Chunk ids chosen by the entity filter, accumulated level by level so a
    // parent is selected when any of its children is.
    let mut selected: HashSet<String> = HashSet::new();
    // In an estimate run nothing is written, so summaries the run "produces"
    // are kept here for the upper levels to read.
    let mut estimated: HashMap<String, Summary> = HashMap::new();

    tracing::info!(
        "[summarize] {} levels declared by adapter: {:?}",
        levels.len(),
        levels
    );

    // ── Level-by-level summaries ──────────────────────────────────────────────
    for (level_idx, &level_kind) in levels.iter().enumerate() {
        let level_chunks: Vec<_> = all_chunks
            .iter()
            .filter(|c| c.kind == level_kind)
            .filter(|c| {
                if filter.is_all() {
                    return true;
                }
                let child_selected = level_idx > 0
                    && all_chunks.iter().any(|ch| {
                        ch.kind == levels[level_idx - 1]
                            && ch.parent_path.as_deref() == Some(&c.location.path)
                            && selected.contains(&ch.id)
                    });
                child_selected
                    || filter.matches_location(&corpus.id, &c.location.uri(), db.as_ref())
            })
            .collect();
        selected.extend(level_chunks.iter().map(|c| c.id.clone()));
        let level_total = level_chunks.len() as u64;

        tracing::info!("[summarize] level '{level_kind}': {level_total} chunks");

        for (i, chunk) in level_chunks.iter().enumerate() {
            // Function chunks are grounded through the entity they define; file
            // and corpus levels stay ungrounded.
            let grounding = if level_kind == "function" {
                match function_grounding(db.as_ref(), &grounding_ctx, chunk) {
                    Ok(g) => g,
                    Err(e) => {
                        // Fail this chunk, not the pass: a changed grounding
                        // must never come from a failed read.
                        tracing::warn!("grounding for {} failed: {e}", chunk.id);
                        stats.failed += 1;
                        stats.errors.push(crate::storage::run_log::ChunkError {
                            chunk_id: chunk.id.clone(),
                            message: format!("grounding: {e}"),
                        });
                        log_progress(level_kind, i as u64 + 1, level_total);
                        continue;
                    }
                }
            } else {
                None
            };

            // Idempotent: skip if already summarized with the current grounding
            // (unless --full). A summary made with another grounding is stale.
            let mut restaled = false;
            if !opts.full
                && let Some(existing) =
                    db.summary_get(&corpus.id, &SummaryTargetKind::Chunk, &chunk.id)?
            {
                let current = grounding
                    .as_ref()
                    .is_none_or(|g| g.matches_artifact(existing.grounding_hash.as_deref()));
                if current {
                    stats.skipped += 1;
                    log_progress(level_kind, i as u64 + 1, level_total);
                    continue;
                }
                restaled = true;
            }

            // Build context from child level summaries (if this is not the first level).
            // Count child summaries for tier routing.
            let (context_chunk, child_summary_count) = if level_idx > 0 {
                let child_kind = levels[level_idx - 1];
                let children: Vec<_> = all_chunks
                    .iter()
                    .filter(|c| {
                        c.kind == child_kind
                            && c.parent_path.as_deref() == Some(&chunk.location.path)
                    })
                    .collect();
                let child_summaries: Vec<Summary> = children
                    .iter()
                    .filter_map(|child| {
                        chunk_summary(db.as_ref(), &estimated, &corpus.id, &child.id)
                    })
                    .collect();

                // A parent with a single summarized child would only restate it.
                if let ([_], [only], true) = (
                    children.as_slice(),
                    child_summaries.as_slice(),
                    adapter.reuse_single_child_summary(),
                ) {
                    let reused = Summary {
                        id: Uuid::new_v4().to_string(),
                        target_id: chunk.id.clone(),
                        depth: level_kind.to_string(),
                        generated_at: chrono::Utc::now().to_rfc3339(),
                        provenance: opts
                            .change_manifest
                            .as_ref()
                            .map(|m| Provenance::concrete(m.current_version.as_str())),
                        grounding_hash: None,
                        ..only.clone()
                    };
                    tracing::info!(
                        "[summarize] reused {child_kind} summary for {level_kind} {}",
                        chunk.id
                    );
                    if opts.estimate {
                        estimated.insert(chunk.id.clone(), reused);
                    } else if !opts.dry_run {
                        db.summary_upsert(&reused)?;
                    }
                    stats.processed += 1;
                    log_progress(level_kind, i as u64 + 1, level_total);
                    continue;
                }

                let count = child_summaries.len() as u32;
                if child_summaries.is_empty() {
                    ((*chunk).clone(), count)
                } else {
                    let mut c = (*chunk).clone();
                    c.content = child_summaries
                        .iter()
                        .enumerate()
                        .map(|(j, s)| format!("{} {}: {}", child_kind, j + 1, s.text))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    (c, count)
                }
            } else {
                ((*chunk).clone(), 0u32)
            };

            // Tier routing for chunks.
            // NOTE: Unlike entity passes, chunks lack entity-level signals (unsafe,
            // fallibility, etc.).  We derive a proxy from chunk properties:
            // body_lines ≈ content length, has_debt_markers from content scan,
            // and child_summary_count as a rough proxy for out-degree.
            // See docs/plans/tiered-model-selection.md for rationale.
            let chunk_lines = context_chunk.content.lines().count() as u32;
            let has_debt_markers = context_chunk.content.contains("FIXME")
                || context_chunk.content.contains("HACK")
                || context_chunk.content.contains("TODO");
            let chunk_routing = RoutingInputs {
                body_lines: chunk_lines,
                has_debt_markers,
                out_degree: child_summary_count,
                kind: level_kind.to_string(),
                ..RoutingInputs::default()
            };
            let tier = router.route(&chunk_routing);
            let llm: &dyn LlmProvider = match tier {
                ModelTier::Haiku => llm_haiku.as_ref(),
                ModelTier::Sonnet => llm_sonnet.as_ref(),
                ModelTier::Opus => llm_opus.as_ref(),
            };
            tier_counts[tier as usize] += 1;

            // Use the appropriate provider wrapper for make_summary.
            let llm_arc: Arc<dyn LlmProvider> = match tier {
                ModelTier::Haiku => Arc::clone(&llm_haiku),
                ModelTier::Sonnet => Arc::clone(&llm_sonnet),
                ModelTier::Opus => Arc::clone(&llm_opus),
            };

            // Layer-2 cache: a chunk summary is a deterministic function of the
            // (possibly rolled-up) input text, so we key on a hash of that
            // exact input plus depth + model. A hit skips the LLM call.
            let cache_key = Layer2CacheKey {
                artifact_kind: "summary".to_string(),
                entity_id: Some(format!("{level_kind}:{}", chunk.id)),
                content_hash: match &grounding {
                    Some(g) if !g.is_empty() => {
                        hash_content(&format!("{}{}", context_chunk.content, g.hash))
                    }
                    _ => hash_content(&context_chunk.content),
                },
                file_shape_hash: String::new(),
                model: llm.name().to_string(),
                stable_sampling: opts.stable_sampling,
            };
            let sha = opts
                .change_manifest
                .as_ref()
                .map(|m| m.current_version.as_str())
                .unwrap_or("");
            let summarized = match layer2_cache::cache_get::<CachedSummary>(db.as_ref(), &cache_key)
            {
                Ok(Some(hit)) => Ok(Some(hit.into_text())),
                Ok(None) => match summarize_with(
                    adapter.as_ref(),
                    &context_chunk,
                    llm,
                    level_kind,
                    grounding.as_ref(),
                )
                .await
                {
                    Ok(Some(text)) => {
                        let block = grounding
                            .as_ref()
                            .filter(|g| !g.is_empty())
                            .and_then(|g| g.block_opt());
                        if !opts.estimate
                            && let Err(e) = layer2_cache::cache_put(
                                db.as_ref(),
                                &cache_key,
                                &CachedSummary::new(&text, block),
                                sha,
                            )
                        {
                            tracing::warn!("summary cache_put failed for {}: {e}", chunk.id);
                        }
                        Ok(Some(text))
                    }
                    other => other,
                },
                Err(e) => Err(e),
            };

            match summarized {
                Ok(Some(text)) => {
                    if !opts.dry_run || opts.estimate {
                        let version = opts
                            .change_manifest
                            .as_ref()
                            .map(|m| m.current_version.as_str());
                        let summary = make_summary(
                            corpus,
                            chunk.id.clone(),
                            level_kind,
                            text,
                            &llm_arc,
                            version,
                            grounding.as_ref().map(|g| g.artifact_hash().to_string()),
                        );
                        if opts.estimate {
                            estimated.insert(chunk.id.clone(), summary);
                        } else {
                            db.summary_upsert(&summary)?;
                        }
                    }
                    stats.processed += 1;
                    if restaled {
                        stats.restaled += 1;
                    }
                }
                Ok(None) => {
                    stats.skipped += 1;
                }
                Err(e) if quota_reason(&e).is_some() => {
                    // Sequential pass: nothing in flight, so stop right here.
                    stats.stopped_reason = quota_reason(&e);
                    tracing::warn!("[summarize] stopping: {e}");
                    return Ok(stats);
                }
                Err(e) => {
                    tracing::warn!("{level_kind} summary failed for {}: {e}", chunk.id);
                    stats.failed += 1;
                }
            }

            log_progress(level_kind, i as u64 + 1, level_total);
        }
    }

    if stats.restaled > 0 {
        tracing::info!(
            "[summarize] re-derived {} summaries whose grounding changed",
            stats.restaled
        );
    }
    tracing::info!("{}", grounding_ctx.log_line("summarize"));

    // ── Corpus-level summary ──────────────────────────────────────────────────
    // A corpus summary describes everything, so it only runs unfiltered.
    if !filter.is_all() {
        return Ok(stats);
    }
    if !opts.full
        && db
            .summary_get(&corpus.id, &SummaryTargetKind::Corpus, &corpus.id)?
            .is_some()
    {
        stats.skipped += 1;
        return Ok(stats);
    }

    // Collect summaries from the deepest declared level (or fall back to entity descriptions).
    let top_level_summaries: Vec<String> = if let Some(&top_kind) = levels.last() {
        all_chunks
            .iter()
            .filter(|c| c.kind == top_kind)
            .filter_map(|ch| chunk_summary(db.as_ref(), &estimated, &corpus.id, &ch.id))
            .map(|s| s.text)
            .collect()
    } else {
        // No levels declared — build corpus chunk from all-chunk content.
        vec![]
    };

    let corpus_chunk_content = if !top_level_summaries.is_empty() {
        let top_kind = levels.last().copied().unwrap_or("chunk");
        top_level_summaries
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{} {}: {s}", top_kind, i + 1))
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        // Fall back to entity descriptions (covers code corpora with no declared levels).
        let entities = db.entity_list(&corpus.id)?;
        let description_lines: Vec<String> = entities
            .iter()
            .filter_map(|e| {
                e.description
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .map(|d| format!("{} ({}): {}", e.canonical_name, e.kind, d))
            })
            .collect();

        if description_lines.is_empty() {
            tracing::info!(
                "[summarize] no summaries or entity descriptions available; skipping corpus summary"
            );
            return Ok(stats);
        }

        tracing::info!(
            "[summarize] synthesizing corpus summary from {} entity descriptions",
            description_lines.len()
        );
        description_lines.join("\n")
    };

    let corpus_chunk = {
        if let Some(representative) = all_chunks.first() {
            let mut c = representative.clone();
            c.id = corpus.id.clone();
            c.kind = "corpus".to_string();
            c.content = corpus_chunk_content;
            c
        } else {
            tracing::info!("[summarize] no chunks available; skipping corpus summary");
            return Ok(stats);
        }
    };

    // Route the corpus-level summary to Sonnet (it's always a moderate-complexity task).
    let corpus_llm: &dyn LlmProvider = llm_sonnet.as_ref();
    tier_counts[ModelTier::Sonnet as usize] += 1;

    tracing::info!(
        "[summarize] tier distribution: haiku={} sonnet={} opus={}",
        tier_counts[ModelTier::Haiku as usize],
        tier_counts[ModelTier::Sonnet as usize],
        tier_counts[ModelTier::Opus as usize],
    );

    let corpus_cache_key = Layer2CacheKey {
        artifact_kind: "summary".to_string(),
        entity_id: Some(format!("corpus:{}", corpus.id)),
        content_hash: hash_content(&corpus_chunk.content),
        file_shape_hash: String::new(),
        model: corpus_llm.name().to_string(),
        stable_sampling: opts.stable_sampling,
    };
    let corpus_sha = opts
        .change_manifest
        .as_ref()
        .map(|m| m.current_version.as_str())
        .unwrap_or("");
    let corpus_summarized = match layer2_cache::cache_get::<String>(db.as_ref(), &corpus_cache_key)
    {
        Ok(Some(hit)) => Ok(Some(hit)),
        Ok(None) => match adapter.summarize(&corpus_chunk, corpus_llm, "corpus").await {
            Ok(Some(text)) => {
                if !opts.estimate
                    && let Err(e) =
                        layer2_cache::cache_put(db.as_ref(), &corpus_cache_key, &text, corpus_sha)
                {
                    tracing::warn!("corpus summary cache_put failed: {e}");
                }
                Ok(Some(text))
            }
            other => other,
        },
        Err(e) => Err(e),
    };

    match corpus_summarized {
        Ok(Some(text)) => {
            if !opts.dry_run && !opts.estimate {
                let model = corpus_llm.name().to_string();
                let tier = model_tier(&model).to_string();
                let provenance = opts
                    .change_manifest
                    .as_ref()
                    .map(|m| Provenance::concrete(m.current_version.as_str()));
                let summary = Summary {
                    id: Uuid::new_v4().to_string(),
                    corpus_id: corpus.id.clone(),
                    target_kind: SummaryTargetKind::Corpus,
                    target_id: corpus.id.clone(),
                    depth: "corpus".to_string(),
                    text,
                    model,
                    model_tier: tier,
                    generated_at: chrono::Utc::now().to_rfc3339(),
                    provenance,
                    grounding_hash: None,
                };
                db.summary_upsert(&summary)?;
            }
            stats.processed += 1;
        }
        Ok(None) => {
            stats.skipped += 1;
        }
        Err(e) if quota_reason(&e).is_some() => {
            stats.stopped_reason = quota_reason(&e);
            tracing::warn!("[summarize] stopping: {e}");
        }
        Err(e) => {
            tracing::warn!("corpus summary failed: {e}");
            stats.failed += 1;
        }
    }

    Ok(stats)
}

/// The summary for a chunk: one produced earlier in an estimate run, else stored.
fn chunk_summary(
    db: &dyn StorageBackend,
    estimated: &HashMap<String, Summary>,
    corpus_id: &str,
    chunk_id: &str,
) -> Option<Summary> {
    estimated.get(chunk_id).cloned().or_else(|| {
        db.summary_get(corpus_id, &SummaryTargetKind::Chunk, chunk_id)
            .ok()
            .flatten()
    })
}

fn log_progress(kind: &str, completed: u64, total: u64) {
    if total > 0 && completed.is_multiple_of(25) {
        tracing::info!("[summarize] {kind} {}/{} chunks", completed, total);
    }
}

fn make_summary(
    corpus: &Corpus,
    target_id: String,
    depth: &str,
    text: String,
    llm: &Arc<dyn LlmProvider>,
    version: Option<&str>,
    grounding_hash: Option<String>,
) -> Summary {
    let model = llm.name().to_string();
    let tier = model_tier(&model).to_string();
    Summary {
        id: Uuid::new_v4().to_string(),
        corpus_id: corpus.id.clone(),
        target_kind: SummaryTargetKind::Chunk,
        target_id,
        depth: depth.to_string(),
        text,
        model,
        model_tier: tier,
        generated_at: chrono::Utc::now().to_rfc3339(),
        provenance: version.map(Provenance::concrete),
        grounding_hash,
    }
}

/// A chunk summary as stored in the Layer-2 cache: bare text, or, for a
/// grounded one, the text plus the verified-context block it was derived with.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum CachedSummary {
    Text(String),
    Grounded {
        text: String,
        grounding_block: String,
    },
}

impl CachedSummary {
    fn new(text: &str, grounding_block: Option<&str>) -> Self {
        match grounding_block {
            Some(block) => Self::Grounded {
                text: text.to_string(),
                grounding_block: block.to_string(),
            },
            None => Self::Text(text.to_string()),
        }
    }

    fn into_text(self) -> String {
        match self {
            Self::Text(text) | Self::Grounded { text, .. } => text,
        }
    }
}

/// Grounding for a function chunk: that of the first `function` entity at its location.
fn function_grounding(
    db: &dyn StorageBackend,
    ctx: &GroundingContext,
    chunk: &crate::types::Chunk,
) -> anyhow::Result<Option<Grounding>> {
    let Some(entity) = db
        .entities_at_location(&chunk.corpus_id, &chunk.location.uri())?
        .into_iter()
        .find(|e| e.kind == "function")
    else {
        return Ok(None);
    };
    Ok(Some(ctx.build_for(&entity, &chunk.content)?))
}

async fn summarize_with(
    adapter: &dyn crate::adapter::SourceAdapter,
    chunk: &crate::types::Chunk,
    llm: &dyn LlmProvider,
    depth: &str,
    grounding: Option<&Grounding>,
) -> anyhow::Result<Option<String>> {
    match grounding.filter(|g| !g.is_empty()) {
        Some(g) => {
            let mut grounded = chunk.clone();
            if let Some(annotated) = &g.annotated_content {
                grounded.content = annotated.clone();
            }
            adapter
                .summarize_grounded(&grounded, llm, depth, g.block_opt())
                .await
        }
        None => adapter.summarize(chunk, llm, depth).await,
    }
}
