#[cfg(feature = "node-agent")]
pub mod address;
pub mod api;
pub mod context;
pub mod controller;
pub mod csi;
pub mod image;
pub mod image_import;
pub mod image_job;
pub mod meta;
#[cfg(feature = "node-agent")]
pub mod nic;
pub mod power;
pub mod provision;
pub mod resources;
pub mod settings;
pub mod status;
pub mod storage_owner;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid VM configuration: {0}")]
    Invalid(String),
    #[error("resource ownership conflict: {0}")]
    Ownership(String),
    #[error(transparent)]
    Kubernetes(#[from] kube::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Storage(#[from] provision::StorageError),
}
pub type Result<T> = std::result::Result<T, Error>;
