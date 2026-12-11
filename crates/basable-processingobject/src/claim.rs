//! The claim path (invariant 4): `claim_batch` takes an exclusive, leased
//! claim on a batch of due objects, and [`Claim`] is the attempt's authority
//! handle that heartbeats extend and completion fences against.
//!
//! Authority rests on two clocks, and both are needed:
//!
//! - The STORED lease (`lease_expires_at`, on the backend's clock) exists
//!   for successors: once it
//!   expires, another replica adopts the row by replacing the token through
//!   ordinary claiming. It cannot protect against the holder itself — a
//!   paused process resumes and writes without consulting the database.
//! - The LOCAL ownership proof ([`Deadline`]) exists for the holder: it is
//!   measured from a reading taken BEFORE the claim was sent, so it always
//!   expires no later than the database lease, and it is held against both
//!   the monotonic and the wall clock. A holder that cannot prove its lease
//!   is still running self-fences without any database round trip.
//!
//! Only the token is authority. Lease expiry never fences the holder by
//! itself (the successor's token replacement does), and the local proof
//! never grants anything (it only revokes).
//!
//! The scan takes disjoint batches across replicas (Postgres: `FOR UPDATE
//! SKIP LOCKED`; the file backend: the type directory's lock), ordered by how overdue work is with `last_reconciled_at` as the
//! fairness key. Adopting an expired claim bumps that key in the same
//! statement: a poison object that repeatedly kills its holder rotates to
//! the back of the queue.
//!
//! There is deliberately no release: a claim ends by completion or by lease
//! expiry. Crash, shutdown mid-attempt and lost completion all converge on
//! the same path, so there is one abandonment mechanism, not two.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use basable_core::Deadline;
use basable_externaleffect::Owner;
use uuid::Uuid;

use crate::backend::{Backend, Claimed};
use crate::decl::WorkerConfig;
use crate::error::Error;
use crate::model::{Object, Ref};
use crate::store::TypedStore;

/// The claim lease: how long the database lease, and the local proof
/// measured from before the request, run from a claim, a heartbeat or a
/// `write_status`. It is short and independent of `attempt_timeout`. The
/// worker heartbeats every [`HEARTBEAT_INTERVAL`] for as long as an attempt
/// runs, so a long attempt stays owned, while a holder that dies without
/// completing (a crash, an OOM kill, a lost node) releases its objects
/// within one lease rather than one attempt budget. Until 2026-10-22 the
/// lease was `attempt_timeout` + 30s, renewed in full.
///
/// Two missed heartbeats still leave a beat of margin, and the completion
/// fits in what is left after the last one.
pub const LEASE: Duration = Duration::from_secs(90);

/// The worker's heartbeat cadence, and the bound on one heartbeat: a stalled
/// one gives way to the next tick instead of holding the pump until the
/// proof runs out.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(LEASE.as_secs() / 3);

/// The attempt's lease: the token, the local proof, and the sticky closed
/// flag. Shared between the claim and the [`LeaseHandle`] a worker
/// heartbeats with while the reconciler holds the claim.
pub(crate) struct Lease {
    pub(crate) token: Uuid,
    proof: Mutex<Option<Deadline>>,
    closed: AtomicBool,
}

impl Lease {
    fn new(token: Uuid, proof: Deadline) -> Lease {
        Lease {
            token,
            proof: Mutex::new(Some(proof)),
            closed: AtomicBool::new(false),
        }
    }

    /// The local self-fence (invariant 4): every authoritative write calls
    /// it before touching the database. Once the proof lapses or the claim
    /// is closed, the claim is dead for good — [`Error::Fenced`],
    /// permanently. Closing is sticky: a concurrent heartbeat landing
    /// afterwards cannot resurrect a closed claim.
    pub(crate) fn require_proof(&self) -> Result<(), Error> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Fenced);
        }
        let live = self.proof().is_some_and(|d| d.is_live());
        if !live {
            self.close();
            return Err(Error::Fenced);
        }
        Ok(())
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    pub(crate) fn proof(&self) -> Option<Deadline> {
        *self.proof.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Extends the proof to `next`. The sticky closed flag keeps a closed
    /// claim dead regardless of this store.
    pub(crate) fn extend(&self, next: Deadline) {
        *self.proof.lock().unwrap_or_else(|p| p.into_inner()) = Some(next);
    }
}

