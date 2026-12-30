//! Maintenance hooks for catalog-backed secondary indexes.
//!
//! The graph core owns mutation ordering and primary label/type/property
//! indexes. TEXT and sorted RANGE indexes are optional catalog-backed
//! structures, so their update logic lives here to keep `graph.rs`
//! focused on record storage and adjacency changes.

use std::collections::BTreeMap;

use crate::{NodeRecord, PropertyValue, RelationshipRecord};

use super::property_index::PropertyIndexKey;
use super::sorted_property_index::{build_composite, composite_key, SortedScope};
use super::{InMemoryGraph, StoredIndexEntity};

use super::fulltext_index::{PropertyTermCounts, TermCounts};

type FulltextEntitySnapshot = (Vec<String>, PropertyTermCounts);

#[derive(Debug, Clone, Copy)]
pub(super) enum SecondaryIndexMutation {
    Insert,
    Remove,
}

impl InMemoryGraph {
    pub(super) fn maintain_node_secondary_indexes(
        &self,
        node: &NodeRecord,
        mutation: SecondaryIndexMutation,
    ) {
        for label in &node.labels {
            for (key, value) in &node.properties {
                let (old, new) = match mutation {
                    SecondaryIndexMutation::Insert => (None, Some(value)),
                    SecondaryIndexMutation::Remove => (Some(value), None),
                };
                self.update_secondary_property(
                    StoredIndexEntity::Node,
                    [label.as_str()],
                    node.id,
                    key,
                    old,
                    new,
                );
            }
        }
        // Fulltext indexes union multiple properties per entity, so they
        // need the full property map up-front (not per-key snapshots).
        // Inserts add or replace the entity's contribution; removes drop
        // it entirely.
        match mutation {
            SecondaryIndexMutation::Insert => self.fulltext_reindex_node(node),
            SecondaryIndexMutation::Remove => self.fulltext_remove_node(node.id),
        }
    }

    pub(super) fn maintain_relationship_secondary_indexes(
        &self,
        rel: &RelationshipRecord,
        mutation: SecondaryIndexMutation,
    ) {
        for (key, value) in &rel.properties {
            let (old, new) = match mutation {
                SecondaryIndexMutation::Insert => (None, Some(value)),
                SecondaryIndexMutation::Remove => (Some(value), None),
            };
            self.update_secondary_property(
                StoredIndexEntity::Relationship,
                [rel.rel_type.as_str()],
                rel.id,
                key,
                old,
                new,
            );
        }
        match mutation {
            SecondaryIndexMutation::Insert => self.fulltext_reindex_relationship(rel),
            SecondaryIndexMutation::Remove => self.fulltext_remove_relationship(rel.id),
        }
    }

    fn fulltext_reindex_node(&self, node: &NodeRecord) {
        use super::fulltext_index::term_counts_for_properties;

        let relevant = self
            .fulltext_indexes_read(StoredIndexEntity::Node)
            .by_name()
            .any(|(_, idx)| {
                idx.covers_any_label(node.labels.strs())
                    && (idx
                        .properties
                        .iter()
                        .any(|p| node.properties.contains_key(p.as_str()))
                        || idx.entity_terms.contains_key(&node.id))
            });
        if !relevant {
            return;
        }
        let mut registry = self.fulltext_indexes_write(StoredIndexEntity::Node);
        for (_, idx) in registry.by_name_mut() {
            if !idx.covers_any_label(node.labels.strs()) {
                continue;
            }
            let counts = term_counts_for_properties(&node.properties, &idx.properties);
            idx.reindex_entity(node.id, counts);
        }
    }

    fn fulltext_remove_node(&self, node_id: u64) {
        if !self
            .fulltext_indexes_read(StoredIndexEntity::Node)
            .indexes_entity(node_id)
        {
            return;
        }
        self.fulltext_indexes_write(StoredIndexEntity::Node)
            .remove_entity_everywhere(node_id);
    }

