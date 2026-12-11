//! The intent-write path: `update_spec` (invariant 2), `mark_deleted`
//! (invariant 6) and `nudge` — the three ways an object becomes due outside
//! its own schedule. None of them touch typed status (invariant 3), and none
//! touch `next_reconcile_at` on a generation change: `due_at` is generated
//! from `observed_generation < generation`, so advancing the generation
//! re-arms scheduling by construction, including un-parking a blocked
//! object.
//!
//! `wake_seq` is the row's mutation clock, monotonic for its whole lifetime:
//! every accepted mutation of any kind advances it. It never resets.
//!
//! All three writers lock the envelope first (the backend's lock: the row
//! under Postgres, the type directory under the file backend), so intent
//! writes serialize with each other and with completion. They WAIT on the
//! lock, which every framework path holds only for a few I/O-free steps.
//! Each one that changed the envelope wakes the store's workers after its
//! commit.
//!
//! `update_spec` is deliberately read-modify-write: the lock serializes
//! writers, but a writer that computes its row from a read taken BEFORE the
//! lock resurrects stale fields. Reading under the lock makes every mutation
//! a delta against the committed row.

use basable_core::BoxError;

use crate::backend::Backend;
use crate::error::Error;
use crate::model::Ref;
use crate::store::TypedStore;

impl<S, T, B> TypedStore<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// Accepts new desired state: locks the envelope, loads the current typed
    /// row, applies `mutate` to the spec, writes the result through the
    /// adapter, and advances the envelope in the same transaction —
    /// generation, `generation_changed_at`, wake fence, retry state reset —
    /// then, once committed, wakes the store's workers (invariant 2).
    ///
    /// `mutate` also sees the last committed status, by shared reference: a
    /// status-gated mutation (a CAS admitting an object only in a claimable
    /// phase) must decide under the same envelope lock as its write. It is
    /// synchronous on purpose — no I/O under the lock — and its error aborts
    /// the update with nothing written ([`Error::Mutate`]). The closure is
    /// serialized against completions, not against a running attempt: reject
    /// on status, but never assume it still holds after commit.
    ///
    /// Every call is new intent and unconditionally advances the generation
    /// (which also grants a fresh retry budget and re-arms a blocked object).
    /// A caller with nothing to change should `nudge` instead. Phase and
    /// `last_error` are left alone: they describe what was observed.
    pub async fn update_spec<F>(&self, r: &Ref, mutate: F) -> Result<(), Error>
    where
        F: FnOnce(&mut S, &T) -> Result<(), BoxError> + Send,
    {
        self.check_ref(r)?;
        self.inner.backend.update_spec(r, Box::new(mutate)).await?;
        self.inner.wakes.signal();
        Ok(())
    }

    /// Requests deletion: one-way, idempotent (invariant 6). The first call
    /// stamps `deleted_at` and advances the generation — teardown is new
    /// intent, immediately due, with a fresh retry budget, so the store's
    /// workers are woken — and returns `true`. Repeat calls change nothing,
    /// wake nobody and return `false`; the request already stands.
    /// [`Error::NotFound`] means the envelope is gone, which for a deletion
    /// caller usually reads as "teardown already finished".
    pub async fn mark_deleted(&self, r: &Ref) -> Result<bool, Error> {
        self.check_ref(r)?;
        let stamped = self.inner.backend.mark_deleted(r).await?;
        if stamped {
            self.inner.wakes.signal();
        }
        Ok(stamped)
    }

    /// Makes an object due now without inventing intent: wake fence
    /// advanced, schedule pulled forward, generation untouched, the store's
    /// workers woken once committed. A nudged blocked object gets exactly
    /// one fresh attempt (its exhausted retry budget stands), so nudging
    /// cannot turn a poison object into a hot loop. A deleting object may
    /// be nudged: teardown is live work.
    pub async fn nudge(&self, r: &Ref) -> Result<(), Error> {
        self.check_ref(r)?;
        self.inner.backend.nudge(r).await?;
        self.inner.wakes.signal();
        Ok(())
    }
}
