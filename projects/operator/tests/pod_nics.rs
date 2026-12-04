//! Guest NICs in the rendered VM: anchor Pods, the NIC config and their
//! addresses.
#![cfg(feature = "node-agent")]
use qrab_operator::{
    api::{self, VirtualMachine},
    meta, resources,
    settings::Settings,
};
use serde_json::{Value, json};
use support::{settings, vm};

mod support;

fn networked() -> VirtualMachine {
    let mut vm = vm();
    vm.spec.nics = serde_json::from_value(json!([
        {"name":"lan","securityGroups":["web","ssh"]},
        {"name":"backup"}
    ]))
    .unwrap();
    vm
}

#[test]
fn nic_macs_are_deterministic_local_unicast_and_distinct() {
    use qrab_operator::nic;
    let lan = nic::mac("owner-one", "lan");
    assert_eq!(lan, nic::mac("owner-one", "lan"));
    assert_ne!(lan, nic::mac("owner-one", "backup"));
    assert_ne!(lan, nic::mac("owner-two", "lan"));
    let bytes: Vec<u8> = lan
        .split(':')
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect();
    assert_eq!(bytes.len(), 6);
    assert_eq!(bytes[0], 0x02);
}

#[test]
fn nics_are_restricted_anchors_pinned_to_the_vm_node_and_gated_on_qrab_node_agent() {
    use qrab_operator::nic;
    let vm = networked();
    let pool = "qrab-nic-10-244-128-9";
    let anchor = nic::render_anchor(&vm, &settings(), &vm.spec.nics[0], pool, "node-b").unwrap();
    assert!(meta::owned(&anchor.pod, &vm));
    let pod = serde_json::to_value(&anchor.pod).unwrap();
    // The node is in the name.
    assert_eq!(pod["metadata"]["name"], "test-vm-nic-lan-node-b");
    // Nothing per Pod, so a second anchor of this NIC gets the same Cilium
    // identity, and no `vm` component label, so no policy that selects VM
    // Pods selects it.
    assert_eq!(
        pod["metadata"]["labels"],
        json!({"app.kubernetes.io/name":"qrab","app.kubernetes.io/component":"vm-nic",
            "app.kubernetes.io/instance":"test-vm","qrab.dev/owner-uid":"owner-one",
            "qrab.dev/nic":"lan",
            "sg.qrab.dev/web":"","sg.qrab.dev/ssh":""})
    );
    let annotations = &pod["metadata"]["annotations"];
    assert_eq!(annotations["ipam.cilium.io/ip-pool"], pool);
    assert_eq!(annotations["ipam.cilium.io/require-pool-match"], "true");
    assert_eq!(annotations["qrab.dev/nic-datapath"], "tap");
    assert_eq!(annotations[qrab_operator::meta::HASH], anchor.hash);
    let spec = &pod["spec"];
    assert_eq!(spec["serviceAccountName"], "qrab-manager");
    assert_eq!(spec["restartPolicy"], "Always");
    assert_eq!(
        spec["tolerations"][0]["key"],
        "node-role.kubernetes.io/control-plane"
    );
    assert_eq!(
        spec["affinity"],
        json!({"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[
            {"matchFields":[{"key":"metadata.name","operator":"In","values":["node-b"]}]}]}}})
    );
    assert_eq!(
        spec["readinessGates"],
        json!([{"conditionType":"qrab.dev/nic-plumbed"}])
    );
    for (key, value) in [
        ("hostNetwork", false),
        ("hostPID", false),
        ("hostIPC", false),
        ("automountServiceAccountToken", false),
    ] {
        assert_eq!(spec[key], value, "{key}");
    }
    assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
    assert_eq!(
        spec["securityContext"]["seccompProfile"]["type"],
        "RuntimeDefault"
    );
    let containers = spec["containers"].as_array().unwrap();
    assert_eq!(containers.len(), 1);
    let container = &containers[0];
    assert_eq!(container["image"], settings().vm_image);
    assert_eq!(container["command"], json!(["qrab-manager"]));
    assert_eq!(container["args"], json!(["anchor"]));
    assert_eq!(
        container["securityContext"],
        json!({"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}})
    );
    // The Pod IP is the guest's: no ports, no probes, no volumes.
    for key in [
        "ports",
        "readinessProbe",
        "livenessProbe",
        "startupProbe",
        "volumeMounts",
    ] {
        assert!(container.get(key).is_none(), "{key}");
    }
    assert!(spec.get("volumes").is_none());
    // Another node is another template.
    let elsewhere = nic::render_anchor(&vm, &settings(), &vm.spec.nics[0], pool, "node-c").unwrap();
    assert_ne!(elsewhere.hash, anchor.hash);
    assert!(
        nic::anchor_matches(&anchor.pod, &anchor) && !nic::anchor_matches(&anchor.pod, &elsewhere)
    );
    // Security groups are reconciled in place; the template is unchanged.
    let mut changed = vm.clone();
    changed.spec.nics[0].security_groups = serde_json::from_value(json!(["db"])).unwrap();
    let regrouped =
        nic::render_anchor(&changed, &settings(), &changed.spec.nics[0], pool, "node-b").unwrap();
    assert_eq!(regrouped.hash, anchor.hash);
    assert!(nic::anchor_matches(&anchor.pod, &regrouped));
    let patch = nic::security_group_patch(&anchor.pod, &changed.spec.nics[0]).unwrap();
    assert_eq!(
        patch["metadata"]["labels"],
        json!({"sg.qrab.dev/web":null,"sg.qrab.dev/ssh":null,"sg.qrab.dev/db":""})
    );
    assert!(nic::security_group_patch(&regrouped.pod, &changed.spec.nics[0]).is_none());
    // An image change replaces the anchor.
    let mut image = vm.clone();
    image.spec.image = Some(format!(
        "registry.example.org/qrab/manager@sha256:{}",
        "b".repeat(64)
    ));
    let moved =
        nic::render_anchor(&image, &settings(), &image.spec.nics[0], pool, "node-b").unwrap();
    assert!(!nic::anchor_matches(&anchor.pod, &moved));
}

#[test]
fn vm_config_nics_carry_only_their_id_and_mac() {
    use qrab_operator::nic::NicEndpoint;
    let vm = networked();
    let boot = resources::GuestSize::of(&vm);
    let endpoints =
        [("lan", "10.244.128.9"), ("backup", "10.244.128.10")].map(|(name, ip)| NicEndpoint {
            name: name.into(),
            ip: ip.parse().unwrap(),
        });
    let desired = resources::render_attached(&vm, &settings(), boot, &endpoints).unwrap();
    let config: Value =
        serde_json::from_str(&desired.config.data.clone().unwrap()["vm.json"]).unwrap();
    assert_eq!(
        config["nics"],
        json!([
            {"id":"lan","mac":qrab_operator::nic::mac("owner-one","lan")},
            {"id":"backup","mac":qrab_operator::nic::mac("owner-one","backup")}
        ])
    );
    // The guest configures a static /32 per NIC from the seed.
    assert!(
        config["seed"]["network_config"]
            .as_str()
            .unwrap()
            .contains("10.244.128.9/32")
    );
    // NICs need no KVM: this TCG VM's Pod mounts qrab-node-agent's socket
    // claim itself and is not placed on KVM nodes, and the CRD has no rule
    // tying the two.
    let pod = serde_json::to_value(&desired.pod).unwrap();
    assert!(
        pod["spec"]["volumes"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"node-agent","persistentVolumeClaim":{"claimName":resources::NODE_AGENT_CLAIM,"readOnly":true}}))
    );
    assert!(
        pod["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .contains(
                &json!({"name":"node-agent","mountPath":"/run/qrab-node-agent","readOnly":true})
            )
    );
    assert!(pod["spec"].get("nodeSelector").is_none());
    assert!(!serde_json::to_string(&pod).unwrap().contains("hostPath"));
    assert!(config.get("kvm_source").is_none());
    assert!(resources::pod_matches(&desired.pod, &desired));
    let crd = qrab_operator::api::crd();
    let rules = crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["x-kubernetes-validations"]
        .as_array()
        .unwrap();
    assert!(
        rules
            .iter()
            .all(|r| !r["rule"].as_str().unwrap().contains("accelerator"))
    );
}

