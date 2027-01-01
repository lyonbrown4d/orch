use crate::{App, Engine, Record, Store, Workload, state::Retry};
use orch_consensus::{Config, Kv};
use std::path::Path;

fn running(dir: &Path) -> Record {
    let mut db = Workload {
        name: "db".into(),
        restart_policy: "never".into(),
        ..Default::default()
    };
    db.spec.runtime = "process".into();
    db.spec.command = vec![dir.join("missing-old").to_string_lossy().into_owned()];
    let mut api = db.clone();
    api.name = "api".into();
    api.depends_on.push("db".into());
    api.auto_rollback = true;
    api.host = "old.example".into();
    api.port = 8000;
    api.path = "/v1".into();
    Record {
        app: App {
            name: "site".into(),
            workloads: vec![db, api],
        },
        enabled: true,
        revision: 1,
        nodes: [
            ("db".into(), "local".into()),
            ("api".into(), "local".into()),
        ]
        .into(),
        addresses: [
            ("db".into(), "192.0.2.1".into()),
            ("api".into(), "192.0.2.2".into()),
        ]
        .into(),
        ..Default::default()
    }
}

fn update(r: &Record) -> App {
    let mut app = r.app.clone();
    for w in &mut app.workloads {
        w.spec.command[0].push_str("-new");
    }
    app.workloads[1].host = "new.example".into();
    app.workloads[1].port = 9000;
    app
}

async fn seed(dir: &Path, r: Record) -> (Kv, Engine) {
    let kv = Kv::open(Config::single(dir)).await.unwrap();
    let engine = Engine::open(dir, "local", kv.clone()).unwrap();
    let mut store = Store::default();
    store.insert("site".into(), r);
    engine.save(&mut None, &store).await.unwrap();
    (kv, engine)
}

#[tokio::test]
async fn failed_first_replacement_leaves_old_source_until_it_fails_its_own_probe() {
    let dir = tempfile::tempdir().unwrap();
    let r = running(dir.path());
    let app = update(&r);
    let (kv, engine) = seed(dir.path(), r).await;
    let view = engine.apply(app).await.unwrap();
    assert_eq!(view.revision, 2);
    assert_eq!(view.workloads[0].state, "failed");
    assert!(view.workloads[1].healthy);
    // Resume from the committed plan; the dependent's rollback setting must
    // not turn the failed database deployment into an application rollback.
    let resumed = Engine::open(dir.path(), "local", kv.clone()).unwrap();
    resumed.refresh_routes().await.unwrap();
    assert!(resumed.routes().iter().any(|(host, path, sockets)| {
        host == "old.example" && path == "/v1" && sockets[0].to_string() == "192.0.2.2:8000"
    }));
    resumed.reconcile().await.unwrap();
    let (_, store) = resumed.read().await.unwrap();
    let r = &store["site"];
    assert_eq!(r.revision, 2);
    assert!(r.replacements.contains_key("api"));
    assert!(!r.replacements.contains_key("db"));
    assert!(r.retiring.is_empty());
    // The simulated old process does not exist locally. Never leave its
    // address cached, but retain ownership of its HTTP prefix until replaced.
    assert!(resumed.routes().iter().any(|(host, path, sockets)| {
        host == "old.example" && path == "/v1" && sockets.is_empty()
    }));
    assert!(
        !resumed
            .routes()
            .iter()
            .any(|(host, _, _)| host == "new.example")
    );
    assert_eq!(
        resumed.action("site", "stop", None).await.unwrap().state,
        "stopped"
    );
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_the_failing_workload_can_request_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let r = running(dir.path());
    let mut app = update(&r);
    app.workloads[0].auto_rollback = true;
    let prior = r.app.clone();
    let (kv, engine) = seed(dir.path(), r).await;
    // Both binaries are deliberately absent. Rollback is committed even if
    // the original database cannot be brought up again.
    let view = engine.apply(app).await.unwrap();
    assert_eq!(view.revision, 3);
    let (_, store) = engine.read().await.unwrap();
    assert_eq!(store["site"].app, prior);
    let causes: Vec<_> = store
        .events
        .iter()
        .filter(|e| e["state"] == "auto_rollback")
        .map(|e| e["workload"].as_str().unwrap())
        .collect();
    assert_eq!(causes, ["db"]);
    kv.shutdown().await.unwrap();
}

#[test]
fn cancelling_a_pending_replacement_uses_the_actual_node_and_spec() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = running(dir.path());
    let old = r.app.clone();
    let mut nodes = r.nodes.clone();
    nodes.insert("api".into(), "other".into());
    r.transition(update(&r), nodes, "apply").unwrap();
    assert_eq!(r.view().workloads[1].node, "local");
    let mut stopped = r.clone();
    stopped
        .transition(r.app.clone(), r.nodes.clone(), "stop")
        .unwrap();
    assert_eq!(
        stopped.retiring[0],
        ("local".into(), old.workloads[1].clone())
    );
    let mut nodes = r.nodes.clone();
    nodes.insert("api".into(), "local".into());
    r.transition(old, nodes, "rollback").unwrap();
    assert!(r.retiring.is_empty());
    assert!(r.replacements.is_empty());
    assert_eq!(r.state(), "running");
}

#[tokio::test]
async fn failover_does_not_enable_stopped_or_merely_waiting_workloads() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = running(dir.path());
    r.addresses.clear();
    r.enabled = false;
    let (kv, engine) = seed(dir.path(), r).await;
    let (mut raw, mut store) = engine.read().await.unwrap();
    assert!(
        engine
            .action("site", "failover", Some("local"))
            .await
            .is_err()
    );
    assert_eq!(engine.read().await.unwrap().0, raw);
    let r = store.get_mut("site").unwrap();
    r.enabled = true;
    r.suspended.insert("api".into());
    r.not_ready.insert("db".into());
    engine.save(&mut raw, &store).await.unwrap();
    assert!(
        engine
            .action("site", "failover", Some("local"))
            .await
            .is_err()
    );
    assert_eq!(engine.read().await.unwrap().0, raw);
    let r = store.get_mut("site").unwrap();
    r.not_ready.clear();
    r.retries.insert(
        "db".into(),
        Retry {
            pending: true,
            ..Default::default()
        },
    );
    r.nodes.insert("db".into(), "gone".into());
    r.nodes.insert("api".into(), "gone".into());
    engine.save(&mut raw, &store).await.unwrap();
    let view = engine
        .action("site", "failover", Some("local"))
        .await
        .unwrap();
    assert_eq!(view.workloads[0].node, "local");
    assert_eq!(view.workloads[1].node, "gone");
    assert_eq!(view.workloads[1].state, "stopped");
    assert!(
        engine
            .events()
            .await
            .unwrap()
            .iter()
            .all(|e| e["workload"] == "db")
    );
    kv.shutdown().await.unwrap();
}
