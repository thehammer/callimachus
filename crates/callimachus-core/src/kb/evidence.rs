//! Evidence runs, format 1: one folder per run written by a capture tool.
//! See `docs/knowledge-base.md`. Callimachus only reads these folders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RUN_FORMAT: u64 = 1;
pub const RUN_KIND: &str = "coverage-run";

/// The data files every run must list and carry.
pub const RUN_FILES: [&str; 4] = [
    "coverage.jsonl",
    "edges.jsonl",
    "states.jsonl",
    "timeline.jsonl",
];

/// A `watch` entry of `run.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub id: String,
    pub address: Option<u64>,
    pub size: u32,
    /// True when the value is part of the state tuple.
    pub state: bool,
}

/// A `pokes` entry of `run.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Poke {
    pub address: u64,
    pub size: u32,
    pub value: u64,
    pub first: u64,
    pub last: u64,
    pub source: String,
    #[serde(default)]
    pub variables: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Truncation {
    pub frame: u64,
    pub reason: String,
}

/// A `files` entry of `run.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    pub sha256: String,
    pub bytes: u64,
}

/// One `timeline.jsonl` segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub first: u64,
    pub last: u64,
    pub state: u32,
    pub values: BTreeMap<String, i64>,
}

/// One `coverage.jsonl` row: `pc` executed in `frames` frames of state `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageRow {
    pub pc: u64,
    pub state: u32,
    pub frames: u64,
    pub first: u64,
    pub last: u64,
}

/// One `edges.jsonl` row: `to` executed right after `from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeRow {
    pub from: u64,
    pub to: u64,
    pub first: u64,
}

/// A verified run.
#[derive(Debug, Clone, PartialEq)]
pub struct EvidenceRun {
    pub id: String,
    pub path: PathBuf,
    pub system: String,
    pub frames: u64,
    /// Inclusive program-image address range.
    pub code_range: (u64, u64),
    pub min_pc: Option<u64>,
    pub watch: Vec<Watch>,
    pub pokes: Vec<Poke>,
    pub truncated: Option<Truncation>,
    pub files: BTreeMap<String, FileEntry>,
    /// State id → its `state: true` watched values.
    pub states: BTreeMap<u32, BTreeMap<String, i64>>,
    pub timeline: Vec<Segment>,
    pub coverage: Vec<CoverageRow>,
    pub edges: Vec<EdgeRow>,
}

impl EvidenceRun {
    /// Total bytes of the listed files.
    pub fn bytes(&self) -> u64 {
        self.files.values().map(|f| f.bytes).sum()
    }
}

/// Parse an address string: `0x` plus hex digits.
pub fn parse_hex(s: &str) -> Option<u64> {
    let h = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if h.is_empty() {
        return None;
    }
    u64::from_str_radix(h, 16).ok()
}

/// Read only the run id from `<dir>/run.json` (for registration).
pub fn read_run_id(dir: &Path) -> Result<String, String> {
    let raw = std::fs::read(dir.join("run.json")).map_err(|_| "missing: run.json".to_string())?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| "malformed: run.json".to_string())?;
    v.get("id")
        .and_then(|i| i.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "malformed: run.json: no `id`".to_string())
}

