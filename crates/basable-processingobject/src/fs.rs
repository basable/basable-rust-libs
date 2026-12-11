//! The file backend: one JSON file per object under a directory for the
//! type, for processes on a single host. A tool that runs on one machine —
//! a local daemon, a CLI — gets the framework's claims, leases, fencing,
//! retries and worker without a database.
//!
//! How each invariant holds here:
//!
//! - **One file per object** (`<root>/<type>/<id>.json`) carries envelope,
//!   spec and status together, so every step that writes an object writes
//!   one file, and the write is a rename: a temp file is written and synced,
//!   renamed over the object's file, and the directory is synced. A step
//!   commits whole or not at all (invariants 1, 2 and 5). A crash before the
//!   rename leaves the old file and a temp file that [`TypedStore::open`]
//!   removes; a failure to sync the directory after the rename is
//!   [`Error::BackendCommitUnknown`], safe to retry like Postgres'
//!   ambiguous commit.
//! - **One lock per type directory** (`<root>/<type>/.lock`, an advisory
//!   file lock through `std::fs::File::try_lock`) serializes every step of
//!   every process on the host, as the row lock does in Postgres: exclusive
//!   for writes and claims, shared for reads and lists. It is taken by
//!   polling with a short sleep, so a waiting task never blocks its thread,
//!   and it is held only for the step's own file I/O — never across remote
//!   I/O (invariant 7). A completion holds it from `lock` to `commit`.
//! - **The schema's constraints are code**: identity and labels are
//!   validated by the store at create, `(namespace, name)` is unique among
//!   live objects of the type (checked under the lock), `last_error` is
//!   bounded by the store, `observed_generation` never passes `generation`,
//!   and `due_at` is computed exactly as the generated column is: the epoch
//!   while `observed_generation < generation`, `next_reconcile_at`
//!   otherwise.
//! - **The clock is the host's**, so the backend is for one host: a lease
//!   written by one machine's clock means nothing to another's, and advisory
//!   locks do not hold on network filesystems.
//! - **No teardown hook**: there are no typed tables to keep evidence in,
//!   so a confirmed `Delete` removes the file and nothing else. Invariant 8
//!   is the directory per type: no path reaches another type's files.
//!
//! Every scan (claims, lists, the name check) reads the type's whole
//! directory, so the cost grows with the number of objects; it is meant for
//! hundreds or a few thousand, not for a service's table.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use basable_core::labels::Labels;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::backend::{
    Backend, Claimed, CompletionTx, Created, Locked, Mutate, NewObject, Sealed, Settle,
    StatusWrite, check_adoption,
};
use crate::decl::{ProcessingObjectType, WorkerConfig};
use crate::error::Error;
use crate::list::{Cursor, Deleting, ListQuery, Page};
use crate::model::{Meta, NamespacedName, Object, Phase, Ref, SCHEDULE_IMMEDIATE, SCHEDULE_PARKED};
use crate::store::TypedStore;

/// The storage mapping of a type under the file backend: spec and status
/// are stored as JSON through serde, so there is nothing to declare but the
/// marker. `ProcessingObjectType::new("run", 1, "run", Json)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Json;

/// The file backend of one type: its directory.
#[derive(Debug)]
pub struct Fs {
    dir: PathBuf,
    name: &'static str,
}

impl Sealed for Fs {}

/// How long a step waits for the type's lock before it gives up. Every
/// holder keeps it for a few file operations, so a wait this long means a
/// process is stuck holding it.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// The pause between two tries for the lock.
const LOCK_POLL: Duration = Duration::from_millis(2);

/// The file format's version, the first field of every object file.
const FORMAT: u32 = 1;

