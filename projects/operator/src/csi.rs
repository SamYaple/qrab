//! The default disk backend: one `volumeMode: Block` PersistentVolumeClaim
//! per `spec.disks` entry, provisioned by any CSI driver.
//!
//! The claim `<vm>-disk-<id>` is controller-owned by the VM, so it is
//! garbage collected with the VM and its data then follows the StorageClass
//! reclaim policy. A disk dropped from `spec.disks` keeps its claim, so
//! re-adding the ID reattaches the same data. Growth raises the claim's
//! storage request (never lowers it); the driver's resize progress and errors
//! are reported in the disk's status. A base image is cloned through the
//! claim's `dataSource` from the exact source its BaseImage
//! `<name>-g<generation>` recorded (the importer's VolumeSnapshot or block
//! PVC `image-<name>-g<generation>`); without a BaseImage for that generation,
//! from an administrator's VolumeSnapshot, else block PVC, of that name.
use crate::{
    Error, Result,
    api::{BaseImage, DiskStatus, ProvisionedDisk, VirtualMachine},
    image::{self, BaseImage as ImageResource, CloneSource, CloneSourceKind, ImagePhase},
};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::{
    Api, Resource, ResourceExt,
    api::{DynamicObject, Patch, PatchParams, PostParams},
    core::{ApiResource, GroupVersionKind},
};
use serde_json::{Value, json};

/// `DiskStatus.backend` of a CSI disk.
pub const BACKEND: &str = "csi";
pub const VM_LABEL: &str = "qrab.dev/vm";
pub const DISK_LABEL: &str = "qrab.dev/disk";
const COMPONENT: &str = "vm-disk";
/// VM status reason of a base image without a usable clone source.
pub const BASE_IMAGE_UNRESOLVED: &str = "BaseImageUnresolved";
/// VM status reason of a base image whose BaseImage generation is retired.
pub const BASE_IMAGE_RETIRED: &str = "BaseImageRetired";
/// VM status reason of a base image whose BaseImage is not sealed yet.
pub const BASE_IMAGE_NOT_READY: &str = "BaseImageNotReady";
/// VM status reason of a disk claim whose volume is gone.
pub const CLAIM_LOST: &str = "DiskClaimLost";

/// Access mode of new disk claims (`QRAB_DISK_ACCESS_MODE`). Live migration
/// needs `ReadWriteMany`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessMode {
    #[default]
    ReadWriteOnce,
    ReadWriteOncePod,
    ReadWriteMany,
}

impl AccessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadWriteOnce => "ReadWriteOnce",
            Self::ReadWriteOncePod => "ReadWriteOncePod",
            Self::ReadWriteMany => "ReadWriteMany",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::ReadWriteOnce,
            Self::ReadWriteOncePod,
            Self::ReadWriteMany,
        ]
        .into_iter()
        .find(|mode| mode.as_str() == value)
    }
}

/// Operator configuration of the CSI backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CsiSettings {
    /// `QRAB_DISK_STORAGE_CLASS`; `None` uses the cluster's default class.
    pub storage_class: Option<String>,
    pub access_mode: AccessMode,
}

/// A disk claim the Pod renderer may attach as a raw block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAttached {
    pub id: String,
    pub claim: String,
    /// The bound volume's capacity; 0 until the claim is bound.
    pub capacity_bytes: u64,
    pub read_only: bool,
    pub boot_index: Option<u32>,
}

impl BlockAttached {
    /// Where the kubelet maps the volume in the manager container.
    pub fn device_path(&self) -> String {
        format!("/dev/qrab/disk-{}", self.id)
    }

    pub fn volume(&self) -> String {
        format!("disk-{}", self.id)
    }
}

pub fn claim_name(vm: &str, disk: &str) -> String {
    format!("{vm}-disk-{disk}")
}

/// The VolumeSnapshot or PVC a base-image generation is cloned from.
pub fn image_source_name(image: &BaseImage) -> String {
    image::source_name(&image.name, image.generation)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Snapshot(String),
    Claim(String),
}

impl Source {
    fn data_source(&self) -> Value {
        match self {
            Self::Snapshot(name) => {
                json!({"apiGroup":"snapshot.storage.k8s.io","kind":"VolumeSnapshot","name":name})
            }
            Self::Claim(name) => json!({"kind":"PersistentVolumeClaim","name":name}),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Ready(BlockAttached),
    /// Not attachable yet; retry later without touching a running Pod.
    Wait(String),
    /// Cannot proceed until an administrator acts; the VM is Blocked.
    Refused {
        reason: &'static str,
        message: String,
    },
}

/// Claim and snapshot access (Kubernetes in production).
#[async_trait::async_trait]
pub trait ClaimStore: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<PersistentVolumeClaim>>;
    /// `None` when a claim of that name already exists.
    async fn create(&self, claim: &PersistentVolumeClaim) -> Result<Option<PersistentVolumeClaim>>;
    /// Raise the storage request of exactly this claim revision.
    async fn grow(
        &self,
        claim: &PersistentVolumeClaim,
        size_bytes: u64,
    ) -> Result<PersistentVolumeClaim>;
    /// A `snapshot.storage.k8s.io/v1` VolumeSnapshot, when the API and the
    /// object exist.
    async fn snapshot(&self, name: &str) -> Result<Option<Value>>;
    /// The BaseImage `<image>-g<generation>`, when its CRD and the object exist.
    async fn base_image(&self, name: &str) -> Result<Option<ImageResource>>;
}

pub struct KubeClaims {
    pub claims: Api<PersistentVolumeClaim>,
    pub snapshots: Api<DynamicObject>,
    pub images: Api<ImageResource>,
}

impl KubeClaims {
    pub fn new(client: kube::Client, namespace: &str) -> Self {
        let snapshot = ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("snapshot.storage.k8s.io", "v1", "VolumeSnapshot"),
            "volumesnapshots",
        );
        Self {
            claims: Api::namespaced(client.clone(), namespace),
            snapshots: Api::namespaced_with(client.clone(), namespace, &snapshot),
            images: Api::namespaced(client, namespace),
        }
    }
}

