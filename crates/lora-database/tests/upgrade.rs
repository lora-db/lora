//! Databases written by published older releases open with everything in
//! them. `fixtures/upgrade/generate.mjs` made the files with the npm
//! package of each release.

use std::path::{Path, PathBuf};

use lora_database::{Database, DatabaseOpenOptions, InMemoryGraph, LoraErrorCode};
use lora_store::set_background_index_min_records;

/// Releases that differ in what they write: 0.10.1 the oldest container
/// covered, 0.20.2 vectors and an HNSW index, 0.33.1 the last before framed
/// snapshots, 0.36.3 the last with HNSW links in the catalog. The flag
/// tells whether the release could store the points and dates.
const RELEASES: &[(&str, bool)] = &[
    ("0.10.1", false),
    ("0.20.2", true),
    ("0.33.1", true),
    ("0.36.3", true),
];

struct TmpDir(PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn open(dir: &Path) -> Database<InMemoryGraph> {
    let options = DatabaseOpenOptions::default().with_database_dir(dir);
    Database::open_named("app", options).unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
}

/// The `v` column of `query`, as JSON.
fn values(db: &Database<InMemoryGraph>, query: &str) -> String {
    let rows = db
        .execute_rows(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let values: Vec<_> = rows
        .iter()
        .map(|row| row.iter_named().next().map(|(_, _, value)| value.clone()))
        .collect();
    serde_json::to_string(&values).unwrap()
}

/// What `generate.mjs` wrote: 60 documents in a chain, and in a killed
/// database the writes that were only in the log.
fn check(db: &Database<InMemoryGraph>, name: &str, killed: bool, points: bool) {
    let nearest = "YIELD node, score RETURN node.key AS v ORDER BY score DESC";
    let by_vector = |index: &str| {
        format!("CALL db.index.vector.queryNodes('{index}', 1, vector([20.2, 1.0, 2.0], 3, FLOAT32)) {nearest}")
    };
    let mut expected = vec![
        (
            "MATCH (d:Doc) RETURN count(d) AS v".into(),
            if killed { "[69]" } else { "[60]" },
        ),
        (
            "MATCH ()-[l:LINK]->() RETURN count(l) AS v".into(),
            if killed { "[66]" } else { "[59]" },
        ),
        (
            "MATCH (d:Doc {key: 'doc:7'}) RETURN [d.rank, d.half, d.even, d.tags] AS v".into(),
            r#"[[7,3.5,false,["a","common word7"]]]"#,
        ),
        (
            "MATCH (d:Doc) WHERE d.rank >= 57 AND d.rank <= 101 RETURN d.key AS v ORDER BY d.rank"
                .into(),
            if killed {
                r#"["doc:57","doc:58","doc:59","doc:100","doc:101"]"#
            } else {
                r#"["doc:57","doc:58","doc:59"]"#
            },
        ),
        (
            "MATCH (d:Doc) WHERE d.title CONTAINS 'tle 4' RETURN count(d) AS v".into(),
            "[11]",
        ),
        (
            "CALL db.index.fulltext.queryNodes('doc_words', 'word5') YIELD node, score \
             RETURN count(node) AS v"
                .into(),
            // One more (105), and one moved away (5).
            "[6]",
        ),
        (
            "MATCH ()-[l:LINK]->() WHERE l.weight > 56 RETURN count(l) AS v".into(),
            if killed { "[11]" } else { "[2]" },
        ),
        (
            "MATCH (d:Doc {title: 'Moved'}) RETURN d.rank AS v".into(),
            if killed { "[500]" } else { "[]" },
        ),
        (by_vector("doc_flat"), r#"["doc:20"]"#),
        (by_vector("doc_emb"), r#"["doc:20"]"#),
    ];
    if points {
        expected.extend([
            (
                "MATCH (d:Doc) WHERE point.distance(d.place, point({x: 30, y: 1})) < 1.5 \
                 RETURN d.key AS v ORDER BY v"
                    .into(),
                r#"["doc:29","doc:30","doc:31"]"#,
            ),
            (
                "MATCH (d:Doc) WHERE d.day = date('2024-01-05') RETURN count(d) AS v".into(),
                if killed { "[69]" } else { "[60]" },
            ),
        ]);
    }
    for (query, expected) in expected {
        assert_eq!(values(db, &query), expected, "{name}: {query}");
    }
    let catalog = db.with_store(|g| {
        use lora_store::GraphStorage;
        (g.list_indexes().len(), g.list_constraints().len())
    });
    assert_eq!(catalog, (8, 1), "{name}: indexes and constraints");
    let repeat = db.execute_rows("CREATE (:Doc {key: 'doc:7'})").unwrap_err();
    assert_eq!(repeat.code(), LoraErrorCode::UniqueConstraint, "{name}");
}

#[test]
fn databases_of_older_releases_open_complete() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upgrade");
    // Indexes built before the open returns, then behind it.
    for min_records in [usize::MAX, 0] {
        set_background_index_min_records(min_records);
        for (release, points) in RELEASES {
            for killed in [false, true] {
                let name = format!("{release}-{}", if killed { "killed" } else { "saved" });
                let tmp = TmpDir(std::env::temp_dir().join(format!(
                    "lora-upgrade-{}-{name}-{}",
                    std::process::id(),
                    min_records == 0
                )));
                copy_dir(&fixtures.join(&name), &tmp.0);

                let db = open(&tmp.0);
                check(&db, &name, killed, *points);
                // And again once this release has written the file.
                db.execute_rows("CREATE (:Upgraded)").unwrap();
                db.sync().unwrap();
                drop(db);
                let db = open(&tmp.0);
                check(&db, &name, killed, *points);
                assert_eq!(
                    values(&db, "MATCH (u:Upgraded) RETURN count(u) AS v"),
                    "[1]"
                );
            }
        }
    }
}
