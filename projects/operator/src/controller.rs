pub(crate) mod storage_guard;

#[cfg(feature = "node-agent")]
#[cfg(test)]
mod retirement_tests;

use crate::{
    Error, Result,
    api::VirtualMachine,
    context::Context,
    csi, meta, power,
    provision::{self, DiskBackend, Provisioned, StorageError},
    resources::{self, Desired, GuestSize, ResizePlan},
    status::{publish, state},
};
#[cfg(feature = "node-agent")]
use crate::{
    address,
    api::NicStatus,
    nic::{self, NicEndpoint},
};
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim, Pod};
#[cfg(feature = "node-agent")]
use kube::api::ListParams;
use kube::{
    Api, ResourceExt,
    api::{DeleteParams, Patch, PatchParams, PostParams, Preconditions},
    runtime::controller::Action,
};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Converge every `spec.disks` entry. `Err(action)` means this reconcile has
/// already published progress and must stop before rendering the Pod.
async fn provision_disks(
    vm: &VirtualMachine,
    ctx: &Context,
    vms: &Api<VirtualMachine>,
    pod: Option<&Pod>,
) -> Result<std::result::Result<Provisioned, Action>> {
    if vm.spec.disks.is_empty() && vm.status.as_ref().is_none_or(|s| s.disks.is_empty()) {
        return Ok(Ok(Provisioned::default()));
    }
    // Disks never move between backends: a disk the other backend created
    // stays Blocked rather than being provisioned again, empty.
    if let Some(disk) = vm
        .status
        .iter()
        .flat_map(|s| s.disks.iter())
        .find(|d| provision::recorded_backend(d) != ctx.disks.name())
    {
        publish(
            vms,
            vm,
            state(
                vm,
                pod,
                "Blocked",
                false,
                "DiskBackendMismatch",
                &format!(
                    "disk {} was provisioned by the {} disk backend, but this operator uses {} (QRAB_DISK_BACKEND)",
                    disk.id,
                    provision::recorded_backend(disk),
                    ctx.disks.name()
                ),
            ),
        )
        .await?;
        return Ok(Err(Action::requeue(Duration::from_secs(30))));
    }
    match &ctx.disks {
        DiskBackend::Csi(settings) => provision_claims(vm, ctx, settings, vms, pod).await,
    }
}

/// The CSI backend: create or adopt each disk's block claim and grow it.
/// A claim stays with the VM when its disk leaves `spec.disks`, so the ID
/// reattaches the same data; garbage collection deletes it with the VM.
async fn provision_claims(
    vm: &VirtualMachine,
    ctx: &Context,
    settings: &csi::CsiSettings,
    vms: &Api<VirtualMachine>,
    pod: Option<&Pod>,
) -> Result<std::result::Result<Provisioned, Action>> {
    let store = csi::KubeClaims::new(ctx.client.clone(), &ctx.settings.namespace);
    let (mut block, mut statuses, mut wait, mut refused) = (Vec::new(), Vec::new(), None, None);
    for disk in &vm.spec.disks {
        let (step, status) = csi::converge(&store, settings, vm, disk).await?;
        statuses.push(status);
        match step {
            csi::Step::Ready(disk) => block.push(disk),
            csi::Step::Wait(message) => {
                wait.get_or_insert(message);
            }
            csi::Step::Refused { reason, message } => {
                refused.get_or_insert((reason, message));
            }
        }
    }
    if vm.status.as_ref().map(|s| &s.disks) != Some(&statuses) {
        let mut status = vm.status.clone().unwrap_or_default();
        status.disks = statuses;
        publish(vms, vm, status).await?;
        return Ok(Err(Action::requeue(Duration::from_secs(1))));
    }
    if let Some((reason, message)) = refused {
        publish(vms, vm, state(vm, pod, "Blocked", false, reason, &message)).await?;
        return Ok(Err(Action::requeue(Duration::from_secs(30))));
    }
    if let Some(message) = wait {
        publish(
            vms,
            vm,
            state(vm, pod, "Pending", false, "StorageProvisioning", &message),
        )
        .await?;
        return Ok(Err(Action::requeue(Duration::from_secs(10))));
    }
    Ok(Ok(Provisioned::block(block)))
}

