//! `calli kb …`: evidence runs, the coverage build, the report, expansions
//! and code seeds. See `docs/knowledge-base.md`. Nothing here calls an LLM.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use callimachus_core::kb::{build, fresh, report};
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
        /// Re-hash every evidence file instead of trusting the parse cache's
        /// size and mtime record. Use for final and acceptance builds.
        #[arg(long)]
        verify: bool,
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
        /// With `blocks.needs-reason`: only routines player-facing by one of
        /// these bases (write, table, read, fact), comma-separated.
        #[arg(long, value_delimiter = ',')]
        basis: Vec<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        limit: Option<usize>,
    },

    /// Print one fact or claim with its status and evidence. With `--require`
    /// and a different status, prints `refused: <id> is <status>` and exits 3.
    Fact {
        corpus_id: String,
        /// A fact or claim id, or an address.
        fact: String,
        /// Refuse unless the status is this one (`verified`, `inferred`,
        /// `contradicted`, `open`).
        #[arg(long)]
        require: Option<String>,
        #[arg(long)]
        json: bool,
    },

    /// Write the hidden-code regions as a code-seeds file for the decompiler.
    Seeds {
        corpus_id: String,
        #[arg(long)]
        out: PathBuf,
        /// A decompile manifest: its failed targets are marked `failed: true`
        /// in the seeds, listed once and no longer fed to the decompiler.
        #[arg(long)]
        failed_from: Option<PathBuf>,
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

impl KbCommand {
    /// True when the command only reads the store (`seeds` writes a file, not
    /// the store).
    pub fn is_read_only(&self) -> bool {
        match self {
            KbCommand::Runs(KbRunsCommand::List { .. })
            | KbCommand::Report { .. }
            | KbCommand::Show { .. }
            | KbCommand::Fact { .. }
            | KbCommand::Seeds { .. } => true,
            KbCommand::Runs(_) | KbCommand::Build { .. } => false,
        }
    }
}

pub fn run(cmd: KbCommand, db_arc: Arc<dyn StorageBackend>) -> Result<()> {
    let db = db_arc.as_ref();
    let text = match cmd {
        KbCommand::Runs(KbRunsCommand::Add { corpus_id, dirs }) => runs_add(db, &corpus_id, &dirs)?,
        KbCommand::Runs(KbRunsCommand::List { corpus_id }) => runs_list(db, &corpus_id)?,
        KbCommand::Runs(KbRunsCommand::Remove { corpus_id, run_id }) => {
            runs_remove(db, &corpus_id, &run_id)?
        }
        KbCommand::Build {
            corpus_id,
            config,
            verify,
        } => build_output_with(&db_arc, &corpus_id, &config, verify)?,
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
            basis,
            json,
            limit,
        } => show_cmd(
            db,
            &corpus_id,
            &key,
            &report::ExpandOptions {
                topic,
                player_facing,
                basis,
                limit,
            },
            json,
        )?,
        KbCommand::Seeds {
            corpus_id,
            out,
            failed_from,
        } => seeds_cmd(db, &corpus_id, &out, failed_from.as_deref())?,
        KbCommand::Fact {
            corpus_id,
            fact,
            require,
            json,
        } => {
            let (text, code) = fact_cmd(db, &corpus_id, &fact, require.as_deref(), json)?;
            print!("{text}");
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
    };
    print!("{text}");
    Ok(())
}

/// Exit code of `kb fact --require` when the status differs.
pub const REFUSED_EXIT: i32 = 3;

/// `kb fact`: the claim (fact or claims-file claim) with its status and
/// evidence, from the latest build. Returns the text and the exit code.
pub fn fact_cmd(
    db: &dyn StorageBackend,
    corpus_id: &str,
    fact: &str,
    require: Option<&str>,
    json: bool,
) -> Result<(String, i32)> {
    let required = match require {
        None => None,
        Some(r) => Some(callimachus_core::kb::Status::parse(r).with_context(|| {
            format!("unknown status {r:?} (expected verified, inferred, contradicted or open)")
        })?),
    };
    let (s, _) = latest(db, corpus_id)?;
    let claim = callimachus_core::kb::report::find_claim(&s, fact).with_context(|| {
        format!("no fact or claim {fact:?} in the latest knowledge-base build of {corpus_id:?}")
    })?;
    let stale = fresh::staleness(db, corpus_id, &s)?;
    let (shown, reason) = stale.shown(claim);
    if let Some(r) = required
        && fresh::ShownStatus::from(r) != shown
    {
        let text = match (json, reason) {
            (true, Some(reason)) => format!(
                "{}\n",
                serde_json::json!({"refused": {"fact": claim.id, "status": shown,
                    "reason": fresh::stale_line(&claim.id, reason)}})
            ),
            (true, None) => format!(
                "{}\n",
                serde_json::json!({"refused": {"fact": claim.id, "status": shown}})
            ),
            (false, Some(reason)) => {
                format!("refused: {}\n", fresh::stale_line(&claim.id, reason))
            }
            (false, None) => format!("refused: {} is {}\n", claim.id, shown),
        };
        return Ok((text, REFUSED_EXIT));
    }
    let text = if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report::claim_json_shown(claim, &s, shown, reason))?
        )
    } else {
        let mut t = report::claim_text(claim, "");
        if let Some(reason) = reason {
            t.push_str(&format!("  {}\n", fresh::stale_line(&claim.id, reason)));
        }
        t.push_str(&format!(
            "  status {} (base {}); origin {}{}\n",
            claim.status,
            claim.base,
            claim.origin,
            claim
                .confidence
                .as_deref()
                .map(|c| format!("; confidence {c}"))
                .unwrap_or_default()
        ));
        t
    };
    Ok((text, 0))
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
#[cfg(test)]
pub fn build_cmd(db: &dyn StorageBackend, corpus_id: &str, config: &Path) -> Result<String> {
    build_cmd_with(db, corpus_id, config, false)
}