#[async_trait::async_trait]
impl ClaimStore for KubeClaims {
    async fn get(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
        Ok(self.claims.get_opt(name).await?)
    }

    async fn create(&self, claim: &PersistentVolumeClaim) -> Result<Option<PersistentVolumeClaim>> {
        match self.claims.create(&PostParams::default(), claim).await {
            Ok(created) => Ok(Some(created)),
            Err(kube::Error::Api(status)) if status.code == 409 => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn grow(
        &self,
        claim: &PersistentVolumeClaim,
        size_bytes: u64,
    ) -> Result<PersistentVolumeClaim> {
        let patch = json!({
            "metadata": {"uid": claim.uid(), "resourceVersion": claim.resource_version()},
            "spec": {"resources": {"requests": {"storage": size_bytes.to_string()}}},
        });
        Ok(self
            .claims
            .patch(
                &claim.name_any(),
                &PatchParams::default(),
                &Patch::Merge(patch),
            )
            .await?)
    }

    async fn snapshot(&self, name: &str) -> Result<Option<Value>> {
        // A cluster without the snapshot API answers 404 like a missing object.
        Ok(match self.snapshots.get_opt(name).await? {
            Some(object) => Some(serde_json::to_value(object)?),
            None => None,
        })
    }

    async fn base_image(&self, name: &str) -> Result<Option<ImageResource>> {
        // Without the BaseImage CRD the API answers 404 like a missing object.
        Ok(self.images.get_opt(name).await?)
    }
}

/// Bytes of a Kubernetes quantity such as `64Mi`, `1G` or `67108864`.
///
/// ```
/// use qrab_operator::csi::quantity_bytes;
/// assert_eq!(quantity_bytes("64Mi"), Some(64 << 20));
/// assert_eq!(quantity_bytes("1G"), Some(1_000_000_000));
/// assert_eq!(quantity_bytes("1.5Gi"), Some(3 << 29));
/// assert_eq!(quantity_bytes("67108864"), Some(67108864));
/// assert_eq!(quantity_bytes("1e3"), Some(1000));
/// assert_eq!(quantity_bytes("10m"), None);
/// assert_eq!(quantity_bytes("-1"), None);
/// ```
pub fn quantity_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let multiplier: u128 = match suffix {
        "" => 1,
        "Ki" => 1 << 10,
        "Mi" => 1 << 20,
        "Gi" => 1 << 30,
        "Ti" => 1 << 40,
        "Pi" => 1 << 50,
        "Ei" => 1 << 60,
        "k" => 1_000,
        "M" => 1_000_000,
        "G" => 1_000_000_000,
        "T" => 1_000_000_000_000,
        "P" => 1_000_000_000_000_000,
        "E" => 1_000_000_000_000_000_000,
        exponent => {
            let power: u32 = exponent
                .strip_prefix(['e', 'E'])?
                .parse()
                .ok()
                .filter(|p| *p <= 18)?;
            10u128.pow(power)
        }
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty() || fraction.len() > 18 {
        return None;
    }
    let whole: u128 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let scale = 10u128.pow(fraction.len() as u32);
    let fraction: u128 = if fraction.is_empty() {
        0
    } else {
        fraction.parse().ok()?
    };
    let bytes = whole.checked_mul(multiplier)? + fraction.checked_mul(multiplier)?.div_ceil(scale);
    u64::try_from(bytes).ok()
}

fn storage(
    map: Option<
        &std::collections::BTreeMap<
            String,
            k8s_openapi::apimachinery::pkg::api::resource::Quantity,
        >,
    >,
) -> Option<u64> {
    map?.get("storage").and_then(|q| quantity_bytes(&q.0))
}

/// The claim `converge` creates for a disk; nothing else is ever adopted.
pub fn render_claim(
    vm: &VirtualMachine,
    settings: &CsiSettings,
    disk: &ProvisionedDisk,
    source: Option<&Source>,
) -> Result<PersistentVolumeClaim> {
    let uid = vm
        .uid()
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))?;
    let mut owner = vm
        .controller_owner_ref(&())
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))?;
    // Background GC needs no delete/finalizer authority on the parent CR.
    owner.block_owner_deletion = Some(false);
    let name = vm.name_any();
    let mut claim = json!({
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": {
            "name": claim_name(&name, &disk.id),
            "namespace": vm.namespace(),
            "labels": {
                "app.kubernetes.io/name": "qrab",
                "app.kubernetes.io/component": COMPONENT,
                "app.kubernetes.io/instance": name,
                "qrab.dev/owner-uid": uid,
                VM_LABEL: name,
                DISK_LABEL: disk.id,
            },
            "ownerReferences": [owner],
        },
        "spec": {
            "accessModes": [settings.access_mode.as_str()],
            "volumeMode": "Block",
            "resources": {"requests": {"storage": disk.size_bytes.to_string()}},
        },
    });
    if let Some(class) = &settings.storage_class {
        claim["spec"]["storageClassName"] = json!(class);
    }
    if let Some(source) = source {
        claim["spec"]["dataSource"] = source.data_source();
    }
    Ok(serde_json::from_value(claim)?)
}