impl<S, T> TypedStore<S, T, Fs>
where
    S: Serialize + DeserializeOwned + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    /// Validates the declaration, creates `<root>/<name>/` if it is new,
    /// removes the temp files a crashed write left when the type's lock is
    /// free (never while another step may be writing one), and returns the
    /// handle.
    /// Two handles over the same directory, in one process or two, share
    /// the objects and the lock, not the wakes: like two Postgres stores,
    /// each one's writes reach the other's workers through their poll.
    pub fn open(
        root: impl AsRef<Path>,
        decl: ProcessingObjectType<S, T, Json>,
    ) -> Result<TypedStore<S, T, Fs>, Error> {
        decl.validate()?;
        let dir = root.as_ref().join(decl.name);
        let op = format!("open {} store at {}", decl.name, dir.display());
        fs::create_dir_all(&dir).map_err(|e| Error::backend(op.clone(), e))?;
        let backend = Fs {
            dir,
            name: decl.name,
        };
        // Sweep only under the lock: a temp file is in flight for as long as
        // its writer holds the lock, so a sweep without it can unlink one
        // between its write and its rename. A busy lock means a live writer;
        // a stale temp file is skipped by every scan, and the next open that
        // gets the lock removes it.
        if let Some(_lock) = backend
            .lock_now(true)
            .map_err(|e| Error::backend(op.clone(), e))?
        {
            for entry in fs::read_dir(&backend.dir).map_err(|e| Error::backend(op.clone(), e))? {
                let path = entry.map_err(|e| Error::backend(op.clone(), e))?.path();
                if path.extension().is_some_and(|x| x == "tmp") {
                    fs::remove_file(&path).map_err(|e| Error::backend(op.clone(), e))?;
                }
            }
        }
        Ok(TypedStore::from_backend(
            decl.name,
            decl.type_key,
            decl.public_id_prefix,
            backend,
        ))
    }
}

/// The envelope as stored: every [`Meta`] field plus the claim token, with
/// timestamps as microseconds since the epoch (the precision Postgres keeps)
/// and ids as text.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Envelope {
    id: Uuid,
    external_id: String,
    namespace: Uuid,
    name: String,
    labels: Labels,
    generation: i64,
    generation_changed_at: i64,
    wake_seq: i64,
    observed_generation: i64,
    phase: String,
    attempts: i32,
    last_error: Option<String>,
    deleted_at: Option<i64>,
    next_reconcile_at: i64,
    last_reconciled_at: Option<i64>,
    claim_token: Option<Uuid>,
    claimed_at: Option<i64>,
    lease_expires_at: Option<i64>,
    created_at: i64,
}

/// One object file, its spec and status kept as JSON values so a step that
/// touches only the envelope never needs their types.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    format: u32,
    envelope: Envelope,
    spec: serde_json::Value,
    status: serde_json::Value,
}

fn micros(t: DateTime<Utc>) -> i64 {
    t.timestamp_micros()
}

fn time(us: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(us).unwrap_or(SCHEDULE_IMMEDIATE)
}

/// The backend's clock, at the precision it stores.
fn now() -> i64 {
    Utc::now().timestamp_micros()
}

fn lease_end(from: i64, lease: Duration) -> i64 {
    from.saturating_add(i64::try_from(lease.as_micros()).unwrap_or(i64::MAX))
}

impl Envelope {
    /// The generated column of the Postgres schema: due at once while a
    /// generation is unobserved, at the schedule otherwise.
    fn due_at(&self) -> i64 {
        if self.observed_generation < self.generation {
            micros(SCHEDULE_IMMEDIATE)
        } else {
            self.next_reconcile_at
        }
    }

    fn deleting(&self) -> bool {
        self.deleted_at.is_some()
    }

    fn claimable(&self, at: i64) -> bool {
        self.claim_token.is_none() || self.lease_expires_at.is_some_and(|l| l <= at)
    }

    fn due(&self, at: i64) -> bool {
        let due_at = self.due_at();
        due_at < micros(*SCHEDULE_PARKED) && due_at <= at && self.claimable(at)
    }

    fn contains(&self, selector: &Labels) -> bool {
        selector
            .iter()
            .all(|(k, v)| self.labels.get(k).is_some_and(|have| have == v))
    }

