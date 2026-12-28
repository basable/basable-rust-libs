//! The Postgres backend, the default: a type's objects live in its
//! envelope partition `processing_object_<name>` and its typed spec and
//! status tables, written through the type's [`Adapter`] inside
//! framework-owned transactions. Every statement here is the one the store
//! ran before the backends were split out (porting note 108); the
//! invariants are kept by row locks (`FOR UPDATE`, `SKIP LOCKED` for the
//! claim scan), one transaction per step, savepoints around the status and
//! deletion writes of a completion, and the schema's constraints. Every
//! timestamp is the database's `clock_timestamp()`.
//!
//! [`TypedStore::bind`] is the entry point: it validates the declaration,
//! checks the registry row and probes the partition, so a missing
//! migration is a boot failure.

use std::collections::HashMap;
use std::time::Duration;

use basable_core::labels::Labels;
use basable_db::{NanoPool, Stateful, begin_snapshot, sqlstate};
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgArguments, PgRow};
use sqlx::query::Query;
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, Executor, PgConnection, PgPool, Row as _};
use uuid::Uuid;

use crate::backend::{
    Backend, Claimed, CompletionTx, Created, Locked, Mutate, NewObject, Sealed, Settle,
    StatusWrite, check_adoption, pair,
};
use crate::complete::wrap;
use crate::decl::{Adapter, ProcessingObjectType, WorkerConfig};
use crate::error::Error;
use crate::list::{Cursor, Deleting, ListQuery, Page};
use crate::model::{
    Meta, NamespacedName, Object, Phase, Ref, Row, SCHEDULE_PARKED, SCHEDULE_PARKED_SQL,
};
use crate::store::TypedStore;
use crate::tx::Tx;

/// The Postgres backend of one type: its pool, its partition and its
/// adapter.
pub struct Postgres<A> {
    pool: PgPool,
    adapter: A,
    /// `processing_object_<name>`, the partition every statement targets.
    partition: String,
    name: &'static str,
    type_key: i16,
}

impl<A> Sealed for Postgres<A> {}

impl<S, T, A> TypedStore<S, T, Postgres<A>>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    A: Adapter<S, T>,
{
    /// Validates the declaration, verifies the database knows this type —
    /// the registry row under the declared key and name, the partition
    /// reachable — and returns the handle. It fails at boot rather than
    /// letting the first create discover a missing migration.
    pub async fn bind<N: Stateful>(
        pool: &NanoPool<N>,
        decl: ProcessingObjectType<S, T, A>,
    ) -> Result<TypedStore<S, T, Postgres<A>>, Error> {
        decl.validate()?;
        let partition = decl.partition();
        verify_type_schema(
            pool.pool(),
            decl.type_key,
            decl.name,
            decl.public_id_prefix,
            &partition,
        )
        .await?;
        let ProcessingObjectType {
            name,
            type_key,
            public_id_prefix,
            adapter,
            ..
        } = decl;
        Ok(TypedStore::from_backend(
            name,
            type_key,
            public_id_prefix,
            Postgres {
                pool: pool.pool().clone(),
                adapter,
                partition,
                name,
                type_key,
            },
        ))
    }
}

/// Checks the registry row and probes the partition with an insert that is
/// always rolled back: the exact failure a real create would hit (no
/// registry row, no partition, the wrong owner) without leaving a row.
async fn verify_type_schema(
    pool: &PgPool,
    key: i16,
    name: &str,
    prefix: &str,
    partition: &str,
) -> Result<(), Error> {
    let registered: Option<(String,)> =
        sqlx::query_as("SELECT name FROM basable.processing_object_type WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .map_err(|e| Error::sql(format!("verify type {name:?} registration"), e))?;
    match registered {
        None => {
            return Err(Error::invalid(format!(
                "type {name:?}: no processing_object_type row for key {key} — the type's migration has not run"
            )));
        }
        Some((db_name,)) if db_name != name => {
            return Err(Error::invalid(format!(
                "type key {key} is registered in the database as {db_name:?}, not {name:?}"
            )));
        }
        Some(_) => {}
    }
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| Error::sql(format!("verify type {name:?} partition: begin"), e))?;
    // The probe's own fresh uuid doubles as the namespace, so the identity
    // columns are satisfied without colliding with a real pair.
    let probe = Uuid::new_v4();
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO {partition} (processing_object_type_key, id, external_id, name, namespace)
         VALUES ($1, $2, $3, 'schema-probe', $2)"
    )))
    .bind(key)
    .bind(probe)
    .bind(basable_publicid::encode(prefix, probe))
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        Error::invalid(format!(
            "type {name:?}: envelope partition {partition} for key {key} is missing or unusable: {e}"
        ))
    })?;
    tx.rollback()
        .await
        .map_err(|e| Error::sql(format!("verify type {name:?} partition: rollback"), e))?;
    Ok(())
}

