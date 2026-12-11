//! The storage contract: what a [`crate::TypedStore`] needs from the place
//! its objects live. The framework's logic — the store's validation, the
//! claim and its local proof, the resolution of a verdict, the worker —
//! is written once against [`Backend`]; a backend owns only how a step is
//! made atomic and durable, and the clock its timestamps come from.
//!
//! Two backends implement it, both in this crate (the trait is sealed):
//! [`crate::postgres::Postgres`], the default, over a nanoservice's
//! partition, and [`crate::fs::Fs`], one JSON file per object under a
//! directory, for a single host. Each one keeps every invariant by its own
//! means: Postgres by transactions, row locks and its constraints; the file
//! backend by one lock per type directory, one file per object (envelope,
//! spec and status together, so a rename commits all three) and checks in
//! code where Postgres has a constraint.
//!
//! Three rules every method keeps, whatever the backend:
//!
//! - **The backend owns the clock.** Leases are passed as durations and
//!   every timestamp is the backend's own reading; the caller's local proof
//!   ([`basable_core::Deadline`]) is taken before the call, so it can only
//!   end before the stored lease (invariant 4).
//! - **The fence is the claim token.** A status write or a completion lands
//!   only while the stored token is the attempt's; generation and wake
//!   sequence are read under the lock and decide what a completion settles,
//!   never whether it lands (invariant 3).
//! - **Nothing remote runs under the lock** (invariant 7): a method locks,
//!   reads, writes and releases with no other I/O in between, and a
//!   [`CompletionTx`] holds its lock only across its own steps.

use std::future::Future;
use std::time::Duration;

use basable_core::BoxError;
use basable_core::labels::Labels;
use uuid::Uuid;

use crate::complete::SharedError;
use crate::decl::WorkerConfig;
use crate::error::Error;
use crate::list::{ListQuery, Page};
#[cfg(feature = "postgres")]
use crate::model::Row;
use crate::model::{Meta, NamespacedName, Object, Phase, Ref};

mod sealed {
    /// Only this crate's backends implement [`super::Backend`].
    pub trait Sealed {}
}

pub(crate) use sealed::Sealed;

/// The closure of an `update_spec`: edits the committed spec, sees the
/// committed status, and refuses the mutation with an error.
pub type Mutate<'a, S, T> = Box<dyn FnOnce(&mut S, &T) -> Result<(), BoxError> + Send + 'a>;

/// The identity and intent of an object about to be created, validated by
/// the store.
#[derive(Debug, Clone, Copy)]
pub struct NewObject<'a, S, T> {
    /// The object.
    pub r: &'a Ref,
    /// Its public id, derived from the id by the store.
    pub external_id: &'a str,
    /// Its immutable identity.
    pub name: &'a NamespacedName,
    /// Its immutable labels; empty means none.
    pub labels: &'a Labels,
    /// The first spec.
    pub spec: &'a S,
    /// The first status.
    pub status: &'a T,
}

/// What a create found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// The object is new: envelope, spec and status landed together.
    Inserted,
    /// The id existed with the same identity and labels and is not
    /// deleting: an earlier attempt's commit landed and this one adopts it.
    Adopted,
}

/// One object a claim scan took: its post-claim snapshot, the token minted
/// for the attempt, and whether it replaced an expired lease.
#[derive(Debug)]
pub struct Claimed<S, T> {
    /// The claim-time snapshot.
    pub object: Object<S, T>,
    /// The attempt's token, the only claim authority.
    pub token: Uuid,
    /// Whether a predecessor's expired lease was replaced.
    pub adopted: bool,
}

/// The envelope under a completion's lock.
#[derive(Debug, Clone)]
pub struct Locked {
    /// The current envelope.
    pub meta: Meta,
    /// The current claim token.
    pub token: Option<Uuid>,
}

/// How a status write inside a completion went.
#[derive(Debug)]
pub enum StatusWrite {
    /// Written.
    Written,
    /// Refused deterministically by a constraint and rolled back to before
    /// the write; the completion goes on as a `Retry` with this cause.
    Rejected(SharedError),
}

