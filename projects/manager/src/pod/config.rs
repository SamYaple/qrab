use super::{BlockDisk, IscsiDisk, Seed};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
};

/// Debian's QEMU, which the manager image installs.
fn binary() -> PathBuf {
    "/usr/bin/qemu-system-x86_64".into()
}
fn name() -> String {
    "vm".into()
}
fn memory() -> u64 {
    256
}
#[cfg(feature = "node-agent")]
fn node_agent_socket() -> PathBuf {
    std::path::Path::new(qrab_node_agent::SOCKET_DIR).join(qrab_node_agent::SOCKET_NAME)
}

fn cpus() -> u32 {
    1
}
fn runtime() -> PathBuf {
    "/run/qrab".into()
}
fn startup() -> u64 {
    30
}
fn grace() -> u64 {
    5
}
fn persistent_state() -> PathBuf {
    "/var/lib/qrab".into()
}
fn uefi_code() -> PathBuf {
    "/opt/qrab/firmware/OVMF_CODE_4M.fd".into()
}
fn uefi_vars() -> PathBuf {
    "/opt/qrab/firmware/OVMF_VARS_4M.fd".into()
}
fn uefi_boot_disk() -> PathBuf {
    "/opt/qrab/demo/boot.img".into()
}
fn enabled() -> bool {
    true
}
fn swtpm_binary() -> PathBuf {
    "/usr/bin/swtpm".into()
}
fn limits_dir() -> PathBuf {
    "/run/qrab-size".into()
}
fn cgroup_dir() -> PathBuf {
    "/sys/fs/cgroup".into()
}

/// virtio-mem plugs whole blocks; QEMU's x86 default and minimum is 2 MiB.
pub const HOTPLUG_BLOCK_MIB: u64 = 2;

/// Boot-time headroom for in-place growth. QEMU starts with `cpus` and
/// `memory_mib`; the supervisor grows the guest toward the container limits
/// that files in `limits_dir` name, never past what its cgroup already
/// permits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Hotplug {
    pub max_cpus: u32,
    pub max_memory_mib: u64,
    /// The directory of this container's limit files, `cpu_limit_millis` and
    /// `memory_limit_mib`, each holding one number.
    #[serde(default = "limits_dir")]
    pub limits_dir: PathBuf,
    #[serde(default = "cgroup_dir")]
    pub cgroup_dir: PathBuf,
    /// The container limit is the guest size plus these fixed overheads.
    pub cpu_overhead_millis: u64,
    pub memory_overhead_mib: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Accelerator {
    #[default]
    Tcg,
    Kvm,
}

#[cfg(feature = "node-agent")]
/// Where a KVM VM's `/dev/kvm` descriptor comes from.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum KvmSource {
    /// QEMU opens [`KVM_DEVICE`] itself, which the manager checks it can
    /// (standalone, e.g. podman `--device /dev/kvm`).
    #[default]
    Device,
    /// qrab-node-agent sends one before each QEMU start (Kubernetes VM Pods,
    /// which have no KVM device node); see [`Config::kvm_fd`]. QEMU's kvm
    /// accelerator must take the `device` property, as Debian 13's QEMU 10.0
    /// does.
    NodeAgent,
}

#[cfg(feature = "node-agent")]
impl KvmSource {
    fn is_device(&self) -> bool {
        *self == Self::Device
    }
}

/// The KVM device node that [`Accelerator::Kvm`] uses.
pub const KVM_DEVICE: &str = "/dev/kvm";

