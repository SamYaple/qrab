//! The process's own HTTP plumbing: plain HTTP listeners on loopback only,
//! the bounds every listener serves its connections within, and the exec
//! health probe.
use anyhow::{Context, Result, ensure};
use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, watch};

/// The connections a listener serves at once.
pub const CONNECTIONS: usize = 64;
/// How long a request's headers may take to arrive: as long as its body may
/// take after them.
pub const HEADER_READ_TIMEOUT: Duration = crate::BODY_READ_TIMEOUT;

/// The bounds of one listener's connections.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The connections served at once. Further connections wait in the
    /// listen queue, not yet accepted, until one of these closes.
    pub connections: usize,
    /// How long a request's headers may take: from when the connection
    /// opens, or the previous response ends, to their last byte. A
    /// connection that takes longer, or stays idle that long between
    /// requests, is closed.
    pub header_read_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: CONNECTIONS,
            header_read_timeout: HEADER_READ_TIMEOUT,
        }
    }
}

/// Serve `app` over HTTP/1.1 on `listener`, within `limits`, until
/// `shutdown` completes; then accept no more connections, close the idle
/// ones, and return once the others have finished their responses.
pub async fn serve<L: axum::serve::Listener>(
    mut listener: L,
    app: axum::Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    let slots = Arc::new(Semaphore::new(limits.connections));
    let (stop, stopping) = watch::channel(false);
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        // A connection is accepted only once it has a slot.
        let next = async {
            let slot = slots.clone().acquire_owned().await;
            let slot = slot.expect("the slots are never closed");
            (slot, listener.accept().await)
        };
        let (slot, (io, _)) = tokio::select! {
            () = &mut shutdown => break,
            accepted = next => accepted,
        };
        let connection = http.serve_connection(
            hyper_util::rt::TokioIo::new(io),
            hyper_util::service::TowerToHyperService::new(app.clone()),
        );
        let mut stopping = stopping.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let mut connection = std::pin::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = stopping.wait_for(|stop| *stop) => connection.as_mut().graceful_shutdown(),
            }
            let _ = connection.await;
        });
    }
    drop(listener);
    stop.send_replace(true);
    // Each connection holds its slot until it ends.
    let all = u32::try_from(limits.connections).unwrap_or(u32::MAX);
    let _ = slots.acquire_many(all).await;
}

/// Plain HTTP listeners bind a literal loopback address.
///
/// ```
/// use qrab_redfish::local::require_loopback;
/// assert!(require_loopback("127.0.0.1:8081".parse().unwrap()).is_ok());
/// assert!(require_loopback("[::1]:8081".parse().unwrap()).is_ok());
/// assert!(require_loopback("0.0.0.0:8081".parse().unwrap()).is_err());
/// ```
pub fn require_loopback(address: SocketAddr) -> Result<()> {
    ensure!(
        address.ip().is_loopback(),
        "plain HTTP must bind a literal loopback address, not {address}"
    );
    Ok(())
}

/// The exec probe: `GET path` (`/healthz` or `/readyz`) on the local
/// listener at `address` must answer 200. One 2-second deadline covers the
/// connection, the request and the status line.
pub async fn probe(address: SocketAddr, path: &str) -> Result<()> {
    require_loopback(address)?;
    ensure!(
        matches!(path, "/healthz" | "/readyz"),
        "invalid local health probe path"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        let mut status = [0; 13];
        stream.read_exact(&mut status).await?;
        ensure!(
            &status == b"HTTP/1.1 200 ",
            "the local service is not ready"
        );
        Ok(())
    })
    .await
    .context("the local service did not answer in time")?
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve(status: axum::http::StatusCode) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route(
                "/healthz",
                axum::routing::get(move || async move { status }),
            )
            .route("/readyz", axum::routing::get(move || async move { status }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address
    }

    #[tokio::test]
    async fn the_probe_needs_a_local_200_on_a_fixed_path() {
        let ok = serve(axum::http::StatusCode::OK).await;
        probe(ok, "/healthz").await.unwrap();
        probe(ok, "/readyz").await.unwrap();
        assert!(probe(ok, "/metrics").await.is_err());
        let down = serve(axum::http::StatusCode::SERVICE_UNAVAILABLE).await;
        assert!(probe(down, "/readyz").await.is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);
        assert!(probe(closed, "/healthz").await.is_err());
        assert!(
            probe("192.0.2.1:8081".parse().unwrap(), "/healthz")
                .await
                .is_err()
        );
    }
}
