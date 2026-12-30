//! Storage layer: graph value types, the trait surface every backend
//! implements, and the in-memory reference backend.
//!
//! Public surface is laid out here so the full export of the crate is
//! readable in one place.

pub mod codec;
mod dict;
mod encoded;
pub mod intern;
mod memory;
mod mutation;
pub mod scratch;
mod snapshot;
mod traits;
pub mod types;
mod varint;

// ---------- Value types ----------
//
// Re-exported flat for convenience (`lora_store::LoraPoint`, etc.); the
// `types` module is also `pub` so callers can opt for the namespaced
// path (`lora_store::types::spatial::LoraPoint`) when they prefer it.
pub use types::{
    bbox_contains, bbox_x_ranges, cartesian_distance, cosine_similarity_bounded,
    cosine_similarity_raw, days_in_month, dot_product, euclidean_distance,
    euclidean_distance_squared, euclidean_norm, euclidean_similarity, hamming_distance,
    haversine_distance, is_leap_year, manhattan_distance, manhattan_norm, parse_string_values,
    point_distance, resolve_srid, resolve_srid_checked, srid_from_crs_name, srid_is_3d,
    srid_is_geographic, srid_is_supported, ExpandedRelationship, Labels, LocalOffset, LoraBinary,
    LoraDate, LoraDateTime, LoraDuration, LoraLocalDateTime, LoraLocalTime, LoraPoint, LoraTime,
    LoraVector, Name, NamedPointCoordinates, NodeId, NodeRecord, ParseVectorCoordinateTypeError,
    PointKeyFamily, Properties, PropertyMap, PropertyValue, RawCoordinate, RelationshipId,
    RelationshipRecord, SridResolveError, VectorBuildError, VectorCoordinateType, VectorValues,
    ZoneId, CRS_CARTESIAN, CRS_CARTESIAN_3D, CRS_WGS84_2D, CRS_WGS84_3D, MAX_VECTOR_DIMENSION,
    SRID_CARTESIAN, SRID_CARTESIAN_3D, SRID_WGS84, SRID_WGS84_3D,
};

// Borrowed views handed to `with_node` / `with_relationship` readers.
pub use types::{LabelsRef, NodeRef, OtherValue, PropsIter, PropsRef, RelRef, ValueRef};

// ---------- Storage trait surface ----------
pub use traits::{GraphCatalog, GraphStorage, GraphStorageMut};

// ---------- In-memory backend ----------
pub use memory::{
    InMemoryGraph, NodeBatch, RelationshipBatch, SnapshotCatalogs, SnapshotEncoder,
    SnapshotGraphBuilder, SnapshotNames, SnapshotNode, SnapshotRelationship,
};

// Value dictionary carried by snapshots (see `SnapshotNames`).
pub use dict::{ValueDictionary, ValueKeyState};

// ---------- Memory-footprint diagnostics ----------
//
// Debug-only retained-heap breakdown of an `InMemoryGraph`. Used by
// the memory benchmark in `lora-database/benches/memory.rs` and the
// `mem_probe*` examples to attribute observed RSS growth to a
// specific component.
pub use memory::{property_value_heap_bytes, MemoryReport, PropertyIndexKeyUsage};

// ---------- Property-key interning ----------
//
// Re-exported flat so callers building `Properties` can write
// `lora_store::intern("name")` instead of importing the submodule.
pub use intern::{intern, intern_owned};

// ---------- Index catalog (CREATE INDEX surface) ----------
pub use memory::{
    CreateIndexError, CreateIndexOutcome, DistinctValues, DropIndexError, DropIndexOutcome,
    GraphStats, HnswNodeSnapshot, IndexBuild, IndexCatalog, IndexConfigValue, IndexDefinition,
    IndexRequest, ListElementStats, PlanSignature, StoredIndexEntity, StoredIndexKind,
    StoredIndexState, VectorBackendSnapshot, VectorIndexSnapshot,
};

#[doc(hidden)]
pub use memory::set_background_index_min_records;

// ---------- Constraint catalog (CREATE CONSTRAINT surface) ----------
pub use memory::{
    ConstraintBacking, ConstraintCatalog, ConstraintDefinition, ConstraintRequest,
    ConstraintViolation, CreateConstraintError, CreateConstraintOutcome, DropConstraintError,
    DropConstraintOutcome, StoredConstraintKind, StoredPropertyType, StoredPropertyTypeTerm,
    StoredScalarType, StoredVectorCoordType,
};

// ---------- Mutation stream vocabulary ----------
pub use mutation::{ClosureRecorder, DeletedRecordSink, MutationEvent, MutationRecorder};

// ---------- Snapshot vocabulary (codec lives in `lora-snapshot`) ----------
pub use snapshot::{SnapshotError, SnapshotMeta, SnapshotPayload};
