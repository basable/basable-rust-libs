//! The store core and the creation path: [`TypedStore`] (the per-type
//! handle every caller works through) and `create` — the only path that
//! makes an object. Envelope, typed spec and typed status are born in one
//! step (invariant 1), which is what lets every other path treat "envelope
//! exists but typed row missing" as a violation instead of a case to
//! handle.
//!
//! The store is written once over a [`Backend`]: it validates, names and
//! wakes, and the backend makes each step atomic and durable. A Postgres
//! store comes from `TypedStore::bind` (the `postgres` module), a file
//! store from `TypedStore::open` (the `fs` module).
//!
//! There is deliberately no process-wide store and no in-process type
//! registry: type keys and names are static data declared in code. A
//! nanoservice constructs a handle for each type it owns, and hands clones
//! of it to the type's worker and to every writer: the handle is also where
//! the worker's wake lives (`wake.rs`).
//!
//! Scheduling note: `create` never touches `next_reconcile_at`. `due_at` is
//! derived from `observed_generation < generation`, so a new object
//! (generation 1, observed 0) is due by construction.

use basable_core::labels::{Labels, validate_labels};
use uuid::Uuid;

use crate::backend::{Backend, Created, NewObject};
use crate::error::Error;
use crate::model::{NamespacedName, Ref};
use crate::wake::Wakes;

/// The handle for one processing-object type over its backend. Cheap to
/// clone: every clone shares the backend, the type's identity and the
/// wakes of the [`crate::Worker`]s running on it, which is how a
/// [`crate::Claim`] carries its store into a spawned attempt and how a
/// write reaches the worker at once.
///
/// A write that makes an object due — `create`, `update_spec`,
/// `mark_deleted`, `nudge`, a completion that leaves it due now — signals
/// every worker running on this handle or a clone of it once it has
/// committed, and a completion that leaves it due within one poll interval
/// arms a timer that signals them when it is. A store bound separately for
/// the same type shares none of that, as one in another process could not:
/// its writes reach these workers through their poll.
pub struct TypedStore<S, T, B> {
    pub(crate) inner: std::sync::Arc<StoreInner<S, T, B>>,
}

/// What every clone of a store shares.
pub(crate) struct StoreInner<S, T, B> {
    pub(crate) name: &'static str,
    pub(crate) type_key: i16,
    pub(crate) public_id_prefix: &'static str,
    pub(crate) backend: B,
    /// The wakes of the workers running on this store.
    pub(crate) wakes: std::sync::Arc<Wakes>,
    _marker: std::marker::PhantomData<fn() -> (S, T)>,
}

impl<S, T, B> Clone for TypedStore<S, T, B> {
    fn clone(&self) -> Self {
        TypedStore {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

impl<S, T, B> std::fmt::Debug for TypedStore<S, T, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedStore")
            .field("type", &self.inner.name)
            .field("key", &self.inner.type_key)
            .finish()
    }
}

impl<S, T, B> TypedStore<S, T, B> {
    /// A handle over a backend whose declaration has been validated.
    pub(crate) fn from_backend(
        name: &'static str,
        type_key: i16,
        public_id_prefix: &'static str,
        backend: B,
    ) -> TypedStore<S, T, B> {
        TypedStore {
            inner: std::sync::Arc::new(StoreInner {
                name,
                type_key,
                public_id_prefix,
                backend,
                wakes: std::sync::Arc::default(),
                _marker: std::marker::PhantomData,
            }),
        }
    }

    /// The registry name of the handle's type.
    pub fn name(&self) -> &'static str {
        self.inner.name
    }

    /// The registry key of the handle's type.
    pub fn type_key(&self) -> i16 {
        self.inner.type_key
    }

    /// A reference to an object of the handle's type.
    pub fn r#ref(&self, id: Uuid) -> Ref {
        Ref::new(self.inner.name, id)
    }

    /// The public id an object of this type carries as its `external_id`:
    /// deterministic, usable before, during and after the object's lifetime.
    pub fn public_id(&self, id: Uuid) -> String {
        basable_publicid::encode(self.inner.public_id_prefix, id)
    }

    /// Validates a caller-supplied ref against the handle's type.
    pub(crate) fn check_ref(&self, r: &Ref) -> Result<(), Error> {
        r.validate()?;
        if r.processing_object_type != self.inner.name {
            return Err(Error::invalid(format!(
                "ref {r} used with the {:?} typed store",
                self.inner.name
            )));
        }
        Ok(())
    }
}

impl<S, T, B> TypedStore<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// Inserts envelope, typed spec and typed status in one step, and wakes
    /// this store's workers once it has committed. The id is client-minted:
    /// it is the adoption handle that makes creation safe to retry across an
    /// ambiguous commit (invariant 5). The `external_id` is always derived
    /// from it, never supplied.
    ///
    /// A create that finds the `(namespace, name)` pair held by another live
    /// object of the type fails with [`Error::NameTaken`]; a deleting object
    /// is no longer a live holder. If the id already exists, the earlier
    /// attempt's commit landed and this call adopts it, writing nothing and
    /// waking nobody — provided it presents the identity the object was
    /// born with, name AND labels (a mismatch is [`Error::InvalidConfig`]:
    /// an ambiguous-commit retry must never believe labels landed that did
    /// not). An existing object that is already deleting is
    /// [`Error::Deleting`].
    ///
    /// Under Postgres, domain natural keys are constraints on the typed spec
    /// table, so a concurrent-create race for the same natural key surfaces
    /// as the adapter's unique violation (`Error::Sql`) for the owning
    /// nanoservice to classify.
    pub async fn create(
        &self,
        id: Uuid,
        name: NamespacedName,
        spec: &S,
        status: &T,
        opts: CreateOptions,
    ) -> Result<Ref, Error> {
        if id.is_nil() {
            return Err(Error::invalid("create requires a client-minted id"));
        }
        name.validate()?;
        let r = self.r#ref(id);
        validate_labels(&opts.labels)
            .map_err(|e| Error::invalid(format!("create {r}: labels: {e}")))?;
        let external_id = self.public_id(id);
        let created = self
            .inner
            .backend
            .create(NewObject {
                r: &r,
                external_id: &external_id,
                name: &name,
                labels: &opts.labels,
                spec,
                status,
            })
            .await?;
        if created == Created::Inserted {
            self.inner.wakes.signal();
        }
        Ok(r)
    }
}

/// Optional create behaviour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateOptions {
    /// The envelope's labels, immutable for the object's lifetime: claim
    /// routing partitions a type's row space by them, and a label flip would
    /// move a possibly-claimed object between logical workers with
    /// different lease policies. Empty stores none.
    pub labels: Labels,
}

impl CreateOptions {
    /// No labels.
    pub fn none() -> CreateOptions {
        CreateOptions::default()
    }

    /// With these labels.
    pub fn labels(labels: Labels) -> CreateOptions {
        CreateOptions { labels }
    }
}