/// The envelope read column set, kept next to its scanner ([`scan_meta`]) —
/// the two must stay in lockstep. `next_reconcile_at` scans as a plain
/// timestamp: the sentinels are ordinary values.
const META_COLUMNS: &str = "id, external_id, name, namespace, labels, generation, \
     generation_changed_at, wake_seq, observed_generation, phase, attempts, last_error, \
     deleted_at, next_reconcile_at, last_reconciled_at, claimed_at, lease_expires_at, created_at";

/// Scans one `META_COLUMNS` row into `(id, Meta)`, mapping SQL NULLs to
/// their Rust defaults.
fn scan_meta(row: &PgRow) -> Result<(Uuid, Meta), sqlx::Error> {
    let id: Uuid = row.try_get("id")?;
    let phase: String = row.try_get("phase")?;
    let phase = Phase::parse(&phase).ok_or_else(|| {
        sqlx::Error::Decode(format!("processing object {id}: unknown phase {phase:?}").into())
    })?;
    let labels: Option<Json<Labels>> = row.try_get("labels")?;
    let last_error: Option<String> = row.try_get("last_error")?;
    let meta = Meta {
        external_id: row.try_get("external_id")?,
        name: NamespacedName {
            namespace: row.try_get("namespace")?,
            name: row.try_get("name")?,
        },
        labels: labels.map(|j| j.0).unwrap_or_default(),
        generation: row.try_get("generation")?,
        generation_changed_at: row.try_get::<DateTime<Utc>, _>("generation_changed_at")?,
        wake_seq: row.try_get("wake_seq")?,
        observed_generation: row.try_get("observed_generation")?,
        phase,
        attempts: row.try_get("attempts")?,
        last_error: last_error.unwrap_or_default(),
        deleted_at: row.try_get("deleted_at")?,
        next_reconcile_at: row.try_get("next_reconcile_at")?,
        last_reconciled_at: row.try_get("last_reconciled_at")?,
        claimed_at: row.try_get("claimed_at")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        created_at: row.try_get("created_at")?,
    };
    Ok((id, meta))
}

/// Renders a validated, non-empty label selector as the claim scan's
/// containment predicate — a SQL LITERAL, so a per-partition partial index
/// on `labels @> '{…}'` would be usable from this text. Injection safety is
/// by construction: the label charset excludes `'` and `\`, and the ordered
/// map renders sorted keys, so equal selectors render byte-identically.
fn label_selector_sql(selector: &Labels) -> Result<String, Error> {
    let rendered = serde_json::to_string(selector)
        .map_err(|e| Error::invalid(format!("render label selector: {e}")))?;
    Ok(format!("  AND labels @> '{rendered}'::jsonb\n"))
}

