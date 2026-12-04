//! What every reconcile shares: the client, the settings and the backends.
use crate::{provision::DiskBackend, settings::Settings};
use kube::Client;

pub struct Context {
    pub client: Client,
    pub settings: Settings,
    /// Where `spec.disks` are provisioned.
    pub disks: DiskBackend,
}
