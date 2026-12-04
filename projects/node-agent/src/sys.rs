//! Kernel side: entering a Pod's network namespace, the tap, vhost-net and
//! KVM devices, and applying a [`NicPlan`]. Everything here needs the agent's
//! privileges (CAP_SYS_ADMIN for setns, CAP_NET_ADMIN in the target
//! namespace) and host PIDs.
use crate::process::Process;
use crate::{plan::NicPlan, plan::UPLINK};
use rustix::ioctl::{IntegerSetter, Opcode, Updater, opcode};
use std::{
    ffi::{c_char, c_int, c_short},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    net::Ipv4Addr,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    path::Path,
    process::{Command, Stdio},
};

const TUN: &str = "/dev/net/tun";
const VHOST_NET: &str = "/dev/vhost-net";
/// The KVM device VM Pods receive descriptors of; a node without it serves
/// only NICs.
pub const KVM: &str = "/dev/kvm";
const IFF_TAP: c_short = 0x0002;
const IFF_NO_PI: c_short = 0x1000;
const IFF_MULTI_QUEUE: c_short = 0x0100;
const IFF_VNET_HDR: c_short = 0x4000;
const TAP_FLAGS: c_short = IFF_TAP | IFF_NO_PI | IFF_MULTI_QUEUE | IFF_VNET_HDR;
const TUNSETIFF: Opcode = opcode::write::<c_int>(b'T', 202);
const TUNSETPERSIST: Opcode = opcode::write::<c_int>(b'T', 203);
const IFNAMSIZ: usize = 16;

/// The node devices the datapath needs. Opening vhost-net also loads the
/// `vhost_net` module on demand (its devname alias).
pub fn check_devices() -> Result<(), String> {
    for device in [TUN, VHOST_NET] {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(device)
            .map_err(|e| {
                format!(
                    "{device} is unusable on this node ({e}); load the tun and vhost_net modules"
                )
            })?;
    }
    Ok(())
}

/// Run `f` in a configured host/test namespace. Authorized Pod resources use
/// an already-open descriptor through [`in_namespace`], not a later PID path.
pub fn in_netns<T: Send + 'static>(
    ns: &Path,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    in_namespace(File::open(ns)?, f)
}

/// Enter an already-open namespace on a dedicated worker. Authorized Pod
/// resources use this form, so a later numeric PID lookup cannot replace it.
pub fn in_namespace<T: Send + 'static>(
    ns: File,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    std::thread::spawn(move || {
        rustix::thread::move_into_link_name_space(
            ns.as_fd(),
            Some(rustix::thread::LinkNameSpaceType::Network),
        )?;
        f()
    })
    .join()
    .map_err(|_| io::Error::other("network namespace worker panicked"))?
}

