//! Metadata the operator's modules share: the labels and annotations they
//! all read and VM ownership of child objects.
//! Its declared-field comparison decides whether a live object still
//! matches its render.
use crate::api::VirtualMachine;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{Resource, ResourceExt};
use serde_json::Value;

pub const HASH: &str = "qrab.dev/template-hash";
#[cfg(feature = "node-agent")]
pub const NIC_LABEL: &str = "qrab.dev/nic";
pub const OWNER_UID: &str = "qrab.dev/owner-uid";

pub fn owned<K: Resource<DynamicType = ()>>(resource: &K, vm: &VirtualMachine) -> bool {
    owned_meta(resource.meta(), vm)
}

/// `owned` by an object's metadata alone, for objects of any type.
pub fn owned_meta(meta: &ObjectMeta, vm: &VirtualMachine) -> bool {
    meta.owner_references.as_ref().is_some_and(|owners| {
        owners.iter().any(|o| {
            o.controller == Some(true)
                && Some(o.uid.clone()) == vm.uid()
                && o.kind == "VirtualMachine"
                && o.name == vm.name_any()
        })
    })
}

/// Compare only declared fields: the API server adds defaults to stored Pods.
/// Arrays retain their declared membership, except injected default tolerations.
pub(crate) fn contains(actual: &Value, desired: &Value) -> bool {
    match (actual, desired) {
        (Value::Object(a), Value::Object(d)) => d.iter().all(|(key, value)| {
            if key == "tolerations" {
                return value.as_array().is_some_and(|want| {
                    a.get(key).and_then(Value::as_array).is_some_and(|have| {
                        want.iter().all(|v| have.iter().any(|h| contains(h, v)))
                    })
                });
            }
            a.get(key).is_some_and(|v| contains(v, value))
        }),
        (Value::Array(a), Value::Array(d)) => {
            a.len() == d.len() && a.iter().zip(d).all(|(a, d)| contains(a, d))
        }
        _ => actual == desired,
    }
}

pub(crate) fn dns_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}