    fn fulltext_reindex_relationship(&self, rel: &RelationshipRecord) {
        use super::fulltext_index::term_counts_for_properties;

        let relevant = self
            .fulltext_indexes_read(StoredIndexEntity::Relationship)
            .by_name()
            .any(|(_, idx)| {
                idx.covers_any_label([rel.rel_type.as_str()])
                    && (idx
                        .properties
                        .iter()
                        .any(|p| rel.properties.contains_key(p.as_str()))
                        || idx.entity_terms.contains_key(&rel.id))
            });
        if !relevant {
            return;
        }
        let mut registry = self.fulltext_indexes_write(StoredIndexEntity::Relationship);
        for (_, idx) in registry.by_name_mut() {
            if !idx.covers_any_label([rel.rel_type.as_str()]) {
                continue;
            }
            let counts = term_counts_for_properties(&rel.properties, &idx.properties);
            idx.reindex_entity(rel.id, counts);
        }
    }

    fn fulltext_remove_relationship(&self, rel_id: u64) {
        if !self
            .fulltext_indexes_read(StoredIndexEntity::Relationship)
            .indexes_entity(rel_id)
        {
            return;
        }
        self.fulltext_indexes_write(StoredIndexEntity::Relationship)
            .remove_entity_everywhere(rel_id);
    }

