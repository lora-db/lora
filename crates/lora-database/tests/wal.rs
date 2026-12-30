//! Integration tests for the WAL-aware Database constructors.
//!
//! These exercise the seam between `Database<InMemoryGraph>` and
//! `lora-wal::Wal` end-to-end: a real query path drives mutations
//! through the engine, the WAL captures them under the store write lock,
//! and a fresh process (modelled by dropping + re-opening the
//! database) recovers them via replay.

use std::io::Write;
use std::path::{Path, PathBuf};

use lora_database::{
    resolve_database_path, Database, DatabaseName, DatabaseOpenOptions, ExecuteOptions,
    ResultFormat,
};
use lora_store::{MutationEvent, Properties, PropertyValue};
use lora_wal::{Lsn, SyncMode, Wal, WalConfig};

// ---------------------------------------------------------------------------
// Test scaffolding
// ---------------------------------------------------------------------------

/// Per-test scratch directory. Roll our own (matching the snapshot
/// tests' helper) so we don't take a `tempfile` dev-dependency.
struct TmpDir {
    path: PathBuf,
}

impl TmpDir {
    fn new(tag: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "lora-db-wal-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn copy_dir_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let from_path = entry.path();
        let to_path = to.join(entry.file_name());
        if from_path.is_dir() {
            copy_dir_all(&from_path, &to_path);
        } else {
            std::fs::copy(&from_path, &to_path).unwrap();
        }
    }
}

fn write_archive_without_manifest(path: &Path) {
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(b"not-a-lora-container").unwrap();
    file.sync_all().unwrap();
}

fn rows() -> Option<ExecuteOptions> {
    Some(ExecuteOptions {
        format: ResultFormat::Rows,
    })
}

fn enabled(dir: &Path) -> WalConfig {
    WalConfig::Enabled {
        dir: dir.to_path_buf(),
        sync_mode: SyncMode::GroupSync {
            interval_ms: 60_000,
        },
        segment_target_bytes: 8 * 1024 * 1024,
        truncate_corrupt_tail: false,
    }
}

fn group_enabled(dir: &Path) -> WalConfig {
    WalConfig::Enabled {
        dir: dir.to_path_buf(),
        sync_mode: SyncMode::GroupSync {
            interval_ms: 60_000,
        },
        segment_target_bytes: 8 * 1024 * 1024,
        truncate_corrupt_tail: false,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn disabled_config_behaves_like_in_memory() {
    let db = Database::open_with_wal(WalConfig::Disabled).unwrap();
    db.execute("CREATE (:User {id: 1})", rows()).unwrap();
    assert_eq!(db.node_count(), 1);
    assert!(db.wal().is_none());
}

#[test]
fn database_name_validation_accepts_only_portable_names() {
    for valid in [
        "app",
        "app.loradb",
        "tenant_01",
        "tenant+01",
        "a-b",
        "A123",
        "./database-dir/application",
        "database_dir/app.loradb",
    ] {
        assert!(
            DatabaseName::parse(valid).is_ok(),
            "{valid} should be valid"
        );
    }

    for invalid in [
        "",
        ".",
        "..",
        "../x",
        "/absolute/app",
        "x//y",
        "a-b.c",
        "app.txt",
        "has space",
        "ümlaut",
    ] {
        assert!(
            DatabaseName::parse(invalid).is_err(),
            "{invalid:?} should be invalid"
        );
    }
}

#[test]
fn named_database_resolves_to_lora_root_under_database_dir() {
    let dir = TmpDir::new("named-path");
    let path = resolve_database_path("app_01", dir.path()).unwrap();
    assert_eq!(path, dir.path().join("app_01.loradb"));

    let path = resolve_database_path("./tenant-a/application", dir.path()).unwrap();
    assert_eq!(path, dir.path().join("tenant-a").join("application.loradb"));

    let path = resolve_database_path("tenant_b/app.loradb", dir.path()).unwrap();
    assert_eq!(path, dir.path().join("tenant_b").join("app.loradb"));
}

#[test]
fn named_database_persists_under_lora_root() {
    let dir = TmpDir::new("named-recover");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.execute("CREATE (:User {id: 1})", rows()).unwrap();
    }

    assert!(
        dir.path().join("app.loradb").is_file(),
        "named databases should persist as a portable .loradb container file"
    );
    assert!(
        !dir.path().join("app.loradb.wal").exists(),
        "clean shutdown should remove the durable sidecar after archiving"
    );
    let bytes = std::fs::read(dir.path().join("app.loradb")).unwrap();
    assert_eq!(&bytes[..8], b"LORADB2\0");

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 1);
}

#[test]
fn named_database_recovers_from_durable_sidecar_when_archive_lags() {
    let dir = TmpDir::new("named-sidecar-recover");
    let archive_path = dir.path().join("app.loradb");
    let sidecar_path = dir.path().join("app.loradb.wal");
    let saved_sidecar = dir.path().join("saved-sidecar");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions {
                sync_mode: SyncMode::GroupSync {
                    interval_ms: 60_000,
                },
                ..DatabaseOpenOptions::default().with_database_dir(dir.path())
            },
        )
        .unwrap();
        db.execute("CREATE (:N {id: 1})", rows()).unwrap();
    }
    let stale_archive = std::fs::read(&archive_path).unwrap();

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions {
                sync_mode: SyncMode::GroupSync {
                    interval_ms: 60_000,
                },
                ..DatabaseOpenOptions::default().with_database_dir(dir.path())
            },
        )
        .unwrap();
        db.execute("CREATE (:N {id: 2})", rows()).unwrap();
        copy_dir_all(&sidecar_path, &saved_sidecar);
    }

    std::fs::write(&archive_path, stale_archive).unwrap();
    copy_dir_all(&saved_sidecar, &sidecar_path);

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        assert_eq!(db.node_count(), 2);
    }

    assert!(
        !sidecar_path.exists(),
        "clean recovery shutdown should archive and remove the sidecar"
    );
}

#[test]
fn named_database_sync_makes_archive_immediately_portable() {
    let dir = TmpDir::new("named-sync-source");
    let portable_dir = TmpDir::new("named-sync-copy");

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions {
            sync_mode: SyncMode::GroupSync {
                interval_ms: 60_000,
            },
            ..DatabaseOpenOptions::default().with_database_dir(dir.path())
        },
    )
    .unwrap();
    db.execute("CREATE (:Synced {id: 1})", rows()).unwrap();
    db.sync().unwrap();

    std::fs::copy(
        dir.path().join("app.loradb"),
        portable_dir.path().join("app.loradb"),
    )
    .unwrap();

    let recovered = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(portable_dir.path()),
    )
    .unwrap();
    assert_eq!(recovered.node_count(), 1);
}

