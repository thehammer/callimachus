//! `calli stale`: which entities the next run would re-derive because their
//! grounding changed since their artifacts were made. No LLM is involved.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use callimachus_core::indexing::EntityFilter;
use callimachus_core::indexing::staleness::{
    StaleEntry, StalePass, StaleReason, find_stale, previous_block,
};
use callimachus_core::storage::StorageBackend;
use serde_json::json;

/// Entry point for `calli stale`.
pub fn run(
    corpus_id: &str,
    passes: &[String],
    entities: &[String],
    json: bool,
    why: Option<&str>,
    db: Arc<dyn StorageBackend>,
) -> Result<()> {
    print!(
        "{}",
        stale_text(corpus_id, passes, entities, json, why, db)?
    );
    Ok(())
}

/// The text `calli stale` prints.
pub fn stale_text(
    corpus_id: &str,
    passes: &[String],
    entities: &[String],
    json: bool,
    why: Option<&str>,
    db: Arc<dyn StorageBackend>,
) -> Result<String> {
    let passes = parse_passes(passes)?;
    let corpus = db.corpus_require(corpus_id)?;
    let adapter = crate::commands::index::resolve_adapter(
        &corpus,
        &crate::commands::index::default_registry(),
    )?;
    let filter = EntityFilter::build(entities, corpus_id, db.as_ref())?;
    let stale = find_stale(&db, &corpus, adapter, &passes, &filter, None)?;

    if let Some(name) = why {
        return why_text(db.as_ref(), corpus_id, &stale, name);
    }
    if json {
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&json_report(corpus_id, &passes, &stale))?
        ));
    }
    Ok(list_text(&passes, &stale))
}

fn parse_passes(names: &[String]) -> Result<Vec<StalePass>> {
    let names: Vec<&str> = names
        .iter()
        .flat_map(|n| n.split(','))
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        return Ok(StalePass::ALL.to_vec());
    }
    let mut passes = Vec::new();
    for name in names {
        let pass = StalePass::parse(name).map_err(|e| anyhow!(e))?;
        if !passes.contains(&pass) {
            passes.push(pass);
        }
    }
    Ok(passes)
}

fn list_text(passes: &[StalePass], stale: &[StaleEntry]) -> String {
    let mut out = String::new();
    for e in stale {
        out.push_str(&format!(
            "{:<10} {}  {}\n",
            e.pass.name(),
            e.entity_name,
            e.reason.label()
        ));
    }
    if !stale.is_empty() {
        out.push('\n');
    }
    for &pass in passes {
        let n = stale.iter().filter(|e| e.pass == pass).count();
        out.push_str(&format!("{}: {n} stale\n", pass.name()));
    }
    out
}

fn json_report(corpus_id: &str, passes: &[StalePass], stale: &[StaleEntry]) -> serde_json::Value {
    let mut by_pass = serde_json::Map::new();
    for &pass in passes {
        let entries: Vec<_> = stale
            .iter()
            .filter(|e| e.pass == pass)
            .map(|e| {
                json!({
                    "entity": e.entity_name,
                    "id": e.entity_id,
                    "reason": e.reason.label(),
                })
            })
            .collect();
        by_pass.insert(
            pass.name().to_string(),
            json!({ "count": entries.len(), "entities": entries }),
        );
    }
    json!({ "corpus": corpus_id, "passes": by_pass })
}

/// `--why <entity>`: the block the artifact was made with and the current one.
fn why_text(
    db: &dyn StorageBackend,
    corpus_id: &str,
    stale: &[StaleEntry],
    entity: &str,
) -> Result<String> {
    let matching: Vec<&StaleEntry> = stale
        .iter()
        .filter(|e| e.entity_id == entity || e.entity_name.eq_ignore_ascii_case(entity))
        .collect();
    if matching.is_empty() {
        bail!("'{entity}' is not stale in the selected passes of corpus '{corpus_id}'");
    }
    let mut out = String::new();
    for e in matching {
        out.push_str(&format!(
            "{} {}: {}\n\n",
            e.pass.name(),
            e.entity_name,
            e.reason.label()
        ));
        out.push_str("Previous block:\n");
        match (e.reason, previous_block(db, corpus_id, e)) {
            (StaleReason::NoArtifact, _) => out.push_str("(no artifact yet)\n"),
            (_, Some(block)) if block.is_empty() => out.push_str("(no verified context)\n"),
            (_, Some(block)) => {
                out.push_str(&block);
                out.push('\n');
            }
            (_, None) => out.push_str("previous block not recorded\n"),
        }
        out.push_str("\nCurrent block:\n");
        if e.grounding.block.is_empty() {
            out.push_str("(no verified context)\n");
        } else {
            out.push_str(&e.grounding.block);
            out.push('\n');
        }
        if e.grounding.annotated_content.is_some() {
            out.push_str("\n(the annotated source differs from the stored one)\n");
        }
        out.push('\n');
    }
    Ok(out)
}