/// `ip <args>` in the calling thread's network namespace.
pub fn ip(args: &[String]) -> io::Result<String> {
    let output = Command::new("ip")
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(io::Error::other(format!(
        "ip {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn ip_words(args: &[&str]) -> io::Result<String> {
    ip(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
}

#[repr(C)]
struct IfReq {
    name: [c_char; IFNAMSIZ],
    flags: c_short,
    _pad: [u8; 22],
}

fn tun_attach(name: &str) -> io::Result<OwnedFd> {
    if name.is_empty() || name.len() >= IFNAMSIZ {
        return Err(io::Error::other("invalid tap name"));
    }
    let file = OpenOptions::new().read(true).write(true).open(TUN)?;
    let mut request = IfReq {
        name: [0; IFNAMSIZ],
        flags: TAP_FLAGS,
        _pad: [0; 22],
    };
    for (slot, byte) in request.name.iter_mut().zip(name.bytes()) {
        *slot = byte as c_char;
    }
    // SAFETY: TUNSETIFF reads an ifreq from a valid pointer to a properly
    // sized, initialized struct for the duration of the call.
    unsafe { rustix::ioctl::ioctl(&file, Updater::<TUNSETIFF, IfReq>::new(&mut request)) }?;
    Ok(file.into())
}

/// Create the persistent multiqueue tap in the calling thread's namespace.
/// The device outlives this descriptor; queues attach later.
pub fn create_persistent_tap(name: &str) -> io::Result<()> {
    let queue = tun_attach(name)?;
    // SAFETY: TUNSETPERSIST takes an integer argument on a tun descriptor.
    unsafe { rustix::ioctl::ioctl(&queue, IntegerSetter::<TUNSETPERSIST>::new_usize(1)) }?;
    Ok(())
}

/// Attach `count` new queues to an existing tap in the calling thread's
/// namespace.
pub fn open_tap_queues(name: &str, count: u8) -> io::Result<Vec<OwnedFd>> {
    (0..count).map(|_| tun_attach(name)).collect()
}

pub fn open_vhost(count: u8) -> io::Result<Vec<OwnedFd>> {
    (0..count)
        .map(|_| {
            Ok(OpenOptions::new()
                .read(true)
                .write(true)
                .open(VHOST_NET)?
                .into())
        })
        .collect()
}

/// A fresh read-write `/dev/kvm` descriptor (close-on-exec here; the manager
/// keeps it open across its exec of QEMU).
pub fn open_kvm() -> io::Result<OwnedFd> {
    Ok(OpenOptions::new().read(true).write(true).open(KVM)?.into())
}

/// Whether the tap exists in the calling thread's namespace.
pub fn tap_exists(name: &str) -> bool {
    ip_words(&["-o", "link", "show", "dev", name]).is_ok()
}

/// PIDs holding a queue of the named tap (from tun's `iff:` fdinfo line).
/// Tap names are unique per node, so a holder anywhere means the NIC is in
/// use and handing out more queues would split its traffic.
pub fn tap_holders(proc_root: &Path, name: &str) -> Vec<i32> {
    let wanted = format!("iff:\t{name}");
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            fs::read_dir(proc_root.join(pid.to_string()).join("fdinfo"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|fd| {
                    fs::read_to_string(fd.path()).is_ok_and(|t| t.lines().any(|l| l == wanted))
                })
        })
        .collect()
}

/// Held processes of the Pod, including sandbox and containers. Membership
/// and subsequent resource reads use the same proc directory descriptor.
pub fn processes_of_pod(proc_root: &Path, uid: &str) -> Vec<Process> {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut processes: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| Process::open(proc_root, pid).ok())
        .filter(|process| process.pod_uid().ok().as_deref() == Some(uid))
        .collect();
    processes.sort_unstable_by_key(Process::pid);
    processes
}

/// The first IPv4 nameserver the Pod's own resolver uses.
pub fn pod_resolver(process: &Process) -> Option<Ipv4Addr> {
    crate::plan::resolver(
        &process
            .read_root_text(Path::new("etc/resolv.conf"), 16 * 1024)
            .ok()?,
    )
}

fn write_sysctl(key: &str, value: &str) -> io::Result<()> {
    let path = Path::new("/proc/sys").join(key);
    OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| f.write_all(value.as_bytes()))
        .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
}

fn nft(ruleset: &str) -> io::Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(ruleset.as_bytes())?;
    let output = child.wait_with_output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "nft: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Apply `plan` in the calling thread's (anchor) namespace: create the tap
/// if needed, route the guest's /32 and gateway to it, redirect DNS when a
/// resolver is given, and finally take the address off `eth0`. Re-applying
/// a finished plan changes nothing. Returns the tap's MTU, which the DHCP
/// responder offers the guest.
pub fn apply(plan: &NicPlan, resolver: Option<Ipv4Addr>) -> io::Result<u32> {
    if !tap_exists(&plan.tap) {
        create_persistent_tap(&plan.tap)?;
    }
    let uplink = ip_words(&["-o", "link", "show", "dev", UPLINK])?;
    let mtu =
        crate::plan::mtu(&uplink).ok_or_else(|| io::Error::other("cannot read the eth0 MTU"))?;
    for command in plan.link_commands(mtu) {
        ip(&command)?;
    }
    for (key, value) in plan.sysctls() {
        write_sysctl(&key, value)?;
    }
    if let Some(resolver) = resolver {
        nft(&plan.dns_ruleset(resolver))?;
    }
    ip(&plan.uplink_placeholder())?;
    let held = ip_words(&["-o", "-4", "addr", "show", "dev", UPLINK])?;
    if held.contains(&format!("inet {}/", plan.guest_ip)) {
        ip(&plan.uplink_release())?;
    }
    if ip_words(&["-4", "route", "show", "default"])?
        .trim()
        .is_empty()
    {
        return Err(io::Error::other(
            "the anchor has no default route (it was flushed with eth0's last address); recreate the anchor Pod",
        ));
    }
    Ok(mtu)
}

/// The host's network namespace (the agent runs with host PIDs).
pub fn host_netns(proc_root: &Path) -> std::path::PathBuf {
    proc_root.join("1/ns/net")
}

/// Offset of the reply's DHCP message type value (option 53 comes first).
const HEADER_KIND_OFFSET: usize = 242;

/// Serve DHCP for one tap until `stop` is set: a UDP socket on port 67 in
/// the anchor's namespace, bound to the tap, answering only the current MAC.
/// The socket keeps the namespace alive, so the caller stops it when the
/// anchor goes. Bind/setup complete before success is returned. Each request
/// reads one whole lease snapshot, so applied DNS/address/MTU changes do not
/// need a socket restart.
pub fn serve_dhcp(
    netns: File,
    tap: String,
    lease: std::sync::Arc<std::sync::RwLock<crate::dhcp::Lease>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    let interface = tap.clone();
    // The UDP socket retains this namespace for subsequent I/O, regardless
    // of the serving thread's namespace. Setup errors must reach plumbing
    // before it can publish readiness, rather than only a background log.
    let socket = in_namespace(netns, move || socket2_udp(&interface))?;
    std::thread::Builder::new().name(format!("dhcp-{tap}")).spawn(move || {
        let run = || -> io::Result<()> {
            let mut buffer = [0u8; 1500];
            let address = lease.read().unwrap_or_else(|e| e.into_inner()).ip;
            eprintln!("{}", serde_json::json!({"event":"dhcp_serving","detail":{"tap":tap,"address":address}}));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let (n, from) = match socket.recv_from(&mut buffer) {
                    Ok(received) => received,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                    Err(e) => return Err(e),
                };
                let current = *lease.read().unwrap_or_else(|e| e.into_inner());
                if let Some(reply) = crate::dhcp::reply(&buffer[..n], &current) {
                    socket.send_to(&reply, (Ipv4Addr::BROADCAST, 68))?;
                    eprintln!("{}", serde_json::json!({"event":"dhcp_reply","detail":{"tap":tap,"from":from.to_string(),"kind":reply[HEADER_KIND_OFFSET]}}));
                }
            }
            Ok(())
        };
        let outcome = run();
        // Release port 67 before publishing exit. A replacement must not
        // race a failed worker that still owns the old socket.
        drop(socket);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Err(error) = outcome {
            eprintln!("{}", serde_json::json!({"event":"dhcp_failed","detail":{"tap":tap,"error":error.to_string()}}));
        }
    })?;
    Ok(())
}

