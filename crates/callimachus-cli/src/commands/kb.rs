//! `calli kb …`: evidence runs, the coverage build, the report, expansions
//! and code seeds. See `docs/knowledge-base.md`. Nothing here calls an LLM.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use callimachus_core::kb::{build, report};
use callimachus_core::storage::StorageBackend;
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum KbCommand {
    /// Register, list and remove evidence runs.
    #[command(subcommand)]
    Runs(KbRunsCommand),

    /// Join the code map, facts and registered runs; store the snapshot.
    Build {
        corpus_id: String,
        /// Knowledge-base config file (JSON, format 1).
        #[arg(long)]
        config: PathBuf,
    },

    /// Print the coverage report of the latest build.
    Report {
        corpus_id: String,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
        /// Restrict routine and block counts to one topic.
        #[arg(long)]
        topic: Option<String>,
    },

    /// Expand one count of the report (e.g. `blocks.static-only`, `hidden`).
    Show {
        corpus_id: String,
        key: String,
        #[arg(long)]
        topic: Option<String>,
        /// Only routines in player-facing topics.
        #[arg(long)]
        player_facing: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        limit: Option<usize>,
    },

    /// Write the hidden-code regions as a code-seeds file for the decompiler.
    Seeds {
        corpus_id: String,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum KbRunsCommand {
    /// Register run folders (absolute path and run id).
    Add {
        corpus_id: String,
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
    },
    /// List registered runs.
    List { corpus_id: String },
    /// Unregister a run by id.
    Remove { corpus_id: String, run_id: String },
}

pub fn run(cmd: KbCommand, db: Arc<dyn StorageBackend>) -> Result<()> {
    let db = db.as_ref();
    let text = match cmd {
        KbCommand::Runs(KbRunsCommand::Add { corpus_id, dirs }) => runs_add(db, &corpus_id, &dirs)?,
        KbCommand::Runs(KbRunsCommand::List { corpus_id }) => runs_list(db, &corpus_id)?,
        KbCommand::Runs(KbRunsCommand::Remove { corpus_id, run_id }) => {
            runs_remove(db, &corpus_id, &run_id)?
        }
        KbCommand::Build { corpus_id, config } => build_cmd(db, &corpus_id, &config)?,
        KbCommand::Report {
            corpus_id,
            json,
            topic,
        } => report_cmd(db, &corpus_id, json, topic.as_deref())?,
        KbCommand::Show {
            corpus_id,
            key,
            topic,
            player_facing,
            json,
            limit,
        } => show_cmd(
            db,
            &corpus_id,
            &key,
            &report::ExpandOptions {
                topic,
                player_facing,
                limit,
            },
            json,
        )?,
        KbCommand::Seeds { corpus_id, out } => seeds_cmd(db, &corpus_id, &out)?,
    };
    print!("{text}");
    Ok(())
}

/// `kb runs add`: register each folder; prints one line per run.
pub fn runs_add(db: &dyn StorageBackend, corpus_id: &str, dirs: &[PathBuf]) -> Result<String> {
    let mut out = String::new();
    for d in dirs {
        let id = build::register_run(db, corpus_id, d)?;
        out.push_str(&format!("registered {id}\n"));
    }
    Ok(out)
}

pub fn runs_list(db: &dyn StorageBackend, corpus_id: &str) -> Result<String> {
    db.corpus_require(corpus_id)?;
    let runs = db.kb_run_list(corpus_id)?;
    if runs.is_empty() {
        return Ok("no runs registered\n".into());
    }
    Ok(runs
        .into_iter()
        .map(|(id, path)| format!("{id}\t{path}\n"))
        .collect())
}

pub fn runs_remove(db: &dyn StorageBackend, corpus_id: &str, run_id: &str) -> Result<String> {
    db.corpus_require(corpus_id)?;
    if !db.kb_run_remove(corpus_id, run_id)? {
        bail!("no run {run_id:?} registered for corpus {corpus_id:?}");
    }
    Ok(format!("removed {run_id}\n"))
}

/// `kb build`: prints the report headline and the diff line.
pub fn build_cmd(db: &dyn StorageBackend, corpus_id: &str, config: &Path) -> Result<String> {
    let corpus = db.corpus_require(corpus_id)?;
    if corpus.kind != "binary-export" {
        bail!(
            "kb build needs a binary-export corpus; {corpus_id:?} is {:?}",
            corpus.kind
        );
    }
    let code = callimachus_adapter_binexport::code_map(Path::new(&corpus.source))
        .with_context(|| format!("reading the code map of {}", corpus.source))?;
    let bytes = std::fs::read(config).with_context(|| format!("reading {}", config.display()))?;
    let outcome = build::build(db, corpus_id, &code, &bytes, &config.display().to_string())?;
    let text = report::report_text(&outcome.snapshot, outcome.previous.as_ref(), None);
    let mut out: String = text.lines().take(4).map(|l| format!("{l}\n")).collect();
    out.push_str(&report::diff_line(
        &outcome.snapshot,
        outcome.previous.as_ref(),
    ));
    out.push('\n');
    if !outcome.stored {
        out.push_str("same result as the last build; nothing stored\n");
    }
    Ok(out)
}

fn latest(
    db: &dyn StorageBackend,
    corpus_id: &str,
) -> Result<(
    callimachus_core::kb::Snapshot,
    Option<callimachus_core::kb::Snapshot>,
)> {
    db.corpus_require(corpus_id)?;
    build::latest(db, corpus_id)?.with_context(|| {
        format!("corpus {corpus_id:?} has no knowledge-base build; run `calli kb build {corpus_id} --config <file>`")
    })
}

pub fn report_cmd(
    db: &dyn StorageBackend,
    corpus_id: &str,
    json: bool,
    topic: Option<&str>,
) -> Result<String> {
    let (s, prev) = latest(db, corpus_id)?;
    Ok(if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report::report_json(&s, prev.as_ref(), topic))?
        )
    } else {
        report::report_text(&s, prev.as_ref(), topic)
    })
}

pub fn show_cmd(
    db: &dyn StorageBackend,
    corpus_id: &str,
    key: &str,
    opts: &report::ExpandOptions,
    json: bool,
) -> Result<String> {
    let (s, _) = latest(db, corpus_id)?;
    if json {
        let v = report::expand(&s, key, opts).map_err(anyhow::Error::msg)?;
        Ok(format!("{}\n", serde_json::to_string_pretty(&v)?))
    } else {
        report::expand_text(&s, key, opts).map_err(anyhow::Error::msg)
    }
}

/// `kb seeds`: writes the file, or nothing when there is no hidden code.
pub fn seeds_cmd(db: &dyn StorageBackend, corpus_id: &str, out: &Path) -> Result<String> {
    let (s, _) = latest(db, corpus_id)?;
    match report::seeds(&s) {
        None => Ok("no hidden code to seed (regions inside a routine range are review items); no seeds file written\n".into()),
        Some(v) => {
            let n = v["seeds"].as_array().map_or(0, Vec::len);
            std::fs::write(out, format!("{}\n", serde_json::to_string_pretty(&v)?))
                .with_context(|| format!("writing {}", out.display()))?;
            Ok(format!("wrote {n} seeds to {}\n", out.display()))
        }
    }
}
