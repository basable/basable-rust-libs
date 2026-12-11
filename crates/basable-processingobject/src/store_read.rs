//! The read path: `read` (one object) and `read_many` (a batch). Reads are
//! pure — no writes, no scheduling effects — and each call reads one
//! snapshot (a `REPEATABLE READ READ ONLY` transaction under Postgres, the
//! type directory's shared lock under the file backend), so envelope and
//! typed rows come from a single snapshot: a [`Meta`] can never describe an older completion
//! than the status it is returned with.
//!
//! A domain list — by the columns of the typed tables — stays a query on
//! those tables in the nanoservice's own `repository.rs`, batch-loaded with
//! `read_many`, so filtering SQL lives where the columns do and the
//! framework read is O(1) queries per batch. The one framework list is the
//! envelope page of `list.rs`: newest first, by namespace, labels, phase and
//! deletion intent, which are the envelope's columns.

use uuid::Uuid;

use crate::backend::Backend;
use crate::error::Error;
use crate::model::{Object, Ref};
use crate::store::TypedStore;

impl<S, T, B> TypedStore<S, T, B>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    B: Backend<S, T>,
{
    /// One object — envelope snapshot plus typed spec and status from a
    /// single snapshot — or [`Error::NotFound`].
    pub async fn read(&self, r: &Ref) -> Result<Object<S, T>, Error> {
        self.check_ref(r)?;
        let mut objs = self.read_many(std::slice::from_ref(&r.id)).await?;
        if objs.is_empty() {
            return Err(Error::NotFound(r.clone()));
        }
        Ok(objs.swap_remove(0))
    }

    /// The objects for the given ids, in input order, from one consistent
    /// snapshot. Ids that no longer exist are simply absent — a batch
    /// assembled from a domain query may race a deletion, and that is the
    /// caller's normal case. An envelope whose typed row is missing is
    /// [`Error::Invariant`].
    pub async fn read_many(&self, ids: &[Uuid]) -> Result<Vec<Object<S, T>>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.inner.backend.read_many(ids).await
    }
}