/// The envelope bookkeeping a completion commits: retry state, schedule
/// shape, and optionally phase and `last_error` — `None` leaves both
/// untouched (the superseded or woken shape).
#[derive(Debug, Clone)]
pub struct Settle {
    /// The phase to store, or `None` to keep it.
    pub phase: Option<Phase>,
    /// The consecutive failed attempts.
    pub attempts: i32,
    /// The cause for `last_error`, bounded by the store; written only with a
    /// phase.
    pub last_error: Option<String>,
    /// Due at once.
    pub due_now: bool,
    /// Out of scheduling until new intent or a nudge.
    pub parked: bool,
    /// Due after this delay, unless `due_now` or `parked`.
    pub delay: Duration,
    /// The claim-time generation, which `observed_generation` rises to.
    pub generation: i64,
}

impl Settle {
    /// When the settled envelope is due again: at once, never, or after the
    /// delay, in that precedence.
    pub fn next_pass(&self) -> Option<Duration> {
        if self.due_now {
            Some(Duration::ZERO)
        } else if self.parked {
            None
        } else {
            Some(self.delay)
        }
    }
}

/// The storage of one processing-object type. Every method is one atomic
/// step against the backend; the store calls them and wakes its workers
/// after a step that made an object due.
pub trait Backend<S, T>: Sealed + Send + Sync + 'static {
    /// A completion's transaction: the envelope locked from [`lock`] to
    /// [`commit`] (or drop, which rolls back).
    ///
    /// [`lock`]: CompletionTx::lock
    /// [`commit`]: CompletionTx::commit
    type Completion<'a>: CompletionTx<S, T> + Send + 'a
    where
        Self: 'a;

    /// Inserts envelope, spec and status in one step, or adopts the id
    /// when it exists with the same identity and labels. A live object of
    /// the type holding the name is [`Error::NameTaken`]; an existing id
    /// that is deleting is [`Error::Deleting`]; an existing id with another
    /// identity or labels is [`Error::InvalidConfig`].
    fn create(
        &self,
        new: NewObject<'_, S, T>,
    ) -> impl Future<Output = Result<Created, Error>> + Send;

    /// Locks the envelope, refuses a deleting object ([`Error::Deleting`]),
    /// applies `mutate` to the committed spec with the committed status,
    /// writes the spec, and advances generation, `generation_changed_at`
    /// and `wake_seq` and resets `attempts`, in one step (invariant 2).
    fn update_spec<'a>(
        &'a self,
        r: &'a Ref,
        mutate: Mutate<'a, S, T>,
    ) -> impl Future<Output = Result<(), Error>> + Send + 'a;

    /// Stamps `deleted_at` and advances the generation like a spec change;
    /// `false` when it was already stamped, which changes nothing.
    fn mark_deleted(&self, r: &Ref) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Advances `wake_seq` and pulls the schedule to now at the latest.
    fn nudge(&self, r: &Ref) -> impl Future<Output = Result<(), Error>> + Send;

    /// The objects for `ids` that exist, in input order, from one snapshot.
    fn read_many(
        &self,
        ids: &[Uuid],
    ) -> impl Future<Output = Result<Vec<Object<S, T>>, Error>> + Send;

    /// One page of a validated query, newest first by `(created_at, id)`,
    /// from one snapshot, with the exact next cursor.
    fn list(&self, q: &ListQuery) -> impl Future<Output = Result<Page<S, T>, Error>> + Send;

    /// Claims up to `cfg.batch_size` due objects matching
    /// `cfg.label_selector`: unclaimed or with an expired lease, in the
    /// order `due_at, last_reconciled_at NULLS FIRST, id`. Each gets a fresh
    /// token and a lease of `lease` from the backend's clock; an adopted
    /// one also gets `last_reconciled_at` moved to now, so a poison object
    /// rotates behind healthy work (invariant 4).
    fn claim_due(
        &self,
        cfg: &WorkerConfig,
        lease: Duration,
    ) -> impl Future<Output = Result<Vec<Claimed<S, T>>, Error>> + Send;

    /// Extends the lease of `id` to `lease` from now while `token` holds it;
    /// `false` when it no longer does.
    fn heartbeat(
        &self,
        id: Uuid,
        token: Uuid,
        lease: Duration,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Writes the status of `r` and extends the lease to `lease` from now
    /// while `token` holds it; `false` when it no longer does (or the
    /// object is gone), with nothing written. `proof` is the attempt's local
    /// ownership check, called under the lock before the token is compared:
    /// a lock wait can outlast the proof, and its error ends the step with
    /// nothing written.
    fn write_status(
        &self,
        r: &Ref,
        token: Uuid,
        status: &T,
        lease: Duration,
        proof: &(dyn Fn() -> Result<(), Error> + Send + Sync),
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Opens a completion of `r`.
    fn begin_completion<'a>(
        &'a self,
        r: &'a Ref,
    ) -> impl Future<Output = Result<Self::Completion<'a>, Error>> + Send + 'a;
}

