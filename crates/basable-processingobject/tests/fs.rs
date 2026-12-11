//! The file backend against the framework's contract: the scenarios the
//! Postgres conformance suites pin, over `TypedStore::open` in a temp
//! directory, built from the `fs` feature alone (no sqlx, no database).
//! What Postgres enforces with a constraint is a test here: the name
//! uniqueness among live objects, the bounded `last_error`, the order of
//! generations, the generated `due_at`.
//!
//! Three scenarios have no Postgres twin: a crash between the temp file and
//! the rename, a lease that expires while the holder still runs, and two
//! processes claiming from one directory, which re-runs this test binary as
//! two children.

use std::path::{Path, PathBuf};
use std::time::Duration;

use basable_core::BoxError;
use basable_core::Ctx;
use basable_processingobject::{
    Claim, CreateOptions, Error, Fs, Json, ListQuery, NamespacedName, NoAfterComplete, Outcome,
    Phase, ProcessingObjectType, Reconciler, TypedStore, Worker, WorkerConfig,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Spec {
    content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Status {
    seen: Vec<String>,
}

type Store = TypedStore<Spec, Status, Fs>;

/// A fresh directory under the test's temp dir, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let base = std::env::var_os("TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("po-fs-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn decl() -> ProcessingObjectType<Spec, Status, Json> {
    ProcessingObjectType::new("widget", 1, "wdg", Json)
}

fn open(root: &Path) -> Store {
    TypedStore::open(root, decl()).unwrap()
}

fn ns() -> Uuid {
    Uuid::from_u128(42)
}

fn spec(content: &str) -> Spec {
    Spec {
        content: content.into(),
    }
}

async fn create(store: &Store, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    store
        .create(
            id,
            NamespacedName::new(ns(), name),
            &spec(name),
            &Status::default(),
            CreateOptions::none(),
        )
        .await
        .unwrap();
    id
}

fn cfg() -> WorkerConfig {
    WorkerConfig {
        batch_size: 10,
        ..WorkerConfig::default()
    }
}

async fn claim_one(store: &Store) -> Claim<Spec, Status, Fs> {
    let mut claims = store.claim_batch(cfg()).await.unwrap();
    assert_eq!(claims.len(), 1, "exactly one due object");
    claims.remove(0)
}

/// Moves the stored lease of `id` into the past, as the Postgres harness's
/// `force_expire_claim` does with an UPDATE.
fn expire_lease(root: &Path, id: Uuid) {
    let path = root.join("widget").join(format!("{id}.json"));
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let claimed = v["envelope"]["claimed_at"].as_i64().unwrap();
    v["envelope"]["lease_expires_at"] = (claimed + 1).into();
    std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
}

#[tokio::test]
async fn a_new_object_is_pending_and_due() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let obj = store.read(&store.r#ref(id)).await.unwrap();
    assert_eq!(obj.spec, spec("alpha"));
    assert_eq!(obj.meta.generation, 1);
    assert_eq!(obj.meta.observed_generation, 0);
    assert_eq!(obj.meta.phase, Phase::Pending);
    assert_eq!(obj.meta.external_id, store.public_id(id));
    assert!(!obj.observed_current());
    assert_eq!(store.claim_batch(cfg()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn create_adopts_its_own_id_and_refuses_a_held_name() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    // The same id with the same identity: an ambiguous-commit retry adopts.
    store
        .create(
            id,
            NamespacedName::new(ns(), "alpha"),
            &spec("alpha"),
            &Status::default(),
            CreateOptions::none(),
        )
        .await
        .unwrap();
    // The same id under another identity is a programming error.
    let other = store
        .create(
            id,
            NamespacedName::new(ns(), "beta"),
            &spec("beta"),
            &Status::default(),
            CreateOptions::none(),
        )
        .await;
    assert!(matches!(other, Err(Error::InvalidConfig(_))), "{other:?}");
    // Another id under a live object's name is taken ...
    let taken = store
        .create(
            Uuid::new_v4(),
            NamespacedName::new(ns(), "alpha"),
            &spec("alpha"),
            &Status::default(),
            CreateOptions::none(),
        )
        .await;
    assert!(matches!(taken, Err(Error::NameTaken { .. })), "{taken:?}");
    // ... and free again once that object is deleting.
    assert!(store.mark_deleted(&store.r#ref(id)).await.unwrap());
    create(&store, "alpha").await;
}

#[tokio::test]
async fn update_spec_is_new_intent_and_refuses_a_deleting_object() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let r = store.r#ref(id);

    let refused = store.update_spec(&r, |_, _| Err("no".into())).await;
    assert!(matches!(refused, Err(Error::Mutate(_))));
    assert_eq!(
        store.read(&r).await.unwrap().meta.generation,
        1,
        "nothing written"
    );

    store
        .update_spec(&r, |s, _| {
            s.content = "changed".into();
            Ok(())
        })
        .await
        .unwrap();
    let obj = store.read(&r).await.unwrap();
    assert_eq!(obj.spec, spec("changed"));
    assert_eq!((obj.meta.generation, obj.meta.wake_seq), (2, 1));

    assert!(store.mark_deleted(&r).await.unwrap());
    assert!(!store.mark_deleted(&r).await.unwrap(), "idempotent");
    let deleting = store.update_spec(&r, |_, _| Ok(())).await;
    assert!(matches!(deleting, Err(Error::Deleting(_))));
    let gone = store.nudge(&store.r#ref(Uuid::new_v4())).await;
    assert!(matches!(gone, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn a_claim_is_exclusive_and_a_completion_settles_the_envelope() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;

    let mut claim = claim_one(&store).await;
    assert!(store.claim_batch(cfg()).await.unwrap().is_empty(), "leased");
    claim
        .write_status(Status {
            seen: vec!["mid".into()],
        })
        .await
        .unwrap();
    let done = claim
        .complete(Ok(Outcome::converged_after(
            Some(Status {
                seen: vec!["mid".into(), "end".into()],
            }),
            Duration::from_secs(3600),
        )))
        .await
        .unwrap();
    assert_eq!(done.outcome().map(|_| ()), Some(()));
    assert!(!done.superseded() && !done.woken());

    let obj = store.read(&store.r#ref(id)).await.unwrap();
    assert_eq!(obj.status.seen, vec!["mid", "end"]);
    assert_eq!(obj.meta.phase, Phase::Converged);
    assert_eq!(obj.meta.observed_generation, 1);
    assert!(obj.meta.lease_expires_at.is_none() && obj.meta.claimed_at.is_none());
    assert!(obj.meta.last_reconciled_at.is_some());
    assert!(
        store.claim_batch(cfg()).await.unwrap().is_empty(),
        "not due until its schedule"
    );
    store.nudge(&store.r#ref(id)).await.unwrap();
    assert_eq!(
        store.claim_batch(cfg()).await.unwrap().len(),
        1,
        "a nudge makes it due"
    );
}

#[tokio::test]
async fn an_expired_lease_is_adopted_and_fences_its_holder() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;

    let mut first = claim_one(&store).await;
    assert!(!first.adopted());
    expire_lease(&dir.0, id);
    let second = claim_one(&store).await;
    assert!(second.adopted(), "a takeover");
    assert!(
        second.object.meta.last_reconciled_at.is_some(),
        "rotated behind fresh work"
    );

    // The predecessor's proof is still live, so only the token fences it.
    let status = first.write_status(Status::default()).await;
    assert!(matches!(status, Err(Error::Fenced)), "{status:?}");
    let done = second.complete(Ok(Outcome::converged(None))).await.unwrap();
    assert!(done.outcome().is_some());
    let late = claim_one_or_none(&store).await;
    assert!(late.is_none());
}

async fn claim_one_or_none(store: &Store) -> Option<Claim<Spec, Status, Fs>> {
    store.claim_batch(cfg()).await.unwrap().pop()
}

#[tokio::test]
async fn new_intent_during_an_attempt_supersedes_it() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let claim = claim_one(&store).await;
    store
        .update_spec(&store.r#ref(id), |s, _| {
            s.content = "newer".into();
            Ok(())
        })
        .await
        .unwrap();
    let done = claim
        .complete(Ok(Outcome::converged(Some(Status {
            seen: vec!["old".into()],
        }))))
        .await
        .unwrap();
    assert!(done.superseded());
    let obj = store.read(&store.r#ref(id)).await.unwrap();
    assert_eq!(
        obj.status.seen,
        vec!["old"],
        "the observation still commits"
    );
    assert_eq!(
        obj.meta.phase,
        Phase::Pending,
        "the bookkeeping is the newer intent's"
    );
    assert!(!obj.observed_current());
    assert_eq!(
        store.claim_batch(cfg()).await.unwrap().len(),
        1,
        "due again at once"
    );
}

#[tokio::test]
async fn retries_back_off_and_exhaustion_parks() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let r = store.r#ref(id);
    let policy = WorkerConfig {
        max_attempts: 2,
        ..cfg()
    };

    let claim = store.claim_batch(policy.clone()).await.unwrap().remove(0);
    let long = "é".repeat(5000);
    claim
        .complete(Ok(Outcome::retry(None, long)))
        .await
        .unwrap();
    let obj = store.read(&r).await.unwrap();
    assert_eq!((obj.meta.phase, obj.meta.attempts), (Phase::Retrying, 1));
    assert!(
        obj.meta.last_error.len() <= 4096,
        "bounded as the schema bounds it"
    );
    assert!(
        obj.meta.next_reconcile_at > chrono::Utc::now(),
        "backed off"
    );

    store.nudge(&r).await.unwrap();
    let claim = store.claim_batch(policy).await.unwrap().remove(0);
    claim
        .complete(Ok(Outcome::retry(None, "again")))
        .await
        .unwrap();
    let obj = store.read(&r).await.unwrap();
    assert_eq!(obj.meta.phase, Phase::Blocked);
    assert!(obj.meta.parked());
    assert!(obj.meta.last_error.contains("maximum attempts 2 exhausted"));
}

#[tokio::test]
async fn a_confirmed_teardown_removes_the_object() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let r = store.r#ref(id);

    // Delete on a live object is a contract violation: a loud Retry.
    let claim = claim_one(&store).await;
    claim.complete(Ok(Outcome::delete())).await.unwrap();
    assert_eq!(store.read(&r).await.unwrap().meta.phase, Phase::Retrying);

    store.mark_deleted(&r).await.unwrap();
    let claim = claim_one(&store).await;
    assert!(claim.object.deleting());
    claim.complete(Ok(Outcome::delete())).await.unwrap();
    assert!(matches!(store.read(&r).await, Err(Error::NotFound(_))));
    assert!(!dir.0.join("widget").join(format!("{id}.json")).exists());
}

#[tokio::test]
async fn a_list_pages_newest_first_with_filters() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let mut ids = Vec::new();
    for n in 0..5 {
        ids.push(create(&store, &format!("n{n}")).await);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    store.mark_deleted(&store.r#ref(ids[1])).await.unwrap();

    let first = store.list(&ListQuery::first(2)).await.unwrap();
    let got: Vec<Uuid> = first.items.iter().map(|o| o.id).collect();
    assert_eq!(got, vec![ids[4], ids[3]]);
    let rest = store
        .list(&ListQuery::first(10).after(first.next.unwrap()))
        .await
        .unwrap();
    let got: Vec<Uuid> = rest.items.iter().map(|o| o.id).collect();
    assert_eq!(got, vec![ids[2], ids[1], ids[0]]);
    assert!(rest.next.is_none(), "exact: no empty last page");

    let live = store
        .list(&ListQuery::first(10).deleting(basable_processingobject::Deleting::Exclude))
        .await
        .unwrap();
    assert_eq!(live.items.len(), 4);
    assert!(store.list(&ListQuery::first(0)).await.is_err());
}

#[tokio::test]
async fn a_crashed_write_leaves_the_old_file_and_open_cleans_up() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let id = create(&store, "alpha").await;
    let type_dir = dir.0.join("widget");
    // A write that died before its rename: a temp file next to the object.
    let tmp = type_dir.join(format!(".{id}.deadbeef.tmp"));
    std::fs::write(&tmp, b"{ half").unwrap();
    let store = open(&dir.0);
    assert!(!tmp.exists(), "open removes what a crash left");
    assert_eq!(
        store.read(&store.r#ref(id)).await.unwrap().spec,
        spec("alpha")
    );

    // A corrupt object file is loud and left out of scans, never fatal.
    let broken = Uuid::new_v4();
    std::fs::write(type_dir.join(format!("{broken}.json")), b"not json").unwrap();
    assert_eq!(store.claim_batch(cfg()).await.unwrap().len(), 1);
    assert_eq!(
        store.list(&ListQuery::first(10)).await.unwrap().items.len(),
        1
    );
    assert!(matches!(
        store.read(&store.r#ref(broken)).await,
        Err(Error::Invariant(_))
    ));
}

/// A reconciler that converges with the spec's content recorded.
struct Recording;

impl Reconciler<Spec, Status, Fs> for Recording {
    async fn reconcile(
        &self,
        _ctx: &Ctx,
        claim: &mut Claim<Spec, Status, Fs>,
    ) -> Result<Outcome<Status>, BoxError> {
        let mut status = claim.object.status.clone();
        status.seen.push(claim.object.spec.content.clone());
        Ok(Outcome::converged(Some(status)))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_reconciles_through_the_file_store() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let worker = Worker::new(
        store.clone(),
        WorkerConfig {
            poll_interval: Duration::from_millis(50),
            ..cfg()
        },
        Recording,
        NoAfterComplete,
    )
    .unwrap();
    let ctx = Ctx::background();
    let run = tokio::spawn(worker.run(ctx.clone()));
    let id = create(&store, "alpha").await;
    let r = store.r#ref(id);
    let mut converged = false;
    for _ in 0..200 {
        let obj = store.read(&r).await.unwrap();
        if obj.meta.phase == Phase::Converged {
            assert_eq!(obj.status.seen, vec!["alpha"]);
            converged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    ctx.cancel();
    run.await.unwrap();
    assert!(converged, "the worker converged the object");
}

#[tokio::test]
async fn open_leaves_a_temp_file_alone_while_the_lock_is_held() {
    let dir = TempDir::new();
    drop(open(&dir.0));
    let type_dir = dir.0.join("widget");
    // Another process mid-write: it holds the type's lock and its temp file
    // is not yet renamed.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(type_dir.join(".lock"))
        .unwrap();
    held.try_lock().unwrap();
    let tmp = type_dir.join(".in-flight.tmp");
    std::fs::write(&tmp, b"{}").unwrap();
    drop(open(&dir.0));
    assert!(tmp.exists(), "a write in flight keeps its temp file");
    drop(held);
    drop(open(&dir.0));
    assert!(!tmp.exists(), "the next open with the lock sweeps it");
}

const CHILD_DIR: &str = "PO_FS_CHILD_DIR";

/// Not a test of its own: the body of each child process of
/// `two_processes_claim_disjoint_batches`. It claims until nothing is due
/// and prints one claimed id per line.
#[tokio::test]
#[ignore]
async fn child_claims_until_empty() {
    let Some(root) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let store = open(Path::new(&root));
    let mut out = Vec::new();
    loop {
        let claims = store
            .claim_batch(WorkerConfig {
                batch_size: 3,
                ..WorkerConfig::default()
            })
            .await
            .unwrap();
        if claims.is_empty() {
            break;
        }
        for claim in claims {
            out.push(claim.object.id);
            // Hold the claim: never complete, so the lease stays live.
            std::mem::forget(claim);
        }
    }
    for id in out {
        println!("claimed {id}");
    }
}

#[tokio::test]
async fn two_processes_claim_disjoint_batches() {
    let dir = TempDir::new();
    let store = open(&dir.0);
    let mut all = Vec::new();
    for n in 0..60 {
        all.push(create(&store, &format!("n{n}")).await);
    }
    let me = std::env::current_exe().unwrap();
    let spawn = || {
        std::process::Command::new(&me)
            .args([
                "--exact",
                "child_claims_until_empty",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_DIR, &dir.0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (a, b) = (spawn(), spawn());
    let mut claimed = Vec::new();
    for child in [a, b] {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        for line in String::from_utf8(out.stdout).unwrap().lines() {
            if let Some(id) = line.strip_prefix("claimed ") {
                claimed.push(Uuid::parse_str(id).unwrap());
            }
        }
    }
    claimed.sort();
    let mut expected = all.clone();
    expected.sort();
    assert_eq!(
        claimed, expected,
        "every object claimed exactly once across both"
    );
}
