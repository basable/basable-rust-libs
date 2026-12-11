# basable-processingobject — the declarative reconciliation framework

The port of the monorepo's `golang/controller/lib/processingobject`:
desired state lives in typed spec rows under a generic envelope, and
stateless multi-replica workers drive the external world to match it, one
exclusively claimed, fenced attempt at a time. The Go package's `CLAUDE.md`
and package doc are the specification; this file says what is the same and
what the type system changed (`docs/porting-notes.md` 13–34 has the list,
81 the in-process wake that replaced the database one; 3, 7–9 and 12 cover
the pieces it leans on in `basable-core`, `basable-db` and the testkit). The Directive (`docs/DIRECTIVE.md` in every tenant repository, `golang/controller/lib/scaffold/directive.md` in the monorepo) is the contract this crate serves.

Two meta-rules govern any change: an invariant the framework cannot
mechanically enforce is a comment, and comments rot — enforcement lives in
the schema, the transaction shape or a check the code performs; and a
public API without a call site does not land (no unbounded framework list —
`list` is a bounded page for screens — no process-wide store, no in-process
type registry: a nanoservice binds one `TypedStore` per type over its own
pool and lists by its own columns through its own tables).

## The eight invariants

Each module names the invariant it implements.

1. **Envelope owns the metadata.**
2. **Spec mutation is one locked transaction.**
3. **Status is writable only under exact claim authority — single
   provenance.**
4. **Claims are exclusive and leased, fenced two ways.**
5. **Completion is one fenced transaction.**
6. **Deletion is one-way.**
7. **Remote I/O never runs inside a database transaction**, while holding an
   envelope lock, or on a pooled connection another transaction is using.
8. **Types are nanoservice-local and nanoservices are logically separated.**

The Directive's section 3 is the full text; section 4 lists what each one
obliges the author of a reconciler to do.

## The envelope

One partitioned table, `basable.processing_object`, owns identity,
desired-state revision, scheduling, deletion intent and claim authority for
every type; each type is a `SMALLINT` key in the `processing_object_type`
registry and a LIST partition `nano_<name>.processing_object_<type>` in the
owning nanoservice's schema. Typed spec/status tables reference the
PARTITION with `ON DELETE CASCADE` (note 9), and every framework statement
targets the partition (note 13). `Meta` (`model.rs`) is the envelope's
read model — public id, the immutable `NamespacedName`, labels,
`generation` / `observed_generation`, `wake_seq`, `phase`, `attempts`,
`last_error`, `deleted_at`, the schedule sentinels. Holding a `Meta`
grants nothing: the claim token is not exposed, and there is no
`claimed_by` column.

## Backends (porting note 108)

The store, the claim, the completion and the worker are written once over
the sealed `Backend<S, T>` trait (`backend.rs`); a backend makes each step
atomic and durable and owns the clock. The completion is a backend
transaction (`CompletionTx`: `lock`, `write_status`, `delete`, `settle`,
`commit`), so the decision after the lock — the second proof check, the
token fence, superseded and woken, `resolve`, the settle — stays in
`complete.rs`, once. Rules every backend keeps: the backend owns the clock
(leases are passed as durations), the fence is the claim token only, and
nothing remote runs under the lock.

| Backend | Feature | Entry point | How it keeps the invariants |
|---|---|---|---|
| `Postgres<A: Adapter>` (`postgres.rs`) | `postgres`, the default | `TypedStore::bind(&pool, decl)` → `TypedStore<S, T, Postgres<A>>` | Every statement below, unchanged: transactions, `FOR UPDATE` / `SKIP LOCKED`, savepoints, the schema's constraints, `clock_timestamp()` |
| `Fs` (`fs.rs`) | `fs` | `TypedStore::open(root, decl)` with `decl.adapter = Json` → `TypedStore<S, T, Fs>` | One JSON file per object at `<root>/<type>/<id>.json` (envelope, spec and status, so a rename commits all three: temp file, sync, rename, directory sync); one lock per type directory (`std::fs::File::try_lock`, polled, never held across remote I/O); the schema's checks as code (live-name uniqueness, generation order, the generated `due_at`); the host's clock, so one host only and no network filesystems; no teardown hook. `S` and `T` are serde types |

