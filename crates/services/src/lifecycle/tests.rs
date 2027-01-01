use super::*;
use crate::{App, Store, state::Retry};
use orch_consensus::Kv;

#[test]
fn dotted_names_and_namespaces_have_unique_keys() {
    let mut keys = BTreeSet::new();
    for name in ["db", "db.dev", "db.dev.default", "db.default"] {
        assert_eq!(
            App::service_key(name, None),
            App::service_key(name, Some("default"))
        );
        for ns in ["dev", "qa", "default"] {
            let key = App::service_key(name, Some(ns)).unwrap();
            assert_eq!(App::service_identity(&key), (name, ns));
            assert!(keys.insert(key));
        }
    }
    assert!(App::service_key("db", Some("dev.qa")).is_err());
    assert!(App::service_key("db", Some("DEFAULT")).is_err());
    assert!(App::service_key("db..qa", None).is_err());
    assert!(App::service_key(&"d".repeat(45), Some("dev")).is_err());
}

fn fixture() -> Record {
    let mut r = Record {
        enabled: true,
        revision: 1,
        app: App {
            name: "site".into(),
            workloads: vec![],
        },
        ..Default::default()
    };
    for name in ["api", "db", "other"] {
        let mut w = Workload {
            name: name.into(),
            ..Default::default()
        };
        if name == "api" {
            w.depends_on.push("db".into());
        }
        w.spec.image = "example".into();
        r.app.workloads.push(w);
        r.nodes.insert(name.into(), "old".into());
        r.addresses.insert(name.into(), "127.0.0.1".into());
        r.retries.insert(
            name.into(),
            Retry {
                count: 3,
                ..Default::default()
            },
        );
    }
    r
}

#[test]
fn migration_stops_dependents_first_and_retains_unselected_assignments() {
    let mut r = fixture();
    let names = ["db".into(), "api".into(), "db".into()];
    let selected = selection(&r, &names, "migrate").unwrap();
    let nodes = BTreeMap::from([("db".into(), "new".into()), ("api".into(), "new".into())]);
    let changed = transition(&mut r, &selected, "migrate", &nodes).unwrap();
    assert_eq!(changed, ["db", "api"]);
    assert_eq!(
        r.retiring
            .iter()
            .map(|(_, w)| w.name.as_str())
            .collect::<Vec<_>>(),
        ["api", "db"]
    );
    assert_eq!(r.nodes["db"], "new");
    assert_eq!(r.nodes["api"], "new");
    assert_eq!(r.nodes["other"], "old");
    assert_eq!(r.retries["other"].count, 3);
    assert_eq!(r.addresses.len(), 1);
    assert!(r.addresses.contains_key("other"));
}

#[test]
fn explicit_failover_rejects_a_mixed_selection() {
    let mut r = fixture();
    r.addresses.remove("db");
    r.retries.get_mut("db").unwrap().pending = true;
    assert!(selection(&r, &["db".into(), "api".into()], "failover").is_err());
    assert!(selection(&r, &["db".into()], "failover").is_ok());
}

#[tokio::test]
async fn invalid_selection_preserves_registry_and_events() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(root.path()))
        .await
        .unwrap();
    let engine = Engine::open(root.path(), "local", kv.clone()).unwrap();
    let mut db = Store::default();
    db.insert("site".into(), fixture());
    let mut expected = None;
    engine.save(&mut expected, &db).await.unwrap();
    let result = engine
        .workloads_action("site", &["db".into(), "missing".into()], "stop", None)
        .await;
    assert!(result.unwrap_err().contains("missing"));
    assert_eq!(engine.read().await.unwrap().0, expected);
    assert!(engine.events().await.unwrap().is_empty());
    kv.shutdown().await.unwrap();
}
