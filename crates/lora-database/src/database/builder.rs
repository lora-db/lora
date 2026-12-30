//! Constructors for [`Database<InMemoryGraph>`] and [`Database<S>`].
//!
//! Five public entry points live here:
//!
//! * [`Database::in_memory`] — fresh empty in-memory database.
//! * [`Database::open_with_wal`] — open or create a WAL-backed database.
//! * [`Database::open_with_wal_snapshots`] — same, with managed snapshots.
//! * [`Database::open_named`] — open a portable `.loradb` archive.
//! * [`Database::recover`] — restore from a snapshot then replay the WAL.
//! * [`Database::new`] / [`Database::from_graph`] — build from a generic store.
//!
//! All four WAL paths share the same "install recorder, assemble
//! Database" tail; that is captured in the private
//! [`Database::from_graph_with_wal`] helper to keep the public
//! constructors focused on the recovery decisions specific to each
//! entry point.

use std::any::Any;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lora_store::{GraphStorage, GraphStorageMut, InMemoryGraph, MutationRecorder};
use lora_wal::{newest_checkpoint_marker, Lsn, WalConfig, WalMirror, WalRecorder};

use crate::database::index_builder::IndexBuilder;
use crate::database::Database;
use crate::error::{LoraError, LoraErrorCode};
use crate::live_store::LiveStore;
use crate::named::{DatabaseName, DatabaseOpenOptions};
use crate::plan_cache::PlanCache;
use crate::snapshot::{ManagedSnapshotStore, SnapshotConfig};
use crate::wal::archive::WalArchive;
use crate::wal::auto_checkpoint::{AutoCheckpoint, CheckpointTarget, SNAPSHOT_FRACTION};

use super::replay::open_wal_into;

/// The envelope format snapshots are written in. A named database opened
/// from an older one checkpoints at once, so the next open reads frames
/// on every core.
const LATEST_SNAPSHOT_FORMAT: u32 = 3;

impl Database<InMemoryGraph> {
    /// Convenience constructor: a fresh, empty in-memory graph database.
    pub fn in_memory() -> Self {
        Self::from_graph(InMemoryGraph::new())
    }

    /// Open or create a WAL-enabled in-memory database from a fresh
    /// graph.
    ///
    /// `WalConfig::Disabled` falls back to [`Database::in_memory`].
    /// Otherwise, opens the WAL directory, replays any committed
    /// events into a fresh graph, installs a [`WalRecorder`] on the
    /// graph, and returns a database ready to serve queries.
    ///
    /// To restore from a snapshot in addition to the WAL, use
    /// [`Database::recover`] instead.
    pub fn open_with_wal(wal_config: WalConfig) -> Result<Self, LoraError> {
        match wal_config {
            WalConfig::Disabled => Ok(Self::in_memory()),
            WalConfig::Enabled {
                dir,
                sync_mode,
                segment_target_bytes,
                truncate_corrupt_tail,
            } => {
                let mut graph = InMemoryGraph::new();
                let wal = open_wal_into(
                    &mut graph,
                    dir,
                    sync_mode,
                    segment_target_bytes,
                    Lsn::ZERO,
                    truncate_corrupt_tail,
                )?;
                let recorder = Arc::new(WalRecorder::new(wal));
                Ok(Self::from_graph_with_wal(graph, recorder, None, None, 0))
            }
        }
    }

    /// Open or create a WAL-backed database with managed snapshots beside it.
    ///
    /// Recovery loads the newest managed snapshot first, then replays WAL
    /// records above the snapshot's LSN fence. Checkpoints are written through
    /// [`Self::checkpoint_managed`] / [`Self::sync`], or automatically when
    /// `snapshot_config.checkpoint_every_commits` is set.
    pub fn open_with_wal_snapshots(
        wal_config: WalConfig,
        snapshot_config: SnapshotConfig,
    ) -> Result<Self, LoraError> {
        let snapshot_store =
            Arc::new(ManagedSnapshotStore::open(snapshot_config).map_err(LoraError::from_anyhow)?);
        let mut graph = InMemoryGraph::new();

        match wal_config {
            WalConfig::Disabled => Err(LoraError::new(
                LoraErrorCode::Config,
                "managed snapshots require WAL enabled",
            )),
            WalConfig::Enabled {
                dir,
                sync_mode,
                segment_target_bytes,
                truncate_corrupt_tail,
            } => {
                let snapshot_lsn = snapshot_store
                    .load_latest(&mut graph)
                    .map_err(LoraError::from_anyhow)?;
                let wal = open_wal_into(
                    &mut graph,
                    dir,
                    sync_mode,
                    segment_target_bytes,
                    snapshot_lsn,
                    truncate_corrupt_tail,
                )?;
                let recorder = Arc::new(WalRecorder::new(wal));
                let checkpoint_wal_bytes = snapshot_store.checkpoint_wal_bytes();
                Ok(Self::from_graph_with_wal(
                    graph,
                    recorder,
                    Some(snapshot_store),
                    None,
                    checkpoint_wal_bytes,
                ))
            }
        }
    }

