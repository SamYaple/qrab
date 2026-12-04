//! Rendering and fencing decisions of stable NIC addresses.
#![cfg(feature = "node-agent")]
use k8s_openapi::api::core::v1::Node;
use kube::api::DynamicObject;
use qrab_operator::address::{
    Addressing, SKIP_MASQUERADE, fence_patch, render_pool, render_route, selects, stranded,
};
use qrab_operator::api::VirtualMachine;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn object(value: Value) -> DynamicObject {
    serde_json::from_value(value).unwrap()
}

fn pool() -> DynamicObject {
    object(
        json!({"apiVersion":"cilium.io/v2alpha1","kind":"CiliumPodIPPool",
        "metadata":{"name":"qrab-nic-10-244-128-9","labels":{"qrab.dev/nic":"lan"}}}),
    )
}

fn base(routers: Value, selector: Value) -> DynamicObject {
    object(
        json!({"apiVersion":"frrk8s.metallb.io/v1beta1","kind":"FRRConfiguration",
        "metadata":{"name":"node-a","namespace":"frr-k8s-system"},
        "spec":{"nodeSelector":selector,"bgp":{"routers":routers}}}),
    )
}

fn node(labels: Value, ready: &str) -> Node {
    serde_json::from_value(json!({"metadata":{"name":"node-a","labels":labels},
        "status":{"conditions":[{"type":"Ready","status":ready}]}}))
    .unwrap()
}

#[test]
fn routes_keep_the_base_vrf_and_neighbor_settings_but_only_send_the_nic_address() {
    let base = base(
        json!([{"asn":64512,"vrf":"red","id":"192.0.2.11","neighbors":[
            {"address":"192.0.2.1","asn":64513,"holdTime":"9s","toReceive":{"allowed":{"mode":"all"}}}]}]),
        json!({"matchLabels":{"kubernetes.io/hostname":"node-a"}}),
    );
    let route = render_route(&base, &pool(), "frr").unwrap();
    assert_eq!(route.metadata.namespace.as_deref(), Some("frr"));
    assert_eq!(
        route.data["spec"]["bgp"]["routers"],
        json!([{"asn":64512,"vrf":"red","prefixes":["10.244.128.9/32"],"neighbors":[
            {"address":"192.0.2.1","asn":64513,"holdTime":"9s",
             "toAdvertise":{"allowed":{"mode":"filtered","prefixes":["10.244.128.9/32"]}}}]}])
    );
}

#[test]
fn ambiguous_bases_are_refused() {
    let selector = json!({"matchLabels":{"kubernetes.io/hostname":"node-a"}});
    let two = base(json!([{"asn":1},{"asn":2}]), selector.clone());
    assert!(render_route(&two, &pool(), "frr").is_err());
    let expressions = base(
        json!([{"asn":1}]),
        json!({"matchExpressions":[{"key":"kubernetes.io/hostname","operator":"In","values":["node-a"]}]}),
    );
    assert!(render_route(&expressions, &pool(), "frr").is_err());
    let host = node(json!({"kubernetes.io/hostname":"node-a"}), "True");
    assert!(!selects(&expressions, &host));
    assert!(selects(&base(json!([{"asn":1}]), selector.clone()), &host));
    assert!(!selects(
        &base(json!([{"asn":1}]), selector),
        &node(json!({"kubernetes.io/hostname":"node-b"}), "True")
    ));
}

#[test]
fn only_dead_or_missing_nodes_without_a_bound_pod_lose_the_pool() {
    let held = |name: &str| {
        object(json!({"apiVersion":"cilium.io/v2","kind":"CiliumNode",
            "metadata":{"name":name,"resourceVersion":"3"},
            "spec":{"ipam":{"pools":{
                "allocated":[{"pool":"default"},{"pool":"qrab-nic-10-244-128-9"}],
                "requested":[{"pool":"qrab-nic-10-244-128-9"}]}}}}))
    };
    let cilium_nodes = [held("node-a"), held("gone"), held("bound")];
    let nodes = [
        node(json!({}), "False"),
        serde_json::from_value(json!({"metadata":{"name":"bound"},"status":{"conditions":[{"type":"Ready","status":"False"}]}})).unwrap(),
    ];
    let bound = BTreeSet::from(["bound".to_owned()]);
    let names: Vec<_> = stranded("qrab-nic-10-244-128-9", &cilium_nodes, &nodes, &bound)
        .iter()
        .map(|cn| cn.metadata.name.clone().unwrap())
        .collect();
    assert_eq!(names, ["node-a", "gone"]);
    assert!(stranded("other", &cilium_nodes, &nodes, &bound).is_empty());
    assert_eq!(
        fence_patch(&cilium_nodes[0], "qrab-nic-10-244-128-9"),
        json!({"metadata":{"resourceVersion":"3"},"spec":{"ipam":{"pools":{
            "allocated":[{"pool":"default"}],"requested":[]}}}})
    );
}

fn nic_vm() -> VirtualMachine {
    serde_json::from_value(json!({
        "apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine",
        "metadata":{"name":"test-vm","namespace":"qrab","uid":"vm-uid"},
        "spec":{"stateVolumeClaim":"state","nics":[{"name":"lan"}]}}))
    .unwrap()
}

fn skip_masquerade(masquerade: bool) -> Option<String> {
    let pool = render_pool(
        &nic_vm(),
        "lan",
        "10.244.128.9".parse().unwrap(),
        masquerade,
    )
    .unwrap();
    pool.metadata
        .annotations
        .unwrap()
        .get(SKIP_MASQUERADE)
        .cloned()
}

fn env(pairs: &[(&str, &str)]) -> Result<Option<Addressing>, String> {
    Addressing::from_env(|name| {
        pairs
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    })
}

const RANGE: (&str, &str) = ("QRAB_NIC_ADDRESS_RANGE", "10.244.128.0/17");

#[test]
fn unmasqueraded_nic_pools_keep_the_guests_address() {
    assert_eq!(skip_masquerade(false).as_deref(), Some("true"));
    assert_eq!(SKIP_MASQUERADE, "ipam.cilium.io/skip-masquerade");
}

#[test]
fn masqueraded_nic_pools_say_so() {
    // Cilium skips masquerading only for "true"; "false" states the choice,
    // and contrib/kubernetes/operator/nics/nic-addresses.yaml requires the
    // configured value.
    assert_eq!(skip_masquerade(true).as_deref(), Some("false"));
}

#[test]
fn masquerade_is_on_unless_set_off() {
    assert!(env(&[RANGE]).unwrap().unwrap().masquerade);
    let off = env(&[RANGE, ("QRAB_NIC_MASQUERADE", "false")])
        .unwrap()
        .unwrap();
    assert!(!off.masquerade);
    let on = env(&[RANGE, ("QRAB_NIC_MASQUERADE", "true")])
        .unwrap()
        .unwrap();
    assert!(on.masquerade);
}

#[test]
fn masquerade_values_parse_strictly() {
    for bad in ["", "TRUE", "1", "yes", " true"] {
        let error = env(&[RANGE, ("QRAB_NIC_MASQUERADE", bad)]).unwrap_err();
        assert!(error.starts_with("QRAB_NIC_MASQUERADE="), "{error}");
        // Refused even before NIC addresses are configured.
        assert!(env(&[("QRAB_NIC_MASQUERADE", bad)]).is_err());
    }
}
