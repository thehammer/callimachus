//! Evidence runs, format 1: one folder per run written by a capture tool.
//! See `docs/knowledge-base.md`. Callimachus only reads these folders.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::run_codec;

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
    /// The frame the capture stopped at, when it recorded one (a row cap
    /// may stop capture without a frame).
    #[serde(default)]
    pub frame: Option<u64>,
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
    /// The folder the run was read from.
    pub path: PathBuf,
    /// The path as registered (relative to the evidence root when the folder
    /// is under it); what snapshots and listings show.
    pub location: String,
    pub system: String,
    pub frames: u64,
    /// Inclusive program-image address range.
    pub code_range: (u64, u64),
    pub min_pc: Option<u64>,
    pub watch: Vec<Watch>,
    pub pokes: Vec<Poke>,
    pub truncated: Option<Truncation>,
    pub files: BTreeMap<String, FileEntry>,
    /// The parsed data files, shared with the parse cache.
    pub data: Arc<RunData>,
}

/// The parsed contents of a run's four data files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunData {
    /// State id → its `state: true` watched values.
    pub states: BTreeMap<u32, BTreeMap<String, i64>>,
    pub timeline: Vec<Segment>,
    pub coverage: Vec<CoverageRow>,
    pub edges: Vec<EdgeRow>,
}

/// What the parse cache remembers of one listed file when it was last hashed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub size: u64,
    /// Modification time, nanoseconds since the epoch.
    pub mtime_ns: u64,
    pub sha256: String,
    /// When the file was hashed, nanoseconds since the epoch.
    pub hashed_at_ns: u64,
}

/// A file modified less than this long before it was hashed is not trusted
/// by size and mtime alone: a later write in the same clock tick would leave
/// both unchanged (git's "racily clean" rule).
pub const RACY_NS: u64 = 2_000_000_000;

/// One run's cache entry: the key of its data files' hashes, the stat of every
/// listed file and the encoded parsed data ([`run_codec`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRun {
    pub key: String,
    pub stats: BTreeMap<String, FileStat>,
    pub body: Vec<u8>,
}

/// Parsed run data per run id, so a rebuild parses only runs whose files
/// changed and re-reads only files whose size or mtime changed.
pub trait RunDataCache {
    fn get(&self, run_id: &str) -> Option<CachedRun>;
    /// Store an entry; `Err` says why it was not stored.
    fn put(&self, run_id: &str, entry: &CachedRun) -> Result<(), String>;
}

/// A cache that holds nothing: every run is read and parsed.
pub struct NoCache;