/// Read and verify a run folder against format 1.
///
/// `cartridge_sha256` is the corpus's program hash; the run must name the
/// same one. The error is the unresolved reason: `missing: <file>`,
/// `hash mismatch: <file>`, `cartridge differs`, `malformed: <file>:<line>`,
/// `unsupported format N` or `unsupported kind K`.
pub fn load_run(dir: &Path, cartridge_sha256: Option<&str>) -> Result<EvidenceRun, String> {
    if !dir.is_dir() {
        return Err("missing: run folder".into());
    }
    let raw = std::fs::read(dir.join("run.json")).map_err(|_| "missing: run.json".to_string())?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| "malformed: run.json".to_string())?;
    let malformed = |what: &str| format!("malformed: run.json: {what}");
    match v.get("format").and_then(Value::as_u64) {
        Some(RUN_FORMAT) => {}
        Some(n) => return Err(format!("unsupported format {n}")),
        None => {
            return Err(match v.get("format") {
                Some(other) => format!("unsupported format {other}"),
                None => malformed("no `format`"),
            });
        }
    }
    match v.get("kind").and_then(Value::as_str) {
        Some(RUN_KIND) => {}
        Some(k) => return Err(format!("unsupported kind {k:?}")),
        None => return Err(malformed("no `kind`")),
    }
    let str_of = |key: &str| v.get(key).and_then(Value::as_str);
    let id = str_of("id")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed("no `id`"))?
        .to_string();
    let run_sha = v
        .pointer("/cartridge/sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("no `cartridge.sha256`"))?;
    match cartridge_sha256 {
        Some(expected) if expected.eq_ignore_ascii_case(run_sha) => {}
        _ => return Err("cartridge differs".into()),
    }
    let frames = v
        .get("frames")
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed("no `frames`"))?;
    let code_range = match v.get("code_range").and_then(Value::as_array) {
        Some(r) if r.len() == 2 => {
            let a = r[0].as_str().and_then(parse_hex);
            let b = r[1].as_str().and_then(parse_hex);
            match (a, b) {
                (Some(a), Some(b)) if a <= b => (a, b),
                _ => return Err(malformed("bad `code_range`")),
            }
        }
        _ => return Err(malformed("no `code_range`")),
    };
    let min_pc = str_of("min_pc").and_then(parse_hex);
    let watch = parse_watch(&v).ok_or_else(|| malformed("bad `watch`"))?;
    let pokes = parse_pokes(&v).ok_or_else(|| malformed("bad `pokes`"))?;
    let truncated = match v.get("truncated") {
        None | Some(Value::Null) => None,
        Some(t) => Some(Truncation {
            frame: t
                .get("frame")
                .and_then(Value::as_u64)
                .ok_or_else(|| malformed("bad `truncated`"))?,
            reason: t
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
    };
    let listed = v
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed("no `files`"))?;
    for name in RUN_FILES {
        if !listed.contains_key(name) {
            return Err(format!("missing: {name}"));
        }
    }
    // Verify every listed file, in name order.
    let mut files = BTreeMap::new();
    let mut contents: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (name, entry) in listed {
        if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            return Err(malformed(&format!("bad file name {name:?}")));
        }
        let sha = entry.get("sha256").and_then(Value::as_str);
        let bytes = entry.get("bytes").and_then(Value::as_u64);
        let (Some(sha), Some(bytes)) = (sha, bytes) else {
            return Err(malformed(&format!("bad `files` entry for {name}")));
        };
        let data = std::fs::read(dir.join(name)).map_err(|_| format!("missing: {name}"))?;
        if data.len() as u64 != bytes
            || !hex::encode(Sha256::digest(&data)).eq_ignore_ascii_case(sha)
        {
            return Err(format!("hash mismatch: {name}"));
        }
        files.insert(
            name.clone(),
            FileEntry {
                sha256: sha.to_ascii_lowercase(),
                bytes,
            },
        );
        if RUN_FILES.contains(&name.as_str()) {
            contents.insert(name.clone(), data);
        }
    }
    let text = |name: &str| -> Result<&str, String> {
        std::str::from_utf8(&contents[name]).map_err(|_| format!("malformed: {name}:1"))
    };

    let mut states = BTreeMap::new();
    for_each_line(text("states.jsonl")?, "states.jsonl", |row: StateLine| {
        states.insert(row.state, row.values);
    })?;
    let mut timeline = Vec::new();
    for_each_line(text("timeline.jsonl")?, "timeline.jsonl", |row: Segment| {
        timeline.push(row)
    })?;
    let mut coverage = Vec::new();
    for_each_line_try(
        text("coverage.jsonl")?,
        "coverage.jsonl",
        |row: CoverageLine| {
            coverage.push(CoverageRow {
                pc: parse_hex(&row.pc)?,
                state: row.state,
                frames: row.frames,
                first: row.first,
                last: row.last,
            });
            Some(())
        },
    )?;
    let mut edges = Vec::new();
    for_each_line_try(text("edges.jsonl")?, "edges.jsonl", |row: EdgeLine| {
        edges.push(EdgeRow {
            from: parse_hex(&row.from)?,
            to: parse_hex(&row.to)?,
            first: row.first,
        });
        Some(())
    })?;

    Ok(EvidenceRun {
        id,
        path: dir.to_path_buf(),
        system: str_of("system").unwrap_or("").to_string(),
        frames,
        code_range,
        min_pc,
        watch,
        pokes,
        truncated,
        files,
        states,
        timeline,
        coverage,
        edges,
    })
}

#[derive(Deserialize)]
struct StateLine {
    state: u32,
    values: BTreeMap<String, i64>,
}

#[derive(Deserialize)]
struct CoverageLine {
    pc: String,
    state: u32,
    frames: u64,
    first: u64,
    last: u64,
}

#[derive(Deserialize)]
struct EdgeLine {
    from: String,
    to: String,
    first: u64,
}

fn for_each_line<T: for<'de> Deserialize<'de>>(
    text: &str,
    file: &str,
    mut f: impl FnMut(T),
) -> Result<(), String> {
    for_each_line_try(text, file, |row| {
        f(row);
        Some(())
    })
}

/// Parse each non-empty line; `f` returning `None` marks the line malformed.
fn for_each_line_try<T: for<'de> Deserialize<'de>>(
    text: &str,
    file: &str,
    mut f: impl FnMut(T) -> Option<()>,
) -> Result<(), String> {
    for (i, line) in text.split('\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let bad = || format!("malformed: {file}:{}", i + 1);
        let row: T = serde_json::from_str(line).map_err(|_| bad())?;
        f(row).ok_or_else(bad)?;
    }
    Ok(())
}

fn parse_watch(v: &Value) -> Option<Vec<Watch>> {
    let Some(items) = v.get("watch") else {
        return Some(vec![]);
    };
    items
        .as_array()?
        .iter()
        .map(|w| {
            Some(Watch {
                id: w.get("id")?.as_str()?.to_string(),
                address: match w.get("address") {
                    None | Some(Value::Null) => None,
                    Some(a) => Some(parse_hex(a.as_str()?)?),
                },
                size: w.get("size").and_then(Value::as_u64).unwrap_or(1) as u32,
                state: w.get("state").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

fn parse_pokes(v: &Value) -> Option<Vec<Poke>> {
    let Some(items) = v.get("pokes") else {
        return Some(vec![]);
    };
    if items.is_null() {
        return Some(vec![]);
    }
    items
        .as_array()?
        .iter()
        .map(|p| {
            let value = match p.get("value")? {
                Value::String(s) => parse_hex(s)?,
                n => n.as_u64()?,
            };
            Some(Poke {
                address: parse_hex(p.get("address")?.as_str()?)?,
                size: p.get("size").and_then(Value::as_u64).unwrap_or(1) as u32,
                value,
                first: p.get("first")?.as_u64()?,
                last: p.get("last")?.as_u64()?,
                source: p
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                variables: p
                    .get("variables")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}
