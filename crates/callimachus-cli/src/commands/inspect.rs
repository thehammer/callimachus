use super::facts::{confidence_tag, fact_line};
use anyhow::Result;
use callimachus_core::corrections::CorrectionsEngine;
use callimachus_core::corrections::types::{Correction, CorrectionKind, EntityLinkKind};
use callimachus_core::indexing::EntityFilter;
use callimachus_core::query::service::QueryService;
use callimachus_core::query::types::{EntityInput, EntityOutput, ExplainComponentInput};
use callimachus_core::storage::StorageBackend;
use callimachus_core::types::ToolResult;
use callimachus_core::types::chunk::Chunk;
use callimachus_core::types::entity::Entity;
use callimachus_core::types::{EntityContract, SummaryTargetKind};
use serde::Serialize;
use std::sync::Arc;

/// Return entities for `corpus_id`, optionally filtered by name substring and/or kind.
/// Results are ordered by `appearance_count DESC` and capped at `limit` (default: 50).
/// Corrections are applied before returning, so merged/renamed entities are reflected.
pub fn run_entities(
    corpus_id: &str,
    filter: Option<&str>,
    kind: Option<&str>,
    min_confidence: Option<f32>,
    limit: Option<usize>,
    db: &dyn StorageBackend,
) -> Result<Vec<Entity>> {
    let engine = CorrectionsEngine::load(db, corpus_id)?;
    let mut entities = db.entity_list(corpus_id)?;
    engine.apply_to_entities(&mut entities);

    // Apply filters in Rust (not SQL) as per plan.
    if let Some(filter_str) = filter {
        let filter_lc = filter_str.to_lowercase();
        entities.retain(|e| {
            e.canonical_name.to_lowercase().contains(&filter_lc)
                || e.aliases
                    .iter()
                    .any(|a| a.to_lowercase().contains(&filter_lc))
        });
    }
    if let Some(k) = kind {
        entities.retain(|e| e.kind == k);
    }
    if let Some(min_conf) = min_confidence {
        entities.retain(|e| e.confidence >= min_conf);
    }

    let cap = limit.unwrap_or(50);
    entities.truncate(cap);

    Ok(entities)
}

/// One entity's LLM artifacts, as printed by `calli inspect artifacts`.
#[derive(Debug, Serialize)]
pub struct ArtifactRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub location: Option<String>,
    /// Best summary: the entity's own, else the chunk at its location.
    pub summary: Option<String>,
    pub summary_model: Option<String>,
    pub purpose: Option<String>,
    pub purpose_model: Option<String>,
    pub contract: Option<EntityContract>,
    /// Most recent `generated_at` among this entity's artifacts.
    pub run_timestamp: Option<String>,
}

/// Collect the artifacts of every entity selected by `specs` (all if empty).
pub fn run_artifacts(
    corpus_id: &str,
    specs: &[String],
    db: &dyn StorageBackend,
) -> Result<Vec<ArtifactRecord>> {
    let filter = EntityFilter::build(specs, corpus_id, db)?;
    let mut entities: Vec<Entity> = db
        .entity_list(corpus_id)?
        .into_iter()
        .filter(|e| filter.matches(e, db))
        .collect();
    entities.sort_by(|a, b| a.canonical_name.cmp(&b.canonical_name));

    let mut records = Vec::with_capacity(entities.len());
    for e in entities {
        let location = e.first_location.as_ref().map(|l| l.uri());
        let summary = match db.summary_get(corpus_id, &SummaryTargetKind::Entity, &e.id)? {
            Some(s) => Some(s),
            None => match location.as_deref().map(|u| db.chunk_get_by_uri(u)) {
                Some(Ok(Some(chunk))) => {
                    db.summary_get(corpus_id, &SummaryTargetKind::Chunk, &chunk.id)?
                }
                _ => None,
            },
        };
        let purpose = db.purpose_get(corpus_id, &e.id)?;
        let contract = db.contract_get(corpus_id, &e.id)?;
        let run_timestamp = [
            summary.as_ref().map(|s| s.generated_at.clone()),
            purpose.as_ref().map(|p| p.generated_at.clone()),
            contract.as_ref().map(|c| c.generated_at.clone()),
        ]
        .into_iter()
        .flatten()
        .max();
        records.push(ArtifactRecord {
            id: e.id,
            name: e.canonical_name,
            kind: e.kind,
            location,
            summary_model: summary.as_ref().map(|s| s.model.clone()),
            summary: summary.map(|s| s.text),
            purpose_model: purpose.as_ref().map(|p| p.model.clone()),
            purpose: purpose.map(|p| p.purpose),
            contract,
            run_timestamp,
        });
    }
    Ok(records)
}