#[test]
fn vm_config_carries_nics_only_once_every_nic_has_an_address() {
    use qrab_operator::nic::NicEndpoint;
    let vm = networked();
    let boot = resources::GuestSize::of(&vm);
    assert!(resources::render(&vm, &settings()).is_err());
    let lan = NicEndpoint {
        name: "lan".into(),
        ip: "10.0.3.7".parse().unwrap(),
    };
    assert!(
        resources::render_attached(&vm, &settings(), boot, std::slice::from_ref(&lan)).is_err()
    );
    let endpoints = [
        lan,
        NicEndpoint {
            name: "backup".into(),
            ip: "fd00::9".parse().unwrap(),
        },
    ];
    let desired = resources::render_attached(&vm, &settings(), boot, &endpoints).unwrap();
    let config: Value =
        serde_json::from_str(&desired.config.data.clone().unwrap()["vm.json"]).unwrap();
    assert_eq!(
        config["nics"],
        json!([
            {"id":"lan","mac":qrab_operator::nic::mac("owner-one","lan")},
            {"id":"backup","mac":qrab_operator::nic::mac("owner-one","backup")}
        ])
    );
    // Without cloudInit the VM still gets a seed: meta-data plus static
    // network-config for each NIC, gateway and DNS through qrab-node-agent.
    let seed = &config["seed"];
    assert_eq!(
        seed["meta_data"],
        resources::seed_meta_data("owner-one", "test-vm")
    );
    assert!(seed.get("user_data").is_none());
    let lan_mac = qrab_operator::nic::mac("owner-one", "lan");
    let backup_mac = qrab_operator::nic::mac("owner-one", "backup");
    assert_eq!(
        seed["network_config"],
        resources::seed_network_config(&[
            resources::NicAddress {
                mac: lan_mac.clone(),
                address_cidr: "10.0.3.7/32".into(),
                gateway: Some("169.254.1.1".into()),
                nameservers: vec!["169.254.1.1".into()],
                dhcp: false,
            },
            resources::NicAddress {
                mac: backup_mac,
                address_cidr: "fd00::9/128".into(),
                gateway: None,
                nameservers: vec![],
                dhcp: false,
            },
        ])
    );
    let network = seed["network_config"].as_str().unwrap();
    assert!(network.contains(&format!("macaddress: \"{lan_mac}\"")));
    assert!(network.contains("- \"10.0.3.7/32\"\n"));
    assert!(network.contains("via: \"169.254.1.1\"\n        on-link: true\n"));
    // cloudInit keeps its hostname and user-data alongside the NICs.
    let mut configured = vm.clone();
    configured.spec.cloud_init =
        serde_json::from_value(json!({"hostname":"web-1","userData":"#cloud-config\n"})).unwrap();
    let with_user = resources::render_attached(&configured, &settings(), boot, &endpoints).unwrap();
    let with_user: Value =
        serde_json::from_str(&with_user.config.data.unwrap()["vm.json"]).unwrap();
    assert_eq!(with_user["seed"]["user_data"], "#cloud-config\n");
    assert_eq!(
        with_user["seed"]["meta_data"],
        resources::seed_meta_data("owner-one", "web-1")
    );
    assert_eq!(with_user["seed"]["network_config"], seed["network_config"]);
    // NIC changes reach the running manager through the ConfigMap; they are
    // not a new VM template (the manager plugs NICs while the guest runs).
    let mut moved = endpoints.clone();
    moved[0].ip = "10.0.3.8".parse().unwrap();
    let replaced = resources::render_attached(&vm, &settings(), boot, &moved).unwrap();
    assert_eq!(replaced.hash, desired.hash);
    assert_ne!(replaced.config.data, desired.config.data);
    let mut one = vm.clone();
    one.spec.nics.truncate(1);
    let fewer = resources::render_attached(&one, &settings(), boot, &endpoints[..1]).unwrap();
    assert_eq!(fewer.hash, desired.hash);
    let fewer: Value = serde_json::from_str(&fewer.config.data.unwrap()["vm.json"]).unwrap();
    assert_eq!(fewer["nics"].as_array().unwrap().len(), 1);
    // Without NICs nothing changes for existing VMs.
    let plain = resources::render(&self::vm(), &settings()).unwrap();
    let config: Value = serde_json::from_str(&plain.config.data.unwrap()["vm.json"]).unwrap();
    assert!(config.get("nics").is_none() && config.get("seed").is_none());
}

