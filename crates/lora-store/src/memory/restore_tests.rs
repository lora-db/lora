//! Restoring indexes from a snapshot: what is saved is installed as it
//! was, and what does not fit the records is built from them instead.

use std::collections::BTreeMap;

use super::vector_index::{VectorBackendSnapshot, VectorIndexSnapshot};
use super::InMemoryGraph;
use crate::{
    GraphStorage, GraphStorageMut, IndexConfigValue, IndexRequest, LoraVector, Properties,
    PropertyValue, RawCoordinate, SnapshotPayload, StoredIndexEntity, StoredIndexKind,
    StoredIndexState, VectorCoordinateType,
};

const VECTORS: usize = 120;

fn vector(seed: usize) -> LoraVector {
    let coords = (0..8)
        .map(|d| RawCoordinate::Float((((seed * 31 + d * 17) % 97) as f64 - 48.0) / 48.0))
        .collect();
    LoraVector::try_new(coords, 8, VectorCoordinateType::Float32).unwrap()
}

fn add_doc(graph: &mut InMemoryGraph, seed: usize) -> u64 {
    let mut properties = Properties::new();
    properties.insert("emb".into(), PropertyValue::Vector(vector(seed)));
    graph.create_node(vec!["Doc".into()], properties).id
}

/// Documents indexed as they arrive and one updated after, so the graph
/// differs from the one a build over the same records makes.
fn hnsw_graph(lazy: bool, quantized: bool) -> InMemoryGraph {
    let mut graph = InMemoryGraph::new();
    let mut options = BTreeMap::from([(
        "vector.indexProvider".to_string(),
        IndexConfigValue::String("hnsw".into()),
    )]);
    if lazy {
        options.insert("vector.populate.async".into(), IndexConfigValue::Bool(true));
    }
    if quantized {
        options.insert(
            "vector.hnsw.quantization".into(),
            IndexConfigValue::String("int8".into()),
        );
    }
    // A record from before the index: a lazy one lacks it until queried.
    add_doc(&mut graph, 1000);
    graph
        .create_index(
            IndexRequest {
                explicit_name: Some("emb".into()),
                kind: StoredIndexKind::Vector,
                entity: StoredIndexEntity::Node,
                label: Some("Doc".into()),
                additional_labels: Vec::new(),
                properties: vec!["emb".into()],
                options,
            },
            false,
        )
        .unwrap();
    for seed in 0..VECTORS {
        add_doc(&mut graph, seed);
    }
    graph.set_node_property(4, "emb".into(), PropertyValue::Vector(vector(2000)));
    graph
}

fn restore(payload: SnapshotPayload) -> InMemoryGraph {
    let mut graph = InMemoryGraph::new();
    graph.load_snapshot_payload(payload).unwrap();
    graph
}

fn saved(graph: &InMemoryGraph) -> VectorIndexSnapshot {
    graph.snapshot_payload().vector_indexes.remove(0)
}

fn state(graph: &InMemoryGraph) -> StoredIndexState {
    graph.index_catalog_read().get("emb").unwrap().state
}

fn found(graph: &InMemoryGraph) -> usize {
    graph.vector_search("emb", &vector(3), 1000, None).len()
}

#[test]
fn a_saved_hnsw_graph_is_installed_as_it_was() {
    for quantized in [false, true] {
        let graph = hnsw_graph(false, quantized);
        let restored = restore(graph.snapshot_payload());
        assert_eq!(saved(&restored), saved(&graph));

        let mut rebuilt = graph.snapshot_payload();
        rebuilt.vector_indexes.clear();
        let rebuilt = restore(rebuilt);
        assert_ne!(
            saved(&rebuilt),
            saved(&graph),
            "a rebuild gives another graph, so the test tells them apart"
        );
        assert_eq!(found(&rebuilt), VECTORS + 1);
    }
}

#[test]
fn a_restored_hnsw_graph_follows_later_writes() {
    let mut graph = hnsw_graph(false, false);
    let mut restored = restore(graph.snapshot_payload());
    for g in [&mut graph, &mut restored] {
        g.delete_node(5);
        add_doc(g, 500);
        g.set_node_property(9, "emb".into(), PropertyValue::Vector(vector(700)));
    }
    assert_eq!(saved(&restored), saved(&graph));
}

