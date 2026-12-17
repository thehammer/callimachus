//! Test helper: writes evidence run folders, format 1, with correct sha256
//! hashes. Shared by the core, adapter and CLI tests through `#[path]`.
//!
//! Fictional platform only; addresses are made up.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// `0x` + six lowercase hex digits.
pub fn addr(a: u64) -> String {
    format!("0x{a:06x}")
}

/// A run under construction. Defaults: format 1, code range
/// `0x000000-0x3fffff`, no watched values, one state `0` with no values.
#[derive(Clone)]
pub struct RunSpec {
    pub id: String,
    pub cartridge: String,
    pub frames: u64,
    pub code_range: (u64, u64),
    pub watch: Vec<Value>,
    pub pokes: Vec<Value>,
    pub truncated: Option<Value>,
    /// State id and its watched values.
    pub states: Vec<(u32, Value)>,
    pub timeline: Vec<Value>,
    /// `(pc, state, frames, first, last)`
    pub coverage: Vec<(u64, u32, u64, u64, u64)>,
    /// `(from, to, first)`
    pub edges: Vec<(u64, u64, u64)>,
    /// Raw replacement content for a data file (hashed as given).
    pub raw: BTreeMap<String, String>,
    /// Extra listed files, `name -> content`.
    pub extra_files: BTreeMap<String, String>,
}

impl RunSpec {
    pub fn new(id: &str, cartridge: &str) -> Self {
        RunSpec {
            id: id.into(),
            cartridge: cartridge.into(),
            frames: 600,
            code_range: (0, 0x3f_ffff),
            watch: vec![],
            pokes: vec![],
            truncated: None,
            states: vec![(0, json!({}))],
            timeline: vec![],
            coverage: vec![],
            edges: vec![],
            raw: BTreeMap::new(),
            extra_files: BTreeMap::new(),
        }
    }

    /// Execute each pc in state 0, first seen at frame `first`.
    pub fn executes(mut self, pcs: &[u64], first: u64) -> Self {
        for &pc in pcs {
            self.coverage.push((pc, 0, 3, first, first + 2));
        }
        self
    }

    /// Execute each pc in the given state.
    pub fn executes_in(mut self, state: u32, pcs: &[u64], first: u64) -> Self {
        for &pc in pcs {
            self.coverage.push((pc, state, 3, first, first + 2));
        }
        self
    }

    pub fn edge(mut self, from: u64, to: u64, first: u64) -> Self {
        self.edges.push((from, to, first));
        self
    }

    pub fn watching(mut self, id: &str, address: Option<u64>, state: bool) -> Self {
        self.watch.push(json!({
            "id": id,
            "address": address.map(addr),
            "size": 1,
            "state": state,
        }));
        self
    }

    pub fn state(mut self, id: u32, values: Value) -> Self {
        self.states.retain(|(k, _)| *k != id);
        self.states.push((id, values));
        self
    }

    pub fn poked(mut self) -> Self {
        self.pokes.push(json!({
            "address": "0xff0010", "size": 1, "value": 3,
            "first": 5, "last": 9, "source": "scripted", "variables": []
        }));
        self
    }

    pub fn truncated_at(mut self, frame: u64) -> Self {
        self.truncated = Some(json!({"frame": frame, "reason": "budget"}));
        self
    }

    pub fn raw_file(mut self, name: &str, content: &str) -> Self {
        self.raw.insert(name.into(), content.into());
        self
    }

    fn data_files(&self) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        files.insert(
            "states.jsonl".to_string(),
            self.states
                .iter()
                .map(|(k, v)| format!("{}\n", json!({"state": k, "values": v})))
                .collect::<String>(),
        );
        files.insert(
            "timeline.jsonl".to_string(),
            self.timeline
                .iter()
                .map(|t| format!("{t}\n"))
                .collect::<String>(),
        );
        files.insert(
            "coverage.jsonl".to_string(),
            self.coverage
                .iter()
                .map(|(pc, state, frames, first, last)| {
                    format!(
                        "{}\n",
                        json!({"pc": addr(*pc), "state": state, "frames": frames, "first": first, "last": last})
                    )
                })
                .collect::<String>(),
        );
        files.insert(
            "edges.jsonl".to_string(),
            self.edges
                .iter()
                .map(|(f, t, first)| {
                    format!(
                        "{}\n",
                        json!({"from": addr(*f), "to": addr(*t), "first": first})
                    )
                })
                .collect::<String>(),
        );
        for (k, v) in &self.raw {
            files.insert(k.clone(), v.clone());
        }
        for (k, v) in &self.extra_files {
            files.insert(k.clone(), v.clone());
        }
        files
    }

    /// Write the run into `<parent>/<id>` and return that folder.
    pub fn write(&self, parent: &Path) -> PathBuf {
        let dir = parent.join(&self.id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut listed = serde_json::Map::new();
        for (name, content) in self.data_files() {
            std::fs::write(dir.join(&name), content.as_bytes()).unwrap();
            listed.insert(
                name,
                json!({
                    "sha256": hex::encode(Sha256::digest(content.as_bytes())),
                    "bytes": content.len(),
                }),
            );
        }
        let run = json!({
            "format": 1,
            "kind": "coverage-run",
            "id": self.id,
            "system": "toy16",
            "cpu": "toycpu",
            "cartridge": {"sha256": self.cartridge},
            "tools": {"capture": "toy-capture-tool"},
            "source": "scripted",
            "frames": self.frames,
            "code_range": [addr(self.code_range.0), addr(self.code_range.1)],
            "min_pc": null,
            "watch": self.watch,
            "pokes": self.pokes,
            "truncated": self.truncated,
            "files": listed,
        });
        std::fs::write(
            dir.join("run.json"),
            serde_json::to_vec_pretty(&run).unwrap(),
        )
        .unwrap();
        dir
    }
}

/// Rewrite `run.json` with `edit` applied (run.json itself is not hashed).
pub fn edit_run_json(dir: &Path, edit: impl FnOnce(&mut Value)) {
    let p = dir.join("run.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    edit(&mut v);
    std::fs::write(p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}
