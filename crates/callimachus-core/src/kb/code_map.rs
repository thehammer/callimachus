//! The static code map a knowledge-base build joins evidence against.
//!
//! A plain input struct: an adapter (for example the binary-export adapter)
//! fills it from its own files. Nothing here reads a corpus.

use serde::{Deserialize, Serialize};

/// Routines, basic blocks, tables and fill of one program.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodeMap {
    /// Routines, sorted by address.
    pub functions: Vec<CodeFunction>,
    /// Basic blocks sorted by `start`; `None` when the source has no block
    /// list (each routine then counts as one pseudo-block over its ranges).
    pub blocks: Option<Vec<CodeBlock>>,
    pub tables: Vec<CodeTable>,
    pub fill: Vec<FillRun>,
    /// Total program image bytes, when known.
    pub program_size: Option<u64>,
    /// sha256 (hex) over the source files the map was read from; part of the
    /// build's input digest.
    pub source_digest: String,
}

/// One routine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeFunction {
    /// Entity id inside the corpus, without the `{corpus}:` prefix
    /// (for example `0x1000`). The full entity id is `{corpus}:{entity_key}`.
    pub entity_key: String,
    pub name: String,
    pub address: u64,
    /// Inclusive body ranges `(first byte, last byte)`, never empty.
    pub ranges: Vec<(u64, u64)>,
    /// True when the routine has usable decompiled source.
    pub has_c: bool,
    /// True when the exporter discovered the routine as an interrupt or reset
    /// vector target (`discovered_by` holds `vector`).
    #[serde(default)]
    pub vector: bool,
}

/// One basic block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeBlock {
    /// Address of the routine the block belongs to.
    pub function: u64,
    pub start: u64,
    /// Address of the last instruction.
    pub last: u64,
    /// Last byte (inclusive).
    pub end: u64,
    pub instructions: u32,
    /// In-routine successors.
    pub succ: Vec<u64>,
    /// True when the successors are unknown.
    pub indirect: bool,
}

/// One table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeTable {
    /// Entity id inside the corpus, without the `{corpus}:` prefix.
    pub entity_key: String,
    pub name: String,
    pub address: u64,
    /// Source kind (`code-pointers`, `code-offsets`, `branch`, `data`, ...).
    pub kind: Option<String>,
    /// True for tables whose entries lead to code.
    pub code: bool,
    /// Entry width in bytes, when known.
    pub width: Option<u64>,
    pub count: Option<u64>,
    /// Decoded entry targets in index order (`None` = undecodable entry).
    pub targets: Option<Vec<Option<u64>>>,
    /// Addresses of the routines that read the table.
    pub readers: Vec<u64>,
}

/// A run of identical bytes outside every routine (inclusive range).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillRun {
    pub start: u64,
    pub end: u64,
    pub byte: u8,
}

impl CodeFunction {
    /// True when `pc` lies inside one of the routine's ranges.
    pub fn contains(&self, pc: u64) -> bool {
        self.ranges.iter().any(|&(a, b)| a <= pc && pc <= b)
    }
}

impl CodeMap {
    /// Refuse input that would make the join wrap or panic: a block or fill
    /// run that ends before it starts, or a table whose extent overflows.
    pub fn validate(&self) -> Result<(), String> {
        for b in self.blocks.iter().flatten() {
            if b.end < b.start {
                return Err(format!(
                    "block {:#x}-{:#x} ends before it starts",
                    b.start, b.end
                ));
            }
        }
        for f in &self.fill {
            if f.end < f.start {
                return Err(format!(
                    "fill run {:#x}-{:#x} ends before it starts",
                    f.start, f.end
                ));
            }
        }
        for t in &self.tables {
            if let (Some(w), Some(n)) = (t.width, t.count)
                && extent(t.address, w, n).is_none()
            {
                return Err(format!(
                    "table {} at {:#x}: {w} bytes x {n} entries overflows the address space",
                    t.name, t.address
                ));
            }
        }
        Ok(())
    }
}

/// Inclusive last byte of `count` entries of `width` bytes at `start`.
/// `Ok(None)`-style: the outer `None` means arithmetic overflow, the inner
/// `None` means an empty extent.
pub fn extent(start: u64, width: u64, count: u64) -> Option<Option<u64>> {
    let len = width.checked_mul(count)?;
    if len == 0 {
        return Some(None);
    }
    Some(Some(start.checked_add(len - 1)?))
}