/// [`build_cmd`]; with `verify`, every evidence file is re-hashed (the parse
/// cache's size and mtime shortcut is ignored).
pub fn build_cmd_with(
    db: &dyn StorageBackend,
    corpus_id: &str,
    config: &Path,
    verify: bool,
) -> Result<String> {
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
    let outcome = build::build_with(
        db,
        corpus_id,
        &code,
        &bytes,
        &config.display().to_string(),
        &build::BuildOptions { verify },
    )?;
    let text = report::report_text(&outcome.snapshot, outcome.previous.as_ref(), None);
    let mut out: String = text.lines().take(5).map(|l| format!("{l}\n")).collect();
    out.push_str(&report::diff_line(
        &outcome.snapshot,
        outcome.previous.as_ref(),
    ));
    out.push('\n');
    out.push_str(&format!(
        "parsed {} run{} (others unchanged since they were last parsed)\n",
        outcome.parsed_runs,
        if outcome.parsed_runs == 1 { "" } else { "s" }
    ));
    for u in &outcome.uncached {
        out.push_str(&format!("warning: {u}\n"));
    }
    for w in &outcome.snapshot.warnings {
        out.push_str(&format!("warning: {w}\n"));
    }
    if !outcome.stored {
        out.push_str("same result as the last build; nothing stored\n");
    }
    Ok(out)
}

/// What `calli kb build` prints: the build summary, then how many entities'
/// purposes were made with a grounding that the new snapshot changed. Neither
/// step calls an LLM.
#[cfg(test)]
pub fn build_output(
    db: &Arc<dyn StorageBackend>,
    corpus_id: &str,
    config: &Path,
) -> Result<String> {
    build_output_with(db, corpus_id, config, false)
}

/// [`build_output`] with `--verify`.
pub fn build_output_with(
    db: &Arc<dyn StorageBackend>,
    corpus_id: &str,
    config: &Path,
    verify: bool,
) -> Result<String> {
    let mut out = build_cmd_with(db.as_ref(), corpus_id, config, verify)?;
    match changed_grounding_hint(db, corpus_id) {
        Ok(Some(hint)) => {
            out.push_str(&hint);
            out.push('\n');
        }
        Ok(None) => {}
        Err(e) => eprintln!("warning: could not count entities with changed grounding: {e}"),
    }
    Ok(out)
}

/// How many entities have a purpose made with another observed grounding than
/// the latest snapshot gives them (purpose pass only, as the facts-import hint
/// does). `None` when the snapshot has no resolved run, so nothing is observed.
pub fn changed_grounding_hint(
    db: &Arc<dyn StorageBackend>,
    corpus_id: &str,
) -> Result<Option<String>> {
    use callimachus_core::indexing::EntityFilter;
    use callimachus_core::indexing::grounding::GroundingMode;
    use callimachus_core::indexing::observations::has_resolved_run;
    use callimachus_core::indexing::staleness::{StalePass, StaleReason, find_stale};

    let Some((snapshot, _)) = build::latest(db.as_ref(), corpus_id)? else {
        return Ok(None);
    };
    if !has_resolved_run(&snapshot) {
        return Ok(None);
    }
    let corpus = db.corpus_require(corpus_id)?;
    let adapter = crate::commands::index::resolve_adapter(
        &corpus,
        &crate::commands::index::default_registry(),
    )?;
    let changed = find_stale(
        db,
        &corpus,
        adapter,
        &[StalePass::Purpose],
        &EntityFilter::All,
        Some(GroundingMode::Observed),
    )?
    .iter()
    .filter(|e| e.reason == StaleReason::GroundingChanged)
    .count();
    Ok(Some(if changed == 0 {
        "0 entities have changed grounding (observed)".to_string()
    } else {
        format!(
            "{changed} entities have changed grounding (observed); run `calli stale {corpus_id}` to list them"
        )
    }))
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
    let (s, prev) = latest(db, corpus_id)?;
    if json {
        let v = report::expand_with(&s, prev.as_ref(), key, opts).map_err(anyhow::Error::msg)?;
        Ok(format!("{}\n", serde_json::to_string_pretty(&v)?))
    } else {
        report::expand_text_with(&s, prev.as_ref(), key, opts).map_err(anyhow::Error::msg)
    }
}

