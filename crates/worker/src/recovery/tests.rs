use super::*;
use crate::{Config, client::Control};
use axum::{Json, Router, http::StatusCode, routing::post};
use orch_model::{Ack, Heartbeat};
use std::sync::Mutex;

const BASE: &str = "https://worker.example/api/v1/worker";

fn ready(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|file| file.unwrap().path())
        .filter(|path| path.extension().is_some_and(|s| s == "ready"))
        .collect()
}

#[test]
fn a_failed_handshake_can_be_reported_but_a_launched_process_is_never_assumed_dead() {
    let root = tempfile::tempdir().unwrap();
    {
        let box1 = Outbox::open(root.path(), BASE, "node").unwrap();
        assert!(Outbox::open(root.path(), BASE, "node").is_err());
        let _pending = box1.prepare("unconfirmed", "lost-ack").unwrap();
        box1.prepare("running", "started")
            .unwrap()
            .disarm()
            .unwrap();
        let interrupted = box1.prepare("disarmed", "launch").unwrap();
        File::create(interrupted.0).unwrap().sync_all().unwrap();
        assert!(ready(&box1.dir).is_empty());
    }
    let reopened = Outbox::open(root.path(), BASE, "node").unwrap();
    let queued = ready(&reopened.dir);
    assert_eq!(queued.len(), 1);
    let saved: Report = serde_json::from_slice(&fs::read(&queued[0]).unwrap()).unwrap();
    assert_eq!(saved.finish.id, "unconfirmed");
    assert_eq!(saved.finish.attempt, "lost-ack");
    assert!(saved.finish.exit_code.is_none());
    assert!(saved.finish.error.is_some());
}

#[test]
fn reports_are_scoped_to_controller_and_node_and_never_use_job_paths() {
    let root = tempfile::tempdir().unwrap();
    let source = Outbox::open(root.path(), BASE, "a").unwrap();
    source
        .prepare("../job", "../../attempt")
        .unwrap()
        .reject()
        .unwrap();
    let files = ready(&source.dir);
    assert_eq!(files.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&source.dir, &files[0]] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }
    for (base, node) in [(BASE, "b"), ("https://other.example", "a")] {
        let other = Outbox::open(root.path(), base, node).unwrap();
        assert!(ready(&other.dir).is_empty());
    }
}

#[tokio::test]
async fn a_lost_finish_ack_resumes_logs_and_retries_the_same_result_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let client = Control::new(&Config {
        server,
        token: "test".into(),
        node_id: "a".into(),
        root: root.path().into(),
        cpu: 1,
        memory_mb: 1024,
        concurrency: 1,
        toolchains: vec![],
    })
    .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let saved = seen.clone();
    let received = Arc::new(Mutex::new(vec!["already sent".to_owned()]));
    let logs = received.clone();
    let routes = Router::new()
        .route(
            "/api/v1/worker/heartbeat",
            post(move |Json(h): Json<Heartbeat>| {
                let logs = logs.clone();
                async move {
                    let mut records = logs.lock().unwrap();
                    if !h.logs.is_empty() {
                        assert_eq!(h.offset, records.len());
                        records.extend(h.logs);
                    }
                    Json(Ack {
                        cancel: false,
                        offset: records.len(),
                    })
                }
            }),
        )
        .route(
            "/api/v1/worker/finish",
            post(move |Json(f): Json<Finish>| {
                let saved = saved.clone();
                async move {
                    let mut saved = saved.lock().unwrap();
                    saved.push((f.id, f.attempt, f.exit_code));
                    if saved.len() == 1 {
                        Err(StatusCode::SERVICE_UNAVAILABLE)
                    } else {
                        Ok(Json(Ack {
                            cancel: false,
                            offset: 2,
                        }))
                    }
                }
            }),
        );
    let handle = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    {
        let outbox = Arc::new(Outbox::open(root.path(), client.base(), "a").unwrap());
        let mut logs = Logs::default();
        logs.push("already sent".into());
        logs.push("pending".into());
        let mut finish = failed("job".into(), "attempt".into(), "verification failed".into());
        finish.exit_code = Some(42);
        outbox.complete(finish, logs).await.unwrap();
        outbox.flush(&client).await;
        assert_eq!(ready(&outbox.dir).len(), 1);
    }
    let outbox = Outbox::open(root.path(), client.base(), "a").unwrap();
    outbox.flush(&client).await;
    assert!(ready(&outbox.dir).is_empty());
    assert_eq!(
        received.lock().unwrap().as_slice(),
        ["already sent", "pending"]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("job".to_string(), "attempt".to_string(), Some(42)); 2]
    );
    handle.abort();
}
