//! The process's own HTTP plumbing: plain HTTP listeners on loopback only,
//! and the exec health probe.
use anyhow::{Context, Result, ensure};
use std::{net::SocketAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
