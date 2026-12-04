use crate::{
    Error, Result,
    api::VirtualMachine,
    meta::{HASH, contains, dns_name},
    provision::Provisioned,
    settings::Settings,
};
#[cfg(feature = "node-agent")]
use crate::{
    api::{Accelerator, Nic},
    nic::{NIC_LIMIT, NicEndpoint, mac as nic_mac},
};
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use kube::{Resource, ResourceExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod adoption;
mod cloud_init;
mod resize;
pub use self::adoption::*;
pub use self::cloud_init::*;
pub use self::resize::*;

/// Guest size the Pod's QEMU booted with; resizes never change it.
pub const BOOT_SIZE: &str = "qrab.dev/boot-size";
#[cfg(feature = "node-agent")]
/// Node label (value `true`) of the nodes KVM VMs run on: nodes with
/// `/dev/kvm` and qrab-node-agent, which hands the VM's manager a `/dev/kvm`
/// descriptor. The cluster admin sets it; VM Pods get no KVM device node.
pub const KVM_NODE_LABEL: &str = "qrab.dev/kvm";
#[cfg(feature = "node-agent")]
/// The PersistentVolumeClaim (in the VM namespace) of qrab-node-agent's
/// socket directory: a hostPath PersistentVolume, so the restricted VM Pod
/// needs no hostPath volume of its own.
/// contrib/kubernetes/node-agent/base/socket-volume.yaml declares both.
pub const NODE_AGENT_CLAIM: &str = "qrab-node-agent";
#[cfg(feature = "node-agent")]
/// Where VM Pods mount [`NODE_AGENT_CLAIM`]; the manager's default
/// `node_agent_socket` directory.
pub const NODE_AGENT_DIR: &str = "/run/qrab-node-agent";
#[cfg(feature = "node-agent")]
const NODE_AGENT_VOLUME: &str = "node-agent";
/// `kubectl exec`/`logs` without `-c` reach the VM owner, not a sidecar.
pub const DEFAULT_CONTAINER: &str = "kubectl.kubernetes.io/default-container";
const CPU_LIMIT_OVERHEAD_MILLIS: u32 = 1000;
// Headroom beside the guest for QEMU and the manager; the rollout measures
// QEMU RSS before these change.
const MEMORY_REQUEST_OVERHEAD_MIB: u32 = 256;
const MEMORY_LIMIT_OVERHEAD_MIB: u32 = 512;
// The manager's fixed virtio-mem contract, relative to its captured boot size.
const MEMORY_HOTPLUG_BLOCK_MIB: u32 = 2;
const SIZE_DIR: &str = "/run/qrab-size";
/// Provisioned-disk capacities `{"<id>": bytes}`. Projected into SIZE_DIR as
/// `disk_capacity`; the manager grows the running guest's disks from it.
pub const DISK_CAPACITY: &str = "qrab.dev/disk-capacity";

/// The capacity annotation value for verified exports and bound claims.
pub fn disk_capacity(provisioned: &Provisioned) -> String {
    serde_json::to_string(&provisioned.capacities()).expect("capacity map serializes")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GuestSize {
    pub cpus: u32,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: u32,
}

impl GuestSize {
    pub fn of(vm: &VirtualMachine) -> Self {
        Self {
            cpus: vm.spec.cpus,
            memory_mib: vm.spec.memory_mib,
        }
    }

    fn fits(self, bound: Self) -> bool {
        self.cpus <= bound.cpus && self.memory_mib <= bound.memory_mib
    }

    /// Manager container resources: guest size plus a fixed, bounded overhead
    /// for QEMU, swtpm and the manager. Sidecars have their own resources.
    pub fn container_resources(self) -> Value {
        json!({
            "requests":{"cpu":self.cpus.to_string(),"memory":memory_quantity(self.memory_mib+MEMORY_REQUEST_OVERHEAD_MIB)},
            "limits":{"cpu":(self.cpus+CPU_LIMIT_OVERHEAD_MILLIS/1000).to_string(),"memory":memory_quantity(self.memory_mib+MEMORY_LIMIT_OVERHEAD_MIB)}
        })
    }

    /// Inverse of `container_resources` for the quantity forms it renders.
    pub fn from_limits(limits: &Value) -> Option<Self> {
        let cpus = limits.get("cpu")?.as_str()?.parse::<u32>().ok()?;
        let memory = limits.get("memory")?.as_str()?;
        let memory_mib = match (memory.strip_suffix("Gi"), memory.strip_suffix("Mi")) {
            (Some(gib), _) => gib.parse::<u32>().ok()?.checked_mul(1024)?,
            (_, Some(mib)) => mib.parse().ok()?,
            _ => return None,
        };
        Some(Self {
            cpus: cpus.checked_sub(CPU_LIMIT_OVERHEAD_MILLIS / 1000)?,
            memory_mib: memory_mib.checked_sub(MEMORY_LIMIT_OVERHEAD_MIB)?,
        })
    }

    /// Hot-plug ceilings fixed when QEMU boots at `self`. Linux treats a TCG
    /// guest as bare metal and refuses hot-added vCPUs, so a TCG VM gets no
    /// vCPU headroom.
    pub fn maxima(self, vm: &VirtualMachine) -> Self {
        Self {
            #[cfg(feature = "node-agent")]
            cpus: if vm.spec.accelerator == Accelerator::Kvm {
                vm.spec
                    .max_cpus
                    .unwrap_or((self.cpus * 4).min(64))
                    .clamp(self.cpus, 256)
            } else {
                self.cpus
            },
            #[cfg(not(feature = "node-agent"))]
            cpus: self.cpus,
            memory_mib: vm
                .spec
                .max_memory_mib
                .unwrap_or((self.memory_mib * 4).min(self.memory_mib + 65_536))
                .clamp(self.memory_mib, 1_048_576),
        }
    }
}

/// Boot size recorded on a Pod this operator created.
pub fn boot_size(pod: &Pod) -> Option<GuestSize> {
    serde_json::from_str(pod.annotations().get(BOOT_SIZE)?).ok()
}
/// Shared only with sidecars; the manager's QMP/VNC runtime volume is not.
pub const CONTROL_DIR: &str = "/run/qrab-control/manager";
pub const CONTROL_SOCKET: &str = "/run/qrab-control/manager/control.sock";

/// The repository of an image reference pinned by digest,
/// `<registry>[:port]/<path>@sha256:<64 lowercase hex>`, without a tag.
///
/// ```
/// use qrab_operator::resources::pinned_repository;
/// let digest = "a".repeat(64);
/// let image = format!("registry.example.org:5000/qrab/manager@sha256:{digest}");
/// assert_eq!(pinned_repository(&image), Some("registry.example.org:5000/qrab/manager"));
/// assert!(pinned_repository("registry.example.org/qrab/manager:latest").is_none());
/// assert!(pinned_repository(&format!("registry.example.org/qrab/manager:v1@sha256:{digest}")).is_none());
/// assert!(pinned_repository(&format!("manager@sha256:{digest}")).is_none());
/// assert!(pinned_repository(&format!("registry.example.org/qrab/manager@sha256:{}", "A".repeat(64))).is_none());
/// ```
pub fn pinned_repository(image: &str) -> Option<&str> {
    let (repository, digest) = image.split_once("@sha256:")?;
    let (registry, path) = repository.split_once('/')?;
    let (host, port) = registry.split_once(':').unwrap_or((registry, "1"));
    let name = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    };
    (digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && name(host)
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && path.split('/').all(name))
    .then_some(repository)
}

/// Whether `image` pins a digest of the manager repository that the
/// operator's own `QRAB_VM_IMAGE` (`vm_image`) names: a VM may choose
/// another manager build, never another repository.
pub fn pinned_image(image: &str, vm_image: &str) -> bool {
    pinned_repository(image)
        .is_some_and(|repository| Some(repository) == pinned_repository(vm_image))
}

pub fn valid_iqn(value: &str) -> bool {
    if value.len() > 223
        || !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-:".contains(&b))
    {
        return false;
    }
    let Some((date, rest)) = value.strip_prefix("iqn.").and_then(|v| v.split_once('.')) else {
        return false;
    };
    if date.len() != 7
        || date.as_bytes()[4] != b'-'
        || !date[..4].bytes().all(|b| b.is_ascii_digit())
        || !matches!(date[5..].parse::<u32>(), Ok(1..=12))
    {
        return false;
    }
    let (domain, unique) = rest
        .split_once(':')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    domain.contains('.') && dns_name(domain) && unique.is_none_or(|v| !v.is_empty())
}

/// The only mounted boot-media namespace. This is a path-string policy;
/// the manager also validates the actual file against its approved media root.
fn valid_boot_media_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("/var/lib/qrab-media/") else {
        return false;
    };
    (5..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && (name.ends_with(".img") || name.ends_with(".iso"))
}

pub fn validate(vm: &VirtualMachine, settings: &Settings) -> Result<()> {
    if vm.name_any().len() > 50
        || !dns_name(&vm.name_any())
        || !dns_name(&vm.spec.state_volume_claim)
    {
        return Err(Error::Invalid(
            "invalid VM name (max 50) or stateVolumeClaim".into(),
        ));
    }
    if !(256..=1_048_576).contains(&vm.spec.memory_mib)
        || !(1..=256).contains(&vm.spec.cpus)
        || vm.spec.restart_nonce.len() > 128
    {
        return Err(Error::Invalid(
            "invalid memory, CPU count or restartNonce".into(),
        ));
    }
    if vm
        .spec
        .max_cpus
        .is_some_and(|max| !(vm.spec.cpus..=256).contains(&max))
        || vm
            .spec
            .max_memory_mib
            .is_some_and(|max| !(vm.spec.memory_mib..=1_048_576).contains(&max))
    {
        return Err(Error::Invalid(
            "maxCpus/maxMemoryMiB must not be below cpus/memoryMiB".into(),
        ));
    }
    if !pinned_image(
        vm.spec.image.as_deref().unwrap_or(&settings.vm_image),
        &settings.vm_image,
    ) {
        return Err(Error::Invalid(
            "image must pin an immutable digest of the operator's manager repository".into(),
        ));
    }
    if vm.spec.boot_disk != "/opt/qrab/demo/boot.img"
        && !(vm.spec.media_volume_claim.is_some() && valid_boot_media_path(&vm.spec.boot_disk))
    {
        return Err(Error::Invalid(
            "bootDisk must be /opt/qrab/demo/boot.img or /var/lib/qrab-media/<safe-basename>.img|.iso with a separate mediaVolumeClaim; state and Secrets are forbidden".into(),
        ));
    }
    let mut claims = BTreeSet::from([vm.spec.state_volume_claim.as_str()]);
    let roles = [
        vm.spec.media_volume_claim.as_ref(),
        vm.spec.firmware_catalog_volume_claim.as_ref(),
    ]
    .into_iter();
    for claim in roles.flatten() {
        if !dns_name(claim) || !claims.insert(claim.as_str()) {
            return Err(Error::Invalid(CLAIM_ROLES.into()));
        }
    }
    if vm.uid().is_none() {
        return Err(Error::Invalid("VM UID is required".into()));
    }
    let mut ids = BTreeSet::new();
    let mut endpoints = BTreeSet::new();
    let mut boot_indexes = BTreeSet::new();
    if vm.spec.iscsi_disks.len() > 8 {
        return Err(Error::Invalid(
            "at most eight iSCSI disks are supported".into(),
        ));
    }
    if vm
        .spec
        .storage_node
        .as_ref()
        .is_some_and(|n| n.len() > 63 || !dns_name(n))
    {
        return Err(Error::Invalid(
            "storageNode must be a valid node hostname label".into(),
        ));
    }
    if !vm.spec.iscsi_disks.is_empty()
        && !vm.spec.storage_node.as_ref().is_some_and(|n| dns_name(n))
    {
        return Err(Error::Invalid("native iSCSI disks require an explicit storageNode; automatic cross-node failover is disabled".into()));
    }
    for disk in &vm.spec.iscsi_disks {
        if disk.id.is_empty()
            || disk.id.len() > 20
            || !disk
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || disk.id.starts_with('-')
            || disk.id.ends_with('-')
            || !ids.insert(&disk.id)
        {
            return Err(Error::Invalid(
                "disk ids must be unique lowercase identifiers of 1..20 characters".into(),
            ));
        }
        let portal = disk
            .portal
            .parse::<std::net::SocketAddr>()
            .map_err(|_| Error::Invalid("disk portal must be literal IP:port".into()))?;
        if portal.port() == 0
            || portal.ip().is_unspecified()
            || portal.ip().is_multicast()
            || matches!(portal.ip(),std::net::IpAddr::V4(ip) if ip.is_broadcast())
        {
            return Err(Error::Invalid("invalid storage endpoint".into()));
        }
        if !valid_iqn(&disk.target) || disk.lun > 16383 {
            return Err(Error::Invalid("invalid iSCSI target or LUN".into()));
        }
        if !endpoints.insert((portal, disk.target.as_str(), disk.lun)) {
            return Err(Error::Invalid(
                "the same LUN cannot be attached twice".into(),
            ));
        }
        if disk.username.is_empty()
            || disk.username.len() > 223
            || !disk.username.bytes().all(|b| b.is_ascii_graphic())
            || !dns_name(&disk.password_secret.name)
            || disk.password_secret.key.is_empty()
            || disk.password_secret.key.len() > 253
            || !disk
                .password_secret
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(Error::Invalid(
                "invalid CHAP account or password Secret reference".into(),
            ));
        }
        if disk
            .boot_index
            .is_some_and(|i| i == 1 || i > 65535 || !boot_indexes.insert(i))
        {
            return Err(Error::Invalid(
                "disk bootIndex must be unique; 1 is reserved for the demo ESP".into(),
            ));
        }
    }
    #[cfg(feature = "node-agent")]
    validate_nics(&vm.spec.nics)?;
    if vm.spec.iscsi_disks.len() + vm.spec.disks.len() > 8 {
        return Err(Error::Invalid(
            "at most eight iSCSI disks are supported".into(),
        ));
    }
    for disk in &vm.spec.disks {
        if !valid_name(&disk.id, 20) || !ids.insert(&disk.id) {
            return Err(Error::Invalid(
                "disk ids must be unique lowercase identifiers of 1..20 characters across iscsiDisks and disks".into(),
            ));
        }
        if !(16 << 20..=1 << 40).contains(&disk.size_bytes)
            || !disk.size_bytes.is_multiple_of(1 << 20)
        {
            return Err(Error::Invalid(
                "disk sizeBytes must be 16MiB..1TiB in whole MiB".into(),
            ));
        }
        if disk
            .base_image
            .as_ref()
            .is_some_and(|b| !valid_name(&b.name, 32) || !(1..=999_999).contains(&b.generation))
        {
            return Err(Error::Invalid(
                "baseImage needs a 1..32 character lowercase name and generation 1..999999".into(),
            ));
        }
        if disk
            .boot_index
            .is_some_and(|i| i == 1 || i > 65535 || !boot_indexes.insert(i))
        {
            return Err(Error::Invalid(
                "disk bootIndex must be unique; 1 is reserved for the demo ESP".into(),
            ));
        }
    }
    if let Some(cloud_init) = &vm.spec.cloud_init {
        validate_cloud_init(cloud_init)?;
    }
    Ok(())
}