A Postgres user names `TypedStore<S, T, Postgres<A>>` (and `Claim`,
`Reconciler`, `Worker` likewise) where 0.11 had `A`; `bind`, `Adapter`,
`Tx`, `Error::Sql`, `Error::CommitUnknown` and `SCHEDULE_PARKED_SQL` keep
their paths. The file backend's errors are `Error::Backend` and
`Error::BackendCommitUnknown`; `Error::is_commit_unknown` answers for both.

## The store

`TypedStore<S, T, B>` (`store.rs`) is the per-type handle.
`TypedStore::bind(&pool, decl)` validates the `ProcessingObjectType` and
probes the database's registry and partition fail-fast, so a missing
migration is a boot failure. The paths, as the Postgres backend runs them
(the file backend's shapes are in `fs.rs`'s module doc):

| Path | Module | Transaction shape |
|---|---|---|
| `create(id, name, &spec, &status, CreateOptions)` | `store.rs` | the only INSERT: envelope + typed spec + typed status in one transaction, `id` client-minted so an ambiguous commit is adopted by retrying the same id (`Error::NameTaken` is the one natural-key violation the framework classifies itself); wakes the store's workers after the commit (an adopting call wakes nobody) |
| `update_spec(&ref, mutate)` | `store_mutate.rs` | invariant 2: lock the envelope, read the committed row, apply the synchronous closure `FnOnce(&mut S, &T) -> Result<(), BoxError>` (the status is the last committed one, read-only — note 16, 34), write the spec through the adapter, advance `generation` and `wake_seq`; wakes after the commit |
| `mark_deleted(&ref)` | `store_mutate.rs` | invariant 6: stamps `deleted_at` and wakes (the idempotent repeat changes nothing and wakes nobody); further intent writes answer `Error::Deleting` |
| `nudge(&ref)` | `store_mutate.rs` | advances `wake_seq`, makes the object due now, wakes |
| `read(&ref)` / `read_many(&ids)` | `store_read.rs` | one `REPEATABLE READ READ ONLY` snapshot per call, envelope and typed rows together |
| `list(&ListQuery)` | `list.rs` | the one framework list, Go's `InspectPage` widened (note 97): one snapshot per page of the type's envelopes newest first by `(created_at, id)`, the typed rows attached through `read_rows`; narrowed by `namespace`, `labels` (the claim scan's containment literal, so it rides the GIN index), `phase` and `Deleting::{Include, Exclude, Only}`; a keyset `Cursor` whose `Display` is the page token, `Page::next` exact; `limit` within `1..=MAX_LIST_LIMIT` (200). For people and their screens, never a reconcile input; a list by typed columns stays a `repository.rs` query plus `read_many`. The unfiltered page and its cursor bound ride `idx_processing_object_created` (`created_at DESC, id DESC` on the envelope parent, a child per partition: the framework's first follow-up migration) |
| `claim_batch(cfg)` | `claim.rs` | invariant 4, below |

The wake is in process (`wake.rs`, note 81). A store's shared inner holds
the wake of every `Worker` currently running on it (registered for the whole
of `run`, removed by a guard on exit), so every clone of one store shares
them; a write that makes an object due signals them all once its
transaction has COMMITTED, never for a rolled-back write, and a nanoservice
cannot signal one by hand. It rests on two facts of the deployment: every
replica runs every worker, and every write to a type happens in a process
running that type's worker, through the one store the nanoservice bound.
A store bound separately for the same type (`Harness::second_store`)
shares nothing and models another process: its writes reach these workers
through the poll, which stays the correctness path. Bind once, clone
everywhere.

## Claims, fenced two ways

`claim_batch` takes disjoint batches across replicas with `FOR UPDATE SKIP
LOCKED`, ordered by how overdue work is with `last_reconciled_at` as the
fairness key; adopting an expired claim bumps that key, so a poison object
rotates to the back. A `Claim<S, T, A>` is the attempt's authority: the
claim-time `object` snapshot, `adopted()`, `config()`, `r#ref()`,
`lease_handle()` and `heartbeat()`. Authority rests on two clocks:

