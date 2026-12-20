//! `calli migrate`: upgrade the store's schema.

use std::path::Path;

use anyhow::{Context, Result};
use callimachus_core::storage::SqliteBackend;
use callimachus_core::storage::db::{Database, latest_schema_version};

/// Upgrade the store at `path` to this binary's schema. Read-only commands
/// refuse an older store; this (or any write command) is how it is upgraded.
pub fn run(path: &Path) -> Result<()> {
    print!("{}", migrate(path)?);
    Ok(())
}

pub fn migrate(path: &Path) -> Result<String> {
    let latest = latest_schema_version();
    let before = Database::schema_version_at(path)?;
    if before == Some(latest) {
        return Ok(format!("store is already at schema {latest}\n"));
    }
    SqliteBackend::open(path).with_context(|| format!("migrating {}", path.display()))?;
    Ok(match before {
        Some(n) => format!("migrated store from schema {n} to schema {latest}\n"),
        None => format!("created a new store at schema {latest}\n"),
    })
}
