use super::{Capacity, catalog, plan};
use crate::{App, DriverResponse, Record, Store, Workload, state::Retry};
use std::collections::{BTreeMap, BTreeSet};

fn example() -> App {
    let mut w = Workload {
        name: "web".into(),
        ..Default::default()
    };
    w.spec.image = "nginx".into();
    App {
        name: "site".into(),
        workloads: vec![w],
    }
}

fn host(free_cpu: u64, free_mem: u64) -> Capacity {
    Capacity::new(DriverResponse {
        cpu: 4000,
        memory: 8000,
        available_cpu: free_cpu,
        available_memory: free_mem,
        compute_cpu: 1000,
        compute_memory: 2000,
        runtimes: vec!["docker".into()],
        ..Default::default()
    })
}

fn workload(cpu: u64, memory: u64) -> Workload {
    let mut w = example().workloads.remove(0);
    w.spec.cpu_millis = cpu;
    w.spec.memory_bytes = memory;
    w
}

#[test]
fn measured_headroom_and_static_budget_each_limit_placement() {
    let mut c = host(500, 1000);
    assert!(c.fits(&workload(500, 1000)));
    assert!(!c.fits(&workload(501, 1000)));
    assert!(!c.fits(&workload(500, 1001)));
    c.reserve(&workload(250, 500));
    assert!(!c.fits(&workload(251, 1)));
    assert!(!c.fits(&workload(1, 501)));

    let mut c = host(4000, 8000);
    assert!(!c.fits(&workload(3001, 0)));
    assert!(!c.fits(&workload(0, 6001)));
    c.account(&workload(1500, 3500));
    assert!(c.fits(&workload(1500, 2500)));
    assert!(!c.fits(&workload(1501, 2500)));
    assert!(!c.fits(&workload(1500, 2501)));
    let row = c.describe("local".into(), "local".into(), true);
    assert_eq!(row["free_cpu_millis"], 1500);
    assert_eq!(row["free_memory_bytes"], 2500);
}

#[test]
fn existing_usage_is_not_charged_twice() {
    let mut c = host(500, 1000);
    c.account(&workload(1000, 2000));
    c.retain_running(&workload(500, 1500));
    let growth = workload(1000, 2500);
    assert!(c.fits(&growth));
    assert!(!c.fits(&workload(1001, 2500)));
    c.reserve(&growth);
    assert_eq!(
        c.describe("a".into(), "local".into(), true)["free_cpu_millis"],
        0
    );
}

#[test]
fn candidates_restrict_placement_and_break_ties() {
    let caps = || {
        BTreeMap::from([
            ("a".into(), host(1000, 8000)),
            ("b".into(), host(1000, 8000)),
            ("c".into(), host(3000, 8000)),
        ])
    };
    let mut app = example();
    app.workloads[0].candidates = vec!["b".into(), "a".into()];
    let db = Store::default();
    assert!(app.validate().is_ok());
    let result = plan(&mut caps(), &db, &app, "apply", None, None).unwrap();
    assert_eq!(result["web"], "b");
    assert!(plan(&mut caps(), &db, &app, "migrate", Some("c"), None).is_err());
    app.workloads[0].node = "c".into();
    assert!(app.validate().is_err());
    app.workloads[0].node.clear();
    app.workloads[0].candidates = vec!["d".into(), "d".into()];
    assert!(app.validate().is_err());
    app.workloads[0].candidates.pop();
    assert!(plan(&mut caps(), &db, &app, "rebalance", None, None).is_err());
}

#[test]
fn failover_preserves_unaffected_sibling_and_rejects_bad_explicit_group() {
    let mut caps = BTreeMap::from([("a".to_string(), host(4000, 8000))]);
    let mut healthy = workload(500, 500);
    healthy.name = "healthy".into();
    let app = App {
        name: "site".into(),
        workloads: vec![workload(500, 500), healthy],
    };
    let mut db = Store::default();
    db.insert(
        app.name.clone(),
        Record {
            app: app.clone(),
            enabled: true,
            nodes: BTreeMap::from([
                ("web".into(), "lost".into()),
                ("healthy".into(), "unchanged".into()),
            ]),
            retries: BTreeMap::from([(
                "web".into(),
                Retry {
                    pending: true,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
    );
    let assignments = plan(&mut caps, &db, &app, "failover", None, None).unwrap();
    assert_eq!(assignments["web"], "a");
    assert_eq!(assignments["healthy"], "unchanged");
    let group = BTreeSet::from(["healthy".into(), "web".into()]);
    assert!(plan(&mut caps, &db, &app, "failover", None, Some(&group)).is_err());
}

#[test]
fn pending_replacement_preserves_old_capacity_for_other_apps_only() {
    let mut old = workload(1000, 2000);
    old.spec.ports.insert(8090, 80);
    let db = {
        let mut db = Store::default();
        db.insert(
            "site".into(),
            Record {
                app: example(),
                enabled: true,
                nodes: BTreeMap::from([("web".into(), "new".into())]),
                replacements: BTreeMap::from([("web".into(), ("host".into(), old.clone()))]),
                ..Default::default()
            },
        );
        db
    };
    let hosts = || BTreeMap::from([("host".into(), host(100, 100))]);
    let mut caps = hosts();
    catalog::account(&mut caps, &db, "other", |_, _| true);
    assert!(!caps["host"].fits(&old));
    assert_eq!(
        caps["host"].describe("host".into(), "local".into(), true)["reserved_cpu_millis"],
        1000
    );
    let mut caps = hosts();
    catalog::account(&mut caps, &db, "site", |_, _| true);
    assert!(caps["host"].fits(&old));
}
