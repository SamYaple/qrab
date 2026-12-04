//! Real kernel check in throwaway network namespaces: the plan applied to a
//! stand-in anchor, and a tap queue passed over the wire protocol to a
//! process in another namespace still carries frames. Needs root
//! (CAP_SYS_ADMIN, CAP_NET_ADMIN), `ip`, /dev/net/tun and /dev/vhost-net;
//! skipped with a printed reason otherwise.
use qrab_node_agent::{identity, plan::NicPlan, sys, wire};
use rustix::{
    net::{AddressFamily, RecvFlags, SocketType, eth, sockopt::Timeout},
    thread::UnshareFlags,
};
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

/// A network namespace kept alive by a parked thread.
struct Netns {
    path: PathBuf,
    done: mpsc::Sender<()>,
}

impl Netns {
    fn new() -> Self {
        let (ready, path) = mpsc::channel();
        let (done, wait) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            // SAFETY: a new network namespace leaves the descriptor table shared.
            unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWNET) }.expect("unshare");
            let tid = rustix::thread::gettid();
            ready
                .send(PathBuf::from(format!("/proc/self/task/{tid}/ns/net")))
                .unwrap();
            let _ = wait.recv();
        });
        Self {
            path: path.recv().unwrap(),
            done,
        }
    }
}

impl Drop for Netns {
    fn drop(&mut self) {
        let _ = self.done.send(());
    }
}

#[test]
fn a_same_uid_sandbox_replacement_uses_a_new_namespace_token() {
    // Can run inside an isolated user namespace; this fixture changes no host
    // link, route or Kubernetes Pod.
    if !rustix::process::geteuid().is_root() {
        eprintln!("skipped: needs namespace creation privileges");
        return;
    }
    let first = Netns::new();
    let next = Netns::new();
    let root = proc_root();
    let process = root.path().join("7");
    std::fs::create_dir_all(process.join("ns")).unwrap();
    let uid = "6b9f0c44-0000-4000-8000-0000000000dd";
    std::fs::write(
        process.join("cgroup"),
        format!("0::/kubepods/pod{uid}/{}\n", "1".repeat(64)),
    )
    .unwrap();
    let link = process.join("ns/net");
    std::os::unix::fs::symlink(&first.path, &link).unwrap();
    let old = qrab_node_agent::anchor::Anchor::find(root.path(), &observed_anchor(uid)).unwrap();
    let token = old.token();
    sys::in_namespace(old.namespace().unwrap(), || {
        ip("link add oldonly0 type dummy").map(drop)
    })
    .unwrap();
    assert_eq!(
        qrab_node_agent::anchor::Anchor::find(root.path(), &observed_anchor(uid))
            .unwrap()
            .token(),
        token
    );

    // Both same-UID generations remain live. The newer API container ID,
    // not the lower PID or the old process's continued existence, selects B.
    let newer = root.path().join("9");
    std::fs::create_dir_all(newer.join("ns")).unwrap();
    std::fs::write(
        newer.join("cgroup"),
        format!("0::/kubepods/pod{uid}/{}\n", "2".repeat(64)),
    )
    .unwrap();
    std::os::unix::fs::symlink(&next.path, newer.join("ns/net")).unwrap();
    let mut current = observed_anchor(uid);
    current
        .status
        .as_mut()
        .unwrap()
        .container_statuses
        .as_mut()
        .unwrap()[0]
        .container_id = Some(format!("containerd://{}", "2".repeat(64)));
    assert!(old.ensure_current().is_ok());
    assert!(old.ensure_for(&current).is_err());
    let replacement = qrab_node_agent::anchor::Anchor::find(root.path(), &current).unwrap();
    assert_eq!(replacement.process().pid(), 9);
    assert_ne!(replacement.token(), token);
    let original_task = first.path.clone();
    drop(first);
    for _ in 0..100 {
        if !original_task.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!original_task.exists(), "the old namespace's task exited");
    // The descriptor still pins exactly the old resource after task exit;
    // the replacement has no old interface. PID/name reuse cannot join them.
    assert!(
        sys::in_namespace(old.namespace().unwrap(), || ip("-o link show"))
            .unwrap()
            .contains("oldonly0")
    );
    assert!(
        !sys::in_namespace(replacement.namespace().unwrap(), || ip("-o link show"))
            .unwrap()
            .contains("oldonly0")
    );
}

