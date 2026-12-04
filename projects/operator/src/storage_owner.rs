//! Which Pod owns a VM's native (iSCSI-exported) storage: the finalizers and
//! scheduling gate that record it, and the status field that releases it.
//! The fencing itself is the controller's storage guard.
use crate::api::VirtualMachine;
use k8s_openapi::api::core::v1::Pod;
use kube::Resource;

pub const POD_FINALIZER: &str = "qrab.dev/iscsi-drain";
pub const VM_FINALIZER: &str = "qrab.dev/iscsi-state";
pub const OWNER_GATE: &str = "qrab.dev/iscsi-owner";

pub(crate) fn has_owner_gate(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.scheduling_gates.as_ref())
        .is_some_and(|g| g.iter().any(|g| g.name == OWNER_GATE))
}

pub(crate) fn never_launched(pod: &Pod) -> bool {
    // Gates cannot be added after creation, and our renderer never sets
    // nodeName directly. With this gate and no binding, no kubelet ran it.
    has_owner_gate(pod) && pod.spec.as_ref().is_some_and(|s| s.node_name.is_none())
}

pub(crate) fn has_finalizer<K: Resource>(resource: &K, name: &str) -> bool {
    resource
        .meta()
        .finalizers
        .as_ref()
        .is_some_and(|v| v.iter().any(|s| s == name))
}

pub(crate) fn active(vm: &VirtualMachine, pod: Option<&Pod>) -> bool {
    !vm.spec.iscsi_disks.is_empty()
        || !vm.spec.disks.is_empty()
        || has_finalizer(vm, VM_FINALIZER)
        || pod.is_some_and(|p| has_finalizer(p, POD_FINALIZER))
}

pub(crate) fn unreleased_uid(vm: &VirtualMachine) -> Option<&str> {
    if !active(vm, None) {
        return None;
    }
    let status = vm.status.as_ref()?;
    let uid = status.pod_uid.as_deref()?;
    (status.storage_released_pod_uid.as_deref() != Some(uid)).then_some(uid)
}
