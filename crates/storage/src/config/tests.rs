use super::*;

const SECRET: &str = "test-only-credential-for-the-storage-mesh";
const LOCAL: &str = "127.0.0.1:18181";

fn single_node() -> Config {
    Config {
        node: "one".into(),
        bind: LOCAL.parse().unwrap(),
        peers: BTreeMap::from([("one".into(), LOCAL.parse().unwrap())]),
        secret: SECRET.into(),
        capacity: 100_000,
        replicas: 1,
        dir: "store".into(),
        interval_secs: 5,
        gc_grace_secs: 30,
    }
}

#[test]
fn loads_configurations_without_creating_storage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let data = tmp.path().join("data");
    let json = serde_json::json!({
        "node": "one", "bind": LOCAL, "peers": {"one": LOCAL}, "secret": SECRET,
        "capacity": 100_000, "replicas": 1,
    });
    let toml = format!(
        "node = 'one'\nbind = '{LOCAL}'\nsecret = '{SECRET}'\ncapacity = 100000\n\
         replicas = 1\n[peers]\none = '{LOCAL}'"
    );
    for (file, document) in [
        ("mesh.json", json.to_string()),
        ("mesh.toml", toml),
        ("mesh.yaml", serde_yaml::to_string(&json)?),
        ("mesh.YML", serde_yaml::to_string(&json)?),
    ] {
        let path = tmp.path().join(file);
        fs::write(&path, document)?;
        let cfg = Config::load(&path, &data, false)?;
        assert_eq!(cfg.secret, SECRET);
        assert_eq!(cfg.dir, data.join("storage"));
        assert_eq!(cfg.interval_secs, 30);
        assert_eq!(cfg.gc_grace_secs, 3600);
    }
    assert!(!data.exists());
    Ok(())
}

#[test]
fn secret_fallback_only_applies_to_omitted_field() -> Result<()> {
    let mut json = serde_json::json!({
        "node": "one", "bind": LOCAL, "peers": {"one": LOCAL}, "capacity": 1,
        "replicas": 1, "dir": "other", "interval_secs": 5, "gc_grace_secs": 30,
    });
    let cfg: Config = serde_json::from_value(json.clone())?;
    assert!(cfg.secret == environment_secret());
    json["secret"] = "".into();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("mesh.json");
    fs::write(&path, json.to_string())?;
    assert!(Config::load(&path, tmp.path(), false).is_err());
    json["secret"] = SECRET.into();
    fs::write(&path, json.to_string())?;
    let cfg = Config::load(&path, tmp.path(), false)?;
    assert_eq!(cfg.dir, Path::new("other"));
    assert_eq!(cfg.interval_secs, 5);
    assert_eq!(cfg.gc_grace_secs, 30);
    Ok(())
}

#[test]
fn rejects_ambiguous_and_invalid_documents_without_echoing_credentials() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("mesh.json");
    for suffix in [
        format!(r#""peers":{{"one":"{LOCAL}","one":"{LOCAL}"}}"#),
        format!(r#""peers":{{"one":"{LOCAL}"}},"unknown":"{SECRET}""#),
        format!(r#""peers":"{SECRET}""#),
    ] {
        let raw = format!(
            r#"{{"node":"one","bind":"{LOCAL}","secret":"{SECRET}","capacity":1,"replicas":1,{suffix}}}"#
        );
        fs::write(&path, raw)?;
        let err = Config::load(&path, tmp.path(), false).err().unwrap();
        assert!(!format!("{err:#}").contains(SECRET));
    }
    Ok(())
}

#[test]
fn validates_limits_membership_and_secret() {
    let cfg = single_node();
    cfg.validate(false).unwrap();
    for bad in [
        Config {
            node: "missing".into(),
            ..cfg.clone()
        },
        Config {
            bind: "[::1]:18181".parse().unwrap(),
            ..cfg.clone()
        },
        Config {
            replicas: 2,
            ..cfg.clone()
        },
        Config {
            replicas: 0,
            ..cfg.clone()
        },
        Config {
            capacity: 0,
            ..cfg.clone()
        },
        Config {
            interval_secs: 4,
            ..cfg.clone()
        },
        Config {
            gc_grace_secs: 29,
            ..cfg.clone()
        },
        Config {
            secret: "a".repeat(31),
            ..cfg.clone()
        },
        Config {
            secret: format!("{SECRET} "),
            ..cfg.clone()
        },
        Config {
            dir: PathBuf::new(),
            ..cfg
        },
    ] {
        assert!(bad.validate(true).is_err());
    }
}

#[test]
fn peers_require_unique_names_and_unicast_endpoints() {
    let mut cfg = single_node();
    cfg.replicas = 2;
    for invalid in [
        "127.0.0.1:0",
        LOCAL,
        "[::ffff:127.0.0.1]:18181",
        "0.0.0.0:1000",
        "224.0.0.1:1000",
        "255.255.255.255:1000",
        "[::]:1000",
        "[ff02::1]:1000",
    ] {
        cfg.peers.insert("two".into(), invalid.parse().unwrap());
        assert!(cfg.validate(true).is_err(), "{invalid}");
    }
    cfg.peers
        .insert("two".into(), "192.0.2.1:1000".parse().unwrap());
    assert!(cfg.validate(false).is_err());
    cfg.validate(true).unwrap();
    cfg.node = "two".into();
    cfg.bind = cfg.peers["two"];
    assert!(cfg.validate(false).is_err());
    cfg.validate(true).unwrap();
    cfg.peers
        .insert("../bad".into(), "[::1]:1000".parse().unwrap());
    assert!(cfg.validate(true).is_err());
}