/// A fixture proc root whose PID 1 holds this test's own network namespace,
/// standing in for the host's.
fn proc_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("1/ns")).unwrap();
    std::os::unix::fs::symlink("/proc/self/ns/net", root.path().join("1/ns/net")).unwrap();
    root
}

fn observed_anchor(uid: &str) -> k8s_openapi::api::core::v1::Pod {
    serde_json::from_value(serde_json::json!({
        "metadata":{"uid":uid},
        "spec":{"containers":[{"name":qrab_node_agent::ANCHOR_CONTAINER,"image":"fixture"}]},
        "status":{"containerStatuses":[{"name":qrab_node_agent::ANCHOR_CONTAINER,"image":"fixture","imageID":"fixture",
            "ready":false,"restartCount":0,"containerID":format!("containerd://{}", "1".repeat(64)),"state":{"running":{}}}]}
    })).unwrap()
}

fn ip(words: &str) -> io::Result<String> {
    sys::ip(&words.split(' ').map(str::to_owned).collect::<Vec<_>>())
}

fn packet_socket(ifname: &str) -> io::Result<OwnedFd> {
    let socket = rustix::net::socket(AddressFamily::PACKET, SocketType::RAW, Some(eth::ALL))?;
    let index = rustix::net::netdevice::name_to_index(&socket, ifname)?;
    // rustix has no AF_PACKET socket address.
    // SAFETY: sockaddr_ll is plain data; zero is a valid starting value.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
    address.sll_ifindex = index as i32;
    // SAFETY: the pointer and length describe a live sockaddr_ll.
    if unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&address as *const libc::sockaddr_ll).cast(),
            std::mem::size_of_val(&address) as u32,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    rustix::net::sockopt::set_socket_timeout(&socket, Timeout::Recv, Some(Duration::from_secs(2)))?;
    Ok(socket)
}

/// Wait for a frame carrying `marker` on a packet socket.
fn saw(socket: &OwnedFd, marker: &[u8]) -> bool {
    let mut buffer = [0u8; 2048];
    for _ in 0..50 {
        let n = match rustix::net::recv(socket, &mut buffer, RecvFlags::empty()) {
            Ok((0, _)) | Err(_) => return false,
            Ok((n, _)) => n,
        };
        if buffer[..n].windows(marker.len()).any(|w| w == marker) {
            return true;
        }
    }
    false
}

/// Write one Ethernet frame (after the 10-byte virtio-net header the tap
/// expects with IFF_VNET_HDR) into a tap queue.
fn send_frame(queue: &OwnedFd, source_mac: &str, marker: &[u8]) {
    let mut frame = vec![0u8; 10];
    frame.extend([0xff; 6]);
    frame.extend(
        source_mac
            .split(':')
            .map(|b| u8::from_str_radix(b, 16).unwrap()),
    );
    frame.extend([0x88, 0xb5]);
    frame.extend(marker);
    frame.resize(frame.len().max(10 + 60), 0);
    assert_eq!(
        rustix::io::write(queue, &frame),
        Ok(frame.len()),
        "write to tap queue"
    );
}