    pub(super) fn update_secondary_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str> + Clone,
        entity_id: u64,
        key: &str,
        old: Option<&PropertyValue>,
        new: Option<&PropertyValue>,
    ) {
        self.update_text_property(entity, scopes.clone(), entity_id, key, old, new);
        self.update_sorted_property(entity, scopes.clone(), entity_id, key, old, new);
        self.update_point_property(entity, scopes.clone(), entity_id, key, old, new);
        self.update_vector_property(entity, scopes.clone(), entity_id, key, old, new);
        self.update_composite_property(entity, scopes.clone(), entity_id, key);
        if self.has_active_fulltext_indexes() {
            self.update_fulltext_property(entity, scopes, entity_id, key);
        }
    }

    /// On per-property `SET` / `REMOVE`, re-derive the entity's fulltext
    /// contribution from current slab state. The node/rel record must
    /// already be in the slab at this point (this is invoked from
    /// `on_node_property_set` / `on_relationship_property_set`, which
    /// run after the slab has the new value). Re-index `entity_id`
    /// against every FULLTEXT index whose label
    /// set intersects `scopes` and whose property set includes `key`.
    /// Unlike the per-(label, property) update used by trigram / sorted
    /// indexes, fulltext indexes union multiple properties per entity,
    /// so we re-derive the entity's full contribution from current
    /// state rather than diffing old/new.
    fn update_fulltext_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
    ) {
        use super::fulltext_index::{
            string_property_term_counts, term_counts_for_selected_properties,
        };

        let scopes: Vec<&str> = scopes.into_iter().collect();
        // Cheap early-out: no fulltext indexes registered for this entity
        // kind. The registry read is contended only when we actually have
        // something to maintain.
        {
            let registry = self.fulltext_indexes_read(entity);
            let mut any = false;
            for (_, idx) in registry.iter() {
                if idx.property_is_covered(key)
                    && scopes
                        .iter()
                        .any(|s| idx.labels.iter().any(|l| l.as_str() == *s))
                {
                    any = true;
                    break;
                }
            }
            if !any {
                return;
            }
        }

        // Re-derive the entity's full contribution from current state.
        // We need to look up the entity record; for nodes/rels that's
        // through the slab. If the entity is gone, drop its postings.
        let snapshot: Option<FulltextEntitySnapshot> = match entity {
            StoredIndexEntity::Node => self.node_at(entity_id).map(|node| {
                // Map property -> term counts for that property; we'll
                // pick the relevant subset per matching index below.
                (
                    node.labels().to_strings(),
                    string_property_term_counts(node.properties()),
                )
            }),
            StoredIndexEntity::Relationship => self.rel_at(entity_id).map(|rel| {
                (
                    vec![rel.rel_type().to_string()],
                    string_property_term_counts(rel.properties()),
                )
            }),
        };

        let owned_scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        let covered = self
            .fulltext_indexes_read(entity)
            .by_name()
            .any(|(_, idx)| {
                idx.property_is_covered(key)
                    && owned_scopes
                        .iter()
                        .any(|s| idx.labels.iter().any(|l| l == s))
            });
        if !covered {
            return;
        }
        let mut registry = self.fulltext_indexes_write(entity);
        for (_, idx) in registry.by_name_mut().filter(|(_, idx)| {
            idx.property_is_covered(key)
                && owned_scopes
                    .iter()
                    .any(|s| idx.labels.iter().any(|l| l == s))
        }) {
            let new_counts = match &snapshot {
                None => BTreeMap::new(),
                Some((entity_labels, per_prop)) => {
                    // Entity might have lost labels; verify it still matches.
                    if !entity_labels
                        .iter()
                        .any(|label| idx.covers_any_label([label.as_str()]))
                    {
                        TermCounts::new()
                    } else {
                        term_counts_for_selected_properties(per_prop, &idx.properties)
                    }
                }
            };
            idx.reindex_entity(entity_id, new_counts);
        }
    }

    fn update_text_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
        old: Option<&PropertyValue>,
        new: Option<&PropertyValue>,
    ) {
        let old = match old {
            Some(PropertyValue::String(value)) => Some(value.as_str()),
            _ => None,
        };
        let new = match new {
            Some(PropertyValue::String(value)) => Some(value.as_str()),
            _ => None,
        };
        if old.is_none() && new.is_none() {
            return;
        }

        let scopes: Vec<&str> = scopes.into_iter().collect();
        if !self
            .text_indexes_read(entity)
            .covers_any(scopes.iter().copied(), key)
        {
            return;
        }
        let mut registry = self.text_indexes_write(entity);
        for scope in scopes {
            registry.update(scope, key, entity_id, old, new);
        }
    }

    fn update_sorted_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
        old: Option<&PropertyValue>,
        new: Option<&PropertyValue>,
    ) {
        if old.is_none() && new.is_none() {
            return;
        }

        let scopes: Vec<&str> = scopes.into_iter().collect();
        if !self
            .sorted_indexes_read(entity)
            .covers_any(scopes.iter().copied(), key)
        {
            return;
        }
        let mut registry = self.sorted_indexes_write(entity);
        for scope in scopes {
            registry.update(scope, key, entity_id, old, new);
        }
    }

    fn update_point_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
        old: Option<&PropertyValue>,
        new: Option<&PropertyValue>,
    ) {
        let old_pt = match old {
            Some(PropertyValue::Point(p)) => Some(p),
            _ => None,
        };
        let new_pt = match new {
            Some(PropertyValue::Point(p)) => Some(p),
            _ => None,
        };
        if old_pt.is_none() && new_pt.is_none() {
            return;
        }

        let scopes: Vec<&str> = scopes.into_iter().collect();
        if !self
            .point_indexes_read(entity)
            .covers_any(scopes.iter().copied(), key)
        {
            return;
        }
        let mut registry = self.point_indexes_write(entity);
        for scope in scopes {
            registry.update(scope, key, entity_id, old_pt, new_pt);
        }
    }

    /// Vector-index maintenance: insert / replace / remove the entity's
    /// contribution to every backend whose `(label, property)` matches
    /// `(scope, key)`.
    ///
    /// Bails out without taking the registry write lock if neither the
    /// old nor the new value is a vector (the common case for non-vector
    /// property mutations) or no index covers `(scope, key)`.
    fn update_vector_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
        old: Option<&PropertyValue>,
        new: Option<&PropertyValue>,
    ) {
        let old_v = match old {
            Some(PropertyValue::Vector(v)) => Some(v),
            _ => None,
        };
        let new_v = match new {
            Some(PropertyValue::Vector(v)) => Some(v),
            _ => None,
        };
        if old_v.is_none() && new_v.is_none() {
            return;
        }

        // Check coverage through the read guard: the write guard copies
        // every vector index when the graph is shared with a reader, so a
        // vector written under a label or key no index covers must not
        // take it.
        let scopes: Vec<&str> = scopes.into_iter().collect();
        if !self
            .vector_indexes_read(entity)
            .covers_any(scopes.iter().copied(), key)
        {
            return;
        }

        let mut registry = self.vector_indexes_write(entity);
        for scope in scopes {
            match (old_v, new_v) {
                (_, Some(new)) => registry.insert_for(scope, key, entity_id, new),
                (Some(_), None) => registry.remove_for(scope, key, entity_id),
                (None, None) => {}
            }
        }
    }
}

