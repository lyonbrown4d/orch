mod recovery;
mod routing;

use crate::{App, Engine, Record, Store, Workload};
use orch_consensus::Kv;
use std::{collections::BTreeMap, time::Duration};

fn example() -> App {
    let mut workload = Workload {
        name: "web".into(),
        host: "demo.example".into(),
        port: 80,
        path: "/".into(),
        ..Default::default()
    };
    workload.spec.image = "nginx".into();
    workload
        .spec
        .env
        .insert("PASSWORD".into(), "private-token".into());
    App {
        name: "site".into(),
        workloads: vec![workload],
    }
}

#[test]
fn lifecycle_validates_policy_probes_deadlines_and_rollout_order() {
    let mut app = example();
    let mut first = app.workloads[0].clone();
    first.name = "z".into();
    first.kind = "job".into();
    assert_eq!(first.effective_restart(), "never");
    assert_eq!(app.workloads[0].effective_restart(), "always");
    app.workloads[0].rollout_order = 10;
    app.workloads.push(first);
    assert_eq!(app.ordered().unwrap()[0].name, "z");
    app.workloads[1].depends_on.push("web".into());
    assert_eq!(app.ordered().unwrap()[0].name, "web");
    app.workloads[1].restart_policy = "sometimes".into();
    assert!(app.validate().is_err());
    app.workloads[1].restart_policy = "on-failure".into();
    app.workloads[1].rollout_deadline_secs = 86_401;
    assert!(app.validate().is_err());
    app.workloads[1].rollout_deadline_secs = 5;
    app.workloads[1].spec.health_path = "/ready".into();
    assert!(app.validate().is_err());
    app.workloads[1].health_port = 8080;
    app.validate().unwrap();
}

#[tokio::test]
async fn scoped_job_completes_once_without_touching_its_sibling() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "local", kv.clone()).unwrap();
    let mut app = example();
    let mut job = Workload {
        name: "task".into(),
        kind: "job".into(),
        restart_policy: "on-failure".into(),
        ..Default::default()
    };
    job.spec.runtime = "process".into();
    // The test harness lists tests and exits successfully without executing any.
    job.spec.command = vec![
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        "--list".into(),
    ];
    app.workloads.push(job);
    let mut db = Store::default();
    db.insert(
        "site".into(),
        Record {
            app,
            revision: 1,
            nodes: BTreeMap::from([
                ("web".into(), "disconnected".into()),
                ("task".into(), "local".into()),
            ]),
            ..Default::default()
        },
    );
    engine.save(&mut None, &db).await.unwrap();
    let view = engine
        .workload_action("site", "task", "start", None)
        .await
        .unwrap();
    assert_eq!(view.workloads[0].state, "stopped");
    for _ in 0..60 {
        engine.reconcile().await.unwrap();
        if engine.list().await.unwrap()[0].workloads[1].state == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    engine.reconcile().await.unwrap();
    let view = &engine.list().await.unwrap()[0];
    assert_eq!(view.workloads[0].state, "stopped");
    assert_eq!(view.workloads[1].state, "completed");
    assert_eq!(view.workloads[1].restarts, 0);
    assert!(
        engine
            .events()
            .await
            .unwrap()
            .iter()
            .all(|event| event["workload"] == "task")
    );
    let stopped = engine
        .workload_action("site", "task", "stop", None)
        .await
        .unwrap();
    assert_eq!(stopped.state, "stopped");
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn never_policy_blocks_automatic_restarts_after_start_failure() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "local", kv.clone()).unwrap();
    let mut app = example();
    let w = &mut app.workloads[0];
    w.restart_policy = "never".into();
    w.spec.runtime = "process".into();
    w.spec.image.clear();
    w.spec.command = vec![
        root.path()
            .join("missing-executable")
            .to_string_lossy()
            .into_owned(),
    ];
    engine.apply(app).await.unwrap();
    engine.reconcile().await.unwrap();
    let view = &engine.list().await.unwrap()[0];
    assert_eq!(view.workloads[0].restarts, 0);
    assert!(view.errors[0].contains("restart disabled"));
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn placement_refuses_to_rebind_local_data_or_reuse_ports() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "worker", kv.clone()).unwrap();
    let mut app = example();
    app.workloads[0]
        .spec
        .volumes
        .insert("data".into(), "/srv".into());
    app.workloads[0].spec.ports.insert(8091, 80);
    let record = Record {
        app: app.clone(),
        enabled: true,
        nodes: BTreeMap::from([("web".into(), "worker".into())]),
        ..Default::default()
    };
    let mut db = Store::default();
    db.insert(app.name.clone(), record);
    let result = engine
        .place(&db, &app, "migrate", Some("unconfigured-node"))
        .await
        .unwrap_err();
    assert!(result.contains("local volumes"));
    app.name = "second".into();
    assert!(engine.place(&db, &app, "apply", None).await.is_err());
    kv.shutdown().await.unwrap();
}
