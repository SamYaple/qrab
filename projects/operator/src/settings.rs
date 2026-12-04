//! The operator's settings, read once from its environment by `main`.
#[cfg(feature = "node-agent")]
use crate::address::Addressing;

#[derive(Clone)]
pub struct Settings {
    pub namespace: String,
    pub vm_image: String,
    #[cfg(feature = "node-agent")]
    /// Stable per-NIC addresses. Guest NICs need them: each NIC's anchor
    /// Pod takes its address from its one-address pool on any node.
    pub nic_addresses: Option<Addressing>,
}
