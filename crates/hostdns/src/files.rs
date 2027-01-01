//! Apply file-backed resolver policies with conflict checks and restart rollback.
use super::Action;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

fn read_config(path: &Path) -> Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(md) => ensure!(
            md.is_file() && md.len() <= 65536,
            "refusing to use {}",
            path.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    Ok(Some(
        fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
    ))
}

fn write_new(path: &Path, desired: &str) -> Result<()> {
    let dir = path.parent().context("missing resolver directory")?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "resolver directory may not be a symlink"
    );
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(desired.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("install {}", path.display()))?;
    Ok(())
}

pub(super) fn update_file(
    path: &Path,
    desired: &str,
    action: Action,
    restart: impl Fn() -> Result<()>,
) -> Result<&'static str> {
    let state = match read_config(path)? {
        None => "missing",
        Some(data) if data == desired => "installed",
        Some(_) => "conflict",
    };
    match (action, state) {
        (Action::Plan | Action::Status, _) => return Ok(state),
        (_, "conflict") => bail!(
            "{} does not match this orch configuration, leaving it untouched",
            path.display()
        ),
        (Action::Install, "missing") => write_new(path, desired)?,
        (Action::Uninstall, "installed") => fs::remove_file(path)?,
        _ => return Ok(state),
    }
    if let Err(error) = restart() {
        if action == Action::Install {
            ensure!(
                read_config(path)?.as_deref() == Some(desired),
                "{error}: resolver configuration changed during rollback"
            );
            fs::remove_file(path)?;
        } else {
            write_new(path, desired)?;
        }
        if let Err(retry) = restart() {
            bail!(
                "resolver settings restored after {error}, service restart still failed: {retry}"
            );
        }
        return Err(error.context("resolver restart failed, restored previous settings"));
    }
    Ok(if action == Action::Install {
        "installed"
    } else {
        "missing"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn idempotent_and_preserves_other_settings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("dropin/orch.conf");
        let calls = Cell::new(0);
        let apply = |action| {
            update_file(&path, "expected", action, || {
                calls.set(calls.get() + 1);
                Ok(())
            })
        };
        assert_eq!(apply(Action::Status)?, "missing");
        assert!(!path.parent().unwrap().exists());
        for _ in 0..2 {
            assert_eq!(apply(Action::Install)?, "installed");
        }
        assert_eq!(apply(Action::Status)?, "installed");
        for _ in 0..2 {
            assert_eq!(apply(Action::Uninstall)?, "missing");
        }
        assert_eq!(calls.get(), 2);
        fs::write(&path, "admin managed")?;
        assert_eq!(apply(Action::Status)?, "conflict");
        assert!(apply(Action::Install).is_err());
        assert!(apply(Action::Uninstall).is_err());
        assert_eq!(fs::read_to_string(path)?, "admin managed");
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn failed_restart_restores_previous_configuration() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("orch.conf");
        for action in [Action::Install, Action::Uninstall] {
            if action == Action::Uninstall {
                fs::write(&path, "expected")?;
            }
            let before = read_config(&path)?;
            let first = Cell::new(true);
            let result = update_file(&path, "expected", action, || {
                ensure!(!first.replace(false), "simulated restart failure");
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(read_config(&path)?, before);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolver_symlink_is_never_followed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        let path = root.path().join("resolver");
        fs::write(&target, "expected")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(update_file(&path, "expected", Action::Uninstall, || Ok(())).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(target)?, "expected");
        Ok(())
    }
}