    fn meta(&self) -> Result<Meta, String> {
        let phase =
            Phase::parse(&self.phase).ok_or_else(|| format!("unknown phase {:?}", self.phase))?;
        Ok(Meta {
            external_id: self.external_id.clone(),
            name: NamespacedName {
                namespace: self.namespace,
                name: self.name.clone(),
            },
            labels: self.labels.clone(),
            generation: self.generation,
            generation_changed_at: time(self.generation_changed_at),
            wake_seq: self.wake_seq,
            observed_generation: self.observed_generation,
            phase,
            attempts: self.attempts,
            last_error: self.last_error.clone().unwrap_or_default(),
            deleted_at: self.deleted_at.map(time),
            next_reconcile_at: time(self.next_reconcile_at),
            last_reconciled_at: self.last_reconciled_at.map(time),
            claimed_at: self.claimed_at.map(time),
            lease_expires_at: self.lease_expires_at.map(time),
            created_at: time(self.created_at),
        })
    }
}

/// How a write ended when it did not succeed.
enum WriteError {
    /// Nothing landed.
    Failed(std::io::Error),
    /// The rename landed; the directory sync did not, so a crash may still
    /// lose it.
    Unknown(std::io::Error),
}

impl WriteError {
    fn into_error(self, op: impl Into<String>) -> Error {
        match self {
            WriteError::Failed(e) => Error::backend(op, e),
            WriteError::Unknown(e) => Error::backend_commit(op, e),
        }
    }
}

impl Fs {
    fn path(&self, id: Uuid) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn r#ref(&self, id: Uuid) -> Ref {
        Ref::new(self.name, id)
    }

    /// One try for the type's lock.
    fn lock_now(&self, exclusive: bool) -> std::io::Result<Option<File>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.dir.join(".lock"))?;
        let tried = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match tried {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// The type's lock, waited for without blocking the thread. Dropping
    /// the file releases it.
    async fn lock(&self, exclusive: bool, op: &str) -> Result<File, Error> {
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        loop {
            match self.lock_now(exclusive) {
                Ok(Some(file)) => return Ok(file),
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(LOCK_POLL).await;
                }
                Ok(None) => {
                    return Err(Error::backend(
                        format!("{op}: lock"),
                        format!(
                            "{} still locked after {LOCK_WAIT:?}",
                            self.dir.join(".lock").display()
                        ),
                    ));
                }
                Err(e) => return Err(Error::backend(format!("{op}: lock"), e)),
            }
        }
    }

    /// One object's file, `None` when it does not exist.
    fn read(&self, id: Uuid, op: &str) -> Result<Option<Stored>, Error> {
        let bytes = match fs::read(self.path(id)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::backend(format!("{op}: read"), e)),
        };
        let stored: Stored = serde_json::from_slice(&bytes).map_err(|e| {
            Error::Invariant(format!("object file {} is unreadable: {e}", self.r#ref(id)))
        })?;
        Ok(Some(stored))
    }

    /// Every object of the type. A file that does not parse is corruption:
    /// loud, and left out, so one broken file never halts the type.
    fn read_all(&self, op: &str) -> Result<Vec<Stored>, Error> {
        let mut out = Vec::new();
        let entries =
            fs::read_dir(&self.dir).map_err(|e| Error::backend(format!("{op}: scan"), e))?;
        for entry in entries {
            let path = entry
                .map_err(|e| Error::backend(format!("{op}: scan"), e))?
                .path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let parsed = fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<Stored>(&b).map_err(|e| e.to_string()));
            match parsed {
                Ok(stored) => out.push(stored),
                Err(e) => tracing::error!(
                    processing_object_type = self.name,
                    path = %path.display(),
                    error = %e,
                    "processing object file is unreadable — left out of the scan"
                ),
            }
        }
        Ok(out)
    }

    /// Writes one object: temp file, sync, rename, directory sync.
    fn write(&self, stored: &Stored) -> Result<(), WriteError> {
        let id = stored.envelope.id;
        let bytes = serde_json::to_vec_pretty(stored)
            .map_err(|e| WriteError::Failed(std::io::Error::other(e)))?;
        let tmp = self
            .dir
            .join(format!(".{id}.{}.tmp", Uuid::new_v4().simple()));
        let written = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(WriteError::Failed(e));
        }
        if let Err(e) = fs::rename(&tmp, self.path(id)) {
            let _ = fs::remove_file(&tmp);
            return Err(WriteError::Failed(e));
        }
        self.sync_dir().map_err(WriteError::Unknown)
    }

    /// Removes one object's file and syncs the directory.
    fn remove(&self, id: Uuid) -> Result<(), WriteError> {
        fs::remove_file(self.path(id)).map_err(WriteError::Failed)?;
        self.sync_dir().map_err(WriteError::Unknown)
    }

    fn sync_dir(&self) -> std::io::Result<()> {
        File::open(&self.dir)?.sync_all()
    }

    fn object<S, T>(&self, stored: &Stored) -> Result<Object<S, T>, Error>
    where
        S: DeserializeOwned,
        T: DeserializeOwned,
    {
        let r = self.r#ref(stored.envelope.id);
        let invariant =
            |what: &str, e: String| Error::Invariant(format!("object file {r}: {what}: {e}"));
        Ok(Object {
            meta: stored
                .envelope
                .meta()
                .map_err(|e| invariant("envelope", e))?,
            id: stored.envelope.id,
            spec: serde_json::from_value(stored.spec.clone())
                .map_err(|e| invariant("spec", e.to_string()))?,
            status: serde_json::from_value(stored.status.clone())
                .map_err(|e| invariant("status", e.to_string()))?,
        })
    }

    /// Applies an intent write under the exclusive lock: `change` edits
    /// the stored object and says whether anything changed.
    async fn intent<R>(
        &self,
        r: &Ref,
        op: &str,
        change: impl FnOnce(&mut Stored) -> Result<(bool, R), Error>,
    ) -> Result<R, Error> {
        let _lock = self.lock(true, &format!("{op} {r}")).await?;
        let Some(mut stored) = self.read(r.id, op)? else {
            return Err(Error::NotFound(r.clone()));
        };
        let (changed, out) = change(&mut stored)?;
        if changed {
            self.write(&stored)
                .map_err(|e| e.into_error(format!("{op} {r}")))?;
        }
        Ok(out)
    }
}

