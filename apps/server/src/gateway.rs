//! Control-plane transport. The service ingress and Raft listeners are independent.
mod openapi;
mod tls;

use anyhow::{Result, bail};
use axum::Router;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder, graceful::GracefulShutdown},
    service::TowerToHyperService,
};
pub use openapi::docs;
use std::{env, time::Duration};
use tls::tls_config;
use tokio::{net::TcpListener, time::timeout};

async fn shutdown() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

pub async fn serve(listener: TcpListener, router: Router) -> Result<()> {
    let tls = tls_config(env::var_os("ORCH_TLS_CERT"), env::var_os("ORCH_TLS_KEY"))?;
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() && tls.is_none() {
        bail!("non-loopback API listeners require ORCH_TLS_CERT and ORCH_TLS_KEY");
    }
    tracing::info!(%address, tls=tls.is_some(), "API listening");
    let graceful = GracefulShutdown::new();
    let signals = shutdown();
    tokio::pin!(signals);
    loop {
        let accepted = tokio::select! {
            result = &mut signals => { result?; break; }
            result = listener.accept() => result,
        };
        let (stream, peer) = match accepted {
            Ok(connection) => connection,
            Err(error) => {
                tracing::warn!(%error, "API accept failed");
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        if graceful.count() >= 1024 {
            continue;
        }
        let watcher = graceful.watcher();
        let tls = tls.clone();
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let mut http = Builder::new(TokioExecutor::new());
            http.http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(15));
            let result = if let Some(tls) = tls {
                match timeout(Duration::from_secs(10), tls.accept(stream)).await {
                    Ok(Ok(session)) => {
                        watcher
                            .watch(http.serve_connection(TokioIo::new(session), service))
                            .await
                    }
                    Ok(Err(error)) => {
                        tracing::debug!(%peer, %error, "TLS handshake rejected");
                        return;
                    }
                    Err(_) => return,
                }
            } else {
                watcher
                    .watch(http.serve_connection(TokioIo::new(stream), service))
                    .await
            };
            if let Err(error) = result {
                tracing::debug!(%peer, %error, "API connection ended");
            }
        });
    }
    drop(listener);
    if timeout(Duration::from_secs(30), graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("API shutdown exceeded 30 seconds");
    }
    Ok(())
}