#[test]
fn invalid_nics_are_refused() {
    let mut cases = Vec::new();
    for nics in [
        json!([{"name":"lan"},{"name":"lan"}]),
        json!([{"name":"Lan"}]),
        json!([{"name":"-lan"}]),
        json!([{"name":"a-very-long-nic-name"}]),
        json!([{"name":"a"},{"name":"b"},{"name":"c"},{"name":"d"},{"name":"e"}]),
        json!([{"name":"lan","securityGroups":["web","web"]}]),
        json!([{"name":"lan","securityGroups":["Web"]}]),
        json!([{"name":"lan","securityGroups":["a","b","c","d","e","f","g","h","i"]}]),
    ] {
        let mut vm = vm();
        vm.spec.nics = serde_json::from_value(nics.clone()).unwrap();
        cases.push((nics, resources::validate(&vm, &settings())));
    }
    for (nics, result) in cases {
        assert!(
            matches!(result, Err(qrab_operator::Error::Invalid(_))),
            "{nics} accepted"
        );
    }
    let mut vm = vm();
    vm.spec.nics =
        serde_json::from_value(json!([{"name":"lan","securityGroups":["web"]},{"name":"b2"}]))
            .unwrap();
    resources::validate(&vm, &settings()).unwrap();
    let crd = api::crd();
    let nics = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
        ["nics"];
    assert_eq!(nics["maxItems"], 4);
    assert_eq!(nics["x-kubernetes-list-map-keys"], json!(["name"]));
    assert_eq!(nics["items"]["properties"]["securityGroups"]["maxItems"], 8);
}