/// One attempt's authority over one object: the claim-time snapshot plus
/// the token minted for this attempt. Created only by
/// [`TypedStore::claim_batch`] and consumed by [`Claim::complete`].
pub struct Claim<S, T, B> {
    /// The claim-time snapshot: the envelope (including the generation and
    /// wake sequence this attempt is fenced to) plus typed spec and status,
    /// all read under the claim transaction's locks. `write_status`
    /// advances `object.status`.
    pub object: Object<S, T>,
    pub(crate) store: TypedStore<S, T, B>,
    pub(crate) lease: Arc<Lease>,
    pub(crate) cfg: WorkerConfig,
    pub(crate) adopted: bool,
}

/// The heartbeat half of a claim, cloneable so a worker can extend the
/// lease on a ticker while the reconciler holds the claim itself.
#[derive(Clone)]
pub struct LeaseHandle {
    lease: Arc<Lease>,
    beat: Arc<dyn Beat>,
    id: Uuid,
}

/// The backend's heartbeat, type-erased so a [`LeaseHandle`] names no
/// spec, status or backend type.
trait Beat: Send + Sync + 'static {
    fn beat(
        &self,
        id: Uuid,
        token: Uuid,
        lease: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + '_>>;
}

impl<S, T, B> Beat for TypedStore<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    fn beat(
        &self,
        id: Uuid,
        token: Uuid,
        lease: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + '_>> {
        Box::pin(self.inner.backend.heartbeat(id, token, lease))
    }
}

impl LeaseHandle {
    /// Extends the claim's database lease and local ownership proof to one
    /// [`LEASE`] from now. A worker calls it every [`HEARTBEAT_INTERVAL`]
    /// (a third of the lease) while the attempt runs, each call bounded by
    /// that interval.
    ///
    /// `Ok`: the lease was extended and the proof now ends one lease after
    /// the instant just before the request was sent. [`Error::Fenced`]:
    /// permanent — the token no longer matches (a successor adopted the
    /// object) or the proof already lapsed; the claim is closed for good.
    /// Anything else is transient: the claim stays open and the worker tries
    /// again next tick; the proof keeps counting down through the outage,
    /// so persistent failure converges on self-fencing by itself.
    pub async fn heartbeat(&self) -> Result<(), Error> {
        self.lease.require_proof()?;
        let pre_send = Deadline::after(LEASE);
        let held = self.beat.beat(self.id, self.lease.token, LEASE).await?;
        if !held {
            self.lease.close();
            return Err(Error::Fenced);
        }
        self.lease.extend(pre_send);
        Ok(())
    }

    /// The local ownership proof's horizon, `None` once fenced.
    pub fn ownership_deadline(&self) -> Option<Deadline> {
        if self.lease.closed.load(Ordering::SeqCst) {
            return None;
        }
        self.lease.proof()
    }
}

/// A claim is the effect owner (`basable-externaleffect`'s `Owner`): its
/// local ownership proof fences every remote effect the reconciler
/// dispatches through it, and a fenced claim answers `None`.
impl<S, T, B> Owner for Claim<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    fn ownership_deadline(&self) -> Option<Deadline> {
        Claim::ownership_deadline(self)
    }
}

/// The heartbeat handle proves ownership exactly as its claim does.
impl Owner for LeaseHandle {
    fn ownership_deadline(&self) -> Option<Deadline> {
        LeaseHandle::ownership_deadline(self)
    }
}

