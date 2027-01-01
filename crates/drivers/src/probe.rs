use crate::{Driver, Outcome, Spec, command::wait_until, container, err, name, native, policy};
use std::net::{SocketAddr, TcpStream};
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) fn validate(s: &Spec) -> Outcome<()> {
    let path = &s.health_path;
    if !path.is_empty()
        && (!path.starts_with('/')
            || path.len() > 4096
            || path.contains(['#', '\\'])
            || !path.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err("health_path must be a URL-encoded HTTP path beginning with /".into());
    }
    if let Some(exe) = s.health_exec.first() {
        if !path.is_empty()
            || exe.trim().is_empty()
            || s.health_exec.iter().any(|a| a.contains('\0'))
        {
            return Err("invalid health_exec or conflicting health_path".into());
        }
        if !matches!(
            s.runtime.as_str(),
            "process" | "docker" | "podman" | "containerd"
        ) {
            return Err(format!("{} does not support exec probes", s.runtime));
        }
    }
    Ok(())
}

fn remaining(deadline: Instant) -> Outcome<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "probe timed out".into())
}

impl Driver {
    /// Perform one readiness attempt on the worker's blocking pool.
    pub fn probe(
        &self,
        id: &str,
        spec: &Spec,
        address: &str,
        port: u16,
        timeout: Duration,
    ) -> Outcome<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("probe timeout overflow")?;
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        validate(spec)?;
        if let Some(exe) = spec.health_exec.first() {
            if port != 0 {
                return Err("exec probe cannot specify health_port".into());
            }
            remaining(deadline)?;
            let mut cmd = if spec.runtime == "process" {
                let mut cmd = Command::new(exe);
                cmd.args(&spec.health_exec[1..]);
                native::configure(&mut cmd, spec);
                cmd
            } else {
                container::probe_command(&n, spec, deadline)?
            };
            remaining(deadline)?;
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("launch exec probe: {e}"))?;
            let status = wait_until(child, deadline, "exec probe")?;
            if !status.success() {
                return Err(format!("exec probe failed: {status}"));
            }
            return Ok(());
        }
        if port == 0 {
            if spec.health_path.is_empty() {
                return Ok(());
            }
            return Err("HTTP probe requires health_port".into());
        }
        let target = SocketAddr::new(address.parse().map_err(err)?, port);
        if spec.health_path.is_empty() {
            TcpStream::connect_timeout(&target, remaining(deadline)?).map_err(err)?;
            return Ok(());
        }
        // Never use a host proxy or follow a redirect to an unrelated service.
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(err)?;
        let status = client
            .get(format!("http://{target}{}", spec.health_path))
            .timeout(remaining(deadline)?)
            .send()
            .map_err(|e| err(e.without_url()))?
            .status();
        if status.is_success() || status.is_redirection() {
            Ok(())
        } else {
            Err(format!("HTTP probe returned {status}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Driver, Duration, Spec};
    use std::thread;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    fn process() -> Spec {
        Spec {
            runtime: "process".into(),
            command: vec!["server".into()],
            ..Spec::default()
        }
    }

    #[test]
    fn invalid_or_conflicting_probes() {
        let mut s = process();
        for path in [
            "ready",
            "/ready HTTP/1.0\r\n",
            "/x#foo",
            "http://example.com/",
        ] {
            s.health_path = path.into();
            assert!(s.validate().is_err());
        }
        s.health_path = "/ready".into();
        s.health_exec = vec!["ok".into()];
        assert!(s.validate().is_err());
        s.health_path.clear();
        assert!(s.validate().is_ok());
        s.health_exec = vec!["".into()];
        assert!(s.validate().is_err());
    }

    #[test]
    fn http_checks_status_and_does_not_follow_redirects() {
        let mut s = process();
        s.health_path = "/ready?ping=1".into();
        for code in [204, 302, 503] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut request = BufReader::new(&conn);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(line, "GET /ready?ping=1 HTTP/1.1\r\n");
                while !line.is_empty() && line != "\r\n" {
                    line.clear();
                    request.read_line(&mut line).unwrap();
                }
                write!(conn,"HTTP/1.1 {code} Test\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            });
            let result =
                Driver::new(".").probe("test", &s, "127.0.0.1", port, Duration::from_secs(2));
            assert_eq!(result.is_ok(), code < 400, "{result:?}");
            server.join().unwrap();
        }
    }

    #[test]
    fn exec_obeys_deadline() {
        let mut s = process();
        s.health_exec = vec![
            std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "--list".into(),
        ];
        let driver = Driver::new(".");
        assert!(driver.probe("test", &s, "", 0, Duration::ZERO).is_err());
        driver
            .probe("test", &s, "", 0, Duration::from_secs(5))
            .unwrap();
        s.health_exec[1] = "--invalid-argument".into();
        assert!(
            driver
                .probe("test", &s, "", 0, Duration::from_secs(5))
                .is_err()
        );
        s.health_exec.truncate(1);
        s.health_exec
            .extend(["--ignored", "--exact", "native::tests::process_fixture"].map(String::from));
        assert!(
            driver
                .probe("test", &s, "", 0, Duration::from_millis(100))
                .unwrap_err()
                .contains("timed out")
        );
    }
}
