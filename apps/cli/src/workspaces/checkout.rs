use super::Pin;
use crate::{
    api::{Api, send},
    print_json,
};
use anyhow::{Context, Result, ensure};
use orch_model::Snapshot;
use reqwest::Method;
use serde_json::json;
use std::{fs, path::Path};

pub(super) fn download(api: &Api, pin: &Pin, output: &Path) -> Result<()> {
    let snapshot: Snapshot = send(
        api.request(Method::GET, &["workspaces", &pin.name, "snapshot"])?
            .query(&[("revision", &pin.revision)]),
    )?;
    extract(&snapshot, &pin.revision, output)?;
    print_json(&json!({
        "name":pin.name,
        "revision":snapshot.id,
        "files":snapshot.file_count(),
        "bytes":snapshot.byte_count(),
        "output":output,
    }))
}

fn extract(snapshot: &Snapshot, revision: &str, output: &Path) -> Result<()> {
    ensure!(
        snapshot.id == revision,
        "workspace checkout returned a different revision"
    );
    restore(snapshot, output)
}

pub(crate) fn restore(snapshot: &Snapshot, output: &Path) -> Result<()> {
    orch_workspace::validate(snapshot).map_err(anyhow::Error::msg)?;
    ensure!(
        output.file_name().is_some(),
        "choose a new output directory"
    );
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).context("creating output parent")?;
    }
    // Reserve the final component exclusively. Neither an existing empty
    // directory nor a symlink can be accepted as a fresh checkout.
    let dir = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(output)
        .context("checkout requires a new output directory")?;
    orch_workspace::materialize(snapshot, output)
        .map_err(anyhow::Error::msg)
        .context("checkout failed, discard the incomplete output directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_validates_before_writes_and_never_reuses_output() {
        let root = std::env::temp_dir().join(format!("orch-checkout-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let input = root.join("src");
        fs::create_dir(&input).unwrap();
        fs::write(input.join("file.txt"), "a").unwrap();
        let snapshot = orch_workspace::capture(&input).unwrap();
        let output = root.join("copy");
        assert!(extract(&snapshot, "different", &output).is_err());
        assert!(!output.exists());
        let mut corrupted = snapshot.clone();
        corrupted.id = "f".repeat(64);
        assert!(extract(&corrupted, &corrupted.id, &output).is_err());
        assert!(!output.exists());
        fs::create_dir(&output).unwrap();
        assert!(extract(&snapshot, &snapshot.id, &output).is_err());
        fs::remove_dir(&output).unwrap();
        extract(&snapshot, &snapshot.id, &output).unwrap();
        assert_eq!(fs::read_to_string(output.join("file.txt")).unwrap(), "a");
        fs::write(output.join("file.txt"), "protected").unwrap();
        assert!(extract(&snapshot, &snapshot.id, &output).is_err());
        assert_eq!(
            fs::read_to_string(output.join("file.txt")).unwrap(),
            "protected"
        );
        for dir in [input, output] {
            fs::remove_file(dir.join("file.txt")).unwrap();
            fs::remove_dir(dir).unwrap();
        }
        fs::remove_dir(root).unwrap();
    }
}