impl<A> Postgres<A> {
    fn r#ref(&self, id: Uuid) -> Ref {
        Ref::new(self.name, id)
    }

    /// Locks the envelope for an intent write and returns `deleted_at`:
    /// `update_spec` rejects a deleting object, `mark_deleted` uses it for
    /// idempotency, `nudge` locks only.
    async fn lock_for_intent(
        &self,
        conn: &mut PgConnection,
        r: &Ref,
        op: &str,
    ) -> Result<Option<DateTime<Utc>>, Error> {
        let row: Option<(Option<DateTime<Utc>>,)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT deleted_at FROM {} WHERE id = $1 FOR UPDATE",
            self.partition
        )))
        .bind(r.id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Error::sql(format!("{op} {r}: lock envelope"), e))?;
        match row {
            Some((deleted_at,)) => Ok(deleted_at),
            None => Err(Error::NotFound(r.clone())),
        }
    }

    /// Loads the typed row for one object inside a framework transaction. A
    /// missing row under an existing envelope is corruption (invariant 1).
    async fn read_row_tx<S, T>(&self, conn: &mut PgConnection, r: &Ref) -> Result<Row<S, T>, Error>
    where
        A: Adapter<S, T>,
    {
        let mut rtx = Tx::new(conn);
        let mut rows = self
            .adapter
            .read_rows(&mut rtx, std::slice::from_ref(&r.id))
            .await
            .map_err(|e| Error::sql(format!("read typed row {r}"), e))?;
        if rows.len() != 1 || rows[0].id != r.id {
            return Err(Error::Invariant(format!("envelope {r} has no typed row")));
        }
        Ok(rows.swap_remove(0))
    }

    /// Loads the typed rows of `envelopes` in one adapter call inside `tx`
    /// and pairs them up, keeping the envelopes' order. Shared by
    /// `read_many` and `list`, which differ only in how they pick and order
    /// envelopes.
    async fn attach_typed<S, T>(
        &self,
        tx: &mut PgConnection,
        op: &str,
        envelopes: Vec<(Uuid, Meta)>,
    ) -> Result<Vec<Object<S, T>>, Error>
    where
        A: Adapter<S, T>,
    {
        if envelopes.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = envelopes.iter().map(|(id, _)| *id).collect();
        let typed = {
            let mut rtx = Tx::new(tx);
            self.adapter
                .read_rows(&mut rtx, &ids)
                .await
                .map_err(|e| Error::sql(format!("{op}: typed rows"), e))?
        };
        pair(envelopes, typed, self.name)
    }

    /// The page statement and its binds, in order. The label predicate is
    /// the claim scan's literal, so it is byte-identical to the selector a
    /// logical worker claims by and rides the same GIN index.
    fn list_sql(&self, q: &ListQuery) -> Result<(String, Binds), Error> {
        let mut binds = Binds::default();
        let mut sql = format!(
            "SELECT {META_COLUMNS} FROM {}\n WHERE TRUE\n",
            self.partition
        );
        if let Some(ns) = q.namespace {
            let n = binds.push(Bind::Uuid(ns));
            sql.push_str(&format!("  AND namespace = ${n}\n"));
        }
        if !q.labels.is_empty() {
            sql.push_str(&label_selector_sql(&q.labels)?);
        }
        if let Some(phase) = q.phase {
            let n = binds.push(Bind::Text(phase.as_str()));
            sql.push_str(&format!("  AND phase = ${n}\n"));
        }
        match q.deleting {
            Deleting::Include => {}
            Deleting::Exclude => sql.push_str("  AND deleted_at IS NULL\n"),
            Deleting::Only => sql.push_str("  AND deleted_at IS NOT NULL\n"),
        }
        if let Some(c) = q.after {
            let at = binds.push(Bind::Timestamp(c.created_at));
            let id = binds.push(Bind::Uuid(c.id));
            sql.push_str(&format!(
                "  AND (created_at, id) < (${at}::timestamptz, ${id}::uuid)\n"
            ));
        }
        let limit = binds.push(Bind::Int(i64::from(q.limit) + 1));
        sql.push_str(&format!(
            " ORDER BY created_at DESC, id DESC\n LIMIT ${limit}"
        ));
        Ok((sql, binds))
    }

    /// The liveness canary for label-filtered claiming — a diagnostic, never
    /// enforcement. A row created with NO labels matches no equality
    /// selector and is never claimed by ANY filtered worker; this probe runs
    /// only when a filtered scan came back empty.
    async fn warn_unroutable_due_rows(&self, conn: &mut PgConnection) {
        let unroutable: Result<(bool,), _> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT EXISTS (
                 SELECT 1 FROM {}
                 WHERE due_at < {SCHEDULE_PARKED_SQL}
                   AND due_at <= now()
                   AND (claim_token IS NULL OR lease_expires_at <= now())
                   AND labels IS NULL
             )",
            self.partition
        )))
        .fetch_one(&mut *conn)
        .await;
        // A failed canary probe must never fail the claim path.
        if let Ok((true,)) = unroutable {
            tracing::warn!(
                processing_object_type = self.name,
                "label-filtered claim scan found no work while unlabelled due rows exist — rows without labels are never claimed by filtered workers"
            );
        }
    }
}

impl<S, T, A> Backend<S, T> for Postgres<A>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    A: Adapter<S, T>,
{
    type Completion<'a> = PgCompletion<'a, A>;