#[cfg(feature = "node-agent")]
/// Converge the NIC anchor Pods of `spec.nics`, remove those of dropped
/// NICs and record `status.nics`. Each NIC claims, announces, fences and
/// releases a stable address pool, so guest NICs need stable addressing
/// (`QRAB_NIC_ADDRESS_RANGE`). Each anchor is pinned to the VM Pod's node and
/// created once that Pod is scheduled. Returns every NIC's pool address,
/// `Ok(None)` while one is missing, or `Err(action)` after publishing a
/// change.
///
/// The VM Pod does not wait for anchors: the guest's address is the NIC's
/// pool address, and the manager waits for qrab-node-agent before QEMU starts.
/// `status.nics[].ready` is the anchor's readiness (qrab-node-agent's plumbed
/// condition).
async fn reconcile_nics(
    vm: &VirtualMachine,
    ctx: &Context,
    vms: &Api<VirtualMachine>,
    pods: &Api<Pod>,
    vm_pod: Option<&Pod>,
) -> Result<std::result::Result<Option<Vec<NicEndpoint>>, Action>> {
    let vm_node = vm_pod.and_then(|p| p.spec.as_ref()?.node_name.as_deref());
    let addressing = ctx.settings.nic_addresses.as_ref();
    if vm.spec.nics.is_empty()
        && vm.status.as_ref().is_none_or(|s| s.nics.is_empty())
        && !address::has_finalizer(vm)
    {
        return Ok(Ok(Some(Vec::new())));
    }
    let uid = vm
        .uid()
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))?;
    // Recorded before the first claim, so deletion always finds the pools.
    if addressing.is_some() && !vm.spec.nics.is_empty() && !address::has_finalizer(vm) {
        address::vm_finalizer(vms, vm, true).await?;
        return Ok(Err(Action::requeue(Duration::from_secs(1))));
    }
    let mut addresses = if addressing.is_some() || address::has_finalizer(vm) {
        Some(address::Addresses::load(&ctx.client, frr_namespace(ctx).as_deref()).await?)
    } else {
        None
    };
    let selector = format!(
        "app.kubernetes.io/component={},{}={uid}",
        nic::COMPONENT,
        meta::OWNER_UID
    );
    let nic_pods = pods
        .list(&ListParams::default().labels(&selector))
        .await?
        .items;
    let (mut endpoints, mut statuses) = (Vec::new(), Vec::new());
    for spec in &vm.spec.nics {
        let pool = match (addressing, addresses.as_mut()) {
            (Some(addressing), Some(addresses)) => Some(match addresses.of(&uid, &spec.name) {
                Some(pool) => pool.clone(),
                None => addresses.claim(addressing, vm, &spec.name).await?,
            }),
            _ => None,
        };
        let address = pool
            .as_ref()
            .and_then(|p| address::pool_address(&p.name_any()));
        let pool_name = pool.as_ref().map(|p| p.name_any()).ok_or_else(|| {
            Error::Invalid("guest NICs need stable NIC addresses (QRAB_NIC_ADDRESS_RANGE)".into())
        })?;
        // The anchor template; None while it waits for the VM Pod's node.
        let template = vm_node
            .map(|node| nic::render_anchor(vm, &ctx.settings, spec, &pool_name, node))
            .transpose()?
            .map(|a| (a.pod, a.hash));
        // The anchor on the VM Pod's node; others are retired below.
        let name = vm_node.map(|node| nic::anchor_name(vm, &spec.name, node));
        let mut endpoint = None;
        let live = match &name {
            Some(name) => pods.get_opt(name).await?,
            None => None,
        };
        let name = name.unwrap_or_default();
        match &live {
            Some(actual) if !meta::owned(actual, vm) => {
                return Err(Error::Ownership(format!(
                    "Pod {name} is not owned by this VM UID"
                )));
            }
            Some(actual) if actual.metadata.deletion_timestamp.is_some() => {}
            Some(actual)
                if template
                    .as_ref()
                    .is_some_and(|(pod, hash)| !nic::template_matches(actual, pod, hash))
                    || matches!(
                        actual.status.as_ref().and_then(|s| s.phase.as_deref()),
                        Some("Failed" | "Succeeded")
                    ) =>
            {
                delete(pods, actual).await?;
            }
            Some(actual) => {
                if let Some(patch) = nic::security_group_patch(actual, spec) {
                    pods.patch(&name, &PatchParams::default(), &Patch::Merge(patch))
                        .await?;
                }
                endpoint = nic::endpoint(actual, &spec.name)
                    .filter(|e| address.is_none_or(|a| e.ip == std::net::IpAddr::V4(a)));
            }
            // Anchors hold no VM state; a missing one is simply recreated.
            None => {
                if let Some((pod, _)) = &template {
                    pods.create(&PostParams::default(), pod).await?;
                }
            }
        }
        if vm_node.is_some() {
            retire_other_anchors(ctx, pods, vm, pods_of(&nic_pods, &spec.name), &name).await?;
        }
        let anchor_ready = endpoint.is_some();
        let endpoint = address.map(|a| NicEndpoint {
            name: spec.name.clone(),
            ip: std::net::IpAddr::V4(a),
        });
        if let (Some(addresses), Some(pool), Some(ip)) = (&addresses, &pool, address) {
            let holder = live.as_ref().filter(|p| {
                p.status.as_ref().and_then(|s| s.pod_ip.as_deref()) == Some(&ip.to_string())
            });
            addresses.route(pool, holder).await?;
            if holder.is_none() {
                let bound = pods_of(&nic_pods, &spec.name)
                    .filter_map(|p| p.spec.as_ref()?.node_name.clone())
                    .collect();
                addresses.fence(pool, &bound).await?;
            }
        }
        statuses.push(NicStatus {
            name: spec.name.clone(),
            mac: nic::mac(&uid, &spec.name),
            pod_name: name,
            ip: endpoint.as_ref().map(|e| e.ip.to_string()),
            ready: anchor_ready,
            address: address.map(|a| a.to_string()),
        });
        endpoints.extend(endpoint);
    }
    // Dropped NICs. VM deletion is handled by `finalize_nics`.
    let wanted = |labels: &std::collections::BTreeMap<String, String>| {
        labels
            .get(meta::NIC_LABEL)
            .is_some_and(|n| vm.spec.nics.iter().any(|s| &s.name == n))
    };
    for stale in &nic_pods {
        if !wanted(stale.labels())
            && meta::owned(stale, vm)
            && stale.metadata.deletion_timestamp.is_none()
        {
            delete(pods, stale).await?;
        }
    }
    if let Some(addresses) = &addresses {
        let mut kept = 0;
        for pool in addresses.owned_by(&uid) {
            let nic = pool
                .labels()
                .get(meta::NIC_LABEL)
                .cloned()
                .unwrap_or_default();
            if wanted(pool.labels()) {
                kept += 1;
            } else if pods_of(&nic_pods, &nic).next().is_none() {
                addresses.release(pool).await?;
            } else {
                kept += 1;
            }
        }
        if kept == 0 && vm.spec.nics.is_empty() && address::has_finalizer(vm) {
            address::vm_finalizer(vms, vm, false).await?;
            return Ok(Err(Action::requeue(Duration::from_secs(1))));
        }
    }
    if vm.status.as_ref().map(|s| &s.nics) != Some(&statuses) {
        let mut status = vm.status.clone().unwrap_or_default();
        status.nics = statuses;
        publish(vms, vm, status).await?;
        return Ok(Err(Action::requeue(Duration::from_secs(1))));
    }
    Ok(Ok(
        (endpoints.len() == vm.spec.nics.len()).then_some(endpoints)
    ))
}

