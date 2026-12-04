//! Metadata the operator's modules share: the labels and annotations they
//! all read and VM ownership of child objects.
use crate::api::VirtualMachine;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{Resource, ResourceExt};

pub const HASH: &str = "qrab.dev/template-hash";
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
