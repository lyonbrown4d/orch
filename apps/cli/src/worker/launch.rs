//! Launch only the matching distribution's server. Never pass secrets in argv.
use super::Join;
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn check_token() -> Result<()> {
    let token = env::var("ORCH_WORKER_TOKEN").context("set ORCH_WORKER_TOKEN")?;
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "ORCH_WORKER_TOKEN must be visible ASCII without whitespace"
    );
    for key in ["ORCH_ADMIN_TOKEN", "ORCH_TOKEN"] {
        ensure!(
            env::var(key).ok().as_ref() != Some(&token),
            "Worker credential must be distinct from client and admin tokens"
        );
    }
    Ok(())
}

fn default_dir(node: &str) -> Result<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("set --data-dir for worker storage")?;
    Ok(home.join(".orch").join("workers").join(node))
}

fn inherit(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    !name.starts_with("ORCH_")
        || matches!(
            name.as_str(),
            "ORCH_WORKER_TOKEN"
                | "ORCH_CA_FILE"
                | "ORCH_TOOLCHAIN_ROOTS"
                | "ORCH_WINDOWS_ALLOW_WIN32K"
                | "ORCH_OFFLINE_CACHE"
        )
}

pub(super) fn command(exe: &Path, args: Join, controller: &str) -> Result<Command> {
    let node = args
        .node
        .or_else(sysinfo::System::host_name)
        .context("cannot determine hostname, pass --node")?;
    ensure!(
        !matches!(node.as_str(), "" | "." | "..")
            && node.len() <= 128
            && node
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "invalid Worker ID, pass a unique --node"
    );
    let dir = match args.data_dir {
        Some(path) => path,
        None => default_dir(&node)?,
    };
    let mut cmd = Command::new(exe);
    // Do not inherit a global config file, controller override, administrative
    // credentials, or nested ORCH__AUTH__* aliases from the CLI session.
    for (key, _) in env::vars_os() {
        if !inherit(&key.to_string_lossy()) {
            cmd.env_remove(key);
        }
    }
    cmd.arg("--worker-only")
        .args(["--controller", controller, "--node", &node, "--data-dir"])
        .arg(dir);
    if let Some(n) = args.cpu {
        cmd.arg("--cpu").arg(n.to_string());
    }
    if let Some(n) = args.memory_mb {
        cmd.arg("--memory-mb").arg(n.to_string());
    }
    if let Some(n) = args.concurrency {
        cmd.arg("--concurrency").arg(n.to_string());
    }
    for label in args.toolchains {
        cmd.arg("--toolchain").arg(label);
    }
    Ok(cmd)
}

pub(super) fn run(args: Join, controller: &str) -> Result<i32> {
    let server =
        env::current_exe()?.with_file_name(format!("orch-server{}", env::consts::EXE_SUFFIX));
    ensure!(server.is_file(), "install orch-server alongside orch");
    let mut cmd = command(&server, args, controller)?;
    // Replace the launcher on Unix so service supervisors signal the actual Worker.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec()).context("exec adjacent orch-server")
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().context("launch adjacent orch-server")?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
#[test]
fn only_worker_configuration_crosses_the_orch_environment_boundary() {
    for key in [
        "ORCH_ADMIN_TOKEN",
        "ORCH_TOKEN",
        "ORCH_CONFIG",
        "ORCH__AUTH__WORKER_TOKEN",
        "orch_controller",
    ] {
        assert!(!inherit(key));
    }
    for key in [
        "ORCH_WORKER_TOKEN",
        "ORCH_CA_FILE",
        "ORCH_TOOLCHAIN_ROOTS",
        "PATH",
    ] {
        assert!(inherit(key));
    }
}