/// A completion's steps, in the order [`crate::Claim::complete`] takes
/// them. Dropping it without [`commit`](CompletionTx::commit) writes
/// nothing.
pub trait CompletionTx<S, T>: Send {
    /// Locks and reads the envelope; `None` when the object is gone.
    fn lock(&mut self) -> impl Future<Output = Result<Option<Locked>, Error>> + Send;

    /// Writes the status, rolling back only this write when a constraint
    /// refuses it.
    fn write_status(
        &mut self,
        status: &T,
    ) -> impl Future<Output = Result<StatusWrite, Error>> + Send;

    /// Removes the object: reads the current row, runs the backend's
    /// teardown hook with `claim_meta` and that row, deletes the envelope.
    /// `Some(cause)` when that failed and was rolled back, so the
    /// completion settles as a `Retry` instead (invariant 6).
    fn delete(
        &mut self,
        claim_meta: &Meta,
    ) -> impl Future<Output = Result<Option<String>, Error>> + Send;

    /// On a retried commit that finds the object gone after a `Delete`:
    /// the teardown hook again, best effort, committed by itself.
    fn finalize_absent(self, claimed: &Object<S, T>) -> impl Future<Output = ()> + Send;

    /// Settles the envelope and clears the claim.
    fn settle(&mut self, settle: &Settle) -> impl Future<Output = Result<(), Error>> + Send;

    /// Makes every step durable at once. [`Error::CommitUnknown`] (or
    /// [`Error::BackendCommitUnknown`]) when it may or may not have.
    fn commit(self) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Pairs envelopes with the typed rows read for them, in the envelopes'
/// order; an envelope without its row is corruption (invariant 1).
#[cfg(feature = "postgres")]
pub(crate) fn pair<S, T>(
    envelopes: Vec<(Uuid, Meta)>,
    rows: Vec<Row<S, T>>,
    type_name: &str,
) -> Result<Vec<Object<S, T>>, Error> {
    let mut by_id: std::collections::HashMap<Uuid, (S, T)> =
        std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        by_id.insert(row.id, (row.spec, row.status));
    }
    let mut objs = Vec::with_capacity(envelopes.len());
    for (id, meta) in envelopes {
        let Some((spec, status)) = by_id.remove(&id) else {
            return Err(Error::Invariant(format!(
                "envelope {} has no typed row",
                Ref::new(type_name, id)
            )));
        };
        objs.push(Object {
            meta,
            id,
            spec,
            status,
        });
    }
    Ok(objs)
}

/// The adoption check of a create that found its id: the earlier attempt
/// must have been born with this identity and these labels, and must not
/// be deleting.
pub(crate) fn check_adoption(
    r: &Ref,
    deleting: bool,
    stored: &NamespacedName,
    name: &NamespacedName,
    stored_labels: &Labels,
    labels: &Labels,
) -> Result<(), Error> {
    if deleting {
        return Err(Error::Deleting(r.clone()));
    }
    if stored != name {
        return Err(Error::invalid(format!(
            "create {r}: existing object carries identity {stored}, not {name}"
        )));
    }
    if stored_labels != labels {
        return Err(Error::invalid(format!(
            "create {r}: existing object carries labels {stored_labels:?}, not {labels:?}"
        )));
    }
    Ok(())
}
