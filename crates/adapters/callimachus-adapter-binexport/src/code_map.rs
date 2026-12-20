//! The knowledge-base code map of a bundle: routines, basic blocks, tables
//! and fill, from `functions.jsonl`, `blocks.jsonl`, `tables.jsonl`,
//! `fill.jsonl` and the manifest. See `docs/binary-export.md`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use callimachus_adapter_code::entity_id;
use callimachus_core::kb::{CodeBlock, CodeFunction, CodeMap, CodeTable, FillRun};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::bundle::{TableRecord, parse_address, read_manifest};

/// Files whose bytes make up the code map's source digest, in order.
const DIGEST_FILES: [&str; 5] = [
    "manifest.json",
    "blocks.jsonl",
    "functions.jsonl",
    "tables.jsonl",
    "fill.jsonl",
];

#[derive(Deserialize)]
struct BlockRecord {
    function: String,
    start: String,
    last: String,
    end: String,
    #[serde(default)]
    instructions: u32,
    #[serde(default)]
    succ: Vec<String>,
    #[serde(default)]
    indirect: bool,
}

#[derive(Deserialize)]
struct FillRecord {
    start: String,
    end: String,
    byte: String,
}

/// Read every non-empty line of an optional jsonl file. `None` when absent.
fn read_rows<T: for<'de> Deserialize<'de>>(root: &Path, file: &str) -> Result<Option<Vec<T>>> {
    let path = root.join(file);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut rows = Vec::new();
    for (i, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        rows.push(
            serde_json::from_str(line)
                .with_context(|| format!("{}:{}: invalid record", path.display(), i + 1))?,
        );
    }
    Ok(Some(rows))
}

fn digest(root: &Path) -> Result<String> {
    let mut h = Sha256::new();
    for file in DIGEST_FILES {
        h.update(file.as_bytes());
        match std::fs::read(root.join(file)) {
            Ok(bytes) => {
                h.update(format!("\0{}\0", bytes.len()).as_bytes());
                h.update(&bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => h.update(b"\0absent\0"),
            Err(e) => return Err(e).with_context(|| format!("reading {file}")),
        }
    }
    Ok(hex::encode(h.finalize()))
}

fn table_width(t: &TableRecord) -> Option<u64> {
    if matches!(t.kind.as_deref(), Some("branch" | "data")) {
        return None; // from a dossier fact, if any (resolved by the build)
    }
    match t.entry.as_deref() {
        Some("u32") => Some(4),
        Some("u16") => Some(2),
        _ => None,
    }
}

/// The code map of the bundle at `root`. Entity keys follow the adapter's
/// ids: routines by canonical address (`0x1000`), tables by name.
pub fn code_map(root: &Path) -> Result<CodeMap> {
    let manifest = read_manifest(root)?;
    let functions: Vec<crate::bundle::FunctionRecord> = read_rows(root, "functions.jsonl")?
        .with_context(|| format!("{} is missing", root.join("functions.jsonl").display()))?;
    let mut out_functions = Vec::with_capacity(functions.len());
    for f in &functions {
        let address = parse_address(&f.address)?;
        let ranges = match &f.ranges {
            Some(rs) if !rs.is_empty() => rs
                .iter()
                .map(|[a, b]| {
                    let (a, b) = (parse_address(a)?, parse_address(b)?);
                    if b < a {
                        bail!(
                            "functions.jsonl: {}: range {a:#x}-{b:#x} ends before it starts",
                            f.name
                        );
                    }
                    Ok((a, b))
                })
                .collect::<Result<Vec<_>>>()?,
            _ => vec![(
                address,
                address.saturating_add(f.size.unwrap_or(1).max(1) - 1),
            )],
        };
        let canonical = format!("0x{address:x}");
        out_functions.push(CodeFunction {
            entity_key: entity_key(&canonical),
            name: f.name.clone(),
            address,
            ranges,
            has_c: f.decompile_ok,
            vector: f.discovered_by.iter().any(|d| d == "vector"),
        });
    }
    out_functions.sort_by_key(|f| f.address);

    let blocks = match read_rows::<BlockRecord>(root, "blocks.jsonl")? {
        None => None,
        Some(rows) => Some(
            rows.into_iter()
                .map(|b| {
                    let (start, end) = (parse_address(&b.start)?, parse_address(&b.end)?);
                    if end < start {
                        bail!("blocks.jsonl: block {start:#x}-{end:#x} ends before it starts");
                    }
                    Ok(CodeBlock {
                        function: parse_address(&b.function)?,
                        start,
                        last: parse_address(&b.last)?,
                        end,
                        instructions: b.instructions,
                        succ: b
                            .succ
                            .iter()
                            .map(|s| parse_address(s))
                            .collect::<Result<_>>()?,
                        indirect: b.indirect,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ),
    };

    let tables: Vec<TableRecord> = read_rows(root, "tables.jsonl")?.unwrap_or_default();
    let mut out_tables = Vec::with_capacity(tables.len());
    for t in &tables {
        let targets = match &t.targets {
            None => None,
            Some(list) => Some(
                list.iter()
                    .map(|x| x.as_deref().map(parse_address).transpose())
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        out_tables.push(CodeTable {
            entity_key: entity_key(&t.name),
            name: t.name.clone(),
            address: parse_address(&t.address)?,
            kind: t.kind.clone(),
            code: t.kind.as_deref() != Some("data") && t.kind.is_some(),
            width: table_width(t),
            count: t.count,
            targets,
            readers: t
                .readers
                .iter()
                .map(|r| parse_address(r))
                .collect::<Result<_>>()?,
        });
    }

    let fill = read_rows::<FillRecord>(root, "fill.jsonl")?
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let (start, end) = (parse_address(&r.start)?, parse_address(&r.end)?);
            if end < start {
                bail!("fill.jsonl: run {start:#x}-{end:#x} ends before it starts");
            }
            let byte = parse_address(&r.byte)?;
            let byte = u8::try_from(byte).map_err(|_| {
                anyhow::anyhow!("fill.jsonl: fill byte {byte:#x} at {start:#x} is over 255")
            })?;
            Ok(FillRun { start, end, byte })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(CodeMap {
        functions: out_functions,
        blocks,
        tables: out_tables,
        fill,
        program_size: manifest.cartridge.as_ref().and_then(|c| c.size),
        source_digest: digest(root)?,
    })
}

/// The corpus-less part of an adapter entity id.
fn entity_key(name: &str) -> String {
    let id = entity_id("", name);
    id.strip_prefix(':').unwrap_or(&id).to_string()
}
