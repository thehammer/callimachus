use crate::corrections::CorrectionsEngine;
use crate::corrections::address;
use crate::corrections::layouts;
use crate::corrections::types::EntityLinkKind;
use crate::kb::fresh::ShownStatus;
use crate::query::collection_service::EntityLinkIndex;
use crate::query::search;
use crate::query::types::*;
use crate::storage::{EdgeDirection, StorageBackend};
use crate::types::{CorpusFreshness, Entity, Location, Scope, SummaryTargetKind, ToolResult};
use callimachus_adapter_contract::{AdapterRegistry, FieldName};
use callimachus_llm::LlmProvider;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

/// Central query service. Holds a shared storage backend.
/// All methods take `&self` and return `ToolResult<T>`.
pub struct QueryService {
    db: Arc<dyn StorageBackend>,
    /// Latest knowledge-base snapshots per corpus, keyed by input digest.
    pub(crate) kb_cache: super::kb_service::KbCache,
    /// Staleness of the latest snapshot per corpus, keyed by what it depends on.
    pub(crate) kb_stale_cache: super::kb_service::KbStaleCache,
    corrections: Option<CorrectionsEngine>,
    /// Optional embedding provider for semantic/hybrid search.
    /// When `None`, semantic and hybrid modes fall back to keyword search.
    embedder: Option<Arc<dyn LlmProvider>>,
    /// Adapters by corpus kind; used by `read` with `annotate`.
    adapters: Option<Arc<AdapterRegistry>>,
}

impl QueryService {
    pub fn new(db: Arc<dyn StorageBackend>) -> Self {
        Self {
            db,
            kb_cache: Default::default(),
            kb_stale_cache: Default::default(),
            corrections: None,
            embedder: None,
            adapters: None,
        }
    }

    /// Construct with a pre-loaded corrections engine. All entity-returning methods
    /// will apply corrections as an in-memory overlay before returning results.
    pub fn with_corrections(db: Arc<dyn StorageBackend>, corrections: CorrectionsEngine) -> Self {
        Self {
            db,
            kb_cache: Default::default(),
            kb_stale_cache: Default::default(),
            corrections: Some(corrections),
            embedder: None,
            adapters: None,
        }
    }