#[test]
fn a_tap_built_in_one_namespace_works_from_another() {
    if !rustix::process::geteuid().is_root() {
        eprintln!("skipped: needs root to create network namespaces and taps");
        return;
    }
    if let Err(reason) = sys::check_devices() {
        eprintln!("skipped: {reason}");
        return;
    }
    let anchor = Netns::new();
    let uid = "6b9f0c44-0000-4000-8000-0000000000aa";
    let plan = NicPlan {
        tap: identity::tap_name(uid, "lan"),
        tap_mac: identity::tap_mac(uid, "lan"),
        guest_mac: identity::guest_mac(uid, "lan"),
        guest_ip: "10.99.0.7".parse().unwrap(),
    };
    let check = plan.clone();
    let packets = sys::in_netns(&anchor.path, move || {
        // A stand-in for the anchor's Cilium veth: eth0 holding the /32.
        ip("link set lo up")?;
        ip("link add eth0 mtu 1400 type dummy")?;
        ip("addr add 10.99.0.7/32 dev eth0")?;
        ip("link set eth0 up")?;
        // Cilium's Pod routes: the gateway on-link, then the default via it.
        ip("route add 10.99.9.1 dev eth0 scope link")?;
        ip("route add default via 10.99.9.1 dev eth0")?;
        sys::apply(&check, None)?;
        // Releasing the /32 must not flush the anchor's own routes.
        assert!(
            ip("-4 route show default")?.contains("via 10.99.9.1 dev eth0"),
            "the default route survives"
        );
        assert!(
            !ip("-o -4 addr show dev eth0")?.contains("10.99.0.7"),
            "the /32 left eth0"
        );
        assert!(
            ip("route get 10.99.0.7")?.contains(&format!("dev {}", check.tap)),
            "the /32 routes to the tap"
        );
        assert!(
            ip(&format!("-o link show dev {}", check.tap))?.contains("mtu 1400"),
            "the tap takes eth0's MTU"
        );
        let neighbour = ip(&format!("neigh show dev {}", check.tap))?;
        assert!(
            neighbour.contains(&check.guest_mac) && neighbour.contains("PERMANENT"),
            "{neighbour}"
        );
        assert!(ip(&format!("-o -4 addr show dev {}", check.tap))?.contains("169.254.1.1/32"));
        assert_eq!(
            std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim(),
            "1"
        );
        // Applying a finished plan again is a no-op.
        sys::apply(&check, None)?;
        packet_socket(&check.tap)
    })
    .unwrap();

    let (tap, queues) = (plan.tap.clone(), 2);
    let taps = sys::in_netns(&anchor.path, move || sys::open_tap_queues(&tap, queues)).unwrap();
    let vhosts = sys::open_vhost(queues).unwrap();
    let (agent, manager) = UnixStream::pair().unwrap();
    wire::send_grant(&agent, &plan.tap, "anchor-uid", &taps, &vhosts).unwrap();
    drop((taps, vhosts));

    let (guest_mac, marker) = (
        plan.guest_mac.clone(),
        b"qrab-node-agent-test-frame".to_vec(),
    );
    let elsewhere = std::thread::spawn(move || {
        // SAFETY: a new network namespace leaves the descriptor table shared.
        unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWNET) }.unwrap();
        let grant = wire::receive_grant(&manager).unwrap();
        assert_eq!((grant.taps.len(), grant.vhosts.len()), (2, 2));
        send_frame(&grant.taps[0], &guest_mac, &marker);
        grant
    });
    let grant = elsewhere.join().unwrap();
    assert!(
        saw(&packets, b"qrab-node-agent-test-frame"),
        "a frame written in another namespace reached the tap"
    );

    // The queues are held, and re-applying (an agent restart) leaves them working.
    assert!(
        sys::tap_holders(std::path::Path::new("/proc"), &plan.tap)
            .contains(&(std::process::id() as i32))
    );
    let again = plan.clone();
    sys::in_netns(&anchor.path, move || sys::apply(&again, None)).unwrap();
    send_frame(&grant.taps[1], &plan.guest_mac, b"after-reapply");
    assert!(saw(&packets, b"after-reapply"), "queues survive a re-apply");
    std::thread::sleep(Duration::from_millis(10));
}