#[test]
fn named_database_clear_persists_through_archive() {
    let dir = TmpDir::new("named-clear");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.execute("CREATE (:A {id: 1})-[:R]->(:B {id: 2})", rows())
            .unwrap();
        db.try_clear().unwrap();
        assert_eq!(db.node_count(), 0);
        assert_eq!(db.relationship_count(), 0);
    }

    let recovered = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(recovered.node_count(), 0);
    assert_eq!(recovered.relationship_count(), 0);
}

#[test]
fn named_database_cleanup_only_removes_generated_temp_paths() {
    let dir = TmpDir::new("named-temp-cleanup");
    let unrelated_file = dir.path().join("app.loradb.user.tmp");
    let unrelated_dir = dir.path().join("app.loradb.wal.extract.user");
    let generated_file = dir.path().join("app.loradb.1.2.3.tmp");
    let generated_dir = dir.path().join("app.loradb.wal.extract.1.2.3");

    std::fs::write(&unrelated_file, b"keep").unwrap();
    std::fs::create_dir(&unrelated_dir).unwrap();
    std::fs::write(&generated_file, b"delete").unwrap();
    std::fs::create_dir(&generated_dir).unwrap();

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.sync().unwrap();
    }

    assert!(unrelated_file.exists());
    assert!(unrelated_dir.exists());
    assert!(!generated_file.exists());
    assert!(!generated_dir.exists());
}

/// A clean close deletes the sidecar through a trash name, so a close
/// that dies midway leaves a trash directory, never a partial sidecar the
/// next open would trust over the complete container.
#[test]
fn named_database_ignores_and_removes_a_half_deleted_sidecar_in_trash() {
    let dir = TmpDir::new("named-trash");
    let open = || {
        Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap()
    };
    {
        let db = open();
        db.execute("CREATE (:N {id: 1})", rows()).unwrap();
        db.execute("CREATE (:N {id: 2})", rows()).unwrap();
        db.sync().unwrap();
        db.execute("CREATE (:N {id: 3})", rows()).unwrap();
        copy_dir_all(
            &dir.path().join("app.loradb.wal"),
            &dir.path().join("saved"),
        );
    }
    assert!(!dir.path().join("app.loradb.wal").exists());

    // What an interrupted delete leaves: the trash holds a WAL segment
    // without the snapshot it continues.
    let trash = dir.path().join("app.loradb.wal.trash.1.2.3");
    std::fs::create_dir(&trash).unwrap();
    for entry in std::fs::read_dir(dir.path().join("saved")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("wal") {
            std::fs::copy(&path, trash.join(path.file_name().unwrap())).unwrap();
        }
    }

    let db = open();
    assert_eq!(db.node_count(), 3);
    assert!(!trash.exists(), "open should remove leftover trash");
}

#[test]
fn named_database_rejects_invalid_archive_without_publishing_partial_sidecar() {
    let dir = TmpDir::new("named-invalid-archive");
    let archive_path = dir.path().join("app.loradb");
    let sidecar_path = dir.path().join("app.loradb.wal");
    write_archive_without_manifest(&archive_path);

    let err = match Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    ) {
        Ok(_) => panic!("invalid archive should fail to open"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("container"),
        "unexpected error: {err}"
    );
    assert!(
        !sidecar_path.exists(),
        "failed archive extraction must not leave a partial sidecar"
    );
}

#[test]
fn named_database_rejects_concurrent_archive_open() {
    let dir = TmpDir::new("named-concurrent-open");

    let first = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();

    let err = match Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    ) {
        Ok(_) => panic!("second archive open should fail"),
        Err(err) => err,
    };
    assert_eq!(err.code(), lora_database::LoraErrorCode::Locked, "{err}");
    assert!(
        err.to_string().contains("locked by another process"),
        "{err}"
    );

    drop(first);
    let reopened = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(reopened.node_count(), 0);
}

#[test]
fn named_database_recovers_write_burst_from_container() {
    let dir = TmpDir::new("named-burst");

    {
        let db = Database::open_named(
            "burst",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        for i in 0..250 {
            db.execute(&format!("CREATE (:Burst {{id: {i}}})"), rows())
                .unwrap();
        }
        assert_eq!(db.node_count(), 250);
    }

    let archive_path = dir.path().join("burst.loradb");
    assert!(archive_path.is_file());
    let bytes = std::fs::read(&archive_path).unwrap();
    assert_eq!(&bytes[..8], b"LORADB2\0");

    let db = Database::open_named(
        "burst",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 250);
    let result = db
        .execute("MATCH (n:Burst) RETURN n.id AS id ORDER BY id", rows())
        .unwrap();
    let json = serde_json::to_value(&result).unwrap();
    let row_array = json["rows"].as_array().expect("rows array");
    assert_eq!(row_array.first().unwrap()["id"], serde_json::json!(0));
    assert_eq!(row_array.last().unwrap()["id"], serde_json::json!(249));
}

#[test]
fn named_database_sync_embeds_snapshot_frame() {
    let dir = TmpDir::new("named-sync-snapshot-frame");

    {
        let db = Database::open_named(
            "snap",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.execute(
            "UNWIND list.range(1, 50) AS i CREATE (:Snap {id: i})",
            rows(),
        )
        .unwrap();
        db.sync().unwrap();
    }

    let archive_path = dir.path().join("snap.loradb");
    let bytes = std::fs::read(&archive_path).unwrap();
    assert_eq!(&bytes[..8], b"LORADB2\0");
    assert!(
        bytes
            .windows("snapshot.lsnap".len())
            .any(|window| window == b"snapshot.lsnap"),
        "sync should embed a base snapshot frame in the portable container"
    );

    let db = Database::open_named(
        "snap",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 50);
}

#[test]
fn named_database_sync_keeps_the_snapshot_beside_the_wal() {
    let dir = TmpDir::new("named-sync-snapshot-file");
    let sidecar = dir.path().join("app.loradb.wal");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.execute(
            "CREATE CONSTRAINT item_key FOR (n:Item) REQUIRE n.key IS UNIQUE",
            rows(),
        )
        .unwrap();
        db.execute(
            "UNWIND list.range(1, 200) AS i \
             CREATE (:Item {key: i, name: 'item-' + toString(i), tags: ['a', i]})",
            rows(),
        )
        .unwrap();
        db.execute(
            "MATCH (a:Item {key: 1}), (b:Item {key: 2}) CREATE (a)-[:NEXT {w: 1.5}]->(b)",
            rows(),
        )
        .unwrap();
        for _ in 0..3 {
            db.sync().unwrap();
            assert!(sidecar.join("snapshot.lsnap").is_file());
            assert!(!sidecar.join("snapshot.lsnap.tmp").exists());
        }
        db.execute("CREATE (:Item {key: 201})", rows()).unwrap();
    }

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 201);
    assert_eq!(db.relationship_count(), 1);
    let result = db
        .execute(
            "MATCH (a:Item {key: 1})-[r:NEXT]->(b) RETURN a.name AS name, a.tags AS tags, r.w AS w, b.key AS key",
            rows(),
        )
        .unwrap();
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(
        json["rows"][0],
        serde_json::json!({"name": "item-1", "tags": ["a", 1], "w": 1.5, "key": 2})
    );
    // The constraint came back with the snapshot.
    assert!(db.execute("CREATE (:Item {key: 5})", rows()).is_err());
}

