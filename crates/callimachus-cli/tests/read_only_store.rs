//! Read-only commands never upgrade a store; `calli migrate` does.
//!
//! Drives the built `calli` binary against a store frozen at schema 19.

#[path = "../../callimachus-core/tests/common/observed_snapshot.rs"]
mod snap;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use callimachus_core::kb::snapshot::{ClaimEntry, Status};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Collection, CollectionKind, Corpus, Entity};
use serde_json::json;
use snap::{R, Snap};

const OLD_SCHEMA: u32 = 19;

/// A real store at `OLD_SCHEMA`: migrations 001..=019 applied in order, with
/// the schema version stamped as the migration framework does.
fn old_store(dir: &Path) -> PathBuf {
    let path = dir.join("old.pinakes");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("../callimachus-core/migrations");
    let mut files: Vec<PathBuf> = std::fs::read_dir(migrations)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n: u32 = p.file_name().unwrap().to_string_lossy()[..3]
                .parse()
                .unwrap_or(u32::MAX);
            n <= OLD_SCHEMA
        })
        .collect();
    files.sort();
    assert_eq!(files.len(), OLD_SCHEMA as usize);
    for f in files {
        conn.execute_batch(&std::fs::read_to_string(&f).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", f.display()));
    }
    conn.pragma_update(None, "user_version", OLD_SCHEMA)
        .unwrap();
    path
}

fn calli(home: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_calli"))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .arg("--pinakes")
        .arg(store)
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn fingerprint(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
    (
        std::fs::read(path).unwrap(),
        std::fs::metadata(path).unwrap().modified().unwrap(),
    )
}

#[test]
fn a_read_only_command_refuses_an_older_store_and_leaves_it_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let store = old_store(dir.path());
    let before = fingerprint(&store);

    for args in [
        &["corpus", "list"][..],
        &["status"],
        &["inspect", "entities", "toy"],
    ] {
        let out = calli(dir.path(), &store, args);
        let t = text(&out);
        assert!(!out.status.success(), "{args:?}: {t}");
        assert!(
            t.contains(&format!(
                "store is at schema {OLD_SCHEMA}; run `calli migrate`"
            )),
            "{args:?}: {t}"
        );
        assert_eq!(fingerprint(&store), before, "{args:?}: file changed");
    }
}

#[test]
fn migrate_upgrades_an_older_store_then_reads_work_and_a_second_migrate_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let store = old_store(dir.path());

    let out = calli(dir.path(), &store, &["migrate"]);
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(
        t.contains(&format!(
            "migrated store from schema {OLD_SCHEMA} to schema "
        )),
        "{t}"
    );

    let out = calli(dir.path(), &store, &["corpus", "list"]);
    assert!(out.status.success(), "{}", text(&out));

    let out = calli(dir.path(), &store, &["migrate"]);
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("already at schema"), "{t}");
}

#[test]
fn migrate_creates_a_store_that_does_not_exist_yet() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("fresh.pinakes");
    let out = calli(dir.path(), &store, &["migrate"]);
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("created a new store at schema"), "{t}");
    assert!(store.exists());
}

#[test]
fn a_read_only_command_on_a_missing_store_fails_without_creating_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("absent.pinakes");
    let out = calli(dir.path(), &store, &["corpus", "list"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!store.exists(), "a read must not create the store");
}

// ── Read-only commands leave a current store untouched ───────────────────────

/// Every file in the store's directory with its bytes and mtime.
fn dir_state(dir: &Path) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
                std::fs::metadata(&p).unwrap().modified().unwrap(),
            )
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn names(state: &[(String, Vec<u8>, std::time::SystemTime)]) -> Vec<&str> {
    state.iter().map(|s| s.0.as_str()).collect()
}

