mod commands;
mod config;
mod output;

use anyhow::{Context, Result, bail};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use clap::{Parser, Subcommand};
use commands::collection::CollectionSubcommand;
use commands::corpus::CorpusCommand;
use commands::correct::{CorrectSubcommand, EntityLinkArgs};
use commands::history::HistoryCommand;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(
    name = "calli",
    version,
    about = "Callimachus — a queryable index over arbitrary corpora, exposed as LLM tools",
    long_about = None,
)]
struct Cli {
    /// Path to the Pinakes index file (e.g. index.pinakes).
    /// Overridden by CALLIMACHUS_PINAKES environment variable.
    #[arg(long, global = true, env = "CALLIMACHUS_PINAKES")]
    pinakes: Option<PathBuf>,

    /// Path to the index file [deprecated: use --pinakes].
    /// Overridden by CALLIMACHUS_DB environment variable.
    #[arg(long, global = true, env = "CALLIMACHUS_DB", hide = false)]
    db: Option<PathBuf>,

    /// Log level (error, warn, info, debug, trace).
    #[arg(long, global = true, default_value = "warn", env = "CALLIMACHUS_LOG")]
    log: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage corpora (add, list, status, remove).
    #[command(subcommand)]
    Corpus(CorpusCommand),

    /// Import and inspect confirmed facts (see docs/facts.md).
    #[command(subcommand)]
    Facts(commands::facts::FactsCommand),

    /// Evidence-backed knowledge base: runs, coverage build, report (see docs/knowledge-base.md).
    #[command(subcommand)]
    Kb(commands::kb::KbCommand),
    /// List the entities whose grounding changed since their artifacts were made
    /// (what the next `calli index` would re-derive). No LLM calls.
    Stale {
        corpus_id: String,
        /// Passes to check: summarize, purpose, contract (comma-separated).
        /// Default: all three.
        #[arg(long, value_delimiter = ',')]
        pass: Vec<String>,
        /// Restrict to a subset of entities (repeatable; clauses OR); same
        /// clauses as `calli index --entities`.
        #[arg(long = "entities")]
        entities: Vec<String>,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
        /// Show the previous and current grounding block of one stale entity.
        #[arg(long)]
        why: Option<String>,
    },

    /// Manage collections (add, list, status, add-member, remove-member, remove).
    Collection {
        #[command(subcommand)]
        sub: CollectionCommand,
    },

    /// Index a corpus (or specific passes).
    Index {
        corpus_id: String,
        #[arg(long)]
        pass: Option<String>,
        #[arg(long)]
        from_chunk: Option<String>,
        #[arg(long)]
        dry_run: bool,
        /// Force a full reindex: bypass all "skip if already processed" guards.
        #[arg(long)]
        full: bool,
        /// Disable git-aware file walking; index every file under the source path.
        #[arg(long)]
        no_git_filter: bool,
        /// Fixed concurrency for LLM-heavy passes (purpose, contract).
        /// When omitted, the Anthropic rate-limit headers drive adaptive sizing.
        #[arg(long)]
        concurrency: Option<usize>,
        /// Pin Layer-2 LLM calls to deterministic sampling (temperature 0 +
        /// derived seed) so identical inputs yield byte-identical output.
        #[arg(long)]
        stable_sampling: bool,
        /// Restrict the LLM passes to a subset of entities (repeatable; clauses OR).
        /// Clauses: name:<glob>, kind:<kind>, id:<id or name>, callers-of:<name>,
        /// callees-of:<name>, touches:<name>, kb-topic:<topic>, kb-player-facing,
        /// @<file> (one clause per line).
        #[arg(long = "entities")]
        entities: Vec<String>,
        /// Stop the run after this many LLM calls (resume by re-running).
        #[arg(long)]
        max_calls: Option<u64>,
        /// Stop the run after roughly this many input tokens.
        #[arg(long)]
        max_input_tokens: Option<u64>,
        /// Stop the run after this long (e.g. 90m, 4h, 1h30m).
        #[arg(long)]
        stop_after: Option<String>,
        /// Print the expected cost per LLM pass without calling the LLM or
        /// writing artifacts.
        #[arg(long)]
        estimate: bool,
        /// How much of the fact base goes into the summarize, purpose and
        /// contract prompts: none, facts (verified-context block), full
        /// (block plus field-annotated source) or observed (full plus what
        /// recorded evidence runs showed). Default: observed when the corpus
        /// has a knowledge-base snapshot with a resolved run, else full when
        /// it has facts or reference links, otherwise none.
        #[arg(long, value_parser = ["none", "facts", "full", "observed"])]
        grounding: Option<String>,
    },

