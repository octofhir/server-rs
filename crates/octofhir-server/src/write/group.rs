//! Opt-in coalescing for the direct, unconditional REST write paths.
//! Each lane owns one operation on one table. No timers: while one commit
//! waits for WAL, independent callers can accumulate for the next statement.
use std::collections::{HashMap, HashSet};

use octofhir_storage::{DynStorage, RawStoredResource, StorageError, StoredResource, Transaction};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::WriteMode;
use crate::lifecycle::BackgroundRuntime;

const LIMIT: usize = 64;

struct Job {
    id: String,
    body: Value,
    reply: oneshot::Sender<Reply>,
}

enum Reply {
    Single,
    Stored(RawStoredResource),
    Deleted,
    Error(StorageError),
}

pub(crate) struct Groups(HashMap<String, HashMap<WriteMode, mpsc::Sender<Job>>>);

impl Groups {
    pub(crate) fn start(
        types: &[String],
        storage: &DynStorage,
        runtime: &BackgroundRuntime,
    ) -> Self {
        let mut groups = HashMap::new();
        for rt in types {
            if groups.contains_key(rt) || rt == "SearchParameter" {
                continue;
            }
            let mut lanes = HashMap::new();
            for mode in [WriteMode::Create, WriteMode::Update, WriteMode::Delete] {
                let (tx, mut rx) = mpsc::channel(LIMIT);
                lanes.insert(mode, tx);
                let storage = storage.clone();
                let stop = runtime.cancellation.clone();
                let rt = rt.clone();
                runtime.spawn_tracked(async move {
                    let mut jobs = Vec::with_capacity(LIMIT);
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.cancelled(), if !rx.is_closed() => rx.close(),
                            n = rx.recv_many(&mut jobs, LIMIT) => {
                                if n == 0 {break;}
                                jobs.retain(|job: &Job| !job.reply.is_closed());
                                flush(&storage,&rt,mode,&mut jobs).await;
                            }
                        }
                    }
                });
            }
            groups.insert(rt.clone(), lanes);
        }
        Self(groups)
    }

    async fn submit(&self, rt: &str, mode: WriteMode, id: &str, body: &Value) -> Reply {
        let Some(queue) = self.0.get(rt).and_then(|lanes| lanes.get(&mode)) else {
            return Reply::Single;
        };
        let (reply, result) = oneshot::channel();
        let job = Job {
            id: id.to_owned(),
            body: body.clone(),
            reply,
        };
        if queue.try_send(job).is_err() {
            return Reply::Single;
        }
        result.await.unwrap_or_else(|_| {
            Reply::Error(StorageError::transaction_error(
                "Write worker stopped with unknown commit status",
            ))
        })
    }

    pub(crate) async fn store(
        &self,
        storage: &DynStorage,
        rt: &str,
        payload: &Value,
        update: bool,
    ) -> Result<RawStoredResource, StorageError> {
        let mode = if update {
            WriteMode::Update
        } else {
            WriteMode::Create
        };
        match self
            .submit(
                rt,
                mode,
                payload["id"].as_str().unwrap_or_default(),
                payload,
            )
            .await
        {
            Reply::Stored(row) => Ok(row),
            Reply::Error(e) => Err(e),
            Reply::Single if update => storage.update_raw(payload, None).await,
            Reply::Single => storage.create_raw(payload).await,
            Reply::Deleted => unreachable!(),
        }
    }

    pub(crate) async fn delete(
        &self,
        storage: &DynStorage,
        rt: &str,
        id: &str,
    ) -> Result<(), StorageError> {
        match self.submit(rt, WriteMode::Delete, id, &Value::Null).await {
            Reply::Deleted => Ok(()),
            Reply::Single => storage.delete(rt, id).await,
            Reply::Error(e) => Err(e),
            Reply::Stored(_) => unreachable!(),
        }
    }
}