#[test]
fn a_queried_lazy_index_restores_online_and_is_not_filled_again() {
    let graph = hnsw_graph(true, false);
    assert_eq!(found(&graph), VECTORS + 1);
    assert_eq!(state(&graph), StoredIndexState::Online);
    let restored = restore(graph.snapshot_payload());
    assert_eq!(state(&restored), StoredIndexState::Online);
    assert_eq!(found(&restored), VECTORS + 1);
    assert_eq!(saved(&restored), saved(&graph));
}

#[test]
fn a_lazy_index_saved_before_its_first_query_is_filled_by_it() {
    let graph = hnsw_graph(true, false);
    let restored = restore(graph.snapshot_payload());
    assert_eq!(state(&restored), StoredIndexState::Populating);
    assert_eq!(found(&restored), VECTORS + 1);
    assert_eq!(state(&restored), StoredIndexState::Online);
}

#[test]
fn a_saved_graph_that_does_not_fit_is_rebuilt() {
    let graph = hnsw_graph(false, false);
    let mut plain = graph.snapshot_payload();
    plain.vector_indexes.clear();
    let rebuilt = saved(&restore(plain));

    type Damage = fn(&mut VectorIndexSnapshot);
    fn hnsw(s: &mut VectorIndexSnapshot) -> &mut super::hnsw::HnswSnapshot {
        let VectorBackendSnapshot::Hnsw(snap) = &mut s.data;
        snap
    }
    let damages: [(&str, Damage); 12] = [
        ("another label", |s| s.label = "Other".into()),
        ("another index", |s| s.name = "other".into()),
        ("other options", |s| hnsw(s).params.m = 99),
        ("a missing node", |s| {
            hnsw(s).nodes.pop();
        }),
        ("an extra node", |s| {
            let mut extra = hnsw(s).nodes[0].clone();
            extra.id = 1 << 40;
            hnsw(s).nodes.push(extra);
        }),
        ("nodes out of order", |s| hnsw(s).nodes.swap(0, 1)),
        ("a repeated node", |s| hnsw(s).nodes[1].id = 0),
        ("a link to nowhere", |s| {
            hnsw(s).nodes[3].neighbors[0][0] = u64::MAX
        }),
        ("too few layers", |s| hnsw(s).nodes[3].neighbors.clear()),
        ("a level without layers", |s| {
            hnsw(s).nodes[3].level = usize::MAX
        }),
        ("no entry point", |s| hnsw(s).entry_point = None),
        ("an entry point below the top", |s| {
            let top = hnsw(s).max_level;
            let low = hnsw(s).nodes.iter().find(|n| n.level < top).unwrap().id;
            hnsw(s).entry_point = Some(low);
        }),
    ];
    for (what, damage) in damages {
        let mut payload = graph.snapshot_payload();
        damage(&mut payload.vector_indexes[0]);
        let restored = restore(payload);
        assert_eq!(saved(&restored), rebuilt, "{what}");
        assert_eq!(found(&restored), VECTORS + 1, "{what}");
    }
}

#[test]
fn a_second_vector_index_leaves_the_first_as_it_is() {
    let mut graph = hnsw_graph(false, false);
    let before = saved(&graph);
    graph
        .create_index(
            IndexRequest {
                explicit_name: Some("other".into()),
                kind: StoredIndexKind::Vector,
                entity: StoredIndexEntity::Node,
                label: Some("Doc".into()),
                additional_labels: Vec::new(),
                properties: vec!["emb".into()],
                options: BTreeMap::new(),
            },
            true,
        )
        .unwrap();
    assert_eq!(saved(&graph), before);
}

mod constraints {
    use super::*;
    use crate::memory::{
        ConstraintDefinition, ConstraintRequest, SnapshotGraphBuilder, StoredConstraintKind,
    };