fn deleting(object: &Value) -> bool {
    !object["metadata"]["deletionTimestamp"].is_null()
}

/// Why a base image cannot be cloned: a VM status reason and message.
type Refusal = (&'static str, String);

fn unresolved(message: String) -> Refusal {
    (BASE_IMAGE_UNRESOLVED, message)
}

/// A usable VolumeSnapshot source: ready, at most `size_bytes`, and the
/// `uid` incarnation when one is recorded.
fn usable_snapshot(
    snapshot: &Value,
    image: &BaseImage,
    uid: Option<&str>,
    size_bytes: u64,
) -> std::result::Result<Source, Refusal> {
    let name = image_source_name(image);
    if uid.is_some_and(|uid| snapshot["metadata"]["uid"].as_str() != Some(uid)) {
        return Err(unresolved(format!(
            "VolumeSnapshot {name} is not the one BaseImage {}-g{} recorded",
            image.name, image.generation
        )));
    }
    if deleting(snapshot) || snapshot["status"]["readyToUse"] != json!(true) {
        return Err(unresolved(format!(
            "VolumeSnapshot {name} for base image {}/{} is not ready to use",
            image.name, image.generation
        )));
    }
    let restore = snapshot["status"]["restoreSize"]
        .as_str()
        .and_then(quantity_bytes)
        .unwrap_or(0);
    if restore > size_bytes {
        return Err(unresolved(format!(
            "base image source {name} holds {restore} bytes, more than the disk's sizeBytes {size_bytes}"
        )));
    }
    Ok(Source::Snapshot(name))
}

/// A usable block PVC source, as [`usable_snapshot`].
fn usable_claim(
    claim: &PersistentVolumeClaim,
    image: &BaseImage,
    uid: Option<&str>,
    size_bytes: u64,
) -> std::result::Result<Source, Refusal> {
    let name = image_source_name(image);
    if uid.is_some_and(|uid| claim.metadata.uid.as_deref() != Some(uid)) {
        return Err(unresolved(format!(
            "PersistentVolumeClaim {name} is not the one BaseImage {}-g{} recorded",
            image.name, image.generation
        )));
    }
    let spec = claim.spec.as_ref();
    let status = claim.status.as_ref();
    if claim.metadata.deletion_timestamp.is_some()
        || spec.and_then(|s| s.volume_mode.as_deref()) != Some("Block")
        || status.and_then(|s| s.phase.as_deref()) != Some("Bound")
    {
        return Err(unresolved(format!(
            "PersistentVolumeClaim {name} for base image {}/{} must be a Bound volumeMode Block claim",
            image.name, image.generation
        )));
    }
    let capacity = storage(status.and_then(|s| s.capacity.as_ref())).unwrap_or(0);
    if capacity > size_bytes {
        return Err(unresolved(format!(
            "base image source {name} holds {capacity} bytes, more than the disk's sizeBytes {size_bytes}"
        )));
    }
    Ok(Source::Claim(name))
}

/// The clone source a BaseImage recorded for this generation, or why the
/// generation cannot be cloned (retired, not sealed, source changed).
async fn recorded(
    store: &dyn ClaimStore,
    resource: &ImageResource,
    image: &BaseImage,
    size_bytes: u64,
) -> Result<std::result::Result<Source, Refusal>> {
    let generation = format!("{}-g{}", image.name, image.generation);
    if resource.spec.image != image.name || resource.spec.generation != image.generation {
        return Ok(Err(unresolved(format!(
            "BaseImage {generation} describes another image generation"
        ))));
    }
    if resource.spec.retired || resource.phase() == ImagePhase::Retired {
        return Ok(Err((
            BASE_IMAGE_RETIRED,
            format!(
                "BaseImage {generation} is retired: new disks cannot clone it; choose a newer generation"
            ),
        )));
    }
    let source = resource.status.as_ref().and_then(|s| s.source.as_ref());
    let (Some(CloneSource { kind, name, uid }), ImagePhase::Sealed, None) = (
        source,
        resource.phase(),
        resource.metadata.deletion_timestamp.as_ref(),
    ) else {
        return Ok(Err((
            BASE_IMAGE_NOT_READY,
            format!(
                "BaseImage {generation} is {} without a recorded CSI clone source; wait for the image importer to seal it",
                resource.phase().as_str()
            ),
        )));
    };
    if *name != image_source_name(image) {
        return Ok(Err(unresolved(format!(
            "BaseImage {generation} records the clone source {name}, not {}",
            image_source_name(image)
        ))));
    }
    let missing = || {
        unresolved(format!(
            "the {kind:?} {name} that BaseImage {generation} recorded is gone"
        ))
    };
    Ok(match kind {
        CloneSourceKind::VolumeSnapshot => match store.snapshot(name).await? {
            Some(snapshot) => usable_snapshot(&snapshot, image, Some(uid), size_bytes),
            None => Err(missing()),
        },
        CloneSourceKind::PersistentVolumeClaim => match store.get(name).await? {
            Some(claim) => usable_claim(&claim, image, Some(uid), size_bytes),
            None => Err(missing()),
        },
    })
}

/// The clone source of a base-image generation, or why there is none. A
/// BaseImage for the generation decides; only without one is an
/// administrator's VolumeSnapshot, else block PVC, of the source name used.
async fn resolve(
    store: &dyn ClaimStore,
    image: &BaseImage,
    size_bytes: u64,
) -> Result<std::result::Result<Source, Refusal>> {
    let generation = format!("{}-g{}", image.name, image.generation);
    if let Some(resource) = store.base_image(&generation).await? {
        return recorded(store, &resource, image, size_bytes).await;
    }
    let name = image_source_name(image);
    if let Some(snapshot) = store.snapshot(&name).await? {
        return Ok(usable_snapshot(&snapshot, image, None, size_bytes));
    }
    if let Some(claim) = store.get(&name).await? {
        return Ok(usable_claim(&claim, image, None, size_bytes));
    }
    Ok(Err(unresolved(format!(
        "base image {}/{} has no BaseImage {generation}, VolumeSnapshot or PersistentVolumeClaim {name} in this namespace to clone",
        image.name, image.generation
    ))))
}

/// An existing claim must be this VM's claim for this disk, created from
/// the same base image.
fn verify(
    vm: &VirtualMachine,
    disk: &ProvisionedDisk,
    claim: &PersistentVolumeClaim,
) -> Result<()> {
    let name = claim.name_any();
    if !crate::meta::owned(claim, vm)
        || claim.labels().get("qrab.dev/owner-uid") != vm.uid().as_ref()
        || claim.labels().get(DISK_LABEL) != Some(&disk.id)
    {
        return Err(Error::Ownership(format!(
            "PersistentVolumeClaim {name} is not this VM's disk {}; refusing to adopt it",
            disk.id
        )));
    }
    let spec = claim.spec.as_ref();
    if spec.and_then(|s| s.volume_mode.as_deref()) != Some("Block") {
        return Err(Error::Invalid(format!(
            "disk {} claim {name} is not a volumeMode Block claim",
            disk.id
        )));
    }
    let actual = spec
        .and_then(|s| s.data_source.as_ref())
        .map(|d| d.name.as_str());
    let wanted = disk.base_image.as_ref().map(image_source_name);
    if actual != wanted.as_deref() {
        return Err(Error::Invalid(format!(
            "disk {} already exists with another base image; use a new disk id",
            disk.id
        )));
    }
    Ok(())
}

/// The disk's status from its claim, including the driver's resize state.
pub fn observe(disk: &ProvisionedDisk, claim: &PersistentVolumeClaim) -> DiskStatus {
    let status = claim.status.as_ref();
    let capacity = storage(status.and_then(|s| s.capacity.as_ref())).unwrap_or(0);
    let conditions = status.and_then(|s| s.conditions.as_ref());
    let condition = |suffix: &str| {
        conditions
            .into_iter()
            .flatten()
            .find(|c| c.type_.ends_with(suffix) && c.status == "True")
    };
    let allocated = status
        .and_then(|s| s.allocated_resource_statuses.as_ref())
        .and_then(|s| s.get("storage"))
        .map(String::as_str);
    let mut message = None;
    let phase = match status.and_then(|s| s.phase.as_deref()) {
        Some("Bound") => {
            if let Some(error) = condition("ResizeError") {
                message = Some(error.message.clone().unwrap_or_else(|| error.type_.clone()));
                "ResizeFailed"
            } else if let Some(infeasible) = allocated.filter(|a| a.ends_with("Infeasible")) {
                message = Some(infeasible.to_owned());
                "ResizeFailed"
            } else if capacity < disk.size_bytes
                || allocated.is_some()
                || condition("Resizing").is_some()
                || condition("FileSystemResizePending").is_some()
            {
                message = condition("Resizing")
                    .or_else(|| condition("FileSystemResizePending"))
                    .and_then(|c| c.message.clone())
                    .or_else(|| allocated.map(str::to_owned));
                "Resizing"
            } else {
                "Bound"
            }
        }
        Some("Lost") => "Lost",
        _ => "Pending",
    };
    DiskStatus {
        id: disk.id.clone(),
        capacity_bytes: capacity,
        generation: 0,
        phase: phase.into(),
        backend: Some(BACKEND.into()),
        message: message.filter(|m| !m.is_empty()),
    }
}

/// Create or adopt the disk's claim and grow it to `sizeBytes`.
pub async fn converge(
    store: &dyn ClaimStore,
    settings: &CsiSettings,
    vm: &VirtualMachine,
    disk: &ProvisionedDisk,
) -> Result<(Step, DiskStatus)> {
    let id = disk.id.as_str();
    let name = claim_name(&vm.name_any(), id);
    let pending = |message: Option<String>| DiskStatus {
        id: id.into(),
        phase: "Pending".into(),
        backend: Some(BACKEND.into()),
        message,
        ..Default::default()
    };
    let mut claim = match store.get(&name).await? {
        Some(claim) => claim,
        None => {
            let source = match &disk.base_image {
                None => None,
                Some(image) => match resolve(store, image, disk.size_bytes).await? {
                    Ok(source) => Some(source),
                    Err((reason, message)) => {
                        return Ok((
                            Step::Refused {
                                reason,
                                message: format!("disk {id}: {message}"),
                            },
                            pending(Some(message)),
                        ));
                    }
                },
            };
            let rendered = render_claim(vm, settings, disk, source.as_ref())?;
            match store.create(&rendered).await? {
                Some(created) => created,
                None => {
                    return Ok((
                        Step::Wait(format!("disk {id} claim {name} appeared concurrently")),
                        pending(None),
                    ));
                }
            }
        }
    };
    verify(vm, disk, &claim)?;
    if claim.metadata.deletion_timestamp.is_some() {
        return Ok((
            Step::Wait(format!("disk {id} claim {name} is being deleted")),
            observe(disk, &claim),
        ));
    }
    let requested = storage(
        claim
            .spec
            .as_ref()
            .and_then(|s| s.resources.as_ref())
            .and_then(|r| r.requests.as_ref()),
    )
    .ok_or_else(|| Error::Invalid(format!("disk {id} claim {name} has no storage request")))?;
    if requested > disk.size_bytes {
        return Err(Error::Invalid(format!(
            "disk {id} requests {requested} bytes; sizeBytes may only grow"
        )));
    }
    if requested < disk.size_bytes {
        claim = store.grow(&claim, disk.size_bytes).await?;
    }
    let status = observe(disk, &claim);
    if status.phase == "Lost" {
        return Ok((
            Step::Refused {
                reason: CLAIM_LOST,
                message: format!("disk {id} claim {name} lost its volume"),
            },
            status,
        ));
    }
    // An unbound claim is attachable: WaitForFirstConsumer classes bind it
    // only once the VM Pod that uses it is scheduled.
    Ok((
        Step::Ready(BlockAttached {
            id: id.into(),
            claim: name,
            capacity_bytes: status.capacity_bytes,
            read_only: disk.read_only,
            boot_index: disk.boot_index,
        }),
        status,
    ))
}

/// True when Kubernetes' volume lifecycle, not another backend's fence,
/// releases every native disk of this VM: all its disks are CSI claims.
pub fn self_releasing(vm: &VirtualMachine) -> bool {
    vm.spec.iscsi_disks.is_empty()
        && !vm.spec.disks.is_empty()
        && vm
            .status
            .iter()
            .flat_map(|s| s.disks.iter())
            .all(|d| d.backend.as_deref() == Some(BACKEND))
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::{collections::BTreeMap, sync::Mutex};

    #[derive(Default)]
    pub struct FakeClaims {
        pub claims: Mutex<BTreeMap<String, PersistentVolumeClaim>>,
        pub snapshots: Mutex<BTreeMap<String, Value>>,
        pub images: Mutex<BTreeMap<String, ImageResource>>,
        pub calls: Mutex<Vec<String>>,
    }

    impl FakeClaims {
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        pub fn claim(&self, name: &str) -> Option<PersistentVolumeClaim> {
            self.claims.lock().unwrap().get(name).cloned()
        }
        pub fn put(&self, claim: Value) {
            let claim: PersistentVolumeClaim = serde_json::from_value(claim).unwrap();
            self.claims.lock().unwrap().insert(claim.name_any(), claim);
        }
        /// What a CSI driver and the PV controller report for a claim.
        pub fn set_status(&self, name: &str, status: Value) {
            let mut claims = self.claims.lock().unwrap();
            let claim = claims.get_mut(name).unwrap();
            claim.status = Some(serde_json::from_value(status).unwrap());
        }
    }

    #[async_trait::async_trait]
    impl ClaimStore for FakeClaims {
        async fn get(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
            Ok(self.claim(name))
        }
        async fn create(
            &self,
            claim: &PersistentVolumeClaim,
        ) -> Result<Option<PersistentVolumeClaim>> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("create {}", claim.name_any()));
            let mut claims = self.claims.lock().unwrap();
            if claims.contains_key(&claim.name_any()) {
                return Ok(None);
            }
            let mut created = claim.clone();
            created.metadata.uid = Some(format!("uid-{}", claim.name_any()));
            created.metadata.resource_version = Some("1".into());
            claims.insert(claim.name_any(), created.clone());
            Ok(Some(created))
        }
        async fn grow(
            &self,
            claim: &PersistentVolumeClaim,
            size_bytes: u64,
        ) -> Result<PersistentVolumeClaim> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("grow {} {size_bytes}", claim.name_any()));
            let mut claims = self.claims.lock().unwrap();
            let stored = claims.get_mut(&claim.name_any()).unwrap();
            stored
                .spec
                .as_mut()
                .unwrap()
                .resources
                .get_or_insert_default()
                .requests
                .get_or_insert_default()
                .insert(
                    "storage".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity(size_bytes.to_string()),
                );
            Ok(stored.clone())
        }
        async fn snapshot(&self, name: &str) -> Result<Option<Value>> {
            Ok(self.snapshots.lock().unwrap().get(name).cloned())
        }
        async fn base_image(&self, name: &str) -> Result<Option<ImageResource>> {
            Ok(self.images.lock().unwrap().get(name).cloned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeClaims;
    use super::*;

    const UID: &str = "e309f751-5dda-4271-a0f4-4454c9527a59";
    const MIB: u64 = 1 << 20;

    fn vm() -> VirtualMachine {
        serde_json::from_value(json!({
            "apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine",
            "metadata":{"name":"vm","namespace":"qrab","uid":UID},
            "spec":{"stateVolumeClaim":"state","disks":[{"id":"root","sizeBytes":67108864}]}
        }))
        .unwrap()
    }

    fn disk(size: u64, image: Option<(&str, u32)>) -> ProvisionedDisk {
        ProvisionedDisk {
            id: "root".into(),
            size_bytes: size,
            base_image: image.map(|(name, generation)| BaseImage {
                name: name.into(),
                generation,
            }),
            read_only: false,
            boot_index: Some(0),
        }
    }

    fn settings() -> CsiSettings {
        CsiSettings {
            storage_class: Some("fast-block".into()),
            access_mode: AccessMode::ReadWriteOnce,
        }
    }

    async fn run(store: &FakeClaims, d: &ProvisionedDisk) -> Result<(Step, DiskStatus)> {
        converge(store, &settings(), &vm(), d).await
    }

    fn bound(store: &FakeClaims, capacity: &str) {
        store.set_status(
            "vm-disk-root",
            json!({"phase":"Bound","accessModes":["ReadWriteOnce"],"capacity":{"storage":capacity}}),
        );
    }

    #[tokio::test]
    async fn a_blank_disk_creates_one_owned_block_claim_and_is_attachable_before_binding() {
        let store = FakeClaims::default();
        let (step, status) = run(&store, &disk(64 * MIB, None)).await.unwrap();
        let Step::Ready(attached) = step else {
            panic!("not ready: {step:?}")
        };
        assert_eq!(
            attached,
            BlockAttached {
                id: "root".into(),
                claim: "vm-disk-root".into(),
                capacity_bytes: 0,
                read_only: false,
                boot_index: Some(0),
            }
        );
        assert_eq!(attached.device_path(), "/dev/qrab/disk-root");
        assert_eq!(status.phase, "Pending");
        assert_eq!(status.backend.as_deref(), Some("csi"));
        let claim = serde_json::to_value(store.claim("vm-disk-root").unwrap()).unwrap();
        assert_eq!(
            claim["spec"],
            json!({"accessModes":["ReadWriteOnce"],"volumeMode":"Block","storageClassName":"fast-block",
                "resources":{"requests":{"storage":"67108864"}}})
        );
        assert_eq!(claim["metadata"]["labels"]["qrab.dev/vm"], "vm");
        assert_eq!(claim["metadata"]["labels"]["qrab.dev/disk"], "root");
        assert_eq!(claim["metadata"]["labels"]["qrab.dev/owner-uid"], UID);
        // Garbage collected with the VM, without delete authority on the CR.
        let owner = &claim["metadata"]["ownerReferences"][0];
        assert_eq!(owner["kind"], "VirtualMachine");
        assert_eq!(owner["uid"], UID);
        assert_eq!(owner["controller"], true);
        assert_eq!(owner["blockOwnerDeletion"], false);
        // No class configured: the cluster default class.
        let default =
            render_claim(&vm(), &CsiSettings::default(), &disk(64 * MIB, None), None).unwrap();
        assert!(default.spec.unwrap().storage_class_name.is_none());
    }

    #[tokio::test]
    async fn an_existing_claim_is_adopted_idempotently_and_reports_its_bound_capacity() {
        let store = FakeClaims::default();
        run(&store, &disk(64 * MIB, None)).await.unwrap();
        bound(&store, "64Mi");
        let (step, status) = run(&store, &disk(64 * MIB, None)).await.unwrap();
        assert!(matches!(step, Step::Ready(ref a) if a.capacity_bytes == 64 * MIB));
        assert_eq!(status.phase, "Bound");
        assert_eq!(status.capacity_bytes, 64 * MIB);
        assert_eq!(status.message, None);
        assert_eq!(store.calls(), ["create vm-disk-root"], "no further writes");
    }

    #[tokio::test]
    async fn a_foreign_claim_with_the_disk_name_is_never_adopted() {
        let store = FakeClaims::default();
        store.put(json!({"metadata":{"name":"vm-disk-root","namespace":"qrab",
            "labels":{"qrab.dev/owner-uid":UID,"qrab.dev/disk":"root"}},
            "spec":{"volumeMode":"Block","resources":{"requests":{"storage":"64Mi"}}}}));
        assert!(matches!(
            run(&store, &disk(64 * MIB, None)).await,
            Err(Error::Ownership(_))
        ));
        let mut other = render_claim(&vm(), &settings(), &disk(64 * MIB, None), None).unwrap();
        other.metadata.owner_references.as_mut().unwrap()[0].uid = "another".into();
        store.put(serde_json::to_value(other).unwrap());
        assert!(matches!(
            run(&store, &disk(64 * MIB, None)).await,
            Err(Error::Ownership(_))
        ));
        assert!(store.calls().is_empty());
    }

    #[tokio::test]
    async fn growth_raises_the_request_reports_resizing_and_shrink_is_refused() {
        let store = FakeClaims::default();
        run(&store, &disk(64 * MIB, None)).await.unwrap();
        bound(&store, "64Mi");
        let (step, status) = run(&store, &disk(128 * MIB, None)).await.unwrap();
        assert_eq!(store.calls().last().unwrap(), "grow vm-disk-root 134217728");
        // The guest keeps the bound size until the driver reports the new one.
        assert!(matches!(step, Step::Ready(ref a) if a.capacity_bytes == 64 * MIB));
        assert_eq!(status.phase, "Resizing");
        store.set_status(
            "vm-disk-root",
            json!({"phase":"Bound","capacity":{"storage":"64Mi"},
                "conditions":[{"type":"ControllerResizeError","status":"True","message":"volume quota exceeded"}]}),
        );
        let (_, status) = run(&store, &disk(128 * MIB, None)).await.unwrap();
        assert_eq!(status.phase, "ResizeFailed");
        assert_eq!(status.message.as_deref(), Some("volume quota exceeded"));
        bound(&store, "128Mi");
        let (step, status) = run(&store, &disk(128 * MIB, None)).await.unwrap();
        assert!(matches!(step, Step::Ready(ref a) if a.capacity_bytes == 128 * MIB));
        assert_eq!(status.phase, "Bound");
        let calls = store.calls().len();
        assert!(matches!(
            run(&store, &disk(64 * MIB, None)).await,
            Err(Error::Invalid(ref m)) if m.contains("may only grow")
        ));
        assert_eq!(store.calls().len(), calls, "a shrink writes nothing");
    }

    #[tokio::test]
    async fn base_images_clone_from_a_ready_snapshot_or_a_bound_block_claim() {
        let store = FakeClaims::default();
        store.snapshots.lock().unwrap().insert(
            "image-debian-g3".into(),
            json!({"metadata":{"name":"image-debian-g3"},"status":{"readyToUse":true,"restoreSize":"32Mi"}}),
        );
        let (step, _) = run(&store, &disk(64 * MIB, Some(("debian", 3))))
            .await
            .unwrap();
        assert!(matches!(step, Step::Ready(_)));
        let claim = store.claim("vm-disk-root").unwrap();
        assert_eq!(
            serde_json::to_value(claim.spec.unwrap().data_source).unwrap(),
            json!({"apiGroup":"snapshot.storage.k8s.io","kind":"VolumeSnapshot","name":"image-debian-g3"})
        );
        // The base image is immutable per disk id.
        assert!(matches!(
            run(&store, &disk(64 * MIB, Some(("debian", 4)))).await,
            Err(Error::Invalid(ref m)) if m.contains("another base image")
        ));
        assert!(matches!(
            run(&store, &disk(64 * MIB, None)).await,
            Err(Error::Invalid(_))
        ));

        let store = FakeClaims::default();
        store.put(
            json!({"metadata":{"name":"image-cirros-g1","namespace":"qrab"},
            "spec":{"volumeMode":"Block","resources":{"requests":{"storage":"32Mi"}}},
            "status":{"phase":"Bound","capacity":{"storage":"32Mi"}}}),
        );
        run(&store, &disk(64 * MIB, Some(("cirros", 1))))
            .await
            .unwrap();
        let claim = store.claim("vm-disk-root").unwrap();
        assert_eq!(
            serde_json::to_value(claim.spec.unwrap().data_source).unwrap(),
            json!({"kind":"PersistentVolumeClaim","name":"image-cirros-g1"})
        );
    }

    #[tokio::test]
    async fn an_unresolvable_base_image_is_refused_without_creating_a_claim() {
        let store = FakeClaims::default();
        let (step, status) = run(&store, &disk(64 * MIB, Some(("missing", 1))))
            .await
            .unwrap();
        assert!(matches!(
            step,
            Step::Refused { reason: BASE_IMAGE_UNRESOLVED, ref message } if message.contains("image-missing-g1")
        ));
        assert_eq!(status.phase, "Pending");
        // Not ready, too big, or not a block claim: refused too.
        store.snapshots.lock().unwrap().insert(
            "image-big-g1".into(),
            json!({"metadata":{"name":"image-big-g1"},"status":{"readyToUse":true,"restoreSize":"1Gi"}}),
        );
        store.snapshots.lock().unwrap().insert(
            "image-new-g1".into(),
            json!({"metadata":{"name":"image-new-g1"},"status":{"readyToUse":false}}),
        );
        store.put(json!({"metadata":{"name":"image-fs-g1","namespace":"qrab"},
            "spec":{"volumeMode":"Filesystem"},"status":{"phase":"Bound","capacity":{"storage":"32Mi"}}}));
        for name in ["big", "new", "fs"] {
            let (step, _) = run(&store, &disk(64 * MIB, Some((name, 1)))).await.unwrap();
            assert!(
                matches!(
                    step,
                    Step::Refused {
                        reason: BASE_IMAGE_UNRESOLVED,
                        ..
                    }
                ),
                "{name}: {step:?}"
            );
        }
        assert!(store.calls().is_empty());
    }

    /// BaseImage `<image>-g<generation>` in `phase`, recording `source`.
    fn resource(
        image: &str,
        generation: u32,
        phase: &str,
        retired: bool,
        source: Option<(&str, &str)>,
    ) -> ImageResource {
        let mut status = json!({"phase": phase});
        if let Some((kind, uid)) = source {
            status["source"] =
                json!({"kind": kind, "name": format!("image-{image}-g{generation}"), "uid": uid});
        }
        serde_json::from_value(json!({
            "apiVersion": "qrab.dev/v1alpha1", "kind": "BaseImage",
            "metadata": {"name": format!("{image}-g{generation}"), "namespace": "qrab", "uid": "bimg-uid"},
            "spec": {"image": image, "generation": generation, "title": "Debian", "os": "debian",
                "version": "13", "retired": retired, "source": {"url": "https://example.org/debian.qcow2",
                "sha256": "7d6355852aeb6dbcd191bcda7cd74f1536cfe5cbf8a10495a7283a8396e4b75b", "format": "qcow2"}},
            "status": status,
        }))
        .unwrap()
    }

    fn put_image(store: &FakeClaims, image: ImageResource) {
        let name = image.metadata.name.clone().unwrap();
        store.images.lock().unwrap().insert(name, image);
    }

    fn refusal(step: &Step) -> (&'static str, &str) {
        match step {
            Step::Refused { reason, message } => (reason, message.as_str()),
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_base_image_resource_decides_and_only_its_recorded_source_is_cloned() {
        let store = FakeClaims::default();
        let snapshot = |uid: &str| {
            json!({"metadata":{"name":"image-debian-g3","uid":uid},
                "status":{"readyToUse":true,"restoreSize":"32Mi"}})
        };
        store
            .snapshots
            .lock()
            .unwrap()
            .insert("image-debian-g3".into(), snapshot("snap-1"));
        let debian = Some(("debian", 3));
        // The importer has not sealed it yet: refused, even though a source
        // of that name exists.
        put_image(&store, resource("debian", 3, "Writing", false, None));
        let (step, status) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        let (reason, message) = refusal(&step);
        assert_eq!(reason, BASE_IMAGE_NOT_READY);
        assert!(message.contains("Writing"), "{message}");
        assert_eq!(status.phase, "Pending");
        // Sealed with another snapshot incarnation recorded: refused.
        put_image(
            &store,
            resource(
                "debian",
                3,
                "Sealed",
                false,
                Some(("VolumeSnapshot", "snap-0")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        assert_eq!(refusal(&step).0, BASE_IMAGE_UNRESOLVED);
        // Retired: refused with its own reason.
        put_image(
            &store,
            resource(
                "debian",
                3,
                "Sealed",
                true,
                Some(("VolumeSnapshot", "snap-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        let (reason, message) = refusal(&step);
        assert_eq!(reason, BASE_IMAGE_RETIRED);
        assert!(message.contains("retired"), "{message}");
        put_image(
            &store,
            resource(
                "debian",
                3,
                "Retired",
                true,
                Some(("VolumeSnapshot", "snap-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        assert_eq!(refusal(&step).0, BASE_IMAGE_RETIRED);
        assert!(store.calls().is_empty(), "no claim for a refused image");
        // Sealed with this exact snapshot: cloned from it.
        put_image(
            &store,
            resource(
                "debian",
                3,
                "Sealed",
                false,
                Some(("VolumeSnapshot", "snap-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        assert!(matches!(step, Step::Ready(_)), "{step:?}");
        let claim = store.claim("vm-disk-root").unwrap();
        assert_eq!(
            serde_json::to_value(claim.spec.unwrap().data_source).unwrap(),
            json!({"apiGroup":"snapshot.storage.k8s.io","kind":"VolumeSnapshot","name":"image-debian-g3"})
        );
        // An existing clone keeps working after its generation is retired.
        put_image(
            &store,
            resource(
                "debian",
                3,
                "Retired",
                true,
                Some(("VolumeSnapshot", "snap-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, debian)).await.unwrap();
        assert!(matches!(step, Step::Ready(_)), "{step:?}");

        // A recorded claim source must be that claim incarnation.
        let store = FakeClaims::default();
        store.put(json!({"metadata":{"name":"image-cirros-g1","namespace":"qrab","uid":"claim-2"},
            "spec":{"volumeMode":"Block"},"status":{"phase":"Bound","capacity":{"storage":"32Mi"}}}));
        put_image(
            &store,
            resource(
                "cirros",
                1,
                "Sealed",
                false,
                Some(("PersistentVolumeClaim", "claim-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, Some(("cirros", 1))))
            .await
            .unwrap();
        let (reason, message) = refusal(&step);
        assert_eq!(reason, BASE_IMAGE_UNRESOLVED);
        assert!(message.contains("not the one"), "{message}");
        put_image(
            &store,
            resource(
                "cirros",
                1,
                "Sealed",
                false,
                Some(("PersistentVolumeClaim", "claim-2")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, Some(("cirros", 1))))
            .await
            .unwrap();
        assert!(matches!(step, Step::Ready(_)), "{step:?}");
        // A recorded source that is gone is refused.
        let store = FakeClaims::default();
        put_image(
            &store,
            resource(
                "cirros",
                1,
                "Sealed",
                false,
                Some(("VolumeSnapshot", "snap-1")),
            ),
        );
        let (step, _) = run(&store, &disk(64 * MIB, Some(("cirros", 1))))
            .await
            .unwrap();
        assert!(refusal(&step).1.contains("gone"));
    }

    #[tokio::test]
    async fn a_claim_being_deleted_waits_and_a_lost_one_is_refused() {
        let store = FakeClaims::default();
        run(&store, &disk(64 * MIB, None)).await.unwrap();
        store.set_status("vm-disk-root", json!({"phase":"Lost"}));
        let (step, status) = run(&store, &disk(64 * MIB, None)).await.unwrap();
        assert!(matches!(
            step,
            Step::Refused {
                reason: CLAIM_LOST,
                ..
            }
        ));
        assert_eq!(status.phase, "Lost");
        let mut claim = store.claim("vm-disk-root").unwrap();
        claim.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
            ));
        store.put(serde_json::to_value(claim).unwrap());
        let (step, _) = run(&store, &disk(64 * MIB, None)).await.unwrap();
        assert!(matches!(step, Step::Wait(ref m) if m.contains("being deleted")));
    }

    #[test]
    fn only_all_csi_vms_are_released_by_kubernetes() {
        let mut vm = vm();
        assert!(self_releasing(&vm));
        vm.status = Some(crate::api::VirtualMachineStatus {
            disks: vec![DiskStatus {
                id: "root".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(
            !self_releasing(&vm),
            "a disk without the CSI backend needs its fence"
        );
        vm.status.as_mut().unwrap().disks[0].backend = Some(BACKEND.into());
        assert!(self_releasing(&vm));
        vm.spec.iscsi_disks = serde_json::from_value(json!([{"id":"data","portal":"192.0.2.1:3260",
            "target":"iqn.2026-11.dev.qrab:qrab.disk.x","username":"u","passwordSecret":{"name":"s"}}]))
        .unwrap();
        assert!(!self_releasing(&vm));
    }
}