async fn flush(storage: &DynStorage, rt: &str, mode: WriteMode, jobs: &mut Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    if jobs.len() == 1 {
        let job = jobs.pop().unwrap();
        let result = match mode {
            WriteMode::Create => storage.create_raw(&job.body).await.map(Reply::Stored),
            WriteMode::Update => storage.update_raw(&job.body, None).await.map(Reply::Stored),
            WriteMode::Delete => storage.delete(rt, &job.id).await.map(|()| Reply::Deleted),
        };
        let _ = job.reply.send(result.unwrap_or_else(Reply::Error));
        return;
    }
    // An UPDATE ... FROM with duplicate ids would collapse two writes.
    let mut ids = HashSet::new();
    for job in jobs.iter_mut() {
        if mode == WriteMode::Create {
            job.id = octofhir_core::generate_id();
            job.body["id"] = Value::String(job.id.clone());
        }
        if !ids.insert(job.id.clone()) {
            retry(jobs);
            return;
        }
    }
    let mut tx = match storage.begin_transaction().await {
        Ok(tx) => tx,
        Err(_) => return retry(jobs),
    };
    let result = write_rows(&mut *tx, rt, mode, jobs).await;
    let mut rows: HashMap<_, _> = match result {
        Ok(rows) => rows.into_iter().map(|row| (row.id.clone(), row)).collect(),
        Err(_) => {
            // Preserve the single-write error mapping and independent successes.
            return rollback(tx, jobs).await;
        }
    };
    if mode != WriteMode::Delete
        && (rows.len() != ids.len() || !ids.iter().all(|id| rows.contains_key(id)))
    {
        // A missing PUT target needs the ordinary update-as-create path.
        return rollback(tx, jobs).await;
    }
    // EventedTransaction publishes the snapshots only after a successful
    // commit. A lost commit acknowledgement must never trigger a replay.
    if let Err(e) = tx.commit().await {
        return fail(jobs, e);
    }
    for job in jobs.drain(..) {
        let reply = match rows.remove(&job.id) {
            Some(row) => Reply::Stored(super::into_raw(row)),
            None => Reply::Deleted,
        };
        let _ = job.reply.send(reply);
    }
}

async fn write_rows(
    tx: &mut dyn Transaction,
    rt: &str,
    mode: WriteMode,
    jobs: &mut [Job],
) -> Result<Vec<StoredResource>, StorageError> {
    if mode == WriteMode::Delete {
        let ids: Vec<_> = jobs.iter().map(|j| j.id.clone()).collect();
        tx.delete_batch(rt, &ids).await?;
        return Ok(vec![]);
    }
    let bodies: Vec<_> = jobs.iter_mut().map(|j| j.body.take()).collect();
    if mode == WriteMode::Create {
        tx.create_batch(rt, bodies).await
    } else {
        Ok(tx.update_batch(rt, &bodies).await?.updated)
    }
}

async fn rollback(tx: Box<dyn Transaction>, jobs: &mut Vec<Job>) {
    match tx.rollback().await {
        Ok(()) => retry(jobs),
        Err(e) => fail(jobs, e),
    }
}

fn retry(jobs: &mut Vec<Job>) {
    for job in jobs.drain(..) {
        let _ = job.reply.send(Reply::Single);
    }
}