fn socket2_udp(tap: &str) -> io::Result<std::net::UdpSocket> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 67))?;
    // rustix has no SO_BINDTODEVICE option.
    // SAFETY: the name is valid for its length for the duration of the call.
    if unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            tap.as_ptr().cast(),
            tap.len() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dhcp_namespace_setup_must_succeed_before_the_responder_is_reported_started() {
        let namespace = tempfile::tempfile().unwrap();
        let lease = crate::dhcp::Lease {
            mac: [2, 0, 0, 0, 0, 1],
            ip: "10.99.0.7".parse().unwrap(),
            seconds: 600,
            dns: Some(crate::GUEST_GATEWAY),
            mtu: None,
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A regular file cannot be entered as a network namespace, even
        // when this fixture runs with namespace capabilities.
        assert!(
            super::serve_dhcp(
                namespace,
                "missing0".into(),
                std::sync::Arc::new(std::sync::RwLock::new(lease)),
                stop,
            )
            .is_err()
        );
    }

    const POD: &str = "6b9f0c44-0000-4000-8000-0000000000cc";

    /// A proc root where pid 5 is a host-user lookalike of [`POD`], pid 7 an
    /// older process of it, pid 9 its selected anchor container and pid 11 an
    /// unrelated host service.
    fn pod_processes() -> tempfile::TempDir {
        let proc_root = tempfile::tempdir().unwrap();
        let cgroup = format!(
            "0::/kubepods.slice/kubepods-pod{}.slice/cri-containerd-x.scope\n",
            POD.replace('-', "_")
        );
        for pid in ["5", "7", "9", "11"] {
            let dir = proc_root.path().join(pid);
            std::fs::create_dir_all(dir.join("root")).unwrap();
            let owner = match pid {
                "5" => format!(
                    "0::/user.slice/user-1002.slice/user@1002.service/app.slice/qrab-audit-pod{POD}.scope\n"
                ),
                "11" => "0::/system.slice/other.scope\n".to_owned(),
                _ => cgroup.clone(),
            };
            std::fs::write(dir.join("cgroup"), owner).unwrap();
        }
        proc_root
    }

    #[test]
    fn only_a_kubelet_cgroup_makes_a_process_the_pods() {
        let proc_root = pod_processes();
        assert!(
            crate::process::Process::open(proc_root.path(), 5)
                .unwrap()
                .pod_uid()
                .is_err()
        );
        assert_eq!(
            processes_of_pod(proc_root.path(), POD)
                .iter()
                .map(crate::process::Process::pid)
                .collect::<Vec<_>>(),
            [7, 9]
        );
        assert!(
            processes_of_pod(proc_root.path(), "00000000-0000-4000-8000-000000000000").is_empty()
        );
    }

    use super::*;
}