/// Composite RANGE scopes (see
/// [`super::sorted_property_index::Composite`]). An entity's tuple is
/// derived from its record as it stands, so the hooks run after the record
/// changed: a removed entity, or one that lost the label, has no tuple.
impl InMemoryGraph {
    /// Re-file `entity_id` in the composite scopes of `scopes` that have
    /// `key` among their components.
    pub(super) fn update_composite_property<'a>(
        &self,
        entity: StoredIndexEntity,
        scopes: impl IntoIterator<Item = &'a str>,
        entity_id: u64,
        key: &str,
    ) {
        let targets: Vec<(&str, std::sync::Arc<[String]>)> = {
            let registry = self.sorted_indexes_read(entity);
            if !registry.has_composites() {
                return;
            }
            scopes
                .into_iter()
                .flat_map(|label| {
                    registry
                        .composites_with(label, key)
                        .into_iter()
                        .map(move |components| (label, components))
                })
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let keys: Vec<_> = targets
            .iter()
            .map(|(label, components)| self.composite_key_of(entity, entity_id, label, components))
            .collect();
        let mut registry = self.sorted_indexes_write(entity);
        for ((label, components), tuple) in targets.iter().zip(keys) {
            registry.set_composite(label, components, entity_id, tuple);
        }
    }

    /// The tuple `entity_id` is filed under in `label`'s composite scope on
    /// `components`, from its current record.
    fn composite_key_of(
        &self,
        entity: StoredIndexEntity,
        entity_id: u64,
        label: &str,
        components: &[String],
    ) -> Option<PropertyIndexKey> {
        match entity {
            StoredIndexEntity::Node => {
                let node = self.node_at(entity_id).filter(|n| n.has_label(label))?;
                composite_key(components, |c| node.property(c).map(|v| v.to_owned()))
            }
            StoredIndexEntity::Relationship => {
                let rel = self
                    .rel_at(entity_id)
                    .filter(|r| r.type_name().as_str() == label)?;
                composite_key(components, |c| {
                    rel.properties().get(c).map(|v| v.to_owned())
                })
            }
        }
    }

    /// Add `label`'s composite scope on `components`, filling it from the
    /// entities that have the label when it is new.
    pub(super) fn activate_composite_scope(
        &self,
        entity: StoredIndexEntity,
        label: &str,
        components: &[String],
    ) {
        // Built without the index lock, as the other sorted scopes are.
        if self
            .sorted_indexes_read(entity)
            .has_composite(label, components)
        {
            let shared = SortedScope::default();
            self.sorted_indexes_write(entity)
                .add_built_composite(label, components, shared);
            return;
        }
        let tuples: Vec<(PropertyIndexKey, u64)> = match entity {
            StoredIndexEntity::Node => self
                .iter_nodes_labelled(label)
                .filter_map(|(id, node)| {
                    composite_key(components, |c| node.property(c).map(|v| v.to_owned()))
                        .map(|key| (key, id))
                })
                .collect(),
            StoredIndexEntity::Relationship => self
                .iter_rels_typed(label)
                .filter_map(|(id, rel)| {
                    composite_key(components, |c| {
                        rel.properties().get(c).map(|v| v.to_owned())
                    })
                    .map(|key| (key, id))
                })
                .collect(),
        };
        let built = build_composite(components, tuples);
        self.sorted_indexes_write(entity)
            .add_built_composite(label, components, built);
    }
}