#[cfg(feature = "node-agent")]
/// Anchors of one NIC other than `current` (the VM Pod's node's) are
/// annotated with a retire time on first sight and deleted once that passes,
/// so the new node's announcement converges while the old node still
/// forwards.
async fn retire_other_anchors<'a>(
    ctx: &Context,
    pods: &Api<Pod>,
    vm: &VirtualMachine,
    anchors: impl Iterator<Item = &'a Pod>,
    current: &str,
) -> Result<()> {
    let _ = ctx;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    for anchor in anchors {
        if anchor.name_any() == current
            || anchor.metadata.deletion_timestamp.is_some()
            || !meta::owned(anchor, vm)
        {
            continue;
        }
        match anchor
            .annotations()
            .get(nic::RETIRE_ANNOTATION)
            .and_then(|at| at.parse::<i64>().ok())
        {
            Some(at) if now >= at => delete(pods, anchor).await?,
            Some(_) => {}
            None => {
                let at = (now + nic::RETIRE_DELAY_SECS).to_string();
                let identity = pod_preconditions(anchor)?;
                pods.patch(
                    &anchor.name_any(),
                    &PatchParams::default(),
                    &Patch::Merge(json!({"metadata":{"uid":identity.uid,"resourceVersion":identity.resource_version,"annotations":{nic::RETIRE_ANNOTATION: at}}})),
                )
                .await?;
            }
        }
    }
    Ok(())
}

#[cfg(feature = "node-agent")]
fn pods_of<'a>(pods: &'a [Pod], nic: &'a str) -> impl Iterator<Item = &'a Pod> + 'a {
    pods.iter()
        .filter(move |p| p.labels().get(meta::NIC_LABEL).map(String::as_str) == Some(nic))
}

#[cfg(feature = "node-agent")]
/// Where NIC routes are announced; `None` when qrab announces none
/// (`QRAB_NIC_ROUTES=cilium`). Without addressing configured, the default
/// namespace, so a VM's finalizer still withdraws routes it left.
fn frr_namespace(ctx: &Context) -> Option<String> {
    match &ctx.settings.nic_addresses {
        None => Some(address::DEFAULT_FRR_NAMESPACE.into()),
        Some(addressing) => addressing.announced_in().map(str::to_owned),
    }
}

