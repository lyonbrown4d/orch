//! Windows Name Resolution Policy Table integration.
use super::{Action, config::Config, utility::execute};
use anyhow::{Context, Result, bail};
use std::{path::PathBuf, process::Command};

// Values enter through the environment, never through PowerShell syntax.
const NRPT: &str = r#"
$ErrorActionPreference = 'Stop'
$zone = $env:ORCH_NRPT_ZONE
$server = $env:ORCH_NRPT_SERVER
$marker = 'Managed by orch'
$rules = @(Get-DnsClientNrptRule | Where-Object { $_.Namespace -contains $zone })
$state = 'missing'
if ($rules.Count -gt 0) {
    $rule = $rules[0]
    $state = 'conflict'
    if ($rules.Count -eq 1 -and $rule.Comment -eq $marker -and
        @($rule.Namespace).Count -eq 1 -and @($rule.NameServers).Count -eq 1 -and
        $rule.NameServers -contains $server) {
        $state = 'installed'
    }
}
if ($env:ORCH_NRPT_ACTION -ne 'status' -and $state -eq 'conflict') {
    throw 'Conflicting NRPT policy. No rules changed.'
}
if ($env:ORCH_NRPT_ACTION -eq 'install' -and $state -eq 'missing') {
    Add-DnsClientNrptRule -Namespace $zone -NameServers $server -Comment $marker | Out-Null
    $state = 'installed'
} elseif ($env:ORCH_NRPT_ACTION -eq 'uninstall' -and $state -eq 'installed') {
    Remove-DnsClientNrptRule -Name $rule.Name -Force | Out-Null
    $state = 'missing'
}
Write-Output $state
"#;

pub(super) fn apply(action: Action, cfg: &Config) -> Result<&'static str> {
    let system = std::env::var_os("SystemRoot").context("missing SystemRoot")?;
    let shell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let result = execute(
        Command::new(shell)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", NRPT])
            .env("ORCH_NRPT_ZONE", format!(".{}", cfg.zone))
            .env("ORCH_NRPT_SERVER", cfg.nameserver.to_string())
            .env(
                "ORCH_NRPT_ACTION",
                match action {
                    Action::Install => "install",
                    Action::Uninstall => "uninstall",
                    Action::Status => "status",
                    Action::Plan => bail!("plan must not call PowerShell"),
                },
            ),
    )?;
    match result.as_str() {
        "installed" => Ok("installed"),
        "missing" => Ok("missing"),
        "conflict" => Ok("conflict"),
        _ => bail!("unexpected response from Windows NRPT"),
    }
}
