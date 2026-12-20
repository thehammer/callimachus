//! Read-only commands never upgrade a store; `calli migrate` does.
//!
//! Drives the built `calli` binary against a store frozen at schema 19.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