    async fn create(&self, new: NewObject<'_, S, T>) -> Result<Created, Error> {
        let r = new.r;
        let name = new.name;
        let op = |what: &str| format!("create {r}: {what}");

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(op("begin"), e))?;
        // An empty map stores NULL, preserving the labels CHECK's semantics
        // and the GIN index's partial predicate.
        let labels: Option<Json<&Labels>> = if new.labels.is_empty() {
            None
        } else {
            Some(Json(new.labels))
        };
        let inserted = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {} (processing_object_type_key, id, external_id, name, namespace, labels)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (processing_object_type_key, id) DO NOTHING",
            self.partition
        )))
        .bind(self.type_key)
        .bind(r.id)
        .bind(new.external_id)
        .bind(&name.name)
        .bind(name.namespace)
        .bind(labels)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            if sqlstate::is_unique_violation(&e) {
                // The envelope INSERT can raise no other unique violation:
                // the primary key is the ON CONFLICT arbiter and external_id
                // is a bijection of the id.
                Error::NameTaken {
                    r: r.clone(),
                    name: name.clone(),
                }
            } else {
                Error::sql(op("insert envelope"), e)
            }
        })?;

        if inserted.rows_affected() == 0 {
            // The id exists: our own earlier create. Adopt it — unless it is
            // already being torn down or was born under a different identity.
            let row = sqlx::query(AssertSqlSafe(format!(
                "SELECT deleted_at, name, namespace, labels FROM {} WHERE id = $1",
                self.partition
            )))
            .bind(r.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| Error::sql(op("inspect existing"), e))?;
            let deleted_at: Option<DateTime<Utc>> = row
                .try_get("deleted_at")
                .map_err(|e| Error::sql(op("inspect existing"), e))?;
            let stored = NamespacedName {
                namespace: row
                    .try_get("namespace")
                    .map_err(|e| Error::sql(op("inspect existing"), e))?,
                name: row
                    .try_get("name")
                    .map_err(|e| Error::sql(op("inspect existing"), e))?,
            };
            let stored_labels: Option<Json<Labels>> = row
                .try_get("labels")
                .map_err(|e| Error::sql(op("inspect existing"), e))?;
            let stored_labels = stored_labels.map(|j| j.0).unwrap_or_default();
            check_adoption(
                r,
                deleted_at.is_some(),
                &stored,
                name,
                &stored_labels,
                new.labels,
            )?;
            return Ok(Created::Adopted);
        }

        {
            let conn: &mut PgConnection = &mut tx;
            let mut rtx = Tx::new(conn);
            self.adapter
                .insert_spec(&mut rtx, r, new.spec)
                .await
                .map_err(|e| Error::sql(op("insert typed spec"), e))?;
            self.adapter
                .insert_status(&mut rtx, r, new.status)
                .await
                .map_err(|e| Error::sql(op("insert typed status"), e))?;
        }
        tx.commit().await.map_err(|e| {
            Error::commit(format!("create {r} (retry with the same id to adopt)"), e)
        })?;
        Ok(Created::Inserted)
    }

    async fn update_spec<'a>(&'a self, r: &'a Ref, mutate: Mutate<'a, S, T>) -> Result<(), Error> {
        let op = "update spec";
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("{op} {r}: begin"), e))?;
        if self.lock_for_intent(&mut tx, r, op).await?.is_some() {
            return Err(Error::Deleting(r.clone()));
        }
        let mut row: Row<S, T> = self.read_row_tx(&mut tx, r).await?;
        mutate(&mut row.spec, &row.status).map_err(Error::Mutate)?;
        {
            let conn: &mut PgConnection = &mut tx;
            let mut rtx = Tx::new(conn);
            self.adapter
                .write_spec(&mut rtx, r, &row.spec)
                .await
                .map_err(|e| Error::sql(format!("{op} {r}: write typed spec"), e))?;
        }
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {}
             SET generation = generation + 1,
                 generation_changed_at = clock_timestamp(),
                 wake_seq = wake_seq + 1,
                 attempts = 0
             WHERE id = $1",
            self.partition
        )))
        .bind(r.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op} {r}: advance envelope"), e))?;
        tx.commit()
            .await
            .map_err(|e| Error::commit(format!("{op} {r}"), e))?;
        Ok(())
    }

    async fn mark_deleted(&self, r: &Ref) -> Result<bool, Error> {
        let op = "mark deleted";
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("{op} {r}: begin"), e))?;
        if self.lock_for_intent(&mut tx, r, op).await?.is_some() {
            return Ok(false);
        }
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {}
             SET deleted_at = clock_timestamp(),
                 generation = generation + 1,
                 generation_changed_at = clock_timestamp(),
                 wake_seq = wake_seq + 1,
                 attempts = 0
             WHERE id = $1",
            self.partition
        )))
        .bind(r.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op} {r}: stamp deletion"), e))?;
        tx.commit()
            .await
            .map_err(|e| Error::commit(format!("{op} {r}"), e))?;
        Ok(true)
    }

    async fn nudge(&self, r: &Ref) -> Result<(), Error> {
        let op = "nudge";
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("{op} {r}: begin"), e))?;
        self.lock_for_intent(&mut tx, r, op).await?;
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {}
             SET wake_seq = wake_seq + 1,
                 next_reconcile_at = LEAST(next_reconcile_at, clock_timestamp())
             WHERE id = $1",
            self.partition
        )))
        .bind(r.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op} {r}: advance wake"), e))?;
        tx.commit()
            .await
            .map_err(|e| Error::commit(format!("{op} {r}"), e))?;
        Ok(())
    }

    async fn read_many(&self, ids: &[Uuid]) -> Result<Vec<Object<S, T>>, Error> {
        let op = format!("read {} batch", self.name);
        let mut tx = begin_snapshot(&self.pool)
            .await
            .map_err(|e| Error::sql(format!("{op}: begin"), e))?;
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {META_COLUMNS} FROM {} WHERE id = ANY($1)",
            self.partition
        )))
        .bind(ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op}: envelopes"), e))?;
        let mut metas: HashMap<Uuid, Meta> = HashMap::with_capacity(rows.len());
        for row in &rows {
            let (id, meta) =
                scan_meta(row).map_err(|e| Error::sql(format!("{op}: scan envelope"), e))?;
            metas.insert(id, meta);
        }
        if metas.is_empty() {
            return Ok(Vec::new());
        }
        // Input order, the gone skipped: absence is the caller's normal case.
        let envelopes: Vec<(Uuid, Meta)> = ids
            .iter()
            .filter_map(|id| metas.remove(id).map(|meta| (*id, meta)))
            .collect();
        self.attach_typed(&mut tx, &op, envelopes).await
    }

    async fn list(&self, q: &ListQuery) -> Result<Page<S, T>, Error> {
        let op = format!("list {} page", self.name);
        let (sql, binds) = self.list_sql(q)?;
        let mut tx = begin_snapshot(&self.pool)
            .await
            .map_err(|e| Error::sql(format!("{op}: begin"), e))?;
        let rows = binds
            .apply(sqlx::query(AssertSqlSafe(sql)))
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| Error::sql(format!("{op}: envelopes"), e))?;
        let mut envelopes: Vec<(Uuid, Meta)> = Vec::with_capacity(rows.len());
        for row in &rows {
            envelopes
                .push(scan_meta(row).map_err(|e| Error::sql(format!("{op}: scan envelope"), e))?);
        }
        // One past the page tells whether a next page exists; it is never
        // returned.
        let more = envelopes.len() > q.limit as usize;
        envelopes.truncate(q.limit as usize);
        let items = self.attach_typed(&mut tx, &op, envelopes).await?;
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
        let name = self.name;
        let op = format!("claim {name} batch");
        let selector = if cfg.label_selector.is_empty() {
            String::new()
        } else {
            label_selector_sql(&cfg.label_selector)?
        };

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("{op}: begin"), e))?;

        // One statement claims the batch and returns the post-update
        // envelopes — which ARE the claim-time snapshots. The redundant
        // literal `due_at < <parked>` comparison exists for the partial scan
        // index: the planner cannot prove the index predicate from
        // `due_at <= now()`, only from this literal.
        let partition = &self.partition;
        let meta_o = META_COLUMNS
            .split(", ")
            .map(|c| format!("o.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(AssertSqlSafe(format!(
            "UPDATE {partition} o
             SET claim_token = gen_random_uuid(),
                 claimed_at = clock_timestamp(),
                 lease_expires_at = clock_timestamp() + make_interval(secs => $2),
                 last_reconciled_at = CASE
                     WHEN o.claim_token IS NOT NULL THEN clock_timestamp()
                     ELSE o.last_reconciled_at
                 END
             FROM (
                 SELECT id, claim_token IS NOT NULL AS adopted
                 FROM {partition}
                 WHERE due_at < {SCHEDULE_PARKED_SQL}
                   AND due_at <= now()
                   AND (claim_token IS NULL OR lease_expires_at <= now())
                 {selector}
                 ORDER BY due_at ASC, last_reconciled_at ASC NULLS FIRST, id ASC
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED
             ) due
             WHERE o.id = due.id
             RETURNING {meta_o}, o.claim_token, due.adopted"
        )))
        .bind(i64::from(cfg.batch_size))
        .bind(lease.as_secs_f64())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op}: scan"), e))?;

        let mut claimed: Vec<(Uuid, Meta, Uuid, bool)> = Vec::with_capacity(rows.len());
        for row in &rows {
            let (id, meta) =
                scan_meta(row).map_err(|e| Error::sql(format!("{op}: scan claimed row"), e))?;
            let token: Uuid = row
                .try_get("claim_token")
                .map_err(|e| Error::sql(format!("{op}: scan claimed row"), e))?;
            let adopted: bool = row
                .try_get("adopted")
                .map_err(|e| Error::sql(format!("{op}: scan claimed row"), e))?;
            claimed.push((id, meta, token, adopted));
        }
        if claimed.is_empty() {
            if !cfg.label_selector.is_empty() {
                self.warn_unroutable_due_rows(&mut tx).await;
            }
            return Ok(Vec::new());
        }

        let ids: Vec<Uuid> = claimed.iter().map(|(id, ..)| *id).collect();
        let typed = {
            let conn: &mut PgConnection = &mut tx;
            let mut rtx = Tx::new(conn);
            self.adapter
                .read_rows(&mut rtx, &ids)
                .await
                .map_err(|e| Error::sql(format!("{op}: typed rows"), e))?
        };
        let mut by_id: HashMap<Uuid, Row<S, T>> = HashMap::with_capacity(typed.len());
        for row in typed {
            by_id.insert(row.id, row);
        }

        let mut out = Vec::with_capacity(claimed.len());
        for (id, meta, token, adopted) in claimed {
            let Some(row) = by_id.remove(&id) else {
                // Corruption (invariant 1), but failing the whole batch
                // would let one broken row halt the entire type on every
                // claim scan. Claim it and drop it: loud here, then the
                // lease expires and the adoption bump rotates it behind
                // healthy work.
                tracing::error!(
                    processing_object_type = name,
                    %id,
                    invariant = 1,
                    "processing object envelope has no typed row — dropping from claim batch"
                );
                continue;
            };
            out.push(Claimed {
                object: Object {
                    meta,
                    id,
                    spec: row.spec,
                    status: row.status,
                },
                token,
                adopted,
            });
        }
        tx.commit()
            .await
            .map_err(|e| Error::commit(op.clone(), e))?;
        Ok(out)
    }

    async fn heartbeat(&self, id: Uuid, token: Uuid, lease: Duration) -> Result<bool, Error> {
        let done = sqlx::query(AssertSqlSafe(format!(
            "UPDATE {} SET lease_expires_at = clock_timestamp() + make_interval(secs => $1)
             WHERE id = $2 AND claim_token = $3",
            self.partition
        )))
        .bind(lease.as_secs_f64())
        .bind(id)
        .bind(token)
        .execute(&self.pool)
        .await
        .map_err(|e| Error::sql(format!("heartbeat {}", self.r#ref(id)), e))?;
        Ok(done.rows_affected() > 0)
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
        let partition = &self.partition;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("{op}: begin"), e))?;
        let held: Option<(Option<Uuid>,)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT claim_token FROM {partition} WHERE id = $1 FOR UPDATE"
        )))
        .bind(r.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op}: lock"), e))?;
        let Some((held,)) = held else {
            return Ok(false);
        };
        proof()?;
        if held != Some(token) {
            return Ok(false);
        }
        {
            let conn: &mut PgConnection = &mut tx;
            let mut rtx = Tx::new(conn);
            self.adapter
                .write_status(&mut rtx, r, status)
                .await
                .map_err(|e| Error::sql(op.clone(), e))?;
        }
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {partition} SET lease_expires_at = clock_timestamp() + make_interval(secs => $2)
             WHERE id = $1"
        )))
        .bind(r.id)
        .bind(lease.as_secs_f64())
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::sql(format!("{op}: extend lease"), e))?;
        tx.commit()
            .await
            .map_err(|e| Error::commit(op.clone(), e))?;
        Ok(true)
    }

    async fn begin_completion<'a>(&'a self, r: &'a Ref) -> Result<PgCompletion<'a, A>, Error> {
        let tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Error::sql(format!("complete {r}: begin"), e))?;
        Ok(PgCompletion {
            backend: self,
            r,
            tx,
        })
    }
}