- the DATABASE token and lease (`claim_token`, `lease_expires_at`): once the
  lease expires, a successor replaces the token through ordinary claiming;
  every write of this attempt is `… WHERE id = $1 AND claim_token = $2`,
  and zero rows affected is `Error::Fenced`, permanent for the attempt;
- the LOCAL ownership proof, a `Deadline` (note 3, 24) measured from a
  reading taken BEFORE the claim was sent and extended by each successful
  heartbeat (`LeaseHandle::heartbeat` in `claim.rs`). `require_proof` fails closed with zero I/O
  once it lapses, so a paused process cannot write after its lease was
  stolen even if the database still shows its token.

Only the token is authority; lease expiry never fences the holder by
itself, and the proof only ever revokes. There is deliberately no release:
a claim ends by completion or by lease expiry, so crash, shutdown
mid-attempt and lost completion all converge on one abandonment path.
`Claim` and `LeaseHandle` implement `basable_externaleffect::Owner` (note
47), which is how an effect `dispatch` is bounded by the lease: a call is
dropped the moment the deadline passes unrenewed (note 102).

The lease is short and fixed: `LEASE` (90s), independent of
`attempt_timeout`. The worker heartbeats every `HEARTBEAT_INTERVAL` (30s,
each beat bounded by it) for as long as the attempt runs, so a long attempt
stays owned while a holder that dies without completing releases its
objects within 90s. Until 2026-10-22 it was `attempt_timeout` + 30s
(`LEASE_SLACK`, removed), so a crash held a long attempt's object for its
whole budget (note 102).

## The adapter and outcome contract

A type is `ProcessingObjectType::new(name, key, prefix, adapter)`
(`decl.rs`). The `Adapter<S, T>` trait is a dumb column mapper with five
required callbacks — `insert_spec`, `insert_status`, `read_rows` (batched
by contract, once per claim batch; a requested id missing a typed row is
`Error::Invariant`), `write_spec`, `write_status` — and the optional
`finalize_delete`, run inside the deletion completion. Every callback
receives `&mut Tx<'_>`, the framework's transaction wrapped so that only
`Executor` is implemented: `begin`, `commit` and `rollback` are unreachable
by type (note 14). `write_status` writes every column it owns,
unconditionally: every status write the framework issues is fenced
identically, so the adapter never knows who is writing (the payoff of
invariant 3).

A type whose objects differ in kind keeps the columns only some of them
have in an optional same-id extension row under the spec or status table,
reached through an `Option` part of `S` or `T` — the monorepo's cluster
operator keeps a server's bare-metal observations in `bare_metal_status`
this way (note 98). The adapter inserts or upserts the row iff the part is
`Some`, reads it through a `LEFT JOIN` in `read_rows`, and keys it to the
typed row with `ON DELETE CASCADE` (one FK hop), so a hard delete takes it
with the rest. The part's presence is a structural fact of the object,
never writer provenance, which is the one reading of "write every column"
an optional row admits: a status without the part leaves an existing row
alone rather than deleting it. The framework knows nothing of the row — it
names only the partition; the conformance type's `OrderStatus`
(`conformance_order_status`, `tests/extension.rs` in the testkit) is the
pinned shape.

The reconciler returns `Result<Outcome<T>, BoxError>` (note 22); an `Err`
is a `Retry` with no status write. `Outcome<T>` (`outcome.rs`) is an enum
with no zero value (note 15), each `status: Option<T>` meaning "leave the
row as is" when `None`:

- `Outcome::converged(status)`, `converged_after(status, d)`,
  `requeue_now(status)` — success for the observed generation, scheduled
  at `resync`, after `d`, or at once (the scheduling modifiers exist only
  on `Converged`, so a modifier on the wrong decision is unrepresentable);