    /// `Doc` nodes holding `values` under `k`, and a node of another label
    /// that repeats the first one.
    fn docs(values: &[Option<PropertyValue>]) -> InMemoryGraph {
        let mut graph = InMemoryGraph::new();
        let labelled = values.iter().map(|v| ("Doc", v));
        let other = values.first().map(|v| ("Other", v));
        for (label, value) in labelled.chain(other) {
            let mut properties = Properties::new();
            if let Some(value) = value {
                properties.insert("k".into(), value.clone());
            }
            graph.create_node(vec![label.into()], properties);
        }
        graph
    }

    fn definition(kind: StoredConstraintKind, name: &str, key: &str) -> ConstraintDefinition {
        ConstraintDefinition {
            backing: Default::default(),
            name: name.into(),
            kind,
            entity: StoredIndexEntity::Node,
            label: "Doc".into(),
            properties: vec![key.into()],
            owned_index: None,
        }
    }

    fn string(s: &str) -> Option<PropertyValue> {
        Some(PropertyValue::String(s.into()))
    }

    #[test]
    fn a_built_index_settles_a_constraint_only_when_it_lists_every_record_once() {
        let int = |i| Some(PropertyValue::Int(i));
        let cases: Vec<(&str, Vec<Option<PropertyValue>>, bool)> = vec![
            ("unique", vec![string("a"), int(1), string("b")], true),
            ("none", vec![], true),
            ("a repeated string", vec![string("a"), string("a")], false),
            ("a repeated number", vec![int(1), int(1), int(2)], false),
            ("one without the key", vec![string("a"), None], false),
            ("a null", vec![Some(PropertyValue::Null), int(1)], false),
            (
                "a value no index holds",
                vec![Some(PropertyValue::Float(f64::NAN)), int(1)],
                false,
            ),
        ];
        for (what, values, settled) in cases {
            let graph = docs(&values);
            let key = definition(StoredConstraintKind::NodeKey, "c", "k");
            assert_eq!(
                graph.index_satisfies_constraint(&key),
                values.is_empty(),
                "{what}: no index yet"
            );
            graph.ensure_node_property_index("k");
            assert_eq!(graph.index_satisfies_constraint(&key), settled, "{what}");
            if settled {
                assert!(graph.validate_existing_data_for_constraint(&key).is_ok());
            }
            let existence = definition(StoredConstraintKind::Existence, "c", "k");
            assert!(!graph.index_satisfies_constraint(&existence) || values.is_empty());
        }
    }

    /// The error of restoring `graph`'s records under `constraints`.
    fn restore_error(graph: &InMemoryGraph, constraints: Vec<ConstraintDefinition>) -> String {
        let payload = graph.snapshot_payload();
        let mut builder =
            SnapshotGraphBuilder::new(payload.next_node_id, payload.next_rel_id).unwrap();
        for node in payload.nodes {
            builder.push_node(node).unwrap();
        }
        builder
            .finish(Vec::new(), constraints, Vec::new())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_restore_reports_the_first_constraint_the_records_violate() {
        let graph = docs(&[string("a"), string("a"), None]);
        let unique = definition(StoredConstraintKind::Unique, "one", "k");
        let exists = definition(StoredConstraintKind::Existence, "all", "k");
        let error = restore_error(&graph, vec![unique.clone(), exists.clone()]);
        assert!(
            error.contains("`one`") && error.contains("22N79"),
            "{error}"
        );
        let error = restore_error(&graph, vec![exists, unique]);
        assert!(
            error.contains("`all`") && error.contains("22N77"),
            "{error}"
        );
    }

    #[test]
    fn a_restored_key_constraint_still_refuses_a_repeat() {
        let graph = docs(&[string("a"), string("b")]);
        graph
            .register_constraint(
                ConstraintRequest {
                    name: "c".into(),
                    kind: StoredConstraintKind::NodeKey,
                    entity: StoredIndexEntity::Node,
                    label: "Doc".into(),
                    properties: vec!["k".into()],
                    backing: Default::default(),
                },
                false,
            )
            .unwrap();
        let restored = restore(graph.snapshot_payload());
        let mut properties = Properties::new();
        properties.insert("k".into(), PropertyValue::String("b".into()));
        assert!(restored
            .check_node_create_against_constraints(&["Doc".to_string()], &properties)
            .is_err());
    }
}

mod deferred {
    use super::*;
    use crate::memory::graph::DeferredData;
    use crate::memory::index_build::IndexBuild;
    use std::sync::Arc;