#[test]
fn named_database_sync_runs_beside_writers() {
    let dir = TmpDir::new("named-sync-writers");

    {
        let db = std::sync::Arc::new(
            Database::open_named(
                "app",
                DatabaseOpenOptions::default().with_database_dir(dir.path()),
            )
            .unwrap(),
        );
        let writer = {
            let db = db.clone();
            std::thread::spawn(move || {
                for i in 0..300 {
                    db.execute(&format!("CREATE (:W {{id: {i}}})"), rows())
                        .unwrap();
                }
            })
        };
        for _ in 0..5 {
            db.sync().unwrap();
        }
        writer.join().unwrap();
        db.sync().unwrap();
    }

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 300);
}

#[test]
fn named_database_sidecar_without_a_snapshot_file_takes_the_archive_snapshot() {
    // A sidecar left by a version that held the snapshot in memory has
    // segments but no `snapshot.lsnap`.
    let dir = TmpDir::new("named-legacy-sidecar");
    let sidecar = dir.path().join("app.loradb.wal");
    let saved_sidecar = dir.path().join("saved-sidecar");
    let saved_archive = dir.path().join("saved.loradb");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap();
        db.execute("UNWIND list.range(1, 20) AS i CREATE (:N {id: i})", rows())
            .unwrap();
        db.sync().unwrap();
        db.execute("CREATE (:N {id: 21})", rows()).unwrap();
        copy_dir_all(&sidecar, &saved_sidecar);
        std::fs::copy(dir.path().join("app.loradb"), &saved_archive).unwrap();
    }

    std::fs::remove_file(saved_sidecar.join("snapshot.lsnap")).unwrap();
    std::fs::copy(&saved_archive, dir.path().join("app.loradb")).unwrap();
    copy_dir_all(&saved_sidecar, &sidecar);

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert!(sidecar.join("snapshot.lsnap").is_file());
    assert_eq!(db.node_count(), 21);
}

#[test]
fn named_database_sync_drops_the_wal_its_snapshot_covers() {
    let dir = TmpDir::new("named-sync-truncate");
    let sidecar = dir.path().join("app.loradb.wal");
    let options = || DatabaseOpenOptions {
        segment_target_bytes: 4 * 1024,
        ..DatabaseOpenOptions::default().with_database_dir(dir.path())
    };
    let segments = || {
        std::fs::read_dir(&sidecar)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension() == Some("wal".as_ref()))
            .count()
    };

    {
        let db = Database::open_named("app", options()).unwrap();
        for i in 0..400 {
            db.execute(
                &format!("CREATE (:N {{id: {i}, pad: 'xxxxxxxxxxxxxxxx'}})"),
                rows(),
            )
            .unwrap();
        }
        let before = segments();
        assert!(before > 10, "{before} segments");
        db.sync().unwrap();
        assert!(segments() <= 2, "{} segments after sync", segments());

        // Writes after the checkpoint replay over its snapshot.
        db.execute("MATCH (n:N {id: 7}) SET n.late = true", rows())
            .unwrap();
        db.execute("CREATE (:N {id: 400})", rows()).unwrap();
    }

    let db = Database::open_named("app", options()).unwrap();
    assert_eq!(db.node_count(), 401);
    let result = db
        .execute("MATCH (n:N {late: true}) RETURN n.id AS id", rows())
        .unwrap();
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["rows"], serde_json::json!([{"id": 7}]));
}

/// A long-running process that never calls `sync()` must not keep every
/// WAL segment: once the WAL has grown by `checkpoint_wal_bytes` the
/// database checkpoints on its own.
#[test]
fn named_database_checkpoints_by_wal_size_without_sync() {
    let dir = TmpDir::new("named-auto-checkpoint");
    let sidecar = dir.path().join("app.loradb.wal");
    let options = |checkpoint_wal_bytes| DatabaseOpenOptions {
        segment_target_bytes: 4 * 1024,
        checkpoint_wal_bytes,
        ..DatabaseOpenOptions::default().with_database_dir(dir.path())
    };
    let segments = || {
        std::fs::read_dir(&sidecar)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension() == Some("wal".as_ref()))
            .count()
    };
    let write = |db: &Database<lora_database::InMemoryGraph>, ids: std::ops::Range<u32>| {
        for i in ids {
            db.execute(
                &format!("CREATE (:N {{id: {i}, pad: 'xxxxxxxxxxxxxxxx'}})"),
                rows(),
            )
            .unwrap();
        }
    };

    {
        // Off: the WAL keeps growing.
        let db = Database::open_named("app", options(0)).unwrap();
        write(&db, 0..400);
        assert!(segments() > 10, "{} segments", segments());
    }

    {
        let db = Database::open_named("app", options(32 * 1024)).unwrap();
        write(&db, 400..800);
        // The checkpoint runs on its own thread; wait for its snapshot.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while segments() > 12 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(segments() <= 12, "{} segments", segments());
        assert!(sidecar.join("snapshot.lsnap").is_file());
        write(&db, 800..810);
    }

    let db = Database::open_named("app", options(32 * 1024)).unwrap();
    assert_eq!(db.node_count(), 810);
}

/// Closing a database that wrote more than a little log checkpoints it, so
/// the next open has nothing to replay. A short log, or one of a database
/// with automatic checkpoints off, is left for the next open.
#[test]
fn closing_checkpoints_a_long_log_only() {
    let dir = TmpDir::new("named-close-checkpoint");
    let snapshot = dir.path().join("app.loradb.wal").join("snapshot.lsnap");
    let open = |checkpoint_wal_bytes| {
        Database::open_named(
            "app",
            DatabaseOpenOptions {
                checkpoint_wal_bytes,
                ..DatabaseOpenOptions::default().with_database_dir(dir.path())
            },
        )
        .unwrap()
    };
    let replayed =
        |db: &Database<lora_database::InMemoryGraph>| db.wal().unwrap().wal().uncovered_bytes();
    let write = |db: &Database<lora_database::InMemoryGraph>, count: u32| {
        db.execute(
            &format!(
                "UNWIND range(1, {count}) AS i CREATE (:N {{pad: '{}'}})",
                "x".repeat(1000)
            ),
            rows(),
        )
        .unwrap();
    };
    const AUTO: u64 = 64 * 1024 * 1024;

    let db = open(AUTO);
    write(&db, 100);
    drop(db);
    let db = open(0);
    assert!(!snapshot.exists());
    assert!(replayed(&db) > 0);
    write(&db, 5_000);
    drop(db);
    // Off: the log is still there. Replaying it counts for this close.
    let db = open(AUTO);
    assert!(!snapshot.exists());
    assert!(replayed(&db) > 4 * 1024 * 1024, "{}", replayed(&db));
    assert_eq!(db.node_count(), 5_100);
    drop(db);
    let db = open(AUTO);
    assert!(snapshot.is_file());
    assert_eq!(replayed(&db), 0);
    assert_eq!(db.node_count(), 5_100);
    // A checkpoint while it runs leaves nothing for the close either.
    write(&db, 5_000);
    assert!(replayed(&db) > 4 * 1024 * 1024);
    db.sync().unwrap();
    assert_eq!(replayed(&db), 0);
    write(&db, 1);
    drop(db);
    let db = open(AUTO);
    assert!(replayed(&db) > 0);
    assert_eq!(db.node_count(), 10_101);
}