    /// Open or create a named portable database rooted under
    /// `options.database_dir`.
    ///
    /// The database name may be either a portable basename (`app` or
    /// `app.loradb`) or a safe relative path (`tenant/app`). It is resolved
    /// under `options.database_dir` before the WAL archive backend opens.
    ///
    /// The open loads the base snapshot, then applies each committed WAL
    /// transaction above its fence as replay reads it. When that WAL is at
    /// least [`DatabaseOpenOptions::compact_on_open_wal_bytes`] and more
    /// than a quarter of the snapshot, the open checkpoints as [`Self::sync`] does
    /// before it returns, so a long write history is replayed once. So it
    /// does when the snapshot is in the columnar format older releases
    /// wrote, which reads on one thread: the next open reads frames.
    ///
    /// The indexes of a large database, other than its vector indexes, are
    /// built on other threads after this returns. A query that needs one
    /// waits for that one; the first write waits for all of them. That is
    /// also when the constraints are checked against the loaded data: if it
    /// violates one, which takes a damaged or altered file, every write
    /// fails and names the constraint. A small database is checked before
    /// this returns, and fails to open.
    pub fn open_named(
        database_name: impl AsRef<str>,
        options: DatabaseOpenOptions,
    ) -> Result<Self, LoraError> {
        let name = DatabaseName::parse(database_name.as_ref())?;
        let (archive, loaded) = WalArchive::open(
            options.database_path_for(&name),
            name.relative_path().to_path_buf(),
            options.max_database_bytes,
            |snapshot| {
                snapshot
                    .map(|file| {
                        lora_snapshot::read_graph_snapshot_deferring(BufReader::new(file), None)
                    })
                    .transpose()
            },
        )?;
        let archive = Arc::new(archive);
        let (mut graph, snapshot_lsn, legacy_snapshot) = match loaded? {
            Some((graph, info)) => (
                graph,
                info.wal_lsn.map(Lsn::new).unwrap_or(Lsn::ZERO),
                info.format_version < LATEST_SNAPSHOT_FORMAT,
            ),
            None => (InMemoryGraph::new(), Lsn::ZERO, false),
        };
        let snapshot_bytes = archive.snapshot_bytes();
        let wal = open_wal_into(
            &mut graph,
            archive.work_dir(),
            options.sync_mode,
            options.segment_target_bytes,
            snapshot_lsn,
            false,
        )?;
        // The disk's state is read whole: from here the container may be
        // rewritten from it. An open that failed above left it untouched.
        archive.mark_opened();
        let mirror: Arc<dyn WalMirror> = archive.clone();
        let recorder = Arc::new(WalRecorder::new_with_mirror(wal, Some(mirror)));
        let wal_bytes = archive.wal_bytes()?;
        let db = Self::from_graph_with_wal(
            graph,
            recorder.clone(),
            None,
            Some(archive),
            options.checkpoint_wal_bytes,
        );
        let long_log = wal_bytes >= options.compact_on_open_wal_bytes
            && wal_bytes > snapshot_bytes / SNAPSHOT_FRACTION;
        let rewrite_legacy = legacy_snapshot && options.compact_on_open_wal_bytes != u64::MAX;
        if long_log {
            // The next open would replay this log again: checkpoint now,
            // which also rewrites the container as the snapshot and the
            // tail of the WAL.
            db.sync()?;
        } else if rewrite_legacy {
            // The snapshot is in the one-thread columnar format: rewrite it
            // framed so the next open reads it on every core. Only an
            // optimisation, so a database that cannot be written (a full
            // disk, a read-only mount, a container at its size limit) still
            // opens, and is rewritten on a later checkpoint.
            if let Err(err) = db.sync() {
                tracing::warn!(
                    database = name.as_str(),
                    error = %err,
                    "could not rewrite the snapshot in the framed format on open; \
                     it loads on one thread until the next checkpoint"
                );
                recorder.flush()?;
            }
        } else {
            // Mark the archive dirty so a fresh named database is
            // materialized as a portable Lora container. Follow-up writes
            // refresh the container on explicit `sync()` / checkpoint and
            // on clean database drop.
            recorder.flush()?;
        }
        // Loading and replaying freed about as much as the graph holds.
        crate::release_memory::release_free_memory();
        Ok(db)
    }

