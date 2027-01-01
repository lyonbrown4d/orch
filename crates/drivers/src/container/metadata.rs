//! Only trusted Docker and Podman specs may add runtime labels and networks.
use crate::{Outcome, Spec, name};
use std::collections::BTreeSet;

pub(super) fn primary_address(raw: &str, name: &str) -> Outcome<String> {
    let networks: serde_json::Value = serde_json::from_str(raw).map_err(crate::err)?;
    let primary = &networks[name];
    ["IPAddress", "GlobalIPv6Address"]
        .into_iter()
        .filter_map(|field| primary[field].as_str())
        .find(|ip| ip.parse::<std::net::IpAddr>().is_ok())
        .map(String::from)
        .ok_or_else(|| format!("no container address on primary network {name}"))
}

pub(super) fn validate(s: &Spec) -> Outcome<()> {
    let opts = &s.container;
    if s.runtime == "containerd"
        && (!opts.additional_networks.is_empty() || !opts.labels.is_empty())
    {
        return Err("additional_networks and labels require Docker or Podman".into());
    }
    for (key, value) in &opts.labels {
        if key.is_empty()
            || key.starts_with("orch.io/")
            || key
                .chars()
                .any(|c| c == '=' || c.is_control() || c.is_whitespace())
            || value.contains(['\0', '\n', '\r'])
        {
            return Err("invalid label or reserved orch.io/ label".into());
        }
    }
    if !opts.additional_networks.is_empty() {
        let mut networks = BTreeSet::new();
        for network in std::iter::once(&opts.network_mode).chain(&opts.additional_networks) {
            if name(network).is_err()
                || matches!(network.as_str(), "host" | "none" | "bridge" | "default")
                || !networks.insert(network)
            {
                return Err("multiple networks require distinct user-defined network names".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Spec, container::launch};

    #[test]
    fn multi_network_address_stays_on_selected_network() {
        let networks =
            r#"{"a":{"IPAddress":"10.0.0.1"},"z":{"IPAddress":"","GlobalIPv6Address":"fd00::2"}}"#;
        assert_eq!(super::primary_address(networks, "z").unwrap(), "fd00::2");
        assert!(super::primary_address(networks, "missing").is_err());
    }

    #[test]
    fn labels_and_networks_use_separate_arguments() {
        let mut spec = Spec {
            image: "demo".into(),
            ..Default::default()
        };
        spec.container.network_mode = "edge".into();
        spec.container.additional_networks.push("backend".into());
        spec.container
            .labels
            .insert("config".into(), "a b=c".into());
        for runtime in ["docker", "podman"] {
            spec.runtime = runtime.into();
            spec.validate().unwrap();
            let command = launch("orch-app", &spec);
            let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
            for pair in [
                ["--network", "edge"],
                ["--network", "backend"],
                ["--label", "orch.io/service=orch-app"],
                ["--label", "config=a b=c"],
            ] {
                assert!(args.windows(2).any(|a| a == pair));
            }
        }
        spec.runtime = "containerd".into();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn reserved_labels_and_incompatible_networks_fail_early() {
        let mut spec = Spec {
            image: "demo".into(),
            ..Default::default()
        };
        for key in ["orch.io/service", "orch.io/image-id", "", "x=y", "x\n"] {
            spec.container.labels.insert(key.into(), "value".into());
            assert!(spec.validate().is_err());
            spec.container.labels.clear();
        }
        spec.container.additional_networks.push("edge".into());
        for primary in ["edge", "host", "none", "bridge", ""] {
            spec.container.network_mode = primary.into();
            assert!(spec.validate().is_err());
        }
    }
}
