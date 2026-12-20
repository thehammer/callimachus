//! Test helper: a `StorageBackend` that wraps another one, counts every call by
//! method name, and can be told to fail chosen methods. Everything else
//! delegates, so it behaves like the wrapped backend.
//!
//! The trait impl at the bottom is generated mechanically from the
//! `StorageBackend` trait (one counting, delegating method per trait method);
//! when the trait gains a method, add the matching four lines.
//!
//! Included with `#[path]` by core test targets.
#![allow(dead_code, clippy::type_complexity)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;

use callimachus_core::corrections::types::{Correction, CorrectionKind};
use callimachus_core::error::{CalError, Result};
use callimachus_core::storage::StorageBackend;
use callimachus_core::storage::ancestry::AncestryReader;
use callimachus_core::storage::backend::{CascadeStats, MigrateFreshStats};
use callimachus_core::storage::edge_store::EdgeDirection;
use callimachus_core::storage::embedding_store::StoredEmbedding;
use callimachus_core::storage::fts::FtsResult;
use callimachus_core::storage::kb_store::KbSnapshotRow;
use callimachus_core::storage::pruning::PruneStats;
use callimachus_core::storage::run_log::{EstimateRecord, PassStats, RunRecord};
use callimachus_core::types::pass::RunStatus;
use callimachus_core::types::provenance::{
    ArchiveSet, ArchiveStats, CachedArtifact, Layer2CacheKey, Provenance, RefineOutcome, Tombstone,
};
use callimachus_core::types::{
    Chunk, Collection, CollectionMember, Corpus, CorpusStatus, Edge, Entity, EntityBlock,
    EntityContract, EntityPurpose, Location, MemberType, Summary, SummaryTargetKind, Theme,
};

/// A counting, fault-injecting wrapper around a storage backend.
pub struct HookedBackend {
    inner: Arc<dyn StorageBackend>,
    counts: Mutex<HashMap<&'static str, u64>>,
    failing: Mutex<HashSet<&'static str>>,
    /// `(method, needle)`: fail `chunk_get_by_uri` for uris containing `needle`.
    failing_uris: Mutex<Vec<String>>,
}

impl HookedBackend {
    pub fn new(inner: Arc<dyn StorageBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            counts: Mutex::new(HashMap::new()),
            failing: Mutex::new(HashSet::new()),
            failing_uris: Mutex::new(Vec::new()),
        })
    }

    /// Total backend calls since the last reset.
    pub fn total(&self) -> u64 {
        self.counts.lock().unwrap().values().sum()
    }

    /// Calls to one method since the last reset.
    pub fn count(&self, method: &str) -> u64 {
        self.counts
            .lock()
            .unwrap()
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    pub fn reset(&self) {
        self.counts.lock().unwrap().clear();
    }

    /// Make every later call of `method` return an error.
    pub fn fail(&self, method: &'static str) {
        self.failing.lock().unwrap().insert(method);
    }

    /// Make `chunk_get_by_uri` fail for every uri containing `needle`.
    pub fn fail_chunk_reads_of(&self, needle: &str) {
        self.failing_uris.lock().unwrap().push(needle.to_string());
    }

    pub fn heal(&self) {
        self.failing.lock().unwrap().clear();
        self.failing_uris.lock().unwrap().clear();
    }

    fn gate(&self, method: &'static str) -> Result<()> {
        *self.counts.lock().unwrap().entry(method).or_insert(0) += 1;
        if self.failing.lock().unwrap().contains(method) {
            return Err(CalError::Other(format!("injected failure in {method}")));
        }
        Ok(())
    }
}

