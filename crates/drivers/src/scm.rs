use crate::{Outcome, Spec, err};
use std::ffi::{OsStr, OsString};
use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use windows_service::{
    Error,
    service::{
        Service, ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState,
        ServiceType,
    },
    service_manager::{ServiceManager, ServiceManagerAccess},
};

fn display(n: &str) -> String {
    format!("orch managed service {n}")
}

fn open(n: &str, access: ServiceAccess) -> Outcome<Option<Service>> {
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(err)?;
    match manager.open_service(
        n,
        access | ServiceAccess::QUERY_CONFIG | ServiceAccess::QUERY_STATUS,
    ) {
        Ok(service) => {
            if service.query_config().map_err(err)?.display_name != OsString::from(display(n)) {
                return Err(format!("refusing to manage unrelated service {n}"));
            }
            Ok(Some(service))
        }
        Err(Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(None),
        Err(e) => Err(err(e)),
    }
}

pub(super) fn running(n: &str) -> Outcome<bool> {
    let Some(svc) = open(n, ServiceAccess::QUERY_STATUS)? else {
        return Ok(false);
    };
    Ok(matches!(
        svc.query_status().map_err(err)?.current_state,
        ServiceState::Running | ServiceState::StartPending
    ))
}

pub(super) fn stop(n: &str) -> Outcome<()> {
    let Some(service) = open(n, ServiceAccess::STOP | ServiceAccess::DELETE)? else {
        return Ok(());
    };
    let state = service.query_status().map_err(err)?.current_state;
    if !matches!(state, ServiceState::Stopped | ServiceState::StopPending) {
        service.stop().map_err(err)?;
    }
    let begin = Instant::now();
    while service.query_status().map_err(err)?.current_state != ServiceState::Stopped {
        if begin.elapsed() > Duration::from_secs(30) {
            return Err(format!("service {n} did not stop"));
        }
        thread::sleep(Duration::from_millis(200));
    }
    service.delete().map_err(err)?;
    Ok(())
}

pub(super) fn start(n: &str, spec: &Spec) -> Outcome<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(err)?;
    let info = ServiceInfo {
        name: n.into(),
        display_name: display(n).into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::OnDemand,
        error_control: ServiceErrorControl::Normal,
        executable_path: PathBuf::from(&spec.command[0]),
        launch_arguments: spec.command[1..].iter().map(OsString::from).collect(),
        dependencies: vec![],
        account_name: Some(r"NT AUTHORITY\LocalService".into()),
        account_password: None,
    };
    stop(n)?;
    let service = manager
        .create_service(&info, ServiceAccess::START | ServiceAccess::DELETE)
        .map_err(err)?;
    let args: &[&OsStr] = &[];
    if let Err(e) = service.start(args) {
        let _ = service.delete();
        return Err(format!("start Windows service {n}: {e}"));
    }
    Ok(())
}
