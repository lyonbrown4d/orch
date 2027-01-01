//! Shared subprocess deadlines and bounded diagnostic capture.
use crate::{Outcome, err};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 1024 * 1024;

pub(crate) fn tail(mut file: File) -> Outcome<String> {
    let len = file.metadata().map_err(err)?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(MAX_BYTES)))
        .map_err(err)?;
    let mut out = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut out).map_err(err)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

// Drain both streams to temporary files so large image pulls and logs cannot
// block on a full pipe. Only expose bounded output, never a dumped argv.
pub(crate) fn output(cmd: &mut Command) -> Outcome<(String, String)> {
    output_until(cmd, Instant::now() + Duration::from_secs(180))
}

pub(crate) fn output_until(cmd: &mut Command, deadline: Instant) -> Outcome<(String, String)> {
    let title = cmd.get_program().to_string_lossy().into_owned();
    let stdout = tempfile::tempfile().map_err(err)?;
    let stderr = tempfile::tempfile().map_err(err)?;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(err)?)
        .stderr(stderr.try_clone().map_err(err)?)
        .spawn()
        .map_err(|e| format!("launch {title}: {e}"))?;
    let status = wait_until(child, deadline, &title)?;
    let error = tail(stderr)?;
    if !status.success() {
        return Err(format!("{title} {status}: {}", error.trim()));
    }
    Ok((tail(stdout)?, error))
}

pub(crate) fn wait_until(
    mut child: std::process::Child,
    deadline: Instant,
    title: &str,
) -> Outcome<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{title} timed out"));
        }
        thread::sleep(
            Duration::from_millis(30).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

pub(crate) fn run(cmd: &mut Command) -> Outcome<String> {
    Ok(output(cmd)?.0.trim().to_owned())
}