#[test]
fn the_dhcp_responder_offers_the_lease_over_a_real_link() {
    if !rustix::process::geteuid().is_root() {
        eprintln!("skipped: needs root to create network namespaces");
        return;
    }
    let anchor = Netns::new();
    let guest = Netns::new();
    // `ip ... netns <pid>` resolves /proc/<tid>/ns/net for the parked thread.
    let peer_ns = guest
        .path
        .to_str()
        .unwrap()
        .split('/')
        .nth(4)
        .unwrap()
        .to_owned();
    sys::in_netns(&anchor.path, move || {
        ip(&format!(
            "link add qtdhcp0 type veth peer name gst0 netns {peer_ns}"
        ))?;
        ip("link set qtdhcp0 up")?;
        // As on a plumbed anchor (the stand-in client sends from 10.99.0.99).
        for key in ["all", "qtdhcp0"] {
            std::fs::write(format!("/proc/sys/net/ipv4/conf/{key}/rp_filter"), "0")?;
        }
        ip("addr add 169.254.1.1/32 dev qtdhcp0")
    })
    .unwrap();
    let lease = qrab_node_agent::dhcp::Lease {
        mac: [2, 0, 0, 0, 0, 0x42],
        ip: "10.99.0.42".parse().unwrap(),
        seconds: 600,
        dns: Some(qrab_node_agent::GUEST_GATEWAY),
        mtu: None,
    };
    let root = proc_root();
    let process = root.path().join("7");
    std::fs::create_dir_all(process.join("ns")).unwrap();
    let uid = "6b9f0c44-0000-4000-8000-0000000000ee";
    std::fs::write(
        process.join("cgroup"),
        format!("0::/kubepods/pod{uid}/{}\n", "1".repeat(64)),
    )
    .unwrap();
    std::os::unix::fs::symlink(&anchor.path, process.join("ns/net")).unwrap();
    let context =
        qrab_node_agent::anchor::Anchor::find(root.path(), &observed_anchor(uid)).unwrap();
    let worker = qrab_node_agent::anchor::DhcpWorker::new(&context, lease);
    let stop = worker.stop_flag();
    sys::serve_dhcp(
        context.namespace().unwrap(),
        "qtdhcp0".into(),
        worker.lease(),
        stop.clone(),
    )
    .unwrap();
    // The real socket is already bound before success. An accidental second
    // responder must fail synchronously, without disrupting the first.
    let duplicate = sys::serve_dhcp(
        context.namespace().unwrap(),
        "qtdhcp0".into(),
        worker.lease(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap_err();
    assert_eq!(duplicate.kind(), io::ErrorKind::AddrInUse);
    let reply = sys::in_netns(&guest.path, move || {
        ip("link set gst0 address 02:00:00:00:00:42 up")?;
        // A real client sends from 0.0.0.0 on a raw socket; this UDP stand-in
        // needs an address and a broadcast route to send at all.
        ip("addr add 10.99.0.99/32 dev gst0")?;
        ip("route add 255.255.255.255/32 dev gst0")?;
        for key in ["all", "gst0"] {
            std::fs::write(format!("/proc/sys/net/ipv4/conf/{key}/rp_filter"), "0")?;
        }
        let socket = std::net::UdpSocket::bind(("0.0.0.0", 68))?;
        let device = b"gst0";
        // rustix has no SO_BINDTODEVICE option.
        // SAFETY: the name is valid for its length for the duration of the call.
        if unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                device.as_ptr().cast(),
                device.len() as libc::socklen_t,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        let exchange = |xid| -> io::Result<(Vec<u8>, std::net::SocketAddr)> {
            let mut buffer = [0u8; 1500];
            for _ in 0..5 {
                socket.send_to(
                    &qrab_node_agent::dhcp::request(1, xid, lease.mac),
                    ("255.255.255.255", 67),
                )?;
                if let Ok((n, from)) = socket.recv_from(&mut buffer)
                    && buffer.get(4..8) == Some(xid.to_be_bytes().as_slice())
                {
                    return Ok((buffer[..n].to_vec(), from));
                }
            }
            Err(io::Error::other("no DHCP reply"))
        };
        let first = exchange(7)?;
        // The applied plan changes while the namespace and socket remain.
        // Use the production worker's update API, not another server.
        worker.update(qrab_node_agent::dhcp::Lease {
            ip: "10.99.0.43".parse().unwrap(),
            dns: Some("203.0.113.53".parse().unwrap()),
            mtu: Some(1280),
            seconds: 1200,
            ..lease
        });
        let second = exchange(8)?;
        assert!(
            !worker
                .stop_flag()
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        Ok((first, second))
    })
    .unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    fn option(packet: &[u8], wanted: u8) -> Option<&[u8]> {
        let mut bytes = packet.get(240..)?;
        while let Some((&code, tail)) = bytes.split_first() {
            match code {
                0 => bytes = tail,
                255 => return None,
                _ => {
                    let (&length, values) = tail.split_first()?;
                    let value = values.get(..usize::from(length))?;
                    if code == wanted {
                        return Some(value);
                    }
                    bytes = &values[usize::from(length)..];
                }
            }
        }
        None
    }
    let ((first, from), (second, next_from)) = reply;
    assert_eq!(from.ip().to_string(), "169.254.1.1");
    assert_eq!(from, next_from);
    assert_eq!(&first[16..20], &[10, 99, 0, 42]);
    assert_eq!(option(&first, 6), Some([169, 254, 1, 1].as_slice()));
    assert_eq!(option(&first, 26), None);
    assert_eq!(&second[16..20], &[10, 99, 0, 43]);
    assert_eq!(option(&second, 6), Some([203, 0, 113, 53].as_slice()));
    assert_eq!(option(&second, 26), Some(1280u16.to_be_bytes().as_slice()));
    assert_eq!(option(&second, 51), Some(1200u32.to_be_bytes().as_slice()));
}
