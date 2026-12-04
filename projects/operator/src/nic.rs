//! Guest NICs. Each NIC is its own restricted anchor Pod on the VM Pod's
//! node; qrab-node-agent builds a kernel tap with vhost-net in its network namespace
//! and hands the descriptors to the VM's manager. Guest traffic has the
//! anchor's network namespace, Cilium identity and its own /32, and never
//! enters the VM Pod, which holds the manager's control socket. Security
//! groups are anchor Pod labels that users'
//! CiliumNetworkPolicies select.
use crate::{
    Error, Result,
    api::{Nic, VirtualMachine},
    meta::{HASH, NIC_LABEL, OWNER_UID},
    settings::Settings,
};
use k8s_openapi::api::core::v1::Pod;
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, net::IpAddr};

pub const NIC_LIMIT: usize = 4;
/// The guest's IPv4 gateway and DNS server on every NIC: qrab-node-agent answers
/// ARP for it on the tap, routes through it and redirects its port 53 to the
/// anchor's resolver.
pub const GUEST_GATEWAY: std::net::Ipv4Addr = qrab_node_agent::GUEST_GATEWAY;
pub const COMPONENT: &str = "vm-nic";
/// `sg.qrab.dev/<group>: ""` marks a NIC Pod's security groups.
pub const SECURITY_GROUP_PREFIX: &str = "sg.qrab.dev/";

/// A guest NIC and its address: the NIC's stable pool address, which the
/// guest configures statically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicEndpoint {
    pub name: String,
    pub ip: IpAddr,
}

pub fn pod_name(vm: &VirtualMachine, nic: &str) -> String {
    format!("{}-nic-{nic}", vm.name_any())
}

/// The anchor of `nic` on `node`; the node is part of the name.
pub fn anchor_name(vm: &VirtualMachine, nic: &str, node: &str) -> String {
    format!("{}-{node}", pod_name(vm, nic))
}

/// On an anchor no longer on the VM Pod's node: when it may be deleted (Unix
/// seconds).
pub const RETIRE_ANNOTATION: &str = "qrab.dev/retire-after";
/// Seconds between retiring an anchor and deleting it: none, since its node
/// must release the address before the new anchor can hold it.
pub const RETIRE_DELAY_SECS: i64 = 0;

/// A stable, locally administered unicast MAC for a VM UID and NIC name:
/// `02` followed by five bytes of SHA-256. qrab-node-agent's DHCP responder
/// and neighbour entry use the same derivation, so this is its `guest_mac`.
///
/// ```
/// let mac = qrab_operator::nic::mac("6b9f0c44-0000-4000-8000-000000000001", "lan");
/// assert_eq!(mac, "02:21:c2:51:b0:38");
/// assert_ne!(mac, qrab_operator::nic::mac("6b9f0c44-0000-4000-8000-000000000001", "wan"));
/// ```
pub fn mac(uid: &str, nic: &str) -> String {
    qrab_node_agent::identity::guest_mac(uid, nic)
}

fn uid(vm: &VirtualMachine) -> Result<String> {
    vm.uid()
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))
}

/// Labels that identify a NIC Pod. Security groups are separate: they change
/// in place.
pub fn identity_labels(vm: &VirtualMachine, nic: &str) -> Result<BTreeMap<String, String>> {
    Ok(BTreeMap::from([
        ("app.kubernetes.io/name".into(), "qrab".into()),
        ("app.kubernetes.io/component".into(), COMPONENT.into()),
        ("app.kubernetes.io/instance".into(), vm.name_any()),
        (OWNER_UID.into(), uid(vm)?),
        (NIC_LABEL.into(), nic.into()),
    ]))
}

pub fn security_group_labels(nic: &Nic) -> BTreeMap<String, String> {
    nic.security_groups
        .iter()
        .map(|g| (format!("{SECURITY_GROUP_PREFIX}{}", g.0), String::new()))
        .collect()
}

/// The `sg.` labels to set and remove on a live NIC Pod, as a merge patch,
/// or `None` when they already match.
pub fn security_group_patch(actual: &Pod, nic: &Nic) -> Option<Value> {
    let want = security_group_labels(nic);
    let have: BTreeMap<_, _> = actual
        .labels()
        .iter()
        .filter(|(k, _)| k.starts_with(SECURITY_GROUP_PREFIX))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if have == want {
        return None;
    }
    let mut labels = serde_json::Map::new();
    for key in have.keys().filter(|k| !want.contains_key(*k)) {
        labels.insert(key.clone(), Value::Null);
    }
    for (key, value) in &want {
        labels.insert(key.clone(), json!(value));
    }
    Some(
        json!({"metadata":{"uid":actual.uid(),"resourceVersion":actual.resource_version(),"labels":labels}}),
    )
}