/// A checkpoint on close that fails leaves the log for the next open.
#[test]
fn a_failed_checkpoint_on_close_loses_nothing() {
    let dir = TmpDir::new("named-close-checkpoint-fails");
    let sidecar = dir.path().join("app.loradb.wal");
    let open = || {
        Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap()
    };
    let db = open();
    db.execute(
        &format!(
            "UNWIND range(1, 5000) AS i CREATE (:N {{pad: '{}'}})",
            "x".repeat(1000)
        ),
        rows(),
    )
    .unwrap();
    // A directory where the checkpoint writes its file.
    let staged = sidecar.join("snapshot.lsnap.tmp");
    std::fs::create_dir_all(staged.join("in-the-way")).unwrap();
    drop(db);
    let _ = std::fs::remove_dir_all(&staged);
    let db = open();
    assert_eq!(db.node_count(), 5_000);
    assert!(db.wal().unwrap().wal().uncovered_bytes() > 0);
}

/// Each checkpoint rewrites the whole snapshot, so the trigger is never
/// below a quarter of the snapshot's size: a bulk load into a large graph
/// must not rewrite it back to back every `checkpoint_wal_bytes`.
#[test]
fn named_database_wal_size_trigger_is_a_quarter_of_the_snapshot_size() {
    let dir = TmpDir::new("named-auto-checkpoint-base");
    let sidecar = dir.path().join("app.loradb.wal");
    let snapshot = sidecar.join("snapshot.lsnap");
    let options = |checkpoint_wal_bytes| DatabaseOpenOptions {
        segment_target_bytes: 4 * 1024,
        checkpoint_wal_bytes,
        ..DatabaseOpenOptions::default().with_database_dir(dir.path())
    };
    let wal_bytes = || -> u64 {
        std::fs::read_dir(&sidecar)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension() == Some("wal".as_ref()))
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum()
    };
    let modified = || std::fs::metadata(&snapshot).unwrap().modified().unwrap();
    let mut next_id = 0u32;
    let mut write = |db: &Database<lora_database::InMemoryGraph>, n: u32| {
        for _ in 0..n {
            // A pad per node that does not compress away, so the
            // snapshot keeps a size worth comparing the WAL with.
            let pad = (0..3u64)
                .map(|i| {
                    format!(
                        "{:016x}",
                        (u64::from(next_id) * 3 + i).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    )
                })
                .collect::<String>();
            db.execute(
                &format!("CREATE (:N {{id: {next_id}, pad: '{pad}'}})"),
                rows(),
            )
            .unwrap();
            next_id += 1;
        }
    };

    {
        let db = Database::open_named("app", options(0)).unwrap();
        write(&db, 3000);
        db.sync().unwrap();
    }

    let db = Database::open_named("app", options(4 * 1024)).unwrap();
    let base = std::fs::metadata(&snapshot).unwrap().len();
    assert!(base > 16 * 1024, "{base} byte snapshot");
    let before = modified();
    let start = wal_bytes();

    // Many times 4 KiB of WAL, but less than a quarter of the snapshot: no
    // checkpoint.
    while wal_bytes() < start + base / 8 {
        write(&db, 20);
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(modified(), before, "checkpointed below a quarter snapshot");

    // Past a quarter of the snapshot's size it checkpoints, well before a
    // whole one.
    while wal_bytes() < start + base / 4 + base / 8 {
        write(&db, 20);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while modified() == before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_ne!(modified(), before, "no checkpoint past a quarter snapshot");
    drop(db);

    let db = Database::open_named("app", options(4 * 1024)).unwrap();
    assert_eq!(db.node_count(), next_id as usize);
}

#[test]
fn named_database_final_archive_flush_captures_group_buffer() {
    let dir = TmpDir::new("named-group-final-flush");

    {
        let db = Database::open_named(
            "app",
            DatabaseOpenOptions {
                database_dir: dir.path().to_path_buf(),
                sync_mode: SyncMode::GroupSync {
                    interval_ms: 60_000,
                },
                ..DatabaseOpenOptions::default()
            },
        )
        .unwrap();
        db.execute(
            "CREATE (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Grace'})",
            rows(),
        )
        .unwrap();

        // Let the archive debounce worker run before the clean shutdown path.
        // The final archive flush on drop must still publish a complete,
        // reopenable archive.
        std::thread::sleep(std::time::Duration::from_millis(1_200));
    }

    let db = Database::open_named(
        "app",
        DatabaseOpenOptions::default().with_database_dir(dir.path()),
    )
    .unwrap();
    assert_eq!(db.node_count(), 2);
    assert_eq!(db.relationship_count(), 1);
}

#[test]
fn fresh_open_then_crash_recover_replays_committed_writes() {
    let dir = TmpDir::new("recover");

    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        db.execute("CREATE (:User {id: 1, name: 'alice'})", rows())
            .unwrap();
        db.execute("CREATE (:User {id: 2, name: 'bob'})", rows())
            .unwrap();
        db.sync().unwrap();
        // Drop without explicit close to model a crash after an explicit
        // GroupSync durability boundary.
    }

    // Fresh process: empty graph + WAL on disk → recover replays.
    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 2);

    // Confirm the property values made it through replay (not just
    // the right number of nodes).
    let result = db
        .execute("MATCH (u:User) RETURN u.id AS id ORDER BY id", rows())
        .unwrap();
    let json = serde_json::to_value(&result).unwrap();
    let row_array = json["rows"].as_array().expect("rows array");
    assert_eq!(row_array.len(), 2);
    assert_eq!(row_array[0]["id"], serde_json::json!(1));
    assert_eq!(row_array[1]["id"], serde_json::json!(2));
}

#[test]
fn read_only_queries_dont_block_recovery() {
    // A read-only query bracketed by arm/commit produces zero records
    // in the WAL. Recovery must handle that without spurious empty
    // events.
    let dir = TmpDir::new("read-only");

    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        db.execute("CREATE (:Tag {v: 1})", rows()).unwrap();
        // Pure reads — should fire no mutation records.
        for _ in 0..5 {
            db.execute("MATCH (t:Tag) RETURN t", rows()).unwrap();
        }
        db.execute("CREATE (:Tag {v: 2})", rows()).unwrap();
    }

    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 2);
}