impl StorageBackend for HookedBackend {
    fn corpus_insert(&self, corpus: &Corpus) -> Result<()> {
        self.gate("corpus_insert")?;
        self.inner.corpus_insert(corpus)
    }
    fn corpus_list(&self) -> Result<Vec<Corpus>> {
        self.gate("corpus_list")?;
        self.inner.corpus_list()
    }
    fn corpus_get(&self, id: &str) -> Result<Option<Corpus>> {
        self.gate("corpus_get")?;
        self.inner.corpus_get(id)
    }
    fn corpus_require(&self, id: &str) -> Result<Corpus> {
        self.gate("corpus_require")?;
        self.inner.corpus_require(id)
    }
    fn corpus_update_status(&self, id: &str, status: CorpusStatus) -> Result<()> {
        self.gate("corpus_update_status")?;
        self.inner.corpus_update_status(id, status)
    }
    fn corpus_set_last_indexed(&self, id: &str, at: &str) -> Result<()> {
        self.gate("corpus_set_last_indexed")?;
        self.inner.corpus_set_last_indexed(id, at)
    }
    fn corpus_set_pipeline_version(&self, id: &str, version: u32) -> Result<()> {
        self.gate("corpus_set_pipeline_version")?;
        self.inner.corpus_set_pipeline_version(id, version)
    }
    fn corpus_set_last_indexed_version(&self, id: &str, version: &str) -> Result<()> {
        self.gate("corpus_set_last_indexed_version")?;
        self.inner.corpus_set_last_indexed_version(id, version)
    }
    fn corpus_get_last_indexed_version(&self, id: &str) -> Result<Option<String>> {
        self.gate("corpus_get_last_indexed_version")?;
        self.inner.corpus_get_last_indexed_version(id)
    }
    fn corpus_set_backfill_cursor(&self, id: &str, cursor: Option<&str>) -> Result<()> {
        self.gate("corpus_set_backfill_cursor")?;
        self.inner.corpus_set_backfill_cursor(id, cursor)
    }
    fn corpus_get_backfill_cursor(&self, id: &str) -> Result<Option<String>> {
        self.gate("corpus_get_backfill_cursor")?;
        self.inner.corpus_get_backfill_cursor(id)
    }
    fn corpus_set_config(&self, id: &str, config: &serde_json::Value) -> Result<()> {
        self.gate("corpus_set_config")?;
        self.inner.corpus_set_config(id, config)
    }
    fn corpus_delete(&self, id: &str) -> Result<bool> {
        self.gate("corpus_delete")?;
        self.inner.corpus_delete(id)
    }
    fn corpus_exists(&self, id: &str) -> Result<bool> {
        self.gate("corpus_exists")?;
        self.inner.corpus_exists(id)
    }
    fn chunk_upsert(&self, chunk: &Chunk) -> Result<()> {
        self.gate("chunk_upsert")?;
        self.inner.chunk_upsert(chunk)
    }
    fn chunk_has(&self, id: &str) -> Result<bool> {
        self.gate("chunk_has")?;
        self.inner.chunk_has(id)
    }
    fn chunk_get(&self, id: &str) -> Result<Option<Chunk>> {
        self.gate("chunk_get")?;
        self.inner.chunk_get(id)
    }
    fn chunk_get_by_uri(&self, uri: &str) -> Result<Option<Chunk>> {
        self.gate("chunk_get_by_uri")?;
        if self
            .failing_uris
            .lock()
            .unwrap()
            .iter()
            .any(|n| uri.contains(n.as_str()))
        {
            return Err(CalError::Other(format!("injected failure reading {uri}")));
        }
        self.inner.chunk_get_by_uri(uri)
    }
    fn chunk_list(&self, corpus_id: &str) -> Result<Vec<Chunk>> {
        self.gate("chunk_list")?;
        self.inner.chunk_list(corpus_id)
    }
    fn chunk_list_ids(&self, corpus_id: &str) -> Result<Vec<String>> {
        self.gate("chunk_list_ids")?;
        self.inner.chunk_list_ids(corpus_id)
    }
    fn chunk_list_unprocessed(&self, corpus_id: &str) -> Result<Vec<Chunk>> {
        self.gate("chunk_list_unprocessed")?;
        self.inner.chunk_list_unprocessed(corpus_id)
    }
    fn chunk_count(&self, corpus_id: &str) -> Result<u64> {
        self.gate("chunk_count")?;
        self.inner.chunk_count(corpus_id)
    }
    fn chunk_set_parent_path(&self, chunk_id: &str, parent_path: &str) -> Result<()> {
        self.gate("chunk_set_parent_path")?;
        self.inner.chunk_set_parent_path(chunk_id, parent_path)
    }
    fn chunk_set_semantic_processed(&self, chunk_id: &str) -> Result<()> {
        self.gate("chunk_set_semantic_processed")?;
        self.inner.chunk_set_semantic_processed(chunk_id)
    }
    fn chunk_delete_by_id(&self, chunk_id: &str) -> Result<bool> {
        self.gate("chunk_delete_by_id")?;
        self.inner.chunk_delete_by_id(chunk_id)
    }
    fn chunk_set_source_hash(&self, chunk_id: &str, hash: &str) -> Result<()> {
        self.gate("chunk_set_source_hash")?;
        self.inner.chunk_set_source_hash(chunk_id, hash)
    }
    fn chunk_set_file_shape(
        &self,
        chunk_id: &str,
        file_shape_hash: &str,
        entity_id_list: &str,
    ) -> Result<()> {
        self.gate("chunk_set_file_shape")?;
        self.inner
            .chunk_set_file_shape(chunk_id, file_shape_hash, entity_id_list)
    }
    fn chunk_set_history(
        &self,
        chunk_id: &str,
        version: &str,
        commit_message: Option<&str>,
        author: Option<&str>,
    ) -> Result<()> {
        self.gate("chunk_set_history")?;
        self.inner
            .chunk_set_history(chunk_id, version, commit_message, author)
    }
    fn chunk_list_source_paths(&self, corpus_id: &str) -> Result<Vec<(String, String, String)>> {
        self.gate("chunk_list_source_paths")?;
        self.inner.chunk_list_source_paths(corpus_id)
    }
    fn chunk_children_by_uri(&self, corpus_id: &str, parent_uri: &str) -> Result<Vec<Location>> {
        self.gate("chunk_children_by_uri")?;
        self.inner.chunk_children_by_uri(corpus_id, parent_uri)
    }
    fn entity_upsert(&self, entity: &Entity) -> Result<()> {
        self.gate("entity_upsert")?;
        self.inner.entity_upsert(entity)
    }
    fn entity_get_by_id(&self, id: &str) -> Result<Option<Entity>> {
        self.gate("entity_get_by_id")?;
        self.inner.entity_get_by_id(id)
    }
    fn entity_find_by_name(&self, corpus_id: &str, name: &str) -> Result<Vec<Entity>> {
        self.gate("entity_find_by_name")?;
        self.inner.entity_find_by_name(corpus_id, name)
    }
    fn entity_list(&self, corpus_id: &str) -> Result<Vec<Entity>> {
        self.gate("entity_list")?;
        self.inner.entity_list(corpus_id)
    }
    fn entity_count(&self, corpus_id: &str) -> Result<u64> {
        self.gate("entity_count")?;
        self.inner.entity_count(corpus_id)
    }
    fn entity_top(&self, corpus_id: &str, limit: usize) -> Result<Vec<Entity>> {
        self.gate("entity_top")?;
        self.inner.entity_top(corpus_id, limit)
    }
    fn entity_merge(&self, keep_id: &str, absorb_id: &str) -> Result<()> {
        self.gate("entity_merge")?;
        self.inner.entity_merge(keep_id, absorb_id)
    }
    fn entities_at_location(&self, corpus_id: &str, uri: &str) -> Result<Vec<Entity>> {
        self.gate("entities_at_location")?;
        self.inner.entities_at_location(corpus_id, uri)
    }
    fn entity_list_by_abstract_kind(
        &self,
        corpus_ids: &[&str],
        abstract_kind: &str,
    ) -> Result<Vec<Entity>> {
        self.gate("entity_list_by_abstract_kind")?;
        self.inner
            .entity_list_by_abstract_kind(corpus_ids, abstract_kind)
    }
    fn kind_taxonomy_list(&self) -> Result<Vec<(String, String, String)>> {
        self.gate("kind_taxonomy_list")?;
        self.inner.kind_taxonomy_list()
    }
    fn entity_list_by_sha(&self, corpus_id: &str, sha: &str) -> Result<Vec<Entity>> {
        self.gate("entity_list_by_sha")?;
        self.inner.entity_list_by_sha(corpus_id, sha)
    }
    fn entity_count_by_sha(&self, corpus_id: &str, sha: &str) -> Result<u64> {
        self.gate("entity_count_by_sha")?;
        self.inner.entity_count_by_sha(corpus_id, sha)
    }
    fn edge_upsert(&self, edge: &Edge) -> Result<()> {
        self.gate("edge_upsert")?;
        self.inner.edge_upsert(edge)
    }
    fn edge_get_for_entity(
        &self,
        entity_id: &str,
        direction: EdgeDirection,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Edge>> {
        self.gate("edge_get_for_entity")?;
        self.inner
            .edge_get_for_entity(entity_id, direction, kind, limit)
    }
    fn edge_list(&self, corpus_id: &str) -> Result<Vec<Edge>> {
        self.gate("edge_list")?;
        self.inner.edge_list(corpus_id)
    }
    fn edge_delete_by_scope(&self, corpus_id: &str, kind: &str, scope: &str) -> Result<u64> {
        self.gate("edge_delete_by_scope")?;
        self.inner.edge_delete_by_scope(corpus_id, kind, scope)
    }
    fn edge_count(&self, corpus_id: &str) -> Result<u64> {
        self.gate("edge_count")?;
        self.inner.edge_count(corpus_id)
    }
    fn edge_location_uris_for_entity(&self, entity_id: &str) -> Result<Vec<String>> {
        self.gate("edge_location_uris_for_entity")?;
        self.inner.edge_location_uris_for_entity(entity_id)
    }
    fn edge_entity_ids_at_location(&self, location_uri: &str) -> Result<Vec<String>> {
        self.gate("edge_entity_ids_at_location")?;
        self.inner.edge_entity_ids_at_location(location_uri)
    }
    fn entity_in_degree(&self, corpus_id: &str, entity_id: &str) -> Result<u32> {
        self.gate("entity_in_degree")?;
        self.inner.entity_in_degree(corpus_id, entity_id)
    }
    fn entity_out_degree(&self, corpus_id: &str, entity_id: &str) -> Result<u32> {
        self.gate("entity_out_degree")?;
        self.inner.entity_out_degree(corpus_id, entity_id)
    }
    fn summary_upsert(&self, summary: &Summary) -> Result<()> {
        self.gate("summary_upsert")?;
        self.inner.summary_upsert(summary)
    }
    fn summary_list(&self, corpus_id: &str) -> Result<Vec<Summary>> {
        self.gate("summary_list")?;
        self.inner.summary_list(corpus_id)
    }
    fn summary_delete_for_target(&self, corpus_id: &str, target_id: &str) -> Result<()> {
        self.gate("summary_delete_for_target")?;
        self.inner.summary_delete_for_target(corpus_id, target_id)
    }
    fn summary_get(
        &self,
        corpus_id: &str,
        target_kind: &SummaryTargetKind,
        target_id: &str,
    ) -> Result<Option<Summary>> {
        self.gate("summary_get")?;
        self.inner.summary_get(corpus_id, target_kind, target_id)
    }
    fn summary_get_for_model(
        &self,
        corpus_id: &str,
        target_kind: &SummaryTargetKind,
        target_id: &str,
        model: &str,
    ) -> Result<Option<Summary>> {
        self.gate("summary_get_for_model")?;
        self.inner
            .summary_get_for_model(corpus_id, target_kind, target_id, model)
    }
    fn run_start(&self, corpus_id: &str, pass: &str, provider: Option<&str>) -> Result<String> {
        self.gate("run_start")?;
        self.inner.run_start(corpus_id, pass, provider)
    }
    fn run_finish(&self, run_id: &str, status: RunStatus, stats: &PassStats) -> Result<()> {
        self.gate("run_finish")?;
        self.inner.run_finish(run_id, status, stats)
    }
    fn run_latest(&self, corpus_id: &str, limit: usize) -> Result<Vec<RunRecord>> {
        self.gate("run_latest")?;
        self.inner.run_latest(corpus_id, limit)
    }
    fn estimate_put(&self, estimate: &EstimateRecord) -> Result<()> {
        self.gate("estimate_put")?;
        self.inner.estimate_put(estimate)
    }
    fn estimate_list(&self, corpus_id: &str) -> Result<Vec<EstimateRecord>> {
        self.gate("estimate_list")?;
        self.inner.estimate_list(corpus_id)
    }
    fn run_abandon_stale(&self, corpus_id: &str) -> Result<u64> {
        self.gate("run_abandon_stale")?;
        self.inner.run_abandon_stale(corpus_id)
    }
    fn correction_insert(
        &self,
        corpus_id: Option<&str>,
        collection_id: Option<&str>,
        kind: &CorrectionKind,
    ) -> Result<String> {
        self.gate("correction_insert")?;
        self.inner.correction_insert(corpus_id, collection_id, kind)
    }
    fn correction_list(&self, corpus_id: &str) -> Result<Vec<Correction>> {
        self.gate("correction_list")?;
        self.inner.correction_list(corpus_id)
    }
    fn correction_fingerprint(&self, corpus_id: &str) -> Result<String> {
        self.gate("correction_fingerprint")?;
        self.inner.correction_fingerprint(corpus_id)
    }
    fn correction_list_for_collection(&self, collection_id: &str) -> Result<Vec<Correction>> {
        self.gate("correction_list_for_collection")?;
        self.inner.correction_list_for_collection(collection_id)
    }
    fn correction_list_all(&self) -> Result<Vec<Correction>> {
        self.gate("correction_list_all")?;
        self.inner.correction_list_all()
    }
    fn correction_delete(&self, id: &str) -> Result<bool> {
        self.gate("correction_delete")?;
        self.inner.correction_delete(id)
    }
    fn fts_search(&self, corpus_id: &str, query: &str, limit: usize) -> Result<Vec<FtsResult>> {
        self.gate("fts_search")?;
        self.inner.fts_search(corpus_id, query, limit)
    }
    fn fts_rebuild(&self, corpus_id: &str) -> Result<()> {
        self.gate("fts_rebuild")?;
        self.inner.fts_rebuild(corpus_id)
    }
    fn embedding_upsert(&self, embedding: &StoredEmbedding) -> Result<()> {
        self.gate("embedding_upsert")?;
        self.inner.embedding_upsert(embedding)
    }
    fn embedding_get_for_chunk(&self, chunk_id: &str) -> Result<Option<StoredEmbedding>> {
        self.gate("embedding_get_for_chunk")?;
        self.inner.embedding_get_for_chunk(chunk_id)
    }
    fn embedding_list_for_corpus(&self, corpus_id: &str) -> Result<Vec<StoredEmbedding>> {
        self.gate("embedding_list_for_corpus")?;
        self.inner.embedding_list_for_corpus(corpus_id)
    }
    fn embedding_count(&self, corpus_id: &str) -> Result<u64> {
        self.gate("embedding_count")?;
        self.inner.embedding_count(corpus_id)
    }
    fn collection_insert(&self, collection: &Collection) -> Result<()> {
        self.gate("collection_insert")?;
        self.inner.collection_insert(collection)
    }
    fn collection_list(&self) -> Result<Vec<Collection>> {
        self.gate("collection_list")?;
        self.inner.collection_list()
    }
    fn collection_get(&self, id: &str) -> Result<Option<Collection>> {
        self.gate("collection_get")?;
        self.inner.collection_get(id)
    }
    fn collection_require(&self, id: &str) -> Result<Collection> {
        self.gate("collection_require")?;
        self.inner.collection_require(id)
    }
    fn collection_add_member(
        &self,
        collection_id: &str,
        member_id: &str,
        member_type: MemberType,
    ) -> Result<()> {
        self.gate("collection_add_member")?;
        self.inner
            .collection_add_member(collection_id, member_id, member_type)
    }
    fn collection_remove_member(
        &self,
        collection_id: &str,
        member_id: &str,
        member_type: MemberType,
    ) -> Result<()> {
        self.gate("collection_remove_member")?;
        self.inner
            .collection_remove_member(collection_id, member_id, member_type)
    }
    fn collection_delete(&self, id: &str) -> Result<bool> {
        self.gate("collection_delete")?;
        self.inner.collection_delete(id)
    }
    fn collection_direct_members(&self, collection_id: &str) -> Result<Vec<CollectionMember>> {
        self.gate("collection_direct_members")?;
        self.inner.collection_direct_members(collection_id)
    }
    fn collection_resolve_corpus_ids(&self, collection_id: &str) -> Result<Vec<String>> {
        self.gate("collection_resolve_corpus_ids")?;
        self.inner.collection_resolve_corpus_ids(collection_id)
    }
    fn purpose_upsert(&self, p: &EntityPurpose) -> Result<()> {
        self.gate("purpose_upsert")?;
        self.inner.purpose_upsert(p)
    }
    fn purpose_get(&self, corpus_id: &str, entity_id: &str) -> Result<Option<EntityPurpose>> {
        self.gate("purpose_get")?;
        self.inner.purpose_get(corpus_id, entity_id)
    }
    fn purpose_get_for_model(
        &self,
        corpus_id: &str,
        entity_id: &str,
        model: &str,
    ) -> Result<Option<EntityPurpose>> {
        self.gate("purpose_get_for_model")?;
        self.inner
            .purpose_get_for_model(corpus_id, entity_id, model)
    }
    fn purpose_list(&self, corpus_id: &str) -> Result<Vec<EntityPurpose>> {
        self.gate("purpose_list")?;
        self.inner.purpose_list(corpus_id)
    }
    fn block_upsert(&self, b: &EntityBlock) -> Result<()> {
        self.gate("block_upsert")?;
        self.inner.block_upsert(b)
    }
    fn block_list_for_entity(&self, entity_id: &str) -> Result<Vec<EntityBlock>> {
        self.gate("block_list_for_entity")?;
        self.inner.block_list_for_entity(entity_id)
    }
    fn contract_upsert(&self, c: &EntityContract) -> Result<()> {
        self.gate("contract_upsert")?;
        self.inner.contract_upsert(c)
    }
    fn contract_get(&self, corpus_id: &str, entity_id: &str) -> Result<Option<EntityContract>> {
        self.gate("contract_get")?;
        self.inner.contract_get(corpus_id, entity_id)
    }
    fn contract_get_for_model(
        &self,
        corpus_id: &str,
        entity_id: &str,
        model: &str,
    ) -> Result<Option<EntityContract>> {
        self.gate("contract_get_for_model")?;
        self.inner
            .contract_get_for_model(corpus_id, entity_id, model)
    }
    fn contract_list(&self, corpus_id: &str) -> Result<Vec<EntityContract>> {
        self.gate("contract_list")?;
        self.inner.contract_list(corpus_id)
    }
    fn contract_list_best_per_entity(&self, corpus_id: &str) -> Result<Vec<EntityContract>> {
        self.gate("contract_list_best_per_entity")?;
        self.inner.contract_list_best_per_entity(corpus_id)
    }
    fn contract_list_inconsistencies(&self, corpus_id: &str) -> Result<Vec<EntityContract>> {
        self.gate("contract_list_inconsistencies")?;
        self.inner.contract_list_inconsistencies(corpus_id)
    }
    fn theme_upsert(&self, t: &Theme) -> Result<()> {
        self.gate("theme_upsert")?;
        self.inner.theme_upsert(t)
    }
    fn theme_list(&self, corpus_id: &str) -> Result<Vec<Theme>> {
        self.gate("theme_list")?;
        self.inner.theme_list(corpus_id)
    }
    fn chunk_history_insert(
        &self,
        chunk: &Chunk,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("chunk_history_insert")?;
        self.inner
            .chunk_history_insert(chunk, derived_at_sha, superseded_at_sha)
    }
    fn chunk_history_update_source_hash(
        &self,
        chunk_id: &str,
        derived_at_sha: &str,
        source_hash: &str,
    ) -> Result<()> {
        self.gate("chunk_history_update_source_hash")?;
        self.inner
            .chunk_history_update_source_hash(chunk_id, derived_at_sha, source_hash)
    }
    fn chunk_history_update_version(
        &self,
        chunk_id: &str,
        derived_at_sha: &str,
        last_modified_at_version: &str,
        commit_message: Option<&str>,
        author: Option<&str>,
    ) -> Result<()> {
        self.gate("chunk_history_update_version")?;
        self.inner.chunk_history_update_version(
            chunk_id,
            derived_at_sha,
            last_modified_at_version,
            commit_message,
            author,
        )
    }
    fn entity_history_insert(
        &self,
        entity: &Entity,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("entity_history_insert")?;
        self.inner
            .entity_history_insert(entity, derived_at_sha, superseded_at_sha)
    }
    fn edge_history_insert(
        &self,
        edge: &Edge,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("edge_history_insert")?;
        self.inner
            .edge_history_insert(edge, derived_at_sha, superseded_at_sha)
    }
    fn summary_history_insert(
        &self,
        summary: &Summary,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("summary_history_insert")?;
        self.inner
            .summary_history_insert(summary, derived_at_sha, superseded_at_sha)
    }
    fn purpose_history_insert(
        &self,
        purpose: &EntityPurpose,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("purpose_history_insert")?;
        self.inner
            .purpose_history_insert(purpose, derived_at_sha, superseded_at_sha)
    }
    fn contract_history_insert(
        &self,
        contract: &EntityContract,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("contract_history_insert")?;
        self.inner
            .contract_history_insert(contract, derived_at_sha, superseded_at_sha)
    }
    fn block_history_insert(
        &self,
        block: &EntityBlock,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("block_history_insert")?;
        self.inner
            .block_history_insert(block, derived_at_sha, superseded_at_sha)
    }
    fn theme_history_insert(
        &self,
        theme: &Theme,
        derived_at_sha: &str,
        superseded_at_sha: &str,
    ) -> Result<()> {
        self.gate("theme_history_insert")?;
        self.inner
            .theme_history_insert(theme, derived_at_sha, superseded_at_sha)
    }
    fn entity_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("entity_head_shas")?;
        self.inner.entity_head_shas(corpus_id)
    }
    fn chunk_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("chunk_head_shas")?;
        self.inner.chunk_head_shas(corpus_id)
    }
    fn edge_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("edge_head_shas")?;
        self.inner.edge_head_shas(corpus_id)
    }
    fn summary_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("summary_head_shas")?;
        self.inner.summary_head_shas(corpus_id)
    }
    fn purpose_head_shas(&self, corpus_id: &str) -> Result<Vec<((String, String), String)>> {
        self.gate("purpose_head_shas")?;
        self.inner.purpose_head_shas(corpus_id)
    }
    fn contract_head_shas(&self, corpus_id: &str) -> Result<Vec<((String, String), String)>> {
        self.gate("contract_head_shas")?;
        self.inner.contract_head_shas(corpus_id)
    }
    fn block_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("block_head_shas")?;
        self.inner.block_head_shas(corpus_id)
    }
    fn theme_head_shas(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("theme_head_shas")?;
        self.inner.theme_head_shas(corpus_id)
    }
    fn archive_entity(
        &self,
        entity_id: &str,
        corpus_id: &str,
        superseded_at_sha: &str,
    ) -> Result<bool> {
        self.gate("archive_entity")?;
        self.inner
            .archive_entity(entity_id, corpus_id, superseded_at_sha)
    }
    fn archive_edges_for_entity(&self, entity_id: &str, superseded_at_sha: &str) -> Result<u64> {
        self.gate("archive_edges_for_entity")?;
        self.inner
            .archive_edges_for_entity(entity_id, superseded_at_sha)
    }
    fn archive_purposes_for_entity(&self, entity_id: &str, superseded_at_sha: &str) -> Result<u64> {
        self.gate("archive_purposes_for_entity")?;
        self.inner
            .archive_purposes_for_entity(entity_id, superseded_at_sha)
    }
    fn archive_contracts_for_entity(
        &self,
        entity_id: &str,
        superseded_at_sha: &str,
    ) -> Result<u64> {
        self.gate("archive_contracts_for_entity")?;
        self.inner
            .archive_contracts_for_entity(entity_id, superseded_at_sha)
    }
    fn archive_blocks_for_entity(&self, entity_id: &str, superseded_at_sha: &str) -> Result<u64> {
        self.gate("archive_blocks_for_entity")?;
        self.inner
            .archive_blocks_for_entity(entity_id, superseded_at_sha)
    }
    fn archive_summaries_for_target(
        &self,
        corpus_id: &str,
        target_id: &str,
        superseded_at_sha: &str,
    ) -> Result<u64> {
        self.gate("archive_summaries_for_target")?;
        self.inner
            .archive_summaries_for_target(corpus_id, target_id, superseded_at_sha)
    }
    fn archive_chunk(&self, chunk_id: &str, superseded_at_sha: &str) -> Result<bool> {
        self.gate("archive_chunk")?;
        self.inner.archive_chunk(chunk_id, superseded_at_sha)
    }
    fn archive_theme(
        &self,
        theme_id: &str,
        corpus_id: &str,
        superseded_at_sha: &str,
    ) -> Result<bool> {
        self.gate("archive_theme")?;
        self.inner
            .archive_theme(theme_id, corpus_id, superseded_at_sha)
    }
    fn archive_themes_for_corpus(&self, corpus_id: &str, superseded_at_sha: &str) -> Result<u64> {
        self.gate("archive_themes_for_corpus")?;
        self.inner
            .archive_themes_for_corpus(corpus_id, superseded_at_sha)
    }
    fn cascade_delete_dirty_subtree(
        &self,
        corpus_id: &str,
        dirty_chunk_ids: &[String],
        superseded_at_sha: &str,
    ) -> Result<CascadeStats> {
        self.gate("cascade_delete_dirty_subtree")?;
        self.inner
            .cascade_delete_dirty_subtree(corpus_id, dirty_chunk_ids, superseded_at_sha)
    }
    fn entities_without_inbound_calls(&self, corpus_id: &str) -> Result<Vec<Entity>> {
        self.gate("entities_without_inbound_calls")?;
        self.inner.entities_without_inbound_calls(corpus_id)
    }
    fn entities_without_verified_by(&self, corpus_id: &str) -> Result<Vec<Entity>> {
        self.gate("entities_without_verified_by")?;
        self.inner.entities_without_verified_by(corpus_id)
    }
    fn prune_history(&self, corpus_id: &str, keep: usize, dry_run: bool) -> Result<PruneStats> {
        self.gate("prune_history")?;
        self.inner.prune_history(corpus_id, keep, dry_run)
    }
    fn entity_list_at_sha(
        &self,
        corpus_id: &str,
        target_sha: &str,
        ancestry: Option<&dyn AncestryReader>,
    ) -> Result<Vec<Entity>> {
        self.gate("entity_list_at_sha")?;
        self.inner
            .entity_list_at_sha(corpus_id, target_sha, ancestry)
    }
    fn is_tombstoned_at(
        &self,
        corpus_id: &str,
        artifact_kind: &str,
        artifact_id: &str,
        target_sha: &str,
        ancestry: Option<&dyn AncestryReader>,
    ) -> Result<bool> {
        self.gate("is_tombstoned_at")?;
        self.inner
            .is_tombstoned_at(corpus_id, artifact_kind, artifact_id, target_sha, ancestry)
    }
    fn commit_embedding(&self, embedding: &StoredEmbedding, provenance: &Provenance) -> Result<()> {
        self.gate("commit_embedding")?;
        self.inner.commit_embedding(embedding, provenance)
    }
    fn migrate_fresh(&self, corpus_id: &str) -> Result<MigrateFreshStats> {
        self.gate("migrate_fresh")?;
        self.inner.migrate_fresh(corpus_id)
    }
    fn archive_to_history(
        &self,
        corpus_id: &str,
        set: &ArchiveSet,
        provenance: &Provenance,
    ) -> Result<ArchiveStats> {
        self.gate("archive_to_history")?;
        self.inner.archive_to_history(corpus_id, set, provenance)
    }
    fn refine_provenance(
        &self,
        corpus_id: &str,
        artifact_kind: &str,
        artifact_id: &str,
        observed: &Provenance,
    ) -> Result<RefineOutcome> {
        self.gate("refine_provenance")?;
        self.inner
            .refine_provenance(corpus_id, artifact_kind, artifact_id, observed)
    }
    fn tombstone_insert(
        &self,
        corpus_id: &str,
        artifact_kind: &str,
        artifact_id: &str,
        provenance: &Provenance,
        reason: Option<&str>,
    ) -> Result<()> {
        self.gate("tombstone_insert")?;
        self.inner
            .tombstone_insert(corpus_id, artifact_kind, artifact_id, provenance, reason)
    }
    fn tombstone_list(
        &self,
        corpus_id: &str,
        artifact_kind: &str,
        artifact_id: &str,
    ) -> Result<Vec<Tombstone>> {
        self.gate("tombstone_list")?;
        self.inner
            .tombstone_list(corpus_id, artifact_kind, artifact_id)
    }
    fn layer2_cache_get(&self, key: &Layer2CacheKey) -> Result<Option<CachedArtifact>> {
        self.gate("layer2_cache_get")?;
        self.inner.layer2_cache_get(key)
    }
    fn layer2_cache_put(
        &self,
        key: &Layer2CacheKey,
        payload: &str,
        first_seen_at_sha: &str,
    ) -> Result<()> {
        self.gate("layer2_cache_put")?;
        self.inner.layer2_cache_put(key, payload, first_seen_at_sha)
    }
    fn schema_version(&self) -> Result<u64> {
        self.gate("schema_version")?;
        self.inner.schema_version()
    }
    fn kb_run_add(&self, corpus_id: &str, run_id: &str, path: &str) -> Result<()> {
        self.gate("kb_run_add")?;
        self.inner.kb_run_add(corpus_id, run_id, path)
    }
    fn kb_run_list(&self, corpus_id: &str) -> Result<Vec<(String, String)>> {
        self.gate("kb_run_list")?;
        self.inner.kb_run_list(corpus_id)
    }
    fn kb_run_remove(&self, corpus_id: &str, run_id: &str) -> Result<bool> {
        self.gate("kb_run_remove")?;
        self.inner.kb_run_remove(corpus_id, run_id)
    }
    fn kb_snapshot_put(&self, corpus_id: &str, input_digest: &str, body: &str) -> Result<i64> {
        self.gate("kb_snapshot_put")?;
        self.inner.kb_snapshot_put(corpus_id, input_digest, body)
    }
    fn kb_snapshot_latest(&self, corpus_id: &str, limit: usize) -> Result<Vec<KbSnapshotRow>> {
        self.gate("kb_snapshot_latest")?;
        self.inner.kb_snapshot_latest(corpus_id, limit)
    }
    fn kb_snapshot_head(&self, corpus_id: &str) -> Result<Option<(i64, String)>> {
        self.gate("kb_snapshot_head")?;
        self.inner.kb_snapshot_head(corpus_id)
    }
    fn kb_run_cache_get(
        &self,
        corpus_id: &str,
        run_id: &str,
    ) -> Result<Option<callimachus_core::storage::kb_store::KbRunCacheRow>> {
        self.inner.kb_run_cache_get(corpus_id, run_id)
    }
    fn kb_run_cache_put(
        &self,
        corpus_id: &str,
        run_id: &str,
        row: &callimachus_core::storage::kb_store::KbRunCacheRow,
    ) -> Result<()> {
        self.inner.kb_run_cache_put(corpus_id, run_id, row)
    }
    fn kb_run_cache_retain(&self, corpus_id: &str, keep: &[String]) -> Result<usize> {
        self.inner.kb_run_cache_retain(corpus_id, keep)
    }
}