/// A store at the latest schema holding corpus `toy` (a routine, a claim, a
/// fact, a snapshot) and collection `toys`, closed cleanly. In rollback-journal
/// mode when `wal` is false. The store lives in a directory whose name has a
/// space, so path handling is exercised too.
fn current_store(root: &Path, wal: bool) -> PathBuf {
    let dir = root.join(if wal { "wal store" } else { "rollback store" });
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("current.pinakes");
    {
        let db = SqliteBackend::open(&path).unwrap();
        db.corpus_insert(&Corpus::new(
            "toy".into(),
            "Toy".into(),
            "code".into(),
            "/nonexistent/toy".into(),
        ))
        .unwrap();
        db.corpus_set_config("toy", &json!({"cpu_spaces": ["rom", "wram"]}))
            .unwrap();
        let mut e = Entity::new(
            "toy:ram_ff0010".into(),
            "toy".into(),
            "RAM_ff0010".into(),
            "variable".into(),
        );
        e.aliases.push("0xff0010".into());
        db.entity_upsert(&e).unwrap();
        let facts = root.join(format!("facts-{wal}.json"));
        std::fs::write(
            &facts,
            json!({"format": 1, "facts": [{
                "id": "var.counter", "kind": "variable", "topic": "weapons",
                "summary": "Frame counter", "data": {"address": "0xff0010", "space": "wram"},
                "confidence": "confirmed", "evidence": ["test"],
            }]})
            .to_string(),
        )
        .unwrap();
        callimachus_core::corrections::fact_import::import(&db, "toy", &[facts], false).unwrap();
        db.collection_insert(&Collection::new("toys", "Toys", CollectionKind::Series))
            .unwrap();

        let mut s = Snap::new("toy", &[])
            .player_facing_topics(&["weapons"])
            .routine(
                R::new("weapon", 0x1000)
                    .blocks(&[(0x1000, 0x1009, true), (0x100a, 0x1013, false)])
                    // Reads a weapons variable and carries no topic tag.
                    .player_facing_by("read", "weapons", "toy:ram_ff0010"),
            )
            .build();
        s.claims.push(ClaimEntry {
            id: "var.counter".into(),
            origin: "fact".into(),
            kind: Some("variable".into()),
            source: None,
            file: None,
            topic: Some("weapons".into()),
            text: "Frame counter".into(),
            fact_hash: None,
            confidence: Some("confirmed".into()),
            anchors: vec!["toy:ram_ff0010".into()],
            addresses: vec![0xff0010],
            unresolved_about: vec![],
            check: None,
            check_auto: false,
            variables: vec![],
            base: Status::Inferred,
            status: Status::Inferred,
            evidence: vec![],
            supporting_runs: 0,
            supporting_states: vec![],
            perturbed_runs: vec![],
            not_evaluable: vec![],
        });
        snap::store_snapshot(&db, &s);
    }
    if !wal {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "delete").unwrap();
    }
    let head = std::fs::read(&path).unwrap();
    assert_eq!(
        head[18] == 2,
        wal,
        "fixture is in the intended journal mode"
    );
    path
}

/// Read-only invocations, as args after `--pinakes <store>`.
fn read_only_invocations(seeds_out: &str) -> Vec<Vec<String>> {
    let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    vec![
        a(&["status"]),
        a(&["corpus", "list"]),
        a(&["inspect", "entities", "toy"]),
        a(&["about", "toy", "0x1000"]),
        a(&["stale", "toy"]),
        a(&["export", "toy"]),
        a(&["facts", "list", "toy"]),
        a(&["facts", "show", "toy", "var.counter"]),
        a(&["collection", "list"]),
        a(&["collection", "status", "toys"]),
        a(&["history", "prune", "toy", "--keep", "1", "--dry-run"]),
        a(&["kb", "runs", "list", "toy"]),
        a(&["kb", "report", "toy"]),
        a(&["kb", "report", "toy", "--json"]),
        a(&["kb", "report", "toy", "--topic", "weapons"]),
        a(&["kb", "show", "toy", "routines.reached"]),
        a(&[
            "kb",
            "show",
            "toy",
            "routines.reached",
            "--topic",
            "weapons",
        ]),
        a(&[
            "kb",
            "show",
            "toy",
            "blocks.needs-reason",
            "--basis",
            "fact",
        ]),
        a(&["kb", "fact", "toy", "var.counter"]),
        a(&["kb", "seeds", "toy", "--out", seeds_out]),
    ]
}

