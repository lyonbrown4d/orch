use super::*;
use crate::jobs::{
    submit, submit_http,
    tests::{setup, worker},
    worker::acquire,
};
use axum::{Extension, Json, extract::State};
use tokio::time::timeout;

#[test]
fn wait_is_optional_and_bounded() {
    let immediate: Wait = serde_json::from_str("{}").unwrap();
    assert_eq!(immediate.duration().unwrap(), Duration::ZERO);
    assert_eq!(
        Wait {
            wait_ms: MAX_WAIT_MS
        }
        .duration()
        .unwrap(),
        Duration::from_secs(10)
    );
    assert!(
        Wait {
            wait_ms: MAX_WAIT_MS + 1
        }
        .duration()
        .is_err()
    );
}

#[tokio::test]
async fn notification_during_scan_is_visible_to_all_workers_on_this_router() {
    let wake = Wakeup::default();
    let mut a = wake.0.subscribe();
    let mut b = wake.0.subscribe();
    let unrelated = Wakeup::default();
    let other = unrelated.0.subscribe();
    a.mark_unchanged();
    b.mark_unchanged();
    wake.notify();
    assert!(a.has_changed().unwrap() && b.has_changed().unwrap());
    assert!(!other.has_changed().unwrap());
    a.changed().await.unwrap();
    b.changed().await.unwrap();
    assert!(!a.has_changed().unwrap() && !b.has_changed().unwrap());
}

async fn wait_for_subscriber(wake: &Wakeup) {
    timeout(Duration::from_secs(3), async {
        while wake.0.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("long poll registered a receiver");
}

#[tokio::test]
async fn submission_wakes_an_idle_worker_and_cancellation_removes_the_subscription() {
    let (_dir, kv, request) = setup().await;
    let wake = Wakeup::default();
    let start = || {
        tokio::spawn(acquire(
            kv.clone(),
            wake.clone(),
            Wait {
                wait_ms: MAX_WAIT_MS,
            },
            worker(),
        ))
    };

    // Register the node. Old clients must not block when the queue is empty.
    assert!(
        acquire(kv.clone(), wake.clone(), Wait::default(), worker())
            .await
            .unwrap()
            .is_none()
    );
    let dropped = start();
    wait_for_subscriber(&wake).await;
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    assert_eq!(wake.0.receiver_count(), 0);

    let pending = start();
    wait_for_subscriber(&wake).await;
    let signal = wake.0.subscribe();
    let submitted = submit_http(State(kv.clone()), Extension(wake.clone()), Json(request))
        .await
        .unwrap()
        .0;
    assert!(signal.has_changed().unwrap());
    let lease = timeout(Duration::from_secs(4), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(lease.id, submitted.id);
    drop(signal);
    assert_eq!(wake.0.receiver_count(), 0);
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_missed_local_signal_still_discovers_durable_work() {
    let (_dir, kv, request) = setup().await;
    let wake = Wakeup::default();
    let pending = tokio::spawn(acquire(
        kv.clone(),
        wake.clone(),
        Wait {
            wait_ms: MAX_WAIT_MS,
        },
        worker(),
    ));
    wait_for_subscriber(&wake).await;
    // Commit without going through the local HTTP notification path.
    let saved = submit(State(kv.clone()), Json(request)).await.unwrap().0;
    let lease = timeout(Duration::from_secs(4), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(lease.id, saved.id);
    kv.shutdown().await.unwrap();
}