#[cfg(feature = "node-agent")]
enum Finalized {
    /// No address pools to release.
    Absent,
    /// NIC Pods are still terminating.
    Waiting,
    /// The VM changed; reconcile again before touching it.
    Patched,
}

#[cfg(feature = "node-agent")]
/// On VM deletion: stop the NIC Pods, then release their addresses and drop
/// the VM's address finalizer.
async fn finalize_nics(
    vm: &VirtualMachine,
    ctx: &Context,
    vms: &Api<VirtualMachine>,
    pods: &Api<Pod>,
) -> Result<Finalized> {
    if !address::has_finalizer(vm) {
        return Ok(Finalized::Absent);
    }
    let uid = vm
        .uid()
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))?;
    let selector = format!(
        "app.kubernetes.io/component={},{}={uid}",
        nic::COMPONENT,
        meta::OWNER_UID
    );
    let nic_pods = pods
        .list(&ListParams::default().labels(&selector))
        .await?
        .items;
    if !nic_pods.is_empty() {
        for pod in &nic_pods {
            if pod.metadata.deletion_timestamp.is_none() && meta::owned(pod, vm) {
                delete(pods, pod).await?;
            }
        }
        return Ok(Finalized::Waiting);
    }
    let addresses = address::Addresses::load(&ctx.client, frr_namespace(ctx).as_deref()).await?;
    for pool in addresses.owned_by(&uid) {
        addresses.release(pool).await?;
    }
    address::vm_finalizer(vms, vm, false).await?;
    Ok(Finalized::Patched)
}

#[cfg(feature = "node-agent")]
/// Release address pools whose VM is gone (deleted past its finalizer) once
/// no NIC Pod of theirs remains.
async fn sweep_addresses(ctx: &Context) -> Result<()> {
    if ctx.settings.nic_addresses.is_none() {
        return Ok(());
    }
    let addresses = address::Addresses::load(&ctx.client, frr_namespace(ctx).as_deref()).await?;
    if addresses.all().is_empty() {
        return Ok(());
    }
    let vms: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    let live: std::collections::BTreeSet<String> = vms
        .list(&ListParams::default())
        .await?
        .items
        .iter()
        .filter_map(ResourceExt::uid)
        .collect();
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    for pool in addresses.all() {
        let Some(uid) = pool.labels().get(meta::OWNER_UID) else {
            continue;
        };
        if live.contains(uid) || !address::of_namespace(pool, &ctx.settings.namespace) {
            continue;
        }
        let selector = format!(
            "app.kubernetes.io/component={},{}={uid}",
            nic::COMPONENT,
            meta::OWNER_UID
        );
        if pods
            .list(&ListParams::default().labels(&selector))
            .await?
            .items
            .is_empty()
        {
            tracing::warn!(pool=%pool.name_any(), %uid, "releasing the NIC address of a VM that is gone");
            addresses.release(pool).await?;
        }
    }
    Ok(())
}

fn pod_preconditions(pod: &Pod) -> Result<Preconditions> {
    if pod.metadata.uid.as_deref().is_none_or(str::is_empty)
        || pod
            .metadata
            .resource_version
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err(Error::Ownership(format!(
            "Pod {} lacks UID/resourceVersion for a conditional mutation",
            pod.name_any()
        )));
    }
    Ok(Preconditions {
        uid: pod.uid(),
        resource_version: pod.resource_version(),
    })
}