/// Sum of every `*.wal` file size in `dir`. Used to prove the WAL
/// hot-path is byte-stable across a run of read-only queries.
fn wal_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) == Some("wal") {
            total += std::fs::metadata(&p).unwrap().len();
        }
    }
    total
}

#[test]
fn read_only_queries_do_not_grow_wal_or_advance_lsn() {
    // Regression test for the lazy-begin path: read-only queries
    // through `Database::execute_with_params` must not produce any
    // WAL records, fsyncs, or LSN advances. The user-visible cost
    // of running 200 reads should be 0 bytes added to the log.
    let dir = TmpDir::new("ro-no-grow");
    let db = Database::open_with_wal(enabled(dir.path())).unwrap();

    // One write to seed the WAL with at least one segment.
    db.execute("CREATE (:Tag {v: 1})", rows()).unwrap();

    let bytes_before = wal_bytes(dir.path());
    let lsn_before = db.wal().unwrap().wal().next_lsn();

    for _ in 0..200 {
        db.execute("MATCH (t:Tag) RETURN t", rows()).unwrap();
    }

    let bytes_after = wal_bytes(dir.path());
    let lsn_after = db.wal().unwrap().wal().next_lsn();

    assert_eq!(
        bytes_before,
        bytes_after,
        "200 read-only queries grew the WAL by {} bytes",
        bytes_after.saturating_sub(bytes_before)
    );
    assert_eq!(
        lsn_before, lsn_after,
        "200 read-only queries advanced next_lsn from {} to {}",
        lsn_before, lsn_after
    );
}

#[test]
fn aborted_query_does_not_persist_partial_mutation() {
    // A query that mutates and then errors must leave both the live
    // in-memory state and recovered WAL state at the previous commit.
    let dir = TmpDir::new("aborted");

    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        db.execute("CREATE (:User {id: 1})", rows()).unwrap();

        let err = db
            .execute("CREATE (a)-[:R]->(b) WITH a DELETE a", rows())
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("relationship") || msg.contains("DETACH"),
            "expected the constraint failure to surface, got {err}"
        );

        assert_eq!(
            db.node_count(),
            1,
            "failed auto-commit query must not publish staged nodes"
        );
        assert_eq!(
            db.relationship_count(),
            0,
            "failed auto-commit query must not publish staged relationships"
        );
    }

    let recovered = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(recovered.node_count(), 1);
    assert_eq!(recovered.relationship_count(), 0);
}

#[test]
fn failed_mutating_query_rolls_back_live_state_and_keeps_handle_usable() {
    // Auto-commit mutating queries run against a staged graph: when
    // the executor fails partway through, the staged graph is dropped
    // without publishing and buffered mutation events are not committed
    // to the WAL. Live state and durable recovery both observe only
    // genuinely committed transactions.
    //
    // This test guards two invariants:
    //   1. The failed query does not leak partial nodes or relationships
    //      into the live graph.
    //   2. The handle stays usable after a failed query — the WAL
    //      is not poisoned, follow-up reads/writes succeed.
    //   3. Recovery from snapshot+WAL observes only committed
    //      transactions, not the partial in-memory state from the
    //      aborted query.
    let dir = TmpDir::new("abort-keeps-live-usable");

    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();

        // CREATE (a)-[:R]->(b) WITH a DELETE a — relationship is
        // created, then DELETE a fails because a still has
        // relationships. The error surfaces; the WAL never sees a
        // commit record for this transaction.
        let err = db
            .execute("CREATE (a)-[:R]->(b) WITH a DELETE a", rows())
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("relationship") || msg.contains("DETACH"),
            "expected the constraint failure to surface, got {err}"
        );

        assert_eq!(
            db.node_count(),
            0,
            "failed auto-commit write must not publish partially-created nodes"
        );
        assert_eq!(
            db.relationship_count(),
            0,
            "failed auto-commit write must not publish partially-created relationships"
        );

        // The handle is still usable — no poisoning. Reads work and
        // a subsequent successful write commits cleanly.
        let ok = db.execute("RETURN 1 AS ok", rows()).unwrap();
        let json = serde_json::to_value(&ok).unwrap();
        assert_eq!(json["rows"][0]["ok"], 1);

        db.execute("CREATE (:T)", rows()).unwrap();
    }

    let recovered = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(
        recovered.node_count(),
        1,
        "recovery should observe only the committed CREATE (:T), not the aborted CREATE-WITH-DELETE"
    );
    assert_eq!(
        recovered.relationship_count(),
        0,
        "recovery should not reproduce the relationship from the aborted transaction"
    );
}

#[test]
fn replay_preserves_ids_after_aborted_create_gap() {
    let dir = TmpDir::new("id-gap");

    {
        let (wal, replay) = Wal::open(
            dir.path(),
            SyncMode::GroupSync {
                interval_ms: 60_000,
            },
            8 * 1024 * 1024,
            Lsn::ZERO,
        )
        .unwrap();
        assert!(replay.is_empty());

        let aborted = wal.begin().unwrap();
        wal.append(
            aborted,
            &MutationEvent::CreateNode {
                id: 0,
                labels: vec!["Discarded".into()],
                properties: Properties::new(),
            },
        )
        .unwrap();
        wal.abort(aborted).unwrap();
        wal.flush().unwrap();

        let create = wal.begin().unwrap();
        wal.append(
            create,
            &MutationEvent::CreateNode {
                id: 1,
                labels: vec!["Kept".into()],
                properties: Properties::new(),
            },
        )
        .unwrap();
        wal.commit(create).unwrap();
        wal.flush().unwrap();

        let set_name = wal.begin().unwrap();
        wal.append(
            set_name,
            &MutationEvent::SetNodeProperty {
                node_id: 1,
                key: "name".into(),
                value: PropertyValue::String("survivor".into()),
            },
        )
        .unwrap();
        wal.commit(set_name).unwrap();
        wal.flush().unwrap();
    }

    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1);

    let result = db
        .execute(
            "MATCH (n:Kept {name: 'survivor'}) RETURN n.name AS name",
            rows(),
        )
        .unwrap();
    let json = serde_json::to_value(&result).unwrap();
    let row_array = json["rows"].as_array().expect("rows array");
    assert_eq!(row_array.len(), 1);
    assert_eq!(row_array[0]["name"], serde_json::json!("survivor"));
}

/// A node event whose WAL record is about 64 KiB.
fn big_node(id: u64) -> MutationEvent {
    let mut properties = Properties::new();
    properties.insert("blob".into(), PropertyValue::String("x".repeat(64 * 1024)));
    MutationEvent::CreateNode {
        id,
        labels: vec!["Big".into()],
        properties,
    }
}

