//! Building a restored graph's indexes, at once or behind its first
//! queries.
//!
//! A restore registers every index and constraint in the catalogs and
//! leaves their data work here, as an [`IndexBuild`]. A small graph runs it
//! before the restore returns. A large one keeps it
//! ([`InMemoryGraph::index_build`]) for the host to run on another thread
//! with [`IndexBuild::run_in_background`] while queries already read the
//! records.
//!
//! What keeps that correct:
//!
//! * The catalogs are complete, so a query is planned as it will be later.
//!   A lookup whose index is not built waits for that index alone, and
//!   moves it to the front of the queue ([`InMemoryGraph::await_index`]).
//! * Nothing may change the records while a build reads them. A host waits
//!   for the whole build before a write ([`IndexBuild::wait`]), and
//!   [`InMemoryGraph::clone`], which every write to a shared graph goes
//!   through, waits too.
//! * Before the build starts, the graph may still change (a WAL replay):
//!   an index that is not built yet has no scope registered, so the write
//!   skips it, and the build reads the records as they are then.
//! * A background build has a thread pool of its own. A waiting lookup can
//!   hold a thread of the shared pool, and builds that needed that thread
//!   would then never finish.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use super::graph::{composite_label, is_sorted, DeferredData, KeyBlocks, PARALLEL_INDEX_MIN};
use super::{ConstraintDefinition, CreateConstraintError, InMemoryGraph, IndexDefinition};
use super::{StoredIndexEntity, StoredIndexKind};

/// Records (nodes and relationships) from which a restore that may leave
/// its indexes for later does. Below it they are built in milliseconds.
static BACKGROUND_MIN_RECORDS: AtomicUsize = AtomicUsize::new(PARALLEL_INDEX_MIN);

/// How often a wait that can be given up asks whether to.
const GIVE_UP_CHECK: Duration = Duration::from_millis(5);

/// Test hook: the record count from which an open builds its indexes in the
/// background.
#[doc(hidden)]
pub fn set_background_index_min_records(records: usize) {
    BACKGROUND_MIN_RECORDS.store(records, Ordering::Relaxed);
}

/// One piece of the build: an index, a part of one, or a constraint scan.
#[derive(Debug, PartialEq)]
pub(super) enum Work {
    Populate(IndexDefinition),
    /// A RANGE index's two parts, built apart: the hash index of a key, and
    /// the sorted index of a label's key. With the constraints on that key
    /// alone, which the built index mostly settles.
    Hash(
        StoredIndexEntity,
        String,
        Vec<(usize, ConstraintDefinition)>,
    ),
    Sorted(StoredIndexEntity, String, String),
    Composite(StoredIndexEntity, String, Vec<String>),
    /// A constraint, with its place in registration order: the first one
    /// violated is reported.
    Validate(usize, ConstraintDefinition),
}

impl Work {
    pub(super) fn is_hash(&self, of: StoredIndexEntity, key: &str) -> bool {
        matches!(self, Self::Hash(entity, k, _) if *entity == of && k == key)
    }

    pub(super) fn is_sorted(&self, of: StoredIndexEntity, label: &str, property: &str) -> bool {
        matches!(self, Self::Sorted(entity, l, p) if *entity == of && l == label && p == property)
    }

    pub(super) fn is_composite(
        &self,
        of: StoredIndexEntity,
        label: &str,
        components: &[String],
    ) -> bool {
        matches!(self, Self::Composite(entity, l, c)
            if *entity == of && l == label && c == components)
    }

    /// A TEXT or POINT index covering `label`'s `property`.
    pub(super) fn covers(
        &self,
        kind: StoredIndexKind,
        of: StoredIndexEntity,
        label: &str,
        property: &str,
    ) -> bool {
        matches!(self, Self::Populate(def)
            if def.kind == kind
                && def.entity == of
                && def.label.as_deref() == Some(label)
                && def.properties.iter().any(|p| p == property))
    }

