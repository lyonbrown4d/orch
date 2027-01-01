//! Cluster-wide snapshot volumes are independent of service mount names.
use crate::{
    api::{Api, send},
    workspaces::{name_arg, restore},
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use orch_model::Snapshot;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

#[derive(Subcommand)]
pub(crate) enum Storage {
    /// Show distributed storage status.
    Status,
    /// Run one storage reconciliation pass.
    Reconcile,
}

impl Storage {
    pub(crate) fn execute(self, api: &Api) -> Result<Value> {
        match self {
            Self::Status => api.get(&["storage"]),
            Self::Reconcile => send(
                api.request(Method::POST, &["storage", "reconcile"])?
                    .json(&json!({})),
            ),
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Volume {
    /// List snapshot volumes and their retained versions.
    List,
    /// Capture regular files using workspace exclusions and limits (24 MiB).
    Push {
        #[arg(value_parser = name_arg)]
        name: String,
        /// Directory to capture. Private paths and ignored files are excluded.
        #[arg(long, value_name = "DIR")]
        source: PathBuf,
        /// Use 0 to create or supply the current version to update.
        #[arg(long)]
        expected_version: u64,
        /// Number of versions to keep, including the new version (1–64).
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=64))]
        retain: u8,
    },
    /// Verify and restore a snapshot into a new directory.
    Pull {
        #[arg(value_parser = name_arg)]
        name: String,
        /// Select a retained version. Defaults to the latest version.
        #[arg(long)]
        version: Option<NonZeroU64>,
        /// Destination directory. Must not already exist.
        #[arg(short, long, value_name = "DIR")]
        output: PathBuf,
    },
    /// Delete the volume and its retained versions if the current version matches.
    Delete {
        #[arg(value_parser = name_arg)]
        name: String,
        /// Current version returned by list or push.
        #[arg(long)]
        expected_version: NonZeroU64,
    },
}

#[derive(Serialize)]
struct Push {
    expected_version: u64,
    snapshot: Snapshot,
    retain: usize,
}

#[derive(Deserialize)]
struct Download {
    version: NonZeroU64,
    snapshot: Snapshot,
}

impl Volume {
    pub(crate) fn execute(self, api: &Api) -> Result<Value> {
        match self {
            Self::List => api.get(&["storage", "volumes"]),
            Self::Push {
                name,
                source,
                expected_version,
                retain,
            } => {
                let snapshot = capture(&source)?;
                send(
                    api.request(Method::POST, &["storage", "volumes", &name])?
                        .json(&Push {
                            expected_version,
                            snapshot,
                            retain: retain.into(),
                        }),
                )
            }
            Self::Pull {
                name,
                version,
                output,
            } => {
                let mut request = api.request(Method::GET, &["storage", "volumes", &name])?;
                if let Some(version) = version {
                    request = request.query(&[("version", version)]);
                }
                extract(send(request)?, &name, version, &output)
            }
            Self::Delete {
                name,
                expected_version,
            } => send(
                api.request(Method::DELETE, &["storage", "volumes", &name])?
                    .query(&[("expected_version", expected_version)]),
            ),
        }
    }
}

fn capture(source: &Path) -> Result<Snapshot> {
    let snapshot = orch_workspace::capture(source)
        .map_err(anyhow::Error::msg)
        .context("could not capture volume")?;
    if snapshot.file_count() == 0 {
        ensure!(
            std::fs::read_dir(source)?.next().is_none(),
            "refusing an empty version from a nonempty directory; check Git ignores and workspace exclusions"
        );
    }
    Ok(snapshot)
}

fn extract(
    Download { version, snapshot }: Download,
    name: &str,
    requested: Option<NonZeroU64>,
    output: &Path,
) -> Result<Value> {
    ensure!(
        requested.is_none_or(|v| v == version),
        "volume pull returned a different version"
    );
    restore(&snapshot, output)?;
    Ok(json!({
        "name":name,
        "version":version,
        "snapshot_id":snapshot.id,
        "files":snapshot.file_count(),
        "bytes":snapshot.byte_count(),
        "output":output,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Cli, Command};
    use clap::Parser;
    use std::fs;

    #[test]
    fn volume_changes_require_an_explicit_version_and_bound_retention() {
        let create = "orch volume push db.1 --source src --expected-version 0";
        assert!(matches!(
            Cli::try_parse_from(create.split_whitespace())
                .unwrap()
                .command,
            Command::Volume(Volume::Push {
                expected_version: 0,
                retain: 5,
                ..
            })
        ));
        for args in [
            "orch storage status",
            "orch storage reconcile",
            "orch volume list",
            "orch volume push db --source src --expected-version 1 --retain 64",
            "orch volume pull db -o restore --version 2",
            "orch volume pull db --output restore",
            "orch volume delete db --expected-version 3",
        ] {
            Cli::try_parse_from(args.split_whitespace()).unwrap();
        }
        for args in [
            "orch volume push db --source src",
            "orch volume push db --expected-version 0",
            "orch volume push db --source src --expected-version 1 --retain 0",
            "orch volume push db --source src --expected-version 1 --retain 65",
            "orch volume delete db",
            "orch volume delete db --expected-version 0",
            "orch volume pull ../db -o restore",
            "orch volume pull db -o restore --version 0",
        ] {
            assert!(
                Cli::try_parse_from(args.split_whitespace()).is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn excluded_directory_cannot_publish_an_empty_version() {
        let root = std::env::temp_dir().join(format!("orch-ignored-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        assert_eq!(capture(&root).unwrap().file_count(), 0);
        fs::write(root.join(".env"), "private").unwrap();
        assert!(capture(&root).is_err());
        fs::remove_file(root.join(".env")).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn pull_checks_version_before_writing_and_never_overwrites() {
        let root = std::env::temp_dir().join(format!("orch-volume-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("data"), "payload").unwrap();
        let snapshot = orch_workspace::capture(&root).unwrap();
        let output = root.join("restore");
        let download = || Download {
            version: NonZeroU64::new(2).unwrap(),
            snapshot: snapshot.clone(),
        };
        assert!(extract(download(), "db", NonZeroU64::new(1), &output).is_err());
        assert!(!output.exists());
        let result = extract(download(), "db", None, &output).unwrap();
        assert_eq!(result["version"], 2);
        assert_eq!(result["bytes"], 7);
        assert!(result.get("snapshot").is_none());
        assert_eq!(fs::read(output.join("data")).unwrap(), b"payload");
        assert!(extract(download(), "db", NonZeroU64::new(2), &output).is_err());
        fs::remove_file(output.join("data")).unwrap();
        fs::remove_dir(output).unwrap();
        fs::remove_file(root.join("data")).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
