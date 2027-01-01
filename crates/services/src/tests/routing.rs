use super::example;
use crate::{Engine, KEY, Record, Store};
use orch_consensus::Kv;
use std::collections::BTreeMap;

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
        r.routes("node", &BTreeMap::new(), "orch"),
        vec![("demo.example".into(), "/".into(), vec![])]
    );
    r.addresses.insert("web".into(), "192.0.2.13".into());
    assert_eq!(r.state(), "running");
    assert_eq!(
        r.routes("node", &BTreeMap::new(), "orch")[0].0,
        "web.site.orch"
    );
    let custom = r.routes("node", &BTreeMap::new(), "svc.internal");
    assert_eq!(custom[0].0, "web.site.svc.internal");
    assert_eq!(custom[1], r.routes("node", &BTreeMap::new(), "orch")[1]);
    assert_eq!(
        r.routes("node", &BTreeMap::new(), "orch")[1].2[0].port(),
        80
    );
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
        let routes = r.routes("local", &BTreeMap::new(), "orch");
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].0, "web.site.orch");
        assert_eq!(routes[1].1, "/");
        assert_eq!(routes[1].2[0].to_string(), "192.0.2.1:80");
        assert_eq!(routes[2], ("demo.example".into(), "/admin".into(), vec![]));
        r.retain_assignments(&app, &record.nodes, false);
        assert!(r.addresses.is_empty());
        assert!(
            r.routes("local", &BTreeMap::new(), "orch")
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
    assert!(
        r.routes("gateway", &BTreeMap::new(), "orch")[0]
            .2
            .is_empty()
    );
    r.app.workloads[0]
        .spec
        .container
        .host_ips
        .insert(8000, "192.0.2.4".into());
    let routes = r.routes("gateway", &BTreeMap::new(), "orch");
    assert_eq!(routes[1].2[0].to_string(), "192.0.2.4:8000");
    let local = r.routes("remote", &BTreeMap::new(), "orch");
    assert_eq!(local[1].2[0].to_string(), "172.17.0.3:80");
}