/// One text block per entity.
pub fn format_artifacts(records: &[ArtifactRecord]) -> String {
    let none = "(none)";
    let mut out = String::new();
    for r in records {
        out.push_str(&format!("{} [{}]  {}\n", r.name, r.kind, r.id));
        out.push_str(&format!(
            "  location: {}\n",
            r.location.as_deref().unwrap_or(none)
        ));
        out.push_str(&format!(
            "  summary:  {}{}\n",
            r.summary.as_deref().unwrap_or(none),
            model_suffix(&r.summary_model)
        ));
        out.push_str(&format!(
            "  purpose:  {}{}\n",
            r.purpose.as_deref().unwrap_or(none),
            model_suffix(&r.purpose_model)
        ));
        match &r.contract {
            Some(c) => {
                out.push_str(&format!("  contract: model={}\n", c.model));
                for (label, items) in [("assumptions", &c.assumptions), ("risks", &c.risks)] {
                    if !items.is_empty() {
                        out.push_str(&format!("    {label}: {}\n", items.join("; ")));
                    }
                }
                if let Some(n) = &c.caller_notes {
                    out.push_str(&format!("    caller_notes: {n}\n"));
                }
            }
            None => out.push_str(&format!("  contract: {none}\n")),
        }
        out.push_str(&format!(
            "  run:      {}\n\n",
            r.run_timestamp.as_deref().unwrap_or(none)
        ));
    }
    out
}

fn model_suffix(model: &Option<String>) -> String {
    model
        .as_ref()
        .map(|m| format!("  ({m})"))
        .unwrap_or_default()
}

/// Return the chunk with `location_uri == location`, or `None` if not found.
/// Never errors on a missing chunk — missing is not an error.
pub fn run_chunk(location: &str, db: &dyn StorageBackend) -> Result<Option<Chunk>> {
    Ok(db.chunk_get_by_uri(location)?)
}

/// Chunk content with struct fields named from the corpus's `layout` facts.
pub fn annotated_content(
    location: &str,
    corpus_id: &str,
    db: Arc<dyn StorageBackend>,
) -> Result<Option<String>> {
    use callimachus_core::query::types::{ReadDepth, ReadInput};
    let engine = CorrectionsEngine::load(db.as_ref(), corpus_id)?;
    let svc = QueryService::with_corrections(db, engine)
        .with_adapters(Arc::new(crate::commands::index::default_registry()));
    Ok(
        match svc.read(ReadInput {
            corpus_id: Some(corpus_id.to_string()),
            location: location.to_string(),
            depth: ReadDepth::Full,
            annotate: true,
        }) {
            ToolResult::Ok(s) => s.data.content,
            _ => None,
        },
    )
}

/// Return all correction records for `corpus_id`, ordered by `applied_at ASC`.
pub fn run_corrections(corpus_id: &str, db: &dyn StorageBackend) -> Result<Vec<Correction>> {
    Ok(db.correction_list(corpus_id)?)
}