fn to_value<V: Serialize>(v: &V, what: &str, r: &Ref) -> Result<serde_json::Value, Error> {
    serde_json::to_value(v).map_err(|e| Error::backend(format!("{what} {r}: serialize"), e))
}

impl<S, T> Backend<S, T> for Fs
where
    S: Serialize + DeserializeOwned + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    type Completion<'a> = FsCompletion<'a>;

    async fn create(&self, new: NewObject<'_, S, T>) -> Result<Created, Error> {
        let r = new.r;
        let op = format!("create {r}");
        let _lock = self.lock(true, &op).await?;
        if let Some(existing) = self.read(r.id, &op)? {
            let env = &existing.envelope;
            let stored_name = NamespacedName::new(env.namespace, env.name.clone());
            check_adoption(
                r,
                env.deleting(),
                &stored_name,
                new.name,
                &env.labels,
                new.labels,
            )?;
            return Ok(Created::Adopted);
        }
        let taken = self.read_all(&op)?.into_iter().any(|o| {
            !o.envelope.deleting()
                && o.envelope.namespace == new.name.namespace
                && o.envelope.name == new.name.name
        });
        if taken {
            return Err(Error::NameTaken {
                r: r.clone(),
                name: new.name.clone(),
            });
        }
        let at = now();
        let stored = Stored {
            format: FORMAT,
            envelope: Envelope {
                id: r.id,
                external_id: new.external_id.to_string(),
                namespace: new.name.namespace,
                name: new.name.name.clone(),
                labels: new.labels.clone(),
                generation: 1,
                generation_changed_at: at,
                wake_seq: 0,
                observed_generation: 0,
                phase: Phase::Pending.as_str().to_string(),
                attempts: 0,
                last_error: None,
                deleted_at: None,
                next_reconcile_at: micros(SCHEDULE_IMMEDIATE),
                last_reconciled_at: None,
                claim_token: None,
                claimed_at: None,
                lease_expires_at: None,
                created_at: at,
            },
            spec: to_value(new.spec, "create", r)?,
            status: to_value(new.status, "create", r)?,
        };
        self.write(&stored)
            .map_err(|e| e.into_error(format!("create {r} (retry with the same id to adopt)")))?;
        Ok(Created::Inserted)
    }

    async fn update_spec<'a>(&'a self, r: &'a Ref, mutate: Mutate<'a, S, T>) -> Result<(), Error> {
        let object = |stored: &Stored| self.object::<S, T>(stored);
        self.intent(r, "update spec", |stored| {
            if stored.envelope.deleting() {
                return Err(Error::Deleting(r.clone()));
            }
            let Object {
                mut spec, status, ..
            } = object(stored)?;
            mutate(&mut spec, &status).map_err(Error::Mutate)?;
            stored.spec = to_value(&spec, "update spec", r)?;
            let env = &mut stored.envelope;
            env.generation += 1;
            env.generation_changed_at = now();
            env.wake_seq += 1;
            env.attempts = 0;
            Ok((true, ()))
        })
        .await
    }

    async fn mark_deleted(&self, r: &Ref) -> Result<bool, Error> {
        self.intent(r, "mark deleted", |stored| {
            let env = &mut stored.envelope;
            if env.deleting() {
                return Ok((false, false));
            }
            let at = now();
            env.deleted_at = Some(at);
            env.generation += 1;
            env.generation_changed_at = at;
            env.wake_seq += 1;
            env.attempts = 0;
            Ok((true, true))
        })
        .await
    }

    async fn nudge(&self, r: &Ref) -> Result<(), Error> {
        self.intent(r, "nudge", |stored| {
            let env = &mut stored.envelope;
            env.wake_seq += 1;
            env.next_reconcile_at = env.next_reconcile_at.min(now());
            Ok((true, ()))
        })
        .await
    }

    async fn read_many(&self, ids: &[Uuid]) -> Result<Vec<Object<S, T>>, Error> {
        let op = format!("read {} batch", self.name);
        let _lock = self.lock(false, &op).await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(stored) = self.read(*id, &op)? {
                out.push(self.object(&stored)?);
            }
        }
        Ok(out)
    }

    async fn list(&self, q: &ListQuery) -> Result<Page<S, T>, Error> {
        let op = format!("list {} page", self.name);
        let _lock = self.lock(false, &op).await?;
        let mut picked: Vec<Stored> = self
            .read_all(&op)?
            .into_iter()
            .filter(|o| {
                let env = &o.envelope;
                q.namespace.is_none_or(|ns| env.namespace == ns)
                    && env.contains(&q.labels)
                    && q.phase.is_none_or(|p| env.phase == p.as_str())
                    && match q.deleting {
                        Deleting::Include => true,
                        Deleting::Exclude => !env.deleting(),
                        Deleting::Only => env.deleting(),
                    }
                    && q.after
                        .is_none_or(|c| (env.created_at, env.id) < (micros(c.created_at), c.id))
            })
            .collect();
        picked.sort_by(|a, b| {
            (b.envelope.created_at, b.envelope.id).cmp(&(a.envelope.created_at, a.envelope.id))
        });
        // One past the page tells whether a next page exists; it is never
        // returned.
        let more = picked.len() > q.limit as usize;
        picked.truncate(q.limit as usize);
        let items = picked
            .iter()
            .map(|o| self.object(o))
            .collect::<Result<Vec<Object<S, T>>, Error>>()?;
        let next = if more {
            items.last().map(Cursor::after)
        } else {
            None
        };
        Ok(Page { items, next })
    }

    async fn claim_due(
        &self,
        cfg: &WorkerConfig,
        lease: Duration,
    ) -> Result<Vec<Claimed<S, T>>, Error> {
        let op = format!("claim {} batch", self.name);
        let _lock = self.lock(true, &op).await?;
        let at = now();
        let mut due: Vec<Stored> = self
            .read_all(&op)?
            .into_iter()
            .filter(|o| o.envelope.due(at) && o.envelope.contains(&cfg.label_selector))
            .collect();
        if due.is_empty() {
            if !cfg.label_selector.is_empty() {
                self.warn_unroutable_due(at, &op);
            }
            return Ok(Vec::new());
        }
        // `due_at, last_reconciled_at NULLS FIRST, id`: `None` sorts first.
        due.sort_by_key(|o| {
            (
                o.envelope.due_at(),
                o.envelope.last_reconciled_at,
                o.envelope.id,
            )
        });
        due.truncate(cfg.batch_size as usize);

        let mut out = Vec::with_capacity(due.len());
        for mut stored in due {
            let env = &mut stored.envelope;
            let adopted = env.claim_token.is_some();
            let token = Uuid::new_v4();
            env.claim_token = Some(token);
            env.claimed_at = Some(at);
            env.lease_expires_at = Some(lease_end(at, lease));
            if adopted {
                env.last_reconciled_at = Some(at);
            }
            // A failure part-way leaves the objects claimed so far with
            // leases nobody heartbeats: they expire and are adopted, as a
            // Postgres batch whose commit acknowledgement was lost.
            self.write(&stored).map_err(|e| e.into_error(op.clone()))?;
            out.push(Claimed {
                object: self.object(&stored)?,
                token,
                adopted,
            });
        }
        Ok(out)
    }

    async fn heartbeat(&self, id: Uuid, token: Uuid, lease: Duration) -> Result<bool, Error> {
        let r = self.r#ref(id);
        let op = format!("heartbeat {r}");
        let _lock = self.lock(true, &op).await?;
        let Some(mut stored) = self.read(id, &op)? else {
            return Ok(false);
        };
        if stored.envelope.claim_token != Some(token) {
            return Ok(false);
        }
        stored.envelope.lease_expires_at = Some(lease_end(now(), lease));
        self.write(&stored).map_err(|e| e.into_error(op))?;
        Ok(true)
    }

    async fn write_status(
        &self,
        r: &Ref,
        token: Uuid,
        status: &T,
        lease: Duration,
        proof: &(dyn Fn() -> Result<(), Error> + Send + Sync),
    ) -> Result<bool, Error> {
        let op = format!("write status {r}");
        let _lock = self.lock(true, &op).await?;
        let Some(mut stored) = self.read(r.id, &op)? else {
            return Ok(false);
        };
        proof()?;
        if stored.envelope.claim_token != Some(token) {
            return Ok(false);
        }
        stored.status = to_value(status, "write status", r)?;
        stored.envelope.lease_expires_at = Some(lease_end(now(), lease));
        self.write(&stored).map_err(|e| e.into_error(op))?;
        Ok(true)
    }

    async fn begin_completion<'a>(&'a self, r: &'a Ref) -> Result<FsCompletion<'a>, Error> {
        Ok(FsCompletion {
            backend: self,
            r,
            lock: None,
            stored: None,
            delete: false,
        })
    }
}

