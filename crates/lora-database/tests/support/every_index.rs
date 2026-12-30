//! Data under one index of every kind, and a query that reads each.

use lora_database::{Database, InMemoryGraph};

fn run(db: &Database<InMemoryGraph>, query: &str) {
    db.execute_rows(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
}

/// One index of every kind and a constraint of each, on nodes and
/// relationships.
pub const EVERY_KIND: &[&str] = &[
    "CREATE RANGE INDEX doc_rank FOR (d:Doc) ON (d.rank)",
    "CREATE RANGE INDEX doc_mixed FOR (d:Doc) ON (d.mixed)",
    "CREATE RANGE INDEX doc_group_rank FOR (d:Doc) ON (d.group, d.rank)",
    "CREATE TEXT INDEX doc_title FOR (d:Doc) ON (d.title)",
    "CREATE POINT INDEX doc_place FOR (d:Doc) ON (d.place)",
    "CREATE FULLTEXT INDEX doc_words FOR (d:Doc) ON EACH [d.title, d.body]",
    "CREATE VECTOR INDEX doc_flat FOR (d:Doc) ON (d.flat) OPTIONS {indexConfig: \
     {`vector.dimensions`: 3, `vector.similarity_function`: 'euclidean'}}",
    "CREATE VECTOR INDEX doc_emb FOR (d:Doc) ON (d.emb) OPTIONS {indexConfig: \
     {`vector.dimensions`: 3, `vector.similarity_function`: 'cosine', \
      `vector.indexProvider`: 'hnsw'}}",
    "CREATE RANGE INDEX link_weight FOR ()-[l:LINK]-() ON (l.weight)",
    "CREATE FULLTEXT INDEX link_note FOR ()-[l:LINK]-() ON EACH [l.note]",
    "CREATE CONSTRAINT doc_key FOR (d:Doc) REQUIRE d.key IS UNIQUE",
    "CREATE CONSTRAINT doc_rank_exists FOR (d:Doc) REQUIRE d.rank IS NOT NULL",
];

pub const EVERY_KIND_QUERIES: &[&str] = &[
    "MATCH (d:Doc {key: 'doc:77'}) RETURN d.rank AS v",
    "MATCH (d:Doc) WHERE d.rank >= 40 AND d.rank < 43 RETURN d.key AS v ORDER BY v",
    "MATCH (d:Doc) WHERE d.mixed > 'm1' RETURN d.key AS v ORDER BY d.mixed, v LIMIT 50",
    "MATCH (d:Doc) WHERE d.mixed > 100 RETURN d.key AS v ORDER BY d.mixed, v LIMIT 50",
    "MATCH (d:Doc) WHERE d.group = 3 AND d.rank > 50 RETURN d.key AS v ORDER BY d.rank, v",
    "MATCH (d:Doc) WHERE d.title CONTAINS 'tle 12' RETURN d.key AS v ORDER BY v",
    "MATCH (d:Doc) WHERE point.distance(d.place, point({x: 5, y: 5})) < 2 \
     RETURN d.key AS v ORDER BY v",
    "CALL db.index.fulltext.queryNodes('doc_words', 'word7 common') YIELD node, score \
     RETURN node.key AS v, score ORDER BY score DESC, v LIMIT 40",
    "CALL db.index.vector.queryNodes('doc_flat', 10, vector([3.0, 1.0, 2.0], 3, FLOAT32)) \
     YIELD node, score RETURN node.key AS v, score",
    "CALL db.index.vector.queryNodes('doc_emb', 10, vector([3.0, 1.0, 2.0], 3, FLOAT32)) \
     YIELD node, score RETURN node.key AS v, score",
    "MATCH ()-[l:LINK]->() WHERE l.weight > 95 RETURN count(l) AS v",
    "CALL db.index.fulltext.queryRelationships('link_note', 'note3') \
     YIELD relationship, score RETURN relationship.weight AS v, score ORDER BY v, score LIMIT 20",
];

pub fn seed_docs(db: &Database<InMemoryGraph>, from: u32, to: u32) {
    run(
        db,
        &format!(
            "UNWIND range({from}, {}) AS i CREATE (:Doc {{key: 'doc:' + toString(i), \
             rank: i % 97, group: i % 7, \
             mixed: CASE WHEN i % 3 = 0 THEN i ELSE 'm' + toString(i) END, \
             title: 'Title ' + toString(i), body: 'common word' + toString(i % 50), \
             place: point({{x: i % 11, y: i % 13}}), \
             flat: vector([toFloat(i % 17), toFloat(i % 19), toFloat(i)], 3, FLOAT32), \
             emb: vector([toFloat(i % 23 + 1), toFloat(i % 29), toFloat(i % 31)], 3, FLOAT32)}})",
            to - 1
        ),
    );
    run(
        db,
        &format!(
            "UNWIND range({from}, {}) AS i MATCH (a:Doc {{key: 'doc:' + toString(i)}}), \
             (b:Doc {{key: 'doc:' + toString(i + 1)}}) \
             CREATE (a)-[:LINK {{weight: i % 101, note: 'note' + toString(i % 9)}}]->(b)",
            to - 2
        ),
    );
}

/// Writes that move entities in, out of and within every index.
pub fn change_docs(db: &Database<InMemoryGraph>, round: u32) {
    let from = 100_000 * round;
    seed_docs(db, from, from + 60);
    for query in [
        format!("MATCH (d:Doc {{key: 'doc:{round}'}}) DETACH DELETE d"),
        "MATCH (d:Doc) WHERE d.rank = 41 SET d.rank = 42, d.title = 'Moved title 12', \
         d.body = 'word7', d.mixed = 'm2', d.place = point({x: 5, y: 6}), \
         d.emb = vector([3.0, 1.0, 2.5], 3, FLOAT32), d.flat = vector([3.0, 1.0, 2.5], 3, FLOAT32)"
            .into(),
        "MATCH (d:Doc) WHERE d.rank = 11 REMOVE d.mixed, d.title, d.place, d.emb, d.flat".into(),
        "MATCH ()-[l:LINK]->() WHERE l.weight = 96 SET l.weight = 1, l.note = 'note3'".into(),
    ] {
        run(db, &query);
    }
}
