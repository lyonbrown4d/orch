//! Resolve a Docker tag once, before removing a previous stopped container.
use crate::{Outcome, Spec};
use std::process::Command;

pub(super) fn prepare(
    launch: &mut Command,
    spec: &Spec,
    mut execute: impl FnMut(&mut Command) -> Outcome<String>,
) -> Outcome<String> {
    if spec.runtime != "docker" {
        return Ok(spec.image.clone());
    }
    let reference = &spec.image;
    let pull = execute(Command::new("docker").args(["pull", reference]));
    // Inspect after both success and failure. Only a local image for this
    // exact reference can serve as a fallback when the registry is offline.
    let id = execute(
        Command::new("docker").args(["image", "inspect", "--format", "{{.Id}}", reference]),
    )
    .map_err(|inspect| match &pull {
        Err(e) => format!("docker pull failed: {e}; local image lookup failed: {inspect}"),
        Ok(_) => format!("cannot identify pulled Docker image: {inspect}"),
    })?;
    if !id
        .strip_prefix("sha256:")
        .is_some_and(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("unexpected Docker image ID".into());
    }
    if pull.is_err() {
        tracing::warn!(%reference, %id, "Docker pull failed, using cached image");
    }
    // The tag can change again between inspect and run. Fail if the selected
    // ID has disappeared instead of letting the CLI resolve the tag again.
    launch.args(["--pull=never", "--label", &format!("orch.io/image-id={id}")]);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            image: "internal/web:latest".into(),
            ..Default::default()
        }
    }

    #[test]
    fn pull_then_pin_image_including_offline_fallback() {
        let id = format!("sha256:{}", "a".repeat(64));
        for offline in [false, true] {
            let mut calls = Vec::new();
            let mut launch = Command::new("docker");
            let result = prepare(&mut launch, &spec(), |cmd| {
                let args: Vec<_> = cmd
                    .get_args()
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                calls.push(args);
                match calls.len() {
                    1 if offline => Err("registry offline".into()),
                    1 => Ok("pulled".into()),
                    _ => Ok(id.clone()),
                }
            })
            .unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], ["pull", "internal/web:latest"]);
            assert_eq!(
                calls[1],
                [
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    "internal/web:latest"
                ]
            );
            assert_eq!(result, id);
            let args: Vec<_> = launch.get_args().map(|s| s.to_string_lossy()).collect();
            assert_eq!(args[0], "--pull=never");
            assert_eq!(args[2], format!("orch.io/image-id={id}"));
        }
    }

    #[test]
    fn missing_or_ambiguous_image_is_never_launched() {
        let mut cmd = Command::new("docker");
        let err = prepare(&mut cmd, &spec(), |_| Err("unavailable".into())).unwrap_err();
        assert!(err.contains("pull failed") && err.contains("local image lookup failed"));
        for raw in ["", "sha256:abcd", "sha256:abc\nsha256:def", "--privileged"] {
            assert!(prepare(&mut cmd, &spec(), |_| Ok(raw.into())).is_err());
        }
        assert_eq!(cmd.get_args().len(), 0);
    }

    #[test]
    fn podman_keeps_its_engine_pull_policy() {
        let mut spec = spec();
        spec.runtime = "podman".into();
        let mut cmd = Command::new("podman");
        assert_eq!(
            prepare(&mut cmd, &spec, |_| panic!("unexpected Docker command")).unwrap(),
            spec.image
        );
        assert_eq!(cmd.get_args().len(), 0);
    }
}
