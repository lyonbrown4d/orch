use crate::Config;
use reqwest::{Certificate, Client, Url, redirect::Policy};
use serde::{Serialize, de::DeserializeOwned};
use std::{net::IpAddr, time::Duration};

#[derive(Clone)]
pub(crate) struct Control {
    http: Client,
    base: String,
    token: String,
}

fn base_address(server: &str) -> Result<String, String> {
    let url = Url::parse(server).map_err(|e| format!("invalid worker server URL: {e}"))?;
    let host = url.host_str().ok_or("worker server URL needs a host")?;
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err("worker credentials require HTTPS outside loopback".into());
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("worker server URL must not contain credentials, query or fragment".into());
    }
    Ok(format!(
        "{}/api/v1/worker",
        url.as_str().trim_end_matches('/')
    ))
}

impl Control {
    pub fn new(config: &Config) -> Result<Self, String> {
        if config.token.trim().is_empty() {
            return Err("missing worker credential".into());
        }
        let base = base_address(&config.server)?;
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(4));
        if let Some(path) = std::env::var_os("ORCH_CA_FILE") {
            let pem = std::fs::read(path).map_err(|e| format!("reading ORCH_CA_FILE: {e}"))?;
            let roots = Certificate::from_pem_bundle(&pem)
                .map_err(|e| format!("invalid ORCH_CA_FILE: {e}"))?;
            if roots.is_empty() {
                return Err("no certificates in ORCH_CA_FILE".into());
            }
            for ca in roots {
                builder = builder.add_root_certificate(ca);
            }
        }
        let http = builder
            .build()
            .map_err(|e| format!("worker HTTP client: {e}"))?;
        Ok(Self {
            http,
            base,
            token: config.token.clone(),
        })
    }

    pub async fn post<T: Serialize, R: DeserializeOwned>(
        &self,
        op: &str,
        body: &T,
    ) -> Result<R, String> {
        self.exchange(op, body)
            .await?
            .ok_or_else(|| format!("worker {op}: stale attempt"))
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Only discard a report when the controller explicitly rejects its attempt.
    /// A 409 can also mean a concurrent state change and must then be retried.
    pub async fn exchange<T: Serialize, R: DeserializeOwned>(
        &self,
        op: &str,
        body: &T,
    ) -> Result<Option<R>, String> {
        let response = self
            .http
            .post(format!("{}/{op}", self.base))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(if op == "heartbeat" { 4 } else { 15 }))
            .json(body)
            .send()
            .await
            .map_err(|e| format!("worker {op}: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            if matches!(status.as_u16(), 404 | 409)
                && let Ok(body) = response.json::<serde_json::Value>().await
                && matches!(
                    (status.as_u16(), body["error"].as_str()),
                    (409, Some("invalid attempt")) | (404, Some("not found"))
                )
            {
                return Ok(None);
            }
            return Err(format!("worker {op}: {status}"));
        }
        response
            .json::<R>()
            .await
            .map(Some)
            .map_err(|e| format!("worker {op} response: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_cleartext_remote_and_embedded_secrets() {
        for bad in [
            "http://example.org",
            "http://localhost.example.org",
            "http://user:pw@localhost",
            "https://host/?token=x",
        ] {
            assert!(base_address(bad).is_err());
        }
        for good in [
            "http://127.0.0.1:17443",
            "http://[::1]/",
            "https://example.org/orch",
        ] {
            assert!(base_address(good).unwrap().ends_with("/api/v1/worker"));
        }
    }
}