impl Fs {
    /// The liveness canary for label-filtered claiming, as under Postgres:
    /// a due object without labels is never claimed by a filtered worker.
    fn warn_unroutable_due(&self, at: i64, op: &str) {
        let Ok(all) = self.read_all(op) else {
            return;
        };
        if all
            .iter()
            .any(|o| o.envelope.due(at) && o.envelope.labels.is_empty())
        {
            tracing::warn!(
                processing_object_type = self.name,
                "label-filtered claim scan found no work while unlabelled due objects exist — objects without labels are never claimed by filtered workers"
            );
        }
    }
}

/// A completion under the file backend: the type's lock from `lock` to
/// `commit`, and the object's file in memory until then.
pub struct FsCompletion<'a> {
    backend: &'a Fs,
    r: &'a Ref,
    lock: Option<File>,
    stored: Option<Stored>,
    delete: bool,
}

impl FsCompletion<'_> {
    fn stored(&mut self) -> Result<&mut Stored, Error> {
        self.stored
            .as_mut()
            .ok_or_else(|| Error::invalid(format!("complete {}: not locked", self.r)))
    }
}

impl<S, T> CompletionTx<S, T> for FsCompletion<'_>
where
    S: Serialize + DeserializeOwned + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    async fn lock(&mut self) -> Result<Option<Locked>, Error> {
        let op = format!("complete {}", self.r);
        self.lock = Some(self.backend.lock(true, &op).await?);
        let Some(stored) = self.backend.read(self.r.id, &op)? else {
            return Ok(None);
        };
        let meta = stored
            .envelope
            .meta()
            .map_err(|e| Error::Invariant(format!("object file {}: envelope: {e}", self.r)))?;
        let token = stored.envelope.claim_token;
        self.stored = Some(stored);
        Ok(Some(Locked { meta, token }))
    }

    async fn write_status(&mut self, status: &T) -> Result<StatusWrite, Error> {
        let value = to_value(status, "complete", self.r)?;
        self.stored()?.status = value;
        Ok(StatusWrite::Written)
    }

    async fn delete(&mut self, _claim_meta: &Meta) -> Result<Option<String>, Error> {
        self.stored()?;
        self.delete = true;
        Ok(None)
    }

    async fn finalize_absent(self, _claimed: &Object<S, T>) {}

    async fn settle(&mut self, s: &Settle) -> Result<(), Error> {
        let at = now();
        let env = &mut self.stored()?.envelope;
        env.observed_generation = env
            .observed_generation
            .max(s.generation)
            .min(env.generation);
        env.attempts = s.attempts;
        if let Some(phase) = s.phase {
            env.phase = phase.as_str().to_string();
            env.last_error = s.last_error.clone();
        }
        env.next_reconcile_at = if s.due_now {
            at
        } else if s.parked {
            micros(*SCHEDULE_PARKED)
        } else {
            lease_end(at, s.delay)
        };
        env.last_reconciled_at = Some(at);
        env.claim_token = None;
        env.claimed_at = None;
        env.lease_expires_at = None;
        Ok(())
    }

    async fn commit(mut self) -> Result<(), Error> {
        let op = format!("complete {}", self.r);
        let stored = self
            .stored
            .take()
            .ok_or_else(|| Error::invalid(format!("{op}: not locked")))?;
        let done = if self.delete {
            self.backend.remove(stored.envelope.id)
        } else {
            self.backend.write(&stored)
        };
        done.map_err(|e| e.into_error(op))
    }
}