    fn node(graph: &mut InMemoryGraph, i: i64) {
        let mut properties = Properties::new();
        properties.insert("rank".into(), PropertyValue::Int(i));
        graph.create_node(vec!["Doc".into()], properties);
    }

    /// A graph with a RANGE index registered and left to build.
    fn deferred() -> InMemoryGraph {
        let mut graph = InMemoryGraph::new();
        for i in 0..50 {
            node(&mut graph, i);
        }
        let mut deferred = DeferredData::default();
        graph
            .register_index_deferring(
                IndexRequest {
                    explicit_name: Some("rank".into()),
                    kind: StoredIndexKind::Range,
                    entity: StoredIndexEntity::Node,
                    label: Some("Doc".into()),
                    additional_labels: Vec::new(),
                    properties: vec!["rank".into()],
                    options: Default::default(),
                },
                false,
                false,
                Some(&mut deferred),
            )
            .unwrap();
        graph.index_build = Some(Arc::new(IndexBuild::new(deferred)));
        graph
    }

    fn in_range(graph: &InMemoryGraph) -> Option<Vec<u64>> {
        graph.node_range_candidates("Doc", "rank", Some(&PropertyValue::Int(45)), None)
    }

    #[test]
    fn a_lookup_builds_what_nobody_else_does() {
        let graph = deferred();
        assert!(!graph.index_build().unwrap().is_done());
        assert_eq!(in_range(&graph).unwrap(), [45, 46, 47, 48, 49]);
        assert!(graph.index_build().unwrap().is_done());
    }

    #[test]
    fn writes_before_the_build_starts_are_indexed_by_it() {
        let mut graph = deferred();
        node(&mut graph, 60);
        graph.delete_node(46);
        graph.set_node_property(47, "rank".into(), PropertyValue::Int(0));
        assert!(!graph.index_build().unwrap().is_done());
        assert_eq!(in_range(&graph).unwrap(), [45, 48, 49, 50]);
        let found = graph.find_node_ids_by_property(Some("Doc"), "rank", &PropertyValue::Int(0));
        assert_eq!(found, [0, 47]);
        node(&mut graph, 61);
        assert_eq!(in_range(&graph).unwrap(), [45, 48, 49, 50, 51]);
    }

    #[test]
    fn a_clone_and_index_ddl_wait_for_the_build() {
        let graph = deferred();
        let mut clone = graph.clone();
        assert!(graph.index_build().unwrap().is_done());
        node(&mut clone, 70);
        assert_eq!(in_range(&clone).unwrap().len(), 6);
        assert_eq!(in_range(&graph).unwrap().len(), 5);

        let mut graph = deferred();
        graph.replay_drop_index("rank", false).unwrap();
        assert_eq!(in_range(&graph), None);
    }

    /// A query that ran out of time stops waiting, builds nothing itself,
    /// and leaves the index to the build. A clone never gives up.
    #[test]
    fn a_lookup_can_give_up_waiting() {
        let graph = Arc::new(deferred());
        let build = graph.index_build().unwrap().clone();
        build.schedule(|| true);
        assert_eq!(in_range(&graph), None);
        let ten = PropertyValue::Int(10);
        let found = graph.find_node_ids_by_property(Some("Doc"), "rank", &ten);
        assert_eq!(found, [10], "scanned");
        assert!(!graph.indexes_read().node_properties.is_active("rank"));
        assert!(!build.wait(Some(&|| true)));
        std::thread::scope(|scope| {
            let clone = scope.spawn(|| InMemoryGraph::clone(&graph));
            build.run_in_background(graph.clone());
            assert!(in_range(&clone.join().unwrap()).is_some());
        });
        assert!(build.wait(Some(&|| true)));
        assert_eq!(in_range(&graph).unwrap().len(), 5);
    }

    #[test]
    fn a_stopped_build_ends() {
        let graph = Arc::new(deferred());
        let build = graph.index_build().unwrap().clone();
        build.stop();
        build.run_in_background(graph);
        assert!(build.wait(None) && build.failure().is_none());
    }
}
