//! Cooperative query cancellation.
//!
//! Queries already carry an optional deadline that the executor checks at
//! operator boundaries and inside hot loops. Cancellation rides on that
//! mechanism instead of threading a second token through every operator:
//! a cancellable query is given a *unique* deadline instant, and cancelling
//! it records that instant in a small process-wide set. The deadline check
//! consults the set, so a cancelled query stops at its next check point on
//! whichever thread is running it (including parallel workers), and then
//! unwinds through the normal timeout path: the error propagates, WAL
//! transactions abort, and locks are released.
//!
//! The set is only consulted while at least one cancellation is pending,
//! so queries that never use cancellation pay one relaxed atomic load.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use web_time::Instant;

/// How far out an "untimed" cancellable deadline sits. Far enough that
/// it never fires as a timeout, near enough that `Instant` arithmetic
/// cannot overflow on any platform.
const NO_TIMEOUT: Duration = Duration::from_secs(60 * 60 * 24 * 365);

static PENDING: AtomicUsize = AtomicUsize::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Cancelled deadlines, each with the number of handles that cancelled
/// it: two handles can share a deadline value, and one dropping must not
/// forget the other's cancellation.
fn cancelled() -> &'static Mutex<HashMap<Instant, usize>> {
    static SET: OnceLock<Mutex<HashMap<Instant, usize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A deadline that can also be cancelled before it expires.
///
/// Pass [`Self::deadline`] wherever a query deadline is accepted. Call
/// [`Self::cancel`] from any thread to stop the query at its next check
/// point; it then fails exactly as if its deadline had passed. Dropping
/// the handle forgets the cancellation.
#[derive(Debug)]
pub struct CancellableDeadline {
    deadline: Instant,
    registered: bool,
}

