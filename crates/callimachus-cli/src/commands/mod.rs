pub mod collection;
pub mod corpus;
pub mod correct;
pub mod export;
pub mod facts;
#[cfg(test)]
mod grounding_tests;
pub mod history;
pub mod index;
pub mod ingest;
pub mod inspect;
pub mod kb;
#[cfg(test)]
mod kb_tests;
pub mod link;
pub mod mcp;
pub mod migrate;
#[cfg(test)]
mod observed_tests;
pub mod pinakes;
pub mod reindex;
pub mod run_control;
pub mod serve;
pub mod stale;
#[cfg(test)]
mod stale_tests;
pub mod status;
pub mod upgrade;
pub mod watch;
