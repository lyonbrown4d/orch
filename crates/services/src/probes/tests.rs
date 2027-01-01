use super::*;
use crate::App;

fn tcp(port: u16) -> Probe {
    Probe {
        port,
        retries: 2,
        interval_ms: 500,
        ..Probe::default()
    }
}

#[test]
fn startup_gates_other_phases_and_runs_only_until_first_success() {
    let now = Instant::now();
    let health = Health {
        startup: Some(Probe {
            start_period_ms: 200,
            ..tcp(81)
        }),
        liveness: Some(tcp(82)),
        readiness: Some(tcp(83)),
    };
    let mut monitor = Monitor::new(&health, now);
    let mut seen = Vec::new();
    for ms in [0, 150, 200, 230, 700, 900, 1200] {
        let report = monitor.observe(now + Duration::from_millis(ms), |p| {
            seen.push((ms, p.port));
            if ms == 200 {
                Err("busy".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(report == Status::Ready, ms >= 700);
        assert!(!monitor.failed);
    }
    assert_eq!(
        seen,
        [
            (200, 81),
            (700, 81),
            (700, 82),
            (700, 83),
            (1200, 82),
            (1200, 83)
        ]
    );
}

#[test]
fn startup_attempt_limit_is_counted_by_samples_not_elapsed_time() {
    let now = Instant::now();
    let mut monitor = Monitor::new(
        &Health {
            startup: Some(tcp(81)),
            ..Health::default()
        },
        now,
    );
    let first = monitor
        .observe(now, |_| Err("down".into()))
        .response()
        .unwrap();
    assert!(first.not_ready.is_some() && first.unhealthy.is_none());
    let second = monitor
        .observe(now + Duration::from_secs(90), |_| Err("down".into()))
        .response()
        .unwrap();
    assert!(second.unhealthy.as_deref().unwrap().contains("startup"));
    assert!(monitor.failed);
}

#[test]
fn readiness_withdraws_routes_without_requesting_restart() {
    let now = Instant::now();
    let mut monitor = Monitor::new(
        &Health {
            readiness: Some(Probe {
                retries: 0,
                ..tcp(80)
            }),
            ..Health::default()
        },
        now,
    );
    assert_eq!(monitor.observe(now, |_| Ok(())), Status::Ready);
    for i in 1..5 {
        let response = monitor
            .observe(now + Duration::from_secs(i), |_| Err("busy".into()))
            .response()
            .unwrap();
        assert!(response.not_ready.unwrap().contains("readiness"));
        assert!(response.unhealthy.is_none());
        assert!(!monitor.failed);
    }
    assert_eq!(
        monitor.observe(now + Duration::from_secs(5), |_| Ok(())),
        Status::Ready
    );
}

#[test]
fn liveness_counts_consecutive_failures_even_when_not_ready() {
    let now = Instant::now();
    let health = Health {
        readiness: Some(tcp(80)),
        liveness: Some(tcp(81)),
        ..Health::default()
    };
    let mut monitor = Monitor::new(&health, now);
    for i in 0..4 {
        let status = monitor.observe(now + Duration::from_secs(i), |p| {
            if p.port == 81 && i == 1 {
                Ok(())
            } else {
                Err("down".into())
            }
        });
        assert_eq!(monitor.failed, i == 3);
        if i == 3 {
            assert!(matches!(status, Status::Failed(msg) if msg.contains("liveness")));
        } else {
            assert!(matches!(status, Status::Waiting(_)));
        }
    }
    let registry = Registry::default();
    registry.0.lock().unwrap().insert("a".into(), monitor);
    assert!(registry.needs_recovery("a", &health));
    assert!(!registry.needs_recovery("b", &health));
    assert!(!registry.needs_recovery("a", &Health::default()));
    registry.reset("a");
    assert!(!registry.needs_recovery("a", &health));
}

#[test]
fn reject_conflicting_or_malformed_probes() {
    let app = App::parse(
        r#"
name: shop
workloads:
  - name: web
    spec: { image: nginx }
    health:
      startup: { port: 80 }
      liveness: { exec: ["true"] }
      readiness: { port: 80, path: "/ready" }
"#,
    )
    .unwrap();
    let mut w = app.workloads[0].clone();
    w.health_port = 80;
    assert!(w.health.validate(&w).is_err());
    w.health_port = 0;
    for invalid in [
        Probe::default(),
        Probe {
            exec: vec!["true".into()],
            ..tcp(80)
        },
        Probe {
            path: "relative".into(),
            ..tcp(80)
        },
        Probe {
            timeout_ms: 60001,
            ..tcp(80)
        },
        Probe {
            retries: 1001,
            ..tcp(80)
        },
        Probe {
            start_period_ms: 86_400_001,
            ..tcp(80)
        },
    ] {
        w.health.readiness = Some(invalid);
        assert!(w.health.validate(&w).is_err());
    }
}

#[test]
#[ignore = "temporary process launched by route_withdrawal_and_liveness_recovery"]
fn holding_process() {
    std::thread::sleep(Duration::from_secs(20));
}

#[test]
#[ignore = "exec probe launched by route_withdrawal_and_liveness_recovery"]
fn ready_when_flag_exists() {
    assert!(std::path::Path::new("ready").exists());
}

#[tokio::test]
async fn route_withdrawal_and_liveness_recovery() {
    let root = tempfile::tempdir().unwrap();
    let kv = orch_consensus::Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = crate::Engine::open(root.path(), "local", kv.clone()).unwrap();
    let fixture = |name: &str| {
        vec![
            std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "--ignored".into(),
            "--exact".into(),
            format!("probes::tests::{name}"),
        ]
    };
    let probe = Probe {
        exec: fixture("ready_when_flag_exists"),
        interval_ms: 1,
        ..Default::default()
    };
    let workload = Workload {
        name: "web".into(),
        port: 8080,
        host: "shop.example".into(),
        path: "/".into(),
        spec: Spec {
            runtime: "process".into(),
            command: fixture("holding_process"),
            cwd: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        },
        health: Health {
            readiness: Some(probe.clone()),
            liveness: Some(Probe {
                retries: 2,
                ..probe
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let flag = root.path().join("ready");
    std::fs::write(&flag, b"ready").unwrap();
    let app = App {
        name: "shop".into(),
        workloads: vec![workload],
    };
    let initial = engine.apply(app).await.unwrap();
    assert!(initial.workloads[0].healthy, "{:?}", initial.errors);
    assert!(engine.routes().iter().any(|r| !r.2.is_empty()));
    std::fs::remove_file(&flag).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.reconcile().await.unwrap();
    let pending = &engine.list().await.unwrap()[0].workloads[0];
    assert_eq!(pending.state, "not_ready");
    assert_eq!(pending.restarts, 0);
    assert!(engine.routes().iter().all(|r| r.2.is_empty()));
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.reconcile().await.unwrap();
    assert_eq!(engine.list().await.unwrap()[0].workloads[0].restarts, 1);
    std::fs::write(&flag, b"ready").unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.reconcile().await.unwrap();
    let recovered = &engine.list().await.unwrap()[0].workloads[0];
    assert!(recovered.healthy);
    assert_eq!(recovered.restarts, 1);
    assert!(engine.routes().iter().any(|r| !r.2.is_empty()));
    engine.action("shop", "delete", None).await.unwrap();
    kv.shutdown().await.unwrap();
}