/// Print one entity with the facts anchored on it; unconfirmed facts are
/// tagged "(inferred)" / "(unknown)".
pub fn run_entity(corpus_id: &str, name_or_id: &str, db: Arc<dyn StorageBackend>) -> Result<()> {
    db.corpus_require(corpus_id)?;
    let engine = CorrectionsEngine::load(db.as_ref(), corpus_id)?;
    let svc = QueryService::with_corrections(db, engine);
    match svc.entity(EntityInput {
        corpus_id: corpus_id.to_string(),
        name_or_id: name_or_id.to_string(),
        kind: None,
    }) {
        ToolResult::Ok(s) => {
            print!("{}", entity_text(&s.data));
            Ok(())
        }
        _ => anyhow::bail!("no entity '{name_or_id}' in corpus '{corpus_id}'"),
    }
}

/// Print what the LLM passes would be given for an entity: the verified-context
/// block and the field-annotated source. No LLM is called.
pub fn run_grounding(
    corpus_id: &str,
    name_or_id: &str,
    mode: Option<&str>,
    db: Arc<dyn StorageBackend>,
) -> Result<()> {
    print!("{}", grounding_text(corpus_id, name_or_id, mode, db)?);
    Ok(())
}

/// The text `calli inspect grounding` prints.
pub fn grounding_text(
    corpus_id: &str,
    name_or_id: &str,
    mode: Option<&str>,
    db: Arc<dyn StorageBackend>,
) -> Result<String> {
    use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
    let corpus = db.corpus_require(corpus_id)?;
    let requested = mode
        .map(str::parse::<GroundingMode>)
        .transpose()
        .map_err(|e| anyhow::anyhow!(e))?;
    let engine = CorrectionsEngine::load(db.as_ref(), corpus_id)?;
    let entity = match QueryService::with_corrections(Arc::clone(&db), engine).entity(EntityInput {
        corpus_id: corpus_id.to_string(),
        name_or_id: name_or_id.to_string(),
        kind: None,
    }) {
        ToolResult::Ok(s) => s.data.entity,
        _ => anyhow::bail!("no entity '{name_or_id}' in corpus '{corpus_id}'"),
    };
    let content = entity
        .first_location
        .as_ref()
        .and_then(|l| db.chunk_get_by_uri(&l.uri()).ok().flatten())
        .map(|c| c.content)
        .unwrap_or_default();
    let adapter = crate::commands::index::resolve_adapter(
        &corpus,
        &crate::commands::index::default_registry(),
    )?;
    let ctx = GroundingContext::load(Arc::clone(&db), &corpus, adapter, requested)?;
    let g = ctx.build_for(&entity, &content)?;
    let mut out = format!(
        "{} [{}] grounding={}\n\n",
        entity.canonical_name,
        entity.kind,
        ctx.mode.name()
    );
    if g.block.is_empty() {
        out.push_str("(no verified context)\n");
    } else {
        out.push_str(&g.block);
        out.push('\n');
    }
    if let Some(annotated) = &g.annotated_content {
        out.push_str("\nAnnotated source:\n");
        out.push_str(annotated);
        if !annotated.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// Text rendering of an entity and its anchored facts, references and variants.
/// With a knowledge-base build each fact and claim shows its status (verified
/// unmarked) and its observations; LLM artifacts are always `(inferred)`.
pub fn entity_text(out: &EntityOutput) -> String {
    use callimachus_core::kb::report::{evidence_line, status_marker};
    let mut s = format!("{} [{}]\n", out.entity.canonical_name, out.entity.kind);
    for a in &out.llm_artifacts {
        s.push_str(&format!("{} (inferred): {}\n", a.kind, a.text));
    }
    for f in &out.facts {
        s.push_str(&fact_line(f));
        s.push('\n');
        for e in &f.observations {
            s.push_str(&format!("  {}\n", evidence_line(e)));
        }
    }
    for c in &out.claims {
        let source = c
            .source
            .as_deref()
            .map(|x| format!(" (source: {x})"))
            .unwrap_or_default();
        s.push_str(&format!(
            "claim: {} [{}]{}  {}{source}\n",
            c.id,
            c.origin,
            status_marker(c.status, c.perturbed_runs.len()),
            c.text
        ));
        for e in &c.observations {
            s.push_str(&format!("  {}\n", evidence_line(e)));
        }
    }
    if let Some(r) = &out.routine_status {
        s.push_str(&routine_status_text(r));
    }
    for r in &out.reference {
        s.push_str(&format!(
            "reference: {}/{}{}  {}\n",
            r.corpus_id,
            r.name,
            confidence_tag(&r.confidence),
            r.summary.as_deref().unwrap_or("")
        ));
    }
    for v in &out.variants {
        s.push_str(&format!(
            "variant: {}{}  {}\n",
            v.id,
            confidence_tag(&v.confidence),
            v.summary.as_deref().unwrap_or("")
        ));
    }
    if let Some(c) = &out.coverage {
        s.push_str(&coverage_text(c));
    }
    s
}

/// The routine status of a function entity: its role claim (or LLM purpose)
/// and the reasons given for its unreached code.
fn routine_status_text(r: &serde_json::Value) -> String {
    let str_of = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let role = match r["role"].as_str() {
        Some(role) => format!("role {role}"),
        None if r["llm_purpose"] == true => "LLM purpose only".to_string(),
        None => "no role claimed".to_string(),
    };
    let mut s = format!("routine status: {} ({role})", str_of(&r["status"]));
    if r["unreached"] == true {
        s.push_str("; unreached (with reason)");
    }
    s.push('\n');
    for x in r["reasons"].as_array().into_iter().flatten() {
        s.push_str(&format!(
            "  reason: {} {} {}: {}\n",
            str_of(&x["kind"]),
            str_of(&x["basis"]),
            callimachus_core::kb::snapshot::fmt_addr(x["target"].as_u64().unwrap_or(0)),
            str_of(&x["reason"])
        ));
    }
    s
}

/// The short `coverage:` section of a function entity.
fn coverage_text(c: &serde_json::Value) -> String {
    let str_of = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let blocks = c["blocks"].as_array().cloned().unwrap_or_default();
    let reached = blocks.iter().filter(|b| b["status"] == "reached").count();
    let mut s = format!(
        "coverage: {}; blocks {reached}/{} reached; runs {} ({} poked)\n",
        str_of(&c["status"]),
        blocks.len(),
        c["runs"],
        c["poked_runs"]
    );
    let static_only: Vec<String> = blocks
        .iter()
        .filter(|b| b["status"] != "reached")
        .map(|b| format!("{}-{}", str_of(&b["start"]), str_of(&b["end"])))
        .collect();
    if !static_only.is_empty() {
        s.push_str(&format!(
            "  static-only blocks: {}\n",
            static_only.join(", ")
        ));
    }
    let states: Vec<String> = c["states"]
        .as_array()
        .map(|a| a.iter().map(str_of).collect())
        .unwrap_or_default();
    if !states.is_empty() {
        s.push_str(&format!("  states: {}\n", states.join(", ")));
    }
    if !c["first"].is_null() {
        s.push_str(&format!(
            "  first: run {} frame {}\n",
            str_of(&c["first"]["run"]),
            c["first"]["frame"]
        ));
    }
    let from: Vec<String> = c["entered_from"]
        .as_array()
        .map(|a| a.iter().map(|e| str_of(&e["from"])).collect())
        .unwrap_or_default();
    if !from.is_empty() {
        s.push_str(&format!("  entered from: {}\n", from.join(", ")));
    } else if c["entered_by_interrupt"] == true {
        s.push_str("  entered by interrupt\n");
    }
    let topics: Vec<String> = c["topics"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|t| format!("{} by {}", str_of(&t["topic"]), str_of(&t["basis"])))
                .collect()
        })
        .unwrap_or_default();
    if !topics.is_empty() {
        s.push_str(&format!(
            "  topics: {}{}\n",
            topics.join(", "),
            if c["player_facing"] == true {
                " (player-facing)"
            } else {
                ""
            }
        ));
    }
    s
}

