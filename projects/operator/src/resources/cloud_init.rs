//! The VM's cloud-init NoCloud seed: its meta-data and user-data.
use super::*;
use crate::api::CloudInit;
#[cfg(feature = "node-agent")]
use crate::nic::GUEST_GATEWAY;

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

#[cfg(feature = "node-agent")]
/// A YAML double-quoted scalar. JSON string syntax is valid YAML, so a value
/// such as `no` or `0123` stays a string.
pub(super) fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).expect("string serializes")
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

#[cfg(feature = "node-agent")]
/// Each NIC's static address: the NIC's pool address as a host address,
/// reached through qrab-node-agent's fixed gateway on the tap, which also
/// forwards DNS. The guest configures itself from the seed; qrab-node-agent's
/// DHCP responder offers the same address to a guest that asks.
pub fn nic_addresses(uid: &str, nics: &[NicEndpoint]) -> Vec<NicAddress> {
    nics.iter()
        .map(|nic| NicAddress {
            mac: nic_mac(uid, &nic.name),
            address_cidr: match nic.ip {
                std::net::IpAddr::V4(ip) => format!("{ip}/32"),
                std::net::IpAddr::V6(ip) => format!("{ip}/128"),
            },
            gateway: nic.ip.is_ipv4().then(|| GUEST_GATEWAY.to_string()),
            nameservers: if nic.ip.is_ipv4() {
                vec![GUEST_GATEWAY.to_string()]
            } else {
                Vec::new()
            },
            dhcp: false,
        })
        .collect()
}

#[cfg(feature = "node-agent")]
/// One guest NIC's static address for NoCloud network-config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicAddress {
    /// Guest MAC, matched to name the interface.
    pub mac: String,
    /// Address with prefix length, e.g. `10.0.0.5/32`.
    pub address_cidr: String,
    pub gateway: Option<String>,
    pub nameservers: Vec<String>,
    /// Configure by DHCP instead (qrab-node-agent's responder offers the lease).
    pub dhcp: bool,
}

#[cfg(feature = "node-agent")]
/// cloud-init network-config v2 for static addresses: NIC `i` is matched by
/// MAC and named `eth{i}`. A host address (/32 or /128) reaches its gateway
/// `on-link`, since the gateway lies outside the interface's own prefix.
///
/// ```
/// use qrab_operator::resources::{seed_network_config, NicAddress};
/// let yaml = seed_network_config(&[NicAddress {
///     mac: "52:54:00:12:34:56".into(),
///     address_cidr: "10.0.0.5/32".into(),
///     gateway: Some("10.0.0.1".into()),
///     nameservers: vec!["10.0.0.53".into()],
///     dhcp: false,
/// }]);
/// assert!(yaml.starts_with("version: 2\nethernets:\n  eth0:\n"));
/// assert!(yaml.contains("        on-link: true\n"));
/// ```
pub fn seed_network_config(nics: &[NicAddress]) -> String {
    if nics.is_empty() {
        return "version: 2\nethernets: {}\n".into();
    }
    let mut yaml = String::from("version: 2\nethernets:\n");
    for (index, nic) in nics.iter().enumerate() {
        let name = format!("eth{index}");
        if nic.dhcp {
            yaml += &format!(
                "  {name}:\n    match:\n      macaddress: {}\n    set-name: {}\n    dhcp4: true\n",
                yaml_string(&nic.mac.to_ascii_lowercase()),
                yaml_string(&name)
            );
            continue;
        }
        yaml += &format!(
            "  {name}:\n    match:\n      macaddress: {}\n    set-name: {}\n    addresses:\n      - {}\n",
            yaml_string(&nic.mac.to_ascii_lowercase()),
            yaml_string(&name),
            yaml_string(&nic.address_cidr)
        );
        if let Some(gateway) = &nic.gateway {
            let v6 = gateway.contains(':');
            let host = nic
                .address_cidr
                .rsplit_once('/')
                .is_some_and(|(_, prefix)| prefix == if v6 { "128" } else { "32" });
            yaml += &format!(
                "    routes:\n      - to: {}\n        via: {}\n",
                yaml_string(if v6 { "::/0" } else { "0.0.0.0/0" }),
                yaml_string(gateway)
            );
            if host {
                yaml += "        on-link: true\n";
            }
        }
        if !nic.nameservers.is_empty() {
            yaml += "    nameservers:\n      addresses:\n";
            for server in &nic.nameservers {
                yaml += &format!("        - {}\n", yaml_string(server));
            }
        }
    }
    yaml
}
