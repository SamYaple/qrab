//! The VirtualMachine status the operator publishes.
use crate::Result;
use crate::{
    api::{VirtualMachine, VirtualMachineStatus},
    storage_owner::unreleased_uid,
};
use k8s_openapi::api::core::v1::Pod;
use kube::ResourceExt;
use kube::{
    Api,
    api::{Patch, PatchParams},
};
use serde_json::json;

pub(crate) fn state(
    vm: &VirtualMachine,
    pod: Option<&Pod>,
    phase: &str,
    ready: bool,
    reason: &str,
    message: &str,
) -> VirtualMachineStatus {
    VirtualMachineStatus {
        observed_generation: vm.metadata.generation.unwrap_or_default(),
        phase: phase.into(),
        ready,
        reason: reason.into(),
        message: message.into(),
        // Retain the last unreleased native-storage owner when its Pod is
        // absent; clearing it would turn an unknown loss into a fresh start.
        pod_name: pod
            .map(ResourceExt::name_any)
            .or_else(|| unreleased_uid(vm).and_then(|_| vm.status.as_ref()?.pod_name.clone())),
        pod_uid: pod
            .and_then(ResourceExt::uid)
            .or_else(|| unreleased_uid(vm).map(str::to_owned)),
        node_name: pod
            .and_then(|p| p.spec.as_ref())
            .and_then(|s| s.node_name.clone())
            .or_else(|| {
                if pod.is_none() && unreleased_uid(vm).is_some() {
                    vm.status.as_ref()?.node_name.clone()
                } else {
                    None
                }
            }),
        state_volume_uid: vm.status.as_ref().and_then(|s| s.state_volume_uid.clone()),
        storage_released_pod_uid: vm
            .status
            .as_ref()
            .and_then(|s| s.storage_released_pod_uid.clone()),
        storage_recovery: vm.status.as_ref().and_then(|s| s.storage_recovery.clone()),
        disks: vm
            .status
            .as_ref()
            .map(|s| s.disks.clone())
            .unwrap_or_default(),
        resize: None,
        #[cfg(feature = "node-agent")]
        nics: vm
            .status
            .as_ref()
            .map(|s| s.nics.clone())
            .unwrap_or_default(),
        state_volume_claim: vm
            .status
            .as_ref()
            .and_then(|s| s.state_volume_claim.clone()),
        placement_node: vm.status.as_ref().and_then(|s| s.placement_node.clone()),
        conditions: Vec::new(),
    }
}

pub(crate) async fn publish(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    status: VirtualMachineStatus,
) -> Result<()> {
    if vm.status.as_ref() != Some(&status) {
        api.patch_status(&vm.name_any(), &PatchParams::default(), &Patch::Merge(json!({"metadata":{"resourceVersion":vm.metadata.resource_version},"status":status}))).await?;
    }
    Ok(())
}