pub(crate) async fn delete(pods: &Api<Pod>, pod: &Pod) -> Result<()> {
    pods.delete(
        &pod.name_any(),
        &DeleteParams {
            preconditions: Some(pod_preconditions(pod)?),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

async fn ensure_config(
    api: &Api<ConfigMap>,
    vm: &VirtualMachine,
    desired: &Desired,
) -> Result<bool> {
    let name = desired.config.name_any();
    if let Some(actual) = api.get_opt(&name).await? {
        if !meta::owned(&actual, vm) {
            return Err(Error::Ownership(format!(
                "ConfigMap {name} belongs to another owner"
            )));
        }
        let (actual_json, desired_json) = (
            resources::data(&actual).get("vm.json").cloned(),
            resources::data(&desired.config).get("vm.json").cloned(),
        );
        let changed = actual_json != desired_json;
        // Only a change to the config's boot identity needs a new VM Pod;
        // the running manager reads the rest from the refreshed ConfigMap.
        let boot_changed = changed
            && match (&actual_json, &desired_json) {
                (Some(actual), Some(desired)) => {
                    resources::boot_identity(actual).ok() != resources::boot_identity(desired).ok()
                }
                _ => true,
            };
        if !changed
            && desired
                .config
                .labels()
                .iter()
                .all(|(k, v)| actual.labels().get(k) == Some(v))
        {
            return Ok(false);
        }
        let mut applied = desired.config.clone();
        applied.metadata.uid = Some(
            actual
                .uid()
                .ok_or_else(|| Error::Ownership(format!("ConfigMap {name} has no UID")))?,
        );
        applied.metadata.resource_version =
            Some(actual.resource_version().ok_or_else(|| {
                Error::Ownership(format!("ConfigMap {name} has no resourceVersion"))
            })?);
        api.patch(
            &name,
            &PatchParams::apply("qrab-operator").force(),
            &Patch::Apply(&applied),
        )
        .await?;
        return Ok(boot_changed);
    } else {
        api.create(&PostParams::default(), &desired.config).await?;
    }
    Ok(true)
}

async fn synchronize(
    vm: &VirtualMachine,
    ctx: &Context,
    vms: &Api<VirtualMachine>,
) -> Result<Action> {
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    let configs: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    let claims: Api<PersistentVolumeClaim> =
        Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    let incarnation = resources::Incarnation::of(vm);
    let pod = pods.get_opt(&incarnation.pod).await?;
    #[cfg(feature = "node-agent")]
    let nics_finalized = if vm.metadata.deletion_timestamp.is_some() {
        finalize_nics(vm, ctx, vms, &pods).await?
    } else {
        Finalized::Absent
    };
    #[cfg(feature = "node-agent")]
    if matches!(nics_finalized, Finalized::Patched) {
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    if let Some(action) = storage_guard::reconcile(vm, pod.as_ref(), vms, &pods, ctx).await? {
        return Ok(action);
    }
    if vm.metadata.deletion_timestamp.is_some() {
        #[cfg(feature = "node-agent")]
        if matches!(nics_finalized, Finalized::Waiting) {
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        return Ok(Action::await_change());
    }
    resources::validate(vm, &ctx.settings)?;
    if let Some(pod) = &pod {
        if !meta::owned(pod, vm) {
            return Err(Error::Ownership(format!(
                "Pod {} is not owned by this VM UID",
                pod.name_any()
            )));
        }
        if pod.metadata.deletion_timestamp.is_some() {
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Stopping",
                    false,
                    "PodTerminating",
                    "Waiting for the previous VM process to exit",
                ),
            )
            .await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
    }
    #[cfg(feature = "node-agent")]
    // NIC anchors stay up while the VM is off; their addresses are stable.
    let nics = match reconcile_nics(vm, ctx, vms, &pods, pod.as_ref()).await? {
        Ok(nics) => nics,
        Err(action) => return Ok(action),
    };
    if !vm.spec.running {
        if let Some(pod) = &pod {
            delete(&pods, pod).await?;
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Stopping",
                    false,
                    "PowerOffRequested",
                    "Removing the VM Pod; persistent identity is retained",
                ),
            )
            .await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        let mut stopped = state(
            vm,
            None,
            "Stopped",
            false,
            "PowerOff",
            "Set spec.running=true to start this VM",
        );
        power::stopped(&mut stopped, vm, &power::now());
        publish(vms, vm, stopped).await?;
        return Ok(Action::await_change());
    }
    let Some(claim) = claims.get_opt(&incarnation.state_claim).await? else {
        publish(
            vms,
            vm,
            state(
                vm,
                pod.as_ref(),
                "Pending",
                false,
                "StateVolumeMissing",
                "Create the referenced filesystem PVC before starting this VM",
            ),
        )
        .await?;
        return Ok(Action::requeue(Duration::from_secs(10)));
    };
    let spec = claim
        .spec
        .as_ref()
        .ok_or_else(|| Error::Invalid("state PVC has no spec".into()))?;
    if spec
        .volume_mode
        .as_deref()
        .is_some_and(|m| m != "Filesystem")
        || !spec.access_modes.as_ref().is_some_and(|m| {
            m.iter()
                .any(|v| v == "ReadWriteOncePod" || v == "ReadWriteOnce")
                && !m.iter().any(|v| v == "ReadWriteMany")
        })
    {
        return Err(Error::Invalid("state PVC must be a writable single-node filesystem volume (ReadWriteOncePod preferred)".into()));
    }
    if claim.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Lost") {
        return Err(Error::Invalid(
            "state PVC is Lost; recover the existing identity volume rather than replacing it"
                .into(),
        ));
    }
    if claim.metadata.deletion_timestamp.is_some() {
        publish(
            vms,
            vm,
            state(
                vm,
                pod.as_ref(),
                "Pending",
                false,
                "StateVolumeDeleting",
                "The state PVC is being deleted",
            ),
        )
        .await?;
        return Ok(Action::requeue(Duration::from_secs(5)));
    }
    // Create the consumer even while Pending: WaitForFirstConsumer storage
    // classes cannot bind until the Pod exists and a node has been selected.
    let claim_uid = claim
        .uid()
        .ok_or_else(|| Error::Invalid("state PVC has no UID".into()))?;
    match vm
        .status
        .as_ref()
        .and_then(|s| s.state_volume_uid.as_deref())
    {
        Some(bound) if bound != claim_uid => {
            return Err(Error::Invalid(
                "the state PVC was replaced; refusing to initialize a new TPM identity for this VM"
                    .into(),
            ));
        }
        None => {
            let mut binding = state(
                vm,
                pod.as_ref(),
                "Pending",
                false,
                "StateVolumeAccepted",
                "Bound this VM to the state PVC UID",
            );
            binding.state_volume_uid = Some(claim_uid);
            publish(vms, vm, binding).await?;
            return Ok(Action::requeue(Duration::from_secs(1)));
        }
        _ => {}
    }
    // The dashboard's state claim goes with its VM.
    // docs/dashboard.md describes the claim.
    if let Some(patch) = resources::state_claim_adoption(&claim, vm) {
        claims
            .patch(
                &incarnation.state_claim,
                &PatchParams::default(),
                &Patch::Merge(patch),
            )
            .await?;
        tracing::info!(vm=%vm.name_any(), claim=%incarnation.state_claim, "the VM now owns its state claim");
    }
    #[cfg(feature = "node-agent")]
    let Some(nics) = nics else {
        publish(
            vms,
            vm,
            state(
                vm,
                pod.as_ref(),
                "Pending",
                false,
                "NicPending",
                "Waiting for the NIC addresses",
            ),
        )
        .await?;
        return Ok(Action::requeue(Duration::from_secs(3)));
    };
    let provisioned = match provision_disks(vm, ctx, vms, pod.as_ref()).await? {
        Ok(provisioned) => provisioned,
        Err(action) => return Ok(action),
    };
    // A live Pod keeps the config it booted with; only its resources follow the spec.
    let boot = pod
        .as_ref()
        .and_then(resources::boot_size)
        .unwrap_or_else(|| GuestSize::of(vm));
    let inputs = resources::Inputs {
        provisioned: &provisioned,
        boot,
        #[cfg(feature = "node-agent")]
        nics: &nics,
    };
    let desired =
        resources::render_disks(vm, &ctx.settings, &inputs, &resources::Incarnation::of(vm))?;
    if let Some(pod) = &pod {
        if !resources::pod_matches(pod, &desired) {
            delete(&pods, pod).await?;
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Updating",
                    false,
                    "TemplateChanged",
                    "Replacing the VM Pod while retaining firmware and TPM identity",
                ),
            )
            .await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        let phase = pod
            .status
            .as_ref()
            .and_then(|s| s.phase.as_deref())
            .unwrap_or("Pending");
        if phase == "Failed" || phase == "Succeeded" {
            let finished = pod
                .status
                .as_ref()
                .and_then(|s| s.container_statuses.as_ref())
                .into_iter()
                .flatten()
                .filter_map(|s| s.state.as_ref()?.terminated.as_ref()?.finished_at.as_ref())
                .map(|t| t.0.as_second().max(0) as u64)
                .max()
                .unwrap_or(0);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if now < finished.saturating_add(10) {
                let message = pod
                    .status
                    .as_ref()
                    .and_then(|s| s.container_statuses.as_ref())
                    .into_iter()
                    .flatten()
                    .find_map(|s| s.state.as_ref()?.terminated.as_ref()?.message.clone())
                    .unwrap_or_else(|| {
                        "The VM process exited; retrying because spec.running=true".into()
                    });
                publish(
                    vms,
                    vm,
                    state(vm, Some(pod), "Failed", false, "VMExited", &message),
                )
                .await?;
                return Ok(Action::requeue(Duration::from_secs(10)));
            }
            delete(&pods, pod).await?;
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Restarting",
                    false,
                    "VMExited",
                    "Creating another instance because spec.running=true",
                ),
            )
            .await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        if ensure_config(&configs, vm, &desired).await? {
            delete(&pods, pod).await?;
            publish(
                vms,
                vm,
                state(
                    vm,
                    Some(pod),
                    "Updating",
                    false,
                    "ConfigChanged",
                    "Restored the managed configuration; replacing the VM instance",
                ),
            )
            .await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        let mut rejected = None;
        let mut current = pod.clone();
        match resources::plan_resize(vm, pod, &desired) {
            ResizePlan::Steady => {}
            ResizePlan::Restart(reason) => {
                delete(&pods, pod).await?;
                publish(
                    vms,
                    vm,
                    state(
                        vm,
                        Some(pod),
                        "Updating",
                        false,
                        "ResizeRequiresRestart",
                        reason,
                    ),
                )
                .await?;
                return Ok(Action::requeue(Duration::from_secs(2)));
            }
            ResizePlan::Grow(patch) => match pods
                .patch_subresource(
                    "resize",
                    &pod.name_any(),
                    &PatchParams::default(),
                    &Patch::Strategic(patch),
                )
                .await
            {
                Ok(updated) => current = updated,
                // Requests beyond node allocatable are refused synchronously.
                Err(kube::Error::Api(status)) if status.code == 403 => {
                    rejected = Some(status.message.clone());
                }
                Err(error) => return Err(error.into()),
            },
        }
        // Grown provisioned disks reach the running guest through the
        // projected capacity annotation; the manager applies block_resize.
        if let Some(want) = desired.pod.annotations().get(resources::DISK_CAPACITY)
            && current.annotations().get(resources::DISK_CAPACITY) != Some(want)
        {
            let mut annotations = serde_json::Map::new();
            annotations.insert(resources::DISK_CAPACITY.into(), want.clone().into());
            current = pods
                    .patch(
                        &current.name_any(),
                        &PatchParams::default(),
                        &Patch::Merge(json!({"metadata":{"uid":current.uid(),"resourceVersion":current.resource_version(),"annotations":annotations}})),
                    )
                    .await?;
        }
        let pod = &current;
        // The guard recorded the owner UID first; only a validated,
        // converged spec/config may now be made schedulable.
        if storage_guard::open_owner_gate(vm, &pods, pod).await? {
            return Ok(Action::requeue(Duration::from_secs(1)));
        }
        let ready = pod
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
        let mut status = power::pod_status(vm, pod, ready, &power::now());
        let resize = resources::resize_status(pod, &desired, rejected);
        let settled = resize.phase == "Applied";
        status.resize = Some(resize);
        publish(vms, vm, status).await?;
        if !settled {
            return Ok(Action::requeue(Duration::from_secs(5)));
        }
    } else {
        ensure_config(&configs, vm, &desired).await?;
        let pod = pods.create(&PostParams::default(), &desired.pod).await?;
        publish(
            vms,
            vm,
            state(vm, Some(&pod), "Pending", false, "PodCreated", STARTING),
        )
        .await?;
    }
    Ok(Action::requeue(Duration::from_secs(15)))
}

const STARTING: &str = "Starting UEFI and TPM2";

pub async fn reconcile(event: Arc<VirtualMachine>, ctx: Arc<Context>) -> Result<Action> {
    let vms: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), &ctx.settings.namespace);
    // Act on a fresh spec, including after queued child events or CR deletion.
    let Some(vm) = vms.get_opt(&event.name_any()).await? else {
        return Ok(Action::await_change());
    };
    match synchronize(&vm, &ctx, &vms).await {
        Ok(action) => Ok(action),
        // An outage, timeout or another VM's long fence holding the target
        // lock: retry without rewriting this VM's status.
        Err(Error::Storage(StorageError::Unavailable(message))) => {
            tracing::warn!(vm=%vm.name_any(), %message, "disk backend temporarily unavailable");
            Ok(Action::requeue(Duration::from_secs(15)))
        }
        Err(error @ (Error::Invalid(_) | Error::Ownership(_) | Error::Storage(_))) => {
            let reason = match &error {
                Error::Ownership(_) => "OwnershipConflict",
                Error::Storage(StorageError::Refused(_)) => "StorageRefused",
                Error::Storage(StorageError::Unavailable(_)) => "StorageUnavailable",
                _ => "InvalidSpec",
            };
            let mut blocked = state(&vm, None, "Blocked", false, reason, &error.to_string());
            // Refusing an operation does not prove the current execution is
            // gone. Forgetting a migrated Pod here falls back to the primary
            // name on retry and can create a second consumer of its state.
            if let Some(current) = &vm.status {
                blocked.pod_name = current.pod_name.clone();
                blocked.pod_uid = current.pod_uid.clone();
                blocked.node_name = current.node_name.clone();
            }
            publish(&vms, &vm, blocked).await?;
            Ok(Action::requeue(Duration::from_secs(30)))
        }
        Err(error) => Err(error),
    }
}