impl RunDataCache for NoCache {
    fn get(&self, _run_id: &str) -> Option<CachedRun> {
        None
    }
    fn put(&self, _run_id: &str, _entry: &CachedRun) -> Result<(), String> {
        Ok(())
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

fn mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// The cache key of a run's data: the sha256 of its four data files.
pub fn run_data_key(files: &BTreeMap<String, FileEntry>) -> String {
    RUN_FILES
        .iter()
        .map(|name| files.get(*name).map_or("", |f| f.sha256.as_str()))
        .collect::<Vec<_>>()
        .join(":")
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
    load_run_with(dir, cartridge_sha256, &NoCache, false).map(|(run, _)| run)
}

/// [`load_run`] with a parse cache. The data files are parsed from the same
/// bytes that were hashed; the flag is true when they were parsed (a cache
/// miss). With `verify`, every listed file is re-hashed and the cache's
/// (size, mtime) shortcut is ignored.
pub fn load_run_with(
    dir: &Path,
    cartridge_sha256: Option<&str>,
    cache: &dyn RunDataCache,
    verify: bool,
) -> Result<(EvidenceRun, bool), String> {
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
        Some(_) => return Err("cartridge differs".into()),
        None => return Err("corpus has no program hash".into()),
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
            frame: match t.get("frame") {
                None | Some(Value::Null) => None,
                Some(f) => Some(f.as_u64().ok_or_else(|| malformed("bad `truncated`"))?),
            },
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
    // Verify every listed file, in name order. A file whose size and mtime
    // match what the cache recorded when it was last hashed (and that was
    // already settled then, see `RACY_NS`) keeps that hash without being
    // read. Otherwise the four data files are read whole and kept, so parsing
    // uses exactly the bytes that were hashed, and other listed files are
    // hashed by streaming.
    let cached = cache.get(&id);
    let mut files = BTreeMap::new();
    let mut stats = BTreeMap::new();
    let mut contents: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for (name, entry) in listed {
        if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            return Err(malformed(&format!("bad file name {name:?}")));
        }
        let sha = entry.get("sha256").and_then(Value::as_str);
        let bytes = entry.get("bytes").and_then(Value::as_u64);
        let (Some(sha), Some(bytes)) = (sha, bytes) else {
            return Err(malformed(&format!("bad `files` entry for {name}")));
        };
        let path = dir.join(name);
        let meta = std::fs::metadata(&path).map_err(|_| format!("missing: {name}"))?;
        let (size, mtime_ns) = (meta.len(), mtime_ns(&meta));
        let settled = cached
            .as_ref()
            .filter(|_| !verify)
            .and_then(|c| c.stats.get(name))
            .filter(|st| {
                st.size == size
                    && st.mtime_ns == mtime_ns
                    && st.mtime_ns.saturating_add(RACY_NS) <= st.hashed_at_ns
                    && st.sha256.eq_ignore_ascii_case(sha)
            });
        if let Some(st) = settled {
            if size != bytes {
                return Err(format!("hash mismatch: {name}"));
            }
            stats.insert(name.clone(), st.clone());
        } else {
            let hashed_at_ns = now_ns();
            let (len, digest) = match RUN_FILES.iter().find(|f| **f == name) {
                Some(data_file) => {
                    let raw = std::fs::read(&path).map_err(|_| format!("missing: {name}"))?;
                    let digest = hex::encode(Sha256::digest(&raw));
                    let len = raw.len() as u64;
                    contents.insert(data_file, raw);
                    (len, digest)
                }
                None => hash_file(&path).map_err(|_| format!("missing: {name}"))?,
            };
            if len != bytes || !digest.eq_ignore_ascii_case(sha) {
                return Err(format!("hash mismatch: {name}"));
            }
            stats.insert(
                name.clone(),
                FileStat {
                    size: len,
                    mtime_ns,
                    sha256: digest,
                    hashed_at_ns,
                },
            );
        }
        files.insert(
            name.clone(),
            FileEntry {
                sha256: sha.to_ascii_lowercase(),
                bytes,
            },
        );
    }
    let key = run_data_key(&files);
    let hit = cached
        .as_ref()
        .filter(|c| c.key == key)
        .and_then(|c| run_codec::decode(&c.body));
    let (data, parsed) = match hit {
        Some(d) => {
            if cached.as_ref().is_some_and(|c| c.stats != stats) {
                let body = cached.map(|c| c.body).unwrap_or_default();
                let _ = cache.put(&id, &CachedRun { key, stats, body });
            }
            (Arc::new(d), false)
        }
        None => {
            // Files verified by stat alone were not read; parsing needs them,
            // and what is parsed must be what was verified: hash the bytes
            // about to be parsed instead of trusting the stat.
            for name in RUN_FILES {
                if contents.contains_key(name) {
                    continue;
                }
                let raw = std::fs::read(dir.join(name)).map_err(|_| format!("missing: {name}"))?;
                let digest = hex::encode(Sha256::digest(&raw));
                let listed = &files[name];
                if raw.len() as u64 != listed.bytes || !digest.eq_ignore_ascii_case(&listed.sha256)
                {
                    return Err(format!("hash mismatch: {name}"));
                }
                contents.insert(name, raw);
            }
            let data = Arc::new(parse_data(&contents)?);
            let body = run_codec::encode(&data);
            // A cache that cannot store the entry is reported by the cache.
            let _ = cache.put(&id, &CachedRun { key, stats, body });
            (data, true)
        }
    };

    Ok((
        EvidenceRun {
            id,
            path: dir.to_path_buf(),
            location: dir.display().to_string(),
            system: str_of("system").unwrap_or("").to_string(),
            frames,
            code_range,
            min_pc,
            watch,
            pokes,
            truncated,
            files,
            data,
        },
        parsed,
    ))
}

/// Stream a file through sha256; returns its length and hex digest.
fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut len = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        len += n as u64;
    }
    Ok((len, hex::encode(h.finalize())))
}

fn parse_data(contents: &BTreeMap<&str, Vec<u8>>) -> Result<RunData, String> {
    let read = |name: &str| -> Result<&str, String> {
        let data = contents
            .get(name)
            .ok_or_else(|| format!("missing: {name}"))?;
        std::str::from_utf8(data).map_err(|_| format!("malformed: {name}:1"))
    };
    let mut states = BTreeMap::new();
    for_each_line(read("states.jsonl")?, "states.jsonl", |row: StateLine| {
        states.insert(row.state, row.values);
    })?;
    let mut timeline = Vec::new();
    for_each_line(read("timeline.jsonl")?, "timeline.jsonl", |row: Segment| {
        timeline.push(row)
    })?;
    let mut coverage = Vec::new();
    for_each_line_try(
        read("coverage.jsonl")?,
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
    for_each_line_try(read("edges.jsonl")?, "edges.jsonl", |row: EdgeLine| {
        edges.push(EdgeRow {
            from: parse_hex(&row.from)?,
            to: parse_hex(&row.to)?,
            first: row.first,
        });
        Some(())
    })?;
    Ok(RunData {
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