    /// Incremental reindex since a commit or date.
    Reindex {
        corpus_id: String,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        provider: Option<String>,
        /// Pin Layer-2 LLM calls to deterministic sampling.
        #[arg(long)]
        stable_sampling: bool,
        /// Override the source path used for reindexing.
        ///
        /// When set, the corpus's stored source is ignored and this path is used
        /// for change detection, git rev-parse, and chunk discovery. Nothing is
        /// written back to the corpus row. Useful when the clone path differs from
        /// the registered source (e.g. in container-based indexing environments).
        #[arg(long)]
        source: Option<String>,
    },

    /// Watch a corpus source and reindex on changes.
    Watch {
        corpus_id: String,
        #[arg(long, default_value = "500")]
        debounce: u64,
        #[arg(long)]
        provider: Option<String>,
    },

    /// Inspect indexed data (entities, chunks, runs, corrections).
    Inspect {
        #[command(subcommand)]
        sub: InspectCommand,
    },

    /// Apply a scholion (marginal annotation / correction) to the index.
    Scholion {
        corpus_id: String,
        #[command(subcommand)]
        sub: ScholionCommand,
    },

    /// Apply a manual correction to the index.
    /// Deprecated: use `calli scholion apply` instead.
    Correct {
        corpus_id: String,
        #[command(subcommand)]
        sub: CorrectCommand,
    },