/// `about`: the routine and block holding an address, from the latest build.
pub fn about_cmd(
    db: &dyn StorageBackend,
    corpus_id: &str,
    address: &str,
    json: bool,
) -> Result<String> {
    let (s, _) = latest(db, corpus_id)?;
    let addr = callimachus_core::corrections::address::parse_address(address)
        .with_context(|| format!("{address:?} is not an address"))?;
    let hit = callimachus_core::kb::about::about(&s, addr)
        .with_context(|| format!("no routine holds {address}"))?;
    Ok(if json {
        format!("{}\n", serde_json::to_string_pretty(&hit.to_json())?)
    } else {
        hit.to_text()
    })
}

/// `kb seeds`: writes the cumulative seeds file. When `out` already holds the
/// seeds of earlier rounds, they are kept and the new hidden regions are added,
/// so `decompile --seeds` converges. Stop when a round adds no seed, or only
/// failed ones (see `docs/knowledge-base.md`).
pub fn seeds_cmd(
    db: &dyn StorageBackend,
    corpus_id: &str,
    out: &Path,
    failed_from: Option<&Path>,
) -> Result<String> {
    let newly_failed = match failed_from {
        Some(p) => failed_targets(p)?,
        None => BTreeSet::new(),
    };
    let (s, _) = latest(db, corpus_id)?;
    let prior: Option<serde_json::Value> = match std::fs::read_to_string(out) {
        Ok(text) => Some(
            serde_json::from_str(&text)
                .with_context(|| format!("{} is not a code-seeds file", out.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", out.display())),
    };
    let Some(m) = report::merge_seeds(&s, prior.as_ref(), &newly_failed) else {
        return Ok("no hidden code to seed (regions inside a routine range are review items); no seeds file written\n".into());
    };
    // Write the file even when no seed is left, so a stale earlier file cannot
    // feed failed seeds to the decompiler again.
    std::fs::write(out, format!("{}\n", serde_json::to_string_pretty(&m.file)?))
        .with_context(|| format!("writing {}", out.display()))?;
    if m.active == 0 {
        bail!(
            "every seed could not be made a routine ({} failed); wrote {} with an empty `seeds` list and the failed entries, \
             so the loop has converged, stop. The decompiler refuses a seeds file with an empty list, which is what stops it \
             from running on these seeds again",
            m.failed,
            out.display()
        );
    }
    let mut msg = format!(
        "wrote {} seeds to {} ({} new this round, {} could not be made a routine)\n",
        m.active,
        out.display(),
        m.new,
        m.failed
    );
    if m.new == 0 {
        msg.push_str("no new seeds: the loop has converged, stop\n");
    }
    Ok(msg)
}

/// The failed targets of a decompile manifest: the addresses under its
/// `failed` (or `failed_targets`) array, each a string or an object with an
/// `address` or `target` string. Keys are normalised like seed addresses.
fn failed_targets(path: &Path) -> Result<BTreeSet<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading decompile manifest {}", path.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a decompile manifest", path.display()))?;
    let list = ["failed", "failed_targets"]
        .iter()
        .find_map(|k| v.get(k).and_then(|a| a.as_array()))
        .with_context(|| {
            format!(
                "{} has no `failed` or `failed_targets` list",
                path.display()
            )
        })?;
    let mut out = BTreeSet::new();
    for item in list {
        let addr = item.as_str().or_else(|| {
            ["address", "target"]
                .iter()
                .find_map(|k| item.get(k).and_then(|a| a.as_str()))
        });
        let a = addr
            .and_then(callimachus_core::corrections::address::parse_address)
            .with_context(|| format!("failed target {item} is not an address"))?;
        out.insert(callimachus_core::kb::snapshot::fmt_addr(a));
    }
    Ok(out)
}
