use super::{bindings, normalize, physical_name};
use crate::{App, Engine, Record, Store};
use orch_consensus::{Config, Kv};
use serde_json::json;

fn app(name: &str) -> App {
    serde_json::from_value(json!({
        "name": name,
        "workloads": [{
            "name": "db",
            "spec": {
                "image": "db",
                "volumes": {"data": "/data"},
                "container": {"read_only": ["data"]}
            }
        }]
    }))
    .unwrap()
}

#[test]
fn private_names_isolate_apps_but_allow_same_app_sharing_and_replay() {
    let mut a = app("orders");
    let mut extra = a.workloads[0].clone();
    extra.name = "reader".into();
    a.workloads.push(extra);
    let mut replay = a.clone();
    let mut b = app("other");
    normalize(&mut a).unwrap();
    normalize(&mut b).unwrap();
    normalize(&mut replay).unwrap();
    a.validate().unwrap();
    assert_eq!(a, replay);
    let mounts = &a.workloads[0].spec.volumes;
    assert_eq!(mounts, &a.workloads[1].spec.volumes);
    assert_ne!(mounts, &b.workloads[0].spec.volumes);
    let key = mounts.keys().next().unwrap();
    assert_ne!(key, "data");
    assert!(a.workloads[0].spec.container.read_only.contains(key));
    assert_ne!(physical_name("a-b", "c"), physical_name("a", "b-c"));
    assert_ne!(
        physical_name("orders..dev", "data"),
        physical_name("orders..prod", "data")
    );
}

#[test]
fn long_valid_names_fit_the_driver_without_hiding_invalid_sources() {
    let mut a = app(&"x".repeat(48));
    let spec = &mut a.workloads[0].spec;
    spec.volumes.insert("d".repeat(110), "/second".into());
    normalize(&mut a).unwrap();
    a.validate().unwrap();
    let mut b = app("other");
    b.workloads[0]
        .spec
        .volumes
        .insert("-x".into(), "/bad".into());
    assert!(normalize(&mut b).is_err());
}

#[test]
fn explicit_names_and_absolute_paths_keep_their_read_only_flags() {
    let mut a = app("orders");
    let w = &mut a.workloads[0];
    w.external_volumes.insert("data".into());
    for (source, target) in [
        ("/srv/db", "/unix"),
        (r"D:\db", "/windows"),
        (r"\\host\share", "/unc"),
    ] {
        w.spec.volumes.insert(source.into(), target.into());
        w.spec.container.read_only.insert(source.into());
    }
    let original = a.clone();
    normalize(&mut a).unwrap();
    assert_eq!(a, original);
}

#[test]
fn external_names_cannot_alias_managed_volumes_or_host_paths() {
    for key in [physical_name("orders", "data"), "/host".into()] {
        let mut a = app("other");
        let w = &mut a.workloads[0];
        w.external_volumes.insert(key.clone());
        w.spec.volumes.insert(key, "/elsewhere".into());
        assert!(a.validate().is_err());
    }
    let mut a = app("other");
    a.workloads[0].external_volumes.insert("missing".into());
    assert!(a.validate().is_err());
}

fn running() -> Store {
    let mut db = Store::default();
    let mut app = app("orders");
    normalize(&mut app).unwrap();
    db.insert(
        app.name.clone(),
        Record {
            app,
            revision: 1,
            enabled: true,
            nodes: [("db".into(), "disconnected".into())].into(),
            addresses: [("db".into(), "db".into())].into(),
            ..Default::default()
        },
    );
    db
}

#[tokio::test]
async fn failed_stop_never_reports_the_disconnected_volume_released() {
    let root = tempfile::tempdir().unwrap();
    let kv = Kv::open(Config::single(root.path())).await.unwrap();
    let engine = Engine::open(root.path(), "local", kv.clone()).unwrap();
    let mut raw = None;
    engine.save(&mut raw, &running()).await.unwrap();
    // Reapplying the original logical name should reuse the stored revision
    // without contacting the offline node or qualifying the name twice.
    let replay = engine.apply(app("orders")).await.unwrap();
    assert_eq!(replay.revision, 1);
    assert_eq!(engine.volumes().await.unwrap()[0]["state"], "bound");
    engine.action("orders", "stop", None).await.unwrap();
    let rows = engine.volumes().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["state"], "failed");
    assert_eq!(row["node"], "disconnected");
    assert!(row["error"].as_str().unwrap().contains("disconnected"));
    assert_eq!(row["read_only"], true);
    kv.shutdown().await.unwrap();
}

#[test]
fn retiring_mount_remains_visible_even_after_manifest_removed_it() {
    let mut db = running();
    let r = db.get_mut("orders").unwrap();
    let old = r.app.workloads[0].clone();
    r.retiring.push(("disconnected".into(), old));
    r.app.workloads[0].spec.volumes.clear();
    r.app.workloads[0].spec.container.read_only.clear();
    let rows = bindings(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["state"], "stopping");
    db.get_mut("orders").unwrap().retiring.clear();
    assert!(bindings(&db).is_empty());
}

#[test]
fn rolling_update_only_attributes_a_stop_failure_to_the_old_mount() {
    let mut db = running();
    let r = db.get_mut("orders").unwrap();
    let old = r.app.workloads[0].clone();
    r.replacements
        .insert("db".into(), ("disconnected".into(), old));
    let spec = &mut r.app.workloads[0].spec;
    spec.volumes = [("new".into(), "/data".into())].into();
    spec.container.read_only.clear();
    let rows = bindings(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source"], physical_name("orders", "data"));
    assert_eq!(rows[0]["state"], "bound");

    let r = db.get_mut("orders").unwrap();
    r.retiring.push(r.replacements.remove("db").unwrap());
    r.addresses.clear();
    r.stop_errors.insert("db".into(), "offline".into());
    let rows = bindings(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["state"], "failed");
    assert_eq!(rows[0]["error"], "offline");
    assert_eq!(rows[1]["source"], "new");
    assert_eq!(rows[1]["state"], "pending");
    assert!(rows[1]["error"].is_null());
}

#[test]
fn confirmed_stop_releases_the_binding() {
    let mut db = running();
    let r = db.get_mut("orders").unwrap();
    r.enabled = false;
    r.addresses.clear();
    assert_eq!(bindings(&db)[0]["state"], "released");
}
