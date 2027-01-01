//! Advisory DNS-SD discovery for workers. mDNS records never establish trust.
mod origin;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use mdns_sd::{RecvTimeoutError, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub use origin::{Controller, Trusted, explicit_controller};

const SERVICE: &str = "_orch-ctrl._tcp.local.";
const VERSION: &str = "1";

/// Keeps an advertisement alive until control-plane shutdown.
pub struct Advertisement {
    daemon: ServiceDaemon,
    name: String,
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.name);
        let _ = self.daemon.shutdown();
    }
}

fn record(controller: &Controller) -> Result<ServiceInfo> {
    // Only disclose the public origin. The synthetic SRV target lets mDNS
    // resolve the local service without claiming the operator's DNS name.
    let instance = format!("orch-{}", Uuid::new_v4().simple());
    let properties = [("v", VERSION), ("api", controller.origin.as_str())];
    Ok(ServiceInfo::new(
        SERVICE,
        &instance,
        &format!("{instance}.local."),
        "",
        controller.port,
        &properties[..],
    )?
    .enable_addr_auto())
}

pub fn advertise(https_origin: &str) -> Result<Advertisement> {
    let info = record(&Controller::parse(https_origin)?)?;
    let name = info.get_fullname().to_owned();
    let daemon = ServiceDaemon::new().context("start mDNS advertisement")?;
    if let Err(error) = daemon.register(info) {
        let _ = daemon.shutdown();
        return Err(error).context("register orch controller");
    }
    Ok(Advertisement { daemon, name })
}

/// Limit retained records even on a noisy link. A replacement record for the
/// same instance supersedes its old value, even if the new data is invalid.
#[derive(Default)]
struct Records(BTreeMap<String, Controller>);

impl Records {
    fn resolved(&mut self, name: &str, version: Option<&str>, origin: Option<&str>, port: u16) {
        self.0.remove(name);
        if self.0.len() < 256
            && version == Some(VERSION)
            && let Some(raw) = origin
            && let Ok(controller) = Controller::parse(raw)
            && controller.port == port
        {
            self.0.insert(name.into(), controller);
        }
    }

    fn finish(self) -> Vec<Controller> {
        self.0
            .into_values()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// Collect a bounded discovery snapshot. This operation sends no HTTP requests.
pub fn discover(timeout: Duration) -> Result<Vec<Controller>> {
    ensure!(
        !timeout.is_zero() && timeout <= Duration::from_secs(30),
        "discovery timeout must be within 30 seconds"
    );
    let daemon = ServiceDaemon::new().context("start local mDNS discovery")?;
    let result = browse(&daemon, timeout);
    let _ = daemon.stop_browse(SERVICE);
    let _ = daemon.shutdown();
    result
}

fn browse(daemon: &ServiceDaemon, timeout: Duration) -> Result<Vec<Controller>> {
    let receiver = daemon.browse(SERVICE).context("browse orch controllers")?;
    let deadline = Instant::now() + timeout;
    let mut records = Records::default();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) if info.get_primary_type() == SERVICE => {
                records.resolved(
                    info.get_fullname(),
                    info.get_property_val_str("v"),
                    info.get_property_val_str("api"),
                    info.get_port(),
                );
            }
            Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                records.0.remove(&name);
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => bail!("mDNS discovery stopped unexpectedly"),
        }
    }
    Ok(records.finish())
}