#[test]
fn kvm_vms_and_networked_tcg_vms_with_nic_addresses_get_nic_root_ports() {
    let addressed = Settings {
        nic_addresses: Some(qrab_operator::address::Addressing {
            range: "10.244.128.0/29".parse().unwrap(),
            frr_namespace: "frr-k8s-system".into(),
            routes: qrab_operator::address::NicRoutes::Cilium,
            masquerade: true,
        }),
        ..settings()
    };
    let config = |vm: &VirtualMachine, settings: &Settings| -> Value {
        let desired = resources::render(vm, settings).unwrap();
        serde_json::from_str(&desired.config.data.unwrap()["vm.json"]).unwrap()
    };
    let mut kvm = vm();
    kvm.spec.accelerator = qrab_operator::api::Accelerator::Kvm;
    assert_eq!(config(&kvm, &addressed)["nic_slots"], 4);
    // Without stable addresses no VM can have NICs. A TCG VM gets the ports
    // with its first NIC, so a TCG VM without NICs keeps its config.
    assert!(config(&kvm, &settings()).get("nic_slots").is_none());
    assert!(config(&vm(), &addressed).get("nic_slots").is_none());
    let tcg = networked();
    let endpoints = [("lan", "10.244.128.1"), ("backup", "10.244.128.2")].map(|(name, ip)| {
        qrab_operator::nic::NicEndpoint {
            name: name.into(),
            ip: ip.parse().unwrap(),
        }
    });
    let desired =
        resources::render_attached(&tcg, &addressed, resources::GuestSize::of(&tcg), &endpoints)
            .unwrap();
    let networked: Value = serde_json::from_str(&desired.config.data.unwrap()["vm.json"]).unwrap();
    assert_eq!(networked["nic_slots"], 4);
}