    pub(super) fn is_named(&self, name: &str) -> bool {
        matches!(self, Self::Populate(def) if def.name == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nobody runs it yet.
    Idle,
    /// A host said it will ([`IndexBuild::schedule`]).
    Scheduled,
    Running,
    Done,
}

#[derive(Debug)]
struct State {
    phase: Phase,
    queue: VecDeque<Arc<Work>>,
    building: Vec<Arc<Work>>,
    /// The first violated constraint, by registration order.
    violation: Option<(usize, String)>,
    /// A build panicked: its index may hold part of its entries.
    panicked: bool,
}

/// The indexes of a restored graph that are still to be built.
#[derive(Debug)]
pub struct IndexBuild {
    state: Mutex<State>,
    changed: Condvar,
    /// `state.phase == Done`, for the check every lookup makes.
    done: AtomicBool,
    /// Asked by a lookup that waits; see [`Self::schedule`].
    give_up: OnceLock<fn() -> bool>,
}

/// Marks the build finished however [`IndexBuild::run_on`] ends.
struct Finish<'a>(&'a IndexBuild);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.phase = Phase::Done;
        state.building.clear();
        state.panicked |= std::thread::panicking();
        self.0.done.store(true, Ordering::Release);
        self.0.changed.notify_all();
    }
}

/// Takes a piece out of `building` when it is built.
struct Building<'a>(&'a IndexBuild, Arc<Work>);

impl Drop for Building<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if std::thread::panicking() {
            // Set before the waiters wake, so none reads a partial index.
            state.panicked = true;
            state.queue.clear();
        }
        state.building.retain(|work| !Arc::ptr_eq(work, &self.1));
        self.0.changed.notify_all();
    }
}

impl IndexBuild {
    /// The work `deferred` holds. Constraint scans first: a scan is as long
    /// as an index build, and the last piece to start bounds the wall time.
    pub(super) fn new(deferred: DeferredData) -> Self {
        let mut hashed: BTreeMap<(StoredIndexEntity, String), Vec<(usize, _)>> = deferred
            .populate
            .iter()
            .filter(|def| def.kind == StoredIndexKind::Range)
            .flat_map(|def| def.properties.iter().map(|key| (def.entity, key.clone())))
            .map(|scope| (scope, Vec::new()))
            .collect();
        let mut queue = VecDeque::new();
        let mut push = |work| queue.push_back(Arc::new(work));
        for (at, def) in deferred.validate.into_iter().enumerate() {
            let backing = match def.properties.as_slice() {
                [key] if def.kind.requires_uniqueness() => {
                    hashed.get_mut(&(def.entity, key.clone()))
                }
                _ => None,
            };
            match backing {
                Some(on_key) => on_key.push((at, def)),
                None => push(Work::Validate(at, def)),
            }
        }
        for def in deferred.populate {
            if def.kind != StoredIndexKind::Range {
                push(Work::Populate(def));
                continue;
            }
            for key in &def.properties {
                // Indexes on one key under several labels share its hash index.
                if let Some(checks) = hashed.remove(&(def.entity, key.clone())) {
                    push(Work::Hash(def.entity, key.clone(), checks));
                }
                if let Some(label) = def.label.as_deref().filter(|_| is_sorted(&def)) {
                    push(Work::Sorted(def.entity, label.to_owned(), key.clone()));
                }
            }
            if let Some(label) = composite_label(&def) {
                push(Work::Composite(
                    def.entity,
                    label.to_owned(),
                    def.properties.clone(),
                ));
            }
        }
        Self {
            state: Mutex::new(State {
                phase: Phase::Idle,
                queue,
                building: Vec::new(),
                violation: None,
                panicked: false,
            }),
            changed: Condvar::new(),
            done: AtomicBool::new(false),
            give_up: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether every index is built (or the build was stopped).
    #[inline]
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Announce [`Self::run_in_background`] on another thread: from here
    /// lookups and writers wait for it, though that thread may not have
    /// started. The caller must see to it that it runs.
    ///
    /// A waiting lookup asks `give_up`, on its own thread, whether to stop
    /// waiting (its query timed out or was cancelled). It then answers
    /// without the index, so once `give_up` returned `true` the host must
    /// discard the query's result.
    pub fn schedule(&self, give_up: fn() -> bool) {
        let _ = self.give_up.set(give_up);
        let mut state = self.lock();
        if state.phase == Phase::Idle {
            state.phase = Phase::Scheduled;
        }
    }

    /// Build `graph`'s indexes on a pool of threads of their own and return
    /// when they are done. `graph` is released before the build counts as
    /// done, so a writer that waited for it does not find the graph shared.
    pub fn run_in_background(&self, graph: Arc<InMemoryGraph>) {
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(rayon::current_num_threads())
                .thread_name(|i| format!("lora-index-{i}"))
                .build();
            if let Ok(pool) = pool {
                pool.install(move || self.run_on(graph));
                return;
            }
        }
        self.run_on(graph);
    }

    /// Run the build on the current thread and pool, unless another thread
    /// already does.
    fn run_on(&self, graph: impl std::ops::Deref<Target = InMemoryGraph> + Send + Sync) {
        {
            let mut state = self.lock();
            if matches!(state.phase, Phase::Running | Phase::Done) {
                return;
            }
            state.phase = Phase::Running;
        }
        let finish = Finish(self);
        self.build_all(&graph);
        drop(graph);
        drop(finish);
    }

    fn build_all(&self, graph: &InMemoryGraph) {
        // Each hash index reads one key of the records. With several to
        // build over a large graph, one pass first notes where each key
        // occurs, so a build reads the blocks holding its key instead of
        // every record: together they cost about one scan, not one each.
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let blocks_for = |entity: StoredIndexEntity, live: usize| {
            let keys: Vec<String> = self
                .lock()
                .queue
                .iter()
                .filter_map(|work| match &**work {
                    Work::Hash(of, key, _) if *of == entity => Some(key.clone()),
                    _ => None,
                })
                .collect();
            (keys.len() > 1 && live >= PARALLEL_INDEX_MIN).then(|| graph.key_blocks(entity, &keys))
        };
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        let blocks_for = |_: StoredIndexEntity, _: usize| None::<KeyBlocks>;
        let nodes = blocks_for(StoredIndexEntity::Node, graph.live_node_count);
        let rels = blocks_for(StoredIndexEntity::Relationship, graph.live_rel_count);

        let build_queued = || {
            while let Some(building) = self.next() {
                if let Err(violation) = graph.build(&building.1, nodes.as_ref(), rels.as_ref()) {
                    let mut state = self.lock();
                    if state.violation.as_ref().is_none_or(|v| violation < *v) {
                        state.violation = Some(violation);
                    }
                }
            }
        };
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        {
            let queued = self.lock().queue.len();
            rayon::scope(|scope| {
                for _ in 0..queued.min(rayon::current_num_threads()) {
                    scope.spawn(|_| build_queued());
                }
            });
        }
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        build_queued();
    }

    fn next(&self) -> Option<Building<'_>> {
        let mut state = self.lock();
        let work = state.queue.pop_front()?;
        state.building.push(work.clone());
        Some(Building(self, work))
    }