#[cfg(feature = "node-agent")]
fn validate_nics(nics: &[Nic]) -> Result<()> {
    if nics.len() > NIC_LIMIT {
        return Err(Error::Invalid(format!(
            "at most {NIC_LIMIT} NICs are supported"
        )));
    }
    let mut names = BTreeSet::new();
    for nic in nics {
        if !valid_name(&nic.name, 15) || !names.insert(&nic.name) {
            return Err(Error::Invalid(
                "NIC names must be unique lowercase DNS labels of 1..15 characters".into(),
            ));
        }
        let mut groups = BTreeSet::new();
        if nic.security_groups.len() > 8
            || !nic
                .security_groups
                .iter()
                .all(|g| valid_name(&g.0, 63) && groups.insert(&g.0))
        {
            return Err(Error::Invalid(format!(
                "NIC {} may name at most 8 distinct security groups, each a DNS label",
                nic.name
            )));
        }
    }
    Ok(())
}

const CLAIM_ROLES: &str =
    "identity, media and firmware PVC roles must use distinct valid claim names";

fn valid_name(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

/// Operator-generated CHAP secrets are 32 lowercase hex characters.
pub fn valid_chap(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub struct Desired {
    pub config: ConfigMap,
    pub pod: Pod,
    pub hash: String,
    pub boot: GuestSize,
    pub maximum: GuestSize,
}

fn memory_quantity(mib: u32) -> String {
    if mib.is_multiple_of(1024) {
        format!("{}Gi", mib / 1024)
    } else {
        format!("{mib}Mi")
    }
}

/// Render a fresh instance that boots at the spec size.
pub fn render(vm: &VirtualMachine, settings: &Settings) -> Result<Desired> {
    render_booted(vm, settings, GuestSize::of(vm))
}

/// Render the instance that booted at `boot`. Its config and template hash
/// stay fixed while the container resources follow the spec size.
pub fn render_booted(vm: &VirtualMachine, settings: &Settings, boot: GuestSize) -> Result<Desired> {
    let inputs = Inputs {
        provisioned: &Provisioned::default(),
        boot,
        #[cfg(feature = "node-agent")]
        nics: &[],
    };
    render_disks(vm, settings, &inputs, &Incarnation::of(vm))
}

#[cfg(feature = "node-agent")]
/// The part of a VM config (vm.json) whose change needs a new QEMU. The NIC
/// list and the seed's network-config are left out: the manager plugs and
/// unplugs NICs while the guest runs and takes the seed at its next start.
///
/// ```
/// use qrab_operator::resources::boot_identity;
/// let one = r#"{"cpus":2,"nics":[{"id":"lan","mac":"02:00:00:00:00:01"}],"seed":{"meta_data":"m","network_config":"a"}}"#;
/// let two = r#"{"cpus":2,"nic_slots":4,"seed":{"meta_data":"m","network_config":"b"}}"#;
/// assert_eq!(boot_identity(one).unwrap()["seed"], boot_identity(two).unwrap()["seed"]);
/// assert!(boot_identity(one).unwrap().get("nics").is_none());
/// assert_ne!(boot_identity(one).unwrap(), boot_identity(two).unwrap(), "nic_slots still counts");
/// ```
pub fn boot_identity(config_data: &str) -> Result<Value> {
    let mut config: Value = serde_json::from_str(config_data)?;
    if let Some(config) = config.as_object_mut() {
        config.remove("nics");
        if let Some(seed) = config.get_mut("seed").and_then(Value::as_object_mut) {
            seed.remove("network_config");
        }
    }
    Ok(config)
}

#[cfg(not(feature = "node-agent"))]
/// The part of a VM config (vm.json) whose change needs a new QEMU: all of
/// it.
pub fn boot_identity(config_data: &str) -> Result<Value> {
    Ok(serde_json::from_str(config_data)?)
}

/// Names the exact VM Pod incarnation, so a migration's source and target can
/// be told apart by policy.
pub const POD_LABEL: &str = "qrab.dev/pod";

#[cfg(feature = "node-agent")]
/// qrab-node-agent's socket directory ([`NODE_AGENT_CLAIM`]) and its
/// read-only mount in the manager container. Read-only does not prevent
/// connecting to the socket.
pub fn node_agent_socket() -> (Value, Value) {
    (
        json!({"name":NODE_AGENT_VOLUME,"persistentVolumeClaim":{"claimName":NODE_AGENT_CLAIM,"readOnly":true}}),
        json!({"name":NODE_AGENT_VOLUME,"mountPath":NODE_AGENT_DIR,"readOnly":true}),
    )
}

/// Which Pod, ConfigMap, state PVC and node a VM process uses. Normally the
/// Pod is named after the VM; a live migration's target has its own name,
/// state PVC and node, and VM status keeps them once it takes over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incarnation {
    pub pod: String,
    pub state_claim: String,
    pub node: Option<String>,
}

impl Incarnation {
    pub fn of(vm: &VirtualMachine) -> Self {
        let status = vm.status.as_ref();
        Self {
            pod: status
                .and_then(|s| s.pod_name.clone())
                .unwrap_or_else(|| vm.name_any()),
            state_claim: status
                .and_then(|s| s.state_volume_claim.clone())
                .unwrap_or_else(|| vm.spec.state_volume_claim.clone()),
            node: status
                .and_then(|s| s.placement_node.clone())
                .or_else(|| vm.spec.storage_node.clone()),
        }
    }

    pub fn config_name(&self) -> String {
        format!("{}-config", self.pod)
    }
}

#[cfg(feature = "node-agent")]
/// As `render_booted`, with the address of every `spec.nics` entry, in
/// order.
pub fn render_attached(
    vm: &VirtualMachine,
    settings: &Settings,
    boot: GuestSize,
    nics: &[NicEndpoint],
) -> Result<Desired> {
    let inputs = Inputs {
        provisioned: &Provisioned::default(),
        boot,
        nics,
    };
    render_disks(vm, settings, &inputs, &Incarnation::of(vm))
}

/// What a VM Pod is rendered from besides the VM and the operator's
/// settings: what the VM reconcile found for it.
pub struct Inputs<'a> {
    /// The disks of either backend.
    pub provisioned: &'a Provisioned,
    /// The guest size QEMU boots with.
    pub boot: GuestSize,
    #[cfg(feature = "node-agent")]
    /// The address of every `spec.nics` entry, in order. A NIC's address is
    /// part of the VM's config (its seed's network-config): a changed address
    /// reaches the running manager through the ConfigMap, and the guest at its
    /// next boot.
    pub nics: &'a [NicEndpoint],
}

