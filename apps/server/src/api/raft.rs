//! Only authenticated administrators reach the membership routes.
use super::{Error, Result, Shared};
use crate::config::check_url;
use axum::{Json, extract::State};
use orch_consensus::{Admission, Status};
use serde::Deserialize;

pub(super) async fn route(s: &Shared, id: u64) -> Result<String> {
    if let Some(url) = s.cfg.controllers.get(&id) {
        return Ok(url.clone());
    }
    let url =
        s.kv.controller_url(id)
            .await?
            .ok_or_else(|| Error::from("missing leader route".to_owned()))?;
    check_url(&url).map_err(Error::bad)?;
    Ok(url)
}

pub(super) async fn status(State(s): State<Shared>) -> Result<Json<Status>> {
    Ok(Json(s.kv.status(true).await?))
}

pub(super) async fn add(State(s): State<Shared>, Json(v): Json<Admission>) -> Result<Json<Status>> {
    if let Some(url) = &v.api_url {
        check_url(url).map_err(Error::bad)?;
    }
    if let Some(address) = v.address
        && !s.cfg.allow_remote
        && !address.ip().is_loopback()
    {
        return Err(Error::bad("remote Raft peers require --allow-remote"));
    }
    let mut routes = s.cfg.controllers.clone();
    if let Some(url) = &s.cfg.public_url {
        routes.entry(s.kv.id()).or_insert_with(|| url.clone());
    }
    s.kv.admit(v, &routes).await?;
    status(State(s)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Voter {
    id: u64,
}

pub(super) async fn remove(State(s): State<Shared>, Json(v): Json<Voter>) -> Result<Json<Status>> {
    s.kv.remove_voter(v.id).await?;
    status(State(s)).await
}
