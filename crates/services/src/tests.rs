use super::*;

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
fn no_backends_until_ready_and_no_secrets_in_status() {
    let mut r = Record {
        enabled: true,
        app: example(),
        nodes: BTreeMap::from([("web".into(), "node".into())]),
        ..Default::default()
    };
    assert_eq!(r.state(), "starting");
    assert_eq!(
        r.routes("node", &BTreeMap::new()),
        vec![("demo.example".into(), "/".into(), vec![])]
    );
    r.addresses.insert("web".into(), "192.0.2.13".into());
    assert_eq!(r.state(), "running");
    assert_eq!(r.routes("node", &BTreeMap::new())[0].0, "web.site.orch");
    assert_eq!(r.routes("node", &BTreeMap::new())[1].2[0].port(), 80);
    assert!(
        !serde_json::to_string(&r.view())
            .unwrap()
            .contains("private-token")
    );
}

#[tokio::test]
async fn healthy_apply_is_a_noop_and_loopback_routes_belong_to_the_worker() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "gateway", kv.clone()).unwrap();
    let app = example();
    let mut store = Store::default();
    store.insert(
        app.name.clone(),
        Record {
            app: app.clone(),
            revision: 3,
            enabled: true,
            nodes: BTreeMap::from([("web".into(), "worker".into())]),
            addresses: BTreeMap::from([("web".into(), "127.0.0.1".into())]),
            ..Default::default()
        },
    );
    let mut raw = None;
    engine.save(&mut raw, &store).await.unwrap();
    assert_eq!(
        engine.routes(),
        vec![("demo.example".into(), "/".into(), vec![])]
    );
    let view = engine.apply(app).await.unwrap();
    assert_eq!(view.revision, 3);
    assert_eq!(view.state, "running");
    assert_eq!(kv.get(KEY).await.unwrap(), raw);
    engine
        .add_peer("worker", "https://192.0.2.10:3443", "test")
        .unwrap();
    engine.refresh_routes().await.unwrap();
    assert_eq!(engine.routes()[1].2[0].to_string(), "192.0.2.10:80");
    kv.shutdown().await.unwrap();
}

#[test]
fn single_assignment_change_keeps_siblings_live_and_masks_unavailable_private_paths() {
    let mut app = example();
    let mut private = app.workloads[0].clone();
    private.name = "admin".into();
    private.path = "/admin".into();
    app.workloads.push(private);
    let record = Record {
        enabled: true,
        app: app.clone(),
        nodes: BTreeMap::from([
            ("web".into(), "local".into()),
            ("admin".into(), "local".into()),
        ]),
        addresses: BTreeMap::from([
            ("web".into(), "192.0.2.1".into()),
            ("admin".into(), "192.0.2.2".into()),
        ]),
        ..Default::default()
    };
    for moved in [false, true] {
        let mut r = record.clone();
        let mut next = app.clone();
        let mut nodes = r.nodes.clone();
        if moved {
            nodes.insert("admin".into(), "other".into());
        } else {
            next.workloads[1].spec.image = "nginx:updated".into();
        }
        r.retain_assignments(&next, &nodes, true);
        r.nodes = nodes;
        r.app = next;
        assert_eq!(r.addresses.len(), 1);
        assert_eq!(r.addresses["web"], "192.0.2.1");
        let routes = r.routes("local", &BTreeMap::new());
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].0, "web.site.orch");
        assert_eq!(routes[1].1, "/");
        assert_eq!(routes[1].2[0].to_string(), "192.0.2.1:80");
        assert_eq!(routes[2], ("demo.example".into(), "/admin".into(), vec![]));
        r.retain_assignments(&app, &record.nodes, false);
        assert!(r.addresses.is_empty());
        assert!(
            r.routes("local", &BTreeMap::new())
                .iter()
                .all(|(_, _, pool)| pool.is_empty())
        );
    }
}

#[test]
fn explicit_bind_addresses_never_expose_remote_loopback() {
    let mut r = Record {
        enabled: true,
        app: example(),
        nodes: BTreeMap::from([("web".into(), "remote".into())]),
        addresses: BTreeMap::from([("web".into(), "172.17.0.3".into())]),
        ..Default::default()
    };
    let spec = &mut r.app.workloads[0].spec;
    spec.ports.insert(8000, 80);
    spec.container.host_ips.insert(8000, "127.0.0.1".into());
    assert!(r.routes("gateway", &BTreeMap::new())[0].2.is_empty());
    r.app.workloads[0]
        .spec
        .container
        .host_ips
        .insert(8000, "192.0.2.4".into());
    let routes = r.routes("gateway", &BTreeMap::new());
    assert_eq!(routes[1].2[0].to_string(), "192.0.2.4:8000");
    let local = r.routes("remote", &BTreeMap::new());
    assert_eq!(local[1].2[0].to_string(), "172.17.0.3:80");
}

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