    /// Wait until no piece `wanted` picks is left to build, moving those
    /// still queued to the front. Returns `false` when `give_up` said to
    /// stop waiting: the indexes may then be missing.
    fn wait_for(
        &self,
        graph: &InMemoryGraph,
        wanted: impl Fn(&Work) -> bool,
        give_up: Option<fn() -> bool>,
    ) -> bool {
        if self.lock().phase == Phase::Idle {
            self.run_on(graph);
        }
        let mut state = self.lock();
        let mut first = true;
        loop {
            assert!(!state.panicked, "building the graph's indexes failed");
            if state.phase == Phase::Done {
                return true;
            }
            if std::mem::take(&mut first) {
                let (front, back): (Vec<_>, Vec<_>) =
                    state.queue.drain(..).partition(|work| wanted(work));
                state.queue = front.into_iter().chain(back).collect();
            }
            let mut left = state.queue.iter().chain(&state.building);
            if !left.any(|work| wanted(work)) {
                return true;
            }
            if give_up.is_some_and(|give_up| give_up()) {
                return false;
            }
            state = self.wait_for_change(state, give_up.is_some());
        }
    }

    /// Wait for the next change, or with `poll` for [`GIVE_UP_CHECK`] at
    /// most.
    fn wait_for_change<'a>(
        &self,
        state: MutexGuard<'a, State>,
        poll: bool,
    ) -> MutexGuard<'a, State> {
        if poll {
            self.changed
                .wait_timeout(state, GIVE_UP_CHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0
        } else {
            self.changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner)
        }
    }

    /// Wait for the whole build, until `give_up` (when there is one) says
    /// to stop, and return whether it finished. A build nobody runs or
    /// [scheduled](Self::schedule) is not waited for.
    pub fn wait(&self, give_up: Option<&dyn Fn() -> bool>) -> bool {
        if self.is_done() {
            return true;
        }
        let mut state = self.lock();
        while matches!(state.phase, Phase::Scheduled | Phase::Running) {
            if give_up.is_some_and(|give_up| give_up()) {
                return false;
            }
            state = self.wait_for_change(state, give_up.is_some());
        }
        true
    }

    /// Why the graph must not be written to: its data violates a
    /// constraint, or an index could not be built.
    pub fn failure(&self) -> Option<String> {
        let state = self.lock();
        if state.panicked {
            return Some("building the graph's indexes failed".into());
        }
        state.violation.as_ref().map(|(_, message)| message.clone())
    }

    /// Drop what is still queued. For a host that closes the graph: the
    /// indexes not built yet stay empty, so nothing may read it any more.
    pub fn stop(&self) {
        self.lock().queue.clear();
    }
}