/// Assemble and print a diegesis (narrative explanation) for `entity` in `corpus_id`.
/// Uses BFS over call edges via the query service.
pub fn run_diegesis(
    corpus_id: &str,
    entity: &str,
    max_depth: Option<u8>,
    db: Arc<dyn StorageBackend>,
) -> Result<()> {
    let svc = QueryService::new(db);
    // Try the input as an entity ID first; fall back to module prefix (name) lookup.
    // This lets both `calli inspect diegesis <corpus> <entity-id>` and
    // `calli inspect diegesis <corpus> <entity-name>` work from the CLI.
    let input = ExplainComponentInput {
        topic: None,
        corpus_id: corpus_id.to_string(),
        entity_id: None,
        module_prefix: Some(entity.to_string()),
        max_depth,
    };
    match svc.explain_component(input) {
        ToolResult::Ok(s) => {
            println!("{}", s.data.narrative);
            Ok(())
        }
        ToolResult::Err(e) => {
            let msg = match &e.error {
                callimachus_core::types::ToolError::NotFound { suggestions } => {
                    let hint = suggestions
                        .as_deref()
                        .map(|s| format!(": did you mean one of {:?}?", s))
                        .unwrap_or_default();
                    format!("entity not found{hint}")
                }
                callimachus_core::types::ToolError::Error { message, .. } => message.clone(),
                callimachus_core::types::ToolError::Ambiguous { candidates } => {
                    format!("ambiguous entity; candidates: {:?}", candidates)
                }
                callimachus_core::types::ToolError::InvalidInput { message } => {
                    format!("invalid input: {message}")
                }
            };
            anyhow::bail!("{msg}")
        }
    }
}