/// Render the VM's ConfigMap and Pod for an explicit incarnation.
pub fn render_disks(
    vm: &VirtualMachine,
    settings: &Settings,
    inputs: &Inputs,
    incarnation: &Incarnation,
) -> Result<Desired> {
    let (provisioned, boot) = (inputs.provisioned, inputs.boot);
    validate(vm, settings)?;
    #[cfg(feature = "node-agent")]
    let nics = inputs.nics;
    #[cfg(feature = "node-agent")]
    if vm.spec.nics.len() != nics.len()
        || vm
            .spec
            .nics
            .iter()
            .zip(nics)
            .any(|(spec, nic)| spec.name != nic.name)
    {
        return Err(Error::Invalid("the NIC addresses are not ready yet".into()));
    }
    if vm.spec.disks.len() != provisioned.ids().count()
        || vm
            .spec
            .disks
            .iter()
            .zip(provisioned.ids())
            .any(|(d, id)| d.id != id)
    {
        return Err(Error::Invalid(
            "provisioned disks are not exported yet".into(),
        ));
    }
    let maximum = boot.maxima(vm);
    let name = vm.name_any();
    let config_name = incarnation.config_name();
    let uid = vm.uid().expect("validated UID");
    let mut owner = vm.controller_owner_ref(&()).expect("VM has a UID");
    // Background GC needs no delete/finalizer authority on the parent CR.
    owner.block_owner_deletion = Some(false);
    let labels = json!({"app.kubernetes.io/name":"qrab", "app.kubernetes.io/component":"vm", "app.kubernetes.io/instance":name, "qrab.dev/owner-uid":uid, POD_LABEL:incarnation.pod});
    #[cfg(feature = "node-agent")]
    let accelerator = vm.spec.accelerator.as_str();
    #[cfg(not(feature = "node-agent"))]
    let accelerator = "tcg";
    let mut config = json!({"restart_on_exit":true,"name":name,"memory_mib":boot.memory_mib,"cpus":boot.cpus,"accelerator":accelerator,"uefi":{"boot_disk":vm.spec.boot_disk},"tpm":{},"state_dir":"/var/lib/qrab","state_id":uid,"runtime_dir":"/run/qrab","control_socket":true,"control_dir":CONTROL_DIR,"startup_timeout_secs":30,"shutdown_grace_secs":5,
        "hotplug":{"max_cpus":maximum.cpus,"max_memory_mib":maximum.memory_mib,"limits_dir":SIZE_DIR,"cpu_overhead_millis":CPU_LIMIT_OVERHEAD_MILLIS,"memory_overhead_mib":MEMORY_LIMIT_OVERHEAD_MIB}});
    if vm.spec.secure_boot_capable {
        config["uefi"]["secure_boot_capable"] = json!(true);
        config["uefi"]["code"] = json!("/opt/qrab/firmware/OVMF_CODE_4M.secboot.fd");
    }
    let initiator = format!("iqn.2026-11.dev.qrab:qrab.vm.{uid}");
    let disks: Vec<_> = vm.spec.iscsi_disks.iter().map(|d|json!({"id":d.id,"portal":d.portal,"target":d.target,"lun":d.lun,"initiator_name":initiator,"username":d.username,"password_file":format!("/run/qrab-auth/{}/password",d.id),"read_only":d.read_only,"boot_index":d.boot_index,"bus":"virtio"})).collect();
    config["iscsi_disks"] = json!(disks);
    // Absent without CSI disks, so existing template hashes are unchanged.
    if !provisioned.block.is_empty() {
        config["block_disks"] = json!(provisioned
            .block
            .iter()
            .map(|d| json!({"id":d.id,"path":d.device_path(),"read_only":d.read_only,"boot_index":d.boot_index}))
            .collect::<Vec<_>>());
    }
    #[cfg(feature = "node-agent")]
    if !nics.is_empty() {
        config["nics"] = json!(
            nics.iter()
                .map(|n| json!({"id":n.name,"mac":nic_mac(&uid, &n.name)}))
                .collect::<Vec<_>>()
        );
    }
    #[cfg(feature = "node-agent")]
    // Root ports for NICs added or removed while the guest runs, with stable
    // NIC addresses: every KVM VM gets them, a TCG VM once it has a NIC (so
    // TCG VMs without NICs keep their config).
    if settings.nic_addresses.is_some()
        && (vm.spec.accelerator == Accelerator::Kvm || !vm.spec.nics.is_empty())
    {
        config["nic_slots"] = json!(NIC_LIMIT);
    }
    #[cfg(feature = "node-agent")]
    if vm.spec.accelerator == Accelerator::Kvm {
        config["kvm_source"] = json!("node-agent");
    }
    // Absent without spec.cloudInit, so existing template hashes are unchanged.
    if vm.spec.cloud_init.is_some() {
        config["seed"] = seed(vm, &uid);
    }
    #[cfg(feature = "node-agent")]
    // A VM with NICs gets a seed even without spec.cloudInit.
    if !nics.is_empty() {
        config["seed"] = seed(vm, &uid);
        let network_config = seed_network_config(&nic_addresses(&uid, nics));
        config["seed"]["network_config"] = json!(network_config);
    }
    let config_data = serde_json::to_string_pretty(&config)?;
    let config_map: ConfigMap = serde_json::from_value(
        json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":config_name,"namespace":settings.namespace,"labels":labels,"ownerReferences":[owner]},"data":{"vm.json":config_data}}),
    )?;
    let image = vm.spec.image.as_deref().unwrap_or(&settings.vm_image);
    let security = json!({"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}});
    let probe = json!(["qrab-manager", "live", "--config", "/etc/qrab/vm.json"]);
    let mut pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":incarnation.pod,"namespace":settings.namespace,"labels":labels,"ownerReferences":[owner]},"spec":{
        "serviceAccountName":"qrab-manager","automountServiceAccountToken":false,"enableServiceLinks":false,
        "hostNetwork":false,"hostPID":false,"hostIPC":false,
        "restartPolicy":"Never","terminationGracePeriodSeconds":20,
        "securityContext":{"runAsNonRoot":true,"runAsUser":10001,"runAsGroup":10001,"fsGroup":10001,"fsGroupChangePolicy":"OnRootMismatch","seccompProfile":{"type":"RuntimeDefault"}},
        "tolerations":[{"key":"node-role.kubernetes.io/control-plane","operator":"Exists","effect":"NoSchedule"}],
        "containers":[{"name":"manager","image":image,"imagePullPolicy":"Always","command":["qrab-manager"],"args":["run","--config","/etc/qrab/vm.json"],
            "env":[{"name":"QRAB_RESOURCE_SCOPE","value":"container"},{"name":"QRAB_NODE_NAME","valueFrom":{"fieldRef":{"fieldPath":"spec.nodeName"}}},{"name":"QRAB_POD_NAME","valueFrom":{"fieldRef":{"fieldPath":"metadata.name"}}},{"name":"QRAB_POD_NAMESPACE","valueFrom":{"fieldRef":{"fieldPath":"metadata.namespace"}}},{"name":"QRAB_IMAGE","value":image}],

            "resources":GuestSize::of(vm).container_resources(),
            "resizePolicy":[{"resourceName":"cpu","restartPolicy":"NotRequired"},{"resourceName":"memory","restartPolicy":"NotRequired"}],
            "securityContext":security,"terminationMessagePolicy":"FallbackToLogsOnError",
            "volumeMounts":[{"name":"config","mountPath":"/etc/qrab","readOnly":true},{"name":"state","mountPath":"/var/lib/qrab"},{"name":"runtime","mountPath":"/run/qrab"},{"name":"tmp","mountPath":"/tmp"},{"name":"control","mountPath":"/run/qrab-control"}],
            // Live semantics: a paused VM stays reachable so it can be resumed.
            "startupProbe":{"exec":{"command":probe},"periodSeconds":1,"failureThreshold":90,"timeoutSeconds":2},
            "readinessProbe":{"exec":{"command":probe},"periodSeconds":2,"failureThreshold":3,"timeoutSeconds":2},
            "livenessProbe":{"exec":{"command":probe},"periodSeconds":5,"failureThreshold":3,"timeoutSeconds":2}}],
        "volumes":[{"name":"config","configMap":{"name":config_name}},{"name":"state","persistentVolumeClaim":{"claimName":incarnation.state_claim}},{"name":"runtime","emptyDir":{"medium":"Memory","sizeLimit":"64Mi"}},{"name":"tmp","emptyDir":{"medium":"Memory","sizeLimit":"64Mi"}},{"name":"control","emptyDir":{"medium":"Memory","sizeLimit":"1Mi"}}]
    }});
    for (claim, volume, mount_path, variable) in [
        (
            vm.spec.media_volume_claim.as_ref(),
            "media-catalog",
            "/var/lib/qrab-media",
            "QRAB_MEDIA_ROOT",
        ),
        (
            vm.spec.firmware_catalog_volume_claim.as_ref(),
            "firmware-catalog",
            "/var/lib/qrab-firmware",
            "QRAB_FIRMWARE_ROOT",
        ),
    ] {
        if let Some(claim) = claim {
            pod["spec"]["volumes"].as_array_mut().unwrap().push(
                json!({"name":volume,"persistentVolumeClaim":{"claimName":claim,"readOnly":true}}),
            );
            pod["spec"]["containers"][0]["volumeMounts"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":volume,"mountPath":mount_path,"readOnly":true}));
            pod["spec"]["containers"][0]["env"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":variable,"value":mount_path}));
        }
    }
    if let Some(node) = &incarnation.node {
        pod["spec"]["nodeSelector"] = json!({"kubernetes.io/hostname":node});
    }
    #[cfg(feature = "node-agent")]
    if vm.spec.accelerator == Accelerator::Kvm {
        pod["spec"]["nodeSelector"][KVM_NODE_LABEL] = json!("true");
    }
    #[cfg(feature = "node-agent")]
    // qrab-node-agent's socket: a KVM VM's /dev/kvm descriptor and every
    // guest NIC's tap queues come through it.
    if vm.spec.accelerator == Accelerator::Kvm || !vm.spec.nics.is_empty() {
        let (volume, mount) = node_agent_socket();
        pod["spec"]["volumes"]
            .as_array_mut()
            .expect("volumes")
            .push(volume);
        pod["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .expect("mounts")
            .push(mount);
    }
    if !vm.spec.iscsi_disks.is_empty()
        || !vm.spec.disks.is_empty()
        || vm
            .metadata
            .finalizers
            .iter()
            .flatten()
            .any(|f| f == "qrab.dev/iscsi-state")
    {
        pod["metadata"]["finalizers"] = json!(["qrab.dev/iscsi-drain"]);
        pod["spec"]["schedulingGates"] = json!([{"name":"qrab.dev/iscsi-owner"}]);
    }
    for disk in &vm.spec.iscsi_disks {
        let volume = format!("iscsi-auth-{}", disk.id);
        pod["spec"]["volumes"].as_array_mut().expect("volumes").push(json!({"name":volume,"secret":{"secretName":disk.password_secret.name,"defaultMode":288,"items":[{"key":disk.password_secret.key,"path":"password","mode":288}]}}));
        pod["spec"]["containers"][0]["volumeMounts"].as_array_mut().expect("mounts").push(json!({"name":volume,"mountPath":format!("/run/qrab-auth/{}",disk.id),"readOnly":true}));
    }
    // Each CSI disk claim is mapped as a raw block device; the manager hands
    // it to QEMU as a host_device.
    for disk in &provisioned.block {
        let mut volume =
            json!({"name":disk.volume(),"persistentVolumeClaim":{"claimName":disk.claim}});
        if disk.read_only {
            volume["persistentVolumeClaim"]["readOnly"] = json!(true);
        }
        pod["spec"]["volumes"]
            .as_array_mut()
            .expect("volumes")
            .push(volume);
        let manager = &mut pod["spec"]["containers"][0];
        if manager.get("volumeDevices").is_none() {
            manager["volumeDevices"] = json!([]);
        }
        manager["volumeDevices"]
            .as_array_mut()
            .expect("devices")
            .push(json!({"name":disk.volume(),"devicePath":disk.device_path()}));
    }
    // The kubelet refreshes these limit files on resize, before the cgroup;
    // the manager waits for the cgroup itself before growing the guest.
    pod["spec"]["volumes"].as_array_mut().expect("volumes").push(json!({"name":"size","downwardAPI":{"defaultMode":292,"items":[
        {"path":"cpu_limit_millis","resourceFieldRef":{"containerName":"manager","resource":"limits.cpu","divisor":"1m"}},
        {"path":"memory_limit_mib","resourceFieldRef":{"containerName":"manager","resource":"limits.memory","divisor":"1Mi"}}]}}));
    // Online disk growth: the operator grows the LUN, then this annotation;
    // the kubelet refreshes the file and the manager calls block_resize.
    if !provisioned.is_empty() {
        pod["spec"]["volumes"].as_array_mut().expect("volumes").last_mut().expect("size volume")["downwardAPI"]["items"]
            .as_array_mut()
            .expect("items")
            .push(json!({"path":"disk_capacity","fieldRef":{"fieldPath":format!("metadata.annotations['{DISK_CAPACITY}']")}}));
    }
    pod["spec"]["containers"][0]["volumeMounts"]
        .as_array_mut()
        .expect("mounts")
        .push(json!({"name":"size","mountPath":SIZE_DIR,"readOnly":true}));
    pod["metadata"]["annotations"] = json!({DEFAULT_CONTAINER: "manager"});
    // In-place resizes change only container resources, never the template.
    let mut template = pod.clone();
    template["spec"]["containers"][0]
        .as_object_mut()
        .expect("container")
        .remove("resources");
    let identity = json!({"pod":template,"config":boot_identity(&config_data)?,"restartNonce":vm.spec.restart_nonce});
    let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity)?));
    let annotations = pod["metadata"]["annotations"]
        .as_object_mut()
        .expect("annotations");
    annotations.insert(HASH.into(), json!(hash));
    annotations.insert(BOOT_SIZE.into(), json!(serde_json::to_string(&boot)?));
    if !provisioned.is_empty() {
        pod["metadata"]["annotations"][DISK_CAPACITY] = json!(disk_capacity(provisioned));
    }
    Ok(Desired {
        config: config_map,
        pod: serde_json::from_value(pod)?,
        hash,
        boot,
        maximum,
    })
}