pub fn error_policy(vm: Arc<VirtualMachine>, error: &Error, _ctx: Arc<Context>) -> Action {
    tracing::warn!(vm=%vm.name_any(), %error, "VM reconciliation failed");
    Action::requeue(Duration::from_secs(5))
}

/// Periodically collect clean storage Pods and the other leftovers of a
/// forcibly removed parent.
pub async fn sweep_orphans(ctx: Arc<Context>) -> Result<()> {
    storage_guard::sweep_orphans(ctx.clone()).await?;
    #[cfg(feature = "node-agent")]
    sweep_addresses(&ctx).await?;
    Ok(())
}

/// The VM whose reconcile a PersistentVolumeClaim event triggers: the
/// claim's controller, when that is a VirtualMachine. The watch selects the
/// operator's own `app.kubernetes.io/name=qrab` claims (CSI disks, migration
/// target state); dashboard and hand-made state claims wait for the periodic
/// reconcile. Ownership, not the `<vm>-disk-<id>` name, decides: names
/// collide across VMs.
pub fn claim_vm(
    claim: &PersistentVolumeClaim,
) -> Option<kube::runtime::reflector::ObjectRef<VirtualMachine>> {
    use kube::Resource as _;
    let namespace = claim.metadata.namespace.as_deref()?;
    let owner = claim.owner_references().iter().find(|o| {
        o.controller == Some(true)
            && o.kind == VirtualMachine::kind(&())
            && o.api_version == VirtualMachine::api_version(&())
    })?;
    Some(kube::runtime::reflector::ObjectRef::new(&owner.name).within(namespace))
}

