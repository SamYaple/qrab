//! The status of a VM whose Pod is converged, and its `PoweredOff` condition.
use crate::{
    api::{VirtualMachine, VirtualMachineCondition, VirtualMachineStatus},
    status::state,
};
use k8s_openapi::api::core::v1::Pod;

/// The condition type that is True while the VM is powered off.
pub const POWERED_OFF: &str = "PoweredOff";

/// The status of a VM whose Pod is not Ready yet.
fn pending(vm: &VirtualMachine, pod: &Pod) -> VirtualMachineStatus {
    state(
        vm,
        Some(pod),
        "Pending",
        false,
        "PodNotReady",
        "Waiting for the VM Pod to become ready",
    )
}

/// The status of a VM whose Pod is converged: Pending until the Pod is
/// Ready, then Running. Whether the guest powered off inside its Pod is not
/// read, so the `PoweredOff` condition is Unknown.
pub fn pod_status(vm: &VirtualMachine, pod: &Pod, ready: bool, now: &str) -> VirtualMachineStatus {
    if !ready {
        return pending(vm, pod);
    }
    let mut status = state(
        vm,
        Some(pod),
        "Running",
        true,
        "VMRunning",
        "The VM manager is live; the guest's power state is unknown (see the PoweredOff condition)",
    );
    set_condition(
        &mut status,
        vm,
        "Unknown",
        "PowerStateUnavailable",
        "The operator does not read the guest's power state",
        now,
    );
    status
}

/// Record the VM as off without a Pod (`spec.running=false`).
pub fn stopped(status: &mut VirtualMachineStatus, vm: &VirtualMachine, now: &str) {
    set_condition(
        status,
        vm,
        "True",
        "PowerOff",
        "spec.running is false; the VM has no Pod",
        now,
    );
}

/// Replace the `PoweredOff` condition, keeping its transition time while its
/// status is unchanged in the VM's current status.
fn set_condition(
    status: &mut VirtualMachineStatus,
    vm: &VirtualMachine,
    state: &str,
    reason: &str,
    message: &str,
    now: &str,
) {
    let last_transition_time = vm
        .status
        .iter()
        .flat_map(|s| &s.conditions)
        .find(|c| c.type_ == POWERED_OFF && c.status == state)
        .map_or_else(|| now.to_owned(), |c| c.last_transition_time.clone());
    status.conditions.retain(|c| c.type_ != POWERED_OFF);
    status.conditions.push(VirtualMachineCondition {
        type_: POWERED_OFF.into(),
        status: state.into(),
        reason: reason.into(),
        message: message.into(),
        last_transition_time,
        observed_generation: vm.metadata.generation.unwrap_or_default(),
    });
}

/// The current time as Kubernetes serializes it.
pub fn now() -> String {
    k8s_openapi::jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vm() -> VirtualMachine {
        serde_json::from_value(json!({"apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine",
            "metadata":{"name":"test-vm","namespace":"qrab","uid":"vm-uid","generation":4},
            "spec":{"stateVolumeClaim":"state"},
            "status":{"observedGeneration":4,"phase":"Stopped","ready":false,"reason":"","message":"",
                "conditions":[{"type":"PoweredOff","status":"True","reason":"PowerOff","message":"",
                    "lastTransitionTime":"2026-11-15T10:00:00Z","observedGeneration":3}]}}))
        .unwrap()
    }

    #[test]
    fn stopping_keeps_the_true_transition_time() {
        let mut status = VirtualMachineStatus::default();
        stopped(&mut status, &vm(), "2026-11-15T11:00:00Z");
        let condition = &status.conditions[0];
        assert_eq!(
            (condition.status.as_str(), condition.reason.as_str()),
            ("True", "PowerOff")
        );
        assert_eq!(condition.last_transition_time, "2026-11-15T10:00:00Z");
        assert_eq!(condition.observed_generation, 4);
        assert!(now().ends_with('Z') && now().len() == "2026-11-15T11:00:00Z".len());
    }

    #[test]
    fn a_ready_pod_is_running_with_an_unknown_power_state() {
        let pod: Pod =
            serde_json::from_value(json!({"metadata":{"name":"test-vm","uid":"pod-uid"},
            "spec":{"nodeName":"node-a","containers":[]}}))
            .unwrap();
        let now = "2026-11-15T11:00:00Z";
        let status = pod_status(&vm(), &pod, false, now);
        assert_eq!(
            (status.phase.as_str(), status.reason.as_str()),
            ("Pending", "PodNotReady")
        );
        assert!(status.conditions.is_empty());
        let status = pod_status(&vm(), &pod, true, now);
        assert_eq!((status.phase.as_str(), status.ready), ("Running", true));
        assert_eq!(status.node_name.as_deref(), Some("node-a"));
        let condition = &status.conditions[0];
        assert_eq!(
            (condition.status.as_str(), condition.reason.as_str()),
            ("Unknown", "PowerStateUnavailable")
        );
        assert_eq!(condition.last_transition_time, now);
    }
}
