use anyhow::{Context, Result, ensure};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// The dedicated Prometheus listener.
    pub metrics_listen: SocketAddr,
    /// The local accounts (`REDFISH_LOCAL_ACCOUNTS_FILE`), for HTTP Basic
    /// and session logins.
    pub local_accounts_file: Option<PathBuf>,
    pub public_discovery: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let local_accounts_file =
            std::env::var_os("REDFISH_LOCAL_ACCOUNTS_FILE").map(PathBuf::from);
        ensure!(
            local_accounts_file.is_some(),
            "REDFISH_LOCAL_ACCOUNTS_FILE is required"
        );
        let listen: SocketAddr = std::env::var("REDFISH_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:8081".into())
            .parse()
            .context("REDFISH_LISTEN must be a socket address")?;
        let metrics_listen: SocketAddr = std::env::var("REDFISH_METRICS_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:9181".into())
            .parse()
            .context("REDFISH_METRICS_LISTEN must be a socket address")?;
        ensure!(
            listen.port() != metrics_listen.port(),
            "REDFISH_METRICS_LISTEN must use a different port from REDFISH_LISTEN"
        );
        Ok(Self {
            listen,
            metrics_listen,
            local_accounts_file,
            public_discovery: std::env::var("REDFISH_PUBLIC_DISCOVERY")
                .unwrap_or_else(|_| "false".into())
                .parse()
                .context("REDFISH_PUBLIC_DISCOVERY must be true or false")?,
        })
    }
}
