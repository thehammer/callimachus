//! Evidence-backed knowledge base over a decompiled program: evidence runs,
//! the coverage join against the static code map, and the coverage report.
//! See `docs/knowledge-base.md`.
//!
//! Corpus-kind neutral: an adapter supplies the [`CodeMap`]; everything else
//! comes from facts, the static graph and registered run folders.

pub mod about;
pub mod build;
pub mod checks;
pub mod claims;
pub mod code_map;
pub mod condition;
pub mod config;
pub mod coverage;
pub mod evidence;
pub mod fresh;
pub mod report;
pub mod run_codec;
pub mod snapshot;
pub mod status;

pub use code_map::{CodeBlock, CodeFunction, CodeMap, CodeTable, FillRun};
pub use condition::Condition;
pub use config::KbConfig;
pub use snapshot::{Snapshot, Status};