/// A completion's transaction under Postgres: the envelope row locked
/// `FOR UPDATE` from `lock` to `commit`.
pub struct PgCompletion<'a, A> {
    backend: &'a Postgres<A>,
    r: &'a Ref,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

impl<'a, S, T, A> CompletionTx<S, T> for PgCompletion<'a, A>
where
    S: Send + Sync + 'static,
    T: Send + Sync + 'static,
    A: Adapter<S, T>,
{
    async fn lock(&mut self) -> Result<Option<Locked>, Error> {
        let r = self.r;
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {META_COLUMNS}, claim_token FROM {} WHERE id = $1 FOR UPDATE",
            self.backend.partition
        )))
        .bind(r.id)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(|e| Error::sql(format!("complete {r}: lock"), e))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (_, meta) =
            scan_meta(&row).map_err(|e| Error::sql(format!("complete {r}: lock"), e))?;
        let token: Option<Uuid> = row
            .try_get("claim_token")
            .map_err(|e| Error::sql(format!("complete {r}: lock"), e))?;
        Ok(Some(Locked { meta, token }))
    }

    async fn write_status(&mut self, status: &T) -> Result<StatusWrite, Error> {
        // Under a savepoint: a status row rejected by a constraint is
        // deterministic, and without the savepoint the completion would
        // abort forever, a silent livelock.
        let r = self.r;
        let op = format!("complete {r}");
        self.tx
            .execute("SAVEPOINT complete_status")
            .await
            .map_err(|e| Error::sql(format!("{op}: status savepoint"), e))?;
        let written = {
            let conn: &mut PgConnection = &mut self.tx;
            let mut rtx = Tx::new(conn);
            self.backend.adapter.write_status(&mut rtx, r, status).await
        };
        match written {
            Ok(()) => {
                self.tx
                    .execute("RELEASE SAVEPOINT complete_status")
                    .await
                    .map_err(|e| Error::sql(format!("{op}: release status savepoint"), e))?;
                Ok(StatusWrite::Written)
            }
            Err(e) if sqlstate::is_integrity_violation(&e) => {
                self.tx
                    .execute("ROLLBACK TO SAVEPOINT complete_status")
                    .await
                    .map_err(|re| {
                        Error::sql(format!("{op}: write status: {e} (rollback savepoint)"), re)
                    })?;
                Ok(StatusWrite::Rejected(wrap(
                    "status rejected by constraint",
                    std::sync::Arc::new(e),
                )))
            }
            Err(e) => Err(Error::sql(format!("{op}: write status"), e)),
        }
    }

    async fn delete(&mut self, claim_meta: &Meta) -> Result<Option<String>, Error> {
        let r = self.r;
        let op = format!("complete delete {r}");
        self.tx
            .execute("SAVEPOINT complete_delete")
            .await
            .map_err(|e| Error::sql(format!("{op}: savepoint"), e))?;
        let delete_err: Option<String> = async {
            let row: Row<S, T> = match self.backend.read_row_tx(&mut self.tx, r).await {
                Ok(row) => row,
                Err(e) => return Some(e.to_string()),
            };
            let current = Object {
                meta: claim_meta.clone(),
                id: r.id,
                spec: row.spec,
                status: row.status,
            };
            {
                let conn: &mut PgConnection = &mut self.tx;
                let mut rtx = Tx::new(conn);
                if let Err(e) = self
                    .backend
                    .adapter
                    .finalize_delete(&mut rtx, &current)
                    .await
                {
                    return Some(e.to_string());
                }
            }
            sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM {} WHERE id = $1",
                self.backend.partition
            )))
            .bind(r.id)
            .execute(&mut *self.tx)
            .await
            .err()
            .map(|e| e.to_string())
        }
        .await;
        match delete_err {
            None => {
                self.tx
                    .execute("RELEASE SAVEPOINT complete_delete")
                    .await
                    .map_err(|e| Error::sql(format!("{op}: release savepoint"), e))?;
                Ok(None)
            }
            Some(delete_err) => {
                self.tx
                    .execute("ROLLBACK TO SAVEPOINT complete_delete")
                    .await
                    .map_err(|e| {
                        Error::sql(format!("{op}: {delete_err} (rollback savepoint)"), e)
                    })?;
                Ok(Some(delete_err))
            }
        }
    }

    async fn finalize_absent(mut self, claimed: &Object<S, T>) {
        // A teardown that fails here is the same failure a direct delete
        // would have recorded; the object is gone either way.
        let finalized = {
            let conn: &mut PgConnection = &mut self.tx;
            let mut rtx = Tx::new(conn);
            self.backend
                .adapter
                .finalize_delete(&mut rtx, claimed)
                .await
                .is_ok()
        };
        if finalized {
            let _ = self.tx.commit().await;
        }
    }

    async fn settle(&mut self, s: &Settle) -> Result<(), Error> {
        let phase: Option<&str> = s.phase.map(Phase::as_str);
        let parked_at: DateTime<Utc> = *SCHEDULE_PARKED;
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {}
             SET observed_generation = GREATEST(observed_generation, $2),
                 attempts = $3,
                 phase = COALESCE($4, phase),
                 last_error = CASE WHEN $4 IS NULL THEN last_error ELSE $5 END,
                 next_reconcile_at = CASE
                     WHEN $6::boolean THEN clock_timestamp()
                     WHEN $7::boolean THEN $8::timestamptz
                     ELSE clock_timestamp() + make_interval(secs => $9)
                 END,
                 last_reconciled_at = clock_timestamp(),
                 claim_token = NULL, claimed_at = NULL, lease_expires_at = NULL
             WHERE id = $1",
            self.backend.partition
        )))
        .bind(self.r.id)
        .bind(s.generation)
        .bind(s.attempts)
        .bind(phase)
        .bind(s.last_error.as_deref())
        .bind(s.due_now)
        .bind(s.parked)
        .bind(parked_at)
        .bind(s.delay.as_secs_f64())
        .execute(&mut *self.tx)
        .await
        .map(|_| ())
        .map_err(|e| Error::sql(format!("complete {}: settle envelope", self.r), e))
    }

    async fn commit(self) -> Result<(), Error> {
        let op = format!("complete {}", self.r);
        self.tx.commit().await.map_err(|e| Error::commit(op, e))
    }
}

