use super::{HostLoad, LEASE_MS, Ledger, PAGE, Pool, QUEUED, get, now, observe};
use crate::jobs::{
    finish, heartbeat, poll, submit,
    tests::{setup, worker},
    update,
};
use axum::{Json, extract::State};
use orch_model::{Finish, Heartbeat};
use serde_json::json;

fn measurement() -> HostLoad {
    HostLoad {
        cpu_percent: 7.0,
        memory_total_mb: 8192,
        memory_used_mb: 4096,
    }
}

#[tokio::test]
async fn lifecycle_counts_keep_expired_running_jobs_charged_until_finished() {
    let (_temp, kv, request) = setup().await;
    let s = State(kv.clone());
    let job = submit(s.clone(), Json(request)).await.unwrap().0;
    let queued = get(s.clone()).await.unwrap().0.queue;
    assert_eq!(queued.pending, 1);
    assert!(queued.oldest_wait_ms.is_some());

    let lease = observe(Some(measurement()), poll(s.clone(), Json(worker())))
        .await
        .unwrap()
        .0
        .unwrap();
    let pool = get(s.clone()).await.unwrap().0;
    assert_eq!((pool.queue.pending, pool.queue.reserved), (0, 1));
    assert_eq!(pool.queue.oldest_wait_ms, None);
    assert_eq!(pool.totals.ready, 1);
    assert_eq!(pool.totals.free.cpu, 0);
    assert_eq!(pool.totals.free.memory_mb, 256);
    assert_eq!(pool.totals.free.slots, 1);
    assert_eq!(pool.workers[0].load.unwrap().memory_used_mb, 4096);
    assert!(pool.workers[0].load_age_ms.is_some());
    assert!(
        !serde_json::to_value(pool).unwrap()["workers"][0]
            .to_string()
            .contains("session")
    );

    for _ in 0..2 {
        let ack = heartbeat(
            s.clone(),
            Json(Heartbeat {
                id: job.id.clone(),
                attempt: lease.attempt.clone(),
                offset: 0,
                logs: vec![],
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(!ack.cancel);
    }
    let running = get(s.clone()).await.unwrap().0.queue;
    assert_eq!((running.running, running.reserved), (1, 0));

    update(&kv, &job.id, |e, _| {
        e.expire(u64::MAX);
        Ok(())
    })
    .await
    .unwrap();
    let expired = get(s.clone()).await.unwrap().0;
    assert_eq!((expired.queue.unknown, expired.queue.running), (1, 0));
    assert_eq!(expired.totals.reserved.cpu, 2);
    let _ = finish(
        s.clone(),
        Json(Finish {
            id: job.id,
            attempt: lease.attempt,
            exit_code: Some(0),
            timed_out: false,
            error: None,
            artifacts: None,
        }),
    )
    .await
    .unwrap();
    let done = get(s).await.unwrap().0;
    assert_eq!((done.queue.unknown, done.totals.reserved.slots), (0, 0));
    assert_eq!(done.totals.free.cpu, 2);
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_measurement_does_not_block_registration() {
    let (_temp, kv, _) = setup().await;
    let state = State(kv.clone());
    let mut req = worker();
    req.node.sandbox = false;
    let bad = HostLoad {
        cpu_percent: 101.0,
        ..measurement()
    };
    let _ = observe(Some(bad), poll(state.clone(), Json(req)))
        .await
        .unwrap();
    let report = get(state).await.unwrap().0;
    assert_eq!(report.totals.unavailable, 1);
    assert_eq!(report.totals.free.slots, 0);
    assert_eq!(report.workers[0].state, "unavailable");
    assert!(report.workers[0].load.is_none());
    assert!(report.workers[0].load_age_ms.is_none());
    kv.shutdown().await.unwrap();
}

#[test]
fn offline_legacy_worker_keeps_its_unclassified_reservations() {
    let old: Ledger = serde_json::from_value(json!({
        "node":worker().node, "session":"legacy", "generation":1, "last":0,
        "cpu":1, "memory_mb":256, "slots":1
    }))
    .unwrap();
    let mut pool = Pool {
        time_ms: LEASE_MS,
        ..Pool::default()
    };
    pool.include(old);
    assert_eq!(pool.totals.offline, 1);
    assert_eq!(pool.totals.reserved.cpu, 1);
    assert_eq!(pool.totals.total.cpu, 2);
    assert_eq!(pool.totals.free.cpu, 0);
    assert_eq!(pool.queue.unknown, 1);
}

#[tokio::test]
async fn pending_scan_crosses_page_boundary_without_fetching_job_records() {
    let (_temp, kv, _) = setup().await;
    let first = now().saturating_sub(10_000);
    let writes = (0..=PAGE)
        .map(|n| {
            (
                format!("{QUEUED}{:016x}/{n}", first + n as u64),
                Some("{}".to_owned()),
            )
        })
        .collect();
    assert!(kv.compare_and_swap(vec![], writes).await.unwrap());
    let report = get(State(kv.clone())).await.unwrap().0;
    assert_eq!(report.queue.pending, PAGE as u64 + 1);
    assert_eq!(report.queue.oldest_wait_ms, Some(report.time_ms - first));
    kv.shutdown().await.unwrap();
}
