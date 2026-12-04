//! qrab-node-agent: the per-node agent of qrab's guest NICs. Each guest NIC
//! has an anchor Pod: a Pod the operator runs on its VM Pod's node, whose
//! Pod IP becomes the guest's address and whose network namespace holds the
//! NIC's tap. For every anchor on its node annotated
//! `qrab.dev/nic-datapath: tap`, the agent enters the anchor's network
//! namespace, creates a persistent multiqueue tap there, moves the guest's
//! address (a /32) from `eth0` to the tap, and serves the guest's gateway,
//! 169.254.1.1: DHCP, and DNS forwarded to the anchor's own resolver. It
//! holds no tap file descriptors itself: the owning VM's manager asks over
//! [`wire`] for a NIC's queues and receives fresh tap and vhost-net
//! descriptors, so restarting the agent never disturbs a running guest. The
//! same socket hands a KVM VM's manager a `/dev/kvm` descriptor
//! ([`wire::Op::Kvm`]): VM Pods get no KVM device node.
//!
//! docs/networking.md describes the datapath ("Tap datapath").
#[cfg(feature = "agent")]
pub mod anchor;
#[cfg(feature = "agent")]
pub mod authz;
pub mod cgroup;
pub mod dhcp;
pub mod identity;
#[cfg(feature = "agent")]
pub mod plan;
#[cfg(feature = "agent")]
pub mod process;
#[cfg(feature = "agent")]
pub mod sys;
pub mod wire;

/// Anchor annotation the agent requires, set to [`DATAPATH_TAP`]: it plumbs
/// only anchors that carry it.
pub const DATAPATH_ANNOTATION: &str = "qrab.dev/nic-datapath";
pub const DATAPATH_TAP: &str = "tap";
/// The anchor Pod's container: the agent enters the network namespace of
/// its running process.
pub const ANCHOR_CONTAINER: &str = "anchor";
/// Pod condition the agent sets on each anchor it serves; anchors list it as
/// a readiness gate so they become Ready only once plumbed.
pub const PLUMBED_CONDITION: &str = "qrab.dev/nic-plumbed";
/// Host directory holding the agent's socket. The operator mounts it into
/// VM Pods at the same path, read-only, through the `qrab-node-agent`
/// PersistentVolumeClaim of a hostPath PersistentVolume.
/// contrib/kubernetes/node-agent/base/socket-volume.yaml declares both.
pub const SOCKET_DIR: &str = "/run/qrab-node-agent";
pub const SOCKET_NAME: &str = "node-agent.sock";
/// The guest's on-link gateway and DNS server.
pub const GUEST_GATEWAY: std::net::Ipv4Addr = std::net::Ipv4Addr::new(169, 254, 1, 1);
