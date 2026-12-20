//! The staleness cache key moves when the corrections change and not
//! otherwise, so a cached freshness verdict is never served after a fact edit
//! (every fact edit is a correction). Fictional corpus `toy`.

#[path = "common/observed_snapshot.rs"]
mod snap;

use callimachus_core::corrections::CorrectionKind;
use callimachus_core::kb::fresh::staleness_key;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::Corpus;
use snap::Snap;

const CORP: &str = "toy";

fn store() -> SqliteBackend {
    let db = SqliteBackend::open_in_memory().unwrap();
    db.corpus_insert(&Corpus::new(
        CORP.into(),
        "Toy".into(),
        "binary-export".into(),
        "/nonexistent/bundle".into(),
    ))
    .unwrap();
    db
}

fn rename(entity: &str, name: &str) -> CorrectionKind {
    CorrectionKind::Rename {
        entity_id: entity.into(),
        new_name: name.into(),
    }
}

fn key(db: &SqliteBackend) -> String {
    let s = Snap::new(CORP, &[]).build();
    staleness_key(db, CORP, &s).unwrap()
}

#[test]
fn the_key_is_stable_while_nothing_changes() {
    let db = store();
    assert_eq!(key(&db), key(&db));
    db.correction_insert(Some(CORP), None, &rename("toy:0x1000", "fire"))
        .unwrap();
    assert_eq!(key(&db), key(&db));
}

#[test]
fn adding_a_correction_changes_the_key() {
    let db = store();
    let before = key(&db);
    db.correction_insert(Some(CORP), None, &rename("toy:0x1000", "fire"))
        .unwrap();
    let one = key(&db);
    assert_ne!(before, one);
    db.correction_insert(Some(CORP), None, &rename("toy:0x2000", "bomb"))
        .unwrap();
    assert_ne!(one, key(&db));
}

#[test]
fn deleting_a_correction_changes_the_key() {
    let db = store();
    let a = db
        .correction_insert(Some(CORP), None, &rename("toy:0x1000", "fire"))
        .unwrap();
    let b = db
        .correction_insert(Some(CORP), None, &rename("toy:0x2000", "bomb"))
        .unwrap();
    let both = key(&db);
    // Deleting the older one leaves the newest in place.
    assert!(db.correction_delete(&a).unwrap());
    let without_a = key(&db);
    assert_ne!(both, without_a);
    assert!(db.correction_delete(&b).unwrap());
    let none = key(&db);
    assert_ne!(without_a, none);
    assert_ne!(both, none);
}

#[test]
fn replacing_the_newest_correction_changes_the_key() {
    let db = store();
    db.correction_insert(Some(CORP), None, &rename("toy:0x1000", "fire"))
        .unwrap();
    let newest = db
        .correction_insert(Some(CORP), None, &rename("toy:0x2000", "bomb"))
        .unwrap();
    let before = key(&db);
    assert!(db.correction_delete(&newest).unwrap());
    db.correction_insert(Some(CORP), None, &rename("toy:0x2000", "mine"))
        .unwrap();
    assert_ne!(before, key(&db), "same count, different correction");
}

#[test]
fn another_corpus_corrections_do_not_move_the_key() {
    let db = store();
    db.corpus_insert(&Corpus::new(
        "other".into(),
        "Other".into(),
        "binary-export".into(),
        "/nonexistent/other".into(),
    ))
    .unwrap();
    let before = key(&db);
    db.correction_insert(Some("other"), None, &rename("other:0x1000", "x"))
        .unwrap();
    assert_eq!(before, key(&db));
}
