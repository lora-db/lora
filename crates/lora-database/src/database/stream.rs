//! Streaming entry points on [`Database<InMemoryGraph>`].
//!
//! The actual [`QueryStream`] type and its three cursor variants live
//! in [`crate::stream`]; this module owns the *opening* of those
//! streams from a `Database` — including the read/mutating shape
//! split, the hidden auto-commit transaction wrapping for mutating
//! queries, and the `unsafe` `'static`-lifetime escape hatch used by
//! language bindings.
//!
//! [`Database::begin_transaction`] also lives here because the
//! mutating-stream path uses it as the hidden auto-commit transaction
//! origin.

use std::collections::BTreeMap;
use std::sync::{Arc, TryLockError};
use web_time::Instant;

use anyhow::Result;
use lora_executor::{classify_stream, compiled_result_columns, LoraValue, StreamShape};
use lora_store::InMemoryGraph;

use crate::database::Database;
use crate::error::LoraError;
use crate::stream::{AutoCommitGuard, LiveCursor, QueryStream};
use crate::transaction::{LiveStoreGuard, Transaction, TransactionMode, WriteLease};

impl Database<InMemoryGraph> {
    /// Start an explicit transaction.
    ///
    /// Read-only transactions hold a shared read lock for their
    /// lifetime; read-write transactions hold the write lock. The
    /// staging clone is **lazy** — it only happens when a
    /// [`TransactionMode::ReadWrite`] transaction sees its first
    /// mutating statement. Materialized read-only statements run
    /// straight against the live graph; tx-bound streams may still
    /// clone so their cursors can own a stable view. ReadWrite
    /// transactions that perform only materialized reads (or commit
    /// empty) pay nothing for staging.
    pub fn begin_transaction(&self, mode: TransactionMode) -> Result<Transaction<'_>, LoraError> {
        self.begin_transaction_deadline(mode, None)
    }

    /// [`Self::begin_transaction`], giving up with a timeout when a
    /// read-write transaction does not get the writer lock by `deadline`.
    /// A read-only transaction never waits.
    pub fn begin_transaction_deadline(
        &self,
        mode: TransactionMode,
        deadline: Option<Instant>,
    ) -> Result<Transaction<'_>, LoraError> {
        let live = match mode {
            TransactionMode::ReadOnly => LiveStoreGuard::Read(self.store.load_full()),
            TransactionMode::ReadWrite => {
                self.await_indexes(deadline)
                    .map_err(LoraError::from_anyhow)?;
                // Acquire the writer lock — writers serialize, but we
                // do NOT clone the graph yet. Staging is lazy: the
                // working copy is built only when the first mutating
                // statement runs. This keeps a `begin_transaction →
                // commit` round trip with no mutations cheap (matches
                // the previous RwLock-based behavior).
                let lock = match deadline {
                    None => self
                        .writer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                    Some(deadline) => loop {
                        match self.writer.try_lock() {
                            Ok(lock) => break lock,
                            Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                            Err(TryLockError::WouldBlock)
                                if lora_executor::cancel::deadline_reached(deadline) =>
                            {
                                return Err(lora_executor::ExecutorError::WriterLockTimeout.into());
                            }
                            Err(TryLockError::WouldBlock) => {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                    },
                };
                let snapshot = self.store.load_full();
                LiveStoreGuard::Write(WriteLease {
                    _writer_lock: lock,
                    store: self.store.clone(),
                    snapshot,
                })
            }
        };
        Ok(Transaction::new(
            live,
            self.wal.clone(),
            self.snapshots.clone(),
            self.changes.clone(),
            mode,
        ))
    }

    /// Execute a query and return an owning row stream.
    pub fn stream(&self, query: &str) -> Result<QueryStream<'_>, LoraError> {
        self.stream_with_params(query, BTreeMap::new())
    }

    /// Execute a parameterised query and return an owning row stream.
    ///
    /// The compiled plan is classified at open time. Read-only
    /// queries run directly off the live store and yield a
    /// buffered cursor with plan-derived columns. Mutating queries
    /// are routed through a hidden read-write [`Transaction`]:
    /// full cursor exhaustion calls `tx.commit` (publishing staged
    /// changes and replaying the tx-local WAL buffer); a premature
    /// drop or any error from `next_row` calls `tx.rollback` so
    /// the live store and the WAL stay untouched. A caller that reads
    /// ahead uses [`QueryStream::pull`], which does not commit at the
    /// end, and commits with [`QueryStream::finish`].
    pub fn stream_with_params(
        &self,
        query: &str,
        params: BTreeMap<String, LoraValue>,
    ) -> Result<QueryStream<'_>, LoraError> {
        lora_ast::stack::guard(|| self.stream_with_params_inner(query, params))
    }

    fn stream_with_params_inner(
        &self,
        query: &str,
        mut params: BTreeMap<String, LoraValue>,
    ) -> Result<QueryStream<'_>, LoraError> {
        super::check_parameter_values(&mut params)?;
        // Classify by fetching (or compiling once into) the plan cache. The
        // mutating branch hands the same `Arc<CompiledQuery>` straight to
        // the hidden transaction, so we no longer recompile against the
        // staged graph — and the read-only branch reuses the cached plan
        // for every subsequent stream.
        let (store_guard, store_epoch) = self.read_store_with_epoch_deadline(None)?;
        let compiled_arc = self.compile_query_cached(query, &*store_guard, store_epoch, &params)?;
        super::compile::ensure_parameters(&compiled_arc, &params)?;
        let columns = compiled_result_columns(&compiled_arc);
        let shape = classify_stream(&compiled_arc);
        // Release the analyzer's lock before either branch
        // re-acquires (read-only path keeps it; mutating path
        // delegates to begin_transaction which takes its own).
        drop(store_guard);

        match shape {
            StreamShape::ReadOnly => {
                // True pull-shaped streaming. `LiveCursor` holds
                // the live store lock and the cursor that
                // borrows from it; its `Drop` releases them in
                // the right order so the caller observes pure
                // pull semantics with no intermediate
                // materialization.
                let compiled = (*compiled_arc).clone();
                let live = LiveCursor::open(self.store.clone(), compiled, params)?;
                Ok(QueryStream::live(live, columns))
            }
            StreamShape::Mutating => {
                // Hidden auto-commit transaction. The transaction
                // owns staging, the buffering recorder, savepoint
                // management, and the WAL replay-on-commit logic;
                // we just pick commit-on-exhaustion vs
                // rollback-on-drop based on cursor state.
                //
                // The cursor returned by `open_streaming_compiled_autocommit`
                // may be a real per-row `StreamingWriteCursor`,
                // a mutable UNION cursor, or a buffered leaf for
                // operators that still need full materialization.
                // Either way the AutoCommit guard's
                // drop/exhaustion semantics are identical. The
                // compiled plan is already wrapped in an `Arc` so
                // the cursor's `'static` borrows into it remain
                // valid for the cursor's lifetime.
                let mut tx = self.begin_transaction(TransactionMode::ReadWrite)?;
                let cursor =
                    match tx.open_streaming_compiled_autocommit(compiled_arc.clone(), params) {
                        Ok(c) => c,
                        Err(err) => {
                            // Tx rolls back implicitly on drop here.
                            return Err(err.into());
                        }
                    };
                let guard = AutoCommitGuard {
                    tx: Some(tx),
                    finalized: false,
                };
                Ok(QueryStream::auto_commit(cursor, columns, guard))
            }
        }
    }

    /// Begin a transaction that does not borrow the database handle.
    ///
    /// # Safety
    ///
    /// The transaction holds lock guards that borrow from the database's
    /// internal locks. The caller must keep this exact `Arc` alive until
    /// the transaction is committed, rolled back or dropped, and must not
    /// move it to another thread while it holds the writer lock (the guard
    /// is not `Send`). Intended for language bindings that run one
    /// interactive transaction on a dedicated thread next to its `Arc`.
    pub unsafe fn begin_transaction_owned(
        self: &Arc<Self>,
        mode: TransactionMode,
    ) -> Result<Transaction<'static>, LoraError> {
        self.begin_transaction_owned_deadline(mode, None)
    }

    /// [`Self::begin_transaction_owned`] with the deadline of
    /// [`Self::begin_transaction_deadline`].
    ///
    /// # Safety
    ///
    /// As for [`Self::begin_transaction_owned`].
    pub unsafe fn begin_transaction_owned_deadline(
        self: &Arc<Self>,
        mode: TransactionMode,
        deadline: Option<Instant>,
    ) -> Result<Transaction<'static>, LoraError> {
        let tx = self.begin_transaction_deadline(mode, deadline)?;
        Ok(std::mem::transmute::<Transaction<'_>, Transaction<'static>>(tx))
    }

    /// Open a stream whose lifetime can be carried by an outer owner that
    /// also retains an `Arc<Database>`.
    ///
    /// # Safety
    ///
    /// The returned stream may contain lock guards that borrow from the
    /// database's internal `RwLock`. The caller must keep this exact `Arc`
    /// alive until the stream is dropped. This is intended for language
    /// bindings that store both the `Arc<Database>` and the `QueryStream` in
    /// the same opaque stream handle.
    pub unsafe fn stream_with_params_owned(
        self: &Arc<Self>,
        query: &str,
        params: BTreeMap<String, LoraValue>,
    ) -> Result<QueryStream<'static>, LoraError> {
        let stream = self.stream_with_params(query, params)?;
        Ok(std::mem::transmute::<QueryStream<'_>, QueryStream<'static>>(stream))
    }
}