impl CancellableDeadline {
    /// A deadline `timeout` from now (or effectively never when `None`)
    /// that can be cancelled early.
    pub fn new(timeout: Option<Duration>) -> Self {
        let base = Instant::now()
            .checked_add(timeout.unwrap_or(NO_TIMEOUT))
            .unwrap_or_else(Instant::now);
        // Offset by a per-handle count of nanoseconds so two queries that
        // start in the same instant never share a deadline value.
        let nudge = Duration::from_nanos(SEQ.fetch_add(1, Ordering::Relaxed) % 1_000_000);
        Self {
            deadline: base.checked_add(nudge).unwrap_or(base),
            registered: false,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Request cancellation. Idempotent.
    pub fn cancel(&mut self) {
        if self.registered {
            return;
        }
        let mut set = cancelled().lock().unwrap_or_else(|p| p.into_inner());
        let handles = set.entry(self.deadline).or_insert(0);
        if *handles == 0 {
            PENDING.fetch_add(1, Ordering::Release);
        }
        *handles += 1;
        self.registered = true;
    }

    pub fn is_cancelled(&self) -> bool {
        self.registered
    }
}

impl Drop for CancellableDeadline {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut set = cancelled().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(handles) = set.get_mut(&self.deadline) {
            *handles -= 1;
            if *handles == 0 {
                set.remove(&self.deadline);
                PENDING.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

/// Whether the query owning `deadline` has been cancelled.
#[inline]
pub(crate) fn is_cancelled(deadline: Instant) -> bool {
    if PENDING.load(Ordering::Acquire) == 0 {
        return false;
    }
    cancelled()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&deadline)
}

thread_local! {
    static ACTIVE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    /// Iterations of expression-level loops since the last clock read.
    static EVAL_TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Set once an expression-level check saw the active deadline pass
    /// (or its query cancelled). Sticky for the rest of the query on this
    /// thread so every enclosing loop unwinds at its next iteration.
    static EVAL_TRIPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Per-row deadline checks since the query started on this thread.
    static ROW_TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Per-row deadline checks between two clock reads. A clock read costs
/// about as much as producing a cheap row, so reading it on every row of a
/// scan cost 7-20%; every 64th row costs well under 1% and still notices a
/// deadline within microseconds.
const ROW_CHECK_STRIDE: u32 = 64;

/// Whether a per-row deadline check should read the clock now: on the
/// first check of a query and then every [`ROW_CHECK_STRIDE`] checks.
#[inline]
pub(crate) fn row_check_due() -> bool {
    ROW_TICK.with(|t| {
        let n = t.get();
        t.set(n.wrapping_add(1));
        n.is_multiple_of(ROW_CHECK_STRIDE)
    })
}

/// Expression-level loop iterations between two clock reads. One
/// iteration is at least a row clone plus a storage lookup, so 256 of them
/// cost tens of microseconds: the check stays far below 1% of the work
/// while a deadline is still noticed within a millisecond or so.
const EVAL_CHECK_STRIDE: u32 = 256;

/// Makes a query's deadline visible to everything that runs on this
/// thread while the query executes, including pull pipelines that
/// operators build lazily mid-query (`OPTIONAL MATCH`, `CALL {}`) and
/// buffered sub-executors. Executors enter one at each public entry
/// point; nesting keeps the outer deadline when the inner has none, and
/// dropping the scope restores whatever was active before.
///
/// Public for callers that pull a stream one row at a time across calls
/// (language bindings): entering a scope around the open and around each
/// pull makes the stream honour its deadline inside the pull, not only
/// between rows.
#[must_use = "the deadline is only active while the scope is alive"]
pub struct DeadlineScope {
    prev: Option<Instant>,
}

impl DeadlineScope {
    pub fn enter(deadline: Option<Instant>) -> Self {
        let prev = ACTIVE.with(|a| a.get());
        if prev.is_none() {
            // A new query on this thread: forget a trip left by the last,
            // and read the clock at its first check.
            EVAL_TRIPPED.with(|t| t.set(false));
            ROW_TICK.with(|t| t.set(0));
            EVAL_TICK.with(|t| t.set(0));
        }
        ACTIVE.with(|a| a.set(deadline.or(prev)));
        crate::eval::in_index::scope_enter();
        Self { prev }
    }
}

impl Drop for DeadlineScope {
    fn drop(&mut self) {
        let prev = self.prev;
        ACTIVE.with(|a| a.set(prev));
        crate::eval::in_index::scope_exit();
        if prev.is_none() {
            EVAL_TRIPPED.with(|t| t.set(false));
        }
    }
}

/// Cheap per-iteration check for loops that run inside one expression
/// evaluation (pattern and list comprehensions, `reduce`, list
/// quantifiers, pattern expansion). Those loops sit below every operator
/// boundary the pipeline checks, so without this a single `WHERE` could
/// run arbitrarily far past the query's deadline. Reads the clock every
/// [`EVAL_CHECK_STRIDE`] calls; once it fires it stays fired for the rest
/// of the query, and `eval_expr_result` then reports the timeout.
#[inline]
pub(crate) fn eval_deadline_hit() -> bool {
    if EVAL_TRIPPED.with(|t| t.get()) {
        return true;
    }
    let tick = EVAL_TICK.with(|t| {
        let n = t.get().wrapping_add(1);
        t.set(n);
        n
    });
    if !tick.is_multiple_of(EVAL_CHECK_STRIDE) {
        return false;
    }
    match active_deadline() {
        Some(deadline) if deadline_reached(deadline) => {
            EVAL_TRIPPED.with(|t| t.set(true));
            true
        }
        _ => false,
    }
}

/// Whether the deadline of the query running on this thread has passed
/// (or the query was cancelled), reading the clock now. For loops that
/// keep their own stride counter, and for a store whose lookup waits for
/// an index; marks the query tripped like [`eval_deadline_hit`], so what
/// was computed since does not reach the result.
pub fn active_deadline_passed() -> bool {
    match active_deadline() {
        Some(deadline) if deadline_reached(deadline) => {
            EVAL_TRIPPED.with(|t| t.set(true));
            true
        }
        _ => false,
    }
}

/// Whether an expression on this thread stopped early because the active
/// query's deadline passed: its value is incomplete and must not be used.
#[inline]
pub(crate) fn eval_tripped() -> bool {
    EVAL_TRIPPED.with(|t| t.get())
}

/// The deadline of the query currently executing on this thread, if any.
pub(crate) fn active_deadline() -> Option<Instant> {
    ACTIVE.with(|a| a.get())
}

/// True once `deadline` has passed or its query was cancelled.
#[inline]
pub fn deadline_reached(deadline: Instant) -> bool {
    Instant::now() >= deadline || is_cancelled(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_visible_and_forgotten_on_drop() {
        let mut a = CancellableDeadline::new(None);
        let b = CancellableDeadline::new(None);
        assert_ne!(a.deadline(), b.deadline());
        assert!(!deadline_reached(a.deadline()));
        a.cancel();
        assert!(deadline_reached(a.deadline()));
        assert!(!deadline_reached(b.deadline()));
        let d = a.deadline();
        drop(a);
        assert!(!is_cancelled(d));
    }

    #[test]
    fn handles_sharing_a_deadline_keep_each_others_cancellation() {
        let mut a = CancellableDeadline::new(None);
        let mut b = CancellableDeadline {
            deadline: a.deadline(),
            registered: false,
        };
        a.cancel();
        b.cancel();
        drop(b);
        assert!(deadline_reached(a.deadline()));
        let d = a.deadline();
        drop(a);
        assert!(!is_cancelled(d));
    }

    #[test]
    fn timeout_still_fires() {
        let a = CancellableDeadline::new(Some(Duration::ZERO));
        std::thread::sleep(Duration::from_millis(1));
        assert!(deadline_reached(a.deadline()));
    }
}
