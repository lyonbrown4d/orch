//! Construct a per-job MXC request from explicit filesystem and network grants.
use super::{command::command_line, directory, utf8};
use mxc_sdk::v1::{
    ContainerRequest, FilesystemPolicy, NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy,
    NetworkPolicy,
};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

// A dedicated Windows worker can opt into Win32k-dependent toolchains.
// No job field can change this choice. Clipboard and input injection stay off.
#[cfg(windows)]
fn windows_policy(setting: Option<&std::ffi::OsStr>) -> mxc_sdk::v1::UiPolicy {
    mxc_sdk::v1::UiPolicy {
        disable: setting != Some(std::ffi::OsStr::new("1")),
        ..Default::default()
    }
}

pub(super) fn request(
    root: &Path,
    home: &Path,
    argv: &[String],
    timeout: Duration,
    toolchains: Option<&std::ffi::OsStr>,
) -> Result<ContainerRequest, String> {
    let millis = u32::try_from(timeout.as_millis())
        .ok()
        .filter(|v| *v > 0 && *v < u32::MAX)
        .ok_or("timeout outside MXC limits")?;
    let mut search = Vec::<PathBuf>::new();
    let mut readonly_paths = Vec::new();
    // Never grant the worker's entire PATH, home directory or caches.
    if let Some(roots) = toolchains {
        for configured in env::split_paths(roots) {
            if !configured.is_absolute() {
                return Err("ORCH_TOOLCHAIN_ROOTS entries must be absolute".into());
            }
            let tool = directory(&configured)?;
            if [root, home]
                .iter()
                .any(|p| p.starts_with(&tool) || tool.starts_with(p))
            {
                return Err("toolchain overlaps writable job directory".into());
            }
            readonly_paths.push(utf8(&tool)?);
            search.push(tool.join("bin"));
            search.push(tool);
        }
    }
    let working_directory = utf8(root)?;
    let mut environment = super::offline::environment(home)?;
    let home = utf8(home)?;
    environment.extend(["HOME", "TMPDIR", "TEMP", "TMP"].map(|k| (k.to_string(), home.clone())));
    #[cfg(windows)]
    {
        let windows = env::var("SystemRoot").map_err(|_| "missing SystemRoot")?;
        // SystemRoot can be spelled C:\WINDOWS while the final path from
        // GetFinalPathNameByHandleW uses C:\Windows. Compare canonical paths.
        let system = directory(&Path::new(&windows).join("System32"))?;
        environment.push(("SystemRoot".into(), windows.clone()));
        environment.push(("WINDIR".into(), windows));
        environment.push(("ComSpec".into(), utf8(&system.join("cmd.exe"))?));
        environment.push(("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()));
        for key in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            environment.push((key.into(), home.clone()));
        }
        search.push(system);
    }
    #[cfg(unix)]
    search.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    let command = command_line(argv, &search, root)?;
    let path = env::join_paths(search).map_err(|e| format!("assemble toolchain path: {e}"))?;
    environment.push((
        "PATH".into(),
        path.into_string().map_err(|_| "non-Unicode PATH")?,
    ));
    Ok(ContainerRequest {
        working_directory: Some(working_directory.clone()),
        environment: Some(environment),
        inherit_default_environment: Some(false),
        #[cfg(windows)]
        ui: Some(windows_policy(
            env::var_os("ORCH_WINDOWS_ALLOW_WIN32K").as_deref(),
        )),
        timeout_ms: Some(millis),
        filesystem: Some(FilesystemPolicy {
            readwrite_paths: vec![working_directory, home],
            readonly_paths,
            ..Default::default()
        }),
        network: Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(NetworkAction::Deny),
            }),
            runtime_config: None,
        }),
        ..ContainerRequest::new(command)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn win32k_is_worker_opt_in_only() {
        assert!(windows_policy(None).disable);
        assert!(windows_policy(Some("0".as_ref())).disable);
        let enabled = windows_policy(Some("1".as_ref()));
        assert!(!enabled.disable);
        assert!(!enabled.allow_input_injection);
        assert!(matches!(
            enabled.clipboard,
            mxc_sdk::v1::ClipboardPolicy::None
        ));
    }

    #[test]
    fn request_is_offline_and_separates_home_and_toolchain() {
        let base = tempfile::tempdir().unwrap();
        let base = directory(base.path()).unwrap();
        let [root, home, tool] = ["work", "scratch", "tools"].map(|name| {
            let path = base.join(name);
            std::fs::create_dir(&path).unwrap();
            path
        });
        std::fs::write(tool.join("build.exe"), b"fixture only").unwrap();
        let args = ["build.exe".to_owned()];
        let make = |tools: &Path| {
            request(
                &root,
                &home,
                &args,
                Duration::from_secs(5),
                Some(tools.as_os_str()),
            )
        };
        assert!(make(&base).is_err());
        let req = make(&tool).unwrap();
        assert_eq!(req.inherit_default_environment, Some(false));
        assert_eq!(req.timeout_ms, Some(5_000));
        let fs = req.filesystem.unwrap();
        assert_eq!(
            fs.readwrite_paths,
            [utf8(&root).unwrap(), utf8(&home).unwrap()]
        );
        assert_eq!(fs.readonly_paths, [utf8(&tool).unwrap()]);
        let network = req.network.unwrap();
        assert_eq!(network.egress.unwrap().default, Some(NetworkAction::Deny));
        let ingress = network.ingress.unwrap();
        assert_eq!(ingress.default, Some(NetworkAction::Deny));
        assert_eq!(ingress.host_loopback, Some(NetworkAction::Deny));
    }
}
