//! An open that builds its indexes in the background: queries and writes
//! right after it see what they would with every index in place. A binary
//! of its own, since the record count that selects a background build is
//! one per process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lora_database::{
    Database, DatabaseOpenOptions, InMemoryGraph, LoraError, LoraErrorCode, TransactionMode,
};
use lora_executor::CancellableDeadline;
use lora_store::{
    set_background_index_min_records, GraphStorage, MutationEvent, Properties, PropertyValue,
};
use lora_wal::{Lsn, SyncMode, Wal, WalConfig};

#[path = "support/every_index.rs"]
mod every_index;
use every_index::{change_docs, seed_docs, EVERY_KIND, EVERY_KIND_QUERIES};

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "lora-bg-index-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Path) -> Database<InMemoryGraph> {
    set_background_index_min_records(0);
    let options = DatabaseOpenOptions::default().with_database_dir(dir);
    Database::open_named("bg", options).unwrap()
}

fn rows(db: &Database<InMemoryGraph>, query: &str) -> String {
    let rows = db
        .execute_rows(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    format!("{rows:?}")
}

/// Every kind of index over `docs` documents, checkpointed; with
/// `replayed`, further writes are left in the log.
fn filled(dir: &Path, docs: u32, replayed: bool) -> Vec<String> {
    let db = open(dir);
    seed_docs(&db, 0, docs);
    for statement in EVERY_KIND {
        db.execute_rows(statement).unwrap();
    }
    change_docs(&db, 1);
    db.sync().unwrap();
    if replayed {
        change_docs(&db, 2);
    }
    EVERY_KIND_QUERIES.iter().map(|q| rows(&db, q)).collect()
}

fn is_background(db: &Database<InMemoryGraph>) -> bool {
    db.with_store(|g| g.index_build().is_some())
}

#[test]
fn the_first_query_waits_for_the_index_it_reads() {
    for replayed in [false, true] {
        let dir = TmpDir::new();
        let expected = filled(&dir.0, 3_000, replayed);
        for (query, expected) in EVERY_KIND_QUERIES.iter().zip(&expected) {
            let db = open(&dir.0);
            assert!(is_background(&db));
            assert_eq!(&rows(&db, query), expected, "{replayed}: {query}");
        }
        // All at once, from several threads.
        let db = open(&dir.0);
        std::thread::scope(|scope| {
            for (query, expected) in EVERY_KIND_QUERIES.iter().zip(&expected) {
                let db = &db;
                scope.spawn(move || assert_eq!(&rows(db, query), expected, "{query}"));
            }
        });
    }
}

#[test]
fn the_first_write_finds_every_index_built() {
    let dir = TmpDir::new();
    filled(&dir.0, 3_000, true);
    let repeat = "CREATE (:Doc {key: 'doc:77', rank: 1})";

    let db = open(&dir.0);
    let error = db.execute_rows(repeat).unwrap_err().to_string();
    assert!(error.contains("22N79"), "{error}");
    drop(db);

    let db = open(&dir.0);
    let mut tx = db.begin_transaction(TransactionMode::ReadWrite).unwrap();
    let error = tx
        .execute_with_params(repeat, None, Default::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("22N79"), "{error}");
    drop(tx);
    drop(db);

    // Writes as the first thing after an open reach every index.
    let db = open(&dir.0);
    change_docs(&db, 3);
    let expected: Vec<String> = EVERY_KIND_QUERIES.iter().map(|q| rows(&db, q)).collect();
    db.sync().unwrap();
    drop(db);
    let db = open(&dir.0);
    for (query, expected) in EVERY_KIND_QUERIES.iter().zip(&expected) {
        assert_eq!(&rows(&db, query), expected, "{query}");
    }
}

#[test]
fn index_ddl_in_the_replayed_log_is_applied() {
    let dir = TmpDir::new();
    filled(&dir.0, 1_000, false);
    let db = open(&dir.0);
    db.execute_rows("DROP INDEX doc_title").unwrap();
    db.execute_rows("DROP CONSTRAINT doc_key").unwrap();
    db.execute_rows("CREATE (:Doc {key: 'doc:77', rank: 1})")
        .unwrap();
    db.execute_rows("CREATE RANGE INDEX doc_title2 FOR (d:Doc) ON (d.title)")
        .unwrap();
    drop(db);
    let db = open(&dir.0);
    let found = rows(&db, "MATCH (d:Doc {key: 'doc:77'}) RETURN count(d) AS n");
    assert!(found.contains('2'), "{found}");
    let names: Vec<String> =
        db.with_store(|g| g.list_indexes().into_iter().map(|d| d.name).collect());
    assert!(names.contains(&"doc_title2".to_string()), "{names:?}");
    assert!(!names.contains(&"doc_title".to_string()), "{names:?}");
    let title = rows(
        &db,
        "MATCH (d:Doc) WHERE d.title = 'Title 9' RETURN count(d) AS n",
    );
    assert!(title.contains('1'), "{title}");
}

#[test]
fn closing_or_checkpointing_during_the_build_loses_nothing() {
    let dir = TmpDir::new();
    let expected = filled(&dir.0, 3_000, true);
    for round in 0..4 {
        let db = open(&dir.0);
        if round % 2 == 1 {
            db.sync().unwrap();
        }
        drop(db);
    }
    // A graph someone still holds keeps answering after the close.
    let db = open(&dir.0);
    let held = db.snapshot();
    drop(db);
    let ids =
        held.find_node_ids_by_property(Some("Doc"), "key", &PropertyValue::String("doc:77".into()));
    assert_eq!(ids.len(), 1);
    drop(held);
    let db = open(&dir.0);
    for (query, expected) in EVERY_KIND_QUERIES.iter().zip(&expected) {
        assert_eq!(&rows(&db, query), expected, "{query}");
    }
}

/// Data that violates its constraint, which no write through the database
/// makes: here a log record from outside it.
#[test]
fn a_violated_constraint_makes_the_database_read_only() {
    let dir = TmpDir::new();
    let snapshot = dir.0.join("before.snapshot");
    let db = Database::in_memory();
    db.execute_rows("CREATE CONSTRAINT doc_k FOR (d:Doc) REQUIRE d.k IS UNIQUE")
        .unwrap();
    db.execute_rows("CREATE (:Doc {k: 1})").unwrap();
    db.save_snapshot_to(&snapshot).unwrap();

    let log = dir.0.join("wal");
    let sync_mode = SyncMode::GroupSync { interval_ms: 1_000 };
    let (wal, _) = Wal::open(&log, sync_mode, 1 << 20, Lsn::ZERO).unwrap();
    let mut properties = Properties::new();
    properties.insert("k".into(), PropertyValue::Int(1));
    wal.commit_tx(vec![MutationEvent::CreateNode {
        id: 1,
        labels: vec!["Doc".into()],
        properties,
    }])
    .unwrap();
    wal.force_fsync().unwrap();
    drop(wal);

    set_background_index_min_records(0);
    let db = Database::recover(
        &snapshot,
        WalConfig::Enabled {
            dir: log,
            sync_mode,
            segment_target_bytes: 1 << 20,
            truncate_corrupt_tail: false,
        },
    )
    .unwrap();
    let count = rows(&db, "MATCH (d:Doc) RETURN count(d) AS n");
    assert!(count.contains('2'), "{count}");
    for write in ["CREATE (:Other)", "MATCH (d:Doc) DETACH DELETE d"] {
        let error = db.execute_rows(write).unwrap_err().to_string();
        assert!(
            error.contains("doc_k") && error.contains("read-only"),
            "{error}"
        );
    }
    assert!(db.begin_transaction(TransactionMode::ReadWrite).is_err());
}

#[test]
fn a_write_with_a_deadline_does_not_wait_past_it() {
    let dir = TmpDir::new();
    filled(&dir.0, 3_000, false);
    let db = open(&dir.0);
    let started = Instant::now();
    // Either the build was done by then, or the write gave up.
    let _ = db.begin_transaction_deadline(TransactionMode::ReadWrite, Some(started));
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// `docs` documents under every kind of index, in a database whose index
/// build was announced and never comes: a query that needs an index can
/// only wait for it.
fn never_built(docs: u32) -> Database<InMemoryGraph> {
    let db = Database::in_memory();
    seed_docs(&db, 0, docs);
    for statement in EVERY_KIND {
        db.execute_rows(statement).unwrap();
    }
    let bytes = db.save_snapshot_to_bytes().unwrap();
    set_background_index_min_records(0);
    let (graph, _) = lora_snapshot::read_graph_snapshot_deferring(&bytes[..], None).unwrap();
    let build = graph.index_build().expect("indexes left to build");
    build.schedule(lora_executor::cancel::active_deadline_passed);
    Database::from_graph(graph)
}

fn is_timeout(error: &LoraError) -> bool {
    error.code() == LoraErrorCode::Timeout
}

/// Whichever way a read runs, a wait for an index ends at its deadline
/// with a timeout, never with the rows an unbuilt index gives.
#[test]
fn a_read_with_a_deadline_does_not_wait_past_it() {
    const LIMIT: Duration = Duration::from_millis(30);
    let db = never_built(200);
    // The vector indexes are ready when an open returns.
    let mut queries: Vec<&str> = EVERY_KIND_QUERIES
        .iter()
        .copied()
        .filter(|q| !q.contains("vector.query"))
        .collect();
    // An empty index would give these a row, or a plausible answer.
    queries.extend([
        "MATCH (d:Doc {key: 'doc:77'}) RETURN count(d) AS v",
        "MATCH (d:Doc) WHERE d.rank > 40 RETURN count(d) AS v",
        "OPTIONAL MATCH (d:Doc) WHERE d.rank > 95 RETURN d.key AS v",
        "MATCH (d:Doc) WHERE d.title CONTAINS 'tle 12' RETURN count(*) AS v \
         UNION ALL RETURN 1 AS v",
        "UNWIND [1, 2] AS i RETURN EXISTS { MATCH (d:Doc {key: 'doc:' + toString(i)}) } AS v",
        "MATCH (d:Doc {key: 'doc:3'})-[:LINK]->(e) RETURN e.key AS v LIMIT 1",
    ]);
    let started = Instant::now();
    for query in &queries {
        let deadline = || Instant::now() + LIMIT;
        let read = db.execute_with_params_deadline(query, None, Default::default(), deadline());
        assert!(is_timeout(&read.unwrap_err()), "execute: {query}");
        let read = db.execute_with_params_deadline_max_rows(
            query,
            None,
            Default::default(),
            deadline(),
            1_000,
        );
        assert!(is_timeout(&read.unwrap_err()), "max rows: {query}");
        if query.starts_with("CALL") {
            continue;
        }
        let read = db.profile_with_deadline(query, None, Some(deadline()));
        assert!(is_timeout(&read.unwrap_err()), "profile: {query}");
        let mut tx = db.begin_transaction(TransactionMode::ReadOnly).unwrap();
        let read = tx.execute_with_params_deadline(query, None, Default::default(), deadline());
        assert!(is_timeout(&read.unwrap_err()), "transaction: {query}");
        // As the bindings run a stream.
        let _scope = lora_executor::cancel::DeadlineScope::enter(Some(deadline()));
        let read = db
            .stream(query)
            .and_then(|mut rows| rows.next_row().map_err(LoraError::from_anyhow));
        assert!(is_timeout(&read.unwrap_err()), "stream: {query}");
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");

    // What needs no index does not wait.
    let read = db.execute_with_params_deadline(
        "MATCH (d:Doc) RETURN count(d) AS v",
        None,
        Default::default(),
        Instant::now() + Duration::from_secs(20),
    );
    assert!(read.is_ok());
}

#[test]
fn cancelling_a_read_ends_its_wait_for_an_index() {
    let db = never_built(200);
    let mut handle = CancellableDeadline::new(None);
    let deadline = handle.deadline();
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            db.execute_with_params_deadline(
                EVERY_KIND_QUERIES[0],
                None,
                Default::default(),
                deadline,
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        handle.cancel();
        assert!(is_timeout(&read.join().unwrap().unwrap_err()));
    });
}
