use super::example;
use crate::{Engine, Record, Store};
use orch_consensus::Kv;
use std::collections::BTreeMap;

#[tokio::test]
async fn failover_tracks_disconnected_source_and_recovery_honors_budget() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "local", kv.clone()).unwrap();
    let mut app = example();
    let w = &mut app.workloads[0];
    w.spec.runtime = "process".into();
    w.spec.command = vec![
        root.path()
            .join("missing-executable")
            .to_string_lossy()
            .into_owned(),
    ];
    w.spec.image.clear();
    w.max_restarts = 1;
    w.restart_delay_secs = 3600;
    let mut store = Store::default();
    store.insert(
        app.name.clone(),
        Record {
            app: app.clone(),
            revision: 1,
            enabled: true,
            nodes: BTreeMap::from([("web".into(), "disconnected".into())]),
            errors: vec!["failed".into()],
            retries: BTreeMap::from([(
                "web".into(),
                crate::state::Retry {
                    pending: true,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
    );
    let mut raw = None;
    engine.save(&mut raw, &store).await.unwrap();
    let view = engine
        .action("site", "failover", Some("local"))
        .await
        .unwrap();
    assert_eq!(view.workloads[0].node, "local");
    assert_eq!(view.state, "degraded");
    let view = engine.apply(app).await.unwrap();
    assert_eq!(view.workloads[0].restarts, 0);
    assert!(view.errors[0].contains("restart delay"));
    let (mut raw, mut store) = engine.read().await.unwrap();
    assert_eq!(store["site"].detached[0].0, "disconnected");
    store
        .get_mut("site")
        .unwrap()
        .retries
        .get_mut("web")
        .unwrap()
        .next_ms = 0;
    engine.save(&mut raw, &store).await.unwrap();
    engine.reconcile().await.unwrap();
    engine.reconcile().await.unwrap();
    let view = &engine.list().await.unwrap()[0];
    assert_eq!(view.workloads[0].restarts, 1);
    assert!(view.errors[0].contains("restart limit"));
    assert_eq!(
        engine
            .events()
            .await
            .unwrap()
            .iter()
            .filter(|e| e["state"] == "restarting")
            .count(),
        1
    );
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn rollback_history_and_desired_state_survive_control_restart() {
    let root = tempfile::tempdir().unwrap();
    let cfg = orch_consensus::Config::single(root.path());
    let kv = Kv::open(cfg.clone()).await.unwrap();
    let engine = Engine::open(root.path(), "worker", kv.clone()).unwrap();
    let mut app = example();
    let w = &mut app.workloads[0];
    w.spec.runtime = "process".into();
    w.spec.image.clear();
    w.spec.command = vec![
        root.path()
            .join("missing-program")
            .to_string_lossy()
            .into_owned(),
    ];
    // Failed starts stay visible and retriable. No actual service is launched.
    let initial = engine.apply(app.clone()).await.unwrap();
    assert_eq!(initial.state, "degraded");
    assert_eq!(engine.apply(app.clone()).await.unwrap().revision, 1);
    app.workloads[0].spec.env.clear();
    assert_eq!(engine.apply(app).await.unwrap().revision, 2);
    assert_eq!(
        engine
            .action("site", "rollback", None)
            .await
            .unwrap()
            .revision,
        3
    );
    assert_eq!(
        engine.action("site", "stop", None).await.unwrap().state,
        "stopped"
    );
    drop(engine);
    kv.shutdown().await.unwrap();
    drop(kv);
    let kv = Kv::open(cfg).await.unwrap();
    let engine = Engine::open(root.path(), "worker", kv.clone()).unwrap();
    engine.reconcile().await.unwrap();
    assert_eq!(engine.revisions("site").await.unwrap(), vec![3, 2, 1]);
    assert_eq!(engine.list().await.unwrap()[0].state, "stopped");
    engine.action("site", "delete", None).await.unwrap();
    assert!(engine.list().await.unwrap().is_empty());
    let events = engine.events().await.unwrap();
    assert_eq!(events[0]["state"], "deleted");
    assert!(events.iter().any(|event| event["state"] == "rollback"));
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("private-token")
    );
    kv.shutdown().await.unwrap();
}

#[test]
fn assignment_history_is_bounded_and_ordered() {
    let mut db = Store::default();
    let r = Record {
        app: example(),
        ..Default::default()
    };
    for _ in 0..550 {
        db.note(&r, "failed", Some("web"));
    }
    assert_eq!(db.events.len(), 512);
    assert_eq!(db.events.back().unwrap()["id"], 550);
    assert_eq!(db.events.front().unwrap()["id"], 39);
}