#[cfg(feature = "node-agent")]
/// The QEMU fd set (`-add-fd set=…`) holding a node-agent KVM descriptor;
/// the accelerator opens it as `device=/dev/fdset/<set>`.
pub const KVM_FDSET: u32 = 1;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DiskFormat {
    #[default]
    Raw,
    Qcow2,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub path: PathBuf,
    #[serde(default)]
    pub format: DiskFormat,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uefi {
    /// Explicit secure-capable firmware contract; enables SMM-protected pflash.
    /// This is not the requested SecureBootEnable setting or proof of enrollment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secure_boot_capable: bool,
    #[serde(default = "uefi_code")]
    pub code: PathBuf,
    #[serde(default = "uefi_vars")]
    pub vars_template: PathBuf,
    #[serde(default = "uefi_boot_disk")]
    pub boot_disk: PathBuf,
}

#[cfg(feature = "node-agent")]
/// Most guest NICs one VM may attach.
pub const NIC_LIMIT: usize = 8;

#[cfg(feature = "node-agent")]
/// A guest NIC: a multiqueue tap with vhost-net in the NIC's anchor Pod,
/// whose descriptors qrab-node-agent hands over before each QEMU start.
/// Guest traffic never enters this VM's own network namespace.
/// docs/networking.md describes the datapath ("Tap datapath").
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Nic {
    /// DNS label; QEMU ids are `nic-<id>`. It is also the NIC name
    /// qrab-node-agent knows the anchor by.
    pub id: String,
    /// Unicast, locally administered guest MAC, e.g. `02:00:00:00:00:01`.
    pub mac: String,
    /// Root port `nicport<slot>` the device sits on (with
    /// [`Config::nic_slots`]). The operator leaves it out and the manager
    /// assigns slots ([`Config::slotted_nics`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u8>,
}

#[cfg(feature = "node-agent")]
impl Nic {
    /// The QEMU netdev and device id.
    pub fn qemu_id(&self) -> String {
        format!("nic-{}", self.id)
    }

    /// QEMU id of root port `slot`.
    pub fn port(slot: u8) -> String {
        format!("nicport{slot}")
    }
}

#[cfg(feature = "node-agent")]
/// Chassis number of `nicport0`; each further port adds one.
pub const NIC_CHASSIS: u32 = 16;

#[cfg(feature = "node-agent")]
fn is_zero(value: &u8) -> bool {
    *value == 0
}

#[cfg(feature = "node-agent")]
/// First descriptor number QEMU inherits for tap NICs; see
/// [`Config::tap_fds`].
pub const FIRST_TAP_FD: i32 = 3;

#[cfg(feature = "node-agent")]
/// Descriptor numbers one tap NIC's queues occupy in QEMU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapFds {
    pub nic: String,
    pub taps: Vec<i32>,
    pub vhosts: Vec<i32>,
}

#[cfg(feature = "node-agent")]
fn dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