#[test]
fn replay_withdraws_a_large_transaction_it_applied_in_parts_without_a_commit() {
    let dir = TmpDir::new("big-withdrawn");
    // Enough 64 KiB records to pass what replay buffers of a transaction.
    let big = (2 * lora_wal::PENDING_BUDGET_BYTES / (64 * 1024)) as u64;
    {
        let (wal, _) = Wal::open(
            dir.path(),
            SyncMode::GroupSync {
                interval_ms: 60_000,
            },
            8 * 1024 * 1024,
            Lsn::ZERO,
        )
        .unwrap();
        let mut name = Properties::new();
        name.insert("name".into(), PropertyValue::String("before".into()));
        wal.commit_tx(vec![MutationEvent::CreateNode {
            id: 0,
            labels: vec!["Kept".into()],
            properties: name,
        }])
        .unwrap();

        // Replay applies this one in parts before it knows it never
        // commits: the open must put the graph back, the property set on
        // the committed node included.
        let lost = wal.begin().unwrap();
        wal.append(
            lost,
            &MutationEvent::SetNodeProperty {
                node_id: 0,
                key: "name".into(),
                value: PropertyValue::String("lost".into()),
            },
        )
        .unwrap();
        for id in 1..=big {
            wal.append(lost, &big_node(id)).unwrap();
        }
        wal.abort(lost).unwrap();

        // And this one in parts too, then commits.
        let kept: Vec<_> = (big + 1..=2 * big).map(big_node).collect();
        wal.commit_tx(kept).unwrap();

        // The last one never commits, as a crash mid-append leaves it.
        let torn = wal.begin().unwrap();
        for id in 2 * big + 1..=3 * big {
            wal.append(torn, &big_node(id)).unwrap();
        }
        wal.flush().unwrap();
    }

    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1 + big as usize);
    let names = json_rows(&db, "MATCH (n:Kept) RETURN n.name AS name");
    assert_eq!(names, vec![serde_json::json!({"name": "before"})]);
    let range = json_rows(
        &db,
        "MATCH (n:Big) RETURN min(id(n)) AS first, max(id(n)) AS last",
    );
    assert_eq!(
        range,
        vec![serde_json::json!({"first": big + 1, "last": 2 * big})]
    );
}

#[test]
fn replay_rejects_relationship_with_missing_endpoint() {
    let dir = TmpDir::new("missing-endpoint");

    {
        let (wal, replay) = Wal::open(
            dir.path(),
            SyncMode::GroupSync {
                interval_ms: 60_000,
            },
            8 * 1024 * 1024,
            Lsn::ZERO,
        )
        .unwrap();
        assert!(replay.is_empty());

        let tx = wal.begin().unwrap();
        wal.append(
            tx,
            &MutationEvent::CreateRelationship {
                id: 0,
                src: 10,
                dst: 11,
                rel_type: "BROKEN".into(),
                properties: Properties::new(),
            },
        )
        .unwrap();
        wal.commit(tx).unwrap();
        wal.flush().unwrap();
    }

    let err = match Database::open_with_wal(enabled(dir.path())) {
        Ok(_) => panic!("recovery should reject the malformed relationship"),
        Err(err) => err,
    };
    assert_eq!(err.code(), lora_database::LoraErrorCode::WalCorruption);
    assert!(
        err.message().contains("WAL replay failed at event 0")
            && err.message().contains("missing source node 10"),
        "unexpected recovery error: {}",
        err.message()
    );
}

#[test]
fn checkpoint_truncates_segments_and_recovery_uses_snapshot() {
    let wal_dir = TmpDir::new("ckpt-wal");
    let snap_dir = TmpDir::new("ckpt-snap");
    let snap_path = snap_dir.path().join("snapshot.bin");

    let db = Database::open_with_wal(enabled(wal_dir.path())).unwrap();
    for i in 0..10 {
        db.execute(&format!("CREATE (:N {{i: {}}})", i), rows())
            .unwrap();
    }

    let meta = db.checkpoint_to(&snap_path).unwrap();
    assert_eq!(meta.node_count, 10);
    assert!(
        meta.wal_lsn.is_some(),
        "checkpoint must stamp a wal_lsn into the snapshot header"
    );

    // Add a couple more mutations after the checkpoint.
    db.execute("CREATE (:N {i: 100})", rows()).unwrap();
    db.execute("CREATE (:N {i: 101})", rows()).unwrap();
    drop(db);

    // Recover from snapshot + WAL. The snapshot covers events
    // 0..=9; the WAL contributes 100, 101.
    let recovered = Database::recover(&snap_path, enabled(wal_dir.path())).unwrap();
    assert_eq!(recovered.node_count(), 12);
}

#[test]
fn group_mode_checkpoint_uses_fsynced_fence() {
    let wal_dir = TmpDir::new("group-ckpt-wal");
    let snap_dir = TmpDir::new("group-ckpt-snap");
    let snap_path = snap_dir.path().join("snapshot.bin");

    {
        let db = Database::open_with_wal(group_enabled(wal_dir.path())).unwrap();
        db.execute("CREATE (:N {i: 1})", rows()).unwrap();
        let meta = db.checkpoint_to(&snap_path).unwrap();
        assert!(
            meta.wal_lsn.unwrap_or_default() > 0,
            "checkpoint should stamp a non-zero WAL fence"
        );
    }

    let recovered = Database::recover(&snap_path, group_enabled(wal_dir.path())).unwrap();
    assert_eq!(recovered.node_count(), 1);
}

#[test]
fn recover_with_missing_snapshot_falls_back_to_wal_only() {
    let wal_dir = TmpDir::new("missing-snap-wal");
    let snap_dir = TmpDir::new("missing-snap-snap");
    let absent = snap_dir.path().join("does-not-exist.bin");

    {
        let db = Database::open_with_wal(enabled(wal_dir.path())).unwrap();
        db.execute("CREATE (:Z {v: 1})", rows()).unwrap();
        db.execute("CREATE (:Z {v: 2})", rows()).unwrap();
    }

    let db = Database::recover(&absent, enabled(wal_dir.path())).unwrap();
    assert_eq!(db.node_count(), 2);
}

#[test]
fn recover_with_disabled_wal_only_loads_snapshot() {
    let snap_dir = TmpDir::new("disabled-recover");
    let snap_path = snap_dir.path().join("seed.bin");

    {
        let db = Database::in_memory();
        db.execute("CREATE (:Seed {x: 1})", rows()).unwrap();
        db.execute("CREATE (:Seed {x: 2})", rows()).unwrap();
        db.save_snapshot_to(&snap_path).unwrap();
    }

    let db = Database::recover(&snap_path, WalConfig::Disabled).unwrap();
    assert_eq!(db.node_count(), 2);
    assert!(db.wal().is_none());
}

fn json_rows(db: &Database<lora_store::InMemoryGraph>, query: &str) -> Vec<serde_json::Value> {
    let result = db.execute(query, rows()).unwrap();
    let json = serde_json::to_value(&result).unwrap();
    json["rows"].as_array().expect("rows array").clone()
}