fn owner_json(vm: &VirtualMachine) -> Result<Value> {
    let mut owner = vm
        .controller_owner_ref(&())
        .ok_or_else(|| Error::Invalid("VM UID is required".into()))?;
    owner.block_owner_deletion = Some(false);
    Ok(serde_json::to_value(owner)?)
}

/// An anchor is current when its template hash matches; security-group
/// labels are reconciled in place.
pub fn anchor_matches(actual: &Pod, desired: &DesiredAnchor) -> bool {
    template_matches(actual, &desired.pod, &desired.hash)
}

/// Whether a live NIC Pod still matches a rendered template and its hash.
pub fn template_matches(actual: &Pod, desired: &Pod, hash: &str) -> bool {
    actual.annotations().get(HASH).map(String::as_str) == Some(hash)
        && desired
            .labels()
            .iter()
            .filter(|(k, _)| !k.starts_with(SECURITY_GROUP_PREFIX))
            .all(|(k, v)| actual.labels().get(k) == Some(v))
}

/// A NIC anchor.
/// docs/networking.md describes the anchors ("Tap datapath").
pub struct DesiredAnchor {
    pub pod: Pod,
    pub hash: String,
}

/// The NIC's anchor Pod: a restricted Pod that only holds the NIC's Cilium
/// endpoint, /32 (from its one-address `pool`) and security groups, pinned
/// to `node`, the VM Pod's node. qrab-node-agent builds the tap in its network
/// namespace and sets the readiness gate. It has no ports and no probes (its
/// IP is the guest's, so a network probe would reach the guest); its labels
/// carry no per-Pod value, so a second anchor of the same NIC shares its
/// Cilium identity.
pub fn render_anchor(
    vm: &VirtualMachine,
    settings: &Settings,
    nic: &Nic,
    pool: &str,
    node: &str,
) -> Result<DesiredAnchor> {
    let owner = owner_json(vm)?;
    let image = vm.spec.image.as_deref().unwrap_or(&settings.vm_image);
    let mut labels = identity_labels(vm, &nic.name)?;
    let security = json!({"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}});
    let mut annotations = serde_json::Map::from_iter([
        (crate::address::POOL_ANNOTATION.to_owned(), json!(pool)),
        (crate::address::REQUIRE_POOL_MATCH.to_owned(), json!("true")),
        (
            qrab_node_agent::DATAPATH_ANNOTATION.to_owned(),
            json!(qrab_node_agent::DATAPATH_TAP),
        ),
    ]);
    let mut pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":anchor_name(vm,&nic.name,node),"namespace":settings.namespace,"labels":labels,"annotations":annotations,"ownerReferences":[owner]},"spec":{
        "serviceAccountName":"qrab-manager","automountServiceAccountToken":false,"enableServiceLinks":false,
        "hostNetwork":false,"hostPID":false,"hostIPC":false,
        "restartPolicy":"Always","terminationGracePeriodSeconds":2,
        "securityContext":{"runAsNonRoot":true,"runAsUser":10001,"runAsGroup":10001,"seccompProfile":{"type":"RuntimeDefault"}},
        "tolerations":[{"key":"node-role.kubernetes.io/control-plane","operator":"Exists","effect":"NoSchedule"}],
        "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchFields":[{"key":"metadata.name","operator":"In","values":[node]}]}]}}},
        "readinessGates":[{"conditionType":qrab_node_agent::PLUMBED_CONDITION}],
        "containers":[{"name":qrab_node_agent::ANCHOR_CONTAINER,"image":image,"imagePullPolicy":"Always","command":["qrab-manager"],"args":["anchor"],
            "resources":{"requests":{"cpu":"5m","memory":"16Mi"},"limits":{"cpu":"100m","memory":"32Mi"}},
            "securityContext":security,"terminationMessagePolicy":"FallbackToLogsOnError"}]
    }});
    let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&pod)?));
    annotations.insert(HASH.into(), json!(hash));
    pod["metadata"]["annotations"] = Value::Object(annotations);
    labels.extend(security_group_labels(nic));
    pod["metadata"]["labels"] = json!(labels);
    Ok(DesiredAnchor {
        pod: serde_json::from_value(pod)?,
        hash,
    })
}

/// The address of a Running, Ready NIC Pod.
pub fn endpoint(pod: &Pod, nic: &str) -> Option<NicEndpoint> {
    let status = pod.status.as_ref()?;
    let ready = status
        .conditions
        .iter()
        .flatten()
        .any(|c| c.type_ == "Ready" && c.status == "True");
    (ready && pod.metadata.deletion_timestamp.is_none()).then_some(())?;
    Some(NicEndpoint {
        name: nic.into(),
        ip: status.pod_ip.as_deref()?.parse().ok()?,
    })
}
