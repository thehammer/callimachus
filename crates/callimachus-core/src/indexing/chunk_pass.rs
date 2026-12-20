use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::{
    adapter::SourceAdapter,
    storage::{
        StorageBackend,
        run_log::{ChunkError, PassStats},
    },
    types::Corpus,
};

use super::pipeline::IndexOptions;

pub async fn run(
    db: Arc<dyn StorageBackend>,
    corpus: &Corpus,
    adapter: Arc<dyn SourceAdapter>,
    opts: &IndexOptions,
) -> anyhow::Result<PassStats> {
    let mut stats = PassStats::default();

    adapter.configure_corpus(&corpus.id, &corpus.config);
    let mut sources = adapter.discover(&corpus.source).await?;

    // Inject corpus_id and pipeline flags into each source's meta so the adapter can use them.
    for source in &mut sources {
        if let Some(obj) = source.meta.as_object_mut() {
            obj.entry("corpus_id")
                .or_insert_with(|| serde_json::Value::String(corpus.id.clone()));
            obj.insert(
                "no_git_filter".to_string(),
                serde_json::Value::Bool(opts.no_git_filter),
            );
        } else {
            source.meta = serde_json::json!({
                "corpus_id": corpus.id,
                "no_git_filter": opts.no_git_filter,
            });
        }
    }

    // Hold the manifest reference for both per-chunk filtering below and the
    // commit-metadata lookups later in the loop.
    //
    // Note: we *do not* filter `sources` here against `manifest.is_dirty(&s.path)`,
    // because `adapter.discover()` for code corpora returns a single source for
    // the entire repository directory (e.g. `/Users/hammer/Code/admin-portal`),
    // while the manifest's `dirty_paths` are at the per-file level
    // (`app/Modules/Referrals/Foo.php`). Filtering at the source-directory
    // granularity would always reject the whole repo and produce a no-op
    // incremental run. Instead, we let the chunker walk the tree and filter at
    // the chunk level using `is_dirty_for_chunk`, which compares the per-chunk
    // location URI against the manifest's file-level paths.
    let manifest = opts.change_manifest.as_ref();

    // A bundle is a complete snapshot of the program: every function it lists
    // is in it, and a function it no longer lists is gone. Chunks are taken
    // from the whole bundle, before the dirty filter, so a change-manifest
    // reindex still knows every function the bundle lists and removes what it
    // no longer produces. Resumed passes see only part of the source, so they
    // leave the store alone.
    let sweep = corpus.kind == "binary-export" && !opts.dry_run && opts.from_chunk.is_none();
    let mut produced: std::collections::HashSet<(String, String)> = Default::default();

    // Locations of the chunks this run actually wrote (not skipped, not
    // filtered out by the manifest).
    let mut inserted_uris: std::collections::HashSet<String> = Default::default();

    let mut all_chunks = Vec::new();
    for source in &sources {
        let chunks = adapter.chunk(source).await?;
        for (chunk_id, message) in adapter.take_chunk_warnings() {
            stats.failed += 1;
            stats.errors.push(ChunkError { chunk_id, message });
        }
        if sweep {
            produced.extend(chunks.iter().map(|c| (c.id.clone(), c.location.uri())));
        }
        // Per-chunk dirty filter. When `all_dirty` is true (first run, --full,
        // or no History pass) every chunk passes through.
        let chunks: Vec<_> = chunks
            .into_iter()
            .filter(|c| manifest.map(|m| m.is_dirty_for_chunk(c)).unwrap_or(true))
            .collect();
        // Compute a per-source SHA-256 for the source_hash column.  We use the
        // concatenated content of all chunks from this source as the "file hash"
        // (the actual file content is not directly available here; using chunk
        // content is stable and deterministic).
        let source_hash = {
            let mut h = Sha256::new();
            for c in &chunks {
                h.update(c.content.as_bytes());
            }
            hex::encode(h.finalize())
        };
        // Attach the source path for downstream processing.
        all_chunks.push((source.path.clone(), source_hash, chunks));
    }

    let total: u64 = all_chunks.iter().map(|(_, _, cs)| cs.len() as u64).sum();
    let mut resume_seen = opts.from_chunk.is_none(); // If no resume point, start immediately.

    for (source_path, source_hash, chunks) in all_chunks {
        // Get commit metadata for this source from the manifest, if any.
        let commit_meta = manifest.and_then(|m| m.commit_meta_for(&source_path));
        let current_version = manifest.map(|m| m.current_version.as_str());

        for chunk in chunks {
            // Resumability: skip until we see the resume chunk ID.
            if !resume_seen && let Some(ref resume_id) = opts.from_chunk {
                if &chunk.id == resume_id {
                    resume_seen = true;
                } else {
                    stats.skipped += 1;
                    continue;
                }
            }

            if opts.dry_run {
                stats.processed += 1;
                continue;
            }

            // Skip already-written chunks (idempotent), unless --full forces re-upsert.
            if !opts.full && db.chunk_has(&chunk.id)? {
                stats.skipped += 1;
                continue;
            }

            db.chunk_upsert(&chunk)?;
            if sweep {
                inserted_uris.insert(chunk.location.uri());
            }

            // Write source_hash and history metadata.
            db.chunk_set_source_hash(&chunk.id, &source_hash)?;
            if let Some(version) = current_version {
                db.chunk_set_history(
                    &chunk.id,
                    version,
                    commit_meta.map(|m| m.message.as_str()),
                    commit_meta.map(|m| m.author.as_str()),
                )?;
            }

            stats.processed += 1;

            if stats.processed % 25 == 0 {
                tracing::info!("[chunk] {}/{} chunks", stats.processed, total);
            }
        }
    }

    if sweep {
        sweep_stale_chunks(db.as_ref(), corpus, &produced, &inserted_uris)?;
    }

    Ok(stats)
}