/// Whether the operator renders a read-only mount of the volume `name`.
fn read_only_volume(name: &str) -> bool {
    #[cfg(feature = "node-agent")]
    if name == NODE_AGENT_VOLUME {
        return true;
    }
    matches!(
        name,
        "config" | "size" | "media-catalog" | "firmware-catalog"
    ) || name.starts_with("iscsi-auth-")
}

pub fn pod_matches(actual: &Pod, desired: &Desired) -> bool {
    let Some(spec) = &actual.spec else {
        return false;
    };
    let desired_init = desired
        .pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .map_or(0, Vec::len);
    // Declared sidecars are compared field by field below; nothing else may run.
    if spec.init_containers.as_ref().map_or(0, Vec::len) != desired_init
        || spec
            .ephemeral_containers
            .as_ref()
            .is_some_and(|v| !v.is_empty())
        || spec
            .image_pull_secrets
            .as_ref()
            .is_some_and(|v| !v.is_empty())
    {
        return false;
    }
    let desired_spec = desired.pod.spec.as_ref();
    // Raw block devices are exactly the rendered CSI disks of that container.
    let devices = |name: &str| {
        desired_spec
            .into_iter()
            .flat_map(|s| {
                s.containers
                    .iter()
                    .chain(s.init_containers.iter().flatten())
            })
            .find(|c| c.name == name)
            .and_then(|c| c.volume_devices.clone())
            .unwrap_or_default()
    };
    for container in spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten())
    {
        if container.env_from.as_ref().is_some_and(|v| !v.is_empty())
            || container.volume_devices.clone().unwrap_or_default() != devices(&container.name)
        {
            return false;
        }
        for mount in container.volume_mounts.iter().flatten() {
            if mount.sub_path.as_ref().is_some_and(|v| !v.is_empty())
                || mount.sub_path_expr.as_ref().is_some_and(|v| !v.is_empty())
                || (!read_only_volume(&mount.name) && mount.read_only.unwrap_or(false))
                || mount
                    .mount_propagation
                    .as_ref()
                    .is_some_and(|v| v != "None")
            {
                return false;
            }
        }
    }
    if spec.volumes.iter().flatten().any(|v| {
        v.name != "media-catalog"
            && v.name != "firmware-catalog"
            && v.persistent_volume_claim
                .as_ref()
                .is_some_and(|v| v.read_only.unwrap_or(false))
            // A read-only CSI disk claim, exactly as rendered.
            && !desired_spec
                .and_then(|s| s.volumes.as_ref())
                .is_some_and(|volumes| volumes.contains(v))
    }) {
        return false;
    }
    let mut actual_spec = serde_json::to_value(&actual.spec).expect("Pod serializes");
    let mut desired_spec = serde_json::to_value(&desired.pod.spec).expect("Pod serializes");
    for spec in [&mut actual_spec, &mut desired_spec] {
        // Container resources are reconciled in place by `plan_resize`.
        for container in spec
            .get_mut("containers")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(container) = container.as_object_mut() {
                container.remove("resources");
            }
        }
        if let Some(gates) = spec
            .get_mut("schedulingGates")
            .and_then(Value::as_array_mut)
        {
            gates.retain(|gate| {
                gate.get("name").and_then(Value::as_str) != Some("qrab.dev/iscsi-owner")
            });
            if gates.is_empty() {
                spec.as_object_mut()
                    .expect("spec object")
                    .remove("schedulingGates");
            }
        }
    }
    // These Go PodSpec bool fields use omitempty; absent means false. Do not
    // apply this normalization to pointer booleans such as token mounting.
    for field in ["hostNetwork", "hostPID", "hostIPC"] {
        if actual_spec.get(field).is_none_or(Value::is_null) {
            actual_spec[field] = Value::Bool(false);
        }
    }
    actual.annotations().get(HASH) == Some(&desired.hash)
        && desired
            .pod
            .labels()
            .iter()
            .all(|(k, v)| actual.labels().get(k) == Some(v))
        && contains(&actual_spec, &desired_spec)
}

pub fn data(config: &ConfigMap) -> BTreeMap<String, String> {
    config.data.clone().unwrap_or_default()
}