#[cfg(test)]
mod claim_watch_tests {
    use super::*;

    fn vm(name: &str, uid: &str) -> VirtualMachine {
        serde_json::from_value(json!({
            "apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine",
            "metadata":{"name":name,"namespace":"qrab","uid":uid},
            "spec":{"stateVolumeClaim":"state","disks":[{"id":"root","sizeBytes":67108864}]}
        }))
        .unwrap()
    }

    fn claim(value: serde_json::Value) -> PersistentVolumeClaim {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_owned_disk_claim_maps_to_its_vm_by_owner_not_by_name() {
        let settings = csi::CsiSettings::default();
        // VM `a` disk `b-disk-c` and VM `a-disk-b` disk `c` share a claim name.
        let a = vm("a", "uid-a");
        let disk = crate::api::ProvisionedDisk {
            id: "b-disk-c".into(),
            size_bytes: 1 << 26,
            base_image: None,
            read_only: false,
            boot_index: None,
        };
        let rendered = csi::render_claim(&a, &settings, &disk, None).unwrap();
        assert_eq!(rendered.name_any(), "a-disk-b-disk-c");
        let target = claim_vm(&rendered).unwrap();
        assert_eq!(
            (target.name.as_str(), target.namespace.as_deref()),
            ("a", Some("qrab"))
        );
    }

    #[test]
    fn state_claims_map_to_their_controller_vm() {
        let owner = json!({"apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine",
            "name":"web","uid":"uid-web","controller":true,"blockOwnerDeletion":false});
        // A live-migration target state claim.
        let target = claim(
            json!({"metadata":{"name":"web-state-0a1b2c","namespace":"qrab",
            "labels":{"app.kubernetes.io/name":"qrab","app.kubernetes.io/component":"vm-state",
                "qrab.dev/owner-uid":"uid-web"},
            "ownerReferences":[owner]}}),
        );
        assert_eq!(claim_vm(&target).unwrap().name, "web");
        // An adopted dashboard state claim keeps its other, non-controller owners.
        let adopted = claim(json!({"metadata":{"name":"web-state","namespace":"qrab",
            "labels":{"app.kubernetes.io/managed-by":"qrab-dashboard"},
            "ownerReferences":[{"apiVersion":"v1","kind":"ConfigMap","name":"x","uid":"x"}, owner]}}));
        assert_eq!(claim_vm(&adopted).unwrap().name, "web");
    }

    #[test]
    fn foreign_and_unowned_claims_map_to_nothing() {
        let unowned = claim(json!({"metadata":{"name":"vm-disk-root","namespace":"qrab",
            "labels":{"qrab.dev/vm":"vm","qrab.dev/disk":"root","qrab.dev/owner-uid":"uid"}}}));
        assert!(claim_vm(&unowned).is_none(), "labels alone never map");
        let dashboard = claim(json!({"metadata":{"name":"web-state","namespace":"qrab",
            "labels":{"app.kubernetes.io/managed-by":"qrab-dashboard"},
            "annotations":{"qrab.dev/vm":"web"}}}));
        assert!(claim_vm(&dashboard).is_none(), "not adopted yet");
        for owner in [
            json!({"apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine","name":"vm","uid":"u"}),
            json!({"apiVersion":"apps/v1","kind":"StatefulSet","name":"vm","uid":"u","controller":true}),
            json!({"apiVersion":"other.example/v1","kind":"VirtualMachine","name":"vm","uid":"u","controller":true}),
        ] {
            let foreign = claim(json!({"metadata":{"name":"vm-disk-root","namespace":"qrab",
                "ownerReferences":[owner]}}));
            assert!(claim_vm(&foreign).is_none(), "{foreign:?}");
        }
    }
}