#[test]
fn save_snapshot_to_on_a_wal_database_is_fenced_for_recover() {
    let wal_dir = TmpDir::new("fenced-save-wal");
    let snap_dir = TmpDir::new("fenced-save-snap");
    let snap_path = snap_dir.path().join("snapshot.bin");
    let bytes_path = snap_dir.path().join("snapshot-bytes.bin");

    {
        let db = Database::open_with_wal(enabled(wal_dir.path())).unwrap();
        db.execute(
            "CREATE CONSTRAINT u FOR (x:U) REQUIRE x.k IS UNIQUE",
            rows(),
        )
        .unwrap();
        db.execute("CREATE (:U {k: 1, n: 0})", rows()).unwrap();
        db.execute("MATCH (u:U {k: 1}) SET u.n = u.n + 1", rows())
            .unwrap();

        let meta = db.save_snapshot_to(&snap_path).unwrap();
        assert!(
            meta.wal_lsn.unwrap_or_default() > 0,
            "a snapshot of a WAL database carries the WAL fence"
        );
        std::fs::write(&bytes_path, db.save_snapshot_to_bytes().unwrap()).unwrap();

        // Writes after the save: replaying the ones before it again
        // would fail on the constraint or count the SET twice.
        db.execute("MATCH (u:U {k: 1}) SET u.n = u.n + 1", rows())
            .unwrap();
        db.execute("CREATE (:U {k: 2, n: 0})", rows()).unwrap();
    }

    for path in [&snap_path, &bytes_path] {
        let recovered = Database::recover(path, enabled(wal_dir.path())).unwrap();
        assert_eq!(
            json_rows(
                &recovered,
                "MATCH (u:U) RETURN u.k AS k, u.n AS n ORDER BY k"
            ),
            vec![
                serde_json::json!({"k": 1, "n": 2}),
                serde_json::json!({"k": 2, "n": 0}),
            ],
            "recovering from {} replays only the writes after the save",
            path.display()
        );
    }
}

#[test]
fn save_snapshot_to_without_a_wal_is_unfenced() {
    let snap_dir = TmpDir::new("unfenced-save");
    let snap_path = snap_dir.path().join("seed.bin");
    let db = Database::in_memory();
    db.execute("CREATE (:Seed)", rows()).unwrap();
    let meta = db.save_snapshot_to(&snap_path).unwrap();
    assert_eq!(meta.wal_lsn, None);
}

#[test]
fn recover_seeds_a_fresh_wal_from_an_unfenced_snapshot() {
    // The `lora-server --restore-from seed.bin --wal-dir` flow: a seed
    // saved without a WAL, recovered over an empty WAL directory, then
    // recovered again over the WAL the first run wrote.
    let wal_dir = TmpDir::new("seed-flow-wal");
    let snap_dir = TmpDir::new("seed-flow-snap");
    let seed = snap_dir.path().join("seed.bin");
    {
        let db = Database::in_memory();
        db.execute("CREATE (:Seed {x: 1})", rows()).unwrap();
        db.execute("CREATE (:Seed {x: 2})", rows()).unwrap();
        db.save_snapshot_to(&seed).unwrap();
    }
    {
        let db = Database::recover(&seed, enabled(wal_dir.path())).unwrap();
        assert_eq!(db.node_count(), 2);
        db.execute("CREATE (:Seed {x: 3})", rows()).unwrap();
    }
    let db = Database::recover(&seed, enabled(wal_dir.path())).unwrap();
    assert_eq!(
        json_rows(&db, "MATCH (s:Seed) RETURN s.x AS x ORDER BY x"),
        vec![
            serde_json::json!({"x": 1}),
            serde_json::json!({"x": 2}),
            serde_json::json!({"x": 3}),
        ]
    );
}

#[test]
fn truncate_corrupt_tail_opens_a_corrupt_wal_at_its_last_good_record() {
    let wal_dir = TmpDir::new("cut-corrupt-db");
    {
        let db = Database::open_with_wal(enabled(wal_dir.path())).unwrap();
        for i in 0..50 {
            db.execute(&format!("CREATE (:C {{i: {i}}})"), rows())
                .unwrap();
        }
    }
    let segment = std::fs::read_dir(wal_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "wal"))
        .max()
        .unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x10;
    std::fs::write(&segment, &bytes).unwrap();

    let err = match Database::open_with_wal(enabled(wal_dir.path())) {
        Ok(_) => panic!("a corrupt WAL must not open by default"),
        Err(err) => err,
    };
    assert_eq!(err.code(), lora_database::LoraErrorCode::WalCorruption);

    let mut forced = enabled(wal_dir.path());
    if let WalConfig::Enabled {
        truncate_corrupt_tail,
        ..
    } = &mut forced
    {
        *truncate_corrupt_tail = true;
    }
    let kept = {
        let db = Database::open_with_wal(forced).unwrap();
        let kept = db.node_count();
        assert!(kept > 0 && kept < 50, "kept {kept} of 50 nodes");
        let cut = db.wal().unwrap().wal().corrupt_cut().cloned().unwrap();
        assert!(cut.kept_tail.unwrap().exists());
        db.execute("CREATE (:C {i: 1000})", rows()).unwrap();
        kept
    };

    let db = Database::open_with_wal(enabled(wal_dir.path())).unwrap();
    assert_eq!(db.node_count(), kept + 1);
    assert_eq!(
        json_rows(&db, "MATCH (c:C) RETURN max(c.i) AS top"),
        vec![serde_json::json!({"top": 1000})]
    );
}

#[test]
fn clear_brackets_through_wal() {
    // `Database::clear` must not poison the recorder by firing a
    // `Clear` event with no active transaction.
    let dir = TmpDir::new("clear");

    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        db.execute("CREATE (:A {v: 1})", rows()).unwrap();
        db.execute("CREATE (:A {v: 2})", rows()).unwrap();
        db.clear();
        assert_eq!(db.node_count(), 0);
        // Subsequent query must succeed — the recorder is not
        // poisoned.
        db.execute("CREATE (:B {v: 3})", rows()).unwrap();
    }

    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1);
}

#[test]
fn checkpoint_requires_wal() {
    let snap_dir = TmpDir::new("no-wal-ckpt");
    let snap_path = snap_dir.path().join("snap.bin");

    let db = Database::in_memory();
    let err = db.checkpoint_to(&snap_path).unwrap_err();
    assert!(err.to_string().contains("WAL"));
}

#[test]
fn catalog_survives_crash_and_recovers_via_wal() {
    let dir = TmpDir::new("catalog-wal");
    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        db.execute(
            "CREATE INDEX node_idx FOR (n:Person) ON (n.surname)",
            rows(),
        )
        .unwrap();
        db.execute(
            "CREATE TEXT INDEX text_idx FOR (n:Person) ON (n.bio)",
            rows(),
        )
        .unwrap();
        db.execute(
            "CREATE LOOKUP INDEX label_lookup FOR (n) ON EACH node.labels(n)",
            rows(),
        )
        .unwrap();
        db.execute("DROP INDEX label_lookup", rows()).unwrap();
        db.sync().unwrap();
    }

    // Re-open: WAL replay must restore the surviving catalog entries.
    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    let result = db.execute("SHOW INDEXES", rows()).unwrap();
    let json = serde_json::to_value(&result).unwrap();
    let names: Vec<String> = json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names.iter().filter(|n| *n == "node_idx").count(),
        1,
        "node_idx should survive WAL replay"
    );
    assert_eq!(
        names.iter().filter(|n| *n == "text_idx").count(),
        1,
        "text_idx should survive WAL replay"
    );
    assert!(
        !names.iter().any(|n| n == "label_lookup"),
        "label_lookup should have been removed by the DROP replay"
    );
}