    /// Export index data.
    Export {
        corpus_id: String,
        #[arg(long, default_value = "jsonl")]
        format: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Start the MCP stdio server.
    Mcp,

    /// Start the HTTP API server.
    Serve {
        #[arg(long, default_value = "7700")]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// API key required for all routes except GET /health.
        /// Takes precedence over --api-key-env and CALLI_API_KEY.
        #[arg(long)]
        api_key: Option<String>,
        /// Name of an environment variable that holds the API key.
        /// Falls back to CALLI_API_KEY when omitted.
        #[arg(long)]
        api_key_env: Option<String>,
        /// Path to the reload marker file.
        ///
        /// When set, the server polls this file every 5 seconds. The file must
        /// contain the absolute path to a pinakes generation to serve (one
        /// line). Rewriting the file to a new path triggers a hot swap: the
        /// new pinakes is opened, sanity-checked, and atomically substituted
        /// with zero dropped requests. A failed swap keeps the current
        /// generation and reports the error in `/health`.
        #[arg(long)]
        reload_marker: Option<PathBuf>,
    },

    /// Show or modify global configuration.
    Config {
        #[command(subcommand)]
        sub: ConfigCommand,
    },

    /// Register a corpus and index it in one step.
    ///
    /// Equivalent to `calli corpus add <kind> <name> <path>` followed by
    /// `calli index <id>`, but also supports forward history walking via
    /// `--with-history`.
    Ingest {
        /// Adapter kind: book, capture, code, wiki, binary-export (decompiler export bundle: per-function C and disassembly).
        kind: String,
        /// Human-readable name for this corpus.
        name: String,
        /// Path to the source material (must already exist).
        path: String,
        /// Walk first-parent git history from --from (or repo root) forward
        /// to HEAD, indexing each commit.  Requires the source to be a git
        /// repository.
        #[arg(long)]
        with_history: bool,
        /// Starting commit SHA (full or short).  Requires --with-history.
        /// Must be on HEAD's first-parent ancestry.  When omitted the walk
        /// starts from the first commit on HEAD's first-parent chain.
        #[arg(long, requires = "with_history")]
        from: Option<String>,
        /// Skip the cost-estimation confirmation prompt.
        #[arg(long)]
        yes: bool,
        /// LLM provider override (anthropic, claude-code, dry-run).
        #[arg(long)]
        provider: Option<String>,
        /// Fixed concurrency for LLM-heavy passes.
        #[arg(long)]
        concurrency: Option<usize>,
        /// Count but don't write anything.
        #[arg(long)]
        dry_run: bool,
        /// Comma-separated list of passes to run.  Use `default` to expand to the
        /// standard nine-pass list (history,chunk,structure,semantic,aliases,
        /// summarize,purpose,contract,theme).  Combine like `--passes "default,embed"` to
        /// layer extra passes on top.  Order is ignored; duplicates are removed.
        /// When omitted, the default nine-pass list runs.
        #[arg(long)]
        passes: Option<String>,
        /// Pin Layer-2 LLM calls to deterministic sampling.
        #[arg(long)]
        stable_sampling: bool,
        /// Restrict the LLM passes to a subset of entities (repeatable; clauses OR).
        /// Clauses: name:<glob>, kind:<kind>, id:<id or name>, callers-of:<name>,
        /// callees-of:<name>, touches:<name>, kb-topic:<topic>, kb-player-facing,
        /// @<file> (one clause per line).
        #[arg(long = "entities")]
        entities: Vec<String>,
        /// Stop the run after this many LLM calls (resume by re-running).
        #[arg(long)]
        max_calls: Option<u64>,
        /// Stop the run after roughly this many input tokens.
        #[arg(long)]
        max_input_tokens: Option<u64>,
        /// Stop the run after this long (e.g. 90m, 4h, 1h30m).
        #[arg(long)]
        stop_after: Option<String>,
        /// Print the expected cost per LLM pass without calling the LLM or
        /// writing artifacts.
        #[arg(long)]
        estimate: bool,
        /// How much of the fact base goes into the summarize, purpose and
        /// contract prompts: none, facts (verified-context block), full
        /// (block plus field-annotated source) or observed (full plus what
        /// recorded evidence runs showed). Default: observed when the corpus
        /// has a knowledge-base snapshot with a resolved run, else full when
        /// it has facts or reference links, otherwise none.
        #[arg(long, value_parser = ["none", "facts", "full", "observed"])]
        grounding: Option<String>,
    },

    /// Show pipeline version status for all corpora.
    Status,

    /// Upgrade the store's schema to this binary's version. Read-only commands
    /// refuse an older store rather than upgrading it.
    Migrate,

    /// What the latest knowledge-base build knows about an address: the
    /// routine holding it (an address inside a routine resolves to it) and its block.
    About {
        corpus_id: String,
        /// An address such as 0x002158.
        address: String,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },

    /// Upgrade corpora to the current pipeline version.
    Upgrade {
        /// Corpus to upgrade (omit to upgrade all corpora).
        corpus_id: Option<String>,
        /// Print what would be done without making changes.
        #[arg(long)]
        dry_run: bool,
    },

    /// Cross-corpus entity link utilities.
    Link {
        #[command(subcommand)]
        sub: LinkSubcommand,
    },

    /// Inspect a Pinakes index file.
    Pinakes {
        #[command(subcommand)]
        sub: PinakesSubcommand,
    },

    /// Manage history tables (backfill older commits).
    History {
        #[command(subcommand)]
        sub: HistoryCommand,
    },
}

#[derive(Debug, Subcommand)]
enum PinakesSubcommand {
    /// Print information about a Pinakes index file: path, size, schema version, and counts.
    Info {
        /// Path to the Pinakes file. Defaults to the active index path.
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum InspectCommand {
    /// Browse entities in a corpus (corrections applied).
    Entities {
        corpus_id: String,
        #[arg(long)]
        filter: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        min_confidence: Option<f32>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show one entity with the facts anchored on it ("(inferred)" when unconfirmed).
    Entity {
        corpus_id: String,
        name_or_id: String,
    },
    /// Show the verified-context block and annotated source the LLM passes would get for an entity (no LLM).
    Grounding {
        corpus_id: String,
        name_or_id: String,
        /// none, facts, full or observed (default: the corpus default).
        #[arg(long, value_parser = ["none", "facts", "full", "observed"])]
        mode: Option<String>,
    },
    /// Dump the LLM artifacts (summary, purpose, contract) per entity, for evaluation.
    Artifacts {
        corpus_id: String,
        /// Entity subset (repeatable); same clauses as `calli index --entities`.
        #[arg(long = "entities")]
        entities: Vec<String>,
        /// Emit a JSON array instead of text blocks.
        #[arg(long)]
        json: bool,
    },
    /// Show a specific chunk by location URI.
    Chunk {
        location: String,
        /// Name struct fields in the content from the corpus's layout facts.
        #[arg(long)]
        annotate: bool,
    },
    /// Show indexing run history.
    Runs {
        corpus_id: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show applied corrections for a corpus.
    Corrections { corpus_id: String },
    /// Show applied scholia for a corpus (alias for `corrections`).
    Scholia { corpus_id: String },
    /// Show cross-corpus entity links for a collection.
    CollectionLinks {
        collection_id: String,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Assemble a diegesis (narrative exposition) for an entity via BFS over call edges.
    Diegesis {
        corpus_id: String,
        entity: String,
        #[arg(long)]
        max_depth: Option<u8>,
    },
}

#[derive(Debug, Subcommand)]
enum CorrectCommand {
    /// Merge two entities; entity_a is the canonical by default.
    Merge {
        entity_a: String,
        entity_b: String,
        #[arg(long)]
        keep: Option<String>,
    },
    /// Unmerge an entity that was merged in the stored entities table.
    Unmerge {
        entity_id: String,
        #[arg(long, default_value = "scene")]
        split_by: String,
    },
    /// Rename the canonical name of an entity.
    Rename { entity_id: String, new_name: String },
    /// Add or remove aliases on an entity.
    Alias {
        entity_id: String,
        #[arg(long, action = clap::ArgAction::Append)]
        add: Vec<String>,
        #[arg(long, action = clap::ArgAction::Append)]
        remove: Vec<String>,
    },
    /// Replace the generated summary for a chunk, entity, or corpus.
    EditSummary { target: String, text: String },
    /// Record a typed cross-corpus entity link (collection-scoped).
    EntityLink {
        #[arg(long)]
        collection: String,
        #[arg(long, name = "corpus-a")]
        corpus_a: String,
        #[arg(long, name = "entity-a")]
        entity_a: String,
        #[arg(long, name = "corpus-b")]
        corpus_b: String,
        #[arg(long, name = "entity-b")]
        entity_b: String,
        /// Relationship kind: same_as | implements | exemplifies | references | contrasts
        #[arg(long)]
        kind: String,
        #[arg(long)]
        note: Option<String>,
    },
}

/// Top-level subcommands for `calli scholion <corpus_id>`.
#[derive(Debug, Subcommand)]
enum ScholionCommand {
    /// List scholia (applied corrections) for a corpus.
    List,
    /// Apply a scholion to the index.
    Apply {
        #[command(subcommand)]
        sub: CorrectCommand,
    },
}

#[derive(Debug, Subcommand)]
enum CollectionCommand {
    /// Create a new collection.
    Add {
        name: String,
        #[arg(long, default_value = "series")]
        kind: Option<String>,
    },
    /// List all collections.
    List,
    /// Show the resolved corpus tree and stats for a collection.
    Status { collection_id: String },
    /// Add a member to a collection.
    AddMember {
        collection_id: String,
        member: String,
        /// Treat `member` as a nested collection (default: corpus).
        #[arg(long)]
        collection: bool,
    },
    /// Remove a member from a collection.
    RemoveMember {
        collection_id: String,
        member: String,
        /// Treat `member` as a nested collection (default: corpus).
        #[arg(long)]
        collection: bool,
    },
    /// Delete a collection.
    Remove { collection_id: String },
}

#[derive(Debug, Subcommand)]
enum LinkSubcommand {
    /// Find candidate entity links between two corpora.
    Candidates { corpus_a: String, corpus_b: String },
    /// Link entities to reference-corpus entities at the same address.
    Addresses {
        /// Collection holding the game and reference corpora.
        collection: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the active config.
    ///
    /// Secret fields (api_key) are masked by default.  Pass --reveal to see
    /// the full values.
    Show {
        /// Print secret fields (api_key, etc.) in full instead of masking them.
        #[arg(long)]
        reveal: bool,
    },
    /// Print the config file path.
    Path,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Init tracing.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&cli.log));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let global_config = match config::GlobalConfig::load() {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::warn!(
                "config file at {} failed to parse — falling back to defaults: {e:#}",
                config::config_file_path().display()
            );
            tracing::warn!(
                "this means api_key, provider, and model_tiers from your config will be IGNORED. \
                 Auto-detect will pick a provider (ANTHROPIC_API_KEY env → Anthropic API; \
                 else `claude` CLI on PATH → Claude Code subprocess)."
            );
            config::GlobalConfig::default()
        }
    };
    let db_path = config::resolve_pinakes_path(cli.pinakes, cli.db, &global_config);

    match cli.command {
        Command::Corpus(sub) => {
            let db = if sub.is_read_only() {
                open_db_read_only(&db_path)?
            } else {
                open_db(&db_path)?
            };
            commands::corpus::run(sub, db.as_ref(), &global_config)
        }

        Command::Facts(sub) => {
            let db = if sub.is_read_only() {
                open_db_read_only(&db_path)?
            } else {
                open_db(&db_path)?
            };
            commands::facts::run(sub, db)
        }

        Command::Kb(sub) => {
            let db = if sub.is_read_only() {
                open_db_read_only(&db_path)?
            } else {
                open_db(&db_path)?
            };
            commands::kb::run(sub, db)
        }

        Command::Stale {
            corpus_id,
            pass,
            entities,
            json,
            why,
        } => {
            let db = open_db_read_only(&db_path)?;
            commands::stale::run(&corpus_id, &pass, &entities, json, why.as_deref(), db)
        }

        Command::Collection { sub } => {
            let db = if matches!(
                sub,
                CollectionCommand::List | CollectionCommand::Status { .. }
            ) {
                open_db_read_only(&db_path)?
            } else {
                open_db(&db_path)?
            };
            commands::collection::run(translate_collection_sub(sub), db.as_ref())
        }

        Command::Index {
            corpus_id,
            pass,
            from_chunk,
            dry_run,
            full,
            no_git_filter,
            concurrency,
            stable_sampling,
            entities,
            max_calls,
            max_input_tokens,
            stop_after,
            estimate,
            grounding,
        } => {
            let db = open_db(&db_path)?;
            commands::index::run(
                &corpus_id,
                pass,
                from_chunk,
                dry_run,
                full,
                no_git_filter,
                concurrency,
                stable_sampling,
                commands::run_control::RunControl {
                    entities,
                    max_calls,
                    max_input_tokens,
                    stop_after,
                    estimate,
                    grounding,
                },
                None,
                db,
                &global_config,
            )
            .await
        }

        Command::Inspect { sub } => {
            let db = open_db_read_only(&db_path)?;
            run_inspect(sub, db)
        }

        Command::Scholion { corpus_id, sub } => {
            let db = open_db(&db_path)?;
            match sub {
                ScholionCommand::List => {
                    let corrections = commands::inspect::run_corrections(&corpus_id, db.as_ref())?;
                    print_corrections(&corrections, "(no scholia)");
                    Ok(())
                }
                ScholionCommand::Apply { sub: apply_sub } => {
                    run_correct_command(&corpus_id, apply_sub, db.as_ref())
                }
            }
        }

        Command::Correct { corpus_id, sub } => {
            eprintln!("warning: 'calli correct' is deprecated, use 'calli scholion apply'");
            let db = open_db(&db_path)?;
            run_correct_command(&corpus_id, sub, db.as_ref())
        }

        Command::Export {
            corpus_id,
            format,
            output,
        } => {
            let db = open_db_read_only(&db_path)?;
            match format.as_str() {
                "jsonl" => match output {
                    Some(path) => {
                        let mut file = std::fs::File::create(&path)
                            .with_context(|| format!("creating output file {}", path.display()))?;
                        commands::export::run_to_writer(&corpus_id, db.as_ref(), &mut file)
                    }
                    None => {
                        let stdout = std::io::stdout();
                        let mut out = stdout.lock();
                        commands::export::run_to_writer(&corpus_id, db.as_ref(), &mut out)
                    }
                },
                "scip" => match output {
                    Some(path) => {
                        let mut file = std::fs::File::create(&path)
                            .with_context(|| format!("creating output file {}", path.display()))?;
                        commands::export::run_scip_to_writer(&corpus_id, db.as_ref(), &mut file)
                    }
                    None => {
                        let stdout = std::io::stdout();
                        let mut out = stdout.lock();
                        commands::export::run_scip_to_writer(&corpus_id, db.as_ref(), &mut out)
                    }
                },
                other => {
                    bail!(
                        "unsupported export format {:?}; supported: jsonl, scip",
                        other
                    );
                }
            }
        }

        Command::Reindex {
            corpus_id,
            since,
            dry_run,
            provider,
            stable_sampling,
            source,
        } => {
            let db = open_db(&db_path)?;
            commands::reindex::run(
                &corpus_id,
                since,
                dry_run,
                provider,
                stable_sampling,
                source,
                db,
                &global_config,
            )
            .await
        }

        Command::Watch {
            corpus_id,
            debounce,
            provider,
        } => commands::watch::run(&corpus_id, debounce, provider, &db_path, &global_config).await,
        Command::Mcp => commands::mcp::run(&db_path).await,
        Command::Serve {
            host,
            port,
            api_key,
            api_key_env,
            reload_marker,
        } => {
            // Resolve API key: explicit flag > named env var > default env var.
            let resolved_key = api_key.or_else(|| {
                let var_name = api_key_env.as_deref().unwrap_or("CALLI_API_KEY");
                std::env::var(var_name).ok().filter(|v| !v.is_empty())
            });
            commands::serve::run(
                &host,
                port,
                resolved_key,
                reload_marker,
                &db_path,
                &global_config,
            )
            .await
        }
        Command::Config { sub } => run_config(&sub, &global_config),

        Command::Ingest {
            kind,
            name,
            path,
            with_history,
            from,
            yes,
            provider,
            concurrency,
            dry_run,
            passes,
            stable_sampling,
            entities,
            max_calls,
            max_input_tokens,
            stop_after,
            estimate,
            grounding,
        } => {
            let db = open_db(&db_path)?;
            commands::ingest::run(
                kind,
                name,
                path,
                with_history,
                from,
                yes,
                dry_run,
                concurrency,
                passes,
                stable_sampling,
                commands::run_control::RunControl {
                    entities,
                    max_calls,
                    max_input_tokens,
                    stop_after,
                    estimate,
                    grounding,
                },
                provider,
                db,
                &global_config,
            )
            .await
        }

        Command::Status => {
            let db = open_db_read_only(&db_path)?;
            commands::status::run(db.as_ref())
        }

        Command::Migrate => commands::migrate::run(&db_path),

        Command::About {
            corpus_id,
            address,
            json,
        } => {
            let db = open_db_read_only(&db_path)?;
            print!(
                "{}",
                commands::kb::about_cmd(db.as_ref(), &corpus_id, &address, json)?
            );
            Ok(())
        }

        Command::Upgrade { corpus_id, dry_run } => {
            let db = open_db(&db_path)?;
            commands::upgrade::run(corpus_id.as_deref(), dry_run, db.as_ref())
        }

        Command::Link { sub } => {
            let db = open_db(&db_path)?;
            let link_sub = match sub {
                LinkSubcommand::Candidates { corpus_a, corpus_b } => {
                    commands::link::LinkSubcommand::Candidates { corpus_a, corpus_b }
                }
                LinkSubcommand::Addresses { collection } => {
                    commands::link::LinkSubcommand::Addresses { collection }
                }
            };
            commands::link::run(link_sub, db.as_ref())
        }

        Command::Pinakes { sub } => match sub {
            PinakesSubcommand::Info { path } => {
                let resolved = commands::pinakes::resolve_info_path(path, &db_path);
                commands::pinakes::run_info(&resolved)
            }
        },

        Command::History { sub } => {
            let db = if sub.is_read_only() {
                open_db_read_only(&db_path)?
            } else {
                open_db(&db_path)?
            };
            commands::history::run(sub, db, &global_config).await
        }
    }
}

// ---------------------------------------------------------------------------
// inspect dispatch
// ---------------------------------------------------------------------------

fn run_inspect(sub: InspectCommand, db: Arc<dyn StorageBackend>) -> Result<()> {
    match sub {
        InspectCommand::Entities {
            corpus_id,
            filter,
            kind,
            min_confidence,
            limit,
        } => {
            let entities = commands::inspect::run_entities(
                &corpus_id,
                filter.as_deref(),
                kind.as_deref(),
                min_confidence,
                limit,
                db.as_ref(),
            )?;

            let mut table =
                output::Table::new(vec!["NAME", "KIND", "APPEARANCES", "CONFIDENCE", "ALIASES"]);
            for e in &entities {
                table.add_row(vec![
                    e.canonical_name.clone(),
                    e.kind.clone(),
                    e.appearance_count.to_string(),
                    format!("{:.2}", e.confidence),
                    e.aliases.join(", "),
                ]);
            }
            table.print();
        }

        InspectCommand::Artifacts {
            corpus_id,
            entities,
            json,
        } => {
            let records = commands::inspect::run_artifacts(&corpus_id, &entities, db.as_ref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&records)?);
            } else {
                print!("{}", commands::inspect::format_artifacts(&records));
            }
        }

        InspectCommand::Chunk { location, annotate } => {
            match commands::inspect::run_chunk(&location, db.as_ref())? {
                None => {
                    eprintln!("error: chunk not found: {location}");
                    std::process::exit(1);
                }
                Some(chunk) => {
                    output::print_kv("id", &chunk.id);
                    output::print_kv("corpus_id", &chunk.corpus_id);
                    output::print_kv("location_uri", &chunk.location.uri());
                    output::print_kv("kind", &chunk.kind);
                    if let Some(pp) = &chunk.parent_path {
                        output::print_kv("parent_path", pp);
                    }
                    output::print_kv("byte_length", &chunk.byte_length.to_string());
                    let content = if annotate {
                        commands::inspect::annotated_content(
                            &location,
                            &chunk.corpus_id,
                            db.clone(),
                        )?
                        .unwrap_or_else(|| chunk.content.clone())
                    } else {
                        chunk.content.clone()
                    };
                    output::print_kv("content", &content);
                }
            }
        }

        InspectCommand::Runs { corpus_id, limit } => {
            print!(
                "{}",
                commands::inspect::runs_text(&corpus_id, limit.unwrap_or(20), db.as_ref())?
            );
        }

        InspectCommand::Corrections { corpus_id } | InspectCommand::Scholia { corpus_id } => {
            let corrections = commands::inspect::run_corrections(&corpus_id, db.as_ref())?;
            print_corrections(&corrections, "(no corrections)");
        }

        InspectCommand::CollectionLinks {
            collection_id,
            kind,
        } => {
            commands::inspect::run_collection_links(&collection_id, kind.as_deref(), db.as_ref())?;
        }

        InspectCommand::Entity {
            corpus_id,
            name_or_id,
        } => {
            commands::inspect::run_entity(&corpus_id, &name_or_id, db)?;
        }

        InspectCommand::Grounding {
            corpus_id,
            name_or_id,
            mode,
        } => {
            commands::inspect::run_grounding(&corpus_id, &name_or_id, mode.as_deref(), db)?;
        }

        InspectCommand::Diegesis {
            corpus_id,
            entity,
            max_depth,
        } => {
            commands::inspect::run_diegesis(&corpus_id, &entity, max_depth, db)?;
        }
    }
    Ok(())
}

fn print_corrections(
    corrections: &[callimachus_core::corrections::types::Correction],
    empty_msg: &str,
) {
    if corrections.is_empty() {
        println!("{}", empty_msg);
        return;
    }
    for c in corrections {
        println!(
            "{:>25}  {:>10}  {}",
            c.applied_at,
            c.kind.kind_name(),
            describe_correction(c)
        );
    }
}

fn describe_correction(c: &callimachus_core::corrections::types::Correction) -> String {
    use callimachus_core::corrections::types::CorrectionKind;
    match &c.kind {
        CorrectionKind::Merge {
            entity_a_id,
            entity_b_id,
            canonical_id,
        } => {
            let kept = if canonical_id == entity_a_id {
                entity_b_id
            } else {
                entity_a_id
            };
            format!("Merged {:?} into {:?}", kept, canonical_id)
        }
        CorrectionKind::Unmerge {
            entity_id,
            split_by,
        } => {
            format!("Unmerged {:?} (split by {:?})", entity_id, split_by)
        }
        CorrectionKind::Rename {
            entity_id,
            new_name,
        } => {
            format!("Renamed entity {:?} to {:?}", entity_id, new_name)
        }
        CorrectionKind::Alias {
            entity_id,
            add,
            remove,
        } => {
            format!(
                "Alias update on {:?}: +{} -{}",
                entity_id,
                add.join(","),
                remove.join(",")
            )
        }
        CorrectionKind::EditSummary {
            target_kind,
            target_id,
            ..
        } => {
            format!("Replaced summary for {} {:?}", target_kind, target_id)
        }
        CorrectionKind::EntityLink {
            corpus_a_id,
            entity_a_id,
            corpus_b_id,
            entity_b_id,
            kind,
            ..
        } => {
            format!(
                "EntityLink ({}) {}/{} → {}/{}",
                kind.as_str(),
                corpus_a_id,
                entity_a_id,
                corpus_b_id,
                entity_b_id
            )
        }
        CorrectionKind::Fact {
            fact, retracted, ..
        } => {
            format!(
                "Fact {:?} ({}){}",
                fact.id,
                fact.kind,
                if *retracted { " retracted" } else { "" }
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Shared dispatch: CorrectCommand → commands::correct (used by both Scholion and Correct)
// ---------------------------------------------------------------------------

fn run_correct_command(
    corpus_id: &str,
    sub: CorrectCommand,
    db: &dyn StorageBackend,
) -> Result<()> {
    // EntityLink is collection-scoped and routed separately from corpus-scoped corrections.
    if let CorrectCommand::EntityLink {
        collection,
        corpus_a,
        entity_a,
        corpus_b,
        entity_b,
        kind,
        note,
    } = sub
    {
        commands::correct::run_entity_link(
            EntityLinkArgs {
                collection_id: collection,
                corpus_a,
                entity_a,
                corpus_b,
                entity_b,
                kind,
                note,
            },
            db,
        )
    } else {
        commands::correct::run(corpus_id, translate_correct_sub(sub), db)
    }
}

// ---------------------------------------------------------------------------
// Translate clap CorrectCommand → commands::correct::CorrectSubcommand
// ---------------------------------------------------------------------------

fn translate_correct_sub(sub: CorrectCommand) -> CorrectSubcommand {
    match sub {
        CorrectCommand::Merge {
            entity_a,
            entity_b,
            keep,
        } => {
            // If --keep is provided, use it as the canonical id; otherwise default to entity_a.
            let canonical = keep.unwrap_or_else(|| entity_a.clone());
            // We express this by ordering (entity_a_id=canonical, entity_b_id=other).
            if canonical == entity_a {
                CorrectSubcommand::Merge {
                    entity_a_id: entity_a,
                    entity_b_id: entity_b,
                }
            } else {
                // --keep specifies entity_b as canonical; swap them so entity_a_id = canonical.
                CorrectSubcommand::Merge {
                    entity_a_id: entity_b,
                    entity_b_id: entity_a,
                }
            }
        }
        CorrectCommand::Unmerge {
            entity_id,
            split_by,
        } => CorrectSubcommand::Unmerge {
            entity_id,
            split_by,
        },
        CorrectCommand::Rename {
            entity_id,
            new_name,
        } => CorrectSubcommand::Rename {
            entity_id,
            new_name,
        },
        CorrectCommand::Alias {
            entity_id,
            add,
            remove,
        } => CorrectSubcommand::Alias {
            entity_id,
            add,
            remove,
        },
        CorrectCommand::EditSummary { target, text } => {
            CorrectSubcommand::EditSummary { target, text }
        }
        // EntityLink is handled before translate_correct_sub is called; this branch is unreachable.
        CorrectCommand::EntityLink { .. } => unreachable!("entity-link handled in main"),
    }
}

fn translate_collection_sub(sub: CollectionCommand) -> CollectionSubcommand {
    match sub {
        CollectionCommand::Add { name, kind } => CollectionSubcommand::Add { name, kind },
        CollectionCommand::List => CollectionSubcommand::List,
        CollectionCommand::Status { collection_id } => {
            CollectionSubcommand::Status { collection_id }
        }
        CollectionCommand::AddMember {
            collection_id,
            member,
            collection,
        } => CollectionSubcommand::AddMember {
            collection_id,
            member,
            as_collection: collection,
        },
        CollectionCommand::RemoveMember {
            collection_id,
            member,
            collection,
        } => CollectionSubcommand::RemoveMember {
            collection_id,
            member,
            as_collection: collection,
        },
        CollectionCommand::Remove { collection_id } => {
            CollectionSubcommand::Remove { collection_id }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn open_db(path: &std::path::Path) -> Result<Arc<dyn StorageBackend>> {
    tracing::debug!("opening database at {}", path.display());
    let backend = SqliteBackend::open(path)
        .with_context(|| format!("opening database at {}", path.display()))?;
    Ok(Arc::new(backend))
}

/// Open a store for a command that only reads. Never writes and never
/// migrates: an older schema is refused with a pointer to `calli migrate`.
fn open_db_read_only(path: &std::path::Path) -> Result<Arc<dyn StorageBackend>> {
    tracing::debug!("opening database read-only at {}", path.display());
    if !path.exists() {
        bail!(
            "no store at {}; index something first (a write command creates it)",
            path.display()
        );
    }
    let backend = SqliteBackend::open_read_only(path)
        .with_context(|| format!("opening database at {}", path.display()))?;
    Ok(Arc::new(backend))
}

fn run_config(sub: &ConfigCommand, config: &config::GlobalConfig) -> Result<()> {
    match sub {
        ConfigCommand::Show { reveal } => {
            println!("{}", toml::to_string_pretty(&config.for_display(*reveal))?);
        }
        ConfigCommand::Path => {
            println!("{}", config::config_file_path().display());
        }
    }
    Ok(())
}