/// Labels as the file stores them, for the tests.
#[cfg(test)]
fn labels(pairs: &[(&str, &str)]) -> Labels {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<std::collections::BTreeMap<_, _>>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> Envelope {
        Envelope {
            id: Uuid::from_u128(7),
            external_id: "run_x".into(),
            namespace: Uuid::from_u128(1),
            name: "n".into(),
            labels: Labels::new(),
            generation: 1,
            generation_changed_at: 0,
            wake_seq: 0,
            observed_generation: 0,
            phase: "pending".into(),
            attempts: 0,
            last_error: None,
            deleted_at: None,
            next_reconcile_at: micros(SCHEDULE_IMMEDIATE),
            last_reconciled_at: None,
            claim_token: None,
            claimed_at: None,
            lease_expires_at: None,
            created_at: 0,
        }
    }

    #[test]
    fn due_at_is_the_generated_column() {
        let mut env = envelope();
        env.next_reconcile_at = 5_000;
        assert_eq!(
            env.due_at(),
            micros(SCHEDULE_IMMEDIATE),
            "unobserved generation"
        );
        env.observed_generation = 1;
        assert_eq!(env.due_at(), 5_000);
        env.next_reconcile_at = micros(*SCHEDULE_PARKED);
        assert!(!env.due(i64::MAX - 1), "parked is never due");
    }

    #[test]
    fn a_live_lease_is_not_claimable_and_an_expired_one_is() {
        let mut env = envelope();
        env.claim_token = Some(Uuid::new_v4());
        env.claimed_at = Some(100);
        env.lease_expires_at = Some(200);
        assert!(!env.due(150));
        assert!(env.due(200));
    }

    #[test]
    fn label_selection_is_containment() {
        let mut env = envelope();
        env.labels = labels(&[("a", "1"), ("b", "2")]);
        assert!(env.contains(&Labels::new()));
        assert!(env.contains(&labels(&[("a", "1")])));
        assert!(!env.contains(&labels(&[("a", "2")])));
        assert!(!env.contains(&labels(&[("c", "1")])));
    }
}