- `Outcome::retry(status, cause)` — transient; keyed exponential backoff
  (`Backoff::delay(id, generation, attempt)`, bit-identical to Go),
  `attempts` advance, `max_attempts` escalates to `Blocked`;
- `Outcome::blocked(status, cause)` — unsatisfiable until a new generation
  or a nudge; refused for a deleting object;
- `Outcome::delete()` — absence confirmed: the envelope goes, typed rows
  cascade, `finalize_delete` ran first;
- `Outcome::settled(status)` — successful permanent convergence, parked;
  with `deleted_at` set, a retained tombstone.

`claim.complete(out)` (`complete.rs`, invariant 5) consumes the claim
(note 21): one transaction that re-verifies the token under the envelope
lock, writes status under a savepoint (a constraint-rejected row becomes a
loud classified `Retry` instead of a livelock — note 25), settles the
envelope and clears the claim. A superseded or woken completion still
commits its observation but leaves the object due now. An ambiguous
COMMIT is retried once; if the retry finds the landed completion's
signature it adopts it and answers `Completion::Unknown` (note 23, 26),
and no post-completion callback runs. `COMPLETION_TIMEOUT` bounds it.

`complete` also does the completion's wake, after the commit and before
it returns (so before the worker runs `after_complete`, and identically
for a manual drive): a completion that leaves the object due now —
`requeue_now`, superseded or woken, the finalizer-failed retry under a
stale fence — signals the store's workers; one due again after `d` with
`0 < d <= poll_interval` (the claim's `WorkerConfig`) — `converged_after`,
a short `Retry` backoff, a short default resync — arms a one-shot timer
that signals them after `d`, a detached task that holds no parallelism
slot and signals nobody once the worker stopped. Parked (`Blocked`,
`Settled`), deleted and `Unknown` completions arm nothing, nor does a
delay longer than the poll interval: the poll serves it within one
interval, as before. Without the timer `after(5s)` under a 30 s poll ran
up to 30 s late. The settled schedule is public, as
`Completion::Committed { next_pass, .. }` (`Option<Duration>`: `Some(0)`
now, `None` parked or deleted); the decision (`Wake::for_next_pass`) is
crate-internal.

`claim.write_status(status)` (`writestatus.rs`) is the mid-attempt half of
invariant 3: a fenced whole-row write that settles nothing, for exactly
one pattern completion cannot express — declare-before-I/O, a marker that
must be durable before a remote effect goes out, written by the SAME
attempt that then sends it. Keep ONE working status value; the completion
overwrites the whole row from whatever `T` it is given.

## The worker

`Worker::new(store, WorkerConfig, reconciler, after_complete)` drives one
type on one replica; `run(ctx)` until the context is cancelled, then drains.
Give it a clone of the store the type's writers use: `run` registers the
worker's wake on that store for its whole duration.
`Reconciler::reconcile(&self, ctx, &mut claim) -> impl Future<Output =
Result<Outcome<T>, BoxError>> + Send` and `AfterComplete::after_complete`
are traits with `impl Future` methods (note 27); `NoAfterComplete` is the
no-op. Per attempt (`worker.rs`):

1. a heartbeat pump task on the `LeaseHandle` ticks every
   `HEARTBEAT_INTERVAL`, each beat bounded by it; a transient error (a
   stalled beat among them) waits for the next tick, a fenced heartbeat
   cancels the attempt (notes 30, 102);
2. the pass runs under `catch_unwind` on a context bounded by
   `attempt_timeout`; a panic completes as a loud `Retry` without a stack
   (note 28), a deadline or cancellation drops the pass future (note 29);
3. the pump is aborted and joined, then `complete` runs under
   `COMPLETION_TIMEOUT`, not a detached context (note 32), and does the
   completion's wake once committed;
4. `after_complete` runs on a bounded detached context for a `Committed`
   completion only, its panic contained.

Scheduling is poll-first: the `poll_interval` scan is the correctness
path; the store's in-process wake (above) only shortens latency, and wakes
coalesce into a stored permit (many signals while a scan runs mean one
more scan). The worker holds no database connection of its own. A freed
attempt slot signals this worker alone: that news is local.
`WorkerConfig`'s scheduling fields (`resync`, `backoff`, `max_attempts`,
`attempt_timeout`) MUST be identical on every replica of one logical
worker; `poll_interval`, `batch_size`, `parallelism`,
`after_complete_timeout` are per-replica tuning; a non-empty
`label_selector` defines a logical worker (selectors pairwise disjoint and
jointly covering). Zero means "default" (note 18).

