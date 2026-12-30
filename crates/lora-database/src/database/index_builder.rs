//! Builds the indexes an open left for later, behind the first queries.
//!
//! The store keeps track of what is built and lets a lookup wait for the
//! index it needs (see [`lora_store::IndexBuild`]). This runs that build on
//! a thread, holds writers back until it is done, and ends it when the
//! database is dropped.

use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use web_time::Instant;

use lora_store::{InMemoryGraph, IndexBuild};

use crate::error::{LoraError, LoraErrorCode};
use crate::live_store::LiveStore;

pub(crate) struct IndexBuilder {
    build: Arc<IndexBuild>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl IndexBuilder {
    /// Start building the indexes `store`'s graph was restored without.
    /// `None` when it has them all.
    pub(crate) fn start(store: &Arc<LiveStore<InMemoryGraph>>) -> Option<Self> {
        let graph = store.load_full();
        let build = graph.index_build().filter(|b| !b.is_done())?.clone();
        build.schedule(lora_executor::cancel::active_deadline_passed);
        let run = {
            let (build, store, graph) = (build.clone(), store.clone(), graph.clone());
            move || {
                build.run_in_background(graph);
                // The planner's statistics on list elements come from the
                // indexes: plans made without them are made again.
                store.bump_epoch();
                if let Some(failure) = build.failure() {
                    tracing::error!(
                        error = %failure,
                        "the loaded graph cannot be written to: its indexes did not build \
                         or its data violates a constraint"
                    );
                }
                drop(store);
                // A build frees about as much as the indexes hold.
                crate::release_memory::release_free_memory();
            }
        };
        let thread = std::thread::Builder::new()
            .name("lora-indexes".into())
            .spawn(run);
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(err) => {
                tracing::warn!(error = %err, "could not start the index thread; building now");
                build.run_in_background(graph);
                None
            }
        };
        Some(Self {
            build,
            thread: Mutex::new(thread),
        })
    }

    /// Hold a write until every index is built: it must maintain them, and
    /// check uniqueness against them. Returns whether they were before
    /// `deadline` passed or its query was cancelled. Call without the writer lock.
    pub(crate) fn wait(&self, deadline: Option<Instant>) -> bool {
        match deadline {
            None => self.build.wait(None),
            Some(at) => self
                .build
                .wait(Some(&|| lora_executor::cancel::deadline_reached(at))),
        }
    }

    /// Fails when the graph must not be written to.
    pub(crate) fn check(&self) -> Result<(), LoraError> {
        match self.build.failure() {
            None => Ok(()),
            Some(failure) => Err(LoraError::new(
                LoraErrorCode::SnapshotCodec,
                format!(
                    "the database was loaded from a damaged snapshot and is read-only: {failure}"
                ),
            )),
        }
    }

    /// End the build. With `abandon`, the indexes not started yet are left
    /// out, so nothing may read the graph any more.
    pub(crate) fn finish(&self, abandon: bool) {
        if abandon {
            self.build.stop();
        }
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}