#[cfg(feature = "node-agent")]
/// Parses `xx:xx:xx:xx:xx:xx` and requires a unicast, locally administered
/// address, so a guest MAC never collides with a vendor-assigned one.
pub fn parse_guest_mac(value: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = value.split(':');
    for byte in &mut mac {
        let part = parts.next()?;
        if part.len() != 2 {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    (parts.next().is_none() && mac[0] & 0b01 == 0 && mac[0] & 0b10 != 0).then_some(mac)
}

#[cfg(feature = "node-agent")]
fn validate_nics(nics: &[Nic], slots: u8) -> Result<()> {
    if nics.len() > NIC_LIMIT {
        return Err(Error::Config(format!(
            "at most {NIC_LIMIT} guest NICs are supported"
        )));
    }
    if usize::from(slots) > NIC_LIMIT {
        return Err(Error::Config(format!("nic_slots is at most {NIC_LIMIT}")));
    }
    if slots > 0 {
        if nics.len() > usize::from(slots) {
            return Err(Error::Config(format!(
                "{} guest NICs need more than the {slots} NIC root ports",
                nics.len()
            )));
        }
        let mut taken = std::collections::BTreeSet::new();
        for slot in nics.iter().filter_map(|n| n.slot) {
            if slot >= slots || !taken.insert(slot) {
                return Err(Error::Config(
                    "NIC slots must be unique and below nic_slots".into(),
                ));
            }
        }
    } else if nics.iter().any(|n| n.slot.is_some()) {
        return Err(Error::Config("NIC slots need nic_slots".into()));
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut macs = std::collections::BTreeSet::new();
    for nic in nics {
        if !dns_label(&nic.id) || !ids.insert(nic.id.as_str()) {
            return Err(Error::Config("NIC ids must be unique DNS labels".into()));
        }
        if !parse_guest_mac(&nic.mac).is_some_and(|mac| macs.insert(mac)) {
            return Err(Error::Config(format!(
                "NIC {} needs a unique unicast, locally administered MAC",
                nic.id
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tpm {
    #[serde(default = "swtpm_binary")]
    pub swtpm_binary: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Declares that whoever runs the manager starts it again after a clean
    /// exit, so a fresh VM instance follows. The manager only reports it, in
    /// [`ConfigView`](super::ConfigView).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart_on_exit: bool,
    #[serde(default = "name")]
    pub name: String,
    #[serde(default = "binary")]
    pub qemu_binary: PathBuf,
    #[serde(default = "memory")]
    pub memory_mib: u64,
    #[serde(default = "cpus")]
    pub cpus: u32,
    #[serde(default)]
    pub accelerator: Accelerator,
    #[cfg(feature = "node-agent")]
    /// Where a KVM VM's `/dev/kvm` descriptor comes from; ignored for TCG.
    #[serde(default, skip_serializing_if = "KvmSource::is_device")]
    pub kvm_source: KvmSource,
    #[serde(default)]
    pub kernel: Option<PathBuf>,
    #[serde(default)]
    pub initrd: Option<PathBuf>,
    #[serde(default)]
    pub kernel_args: String,
    /// Enable a graphical console on a private Unix socket in the session directory.
    #[serde(default)]
    pub console: bool,
    /// Serve the typed control API on `{runtime_dir}/control/control.sock`
    /// for clients that share the runtime volume. See `pod::socket`.
    #[serde(default)]
    pub control_socket: bool,
    /// Attach the `org.qemu.guest_agent.0` virtio-serial port to a private
    /// Unix socket in the session directory. Harmless if no agent runs.
    #[serde(default = "enabled")]
    pub guest_agent: bool,
    /// Directory for the control socket, created by the manager. Defaults to
    /// `{runtime_dir}/control`; a separate volume shares only the socket.
    #[serde(default)]
    pub control_dir: Option<PathBuf>,
    /// In-memory status for the supervisor's control channel; never serialized.
    #[serde(skip)]
    pub(crate) status_sink: super::state::StatusSink,
    #[serde(default)]
    pub disk: Option<Disk>,
    #[serde(default)]
    pub iscsi_disks: Vec<IscsiDisk>,
    /// Raw block devices, attached after the iSCSI disks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_disks: Vec<BlockDisk>,
    #[serde(default)]
    pub firmware_dir: Option<PathBuf>,
    #[serde(default)]
    pub uefi: Option<Uefi>,
    #[serde(default)]
    pub tpm: Option<Tpm>,
    #[serde(default = "persistent_state")]
    pub state_dir: PathBuf,
    /// Immutable VM identity, which the persistent state is bound to. Unset,
    /// it is the VM name.
    #[serde(default)]
    pub state_id: Option<String>,
    #[serde(default = "runtime")]
    pub runtime_dir: PathBuf,
    #[cfg(feature = "node-agent")]
    /// qrab-node-agent's socket, mounted into VM Pods by the operator. Guest
    /// NICs and [`KvmSource::NodeAgent`] use it.
    #[serde(default = "node_agent_socket")]
    pub node_agent_socket: PathBuf,
    #[serde(default = "startup")]
    pub startup_timeout_secs: u64,
    #[serde(default = "grace")]
    pub shutdown_grace_secs: u64,
    #[serde(default)]
    pub hotplug: Option<Hotplug>,
    #[cfg(feature = "node-agent")]
    /// Guest NICs. Empty means QEMU runs with `-nic none`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nics: Vec<Nic>,
    #[cfg(feature = "node-agent")]
    /// PCIe root ports reserved for guest NICs (`nicport0..`), so NICs can be
    /// hot-attached and detached while the guest runs; at most
    /// [`NIC_LIMIT`]. 0 puts the NICs on the root bus (`pcie.0`), fixed for
    /// the QEMU run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nic_slots: u8,
    /// The file this config was read from, which the manager reads again
    /// while it runs.
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// cloud-init NoCloud files, attached as a read-only `cidata` disk.
    #[serde(default)]
    pub seed: Option<Seed>,
}

impl Config {
    /// Upper vCPU bound fixed at boot; equal to `cpus` without hot-plug.
    pub fn max_cpus(&self) -> u32 {
        self.hotplug
            .as_ref()
            .map_or(self.cpus, |h| h.max_cpus.max(self.cpus))
    }

    /// Size of the virtio-mem region above boot memory, in whole blocks.
    pub fn hotplug_memory_mib(&self) -> u64 {
        self.hotplug.as_ref().map_or(0, |h| {
            h.max_memory_mib
                .saturating_sub(self.memory_mib)
                .div_ceil(HOTPLUG_BLOCK_MIB)
                * HOTPLUG_BLOCK_MIB
        })
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut config: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        config.source = Some(path.to_owned());
        Ok(config)
    }

    #[cfg(feature = "node-agent")]
    /// The NICs with their root-port slots: explicit slots kept, the rest
    /// given the lowest free ones in order. Without [`Self::nic_slots`] every
    /// slot is `None`.
    pub fn slotted_nics(&self) -> Vec<Nic> {
        if self.nic_slots == 0 {
            return self.nics.clone();
        }
        let mut taken: std::collections::BTreeSet<u8> =
            self.nics.iter().filter_map(|n| n.slot).collect();
        self.nics
            .iter()
            .map(|nic| {
                let mut nic = nic.clone();
                if nic.slot.is_none() {
                    nic.slot = (0..self.nic_slots).find(|s| taken.insert(*s));
                }
                nic
            })
            .collect()
    }

    pub fn validate(&self) -> Result<()> {
        super::MediaPolicy::from_env()?;
        if self.name.is_empty()
            || self.name.len() > 63
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err(Error::Config(
                "name must be 1..63 ASCII letters, digits, dots, hyphens or underscores".into(),
            ));
        }
        if !(64..=1_048_576).contains(&self.memory_mib)
            || !(1..=256).contains(&self.cpus)
            || !(1..=300).contains(&self.startup_timeout_secs)
            || self.shutdown_grace_secs > 120
        {
            return Err(Error::Config(
                "invalid memory, CPU count or lifecycle timeout".into(),
            ));
        }
        if let Some(hotplug) = &self.hotplug
            && (!(self.cpus..=256).contains(&hotplug.max_cpus)
                || !(self.memory_mib..=1_048_576).contains(&hotplug.max_memory_mib)
                || hotplug.cpu_overhead_millis > 64_000
                || hotplug.memory_overhead_mib > 65_536
                || !hotplug.limits_dir.is_absolute()
                || !hotplug.cgroup_dir.is_absolute())
        {
            return Err(Error::Config(
                    "hotplug maxima must cover the boot size within 256 vCPUs/1 TiB, with bounded overheads and absolute source directories".into(),
                ));
        }
        if let Some(uefi) = &self.uefi {
            if self.kernel.is_some() || self.initrd.is_some() || !self.kernel_args.is_empty() {
                return Err(Error::Config(
                    "UEFI boot uses its EFI boot disk, not a direct kernel/initrd/command line"
                        .into(),
                ));
            }
            if uefi.boot_disk.starts_with(super::media::MEDIA_MOUNT) {
                super::MediaPolicy::from_env()?
                    .ok_or_else(|| {
                        Error::Config(
                            "boot media requires an explicit approved media policy".into(),
                        )
                    })?
                    .validate_boot_disk(&uefi.boot_disk)?;
            }
            for path in [&uefi.code, &uefi.vars_template, &uefi.boot_disk] {
                required_file(path)?;
            }
            if std::fs::metadata(&uefi.vars_template)?.len() < 64 {
                return Err(Error::Config("UEFI variable template is empty".into()));
            }
        } else if self.kernel.is_none() {
            return Err(Error::Config(
                "select UEFI boot or supply a direct kernel".into(),
            ));
        }
        for path in std::iter::once(&self.qemu_binary)
            .chain(self.kernel.iter())
            .chain(self.initrd.iter())
        {
            required_file(path)?;
        }
        if !self.runtime_dir.is_absolute()
            || self
                .control_dir
                .as_ref()
                .is_some_and(|dir| !dir.is_absolute())
        {
            return Err(Error::Config(
                "runtime_dir and control_dir must be absolute".into(),
            ));
        }
        if self.uefi.is_some() || self.tpm.is_some() || !self.iscsi_disks.is_empty() {
            if !self.state_dir.is_absolute() || self.state_dir == self.runtime_dir {
                return Err(Error::Config(
                    "state_dir must be an absolute persistent directory separate from runtime_dir"
                        .into(),
                ));
            }
            let id = self.state_id.as_deref().unwrap_or(&self.name);
            if id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            {
                return Err(Error::Config(
                    "state_id must be 1..128 ASCII letters, digits, dots, hyphens or underscores"
                        .into(),
                ));
            }
        }
        if let Some(tpm) = &self.tpm {
            required_file(&tpm.swtpm_binary)?;
            for path in [&self.state_dir, &self.runtime_dir] {
                if path.to_str().is_none_or(|path| path.contains(',')) {
                    return Err(Error::Config(
                        "swtpm state/runtime paths must be UTF-8 without commas".into(),
                    ));
                }
            }
        }
        if let Some(path) = &self.firmware_dir
            && (!path.is_absolute() || !path.is_dir())
        {
            return Err(Error::Config(
                "firmware_dir must be an existing absolute directory".into(),
            ));
        }
        if let Some(disk) = &self.disk {
            let kind = std::fs::metadata(&disk.path)?.file_type();
            if !disk.path.is_absolute() || !(kind.is_file() || kind.is_block_device()) {
                return Err(Error::Config(
                    "disk must name an absolute regular file or block device".into(),
                ));
            }
        }
        super::iscsi::validate(&self.iscsi_disks)?;
        super::block::validate(&self.block_disks, &self.iscsi_disks)?;
        #[cfg(feature = "node-agent")]
        validate_nics(&self.nics, self.nic_slots)?;
        if let Some(seed) = &self.seed {
            seed.validate()?;
        }
        self.check_kvm()
    }

    #[cfg(feature = "node-agent")]
    /// The descriptor number QEMU inherits a node-agent `/dev/kvm` at, right
    /// after every tap NIC's ([`Config::tap_fds`]); `None` unless this is a
    /// [`KvmSource::NodeAgent`] KVM VM. QEMU has no KVM `fd=` property, so
    /// the command line puts it in fd set [`KVM_FDSET`] and names that as
    /// the accelerator's device.
    pub fn kvm_fd(&self) -> Option<i32> {
        (self.accelerator == Accelerator::Kvm && self.kvm_source == KvmSource::NodeAgent).then(
            || {
                self.tap_fds()
                    .iter()
                    .flat_map(|nic| nic.taps.iter().chain(&nic.vhosts))
                    .max()
                    .map_or(FIRST_TAP_FD, |last| last + 1)
            },
        )
    }

    #[cfg(feature = "node-agent")]
    /// Queues per tap NIC: one per vCPU, up to what qrab-node-agent hands out.
    pub fn tap_queues(&self) -> u8 {
        u8::try_from(
            self.cpus
                .clamp(1, u32::from(qrab_node_agent::wire::MAX_QUEUES)),
        )
        .unwrap_or(1)
    }

    #[cfg(feature = "node-agent")]
    /// Where each tap NIC's descriptors sit in QEMU: consecutive numbers from
    /// [`FIRST_TAP_FD`] in NIC order, each NIC's tap queues then its
    /// vhost-net descriptors.
    pub fn tap_fds(&self) -> Vec<TapFds> {
        let queues = i32::from(self.tap_queues());
        let mut next = FIRST_TAP_FD;
        let mut take = || {
            let range: Vec<i32> = (next..next + queues).collect();
            next += queues;
            range
        };
        self.nics
            .iter()
            .map(|nic| TapFds {
                nic: nic.id.clone(),
                taps: take(),
                vhosts: take(),
            })
            .collect()
    }

    /// A KVM VM must be able to open [`KVM_DEVICE`].
    /// One whose `kvm_source` is `node-agent` gets its descriptor from
    /// qrab-node-agent instead and is not checked.
    pub(crate) fn check_kvm(&self) -> Result<()> {
        #[cfg(feature = "node-agent")]
        if self.kvm_source == KvmSource::NodeAgent {
            // qrab-node-agent sends the descriptor before each QEMU start.
            return Ok(());
        }
        if self.accelerator == Accelerator::Kvm {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(KVM_DEVICE)
                .map_err(|e| Error::Config(format!("KVM requires access to {KVM_DEVICE}: {e}")))?;
        }
        Ok(())
    }
}

fn required_file(path: &Path) -> Result<()> {
    if !path.is_absolute() || !path.is_file() {
        return Err(Error::Config(format!(
            "required absolute file is missing: {}",
            path.display()
        )));
    }
    Ok(())
}
