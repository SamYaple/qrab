//! The VM's cloud-init NoCloud seed: its meta-data and user-data.
use super::*;
use crate::api::CloudInit;

/// Bytes of `spec.cloudInit.userData`; the manager bounds the whole seed at 64 KiB.
pub const USER_DATA_LIMIT: usize = 32 * 1024;

/// Errors never quote user-data: it may hold secrets and errors reach status.
pub(super) fn validate_cloud_init(cloud_init: &CloudInit) -> Result<()> {
    if cloud_init
        .hostname
        .as_ref()
        .is_some_and(|h| !valid_name(h, 63))
    {
        return Err(Error::Invalid(
            "cloudInit.hostname must be a DNS label of 1..63 lowercase letters, digits or hyphens"
                .into(),
        ));
    }
    if cloud_init
        .user_data
        .as_ref()
        .is_some_and(|u| u.len() > USER_DATA_LIMIT)
    {
        return Err(Error::Invalid(format!(
            "cloudInit.userData must be at most {USER_DATA_LIMIT} bytes"
        )));
    }
    Ok(())
}

/// NoCloud meta-data: the immutable VM UID as instance-id, so cloud-init runs
/// its per-instance modules once per VM, and the guest hostname. It is a JSON
/// object: cloud-init reads it as YAML, of which JSON is a subset, and
/// CirrOS's own NoCloud reader accepts only JSON. Values stay strings, even
/// a hostname such as `no` or `0123`.
///
/// ```
/// use qrab_operator::resources::seed_meta_data;
/// assert_eq!(
///     seed_meta_data("7c1d", "no"),
///     "{\"instance-id\":\"7c1d\",\"local-hostname\":\"no\"}\n"
/// );
/// ```
pub fn seed_meta_data(instance_id: &str, hostname: &str) -> String {
    format!(
        "{}\n",
        json!({"instance-id": instance_id, "local-hostname": hostname})
    )
}

/// The manager's `seed` config: the meta-data and `spec.cloudInit`'s
/// user-data.
pub(super) fn seed(vm: &VirtualMachine, uid: &str) -> Value {
    let cloud_init = vm.spec.cloud_init.clone().unwrap_or_default();
    let hostname = cloud_init.hostname.clone().unwrap_or_else(|| vm.name_any());
    let mut seed = json!({"meta_data": seed_meta_data(uid, &hostname)});
    if let Some(user_data) = &cloud_init.user_data {
        seed["user_data"] = json!(user_data);
    }
    seed
}
