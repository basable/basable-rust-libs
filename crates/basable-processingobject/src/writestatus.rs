//! The mid-attempt half of invariant 3: a fenced status write that does NOT
//! end the attempt. Completion remains the only path that settles the
//! envelope; this one writes typed status under the same authority and
//! touches nothing else.
//!
//! It exists for exactly one pattern completion cannot express: a write
//! that must be durable BEFORE a remote effect goes out, made by the SAME
//! attempt that then sends it — declare-before-I/O. Split across two passes
//! the sender cannot tell "declared, nobody has sent" from "a predecessor
//! sent and died". Written mid-attempt, the writer knows in memory that
//! nothing has gone out yet, and every OTHER attempt that finds the marker
//! on claim treats the effect as possibly sent and resolves instead of
//! re-sending. Everything else — durable phase checkpoints,
//! persist-then-act — stays `Outcome::requeue_now(status)`.

use basable_core::Deadline;

use crate::backend::Backend;
use crate::claim::{Claim, LEASE};
use crate::error::Error;

impl<S, T, B> Claim<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// Writes typed status now, under exact claim authority, without
    /// completing the attempt: locks the envelope, re-proves local
    /// ownership, compares the claim token, writes the whole status row
    /// through the adapter, extends the lease (a heartbeat for free) and
    /// commits. Scheduling, observed generation, attempts, phase and
    /// `last_error` are untouched.
    ///
    /// `Ok`: the status is durable and `object.status` now holds it, so a
    /// completion derived from it carries the write. [`Error::Fenced`]:
    /// permanent, nothing written, the claim closed — a successor holds the
    /// object (or the envelope is gone). A commit-unknown error
    /// ([`Error::is_commit_unknown`]): the write
    /// may or may not have landed; the claim stays open and the caller
    /// decides (for the declare pattern the safe verdict is the same either
    /// way: do not send, return `Retry`). Any other error: nothing landed
    /// and the claim stays open.
    ///
    /// A superseded or woken attempt still writes: an outstanding-effect
    /// marker is orthogonal to intent, and the completion will leave the
    /// object due now as it always does.
    pub async fn write_status(&mut self, status: T) -> Result<(), Error> {
        self.lease.require_proof()?;
        let r = self.r#ref();
        // The local proof is measured from before the step, so the extended
        // stored lease can only outlast it.
        let pre_send = Deadline::after(LEASE);
        let lease = &self.lease;
        let written = self
            .store
            .inner
            .backend
            .write_status(&r, lease.token, &status, LEASE, &|| lease.require_proof())
            .await?;
        if !written {
            self.lease.close();
            return Err(Error::Fenced);
        }
        self.object.status = status;
        self.lease.extend(pre_send);
        Ok(())
    }
}