/// Print entity-link corrections for a collection, optionally filtered by kind.
/// Format: KIND | FROM | TO | NOTE
pub fn run_collection_links(
    collection_id: &str,
    kind_filter: Option<&str>,
    db: &dyn StorageBackend,
) -> Result<()> {
    // Validate collection exists.
    db.collection_require(collection_id)?;

    let corrections = db.correction_list_for_collection(collection_id)?;

    // Filter to EntityLink, optionally by kind.
    let links: Vec<_> = corrections
        .iter()
        .filter_map(|c| {
            if let CorrectionKind::EntityLink {
                corpus_a_id,
                entity_a_id,
                corpus_b_id,
                entity_b_id,
                kind,
                note,
            } = &c.kind
            {
                if kind_filter.is_some_and(|kf| kind.as_str() != kf) {
                    return None;
                }
                Some((
                    corpus_a_id,
                    entity_a_id,
                    corpus_b_id,
                    entity_b_id,
                    kind,
                    note,
                ))
            } else {
                None
            }
        })
        .collect();

    if links.is_empty() {
        println!("(no entity links)");
        return Ok(());
    }

    let sep = if *links[0].4 == EntityLinkKind::SameAs {
        "↔"
    } else {
        "→"
    };
    println!(
        "{:<12}  {:<42}  {}  {:<42}  NOTE",
        "KIND", "FROM", sep, "TO"
    );
    println!("{}", "-".repeat(110));
    for (ca, ea, cb, eb, kind, note) in links {
        let from = format!("{ca}/{ea}");
        let to = format!("{cb}/{eb}");
        let arrow = if *kind == EntityLinkKind::SameAs {
            "↔"
        } else {
            "→"
        };
        let note_str = note.as_deref().unwrap_or("");
        println!(
            "{:<12}  {:<42}  {arrow}  {:<42}  {note_str}",
            kind.as_str(),
            from,
            to
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// An estimate counts as made for a run when it was stored for the same pass
/// and selection no more than this long before the run started.
const ESTIMATE_WINDOW_HOURS: i64 = 24;

/// The text `calli inspect runs` prints: each run with its actual calls,
/// tokens and cost, and next to them the estimate made for the same pass and
/// selection in the 24 hours before it (`-` when there was none).
pub fn runs_text(corpus_id: &str, limit: usize, db: &dyn StorageBackend) -> Result<String> {
    use callimachus_llm::pricing::estimate_cost_usd;
    let runs = db.run_latest(corpus_id, limit)?;
    let estimates = db.estimate_list(corpus_id)?;
    let when = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok();
    let mut table = crate::output::Table::new(vec![
        "PASS",
        "STATUS",
        "STARTED",
        "CHUNKS",
        "ENTITIES",
        "CALLS",
        "IN_TOK",
        "OUT_TOK",
        "COST",
        "EST_CALLS",
        "EST_IN_TOK",
        "EST_OUT_TOK",
        "EST_COST",
    ]);
    for run in runs.iter().take(limit) {
        let s = &run.stats;
        let estimate = s.selection.as_deref().and_then(|selection| {
            let started = when(&run.started_at)?;
            estimates.iter().find(|e| {
                e.pass == run.pass
                    && e.selection == selection
                    && when(&e.created_at).is_some_and(|made| {
                        let age = started.signed_duration_since(made);
                        age >= chrono::Duration::zero()
                            && age <= chrono::Duration::hours(ESTIMATE_WINDOW_HOURS)
                    })
            })
        });
        let model = run.provider.as_deref().unwrap_or("");
        let cost = match (s.cost_usd, s.equivalent_cost_usd, s.tokens_in, s.tokens_out) {
            (Some(c), _, _, _) => format!("${c:.2}"),
            (None, Some(c), _, _) => format!("${c:.2} (API-equivalent)"),
            (None, None, Some(i), Some(o)) => {
                format!("${:.2} (API-equivalent)", estimate_cost_usd(model, i, o))
            }
            _ => "-".to_string(),
        };
        let tokens = |t: Option<u64>| t.map_or("-".to_string(), |n| n.to_string());
        table.add_row(vec![
            run.pass.clone(),
            run.status.clone(),
            run.started_at.clone(),
            format!("{}/{}", s.processed, s.processed + s.skipped + s.failed),
            "-".to_string(),
            tokens(s.requests_made),
            tokens(s.tokens_in),
            tokens(s.tokens_out),
            cost,
            estimate.map_or("-".to_string(), |e| e.calls.to_string()),
            estimate.map_or("-".to_string(), |e| e.input_tokens.to_string()),
            estimate.map_or("-".to_string(), |e| e.output_tokens.to_string()),
            estimate.map_or("-".to_string(), |e| {
                format!(
                    "${:.2}",
                    estimate_cost_usd(&e.model, e.input_tokens, e.output_tokens)
                )
            }),
        ]);
    }
    Ok(table.render())
}

#[cfg(test)]
mod tests {
    use super::*;
    use callimachus_core::corrections::types::CorrectionKind;
    use callimachus_core::storage::SqliteBackend;
    use callimachus_core::types::chunk::Chunk;
    use callimachus_core::types::corpus::Corpus;
    use callimachus_core::types::entity::Entity;
    use callimachus_core::types::location::Location;

    const CORPUS: &str = "test-corpus";

    fn seed_corpus(db: &dyn StorageBackend) {
        let corpus = Corpus::new(
            CORPUS.to_string(),
            "Test Corpus".to_string(),
            "book".to_string(),
            "/tmp/dummy".to_string(),
        );
        db.corpus_insert(&corpus).unwrap();
    }

    fn seed_entity(
        db: &dyn StorageBackend,
        id: &str,
        name: &str,
        kind: &str,
        confidence: f32,
        count: u32,
    ) -> Entity {
        let e = Entity {
            id: id.to_string(),
            corpus_id: CORPUS.to_string(),
            canonical_name: name.to_string(),
            kind: kind.to_string(),
            abstract_kind: String::new(),
            aliases: vec![],
            description: None,
            first_location: None,
            last_location: None,
            appearance_count: count,
            confidence,
            provenance: None,
            start_line: None,
            end_line: None,
        };
        db.entity_upsert(&e).unwrap();
        e
    }

    fn seed_chunk(db: &dyn StorageBackend, uri: &str) -> Chunk {
        let loc = Location::parse(uri).unwrap();
        let chunk = Chunk::new(
            CORPUS.to_string(),
            None,
            "chapter".to_string(),
            loc,
            format!("content of {uri}"),
        );
        db.chunk_upsert(&chunk).unwrap();
        chunk
    }

    fn seed_correction(db: &dyn StorageBackend, kind: CorrectionKind) {
        db.correction_insert(Some(CORPUS), None, &kind).unwrap();
    }

    #[test]
    fn entity_text_tags_unconfirmed_facts() {
        use callimachus_core::query::types::EntityFact;
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);
        let entity = seed_entity(&db, "e1", "obj+0x4", "field", 0.5, 1);
        let fact = |id: &str, c: &str| EntityFact {
            id: id.into(),
            kind: "field".into(),
            summary: "x".into(),
            confidence: c.into(),
            evidence: vec![],
            notes: None,
            status: None,
            stale: None,
            observations: vec![],
            perturbed_runs: vec![],
        };
        let out = EntityOutput {
            entity,
            facts: vec![fact("a", "inferred"), fact("b", "confirmed")],
            reference: vec![],
            variants: vec![],
            coverage: None,
            claims: vec![],
            llm_artifacts: vec![],
            routine_status: None,
        };
        let text = entity_text(&out);
        assert!(text.contains("fact: a [field] (inferred)  x"), "{text}");
        assert!(text.contains("fact: b [field]  x"), "{text}");
    }

    /// Filtering by kind="character" returns only the 2 character entities, not the place.
    #[test]
    fn test_inspect_entities_filter_kind() {
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);
        seed_entity(&db, "e1", "Eisenhorn", "character", 0.9, 30);
        seed_entity(&db, "e2", "Ravenor", "character", 0.8, 20);
        seed_entity(&db, "e3", "Gershom", "place", 0.7, 5);

        let results = run_entities(CORPUS, None, Some("character"), None, None, &db).unwrap();

        assert_eq!(
            results.len(),
            2,
            "only the two character entities should be returned"
        );
        for e in &results {
            assert_eq!(
                e.kind, "character",
                "all returned entities should be characters"
            );
        }
    }

    /// Filtering by min_confidence=0.9 returns only the entity with confidence >= 0.9.
    #[test]
    fn test_inspect_entities_min_confidence() {
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);
        seed_entity(&db, "e1", "HighConf", "character", 0.95, 10);
        seed_entity(&db, "e2", "LowConf", "character", 0.5, 8);

        let results = run_entities(CORPUS, None, None, Some(0.9), None, &db).unwrap();

        assert_eq!(
            results.len(),
            1,
            "only the high-confidence entity should pass the filter"
        );
        assert_eq!(results[0].id, "e1");
    }

    /// run_chunk returns Some for a URI that exists in the database.
    #[test]
    fn test_inspect_chunk_valid() {
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);
        seed_chunk(&db, "calli://test-corpus/ch/1");

        let result = run_chunk("calli://test-corpus/ch/1", &db).unwrap();
        assert!(result.is_some(), "should find the seeded chunk");
    }

    /// run_chunk returns Ok(None) — not an error — for a URI that does not exist.
    #[test]
    fn test_inspect_chunk_invalid() {
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);

        let result = run_chunk("calli://test-corpus/ch/nonexistent", &db).unwrap();
        assert!(
            result.is_none(),
            "missing chunk should be Ok(None), not an error"
        );
    }

    /// run_corrections returns all stored correction records for the corpus.
    #[test]
    fn test_inspect_corrections_count() {
        let db = SqliteBackend::open_in_memory().unwrap();
        seed_corpus(&db);
        seed_entity(&db, "e1", "Alpha", "character", 0.8, 5);
        seed_entity(&db, "e2", "Beta", "character", 0.7, 3);

        seed_correction(
            &db,
            CorrectionKind::Rename {
                entity_id: "e1".to_string(),
                new_name: "NewAlpha".to_string(),
            },
        );
        seed_correction(
            &db,
            CorrectionKind::Merge {
                entity_a_id: "e1".to_string(),
                entity_b_id: "e2".to_string(),
                canonical_id: "e1".to_string(),
            },
        );

        let records = run_corrections(CORPUS, &db).unwrap();
        assert_eq!(records.len(), 2, "should return all 2 stored corrections");
    }
}