    /// Restore from a snapshot file then replay any WAL records past
    /// it.
    ///
    /// The snapshot's `wal_lsn` (when set) becomes the replay fence —
    /// events at or below that LSN are already represented in the
    /// loaded snapshot and are skipped. A missing snapshot file is
    /// treated as "fresh start" so operators can pass the same path
    /// on every boot.
    ///
    /// If the WAL contains a checkpoint marker newer than the
    /// snapshot's `wal_lsn`, a one-line warning is printed to stderr
    /// — the snapshot is stale relative to a more recent checkpoint
    /// the operator is presumably aware of. Recovery still proceeds
    /// from the snapshot's fence (replay re-applies every record
    /// above it, which is conservative-correct); a tighter contract
    /// is deferred to v2 because verifying that the marker's
    /// snapshot file actually exists and is loadable is a separate
    /// observability concern.
    pub fn recover(
        snapshot_path: impl AsRef<Path>,
        wal_config: WalConfig,
    ) -> Result<Self, LoraError> {
        let snapshot_path = snapshot_path.as_ref();
        let (mut graph, snapshot_lsn) = match File::open(snapshot_path) {
            Ok(f) => {
                let (graph, info) =
                    lora_snapshot::read_graph_snapshot_deferring(BufReader::new(f), None)?;
                (graph, info.wal_lsn.map(Lsn::new).unwrap_or(Lsn::ZERO))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (InMemoryGraph::new(), Lsn::ZERO),
            Err(e) => return Err(e.into()),
        };

        match wal_config {
            WalConfig::Disabled => {
                let mut db = Self::from_graph(graph);
                db.index_build = IndexBuilder::start(&db.store);
                Ok(db)
            }
            WalConfig::Enabled {
                dir,
                sync_mode,
                segment_target_bytes,
                truncate_corrupt_tail,
            } => {
                // Diagnostic peek at the WAL's newest checkpoint
                // marker so we can warn the operator about a stale
                // snapshot before we start replaying. Treat any error
                // as "no marker" — the subsequent `Wal::open` will
                // surface the real failure if there is one.
                if dir.exists() {
                    match newest_checkpoint_marker(&dir) {
                        Ok(Some(marker)) if marker > snapshot_lsn => {
                            eprintln!(
                                "lora-wal: snapshot at LSN {} is older than the newest \
                                 checkpoint marker on disk (LSN {}). Replaying every WAL \
                                 record above LSN {}; consider passing the more recent \
                                 snapshot to --restore-from.",
                                snapshot_lsn.raw(),
                                marker.raw(),
                                snapshot_lsn.raw()
                            );
                        }
                        _ => {}
                    }
                }

                let wal = open_wal_into(
                    &mut graph,
                    dir,
                    sync_mode,
                    segment_target_bytes,
                    snapshot_lsn,
                    truncate_corrupt_tail,
                )?;
                let recorder = Arc::new(WalRecorder::new(wal));
                Ok(Self::from_graph_with_wal(graph, recorder, None, None, 0))
            }
        }
    }

    /// Install the durable recorder on `graph` and assemble the
    /// `Database` envelope. Shared by every WAL-backed constructor.
    /// `checkpoint_wal_bytes` is the automatic checkpoint size for a
    /// database with a snapshot location (0 turns it off); one without
    /// only warns when its WAL grows past the default size. Indexes
    /// the restore left for later start building here, on another thread.
    fn from_graph_with_wal(
        mut graph: InMemoryGraph,
        recorder: Arc<WalRecorder>,
        snapshots: Option<Arc<ManagedSnapshotStore>>,
        named_archive: Option<Arc<WalArchive>>,
        checkpoint_wal_bytes: u64,
    ) -> Self {
        graph.set_mutation_recorder(Some(recorder.clone() as Arc<dyn MutationRecorder>));
        let store = Arc::new(LiveStore::new(Arc::new(graph)));
        let writer = Arc::new(Mutex::new(()));
        let target = match (&snapshots, &named_archive) {
            (Some(snapshots), _) => CheckpointTarget::Managed(snapshots.clone()),
            (None, Some(archive)) => CheckpointTarget::Named(archive.clone()),
            (None, None) => CheckpointTarget::None,
        };
        let auto_checkpoint = AutoCheckpoint::install(
            checkpoint_wal_bytes,
            target,
            store.clone(),
            writer.clone(),
            recorder.clone(),
        );
        let index_build = IndexBuilder::start(&store);
        Self {
            index_build,
            store,
            writer,
            wal: Some(recorder),
            snapshots,
            named_archive,
            plan_cache: Arc::new(PlanCache::new()),
            changes: Arc::new(crate::changes::ChangeHub::default()),
            auto_checkpoint,
        }
    }
}

impl<S> Database<S>
where
    S: GraphStorage + GraphStorageMut + Any + Clone + Send + Sync + 'static,
{
    /// Build a database from a pre-wrapped, shared store.
    pub(crate) fn new(store: Arc<LiveStore<S>>) -> Self {
        Self {
            index_build: None,
            store,
            writer: Arc::new(Mutex::new(())),
            wal: None,
            snapshots: None,
            named_archive: None,
            plan_cache: Arc::new(PlanCache::new()),
            changes: Arc::new(crate::changes::ChangeHub::default()),
            auto_checkpoint: None,
        }
    }

    /// Build a database by taking ownership of a bare graph store.
    pub fn from_graph(graph: S) -> Self {
        Self::new(Arc::new(LiveStore::new(Arc::new(graph))))
    }
}
