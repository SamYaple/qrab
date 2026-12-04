//! Tap datapath launch support. Before each QEMU start the manager asks
//! qrab-node-agent for every guest NIC's queues and places the received descriptors
//! at the numbers [`Config::tap_fds`] renders into `-netdev tap,fds=…`. The
//! manager never opens `/dev/net/tun` or `/dev/vhost-net` itself. A
//! [`KvmSource::NodeAgent`](super::KvmSource) VM's `/dev/kvm` descriptor
//! comes the same way, placed at [`Config::kvm_fd`].
use super::config::{Config, TapFds};
use crate::{Error, Result};
use std::{
    mem::ManuallyDrop,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
};

/// Descriptors for one QEMU start, each with the number QEMU expects it at.
#[derive(Debug, Default)]
pub(super) struct Inherited {
    fds: Vec<(RawFd, OwnedFd)>,
    /// The opaque token of the anchor Pod and network namespace each NIC's
    /// queues came from.
    pub(super) anchors: std::collections::BTreeMap<String, Option<String>>,
}

/// One attempt at every guest NIC's descriptors and a node-agent KVM
/// descriptor (no-op without either). The caller retries a refusal: the VM
/// Pod starts before qrab-node-agent has plumbed its anchors, which are
/// created once the Pod is scheduled.
pub(super) async fn fetch(config: &Config) -> Result<Inherited> {
    let layout = config.tap_fds();
    let kvm = config.kvm_fd();
    if layout.is_empty() && kvm.is_none() {
        return Ok(Inherited::default());
    }
    let socket = config.node_agent_socket.clone();
    let queues = config.tap_queues();
    tokio::task::spawn_blocking(move || {
        let mut inherited = fetch_blocking(&socket, &layout, queues)?;
        if let Some(number) = kvm {
            let fd = qrab_node_agent::wire::request_kvm(&socket)
                .map_err(|e| Error::Spawn(format!("KVM: {e}")))?;
            inherited.fds.push((number, fd));
        }
        Ok(inherited)
    })
    .await
    .map_err(|e| Error::Spawn(e.to_string()))?
}

/// Whether a QEMU start waits for qrab-node-agent's descriptors.
pub(super) fn needed(config: &Config) -> bool {
    !config.tap_fds().is_empty() || config.kvm_fd().is_some()
}

/// How long a QEMU start waits for qrab-node-agent, within the VM Pod's 90 s
/// startup probe.
pub(super) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);
pub(super) const RETRY: std::time::Duration = std::time::Duration::from_secs(2);

fn fetch_blocking(socket: &Path, layout: &[TapFds], queues: u8) -> Result<Inherited> {
    let mut inherited = Inherited::default();
    for nic in layout {
        let grant = qrab_node_agent::wire::request(socket, &nic.nic, queues)
            .map_err(|e| Error::Spawn(format!("tap NIC {}: {e}", nic.nic)))?;
        if grant.taps.len() != nic.taps.len() || grant.vhosts.len() != nic.vhosts.len() {
            return Err(Error::Spawn(format!(
                "tap NIC {}: qrab-node-agent sent {} tap and {} vhost descriptors, {} each were requested",
                nic.nic,
                grant.taps.len(),
                grant.vhosts.len(),
                queues
            )));
        }
        inherited
            .anchors
            .insert(nic.nic.clone(), grant.anchor.clone());
        let pairs = nic
            .taps
            .iter()
            .zip(grant.taps)
            .chain(nic.vhosts.iter().zip(grant.vhosts));
        inherited
            .fds
            .extend(pairs.map(|(target, fd)| (*target, fd)));
    }
    Ok(inherited)
}

impl Inherited {
    /// Hand each descriptor to the child at its number. The command owns
    /// them from here; dropping it after the spawn closes the manager's
    /// copies.
    #[allow(unsafe_code)]
    pub(super) fn install(self, command: &mut tokio::process::Command) -> Result<()> {
        let mut targets: Vec<RawFd> = self.fds.iter().map(|(target, _)| *target).collect();
        targets.sort_unstable();
        let Some(&highest) = targets.last() else {
            return Ok(());
        };
        if let Some(pair) = targets.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(Error::Spawn(format!(
                "inherited descriptor layout: two descriptors for number {}",
                pair[0]
            )));
        }
        let mut fds = self.fds;
        // SAFETY: place makes only async-signal-safe system calls and does
        // not allocate, and it changes only the child's descriptor table.
        unsafe {
            command.pre_exec(move || place(&mut fds, highest + 1).map_err(Into::into));
        }
        Ok(())
    }
}