/// A bind parameter of the page statement.
enum Bind {
    Uuid(Uuid),
    Text(&'static str),
    Timestamp(DateTime<Utc>),
    Int(i64),
}

/// The page statement's binds, numbered as they are pushed.
#[derive(Default)]
struct Binds(Vec<Bind>);

impl Binds {
    /// Adds a bind and returns its 1-based placeholder number.
    fn push(&mut self, b: Bind) -> usize {
        self.0.push(b);
        self.0.len()
    }

    fn apply<'q>(
        &'q self,
        mut query: Query<'q, sqlx::Postgres, PgArguments>,
    ) -> Query<'q, sqlx::Postgres, PgArguments> {
        for b in &self.0 {
            query = match b {
                Bind::Uuid(v) => query.bind(*v),
                Bind::Text(v) => query.bind(*v),
                Bind::Timestamp(v) => query.bind(*v),
                Bind::Int(v) => query.bind(*v),
            };
        }
        query
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Pinned to its exact text, like the parked literal: a per-partition
    /// partial index on `labels @> '{…}'` would be usable only because the
    /// query carries this literal byte for byte.
    #[test]
    fn the_label_selector_renders_as_a_sorted_literal() {
        assert_eq!(
            label_selector_sql(&labels(&[("infra_type", "cloud")])).unwrap(),
            "  AND labels @> '{\"infra_type\":\"cloud\"}'::jsonb\n"
        );
        let a = label_selector_sql(&labels(&[("zone", "fsn1"), ("infra_type", "cloud")])).unwrap();
        let b = label_selector_sql(&labels(&[("infra_type", "cloud"), ("zone", "fsn1")])).unwrap();
        assert_eq!(a, b);
        assert!(a.contains("'{\"infra_type\":\"cloud\",\"zone\":\"fsn1\"}'::jsonb"));
    }
}
