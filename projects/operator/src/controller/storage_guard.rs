//! Keep native storage ownership until the old process has demonstrably exited.
//! A status recovery acknowledgment is an administrator statement that target
//! sessions were hard-fenced and CHAP rotated, never a nonce/timeout substitute.
//! A disk backend that can hard-fence every native disk of a VM performs that
//! fence itself and records the acknowledgment (`DiskBackend` dispatch in
//! `fence_or_block`); its credentials rotate before any re-export. For
//! VMs whose disks are all CSI block claims, Kubernetes' Pod and volume
//! lifecycle is the fence: the acknowledgment follows the old Pod's removal
//! or the termination of all its containers.
use super::delete;
use crate::{
    Error, Result,
    api::VirtualMachine,
    context::Context,
    csi, meta,
    provision::{self, DiskBackend},
    status::{publish, state},
    storage_owner::{
        OWNER_GATE, POD_FINALIZER, VM_FINALIZER, active, has_finalizer, has_owner_gate,
        never_launched, unreleased_uid,
    },
};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api, Resource, ResourceExt,
    api::{ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
pub(super) async fn open_owner_gate(
    vm: &VirtualMachine,
    pods: &Api<Pod>,
    pod: &Pod,
) -> Result<bool> {
    if !has_owner_gate(pod)
        || !vm.spec.running
        || vm.metadata.deletion_timestamp.is_some()
        || pod.metadata.deletion_timestamp.is_some()
        || vm.status.as_ref().and_then(|s| s.pod_uid.as_deref()) != pod.uid().as_deref()
    {
        return Ok(false);
    }
    let gates: Vec<_> = pod
        .spec
        .as_ref()
        .and_then(|s| s.scheduling_gates.as_ref())
        .into_iter()
        .flatten()
        .filter(|g| g.name != OWNER_GATE)
        .cloned()
        .collect();
    pods.patch(&pod.name_any(), &PatchParams::default(), &Patch::Merge(json!({"metadata":{"uid":pod.uid(),"resourceVersion":pod.resource_version()},"spec":{"schedulingGates":gates}}))).await?;
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
enum Exit {
    Clean,
    Active,
    Unknown,
}

fn exit(pod: &Pod) -> Exit {
    if never_launched(pod) {
        return Exit::Clean;
    }
    let Some(spec) = &pod.spec else {
        return Exit::Unknown;
    };
    let Some(status) = &pod.status else {
        return Exit::Unknown;
    };
    if spec.containers.is_empty() {
        return Exit::Unknown;
    }
    let names = spec
        .containers
        .iter()
        .map(|c| c.name.as_str())
        .chain(
            spec.init_containers
                .iter()
                .flatten()
                .map(|c| c.name.as_str()),
        )
        .chain(
            spec.ephemeral_containers
                .iter()
                .flatten()
                .map(|c| c.name.as_str()),
        );
    let statuses: Vec<_> = status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .chain(status.ephemeral_container_statuses.iter().flatten())
        .collect();
    let mut running = false;
    for name in names {
        let Some(container) = statuses.iter().find(|s| s.name == name) else {
            return Exit::Unknown;
        };
        let Some(state) = &container.state else {
            return Exit::Unknown;
        };
        if let Some(done) = &state.terminated {
            if done.exit_code != 0 || done.signal.is_some_and(|n| n != 0) {
                return Exit::Unknown;
            }
        } else if state.running.is_some() || state.waiting.is_some() {
            running = true;
        } else {
            return Exit::Unknown;
        }
    }
    if running { Exit::Active } else { Exit::Clean }
}

fn recovered(vm: &VirtualMachine, uid: &str) -> bool {
    vm.status
        .as_ref()
        .and_then(|s| s.storage_recovery.as_deref())
        == Some(uid)
}
fn released(vm: &VirtualMachine, uid: &str) -> bool {
    vm.status
        .as_ref()
        .and_then(|s| s.storage_released_pod_uid.as_deref())
        == Some(uid)
}

async fn vm_finalizer(vms: &Api<VirtualMachine>, vm: &VirtualMachine, add: bool) -> Result<()> {
    let mut finalizers = vm.finalizers().to_vec();
    finalizers.retain(|s| s != VM_FINALIZER);
    if add {
        finalizers.push(VM_FINALIZER.into());
    }
    vms.patch(&vm.name_any(), &PatchParams::default(), &Patch::Merge(json!({"metadata":{"uid":vm.uid(),"resourceVersion":vm.resource_version(),"finalizers":finalizers}}))).await?;
    Ok(())
}
async fn pod_finalizer(pods: &Api<Pod>, pod: &Pod, add: bool) -> Result<()> {
    let mut finalizers = pod.finalizers().to_vec();
    finalizers.retain(|s| s != POD_FINALIZER);
    if add {
        finalizers.push(POD_FINALIZER.into());
    }
    pods.patch(&pod.name_any(), &PatchParams::default(), &Patch::Merge(json!({"metadata":{"uid":pod.uid(),"resourceVersion":pod.resource_version(),"finalizers":finalizers}}))).await?;
    Ok(())
}
pub(crate) async fn blocked(
    vms: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    message: &str,
) -> Result<Option<Action>> {
    publish(
        vms,
        vm,
        state(vm, pod, "Blocked", false, "StorageFenceRequired", message),
    )
    .await?;
    Ok(Some(Action::requeue(Duration::from_secs(30))))
}
/// Every container of the Pod, sidecars included, reports a terminated state.
fn all_terminated(pod: &Pod) -> bool {
    let Some(spec) = &pod.spec else {
        return false;
    };
    let statuses: Vec<_> = pod
        .status
        .iter()
        .flat_map(|s| {
            s.container_statuses
                .iter()
                .flatten()
                .chain(s.init_container_statuses.iter().flatten())
        })
        .collect();
    !spec.containers.is_empty()
        && spec
            .containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .all(|c| {
                statuses.iter().any(|s| {
                    s.name == c.name && s.state.as_ref().is_some_and(|s| s.terminated.is_some())
                })
            })
}

/// CSI disks after an unclean or unknown loss. Kubernetes removes a Pod only
/// after its kubelet confirmed termination, or after an administrator forced
/// it (a node fenced with the out-of-service taint, deleted, or a forced
/// Pod deletion), and keeps a ReadWriteOnce volume off other nodes until it
/// is unpublished. With the Pod gone or all its containers terminated, no VM
/// process can hold the block device.
async fn kubernetes_released(
    vms: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    uid: &str,
) -> Result<Option<Action>> {
    if pod.is_some_and(|pod| !all_terminated(pod)) {
        publish(
            vms,
            vm,
            state(
                vm,
                pod,
                "Blocked",
                false,
                "VolumeReleasePending",
                "Waiting for Kubernetes to confirm that the old Pod's containers terminated; a Pod on a lost node is released only once the node is fenced (out-of-service taint) or removed",
            ),
        )
        .await?;
        return Ok(Some(Action::requeue(Duration::from_secs(15))));
    }
    let mut status = state(
        vm,
        pod,
        "Stopping",
        false,
        "StorageReleasedByKubernetes",
        "The old Pod's containers terminated or the Pod is gone; Kubernetes releases its CSI disk volumes",
    );
    status.storage_recovery = Some(uid.into());
    publish(vms, vm, status).await?;
    Ok(Some(Action::requeue(Duration::from_secs(1))))
}

/// Unclean or unknown loss: rely on Kubernetes when every disk is a CSI
/// claim, let a backend that can hard-fence every native disk do so,
/// otherwise wait for an administrator.
async fn fence_or_block(
    ctx: &Context,
    vms: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    uid: &str,
    message: &str,
) -> Result<Option<Action>> {
    match &ctx.disks {
        DiskBackend::Csi(_) if csi::self_releasing(vm) => {
            kubernetes_released(vms, vm, pod, uid).await
        }
        DiskBackend::Csi(_) => blocked(vms, vm, pod, message).await,
    }
}
async fn record_release(
    vms: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    uid: &str,
    manual: bool,
) -> Result<Option<Action>> {
    let mut status = state(
        vm,
        pod,
        "Stopping",
        false,
        "StorageReleased",
        if manual {
            "Hard target fencing was acknowledged; CHAP rotates before any re-export"
        } else {
            "All VM containers exited cleanly; QEMU has closed its storage sessions"
        },
    );
    status.storage_released_pod_uid = Some(uid.into());
    // Retain a manual acknowledgment until this Pod is gone. This distinguishes
    // a hard target fence from a stale clean release after an in-place restart.
    if !manual {
        status.storage_recovery = None;
    }
    publish(vms, vm, status).await?;
    // A separate reconcile observes the durable status before finalizer removal.
    Ok(Some(Action::requeue(Duration::from_secs(1))))
}

/// Runs before normal spec validation: deletion must still drain a VM whose
/// newer desired spec is invalid. Returns None only when normal reconcile is safe.
pub(super) async fn reconcile(
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    vms: &Api<VirtualMachine>,
    pods: &Api<Pod>,
    ctx: &Context,
) -> Result<Option<Action>> {
    if !active(vm, pod) {
        return Ok(None);
    }
    let deleting = vm.metadata.deletion_timestamp.is_some();
    if !has_finalizer(vm, VM_FINALIZER) && !deleting {
        vm_finalizer(vms, vm, true).await?;
        return Ok(Some(Action::requeue(Duration::from_secs(1))));
    }
    if let Some(pod) = pod {
        if !meta::owned(pod, vm) {
            return Err(Error::Ownership(
                "storage guard refuses a Pod belonging to another VM UID".into(),
            ));
        }
        if !has_finalizer(pod, POD_FINALIZER) && pod.metadata.deletion_timestamp.is_none() {
            pod_finalizer(pods, pod, true).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(1))));
        }
        let uid = pod
            .uid()
            .ok_or_else(|| Error::Invalid("VM Pod has no UID".into()))?;
        if let Some(old) = unreleased_uid(vm).filter(|old| *old != uid) {
            if recovered(vm, old) {
                return record_release(vms, vm, None, old, true).await;
            }
            return fence_or_block(ctx,vms,vm,None,old,"The previous Pod vanished without a clean storage release; hard-fence the target, rotate CHAP and acknowledge its UID in status.storageRecovery").await;
        }
        if vm.status.as_ref().and_then(|s| s.pod_uid.as_deref()) != Some(uid.as_str()) {
            let mut observed = state(
                vm,
                Some(pod),
                "Pending",
                false,
                "StorageOwnerObserved",
                "Tracking this Pod UID before any replacement can be considered",
            );
            observed.storage_recovery = None;
            publish(vms, vm, observed).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(1))));
        }
        if recovered(vm, &uid) && pod.metadata.deletion_timestamp.is_none() {
            delete(pods, pod).await?;
            publish(vms,vm,state(vm,Some(pod),"Stopping",false,"StorageRecoveryStopping","Administrator hard-fenced storage; terminating the old process before replacement")).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(2))));
        }
        if released(vm, &uid)
            && !recovered(vm, &uid)
            && (exit(pod) != Exit::Clean
                || (has_owner_gate(pod)
                    && vm.spec.running
                    && !deleting
                    && pod.metadata.deletion_timestamp.is_none()))
        {
            let mut status = state(
                vm,
                Some(pod),
                "Stopping",
                false,
                "StorageReleaseInvalidated",
                "This Pod has a new or uncertain process incarnation; the old clean release is no longer valid",
            );
            status.storage_released_pod_uid = None;
            publish(vms, vm, status).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(1))));
        }
        if (deleting || !vm.spec.running) && pod.metadata.deletion_timestamp.is_none() {
            delete(pods, pod).await?;
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Stopping",
                    false,
                    if deleting {
                        "DeletingVM"
                    } else {
                        "PowerOffRequested"
                    },
                    "Waiting for the VM process to drain native storage",
                ),
            )
            .await?;
            return Ok(Some(Action::requeue(Duration::from_secs(2))));
        }
        if !released(vm, &uid) {
            if recovered(vm, &uid) {
                return record_release(vms, vm, Some(pod), &uid, true).await;
            }
            if exit(pod) == Exit::Clean
                && (!never_launched(pod)
                    || pod.metadata.deletion_timestamp.is_some()
                    || deleting
                    || !vm.spec.running)
            {
                return record_release(vms, vm, Some(pod), &uid, false).await;
            }
            if pod.metadata.deletion_timestamp.is_some() {
                if exit(pod) == Exit::Active {
                    publish(
                        vms,
                        vm,
                        state(
                            vm,
                            Some(pod),
                            "Stopping",
                            false,
                            "StorageDraining",
                            "Waiting for all VM containers to terminate cleanly",
                        ),
                    )
                    .await?;
                    return Ok(Some(Action::requeue(Duration::from_secs(2))));
                }
                return fence_or_block(ctx,vms,vm,Some(pod),&uid,"The old Pod exit is failed or unknown; hard-fence the target, rotate CHAP and acknowledge this Pod UID in status.storageRecovery").await;
            }
            if pod
                .status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .is_some_and(|p| p == "Failed" || p == "Succeeded")
            {
                return fence_or_block(ctx,vms,vm,Some(pod),&uid,"The VM did not exit cleanly; automatic storage reattachment is blocked until explicit administrator fencing recovery").await;
            }
        }
        if pod.metadata.deletion_timestamp.is_some() {
            if has_finalizer(pod, POD_FINALIZER) {
                pod_finalizer(pods, pod, false).await?;
            }
            return Ok(Some(Action::requeue(Duration::from_secs(2))));
        }
        return Ok(None);
    }
    if let Some(old) = unreleased_uid(vm) {
        if recovered(vm, old) {
            return record_release(vms, vm, None, old, true).await;
        }
        return fence_or_block(ctx,vms,vm,None,old,"The old Pod is missing without a recorded clean release; hard-fence the target, rotate CHAP and acknowledge its UID in status.storageRecovery").await;
    }
    if vm.status.as_ref().is_some_and(|s| {
        s.storage_recovery.is_some() && s.storage_recovery == s.storage_released_pod_uid
    }) {
        let mut status = state(
            vm,
            None,
            "Stopping",
            false,
            "StorageRecoveryComplete",
            "The fenced old Pod is gone; consumed its administrator acknowledgment",
        );
        status.storage_recovery = None;
        publish(vms, vm, status).await?;
        return Ok(Some(Action::requeue(Duration::from_secs(1))));
    }
    if deleting {
        if has_finalizer(vm, VM_FINALIZER) {
            // The process is gone. CSI claims need no fence: garbage
            // collection deletes them with the VM. A disk another backend
            // recorded needs that backend.
            let foreign = vm
                .status
                .iter()
                .flat_map(|s| s.disks.iter())
                .any(|d| provision::recorded_backend(d) != csi::BACKEND);
            match &ctx.disks {
                DiskBackend::Csi(_) if foreign => {
                    return blocked(vms, vm, None, "Deleting a VM with disks of another disk backend requires that backend to fence them").await;
                }
                DiskBackend::Csi(_) => {}
            }
            vm_finalizer(vms, vm, false).await?;
        }
        return Ok(Some(Action::requeue(Duration::from_secs(2))));
    }
    Ok(None)
}

