use std::time::Duration;

use crate::namespace::Namespace;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Method, Url,
    blocking::{Client, RequestBuilder},
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub struct Api {
    base: Url,
    client: Client,
    namespace: Namespace,
}

pub enum Role {
    Public,
    Compute,
    Admin,
}

fn endpoint(server: &str, allow_http: bool) -> Result<Url> {
    let mut url = Url::parse(server).context("invalid server URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.password().is_none()
            && url.username().is_empty()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTP(S) server URL without credentials, query or fragment"
    );
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.scheme() == "https" || local || allow_http,
        "remote access requires HTTPS. Use --allow-http only on a trusted test network"
    );
    let prefix = url.path().trim_end_matches('/');
    if !prefix.ends_with("/api/v1") {
        url.set_path(&format!("{prefix}/api/v1"));
    }
    Ok(url)
}

impl Api {
    pub fn new(server: &str, allow_http: bool, role: Role, namespace: Namespace) -> Result<Self> {
        let base = endpoint(server, allow_http)?;
        let mut headers = HeaderMap::new();
        if !matches!(role, Role::Public) {
            let credential =
                if matches!(role, Role::Admin) && std::env::var_os("ORCH_ADMIN_TOKEN").is_some() {
                    "ORCH_ADMIN_TOKEN"
                } else {
                    "ORCH_TOKEN"
                };
            let token = std::env::var(credential).with_context(|| format!("set {credential}"))?;
            ensure!(!token.trim().is_empty(), "{credential} must not be empty");
            let mut authorization =
                HeaderValue::from_str(&format!("Bearer {token}")).context("invalid token")?;
            authorization.set_sensitive(true);
            headers.insert(AUTHORIZATION, authorization);
        }
        let mut builder = Client::builder()
            .default_headers(headers)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120));
        if let Some(path) = std::env::var_os("ORCH_CA_FILE") {
            let pem = std::fs::read(&path).context("cannot read ORCH_CA_FILE")?;
            let roots = reqwest::Certificate::from_pem_bundle(&pem)
                .context("ORCH_CA_FILE must be a PEM certificate bundle")?;
            ensure!(!roots.is_empty(), "no CA certificates in ORCH_CA_FILE");
            for certificate in roots {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let client = builder.build()?;
        Ok(Self {
            base,
            client,
            namespace,
        })
    }

    pub fn request(&self, method: Method, segments: &[&str]) -> Result<RequestBuilder> {
        let mut url = self.base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid base URL"))?;
            path.pop_if_empty();
            for (index, segment) in segments.iter().enumerate() {
                ensure!(
                    !matches!(*segment, "" | "." | "..") && !segment.contains(['/', '\\']),
                    "invalid name or id"
                );
                // All app-specific endpoints put the app in the second segment,
                // including workload actions, revision history, waits and logs.
                if index == 1 && matches!(segments[0], "apps" | "workloads") {
                    path.push(&self.namespace.app_name(segment)?);
                } else {
                    path.push(segment);
                }
            }
        }
        Ok(self.client.request(method, url))
    }

    pub fn list(&self, resource: &str) -> Result<Value> {
        Ok(self.namespace.filter(resource, self.get(&[resource])?))
    }

    pub fn apply(&self, app: orch_manifest::App) -> Result<Value> {
        let app = self.namespace.qualify(app)?;
        send(self.request(Method::POST, &["apps"])?.json(&app))
    }

    pub fn get<T: DeserializeOwned>(&self, segments: &[&str]) -> Result<T> {
        send(self.request(Method::GET, segments)?)
    }
}

pub fn send<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let response = request.send().context("control plane request failed")?;
    let status = response.status();
    if !status.is_success() {
        let message = response
            .json::<Value>()
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "request rejected".to_owned());
        bail!("{status}: {message}");
    }
    response.json().context("malformed control plane response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_service_paths_are_qualified() {
        let api = Api {
            base: endpoint("http://localhost", false).unwrap(),
            client: Client::new(),
            namespace: Namespace::new(Some("ci".into())).unwrap(),
        };
        for (path, expected) in [
            ("apps/db", "apps/db.ci"),
            ("apps/db/logs", "apps/db.ci/logs"),
            ("apps/db/revisions", "apps/db.ci/revisions"),
            ("workloads/db/pg/restart", "workloads/db.ci/pg/restart"),
            ("jobs/db/logs", "jobs/db/logs"),
            ("health", "health"),
        ] {
            let req = api
                .request(Method::GET, &path.split('/').collect::<Vec<_>>())
                .unwrap()
                .build()
                .unwrap();
            assert_eq!(req.url().path(), format!("/api/v1/{expected}"));
        }
    }

    #[test]
    fn normalize_base_url() {
        for base in [
            "http://localhost",
            "http://localhost/api/v1",
            "http://localhost/api/v1/",
        ] {
            assert_eq!(
                endpoint(base, false).unwrap().path().trim_end_matches('/'),
                "/api/v1"
            );
        }
        assert_eq!(
            endpoint("https://example.com/orch", false).unwrap().path(),
            "/orch/api/v1"
        );
    }

    #[test]
    fn prevent_accidental_credential_exposure() {
        assert!(endpoint("http://example.com", false).is_err());
        assert!(endpoint("https://token@example.com", false).is_err());
        assert!(endpoint("file:///home", true).is_err());
        assert!(endpoint("http://[::1]", false).is_ok());
    }
}