#[test]
fn read_only_commands_succeed_and_leave_wal_and_rollback_stores_byte_identical() {
    let root = tempfile::tempdir().unwrap();
    for wal in [true, false] {
        let store = current_store(root.path(), wal);
        let dir = store.parent().unwrap();
        let before = dir_state(dir);
        assert_eq!(names(&before), vec!["current.pinakes"], "wal={wal}");
        let seeds_out = root.path().join(format!("seeds-{wal}.json"));

        for args in read_only_invocations(seeds_out.to_str().unwrap()) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = calli(root.path(), &store, &args);
            let t = text(&out);
            assert!(out.status.success(), "wal={wal} {args:?}: {t}");
            assert!(!t.contains("calli migrate"), "wal={wal} {args:?}: {t}");
            assert_eq!(
                dir_state(dir),
                before,
                "wal={wal} {args:?}: the store directory changed"
            );
        }
    }
}

#[test]
fn kb_show_and_report_under_a_topic_include_routines_that_only_read_its_state() {
    let root = tempfile::tempdir().unwrap();
    let store = current_store(root.path(), true);
    let out = calli(
        root.path(),
        &store,
        &[
            "kb",
            "show",
            "toy",
            "routines.reached",
            "--topic",
            "weapons",
            "--json",
        ],
    );
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["total"], 1, "{t}");
    assert_eq!(v["items"][0]["name"], "weapon", "{t}");
    let out = calli(
        root.path(),
        &store,
        &["kb", "report", "toy", "--topic", "weapons"],
    );
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(!t.contains("topics: none"), "{t}");
}

/// Run the binary for at most `secs`, with no stdin; true when it exited by
/// itself.
fn run_for(home: &Path, store: &Path, args: &[&str], secs: u64) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_calli"))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .arg("--pinakes")
        .arg(store)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let exited = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if start.elapsed().as_secs() >= secs {
            child.kill().ok();
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let out = child.wait_with_output().unwrap();
    (exited, text(&out))
}

#[test]
fn mcp_and_serve_open_the_store_read_only_on_both_journal_modes() {
    let root = tempfile::tempdir().unwrap();
    for wal in [true, false] {
        let store = current_store(root.path(), wal);
        let dir = store.parent().unwrap();
        let before = dir_state(dir);
        // The servers never open `immutable`, so SQLite may add a `-shm`
        // file; the store itself must stay byte-identical.
        let store_only = |d: &Path| -> Vec<_> {
            dir_state(d)
                .into_iter()
                .filter(|s| s.0 == "current.pinakes")
                .collect()
        };
        let before_store = store_only(dir);

        // The MCP server reads stdin; with it closed the server ends.
        let (_, t) = run_for(root.path(), &store, &["mcp"], 20);
        assert!(!t.contains("calli migrate"), "wal={wal} mcp: {t}");
        assert_eq!(
            store_only(dir),
            before_store,
            "wal={wal}: mcp changed the store"
        );

        // The HTTP server runs until killed.
        let (exited, t) = run_for(root.path(), &store, &["serve", "--port", "0"], 3);
        assert!(!exited, "wal={wal} serve exited early: {t}");
        assert_eq!(
            store_only(dir),
            before_store,
            "wal={wal}: serve changed the store"
        );
        let _ = &before;
    }
}

#[test]
fn every_read_only_command_refuses_an_older_store_with_the_migrate_hint() {
    let dir = tempfile::tempdir().unwrap();
    let store = old_store(dir.path());
    let before = dir_state(store.parent().unwrap());
    let seeds_out = dir.path().join("seeds.json");

    let mut invocations = read_only_invocations(seeds_out.to_str().unwrap());
    invocations.push(vec!["mcp".into()]);
    invocations.push(vec!["serve".into(), "--port".into(), "0".into()]);
    for args in invocations {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (exited, t) = run_for(dir.path(), &store, &args, 20);
        assert!(exited, "{args:?} did not stop: {t}");
        assert!(
            t.contains(&format!(
                "store is at schema {OLD_SCHEMA}; run `calli migrate`"
            )),
            "{args:?}: {t}"
        );
        assert_eq!(
            dir_state(store.parent().unwrap()),
            before,
            "{args:?}: the store changed"
        );
    }
    assert!(!seeds_out.exists());
}
