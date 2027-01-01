//! Bound the runtime and captured output of OS resolver commands.
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{Read, Seek, SeekFrom},
    process::{Command, Stdio},
    time::Duration,
};
use wait_timeout::ChildExt;

// Avoid deadlocking on full child pipes. All subprocesses are noninteractive.
pub(super) fn execute(cmd: &mut Command) -> Result<String> {
    let mut out = tempfile::tempfile()?;
    let mut err = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()
        .context("start OS resolver utility")?;
    let Some(status) = child.wait_timeout(Duration::from_secs(30))? else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("OS resolver utility timed out")
    };
    let stream = if status.success() { &mut out } else { &mut err };
    stream.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    stream.take(8192).read_to_end(&mut bytes)?;
    let output = String::from_utf8_lossy(&bytes).trim().to_owned();
    ensure!(
        status.success(),
        "OS resolver utility returned {status}: {output}"
    );
    Ok(output)
}