/// A forced parent deletion bypasses the normal finalizer path. Clean orphans
/// can be collected; failed/unknown ones stay as visible fencing tombstones.
pub(super) async fn sweep_orphans(ctx: Arc<Context>) -> Result<()> {
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    let vms: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    for pod in pods
        .list(&ListParams::default().labels("app.kubernetes.io/name=qrab"))
        .await?
    {
        if !has_finalizer(&pod, POD_FINALIZER) {
            continue;
        }
        let Some(owner) = pod.owner_references().iter().find(|o| {
            o.controller == Some(true)
                && o.kind == "VirtualMachine"
                && o.api_version == VirtualMachine::api_version(&())
        }) else {
            continue;
        };
        if pod.labels().get("qrab.dev/owner-uid") != Some(&owner.uid) {
            continue;
        }
        if vms
            .get_opt(&owner.name)
            .await?
            .is_some_and(|vm| vm.uid().as_deref() == Some(owner.uid.as_str()))
        {
            continue;
        }
        let released = exit(&pod) == Exit::Clean;
        if pod.metadata.deletion_timestamp.is_none() {
            delete(&pods, &pod).await?;
        } else if released {
            pod_finalizer(&pods, &pod, false).await?;
        } else {
            tracing::warn!(pod=%pod.name_any(),uid=?pod.uid(),"Orphan storage Pod remains fenced by its finalizer; administrator target fence/CHAP rotation and explicit finalizer removal are required");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