    /// Attach an embedding provider for semantic and hybrid search.
    pub fn with_embedder(mut self, embedder: Arc<dyn LlmProvider>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Attach the adapter registry so `read` can annotate source.
    pub fn with_adapters(mut self, adapters: Arc<AdapterRegistry>) -> Self {
        self.adapters = Some(adapters);
        self
    }

    /// Access the underlying storage backend (needed for constructing CollectionService).
    pub fn backend(&self) -> Arc<dyn StorageBackend> {
        Arc::clone(&self.db)
    }

    fn try_result<T, F: FnOnce() -> anyhow::Result<ToolResult<T>>>(&self, f: F) -> ToolResult<T> {
        match f() {
            Ok(result) => result,
            Err(e) => ToolResult::error("internal_error", e.to_string(), false),
        }
    }

    /// Build a single-corpus freshness vec from the corpora table.
    /// Always returns one entry; `last_indexed_at` is `None` when the corpus
    /// has never been indexed or does not exist.
    fn corpus_freshness_for(&self, corpus_id: &str) -> Vec<CorpusFreshness> {
        let last_indexed_at = self
            .db
            .corpus_get(corpus_id)
            .ok()
            .flatten()
            .and_then(|c| c.last_indexed_at);
        vec![CorpusFreshness {
            corpus_id: corpus_id.to_string(),
            last_indexed_at,
        }]
    }

    /// Build a freshness vec for a set of corpus IDs.
    fn corpus_freshness_for_many(&self, corpus_ids: &[String]) -> Vec<CorpusFreshness> {
        corpus_ids
            .iter()
            .map(|cid| {
                let last_indexed_at = self
                    .db
                    .corpus_get(cid)
                    .ok()
                    .flatten()
                    .and_then(|c| c.last_indexed_at);
                CorpusFreshness {
                    corpus_id: cid.clone(),
                    last_indexed_at,
                }
            })
            .collect()
    }

    // ── corpus_list ─────────────────────────────────────────────────────────

    pub fn corpus_list(&self, _input: CorpusListInput) -> ToolResult<Vec<CorpusListEntry>> {
        self.try_result(|| {
            let corpora = self.db.corpus_list()?;
            let mut entries = Vec::with_capacity(corpora.len());
            let mut freshness = Vec::with_capacity(corpora.len());
            for c in corpora {
                let chunk_count = self.db.chunk_count(&c.id).unwrap_or(0);
                let entity_count = self.db.entity_count(&c.id).unwrap_or(0);
                freshness.push(CorpusFreshness {
                    corpus_id: c.id.clone(),
                    last_indexed_at: c.last_indexed_at.clone(),
                });
                entries.push(CorpusListEntry {
                    id: c.id,
                    name: c.name,
                    kind: c.kind,
                    last_indexed: c.last_indexed_at,
                    chunk_count,
                    entity_count,
                });
            }
            Ok(ToolResult::ok(entries).with_corpus_freshness(freshness))
        })
    }

    // ── corpus_overview ──────────────────────────────────────────────────────

    pub fn corpus_overview(&self, input: CorpusOverviewInput) -> ToolResult<CorpusOverviewOutput> {
        self.try_result(|| {
            let corpus = match self.db.corpus_get(&input.corpus_id)? {
                Some(c) => c,
                None => {
                    return Ok(ToolResult::not_found(Some(vec![format!(
                        "No corpus with id '{}'",
                        input.corpus_id
                    )])));
                }
            };
            let freshness = vec![CorpusFreshness {
                corpus_id: corpus.id.clone(),
                last_indexed_at: corpus.last_indexed_at.clone(),
            }];
            let chunk_count = self.db.chunk_count(&corpus.id).unwrap_or(0);
            let entity_count = self.db.entity_count(&corpus.id).unwrap_or(0);
            let mut top_entities = self.db.entity_top(&corpus.id, 10)?;
            if let Some(engine) = &self.corrections {
                engine.apply_to_entities(&mut top_entities);
                top_entities.truncate(10);
            }
            let summary_row =
                self.db
                    .summary_get(&corpus.id, &SummaryTargetKind::Corpus, &corpus.id)?;
            let summary = self
                .corrections
                .as_ref()
                .and_then(|e| e.override_summary("corpus", &corpus.id))
                .map(str::to_string)
                .or_else(|| summary_row.map(|s| s.text));
            Ok(ToolResult::ok(CorpusOverviewOutput {
                id: corpus.id.clone(),
                name: corpus.name.clone(),
                kind: corpus.kind.clone(),
                status: corpus.status.to_string(),
                chunk_count,
                entity_count,
                last_indexed: corpus.last_indexed_at.clone(),
                top_entities,
                summary,
                platform: self
                    .platform_fact(&corpus.id)
                    .or_else(|| corpus.config.get("platform").cloned()),
                routines: config_count(&corpus.config, "functions"),
                routines_without_c: config_count(&corpus.config, "decompile_failed"),
            })
            .with_corpus_freshness(freshness))
        })
    }

    // ── search ───────────────────────────────────────────────────────────────

    pub fn search(&self, input: SearchInput) -> ToolResult<SearchOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        let embedder = self.embedder.clone();
        let db = self.db.as_ref();
        self.try_result(|| {
            let limit = input.limit.unwrap_or(20) as usize;
            let scope_ref: Option<&Scope> = input.scope.as_ref();
            let alpha = input.semantic_weight.unwrap_or(0.5).clamp(0.0, 1.0);

            let results = match &input.mode {
                SearchMode::Keyword => {
                    search::keyword_search(db, &input.corpus_id, &input.query, scope_ref, limit)?
                }
                SearchMode::Semantic => {
                    match &embedder {
                        Some(emb) if emb.supports_embeddings() => {
                            let vector = tokio::task::block_in_place(|| {
                                tokio::runtime::Handle::current()
                                    .block_on(emb.embed(&input.query))
                            });
                            match vector {
                                Ok(v) => search::semantic_search(
                                    db, &input.corpus_id, &v, scope_ref, limit,
                                )?,
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        "semantic search: embed failed; falling back to keyword"
                                    );
                                    search::keyword_search(
                                        db, &input.corpus_id, &input.query, scope_ref, limit,
                                    )?
                                }
                            }
                        }
                        _ => {
                            tracing::warn!(
                                "semantic search requested but no embedder configured; falling back to keyword"
                            );
                            search::keyword_search(
                                db, &input.corpus_id, &input.query, scope_ref, limit,
                            )?
                        }
                    }
                }
                SearchMode::Hybrid => {
                    match &embedder {
                        Some(emb) if emb.supports_embeddings() => {
                            let vector = tokio::task::block_in_place(|| {
                                tokio::runtime::Handle::current()
                                    .block_on(emb.embed(&input.query))
                            });
                            match vector {
                                Ok(v) => search::hybrid_search(
                                    db, &input.corpus_id, &input.query, &v, scope_ref, limit, alpha,
                                )?,
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        "hybrid search: embed failed; falling back to keyword"
                                    );
                                    search::keyword_search(
                                        db, &input.corpus_id, &input.query, scope_ref, limit,
                                    )?
                                }
                            }
                        }
                        _ => {
                            tracing::warn!(
                                "hybrid search requested but no embedder configured; falling back to keyword"
                            );
                            search::keyword_search(
                                db, &input.corpus_id, &input.query, scope_ref, limit,
                            )?
                        }
                    }
                }
            };

            let total = results.len();
            Ok(ToolResult::ok(SearchOutput { results, total }))
        })
        .with_corpus_freshness(freshness)
    }

    // ── entity ───────────────────────────────────────────────────────────────

    pub fn entity(&self, input: EntityInput) -> ToolResult<EntityOutput> {
        let corpus_id = input.corpus_id.clone();
        self.entity_base(input)
            .map_data(|e| self.enrich_entity(&corpus_id, e))
    }

    /// Facts anchored to the entity, reference entities linked to it, and the
    /// variants reachable from those. Best-effort: lookup failures yield empties.
    fn enrich_entity(&self, corpus_id: &str, entity: Entity) -> EntityOutput {
        let loaded;
        let engine = match &self.corrections {
            Some(e) => Some(e),
            None => {
                loaded = CorrectionsEngine::load(self.db.as_ref(), corpus_id).ok();
                loaded.as_ref()
            }
        };
        let facts = engine
            .map(|e| {
                e.facts_for_entity(&entity.id)
                    .into_iter()
                    .map(|(f, _)| EntityFact {
                        id: f.id.clone(),
                        kind: f.kind.clone(),
                        summary: f.summary.clone(),
                        confidence: f.confidence.clone(),
                        evidence: f.evidence.clone(),
                        notes: f.notes.clone(),
                        status: None,
                        stale: None,
                        observations: vec![],
                        perturbed_runs: vec![],
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut facts: Vec<EntityFact> = facts;
        let (claims, routine_status) = self.entity_statuses(corpus_id, &entity.id, &mut facts);
        let llm_artifacts = self.entity_llm_artifacts(corpus_id, &entity.id);
        let (reference, variants) = self.linked_references(engine, corpus_id, &entity.id);
        let coverage = (entity.kind == "function")
            .then(|| self.entity_coverage(corpus_id, &entity.id))
            .flatten();
        EntityOutput {
            entity,
            facts,
            reference,
            variants,
            coverage,
            claims,
            llm_artifacts,
            routine_status,
        }
    }

    /// Reference-corpus entities linked (via any collection containing
    /// `corpus_id`) to the entity, plus the variants that `affect` them.
    fn linked_references(
        &self,
        engine: Option<&CorrectionsEngine>,
        corpus_id: &str,
        entity_id: &str,
    ) -> (Vec<EntityReference>, Vec<EntityVariant>) {
        let mut reference: Vec<EntityReference> = Vec::new();
        let mut variants: Vec<EntityVariant> = Vec::new();
        let Ok(collections) = self.db.collection_list() else {
            return (reference, variants);
        };
        for collection in collections {
            let member = self
                .db
                .collection_resolve_corpus_ids(&collection.id)
                .map(|ids| ids.iter().any(|c| c == corpus_id))
                .unwrap_or(false);
            if !member {
                continue;
            }
            let Ok(corrections) = self.db.correction_list_for_collection(&collection.id) else {
                continue;
            };
            let index = EntityLinkIndex::from_corrections(&corrections);
            for (other_corpus, other_entity, _) in
                index.linked(corpus_id, entity_id, &[EntityLinkKind::References])
            {
                if other_corpus == corpus_id
                    || reference.iter().any(|r| r.entity_id == other_entity)
                {
                    continue;
                }
                let is_reference = self
                    .db
                    .corpus_get(&other_corpus)
                    .ok()
                    .flatten()
                    .is_some_and(|c| address::is_reference(&c.config));
                if !is_reference {
                    continue;
                }
                let Ok(Some(target)) = self.db.entity_get_by_id(&other_entity) else {
                    continue;
                };
                let anchored_summary = engine.and_then(|e| {
                    e.facts_for_entity(&target.id)
                        .first()
                        .map(|(f, _)| f.summary.clone())
                });
                let other_engine = CorrectionsEngine::load(self.db.as_ref(), &other_corpus).ok();
                let fact_confidence = |entity: &Entity| -> String {
                    other_engine
                        .as_ref()
                        .and_then(|e| {
                            e.facts_in_corpus(&other_corpus)
                                .into_iter()
                                .find(|(f, anchors)| {
                                    entity.kind.starts_with("fact_")
                                        && f.id == entity.canonical_name
                                        || anchors.contains(&entity.id)
                                })
                                .map(|(f, _)| f.confidence.clone())
                        })
                        .unwrap_or_else(|| "confirmed".to_string())
                };
                reference.push(EntityReference {
                    corpus_id: other_corpus.clone(),
                    entity_id: target.id.clone(),
                    name: target.canonical_name.clone(),
                    summary: anchored_summary.or_else(|| target.description.clone()),
                    confidence: fact_confidence(&target),
                });
                let edges = self
                    .db
                    .edge_get_for_entity(&target.id, EdgeDirection::Both, Some("affects"), 100)
                    .unwrap_or_default();
                for edge in edges {
                    let other = if edge.from_entity_id == target.id {
                        &edge.to_entity_id
                    } else {
                        &edge.from_entity_id
                    };
                    if let Ok(Some(v)) = self.db.entity_get_by_id(other)
                        && v.kind == "fact_variant"
                        && !variants.iter().any(|x| x.id == v.canonical_name)
                    {
                        variants.push(EntityVariant {
                            id: v.canonical_name.clone(),
                            summary: v.description.clone(),
                            confidence: fact_confidence(&v),
                        });
                    }
                }
            }
        }
        (reference, variants)
    }

    fn platform_fact(&self, corpus_id: &str) -> Option<serde_json::Value> {
        let loaded;
        let engine = match &self.corrections {
            Some(e) => e,
            None => {
                loaded = CorrectionsEngine::load(self.db.as_ref(), corpus_id).ok()?;
                &loaded
            }
        };
        engine
            .facts_in_corpus(corpus_id)
            .into_iter()
            .find(|(f, _)| f.kind == "platform")
            .map(|(f, _)| f.data.clone())
    }

    // ── list_facts ───────────────────────────────────────────────────────────

    pub fn list_facts(&self, input: ListFactsInput) -> ToolResult<ListFactsOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let required = match input.require_status.as_deref() {
                None => None,
                Some(r) => match crate::kb::Status::parse(r) {
                    Some(s) => Some(s),
                    None => {
                        return Ok(ToolResult::invalid_input(format!(
                            "require_status: unknown status `{r}` (expected verified, inferred, contradicted or open)"
                        )));
                    }
                },
            };
            let statuses = self.fact_statuses(&input.corpus_id);
            if required.is_some() && statuses.is_none() {
                return Ok(ToolResult::error(
                    "no_build",
                    format!(
                        "require_status needs a knowledge-base build of {:?}; run `calli kb build`",
                        input.corpus_id
                    ),
                    false,
                ));
            }
            let engine = CorrectionsEngine::load(self.db.as_ref(), &input.corpus_id)?;
            let facts = engine
                .facts_in_corpus(&input.corpus_id)
                .into_iter()
                .filter(|(f, _)| input.kind.as_ref().is_none_or(|k| &f.kind == k))
                .filter(|(f, _)| {
                    input
                        .topic
                        .as_ref()
                        .is_none_or(|t| f.topic.as_ref() == Some(t))
                })
                .map(|(f, a)| {
                    let (status, stale, observations) = match &statuses {
                        None => (None, None, vec![]),
                        Some(m) => match m.get(&f.id) {
                            Some(st) => (Some(st.status), st.stale.clone(), st.observations.clone()),
                            // Imported after the build: nothing was checked.
                            None => (
                                Some(ShownStatus::Stale),
                                Some("the fact was added after the build".to_string()),
                                vec![],
                            ),
                        },
                    };
                    match (required, status) {
                        (Some(r), Some(st)) if ShownStatus::from(r) != st => FactItem::Refused {
                            refused: RefusedFact {
                                fact: f.id.clone(),
                                status: st,
                                reason: stale.map(|r| crate::kb::fresh::stale_line(&f.id, &r)),
                            },
                        },
                        _ => FactItem::Listed(Box::new(ListedFact {
                            fact: f.clone(),
                            anchors: a.to_vec(),
                            status,
                            stale,
                            observations,
                        })),
                    }
                })
                .collect();
            Ok(ToolResult::ok(ListFactsOutput { facts }))
        })
        .with_corpus_freshness(freshness)
    }

    pub(crate) fn entity_base(&self, input: EntityInput) -> ToolResult<Entity> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            // Resolve the requested id through merge corrections before DB lookup.
            let resolved_id = self
                .corrections
                .as_ref()
                .map(|e| e.resolve_entity_id(&input.name_or_id).to_string())
                .unwrap_or_else(|| input.name_or_id.clone());

            // Try by (resolved) ID first.
            if let Some(e) = self.db.entity_get_by_id(&resolved_id)? {
                let mut entities = vec![e];
                if let Some(engine) = &self.corrections {
                    engine.apply_to_entities(&mut entities);
                }
                if let Some(e) = entities.into_iter().next() {
                    return Ok(ToolResult::ok(e));
                }
            }
            // A fact id resolves to the entities it is anchored to.
            if let Some(engine) = &self.corrections {
                let mut anchored = Vec::new();
                for id in engine.anchors_for_fact(&input.corpus_id, &input.name_or_id) {
                    if let Some(e) = self.db.entity_get_by_id(&id)? {
                        anchored.push(e);
                    }
                }
                if anchored.len() == 1 {
                    engine.apply_to_entities(&mut anchored);
                    return Ok(ToolResult::ok(anchored.remove(0)));
                }
                // A layout alias (`obj.x`) names the field entity of each base.
                let mut fields = Vec::new();
                for id in engine.anchors_for_layout_field(&input.corpus_id, &input.name_or_id) {
                    if let Some(e) = self.db.entity_get_by_id(&id)? {
                        fields.push(e);
                    }
                }
                match fields.len() {
                    0 => {}
                    1 => {
                        engine.apply_to_entities(&mut fields);
                        return Ok(ToolResult::ok(fields.remove(0)));
                    }
                    _ => {
                        let candidates = fields.iter().map(|e| e.canonical_name.clone()).collect();
                        return Ok(ToolResult::ambiguous(candidates));
                    }
                }
            }
            // Try by name.
            let mut matches = self
                .db
                .entity_find_by_name(&input.corpus_id, &input.name_or_id)?;
            if let Some(engine) = &self.corrections {
                engine.apply_to_entities(&mut matches);
            }
            // Exact (case-insensitive) canonical-name or alias matches outrank
            // substring matches: `0xc0000` must not shadow `0xc00004`.
            let needle = input.name_or_id.to_lowercase();
            let exact: Vec<Entity> = matches
                .iter()
                .filter(|e| {
                    e.canonical_name.to_lowercase() == needle
                        || e.aliases.iter().any(|a| a.to_lowercase() == needle)
                })
                .cloned()
                .collect();
            if !exact.is_empty() {
                matches = exact;
            }
            // Apply kind filter or tie-break heuristic.
            let matches = if let Some(ref k) = input.kind {
                // Explicit kind filter: retain only entities of the requested kind.
                matches
                    .into_iter()
                    .filter(|e| e.kind == *k)
                    .collect::<Vec<_>>()
            } else if matches.len() > 1 {
                // Tie-break: if exactly one non-file entity exists, prefer it.
                let non_file: Vec<_> = matches
                    .iter()
                    .filter(|e| e.kind != "file")
                    .cloned()
                    .collect();
                if non_file.len() == 1 {
                    non_file
                } else {
                    matches
                }
            } else {
                matches
            };

            match matches.len() {
                0 => {
                    // Fuzzy suggestions via entity list filter.
                    let suggestions = self.fuzzy_entity_names(&input.corpus_id, &input.name_or_id);
                    Ok(ToolResult::not_found(Some(suggestions)))
                }
                1 => Ok(ToolResult::ok(matches.into_iter().next().unwrap())),
                _ => {
                    let candidates = matches.iter().map(|e| e.canonical_name.clone()).collect();
                    Ok(ToolResult::ambiguous(candidates))
                }
            }
        })
        .with_corpus_freshness(freshness)
    }

    // ── entity_edges ─────────────────────────────────────────────────────────

    pub fn entity_edges(&self, input: EntityEdgesInput) -> ToolResult<EntityEdgesOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let direction = match EdgeDirection::from_str(&input.direction) {
                Ok(d) => d,
                Err(e) => {
                    return Ok(ToolResult::invalid_input(format!(
                        "invalid direction '{}': {}",
                        input.direction, e
                    )));
                }
            };
            let limit = input.limit.unwrap_or(50) as usize;
            let kind = input.kind.as_deref();
            // A layout alias (`obj.x`) stands for the field entity of each base.
            let ids = match (
                &self.corrections,
                self.db.entity_get_by_id(&input.entity_id)?,
            ) {
                (Some(engine), None) => {
                    let ids = engine.anchors_for_layout_field(&input.corpus_id, &input.entity_id);
                    if ids.is_empty() {
                        vec![input.entity_id.clone()]
                    } else {
                        ids
                    }
                }
                _ => vec![input.entity_id.clone()],
            };
            let mut edges = Vec::new();
            for id in &ids {
                edges.extend(self.db.edge_get_for_entity(id, direction, kind, limit)?);
            }
            edges.truncate(limit);
            let count = edges.len();
            let observed = ids
                .iter()
                .find_map(|id| self.edges_observed(&input.corpus_id, id));
            Ok(ToolResult::ok(EntityEdgesOutput {
                entity_id: input.entity_id,
                edges,
                count,
                observed,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    // ── entity_meet ──────────────────────────────────────────────────────────

    pub fn entity_meet(&self, input: EntityMeetInput) -> ToolResult<EntityMeetOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            // Resolve entity A.
            let id_a = match self.resolve_entity_id(&input.corpus_id, &input.entity_a)? {
                Some(id) => id,
                None => {
                    return Ok(ToolResult::not_found(Some(vec![format!(
                        "Entity '{}' not found",
                        input.entity_a
                    )])));
                }
            };
            // Resolve entity B.
            let id_b = match self.resolve_entity_id(&input.corpus_id, &input.entity_b)? {
                Some(id) => id,
                None => {
                    return Ok(ToolResult::not_found(Some(vec![format!(
                        "Entity '{}' not found",
                        input.entity_b
                    )])));
                }
            };

            // Find all location_uris for entity A.
            let locs_a = self.db.edge_location_uris_for_entity(&id_a)?;
            // Find all location_uris for entity B.
            let locs_b = self.db.edge_location_uris_for_entity(&id_b)?;

            // Intersect.
            let set_b: HashSet<&str> = locs_b.iter().map(|s| s.as_str()).collect();
            let mut common: Vec<String> = locs_a
                .into_iter()
                .filter(|l| set_b.contains(l.as_str()))
                .collect();

            if common.is_empty() {
                return Ok(ToolResult::not_found(Some(vec![format!(
                    "Entities '{}' and '{}' do not co-occur in any chunk",
                    input.entity_a, input.entity_b
                )])));
            }

            // Lexicographic sort → first is minimum.
            common.sort_unstable();

            let count = common.len() as u32;
            let first_uri = common[0].clone();
            let first_co_occurrence = Location::parse(&first_uri).unwrap_or_else(|_| Location {
                corpus_id: input.corpus_id.clone(),
                path: first_uri.clone(),
            });

            let all: Vec<Location> = common
                .into_iter()
                .map(|uri| {
                    Location::parse(&uri).unwrap_or_else(|_| Location {
                        corpus_id: input.corpus_id.clone(),
                        path: uri.clone(),
                    })
                })
                .collect();

            Ok(ToolResult::ok(EntityMeetOutput {
                first_co_occurrence,
                all,
                count,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    // ── read ─────────────────────────────────────────────────────────────────

    pub fn read(&self, input: ReadInput) -> ToolResult<ReadOutput> {
        self.try_result(|| {
            let chunk = match self.db.chunk_get_by_uri(&input.location)? {
                Some(c) => c,
                None => {
                    return Ok(ToolResult::not_found(Some(vec![format!(
                        "No chunk at location '{}'",
                        input.location
                    )])));
                }
            };

            let corpus_id = &chunk.corpus_id;
            let uri = chunk.location.uri();
            let freshness = vec![CorpusFreshness {
                corpus_id: corpus_id.clone(),
                last_indexed_at: self
                    .db
                    .corpus_get(corpus_id)?
                    .and_then(|c| c.last_indexed_at),
            }];

            // Summary: look up in summary_store; let corrections override if set.
            let db_summary = self
                .db
                .summary_get(corpus_id, &SummaryTargetKind::Chunk, &uri)?
                .map(|s| s.text);
            let summary = self
                .corrections
                .as_ref()
                .and_then(|e| e.override_summary("chunk", &uri))
                .map(str::to_string)
                .or(db_summary);

            // Content: only if depth=Full.
            let mut content = match input.depth {
                ReadDepth::Full => Some(chunk.content.clone()),
                _ => None,
            };

            // Entities present: entities whose first or last location is this URI.
            let mut entities_present = self.db.entities_at_location(corpus_id, &uri)?;
            if input.annotate
                && let Some(text) = &content
            {
                content = Some(self.annotated(&chunk, &entities_present, text));
            }
            if let Some(engine) = &self.corrections {
                engine.apply_to_entities(&mut entities_present);
            }

            // Child locations: chunks whose parent_path = this URI.
            let child_locations = self.db.chunk_children_by_uri(corpus_id, &uri)?;

            Ok(ToolResult::ok(ReadOutput {
                location: chunk.location.clone(),
                kind: chunk.kind.clone(),
                summary,
                content,
                entities_present,
                child_locations,
                start_line: chunk.start_line,
                end_line: chunk.end_line,
            })
            .with_corpus_freshness(freshness))
        })
    }

    /// `content` with struct fields named after the corpus's layouts. Returns
    /// `content` unchanged when there is no adapter, language or layout.
    fn annotated(&self, chunk: &crate::types::Chunk, entities: &[Entity], content: &str) -> String {
        let (Some(adapters), Some(language)) = (&self.adapters, chunk.language.as_deref()) else {
            return content.to_string();
        };
        let Some(adapter) = self
            .db
            .corpus_get(&chunk.corpus_id)
            .ok()
            .flatten()
            .and_then(|c| adapters.get(&c.kind))
        else {
            return content.to_string();
        };
        let loaded;
        let engine = match &self.corrections {
            Some(e) => e,
            None => match CorrectionsEngine::load(self.db.as_ref(), &chunk.corpus_id) {
                Ok(e) => {
                    loaded = e;
                    &loaded
                }
                Err(_) => return content.to_string(),
            },
        };
        let mut fields: Vec<FieldName> = Vec::new();
        let mut functions = entities.iter().filter(|e| e.kind == "function").peekable();
        // No function entity: only layouts that apply to every function.
        let names: Vec<&str> = if functions.peek().is_some() {
            functions.map(|e| e.canonical_name.as_str()).collect()
        } else {
            vec![""]
        };
        for name in names {
            for f in layouts::field_names_for_corpus(engine, &chunk.corpus_id, name) {
                if !fields.contains(&f) {
                    fields.push(f);
                }
            }
        }
        adapter.annotate_source(content, language, &fields)
    }

    // ── summarize ────────────────────────────────────────────────────────────

    pub fn summarize(&self, input: SummarizeInput) -> ToolResult<SummarizeOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let (target_kind, target_id) = match &input.target {
                SummarizeTarget::Corpus => (SummaryTargetKind::Corpus, input.corpus_id.clone()),
                SummarizeTarget::Entity { entity_id } => {
                    (SummaryTargetKind::Entity, entity_id.clone())
                }
                SummarizeTarget::Location { location } => {
                    (SummaryTargetKind::Chunk, location.clone())
                }
                SummarizeTarget::Range { from, to: _ } => {
                    // For range, use the 'from' location as the target_id with kind=range.
                    (SummaryTargetKind::Range, from.clone())
                }
            };

            let target_kind_str = target_kind.to_string();
            // Check for an operator edit_summary correction first.
            if let Some(override_text) = self
                .corrections
                .as_ref()
                .and_then(|e| e.override_summary(&target_kind_str, &target_id))
            {
                return Ok(ToolResult::ok(SummarizeOutput {
                    text: override_text.to_string(),
                    generated_at: String::new(),
                    model: None,
                }));
            }

            match self
                .db
                .summary_get(&input.corpus_id, &target_kind, &target_id)?
            {
                Some(s) => Ok(ToolResult::ok(SummarizeOutput {
                    text: s.text,
                    generated_at: s.generated_at,
                    model: Some(s.model),
                })),
                None => Ok(ToolResult::not_found(Some(vec![
                    "Run `calli index <corpus_id> --pass=summarize` to generate summaries"
                        .to_string(),
                ]))),
            }
        })
        .with_corpus_freshness(freshness)
    }

    // ── related ──────────────────────────────────────────────────────────────

    pub fn related(&self, input: RelatedInput) -> ToolResult<RelatedOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            // Get entity set for the target chunk.
            let target_entity_ids: HashSet<String> = self
                .db
                .edge_entity_ids_at_location(&input.location)?
                .into_iter()
                .collect();
            if target_entity_ids.is_empty() {
                return Ok(ToolResult::ok(RelatedOutput { items: vec![] }));
            }

            // Get all chunks in the corpus.
            let corpus_id = input.corpus_id.as_str();
            let all_chunks = self.db.chunk_list(corpus_id)?;
            let limit = input.limit.unwrap_or(10) as usize;

            let mut scored: Vec<(f32, String)> = Vec::new();
            for chunk in &all_chunks {
                if chunk.location.uri() == input.location {
                    continue;
                }
                let chunk_uri = chunk.location.uri();
                let chunk_entity_ids: HashSet<String> = self
                    .db
                    .edge_entity_ids_at_location(&chunk_uri)?
                    .into_iter()
                    .collect();
                let score = jaccard(&target_entity_ids, &chunk_entity_ids);
                if score > 0.0 {
                    scored.push((score, chunk_uri));
                }
            }

            // Sort by score descending.
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            scored.truncate(limit);

            let items = scored
                .into_iter()
                .map(|(score, uri)| {
                    let location = Location::parse(&uri).unwrap_or_else(|_| Location {
                        corpus_id: corpus_id.to_string(),
                        path: uri.clone(),
                    });
                    RelatedItem {
                        location,
                        relationship: "shared_entities".to_string(),
                        score,
                    }
                })
                .collect();

            Ok(ToolResult::ok(RelatedOutput { items }))
        })
        .with_corpus_freshness(freshness)
    }

    // ── chapter_summary (composite) ──────────────────────────────────────────

    pub fn chapter_summary(&self, input: ChapterSummaryInput) -> ToolResult<ReadOutput> {
        let uri = self.try_result(|| {
            let uri = self.resolve_chapter_uri(&input.corpus_id, &input.chapter)?;
            Ok(ToolResult::ok(uri))
        });

        let uri_opt = match uri {
            ToolResult::Ok(s) => s.data,
            other => {
                return match other {
                    ToolResult::Err(e) => ToolResult::Err(e),
                    ToolResult::Ok(_) => unreachable!(),
                };
            }
        };

        match uri_opt {
            Some(location) => self.read(ReadInput {
                corpus_id: Some(input.corpus_id),
                location,
                depth: ReadDepth::Summary,
                annotate: false,
            }),
            None => ToolResult::not_found(Some(vec![format!(
                "Chapter '{}' not found in corpus '{}'",
                input.chapter, input.corpus_id
            )])),
        }
    }

    // ── character_profile (composite) ────────────────────────────────────────

    pub fn character_profile(
        &self,
        input: CharacterProfileInput,
    ) -> ToolResult<CharacterProfileOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        // Step 1: look up the entity.
        let entity = match self.entity(EntityInput {
            corpus_id: input.corpus_id.clone(),
            name_or_id: input.name.clone(),
            kind: None,
        }) {
            ToolResult::Ok(s) => s.data,
            other => {
                return match other {
                    ToolResult::Err(e) => ToolResult::Err(e),
                    ToolResult::Ok(_) => unreachable!(),
                };
            }
        };

        // Step 2: get all edges.
        let edges_result = self.entity_edges(EntityEdgesInput {
            corpus_id: input.corpus_id.clone(),
            entity_id: entity.id.clone(),
            direction: "both".to_string(),
            kind: None,
            limit: Some(100),
        });
        let edges = match edges_result {
            ToolResult::Ok(s) => s.data.edges,
            _ => vec![],
        };

        // Step 3: get entity summary (best-effort).
        let summary = match self.summarize(SummarizeInput {
            corpus_id: input.corpus_id.clone(),
            target: SummarizeTarget::Entity {
                entity_id: entity.id.clone(),
            },
        }) {
            ToolResult::Ok(s) => Some(s.data.text),
            _ => None,
        };

        ToolResult::ok(CharacterProfileOutput {
            entity: entity.entity,
            edges,
            summary,
        })
        .with_corpus_freshness(freshness)
    }

    // ── find_scene (composite) ───────────────────────────────────────────────

    pub fn find_scene(&self, input: FindSceneInput) -> ToolResult<FindSceneOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        // Step 1: entity_meet → first co-occurrence.
        let meet = match self.entity_meet(EntityMeetInput {
            corpus_id: input.corpus_id.clone(),
            entity_a: input.entity_a.clone(),
            entity_b: input.entity_b.clone(),
        }) {
            ToolResult::Ok(s) => s.data,
            other => {
                return match other {
                    ToolResult::Err(e) => ToolResult::Err(e),
                    ToolResult::Ok(_) => unreachable!(),
                };
            }
        };

        // Step 2: read the scene at that location.
        let read_out = match self.read(ReadInput {
            corpus_id: Some(input.corpus_id),
            location: meet.first_co_occurrence.uri(),
            depth: ReadDepth::Full,
            annotate: false,
        }) {
            ToolResult::Ok(s) => s.data,
            other => {
                return match other {
                    ToolResult::Err(e) => ToolResult::Err(e),
                    ToolResult::Ok(_) => unreachable!(),
                };
            }
        };

        ToolResult::ok(FindSceneOutput {
            location: read_out.location,
            content: read_out.content.unwrap_or_default(),
            entities_present: read_out.entities_present,
        })
        .with_corpus_freshness(freshness)
    }

    // ── private helpers ──────────────────────────────────────────────────────

    /// Attempt to resolve an entity name/id to a canonical entity ID.
    fn resolve_entity_id(
        &self,
        corpus_id: &str,
        name_or_id: &str,
    ) -> anyhow::Result<Option<String>> {
        if let Some(e) = self.db.entity_get_by_id(name_or_id)? {
            return Ok(Some(e.id));
        }
        let matches = self.db.entity_find_by_name(corpus_id, name_or_id)?;
        Ok(matches.into_iter().next().map(|e| e.id))
    }

    /// Fuzzy entity name suggestions (in-memory LIKE filter).
    fn fuzzy_entity_names(&self, corpus_id: &str, query: &str) -> Vec<String> {
        let pattern = query.to_lowercase();
        self.db
            .entity_list(corpus_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.canonical_name.to_lowercase().contains(&pattern))
            .take(5)
            .map(|e| e.canonical_name)
            .collect()
    }

    /// Resolve a chapter descriptor ("3", "Three", or title) to a location URI.
    fn resolve_chapter_uri(
        &self,
        corpus_id: &str,
        chapter: &str,
    ) -> anyhow::Result<Option<String>> {
        // Try as integer chapter number.
        if let Ok(n) = chapter.trim().parse::<u32>() {
            let uri = format!("calli://{}/ch/{}", corpus_id, n);
            if self.db.chunk_get_by_uri(&uri)?.is_some() {
                return Ok(Some(uri));
            }
        }

        // Try ordinal words (one..twenty).
        if let Some(n) = word_to_chapter_number(chapter) {
            let uri = format!("calli://{}/ch/{}", corpus_id, n);
            if self.db.chunk_get_by_uri(&uri)?.is_some() {
                return Ok(Some(uri));
            }
        }

        // Fuzzy title match via FTS.
        let results = self.db.fts_search(corpus_id, chapter, 5)?;
        for r in &results {
            if let Some(chunk) = self.db.chunk_get_by_uri(&r.location_uri)?
                && chunk.kind == "chapter"
            {
                return Ok(Some(r.location_uri.clone()));
            }
        }

        Ok(None)
    }

    // ── Phase 12 query methods ────────────────────────────────────────────────

    /// Retrieve the contract and purpose for a specific entity.
    pub fn entity_contracts(
        &self,
        input: EntityContractsInput,
    ) -> ToolResult<EntityContractsOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let contract = match self.db.contract_get(&input.corpus_id, &input.entity_id)? {
                Some(c) => c,
                None => {
                    return Ok(ToolResult::not_found(Some(vec![format!(
                        "No contract for entity '{}'",
                        input.entity_id
                    )])));
                }
            };
            let purpose = self
                .db
                .purpose_get(&input.corpus_id, &input.entity_id)
                .ok()
                .flatten();
            let verified_by = self
                .db
                .edge_get_for_entity(
                    &input.entity_id,
                    EdgeDirection::Inbound,
                    Some("verified_by"),
                    100,
                )
                .unwrap_or_default();
            Ok(ToolResult::ok(EntityContractsOutput {
                entity_id: input.entity_id,
                contract,
                purpose,
                verified_by,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// Find entities whose contracts signal inconsistency or technical debt.
    pub fn find_inconsistencies(
        &self,
        input: FindInconsistenciesInput,
    ) -> ToolResult<FindInconsistenciesOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let contracts = self.db.contract_list_inconsistencies(&input.corpus_id)?;
            let count = contracts.len();
            Ok(ToolResult::ok(FindInconsistenciesOutput {
                contracts,
                count,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// Find entities with no inbound `calls` edges (potentially unreachable code).
    pub fn find_unreachable(
        &self,
        input: FindUnreachableInput,
    ) -> ToolResult<FindUnreachableOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let entities = self.db.entities_without_inbound_calls(&input.corpus_id)?;
            let count = entities.len();
            Ok(ToolResult::ok(FindUnreachableOutput { entities, count }))
        })
        .with_corpus_freshness(freshness)
    }

    /// List corpus-level architectural themes, optionally with their edge sets.
    pub fn corpus_themes(&self, input: CorpusThemesInput) -> ToolResult<CorpusThemesOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let themes = self.db.theme_list(&input.corpus_id)?;
            let include = input.include_edges.unwrap_or(false);

            let mut upheld_by = Vec::new();
            let mut violated_by = Vec::new();

            if include {
                for theme in &themes {
                    let up = self
                        .db
                        .edge_get_for_entity(
                            &theme.id,
                            EdgeDirection::Inbound,
                            Some("upheld_by"),
                            200,
                        )
                        .unwrap_or_default();
                    upheld_by.extend(up);

                    let viol = self
                        .db
                        .edge_get_for_entity(
                            &theme.id,
                            EdgeDirection::Inbound,
                            Some("violated_by"),
                            200,
                        )
                        .unwrap_or_default();
                    violated_by.extend(viol);
                }
            }

            Ok(ToolResult::ok(CorpusThemesOutput {
                themes,
                upheld_by,
                violated_by,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// Find entities with no inbound `verified_by` edges (no test coverage).
    pub fn entities_without_tests(
        &self,
        input: EntitiesWithoutTestsInput,
    ) -> ToolResult<EntitiesWithoutTestsOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let entities = self.db.entities_without_verified_by(&input.corpus_id)?;
            let count = entities.len();
            Ok(ToolResult::ok(EntitiesWithoutTestsOutput {
                entities,
                count,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// Assemble a narrative explanation of a component via BFS on `calls` edges.
    /// No LLM calls — pure retrieval and assembly from pre-indexed data.
    pub fn explain_component(
        &self,
        input: ExplainComponentInput,
    ) -> ToolResult<ExplainComponentOutput> {
        let freshness = self.corpus_freshness_for(&input.corpus_id);
        self.try_result(|| {
            let mut max_depth = input.max_depth.unwrap_or(3);

            // A topic (given, or a module prefix that names no entity but a
            // topic of the knowledge base) explains that topic's routines.
            let mut topic_routines: Vec<String> = Vec::new();
            if let Some(t) = &input.topic {
                topic_routines = self.kb_topic_routines(&input.corpus_id, t);
            } else if input.entity_id.is_none()
                && let Some(prefix) = &input.module_prefix
                && self
                    .db
                    .entity_find_by_name(&input.corpus_id, prefix)?
                    .is_empty()
            {
                topic_routines = self.kb_topic_routines(&input.corpus_id, prefix);
            }

            // Seed entities.
            let seeds: Vec<Entity> = if !topic_routines.is_empty() {
                max_depth = input.max_depth.unwrap_or(0);
                topic_routines
                    .iter()
                    .filter_map(|id| self.db.entity_get_by_id(id).ok().flatten())
                    .collect()
            } else if input.topic.is_some() {
                Vec::new()
            } else if let Some(eid) = &input.entity_id {
                self.db
                    .entity_get_by_id(eid)?
                    .map(|e| vec![e])
                    .unwrap_or_default()
            } else if let Some(prefix) = &input.module_prefix {
                self.db.entity_find_by_name(&input.corpus_id, prefix)?
            } else {
                return Ok(ToolResult::error(
                    "invalid_input",
                    "provide entity_id or module_prefix",
                    false,
                ));
            };

            if seeds.is_empty() {
                return Ok(ToolResult::not_found(Some(vec![
                    "No seed entity found".to_string(),
                ])));
            }

            // BFS.
            let mut visited_ids: HashSet<String> = HashSet::new();
            let mut queue: std::collections::VecDeque<(Entity, u8)> =
                seeds.into_iter().map(|e| (e, 0u8)).collect();
            let mut nodes: Vec<ExplainNode> = Vec::new();

            while let Some((entity, depth)) = queue.pop_front() {
                if visited_ids.contains(&entity.id) {
                    continue;
                }
                visited_ids.insert(entity.id.clone());

                // Collect purpose + summary + blocks.
                let purpose_text = self
                    .db
                    .purpose_get(&input.corpus_id, &entity.id)
                    .ok()
                    .flatten()
                    .map(|p| p.purpose);

                let summary_text = self
                    .db
                    .summary_get(&input.corpus_id, &SummaryTargetKind::Entity, &entity.id)
                    .ok()
                    .flatten()
                    .map(|s| s.text);

                let blocks: Vec<ExplainBlock> = self
                    .db
                    .block_list_for_entity(&entity.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| ExplainBlock {
                        label: b.label,
                        description: b.description,
                    })
                    .collect();

                nodes.push(ExplainNode {
                    entity_id: entity.id.clone(),
                    name: entity.canonical_name.clone(),
                    kind: entity.kind.clone(),
                    purpose: purpose_text,
                    summary: summary_text,
                    blocks,
                    depth,
                });

                // Expand outbound `calls` edges if depth allows.
                if depth < max_depth {
                    let callees = self
                        .db
                        .edge_get_for_entity(&entity.id, EdgeDirection::Outbound, Some("calls"), 50)
                        .unwrap_or_default();

                    for edge in callees {
                        if let Ok(Some(callee)) = self.db.entity_get_by_id(&edge.to_entity_id)
                            && !visited_ids.contains(&callee.id)
                        {
                            queue.push_back((callee, depth + 1));
                        }
                    }
                }
            }

            // Assemble narrative — prepend Diegesis header using seed entity's name.
            let seed_name = nodes
                .first()
                .map(|n| n.name.as_str())
                .unwrap_or("Component");
            let mut narrative = format!("# Diegesis of {seed_name}\n\n");
            for node in &nodes {
                let indent = "  ".repeat(node.depth as usize);
                narrative.push_str(&format!("{indent}## {} (`{}`)\n", node.name, node.kind));
                // LLM artifacts are never verified: always tagged inferred.
                if let Some(p) = &node.purpose {
                    narrative.push_str(&format!("{indent}{p} (inferred)\n"));
                }
                if let Some(s) = &node.summary {
                    narrative.push_str(&format!("{indent}{s} (inferred)\n"));
                }
                for (i, b) in node.blocks.iter().enumerate() {
                    narrative.push_str(&format!(
                        "{indent}  {}. {}: {}\n",
                        i + 1,
                        b.label,
                        b.description
                    ));
                }
                narrative.push('\n');
            }

            let ids: Vec<String> = nodes.iter().map(|n| n.entity_id.clone()).collect();
            let kb = self.explain_kb(&input.corpus_id, &ids);
            if let Some(kb) = &kb {
                narrative.push_str(&explain_kb_text(kb));
            }
            Ok(ToolResult::ok(ExplainComponentOutput {
                narrative: narrative.trim_end().to_string(),
                nodes,
                kb,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// List entities across corpora filtered by abstract taxonomy kind.
    pub fn entity_search_by_abstract_kind(
        &self,
        input: EntitySearchByAbstractKindInput,
    ) -> ToolResult<EntitySearchByAbstractKindOutput> {
        let freshness = self.corpus_freshness_for_many(&input.corpus_ids);
        self.try_result(|| {
            let corpus_id_refs: Vec<&str> = input.corpus_ids.iter().map(String::as_str).collect();
            let all_entities = self
                .db
                .entity_list_by_abstract_kind(&corpus_id_refs, &input.abstract_kind)?;
            let limit = input.limit.unwrap_or(50);
            let entities: Vec<Entity> = all_entities.into_iter().take(limit).collect();
            let count = entities.len();
            Ok(ToolResult::ok(EntitySearchByAbstractKindOutput {
                entities,
                count,
            }))
        })
        .with_corpus_freshness(freshness)
    }

    /// Return the full kind_taxonomy table.
    pub fn list_abstract_kinds(
        &self,
        _input: ListAbstractKindsInput,
    ) -> ToolResult<ListAbstractKindsOutput> {
        // No corpus context — corpus_freshness left empty.
        self.try_result(|| {
            let raw = self.db.kind_taxonomy_list()?;
            let rows: Vec<TaxonomyRow> = raw
                .into_iter()
                .map(|(concrete_kind, corpus_kind, abstract_kind)| TaxonomyRow {
                    concrete_kind,
                    corpus_kind,
                    abstract_kind,
                })
                .collect();
            let count = rows.len();
            Ok(ToolResult::ok(ListAbstractKindsOutput { rows, count }))
        })
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Jaccard similarity between two entity ID sets.
/// The knowledge-base section of a diegesis: routine roles and statuses,
/// claims contradicted first, and what this phase does not capture.
fn explain_kb_text(kb: &serde_json::Value) -> String {
    let str_of = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let mut out = String::from("## Knowledge base\n");
    for r in kb["routines"].as_array().into_iter().flatten() {
        let role = r["role"]
            .as_str()
            .map(|x| format!(", role {x}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- {} {}: {}{role}; {}\n",
            str_of(&r["address"]),
            str_of(&r["name"]),
            str_of(&r["status"]),
            if r["reached"] == true {
                "reached"
            } else {
                crate::query::kb_service::NEVER_OBSERVED
            }
        ));
    }
    for c in kb["claims"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "- claim {} ({}): {}\n",
            str_of(&c["id"]),
            str_of(&c["status"]),
            str_of(&c["text"])
        ));
        for e in c["observations"].as_array().into_iter().flatten() {
            if let Ok(e) = serde_json::from_value::<crate::kb::snapshot::EvidenceRecord>(e.clone())
            {
                out.push_str(&format!("  - {}\n", crate::kb::report::evidence_line(&e)));
            }
        }
    }
    out.push_str(&format!("- note: {}\n", str_of(&kb["not_captured"])));
    out
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count();
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    intersection as f32 / union as f32
}

fn word_to_chapter_number(word: &str) -> Option<u32> {
    match word.to_lowercase().as_str() {
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        "twenty" => Some(20),
        _ => None,
    }
}

// ── tests ─────────────────────────────────────────────────────────────────────

/// A count from the corpus config's `counts` (merged from a bundle manifest).
fn config_count(config: &serde_json::Value, key: &str) -> Option<u64> {
    config.get("counts")?.get(key)?.as_u64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SqliteBackend;
    use crate::types::{Chunk, Corpus, Edge, Entity, Location, Summary, SummaryTargetKind};

    fn make_service() -> (QueryService, Arc<dyn StorageBackend>) {
        let db: Arc<dyn StorageBackend> = Arc::new(SqliteBackend::open_in_memory().unwrap());
        let svc = QueryService::new(Arc::clone(&db));
        (svc, db)
    }

    fn seed_corpus(db: &dyn StorageBackend, id: &str) {
        let corpus = Corpus::new(
            id.into(),
            format!("Corpus {id}"),
            "book".into(),
            "/tmp".into(),
        );
        db.corpus_insert(&corpus).unwrap();
    }

    fn seed_chunk(
        db: &dyn StorageBackend,
        corpus_id: &str,
        path: &str,
        content: &str,
        kind: &str,
        parent: Option<&str>,
    ) -> Chunk {
        let loc = Location::new(corpus_id, path);
        let parent_uri = parent.map(|p| Location::new(corpus_id, p).uri());
        let chunk = Chunk::new(
            corpus_id.into(),
            parent_uri,
            kind.into(),
            loc,
            content.into(),
        );
        db.chunk_upsert(&chunk).unwrap();
        chunk
    }

    fn seed_entity(
        db: &dyn StorageBackend,
        corpus_id: &str,
        id: &str,
        name: &str,
        first_uri: Option<&str>,
    ) -> Entity {
        seed_entity_kind(db, corpus_id, id, name, first_uri, "character")
    }

    fn seed_entity_kind(
        db: &dyn StorageBackend,
        corpus_id: &str,
        id: &str,
        name: &str,
        first_uri: Option<&str>,
        kind: &str,
    ) -> Entity {
        let mut e = Entity::new(id.into(), corpus_id.into(), name.into(), kind.into());
        e.appearance_count = 1;
        e.first_location = first_uri.and_then(|u| Location::parse(u).ok());
        e.last_location = first_uri.and_then(|u| Location::parse(u).ok());
        db.entity_upsert(&e).unwrap();
        e
    }

    fn seed_edge(
        db: &dyn StorageBackend,
        corpus_id: &str,
        id: &str,
        from: &str,
        to: &str,
        location_uri: &str,
        kind: &str,
    ) -> Edge {
        let loc = Location::parse(location_uri).unwrap();
        let edge = Edge::new(
            id.into(),
            corpus_id.into(),
            from.into(),
            to.into(),
            kind.into(),
            loc,
        );
        db.edge_upsert(&edge).unwrap();
        edge
    }

    // ── corpus_list ────────────────────────────────────────────────────────

    #[test]
    fn corpus_list_returns_all() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_corpus(db.as_ref(), "c2");
        seed_chunk(db.as_ref(), "c1", "ch/1", "hello", "chapter", None);

        let result = svc.corpus_list(CorpusListInput::default());
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.len(), 2);
        let c1 = s.data.iter().find(|e| e.id == "c1").unwrap();
        assert_eq!(c1.chunk_count, 1);
    }

    // ── search ────────────────────────────────────────────────────────────

    #[test]
    fn search_returns_matching_chunks() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1",
            "Frodo found the ring",
            "chapter",
            None,
        );
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/2",
            "Samwise planted potatoes",
            "chapter",
            None,
        );
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/3",
            "Frodo carried the burden",
            "chapter",
            None,
        );
        db.fts_rebuild("c1").unwrap();

        let result = svc.search(SearchInput {
            corpus_id: "c1".into(),
            query: "Frodo".into(),
            mode: SearchMode::Keyword,
            scope: None,
            limit: Some(10),
            semantic_weight: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.results.len(), 2);
    }

    // ── entity ────────────────────────────────────────────────────────────

    #[test]
    fn entity_exact_name_match() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity(db.as_ref(), "c1", "e1", "Gandalf", None);

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "Gandalf".into(),
            kind: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.canonical_name, "Gandalf");
    }

    #[test]
    fn entity_alias_exact_match_outranks_substring() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let mut a = seed_entity(db.as_ref(), "c1", "e1", "_DAT_00c00004", None);
        a.aliases = vec!["0xc00004".into()];
        db.entity_upsert(&a).unwrap();
        let mut b = seed_entity(db.as_ref(), "c1", "e2", "_DAT_00c000040", None);
        b.aliases = vec!["0xc000040".into()];
        db.entity_upsert(&b).unwrap();

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "0xC00004".into(),
            kind: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok, substring match must not make it ambiguous")
        };
        assert_eq!(s.data.canonical_name, "_DAT_00c00004");
    }

    #[test]
    fn entity_by_id() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity(db.as_ref(), "c1", "e-gandalf", "Gandalf", None);

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "e-gandalf".into(),
            kind: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.id, "e-gandalf");
    }

    #[test]
    fn entity_not_found_returns_suggestions() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity(db.as_ref(), "c1", "e1", "Gandalf", None);

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "Gandalff".into(),
            kind: None,
        });
        let ToolResult::Err(e) = result else {
            panic!("expected Err")
        };
        assert!(matches!(
            e.error,
            crate::types::ToolError::NotFound {
                suggestions: Some(_)
            }
        ));
    }

    #[test]
    fn entity_ambiguous_returns_candidates() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity(db.as_ref(), "c1", "e1", "Gandalf the Grey", None);
        seed_entity(db.as_ref(), "c1", "e2", "Gandalf the White", None);

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "Gandalf".into(),
            kind: None,
        });
        let ToolResult::Err(e) = result else {
            panic!("expected Err")
        };
        assert!(matches!(e.error, crate::types::ToolError::Ambiguous { .. }));
    }

    #[test]
    fn entity_kind_filter_resolves_ambiguity() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-class",
            "NewsletterService",
            None,
            "class",
        );
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-file",
            "NewsletterService",
            None,
            "file",
        );

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "NewsletterService".into(),
            kind: Some("class".into()),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.kind, "class");
        assert_eq!(s.data.id, "e-class");
    }

    #[test]
    fn entity_kind_filter_no_match_returns_not_found() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-class",
            "NewsletterService",
            None,
            "class",
        );
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-file",
            "NewsletterService",
            None,
            "file",
        );

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "NewsletterService".into(),
            kind: Some("method".into()),
        });
        let ToolResult::Err(e) = result else {
            panic!("expected Err")
        };
        assert!(matches!(e.error, crate::types::ToolError::NotFound { .. }));
    }

    #[test]
    fn entity_kind_omitted_preserves_behaviour() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        // Two same-kind candidates → Ambiguous (no tie-break when both are non-file)
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e1",
            "Gandalf the Grey",
            None,
            "character",
        );
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e2",
            "Gandalf the White",
            None,
            "character",
        );

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "Gandalf".into(),
            kind: None,
        });
        assert!(matches!(
            result,
            ToolResult::Err(ref e) if matches!(e.error, crate::types::ToolError::Ambiguous { .. })
        ));

        // Single match with kind: None → Ok
        let (svc2, db2) = make_service();
        seed_corpus(db2.as_ref(), "c1");
        seed_entity_kind(db2.as_ref(), "c1", "e3", "Frodo", None, "character");

        let result2 = svc2.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "Frodo".into(),
            kind: None,
        });
        let ToolResult::Ok(s) = result2 else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.canonical_name, "Frodo");
    }

    #[test]
    fn entity_tiebreak_prefers_non_file() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-class",
            "NewsletterService",
            None,
            "class",
        );
        seed_entity_kind(
            db.as_ref(),
            "c1",
            "e-file",
            "NewsletterService",
            None,
            "file",
        );

        let result = svc.entity(EntityInput {
            corpus_id: "c1".into(),
            name_or_id: "NewsletterService".into(),
            kind: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.kind, "class");
        assert_eq!(s.data.id, "e-class");
    }

    // ── entity_edges ──────────────────────────────────────────────────────

    #[test]
    fn entity_edges_direction_both() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(db.as_ref(), "c1", "ch/1", "...", "chapter", None);
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", None);
        seed_entity(db.as_ref(), "c1", "e2", "Gandalf", None);
        let uri = Location::new("c1", "ch/1").uri();
        seed_edge(db.as_ref(), "c1", "edge1", "e1", "e2", &uri, "meets");
        seed_edge(db.as_ref(), "c1", "edge2", "e2", "e1", &uri, "advises");

        let result = svc.entity_edges(EntityEdgesInput {
            corpus_id: "c1".into(),
            entity_id: "e1".into(),
            direction: "both".into(),
            kind: None,
            limit: Some(20),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.count, 2);
    }

    #[test]
    fn entity_edges_invalid_direction() {
        let (svc, _db) = make_service();
        let result = svc.entity_edges(EntityEdgesInput {
            corpus_id: "c1".into(),
            entity_id: "e1".into(),
            direction: "sideways".into(),
            kind: None,
            limit: None,
        });
        assert!(matches!(result, ToolResult::Err(_)));
    }

    // ── entity_meet ───────────────────────────────────────────────────────

    #[test]
    fn entity_meet_finds_co_occurrence() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(db.as_ref(), "c1", "ch/1", "first chapter", "chapter", None);
        seed_chunk(db.as_ref(), "c1", "ch/2", "second chapter", "chapter", None);
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", None);
        seed_entity(db.as_ref(), "c1", "e2", "Gandalf", None);
        let uri1 = Location::new("c1", "ch/1").uri();
        let uri2 = Location::new("c1", "ch/2").uri();
        seed_edge(db.as_ref(), "c1", "ed1", "e1", "e2", &uri1, "meets");
        seed_edge(db.as_ref(), "c1", "ed2", "e1", "e2", &uri2, "meets");

        let result = svc.entity_meet(EntityMeetInput {
            corpus_id: "c1".into(),
            entity_a: "Frodo".into(),
            entity_b: "Gandalf".into(),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok: {result:?}")
        };
        assert_eq!(s.data.count, 2);
        assert_eq!(s.data.first_co_occurrence.path, "ch/1");
    }

    // ── read ──────────────────────────────────────────────────────────────

    #[test]
    fn read_full_returns_content() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let chunk = seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1",
            "Full chapter text here",
            "chapter",
            None,
        );

        let result = svc.read(ReadInput {
            corpus_id: Some("c1".into()),
            location: chunk.location.uri(),
            depth: ReadDepth::Full,
            annotate: false,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.content, Some("Full chapter text here".to_string()));
    }

    #[test]
    fn read_summary_omits_content() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let chunk = seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1",
            "Full chapter text here",
            "chapter",
            None,
        );

        let result = svc.read(ReadInput {
            corpus_id: Some("c1".into()),
            location: chunk.location.uri(),
            depth: ReadDepth::Summary,
            annotate: false,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert!(s.data.content.is_none());
    }

    #[test]
    fn read_scenes_includes_children() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(db.as_ref(), "c1", "ch/1", "Chapter text", "chapter", None);
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1/sc/1",
            "Scene 1",
            "scene",
            Some("ch/1"),
        );
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1/sc/2",
            "Scene 2",
            "scene",
            Some("ch/1"),
        );
        let uri = Location::new("c1", "ch/1").uri();

        let result = svc.read(ReadInput {
            corpus_id: Some("c1".into()),
            location: uri,
            depth: ReadDepth::Scenes,
            annotate: false,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.child_locations.len(), 2);
    }

    #[test]
    fn read_entities_present_populated() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let chunk = seed_chunk(db.as_ref(), "c1", "ch/1", "text", "chapter", None);
        let chunk_uri = chunk.location.uri();
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", Some(&chunk_uri));

        let result = svc.read(ReadInput {
            corpus_id: Some("c1".into()),
            location: chunk_uri.clone(),
            depth: ReadDepth::Full,
            annotate: false,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.entities_present.len(), 1);
    }

    // ── summarize ─────────────────────────────────────────────────────────

    #[test]
    fn summarize_returns_stored_text() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let summary = Summary {
            id: "s1".into(),
            corpus_id: "c1".into(),
            target_kind: SummaryTargetKind::Corpus,
            target_id: "c1".into(),
            depth: "corpus".into(),
            text: "A rich tale".into(),
            model: "unknown".into(),
            model_tier: "unknown".into(),
            generated_at: chrono::Utc::now().to_rfc3339(),
            provenance: None,
            grounding_hash: None,
        };
        db.summary_upsert(&summary).unwrap();

        let result = svc.summarize(SummarizeInput {
            corpus_id: "c1".into(),
            target: SummarizeTarget::Corpus,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.data.text, "A rich tale");
    }

    #[test]
    fn summarize_not_stored_returns_not_found() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        let _ = db;

        let result = svc.summarize(SummarizeInput {
            corpus_id: "c1".into(),
            target: SummarizeTarget::Corpus,
        });
        let ToolResult::Err(e) = result else {
            panic!("expected Err")
        };
        assert!(matches!(e.error, crate::types::ToolError::NotFound { .. }));
    }

    // ── related ───────────────────────────────────────────────────────────

    #[test]
    fn related_ranks_by_shared_entities() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(db.as_ref(), "c1", "ch/1", "target chunk", "chapter", None);
        seed_chunk(db.as_ref(), "c1", "ch/2", "related chunk", "chapter", None);
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/3",
            "unrelated chunk",
            "chapter",
            None,
        );
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", None);
        let uri1 = Location::new("c1", "ch/1").uri();
        let uri2 = Location::new("c1", "ch/2").uri();
        seed_edge(db.as_ref(), "c1", "ed1", "e1", "e1", &uri1, "appears");
        seed_edge(db.as_ref(), "c1", "ed2", "e1", "e1", &uri2, "appears");

        let target_uri = Location::new("c1", "ch/1").uri();
        let result = svc.related(RelatedInput {
            corpus_id: "c1".into(),
            location: target_uri,
            limit: Some(5),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert!(!s.data.items.is_empty());
        assert_eq!(s.data.items[0].location.path, "ch/2");
    }

    // ── composite tools ───────────────────────────────────────────────────

    #[test]
    fn find_scene_composes_correctly() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1/sc/1",
            "Frodo meets Gandalf here",
            "scene",
            Some("ch/1"),
        );
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", None);
        seed_entity(db.as_ref(), "c1", "e2", "Gandalf", None);
        let uri = Location::new("c1", "ch/1/sc/1").uri();
        seed_edge(db.as_ref(), "c1", "ed1", "e1", "e2", &uri, "meets");

        let result = svc.find_scene(FindSceneInput {
            corpus_id: "c1".into(),
            entity_a: "Frodo".into(),
            entity_b: "Gandalf".into(),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok: {result:?}")
        };
        assert_eq!(s.data.location.path, "ch/1/sc/1");
        assert!(s.data.content.contains("Frodo meets Gandalf"));
    }

    #[test]
    fn character_profile_composes_correctly() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_chunk(db.as_ref(), "c1", "ch/1", "text", "chapter", None);
        let uri = Location::new("c1", "ch/1").uri();
        seed_entity(db.as_ref(), "c1", "e1", "Frodo", None);
        seed_entity(db.as_ref(), "c1", "e2", "Gandalf", None);
        seed_edge(db.as_ref(), "c1", "ed1", "e1", "e2", &uri, "meets");

        let result = svc.character_profile(CharacterProfileInput {
            corpus_id: "c1".into(),
            name: "Frodo".into(),
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok: {result:?}")
        };
        assert_eq!(s.data.entity.canonical_name, "Frodo");
        assert!(!s.data.edges.is_empty());
    }

    // ── explain_component / diegesis ──────────────────────────────────────────

    #[test]
    fn explain_component_narrative_starts_with_diegesis_of() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_entity(db.as_ref(), "c1", "e-query-service", "QueryService", None);

        let result = svc.explain_component(ExplainComponentInput {
            corpus_id: "c1".into(),
            entity_id: Some("e-query-service".into()),
            module_prefix: None,
            max_depth: Some(1),
            topic: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok: {result:?}")
        };
        assert!(
            s.data.narrative.starts_with("# Diegesis of "),
            "narrative should start with '# Diegesis of ' but got: {:?}",
            &s.data.narrative[..s.data.narrative.len().min(50)]
        );
    }

    // ── corpus_freshness ──────────────────────────────────────────────────

    #[test]
    fn search_result_carries_corpus_freshness() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        db.corpus_set_last_indexed("c1", "2025-01-15T10:00:00Z")
            .unwrap();
        seed_chunk(
            db.as_ref(),
            "c1",
            "ch/1",
            "the hobbit found the ring",
            "chapter",
            None,
        );
        db.fts_rebuild("c1").unwrap();

        let result = svc.search(SearchInput {
            corpus_id: "c1".into(),
            query: "hobbit".into(),
            mode: SearchMode::Keyword,
            scope: None,
            limit: Some(10),
            semantic_weight: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.corpus_freshness.len(), 1);
        assert_eq!(s.corpus_freshness[0].corpus_id, "c1");
        assert_eq!(
            s.corpus_freshness[0].last_indexed_at,
            Some("2025-01-15T10:00:00Z".to_string())
        );
    }

    #[test]
    fn corpus_freshness_null_when_never_indexed() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        // Corpus is seeded but never indexed — last_indexed_at stays None.
        seed_chunk(db.as_ref(), "c1", "ch/1", "some content", "chapter", None);
        db.fts_rebuild("c1").unwrap();

        let result = svc.search(SearchInput {
            corpus_id: "c1".into(),
            query: "content".into(),
            mode: SearchMode::Keyword,
            scope: None,
            limit: Some(10),
            semantic_weight: None,
        });
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.corpus_freshness.len(), 1);
        assert_eq!(s.corpus_freshness[0].corpus_id, "c1");
        assert!(
            s.corpus_freshness[0].last_indexed_at.is_none(),
            "expected None for a corpus that has never been indexed"
        );
    }

    #[test]
    fn corpus_list_carries_freshness_for_all_corpora() {
        let (svc, db) = make_service();
        seed_corpus(db.as_ref(), "c1");
        seed_corpus(db.as_ref(), "c2");
        db.corpus_set_last_indexed("c1", "2025-06-01T00:00:00Z")
            .unwrap();
        // c2 is never indexed — last_indexed_at stays None.

        let result = svc.corpus_list(CorpusListInput::default());
        let ToolResult::Ok(s) = result else {
            panic!("expected Ok")
        };
        assert_eq!(s.corpus_freshness.len(), 2);

        let c1_freshness = s
            .corpus_freshness
            .iter()
            .find(|f| f.corpus_id == "c1")
            .expect("c1 should appear in corpus_freshness");
        assert_eq!(
            c1_freshness.last_indexed_at,
            Some("2025-06-01T00:00:00Z".to_string()),
            "c1 last_indexed_at should match the seeded value"
        );

        let c2_freshness = s
            .corpus_freshness
            .iter()
            .find(|f| f.corpus_id == "c2")
            .expect("c2 should appear in corpus_freshness");
        assert!(
            c2_freshness.last_indexed_at.is_none(),
            "c2 was never indexed so last_indexed_at should be None"
        );
    }
}