/// Puts each source descriptor at its target number, in the forked child
/// before exec. Every source not yet at its target first moves to `floor`
/// or above, clear of every target, so that placing one descriptor cannot
/// close another's source. The targets must be distinct and below `floor`.
#[allow(unsafe_code)]
fn place(fds: &mut [(RawFd, OwnedFd)], floor: RawFd) -> rustix::io::Result<()> {
    for (target, source) in fds.iter_mut() {
        if source.as_raw_fd() != *target {
            *source = rustix::io::fcntl_dupfd_cloexec(&*source, floor)?;
        }
    }
    for (target, source) in fds.iter() {
        if source.as_raw_fd() == *target {
            rustix::io::fcntl_setfd(source, rustix::io::FdFlags::empty())?;
        } else {
            // SAFETY: the number is only dup2's target, which opens it
            // without close-on-exec; ManuallyDrop never closes it.
            let mut placed = ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(*target) });
            rustix::io::dup2(source, &mut placed)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixListener};

    fn config(dir: &Path, nics: serde_json::Value, cpus: u32) -> Config {
        serde_json::from_value(serde_json::json!({
            "name": "tap-test", "qemu_binary": "/bin/sh", "kernel": dir.join("kernel"),
            "runtime_dir": dir.join("run"), "cpus": cpus, "nics": nics,
            "node_agent_socket": dir.join("node-agent.sock"),
        }))
        .unwrap()
    }

    /// A stand-in for qrab-node-agent: answers each request with files whose
    /// contents name the NIC, kind and queue.
    fn fake_node_agent(
        socket: &Path,
        requests: usize,
        dir: &Path,
    ) -> std::thread::JoinHandle<Vec<qrab_node_agent::wire::Request>> {
        let listener = UnixListener::bind(socket).unwrap();
        let dir = dir.to_owned();
        std::thread::spawn(move || {
            (0..requests)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    let request = qrab_node_agent::wire::read_request(&stream).unwrap();
                    let file = |kind: &str, q: u8| -> OwnedFd {
                        let path = dir.join(format!("{}-{kind}{q}", request.nic));
                        std::fs::File::create(&path)
                            .unwrap()
                            .write_all(path.file_name().unwrap().as_encoded_bytes())
                            .unwrap();
                        std::fs::File::open(path).unwrap().into()
                    };
                    let taps: Vec<_> = (0..request.queues).map(|q| file("tap", q)).collect();
                    let vhosts: Vec<_> = (0..request.queues).map(|q| file("vhost", q)).collect();
                    qrab_node_agent::wire::send_grant(
                        &stream,
                        "qt000000000000",
                        &format!("anchor-{}", request.nic),
                        &taps,
                        &vhosts,
                    )
                    .unwrap();
                    request
                })
                .collect()
        })
    }

    #[tokio::test]
    async fn qemu_inherits_each_tap_nics_descriptors_at_the_rendered_numbers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kernel"), []).unwrap();
        let config = config(
            dir.path(),
            serde_json::json!([
                {"id": "lan", "mac": "02:00:00:00:00:01"},
                {"id": "wan", "mac": "02:00:00:00:00:03"},
            ]),
            2,
        );
        let node_agent = fake_node_agent(&config.node_agent_socket, 2, dir.path());
        let inherited = fetch(&config).await.unwrap();
        let requests = node_agent.join().unwrap();
        let fds = qrab_node_agent::wire::Op::Fds;
        assert_eq!(
            requests
                .iter()
                .map(|r| (r.nic.as_str(), r.queues, r.op))
                .collect::<Vec<_>>(),
            [("lan", 2, fds), ("wan", 2, fds)]
        );
        // The child reads every inherited descriptor by the numbers the
        // QEMU arguments name.
        let layout = config.tap_fds();
        let numbers: Vec<String> = layout
            .iter()
            .flat_map(|l| l.taps.iter().chain(&l.vhosts))
            .map(i32::to_string)
            .collect();
        assert_eq!(numbers, ["3", "4", "5", "6", "7", "8", "9", "10"]);
        let script = numbers
            .iter()
            // /dev/fd/N rather than <&N: dash (Debian's /bin/sh) only
            // redirects single-digit descriptors.
            .map(|n| format!("cat /dev/fd/{n}; echo"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", &script]);
        inherited.install(&mut command).unwrap();
        let output = command.output().await.unwrap();
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "lan-tap0",
                "lan-tap1",
                "lan-vhost0",
                "lan-vhost1",
                "wan-tap0",
                "wan-tap1",
                "wan-vhost0",
                "wan-vhost1"
            ]
        );
        let args = config.arguments(Path::new("/run/qrab/qmp.sock"));
        assert!(args.contains(&"tap,id=nic-lan,fds=3:4,vhost=on,vhostfds=5:6".to_owned()));
        assert!(args.contains(&"tap,id=nic-wan,fds=7:8,vhost=on,vhostfds=9:10".to_owned()));
    }

    #[tokio::test]
    async fn a_node_agent_kvm_descriptor_follows_the_taps_into_a_qemu_fd_set() {
        use qrab_node_agent::wire::Op;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kernel"), []).unwrap();
        let config: Config = serde_json::from_value(serde_json::json!({
            "name": "kvm-test", "qemu_binary": "/bin/sh", "kernel": dir.path().join("kernel"),
            "runtime_dir": dir.path().join("run"), "cpus": 2,
            "accelerator": "kvm", "kvm_source": "node-agent",
            "nics": [{"id": "lan", "mac": "02:00:00:00:00:01"}],
            "node_agent_socket": dir.path().join("node-agent.sock"),
        }))
        .unwrap();
        let listener = UnixListener::bind(&config.node_agent_socket).unwrap();
        let files = dir.path().to_owned();
        let node_agent = std::thread::spawn(move || {
            let file = |name: &str| -> OwnedFd {
                std::fs::write(files.join(name), name).unwrap();
                std::fs::File::open(files.join(name)).unwrap().into()
            };
            (0..2)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    let request = qrab_node_agent::wire::read_request(&stream).unwrap();
                    match request.op {
                        Op::Fds => qrab_node_agent::wire::send_grant(
                            &stream,
                            "qt000000000000",
                            "anchor-lan",
                            &[file("tap0"), file("tap1")],
                            &[file("vhost0"), file("vhost1")],
                        ),
                        Op::Kvm => qrab_node_agent::wire::send_kvm(&stream, &file("kvm")),
                        op => panic!("unexpected {op:?}"),
                    }
                    .unwrap();
                    request.op
                })
                .collect::<Vec<_>>()
        });
        let inherited = fetch(&config).await.unwrap();
        assert_eq!(node_agent.join().unwrap(), [Op::Fds, Op::Kvm]);
        // Taps at 3..=6, then the KVM descriptor.
        assert_eq!(config.kvm_fd(), Some(7));
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "cat /dev/fd/7"]);
        inherited.install(&mut command).unwrap();
        assert_eq!(command.output().await.unwrap().stdout, b"kvm");
        // QEMU has no KVM fd= property: the descriptor goes into an fd set
        // the accelerator opens as its device.
        let args = config.arguments(Path::new("/run/qrab/qmp.sock"));
        let at = args.iter().position(|a| a == "-add-fd").unwrap();
        assert_eq!(
            args[at..at + 6],
            [
                "-add-fd",
                "fd=7,set=1",
                "-accel",
                "kvm,device=/dev/fdset/1",
                "-cpu",
                "host"
            ]
        );
        // The accelerator never falls back to opening the path.
        assert!(!args.iter().any(|a| a == "kvm"));
        // Without NICs the KVM descriptor is the first inherited one.
        let bare = Config {
            nics: Vec::new(),
            ..config
        };
        assert_eq!(bare.kvm_fd(), Some(3));
        assert!(
            bare.arguments(Path::new("/run/qrab/qmp.sock"))
                .contains(&"fd=3,set=1".to_owned())
        );
        // A node-agent VM does not need a /dev/kvm node of its own.
        assert!(bare.check_kvm().is_ok());
    }

    #[tokio::test]
    async fn a_device_kvm_vm_opens_dev_kvm_itself_and_asks_the_node_agent_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kernel"), []).unwrap();
        // Standalone: no node-agent socket exists, so any request would fail.
        let mut config = config(dir.path(), serde_json::json!([]), 1);
        config.accelerator = super::super::Accelerator::Kvm;
        assert_eq!(config.kvm_source, super::super::KvmSource::Device);
        assert_eq!(config.kvm_fd(), None);
        assert!(fetch(&config).await.unwrap().fds.is_empty());
        assert!(!needed(&config));
        let args = config.arguments(Path::new("/run/qrab/qmp.sock"));
        assert!(!args.iter().any(|a| a == "-add-fd" || a.contains("fdset")));
        let at = args.iter().position(|a| a == "-accel").unwrap();
        assert_eq!(args[at + 1], "kvm");
        // The config check opens /dev/kvm: it passes exactly where this
        // process can open the device (podman --device /dev/kvm).
        let usable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(super::super::KVM_DEVICE)
            .is_ok();
        assert_eq!(config.check_kvm().is_ok(), usable);
        // The default source is left out of a serialized config.
        assert!(
            serde_json::to_value(&config)
                .unwrap()
                .get("kvm_source")
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_refusal_fails_the_launch_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kernel"), []).unwrap();
        let config = config(
            dir.path(),
            serde_json::json!([{"id": "lan", "mac": "02:00:00:00:00:01"}]),
            1,
        );
        let listener = UnixListener::bind(&config.node_agent_socket).unwrap();
        let refuse = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            qrab_node_agent::wire::read_request(&stream).unwrap();
            qrab_node_agent::wire::send_refusal(&stream, "NIC \"lan\" is not plumbed yet").unwrap();
        });
        let error = fetch(&config).await.unwrap_err().to_string();
        refuse.join().unwrap();
        assert!(
            error.contains("tap NIC lan") && error.contains("not plumbed yet"),
            "{error}"
        );
        // Without NICs nothing is requested.
        let no_nics = super::super::config::Config {
            nics: Vec::new(),
            ..config
        };
        assert!(fetch(&no_nics).await.unwrap().fds.is_empty());
    }

    #[tokio::test]
    async fn a_refused_fetch_succeeds_once_qrab_node_agent_has_plumbed_the_nic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kernel"), []).unwrap();
        let config = config(
            dir.path(),
            serde_json::json!([{"id": "lan", "mac": "02:00:00:00:00:01"}]),
            1,
        );
        let listener = UnixListener::bind(&config.node_agent_socket).unwrap();
        let files = dir.path().to_owned();
        let node_agent = std::thread::spawn(move || {
            let (first, _) = listener.accept().unwrap();
            qrab_node_agent::wire::read_request(&first).unwrap();
            qrab_node_agent::wire::send_refusal(&first, "NIC \"lan\" is not plumbed yet").unwrap();
            let (second, _) = listener.accept().unwrap();
            qrab_node_agent::wire::read_request(&second).unwrap();
            let file =
                |name: &str| -> OwnedFd { std::fs::File::create(files.join(name)).unwrap().into() };
            qrab_node_agent::wire::send_grant(
                &second,
                "qt000000000000",
                "anchor-lan",
                &[file("tap")],
                &[file("vhost")],
            )
            .unwrap();
        });
        // The supervisor's retry loop, compressed: a refusal, then a grant.
        assert!(
            fetch(&config)
                .await
                .unwrap_err()
                .to_string()
                .contains("not plumbed yet")
        );
        let inherited = fetch(&config).await.unwrap();
        node_agent.join().unwrap();
        assert_eq!(
            inherited.fds.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [3, 4]
        );
    }

    #[tokio::test]
    async fn descriptors_reach_numbers_that_other_sources_or_they_themselves_hold() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| -> OwnedFd {
            std::fs::write(dir.path().join(name), name).unwrap();
            std::fs::File::open(dir.path().join(name)).unwrap().into()
        };
        let (a, b, c) = (file("a"), file("b"), file("c"));
        let (na, nb, nc) = (a.as_raw_fd(), b.as_raw_fd(), c.as_raw_fd());
        // a and b trade numbers; c stays at its own, without close-on-exec.
        let inherited = Inherited {
            fds: vec![(nb, a), (na, b), (nc, c)],
            ..Inherited::default()
        };
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", &format!("cat /dev/fd/{na} /dev/fd/{nb} /dev/fd/{nc}")]);
        inherited.install(&mut command).unwrap();
        assert_eq!(command.output().await.unwrap().stdout, b"bac");
        let twice = Inherited {
            fds: vec![(5, file("d")), (5, file("e"))],
            ..Inherited::default()
        };
        let error = twice
            .install(&mut tokio::process::Command::new("/bin/sh"))
            .unwrap_err();
        assert!(
            error.to_string().contains("two descriptors for number 5"),
            "{error}"
        );
    }
}
