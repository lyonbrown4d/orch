use super::{Spec, launch, one};

#[test]
fn admin_options_are_explicit_and_well_scoped() {
    let mut s: Spec = serde_json::from_str(
        r#"{
        "image":"demo","ports":{"8080":80},"volumes":{"state":"/data","conf":"/config"},
        "container":{"read_only":["conf"],"udp_ports":{"8053":53},
        "host_ips":{"8080":"127.0.0.1","8053":"::1"},"network_mode":"app-bridge"}
    }"#,
    )
    .unwrap();
    s.validate().unwrap();
    assert!(!s.container.privileged);
    assert!(
        !launch("orch-api", &s)
            .get_args()
            .any(|a| a == "--privileged")
    );
    s.container.privileged = true;
    for runtime in ["docker", "podman"] {
        s.runtime = runtime.into();
        s.validate().unwrap();
        let cmd = launch("orch-api", &s);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"--privileged"));
        assert!(args.windows(2).any(|w| w == ["--network", "app-bridge"]));
        assert!(args.contains(&"127.0.0.1:8080:80/tcp"));
        assert!(args.contains(&"[::1]:8053:53/udp"));
        assert!(args.contains(&"type=volume,src=conf,dst=/config,readonly"));
        assert!(args.contains(&"type=volume,src=state,dst=/data"));
    }
}

#[test]
fn bad_options_cannot_be_silently_ignored() {
    let mut s = Spec {
        image: "app".into(),
        ..Default::default()
    };
    s.container.host_ips.insert(80, "127.0.0.1".into());
    assert!(s.validate().is_err());
    s.container.udp_ports.insert(80, 80);
    s.validate().unwrap();
    s.container.host_ips.insert(80, "--privileged".into());
    assert!(s.validate().is_err());
    s.container.host_ips.clear();
    for mode in [
        "host",
        "none",
        "--privileged",
        "bridge,host",
        "network with spaces",
    ] {
        s.container.network_mode = mode.into();
        assert!(s.validate().is_err());
    }
    s.container.network_mode.clear();
    s.container.read_only.insert("missing".into());
    assert!(s.validate().is_err());
    s.container.read_only.clear();
    s.container.udp_ports.insert(80, 0);
    assert!(s.validate().is_err());
    s.container.udp_ports.clear();
    s.container.privileged = true;
    s.runtime = "containerd".into();
    assert!(s.validate().is_err());
    s.runtime = "process".into();
    s.command.push("app".into());
    assert!(s.validate().is_err());
}
#[test]
fn launch_uses_distinct_args_and_labels() {
    let mut s = Spec {
        command: vec!["/start me".into()],
        image: "demo".into(),
        cpu_millis: 50,
        ..Default::default()
    };
    s.volumes.insert("app-data".into(), "/data".into());
    let cmd = launch("orch-db", &s);
    let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
    assert!(args.contains(&"orch.io/service=orch-db"));
    assert!(args.contains(&"type=volume,src=app-data,dst=/data"));
    assert!(args.contains(&"0.050"));
    assert!(args.contains(&"/start me"));
}
#[test]
fn ambiguous_runtime_ids_fail_closed() {
    assert_eq!(one("".into()).unwrap(), None);
    assert!(one("aabb\nccdd".into()).is_err());
    assert!(one("--force".into()).is_err());
}