impl<S, T, B> Claim<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// The claimed object's reference.
    pub fn r#ref(&self) -> Ref {
        self.store.r#ref(self.object.id)
    }

    /// Whether this claim replaced a predecessor's expired lease (a
    /// takeover) rather than claiming an unclaimed object. Successors use
    /// it to avoid charging a predecessor's stall against wall-clock budgets
    /// they anchor in typed status.
    pub fn adopted(&self) -> bool {
        self.adopted
    }

    /// The local ownership proof's horizon: the instant after which this
    /// process can no longer prove its database lease is still running.
    /// Heartbeats extend it; `None` once fenced.
    pub fn ownership_deadline(&self) -> Option<Deadline> {
        self.lease_handle().ownership_deadline()
    }

    /// The heartbeat handle, for a worker to extend the lease concurrently
    /// with the attempt.
    pub fn lease_handle(&self) -> LeaseHandle {
        LeaseHandle {
            lease: Arc::clone(&self.lease),
            beat: Arc::new(self.store.clone()),
            id: self.object.id,
        }
    }

    /// [`LeaseHandle::heartbeat`].
    pub async fn heartbeat(&self) -> Result<(), Error> {
        self.lease_handle().heartbeat().await
    }

    /// The worker policy this claim was taken under.
    pub fn config(&self) -> &WorkerConfig {
        &self.cfg
    }
}

impl<S, T, B> TypedStore<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// Claims up to `cfg.batch_size` due objects and returns their claim
    /// handles with claim-time snapshots. Objects are due when `due_at` has
    /// passed and they are unclaimed or their previous holder's lease has
    /// expired (adoption). Parked objects are not due by construction;
    /// deleting objects claim like any other — teardown is ordinary work.
    ///
    /// The whole batch is one step of the backend: tokens minted, leases
    /// stamped and the typed rows read under the same lock, so the snapshot
    /// cannot be torn. Competing replicas take disjoint batches. A batch
    /// whose commit acknowledgement is lost needs no repair: if it landed,
    /// the claims expire unheartbeaten and are adopted.
    pub async fn claim_batch(&self, cfg: WorkerConfig) -> Result<Vec<Claim<S, T, B>>, Error> {
        let cfg = cfg.validated()?;
        let name = self.inner.name;

        // The local proof is measured from BEFORE any backend work, so it
        // can only underestimate the stored lease, never outlive it.
        let proof = Deadline::after(LEASE);
        let claimed = self.inner.backend.claim_due(&cfg, LEASE).await?;

        let mut claims = Vec::with_capacity(claimed.len());
        for Claimed {
            object,
            token,
            adopted,
        } in claimed
        {
            // Logged only after the backend made the adoption real. An
            // adoption means a predecessor crashed, stalled past its lease,
            // or lost its completion — the single most diagnostic event
            // when reconstructing repeated work.
            if adopted {
                tracing::warn!(
                    processing_object_type = name,
                    id = %object.id,
                    "adopted expired processing object claim — the previous holder never completed"
                );
            }
            claims.push(Claim {
                object,
                store: self.clone(),
                lease: Arc::new(Lease::new(token, proof)),
                cfg: cfg.clone(),
                adopted,
            });
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_fences_once_and_stays_fenced() {
        let lease = Lease::new(Uuid::new_v4(), Deadline::after(Duration::from_secs(60)));
        assert!(lease.require_proof().is_ok());
        lease.close();
        assert!(matches!(lease.require_proof(), Err(Error::Fenced)));
        // A later extension cannot resurrect it.
        lease.extend(Deadline::after(Duration::from_secs(60)));
        assert!(matches!(lease.require_proof(), Err(Error::Fenced)));

        let lapsed = Lease::new(Uuid::new_v4(), Deadline::after(Duration::ZERO));
        std::thread::sleep(Duration::from_millis(2));
        assert!(matches!(lapsed.require_proof(), Err(Error::Fenced)));
    }
}