## Errors, and what is deliberately gone

One `Error` enum, matched on by kind (note 17): `NotFound`, `Deleting`,
`NameTaken`, `Invariant`, `Fenced`, `InvalidConfig`, `Mutate`, `Sql { op,
source }`, `CommitUnknown { op, source }` (every store write is safe to
retry after it: a create adopts by id, the rest re-apply); under the file
backend `Backend { op, source }` and `BackendCommitUnknown { op, source }`
in place of the last two. Not to be
resurrected, as in Go: unfenced status writes, cross-type cascades, a
generation-CAS `update_spec`, caller-supplied external ids, `Permanent`
outcomes (`Settled` is the parked success), a process-wide store or type
registry, kill seams on the worker. Gone in both since 2026-10-08 (note
81): the database wake — `pg_notify` on a wake channel, a `LISTEN` per
worker or per process. The admin inspector (`inspect.go`) is the
platform's and has no port here.

## File map

| File | Responsibility |
|---|---|
| `src/lib.rs` | The contract: the crate doc and the eight invariants; re-exports |
| `src/model.rs` | `NamespacedName`, `Ref`, `Phase`, `Meta`, `Row`, `Object`, the schedule sentinels (invariant 1) |
| `src/outcome.rs` | `Outcome<T>`, `Schedule`, the constructors and predicates |
| `src/decl.rs` | `Adapter` (feature `postgres`), `ProcessingObjectType`, `Backoff`, `WorkerConfig` + `validated` |
| `src/backend.rs` | `Backend`, `CompletionTx` and the step types (`NewObject`, `Created`, `Claimed`, `Locked`, `StatusWrite`, `Settle`, `Mutate`); the shared adoption check |
| `src/postgres.rs` | `Postgres<A>`, `bind` and the registry probe, every SQL statement of the store, the claim, the status write and the completion (`PgCompletion`) |
| `src/fs.rs` | `Fs`, `Json`, `open`, the file format, the type lock, `FsCompletion` |
| `src/tx.rs` | `Tx`, the statements-only transaction (feature `postgres`) |
| `src/error.rs` | `Error` |
| `src/store.rs` | `TypedStore`, `create`, `CreateOptions` |
| `src/store_mutate.rs` | `update_spec`, `mark_deleted`, `nudge` (invariants 2 and 6) |
| `src/store_read.rs` | `read`, `read_many` |
| `src/list.rs` | `ListQuery`, `Deleting`, `Cursor` + `InvalidCursor`, `Page`, `TypedStore::list`, `DEFAULT_LIST_LIMIT`, `MAX_LIST_LIMIT` |
| `src/claim.rs` | `claim_batch`, `Claim`, `LeaseHandle`, `heartbeat`, the local proof, `LEASE` and `HEARTBEAT_INTERVAL` (invariant 4) |
| `src/writestatus.rs` | `Claim::write_status` (invariant 3, mid-attempt) |
| `src/complete.rs` | `Claim::complete`, `Completion`, the completion's wake (invariants 3, 5, 6) |
| `src/wake.rs` | The in-process wake: `Wakes` (the store's registered workers, `signal`, the timer), the `Registration` guard, `Wake::for_next_pass` — all crate-internal |
| `src/worker.rs` | `Reconciler`, `AfterComplete`, `NoAfterComplete`, `Worker`, `COMPLETION_TIMEOUT` |

The Postgres conformance suite lives in `basable-processingobject-testkit`;
the file backend's is `tests/fs.rs` here, built on the `fs`-only target
(`:basable_processingobject_fs`, no sqlx), including a two-process claim
race that re-runs the test binary as two children.