/// Snapshot bytes of a database holding `n` `:Restored` nodes.
fn restored_snapshot(n: usize) -> Vec<u8> {
    let source = Database::in_memory();
    for i in 0..n {
        source
            .execute(&format!("CREATE (:Restored {{i: {i}}})"), rows())
            .unwrap();
    }
    source.save_snapshot_to_bytes().unwrap()
}

#[test]
fn snapshot_restore_on_a_managed_wal_database_survives_restart() {
    let dir = TmpDir::new("restore-managed");
    let wal_dir = dir.path().join("wal");
    let snapshot_dir = dir.path().join("snapshots");
    let open = || {
        Database::open_with_wal_snapshots(
            enabled(&wal_dir),
            lora_database::SnapshotConfig::enabled(&snapshot_dir),
        )
        .unwrap()
    };
    {
        let db = open();
        for _ in 0..3 {
            db.execute("CREATE (:Old)", rows()).unwrap();
        }
        db.load_snapshot_from_bytes(&restored_snapshot(5)).unwrap();
        db.execute("CREATE (:New)", rows()).unwrap();
        assert_eq!(db.node_count(), 6);
    }
    let db = open();
    assert_eq!(db.node_count(), 6);
    assert_eq!(db.graph_node_ids_by_label("Old").len(), 0);
    assert_eq!(db.graph_node_ids_by_label("New").len(), 1);
    // Ids continue past the restored graph after recovery too.
    db.execute("CREATE (:Later)", rows()).unwrap();
    assert_eq!(db.node_count(), 7);
}

#[test]
fn snapshot_restore_on_a_named_database_survives_restart() {
    let dir = TmpDir::new("restore-named");
    let open = || {
        Database::open_named(
            "app",
            DatabaseOpenOptions::default().with_database_dir(dir.path()),
        )
        .unwrap()
    };
    {
        let db = open();
        for _ in 0..3 {
            db.execute("CREATE (:Old)", rows()).unwrap();
        }
        db.load_snapshot_from_bytes(&restored_snapshot(5)).unwrap();
        db.execute("CREATE (:New)", rows()).unwrap();
        assert_eq!(db.node_count(), 6);
    }
    let db = open();
    assert_eq!(db.node_count(), 6);
    assert_eq!(db.graph_node_ids_by_label("Old").len(), 0);
}

#[test]
fn snapshot_restore_on_a_wal_database_without_snapshot_dir_is_refused() {
    let dir = TmpDir::new("restore-plain-wal");
    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    db.execute("CREATE (:Old)", rows()).unwrap();
    let err = db
        .load_snapshot_from_bytes(&restored_snapshot(5))
        .unwrap_err();
    assert_eq!(err.code(), lora_database::LoraErrorCode::Config);
    assert_eq!(db.node_count(), 1);
    db.execute("CREATE (:Old)", rows()).unwrap();
    drop(db);
    assert_eq!(
        Database::open_with_wal(enabled(dir.path()))
            .unwrap()
            .node_count(),
        2
    );
}

#[test]
fn with_store_mut_writes_through_the_wal() {
    let dir = TmpDir::new("with-store-mut");
    {
        let db = Database::open_with_wal(enabled(dir.path())).unwrap();
        let id = db
            .with_store_mut(|graph| {
                use lora_store::GraphStorageMut;
                graph
                    .create_node(vec!["Admin".into()], Properties::new())
                    .id
            })
            .unwrap();
        assert_eq!(id, 0);
        db.execute("CREATE (:Query)", rows()).unwrap();
    }
    let db = Database::open_with_wal(enabled(dir.path())).unwrap();
    assert_eq!(db.node_count(), 2);
    assert_eq!(db.graph_node_ids_by_label("Admin").len(), 1);
}

/// A named database whose snapshot is in the column-major format (2) an
/// older release wrote is rewritten framed on open, so the next open
/// reads it on every core; `compact_on_open_wal_bytes = u64::MAX` keeps
/// it as it is.
#[test]
fn named_database_rewrites_a_column_major_snapshot_on_open() {
    use lora_database::DEFAULT_COMPACT_ON_OPEN_WAL_BYTES;
    use lora_snapshot::{
        read_graph_snapshot, read_snapshot_info, write_snapshot, Compression, SnapshotOptions,
    };

    let dir = TmpDir::new("named-format-2-upgrade");
    let sidecar = dir.path().join("app.loradb.wal");
    let saved = dir.path().join("saved-sidecar");
    let snapshot = sidecar.join("snapshot.lsnap");
    let version = || {
        read_snapshot_info(std::fs::File::open(&snapshot).unwrap())
            .unwrap()
            .format_version
    };
    let open = |compact_on_open_wal_bytes| {
        Database::open_named(
            "app",
            DatabaseOpenOptions {
                compact_on_open_wal_bytes,
                ..DatabaseOpenOptions::default().with_database_dir(dir.path())
            },
        )
        .unwrap()
    };
    // Put back the sidecar as it was while the database was open, its
    // snapshot rewritten in format 2.
    let restore_format_2 = || {
        let _ = std::fs::remove_dir_all(&sidecar);
        copy_dir_all(&saved, &sidecar);
        let (graph, info) =
            read_graph_snapshot(std::fs::File::open(&snapshot).unwrap(), None).unwrap();
        let options = SnapshotOptions {
            compression: Compression::Gzip { level: 1 },
            encryption: None,
        };
        let file = std::fs::File::create(&snapshot).unwrap();
        write_snapshot(file, &graph.snapshot_payload(), info.wal_lsn, &options).unwrap();
        assert_eq!(version(), 2);
    };

    {
        let db = open(DEFAULT_COMPACT_ON_OPEN_WAL_BYTES);
        db.execute("UNWIND list.range(1, 50) AS i CREATE (:N {id: i})", rows())
            .unwrap();
        db.sync().unwrap();
        copy_dir_all(&sidecar, &saved);
    }

    restore_format_2();
    {
        let db = open(u64::MAX);
        assert_eq!(version(), 2, "rewritten although open compaction is off");
        assert_eq!(db.node_count(), 50);
    }

    restore_format_2();
    {
        let db = open(DEFAULT_COMPACT_ON_OPEN_WAL_BYTES);
        assert_eq!(version(), 3);
        assert_eq!(db.node_count(), 50);
    }
    assert_eq!(open(DEFAULT_COMPACT_ON_OPEN_WAL_BYTES).node_count(), 50);
}