/// Remove the chunks a full pass over a snapshot source no longer produces.
/// A chunk whose function is gone takes its entities and edges with it (the
/// structure pass re-derives the rest from the chunks that remain); a chunk
/// whose function was re-decompiled is replaced by its new content, but only
/// once the replacement was actually inserted in this run: under a change
/// manifest that marks the file clean the new chunk is never written, and the
/// old one stays.
fn sweep_stale_chunks(
    db: &dyn StorageBackend,
    corpus: &Corpus,
    produced: &std::collections::HashSet<(String, String)>,
    inserted_uris: &std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    let produced_uris: std::collections::HashSet<&str> =
        produced.iter().map(|(_, u)| u.as_str()).collect();
    let produced_ids: std::collections::HashSet<&str> =
        produced.iter().map(|(i, _)| i.as_str()).collect();
    let mut gone: Vec<String> = Vec::new();
    let mut replaced: Vec<String> = Vec::new();
    for c in db.chunk_list(&corpus.id)? {
        if produced_ids.contains(c.id.as_str()) {
            continue;
        }
        let uri = c.location.uri();
        if produced_uris.contains(uri.as_str()) {
            if inserted_uris.contains(&uri) {
                replaced.push(c.id);
            }
        } else {
            gone.push(c.id);
        }
    }
    for id in &replaced {
        db.summary_delete_for_target(&corpus.id, id)?;
        db.chunk_delete_by_id(id)?;
    }
    if !gone.is_empty() {
        let mark = format!("snapshot:{}", produced_digest(produced));
        db.cascade_delete_dirty_subtree(&corpus.id, &gone, &mark)?;
    }
    if !gone.is_empty() || !replaced.is_empty() {
        tracing::info!(
            "[chunk] removed {} chunks of functions that are gone and {} replaced chunks",
            gone.len(),
            replaced.len()
        );
    }
    Ok(())
}

fn produced_digest(produced: &std::collections::HashSet<(String, String)>) -> String {
    let mut ids: Vec<&str> = produced.iter().map(|(i, _)| i.as_str()).collect();
    ids.sort_unstable();
    let mut h = Sha256::new();
    for i in ids {
        h.update(i.as_bytes());
    }
    hex::encode(h.finalize())
}
