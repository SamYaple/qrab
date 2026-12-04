//! Disk backends of `spec.disks`.
//!
//! The default backend is [`crate::csi`]: one VM-owned block PVC per disk.
//! Another backend is a cargo feature that adds a [`DiskBackend`] variant:
//! its selection in [`backend_from_env`], its provisioning in the controller,
//! its fence after an unclean loss and its cleanup on deletion (the storage
//! guard). Every recorded disk names the backend that provisioned it
//! (`DiskStatus.backend`), and disks never move between backends.
use crate::api::DiskStatus;
use std::collections::BTreeMap;

/// Where `spec.disks` are provisioned: one backend per operator.
#[derive(Clone)]
pub enum DiskBackend {
    /// Default: one VM-owned `volumeMode: Block` PVC per disk.
    Csi(crate::csi::CsiSettings),
}

impl DiskBackend {
    /// The `DiskStatus.backend` value of disks this backend provisions.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Csi(_) => crate::csi::BACKEND,
        }
    }

    /// The backend from the operator's environment ([`backend_from_env`]),
    /// with the client of a backend that needs one.
    pub async fn from_env(var: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        match backend_from_env(&var).map_err(anyhow::Error::msg)? {
            Some(csi) => {
                tracing::info!(storage_class=?csi.storage_class, access_mode=csi.access_mode.as_str(), "disk backend: CSI block PVCs");
                Ok(Self::Csi(csi))
            }
            None => unreachable!("only CSI is built in"),
        }
    }
}

/// The `QRAB_DISK_BACKEND` values this operator was built with.
pub const BACKENDS: &[&str] = &[
    // Built in, and the default.
    crate::csi::BACKEND,
];

/// Which backend provisioned a recorded disk. Statuses that predate the
/// field name no backend.
pub fn recorded_backend(status: &DiskStatus) -> &str {
    status.backend.as_deref().unwrap_or(UNRECORDED)
}

/// No built-in backend records a disk without its name.
const UNRECORDED: &str = "unrecorded";

/// The operator's disk backend from its environment: `QRAB_DISK_BACKEND`
/// (one of [`BACKENDS`], default `csi`). CSI reads `QRAB_DISK_STORAGE_CLASS`
/// (empty: the cluster default class) and `QRAB_DISK_ACCESS_MODE` (default
/// `ReadWriteOnce`). `Ok(None)` selects another backend, whose client
/// [`DiskBackend::from_env`] builds.
///
/// ```
/// use qrab_operator::{csi::{AccessMode, CsiSettings}, provision::backend_from_env};
/// fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
///     move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
/// }
/// assert_eq!(backend_from_env(env(&[])), Ok(Some(CsiSettings::default())));
/// assert_eq!(
///     backend_from_env(env(&[
///         ("QRAB_DISK_BACKEND", "csi"),
///         ("QRAB_DISK_STORAGE_CLASS", "fast-block"),
///         ("QRAB_DISK_ACCESS_MODE", "ReadWriteMany"),
///     ])),
///     Ok(Some(CsiSettings {
///         storage_class: Some("fast-block".into()),
///         access_mode: AccessMode::ReadWriteMany,
///     }))
/// );
/// // An empty class is the cluster default class.
/// assert_eq!(
///     backend_from_env(env(&[("QRAB_DISK_STORAGE_CLASS", "")])),
///     Ok(Some(CsiSettings::default()))
/// );
/// for bad in [
///     &[("QRAB_DISK_BACKEND", "unknown")][..],
///     &[("QRAB_DISK_ACCESS_MODE", "rwx")],
///     &[("QRAB_DISK_STORAGE_CLASS", "Not_A_Class")],
/// ] {
///     assert!(backend_from_env(env(bad)).is_err(), "{bad:?}");
/// }
/// ```
pub fn backend_from_env(
    var: impl Fn(&str) -> Option<String>,
) -> std::result::Result<Option<crate::csi::CsiSettings>, String> {
    match var("QRAB_DISK_BACKEND")
        .filter(|b| !b.is_empty())
        .as_deref()
    {
        Some(crate::csi::BACKEND) | None => {}
        Some(other) => {
            return Err(format!(
                "QRAB_DISK_BACKEND must be {}, not {other:?}",
                BACKENDS.join(" or ")
            ));
        }
    }
    let storage_class = var("QRAB_DISK_STORAGE_CLASS").filter(|c| !c.is_empty());
    if let Some(class) = &storage_class
        && !crate::meta::dns_name(class)
    {
        return Err(format!(
            "QRAB_DISK_STORAGE_CLASS {class:?} is not a StorageClass name"
        ));
    }
    let access_mode = match var("QRAB_DISK_ACCESS_MODE").filter(|m| !m.is_empty()) {
        None => crate::csi::AccessMode::default(),
        Some(mode) => crate::csi::AccessMode::parse(&mode).ok_or_else(|| {
            format!("QRAB_DISK_ACCESS_MODE must be ReadWriteOnce, ReadWriteOncePod or ReadWriteMany, not {mode:?}")
        })?,
    };
    Ok(Some(crate::csi::CsiSettings {
        storage_class,
        access_mode,
    }))
}

/// Every `spec.disks` entry ready to attach, in spec order: the CSI block
/// claims, after the exports of another backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provisioned {
    pub block: Vec<crate::csi::BlockAttached>,
}

impl Provisioned {
    /// The CSI block claims of a VM.
    pub fn block(block: Vec<crate::csi::BlockAttached>) -> Self {
        Self {
            // The VM's CSI block claims.
            block,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ids().next().is_none()
    }

    /// Disk IDs in attachment order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        let mut ids = Vec::new();
        ids.extend(self.block.iter().map(|d| d.id.as_str()));
        ids.into_iter()
    }

    /// `{"<id>": bytes}` of every disk with a known capacity.
    pub fn capacities(&self) -> BTreeMap<String, u64> {
        let mut capacities = BTreeMap::new();
        capacities.extend(
            self.block
                .iter()
                .filter(|d| d.capacity_bytes > 0)
                .map(|d| (d.id.clone(), d.capacity_bytes)),
        );
        capacities
    }
}

/// The refusals and outages of a disk backend's external service.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// A typed refusal from the service.
    #[error("disk backend refused the request: {0}")]
    Refused(String),
    #[error("disk backend unavailable: {0}")]
    Unavailable(String),
}
impl StorageError {
    pub fn code(&self) -> &str {
        match self {
            Self::Refused(code) => code,
            Self::Unavailable(_) => "unavailable",
        }
    }
}