impl InMemoryGraph {
    /// Build everything `deferred` holds now, on every core when the build
    /// allows. The pieces only read the records, and each files its result
    /// under its own lock. Fails with the first constraint (in registration
    /// order) the data violates.
    pub(super) fn run_deferred(&self, deferred: DeferredData) -> Result<(), String> {
        let build = IndexBuild::new(deferred);
        build.run_on(self);
        build.failure().map_or(Ok(()), Err)
    }

    /// [`Self::run_deferred`], unless the graph is so large that its
    /// indexes are better left to [`Self::index_build`].
    pub(super) fn run_or_keep_deferred(&mut self, deferred: DeferredData) -> Result<(), String> {
        let records = self.live_node_count + self.live_rel_count;
        let threads = cfg!(all(feature = "parallel", not(target_arch = "wasm32")));
        if !threads || records < BACKGROUND_MIN_RECORDS.load(Ordering::Relaxed) {
            return self.run_deferred(deferred);
        }
        self.index_build = Some(Arc::new(IndexBuild::new(deferred)));
        Ok(())
    }

    /// The indexes a restore left to build, when it did. The graph can be
    /// read meanwhile; whoever has it should run the build with
    /// [`IndexBuild::run_in_background`]. If nobody does, the first lookup
    /// that needs an index, or a clone, builds them all.
    pub fn index_build(&self) -> Option<&Arc<IndexBuild>> {
        self.index_build.as_ref()
    }

    /// Wait for the indexes a lookup reads: the pieces `wanted` picks.
    /// Returns `false` when the query gave up waiting: whatever the lookup
    /// then finds is discarded, but it must not build the index itself.
    #[inline]
    pub(super) fn await_index(&self, wanted: impl Fn(&Work) -> bool) -> bool {
        match self.index_build.as_ref().filter(|b| !b.is_done()) {
            Some(build) => build.wait_for(self, wanted, build.give_up.get().copied()),
            None => true,
        }
    }

    /// Wait for every index, however long it takes: the caller goes on to
    /// change the graph or its indexes.
    #[inline]
    pub(super) fn await_indexes(&self) {
        if let Some(build) = self.index_build.as_ref().filter(|b| !b.is_done()) {
            build.wait_for(self, |_| true, None);
        }
    }

    pub(super) fn await_sorted(&self, entity: StoredIndexEntity, label: &str, property: &str) {
        self.await_index(|work| work.is_sorted(entity, label, property));
    }

    fn build(
        &self,
        work: &Work,
        node_blocks: Option<&KeyBlocks>,
        rel_blocks: Option<&KeyBlocks>,
    ) -> Result<(), (usize, String)> {
        let validate = |at: usize, def: &ConstraintDefinition| {
            self.validate_existing_data_for_constraint(def)
                .map_err(|violation| {
                    let err = CreateConstraintError::DataViolation(violation.to_string());
                    (at, format!("constraint `{}`: {err}", def.name))
                })
        };
        match work {
            Work::Populate(def) => self.populate_index_data(def),
            Work::Hash(entity, key, checks) => {
                match entity {
                    StoredIndexEntity::Node => {
                        self.ensure_node_property_index_within(key, node_blocks)
                    }
                    StoredIndexEntity::Relationship => {
                        self.ensure_relationship_property_index_within(key, rel_blocks)
                    }
                }
                return checks
                    .iter()
                    .filter(|(_, def)| !self.index_satisfies_constraint(def))
                    .try_for_each(|(at, def)| validate(*at, def));
            }
            Work::Sorted(entity, label, key) => self.activate_sorted_scope(*entity, label, key),
            Work::Composite(entity, label, components) => {
                self.activate_composite_scope(*entity, label, components)
            }
            Work::Validate(at, def) => return validate(*at, def),
        }
        Ok(())
    }
}
