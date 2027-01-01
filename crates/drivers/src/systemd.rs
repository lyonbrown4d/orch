//! Manage only transient units carrying our expected description.
use crate::{Outcome, Spec, command::run};
use std::{collections::BTreeMap, process::Command};

fn unit_state(n: &str) -> Outcome<String> {
    if !cfg!(target_os = "linux") {
        return Err("systemd requires Linux".into());
    }
    let state = run(Command::new("systemctl").args([
        "show",
        "-p",
        "ActiveState,Description,LoadState",
        &format!("{n}.service"),
    ]))?;
    let fields: BTreeMap<_, _> = state.lines().filter_map(|s| s.split_once('=')).collect();
    if fields.get("LoadState") == Some(&"not-found") {
        return Ok("inactive".into());
    }
    let description = format!("orch managed service {n}");
    if fields.get("Description").copied() != Some(description.as_str()) {
        return Err(format!("refusing to manage unrelated unit {n}"));
    }
    fields
        .get("ActiveState")
        .map(|s| s.to_string())
        .ok_or_else(|| "missing systemd unit state".to_owned())
}

pub(super) fn running(n: &str) -> Outcome<bool> {
    Ok(matches!(
        unit_state(n)?.as_str(),
        "active" | "activating" | "reloading"
    ))
}

pub(super) fn stop(n: &str) -> Outcome<()> {
    if unit_state(n)? != "inactive" {
        run(Command::new("systemctl").args(["stop", &format!("{n}.service")]))?;
    }
    Ok(())
}

pub(super) fn start(n: &str, s: &Spec) -> Outcome<()> {
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--collect",
        "--service-type=exec",
        "--expand-environment=no",
        &format!("--description=orch managed service {n}"),
        "--unit",
        &format!("{n}.service"),
    ]);
    if !s.cwd.is_empty() {
        cmd.arg(format!("--working-directory={}", s.cwd));
    }
    if s.cpu_millis > 0 {
        cmd.arg(format!(
            "--property=CPUQuota={}%",
            s.cpu_millis.div_ceil(10)
        ));
    }
    if s.memory_bytes > 0 {
        cmd.arg(format!("--property=MemoryMax={}", s.memory_bytes));
    }
    for (key, value) in &s.env {
        cmd.arg(format!("--setenv={key}={value}"));
    }
    run(cmd.arg("--").args(&s.command))?;
    Ok(())
}