fn fail(jobs: &mut Vec<Job>, error: StorageError) {
    tracing::error!(%error,count=jobs.len(),"Grouped transaction failed");
    for job in jobs.drain(..) {
        let _ = job.reply.send(Reply::Error(StorageError::transaction_error(
            "Grouped transaction failed",
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octofhir_core::events::{EventBroadcaster, ResourceEventType};
    use octofhir_db_postgres::{PostgresStorage, SchemaManager, migrations};
    use octofhir_storage::EventedStorage;
    use serde_json::json;
    use std::sync::Arc;
    use testcontainers::{ImageExt, runners::AsyncRunner};

    async fn dispatch(storage: &DynStorage, mode: WriteMode, bodies: &[Value]) -> Vec<Reply> {
        let mut jobs = Vec::new();
        let mut receivers = Vec::new();
        for body in bodies {
            let (reply, rx) = oneshot::channel();
            jobs.push(Job {
                id: body["id"].as_str().unwrap_or_default().into(),
                body: body.clone(),
                reply,
            });
            receivers.push(rx);
        }
        flush(storage, "Patient", mode, &mut jobs).await;
        receivers
            .into_iter()
            .map(|mut rx| rx.try_recv().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn grouped_changes_match_callers_and_publish_only_committed_snapshots() {
        let pg = testcontainers_modules::postgres::Postgres::default()
            .with_tag("18-alpine")
            .start()
            .await
            .unwrap();
        let port = pg.get_host_port_ipv4(5432).await.unwrap();
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let pool = sqlx_postgres::PgPool::connect(&url).await.unwrap();
        migrations::run(&pool, &url).await.unwrap();
        SchemaManager::ensure_archive_function(&pool).await.unwrap();
        SchemaManager::new(pool.clone())
            .create_resource_schema("Patient")
            .await
            .unwrap();
        let bus = EventBroadcaster::new_shared();
        let mut events = bus.subscribe();
        let mut commits = bus.subscribe_commits(1);
        let storage: DynStorage =
            Arc::new(EventedStorage::new(PostgresStorage::from_pool(pool), bus));
        let mut bodies = vec![
            json!({"resourceType":"Patient","active":true}),
            json!({"resourceType":"Patient","active":false}),
        ];
        let rows = dispatch(&storage, WriteMode::Create, &bodies).await;
        for (body, row) in bodies.iter_mut().zip(rows) {
            let Reply::Stored(row) = row else {
                panic!("create failed")
            };
            let saved: Value = serde_json::from_str(&row.resource_json).unwrap();
            assert_eq!(saved["active"], body["active"]);
            assert_eq!(saved["id"], row.id);
            body["id"] = row.id.into();
            let event = events.try_recv().unwrap();
            assert_eq!(
                event.as_resource().unwrap().event_type,
                ResourceEventType::Created
            );
        }
        assert_eq!(commits.try_recv().unwrap().len(), 2);
        assert_ne!(bodies[0]["id"], bodies[1]["id"]);
        let old = bodies[0].clone();
        bodies[0]["active"] = false.into();
        let missing = json!({"resourceType":"Patient","id":"absent"});
        for mixed in [
            [bodies[0].clone(), missing],
            [bodies[0].clone(), bodies[0].clone()],
        ] {
            let replies = dispatch(&storage, WriteMode::Update, &mixed).await;
            assert!(replies.iter().all(|r| matches!(r, Reply::Single)));
            assert!(events.try_recv().is_err());
            assert!(commits.try_recv().is_err());
            let current = storage
                .read("Patient", old["id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.resource["active"], true);
        }
        bodies.reverse();
        for mode in [WriteMode::Update, WriteMode::Delete] {
            let replies = dispatch(&storage, mode, &bodies).await;
            let mut observed = HashSet::new();
            for (body, reply) in bodies.iter().zip(replies) {
                if mode == WriteMode::Update {
                    let Reply::Stored(row) = reply else {
                        panic!("update failed")
                    };
                    assert_eq!(body["id"], row.id);
                } else {
                    assert!(matches!(reply, Reply::Deleted));
                }
                let event = events.try_recv().unwrap();
                let e = event.as_resource().unwrap();
                assert!(observed.insert(e.resource_id.clone()));
                let previous = e.previous_resource.as_ref().unwrap();
                assert_eq!(previous["id"], e.resource_id);
                if mode == WriteMode::Update {
                    assert_eq!(e.event_type, ResourceEventType::Updated);
                    if previous["id"] == old["id"] {
                        assert_eq!(previous["active"], true);
                    }
                } else {
                    assert_eq!(e.event_type, ResourceEventType::Deleted);
                    assert_eq!(previous["active"], false);
                }
            }
            assert_eq!(commits.try_recv().unwrap().len(), 2);
            assert!(events.try_recv().is_err());
        }

        // Hold both consumers idle until after a transaction larger than the ring.
        let mut tx = storage.begin_transaction().await.unwrap();
        let patients: Vec<_> = (0..4096)
            .map(|i| json!({"resourceType":"Patient","id":format!("bulk-{i}")}))
            .collect();
        let rows = tx.create_batch("Patient", patients).await.unwrap();
        assert_eq!(rows.len(), 4096);
        assert!(commits.try_recv().is_err());
        tx.commit().await.unwrap();
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        ));
        let batch = commits.try_recv().unwrap();
        assert_eq!(batch.len(), rows.len());
        let expected: HashSet<_> = rows.into_iter().map(|row| row.id).collect();
        assert_eq!(expected.len(), 4096);
        assert_eq!(
            batch
                .into_iter()
                .map(|event| event.resource_id)
                .collect::<HashSet<_>>(),
            expected
        );
        assert!(commits.try_recv().is_err());
    }
}
