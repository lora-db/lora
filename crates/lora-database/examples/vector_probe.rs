//! Wall-clock probe for opening a named database with an HNSW index.
//!
//! Run with:
//!
//! ```text
//! cargo run --release -p lora-database --example vector_probe -- <dir> build <vectors> <dimensions>
//! cargo run --release -p lora-database --example vector_probe -- <dir> [<runs>]
//! ```
//!
//! `build` writes `<dir>/vec.loradb`: `:Doc` nodes with random vectors and
//! a cosine HNSW index over them, then times one `sync()`. Without it, the
//! probe opens that database `<runs>` times (default 3), timing each open
//! and one search.

use std::path::{Path, PathBuf};
use std::time::Instant;

use lora_database::{Database, DatabaseOpenOptions, InMemoryGraph};

/// Nodes per `CREATE` statement.
const BATCH: usize = 500;

fn open(dir: &Path) -> Database<InMemoryGraph> {
    Database::open_named("vec", DatabaseOpenOptions::default().with_database_dir(dir)).unwrap()
}

/// A vector literal of `dimensions` pseudo-random coordinates.
fn vector(state: &mut u64, dimensions: usize) -> String {
    let coordinates: Vec<String> = (0..dimensions)
        .map(|_| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            format!("{:.4}", (*state % 20_000) as f64 / 10_000.0 - 1.0)
        })
        .collect();
    format!("vector([{}], {dimensions}, FLOAT32)", coordinates.join(","))
}

fn build(dir: &Path, vectors: usize, dimensions: usize) {
    let db = open(dir);
    let mut state = 88_172_645_463_325_252;
    for start in (0..vectors).step_by(BATCH) {
        let nodes: Vec<String> = (start..(start + BATCH).min(vectors))
            .map(|id| {
                let vector = vector(&mut state, dimensions);
                format!("(:Doc {{id: {id}, e: {vector}}})")
            })
            .collect();
        db.execute_rows(&format!("CREATE {}", nodes.join(",")))
            .unwrap();
    }
    let started = Instant::now();
    db.execute_rows(&format!(
        "CREATE VECTOR INDEX emb FOR (d:Doc) ON (d.e) OPTIONS {{indexConfig: \
         {{`vector.dimensions`: {dimensions}, `vector.similarity_function`: 'cosine', \
         `vector.indexProvider`: 'hnsw'}}}}"
    ))
    .unwrap();
    println!("create index {:>6.2} s", started.elapsed().as_secs_f64());
    let started = Instant::now();
    db.sync().unwrap();
    println!("sync         {:>6.2} s", started.elapsed().as_secs_f64());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(&args[1]);
    if args.get(2).map(String::as_str) == Some("build") {
        let vectors = args[3].parse().expect("vector count");
        let dimensions = args[4].parse().expect("dimensions");
        return build(&dir, vectors, dimensions);
    }
    let runs: usize = args.get(2).map_or(3, |n| n.parse().expect("run count"));
    let size = std::fs::metadata(dir.join("vec.loradb")).unwrap().len();
    println!("container    {:>6.1} MB", size as f64 / 1e6);
    for run in 1..=runs {
        let started = Instant::now();
        let db = open(&dir);
        let opened = started.elapsed();
        let started = Instant::now();
        let found = db
            .execute_rows(
                "MATCH (d:Doc {id: 7}) CALL db.index.vector.queryNodes('emb', 10, d.e) \
                 YIELD node RETURN count(node) AS found",
            )
            .unwrap();
        println!(
            "run {run}: open {:>6.2} s   first search {:>6.1} ms   {found:?}",
            opened.as_secs_f64(),
            started.elapsed().as_secs_f64() * 1e3,
        );
    }
}
