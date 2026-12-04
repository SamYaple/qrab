//! Stable process and namespace resources for the privileged node agent.
//!
//! A numeric PID is a lookup name. Hold its proc directory before validating
//! membership, and open resources relative to that directory. Socket callers
//! additionally need the original peer's pidfd, not a later pidfd_open(PID).
use rustix::{
    event::{PollFd, PollFlags, Timespec},
    fs::{Mode, OFlags, ResolveFlags},
    io::FdFlags,
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Component, Path},
};

/// A held proc directory. Resource lookups do not reopen its numeric PID path.
pub struct Process {
    pid: i32,
    directory: File,
}

impl Process {
    pub fn open(proc_root: &Path, pid: i32) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid process PID",
            ));
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
            .open(proc_root.join(pid.to_string()))?;
        Ok(Self { pid, directory })
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn pod_uid(&self) -> io::Result<String> {
        let record = self.read_text(Path::new("cgroup"), 16 * 1024)?;
        crate::cgroup::pod_uid(&record).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process is not in a trusted kubelet cgroup",
            )
        })
    }

    /// Pod and container identity from the same bounded cgroup snapshot.
    pub fn pod_container(&self) -> io::Result<(String, String)> {
        let record = self.read_text(Path::new("cgroup"), 16 * 1024)?;
        let uid = crate::cgroup::pod_uid(&record);
        let container = crate::cgroup::container_id(&record);
        uid.zip(container).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process has no trusted Pod/container scope",
            )
        })
    }

    pub fn network_namespace(&self) -> io::Result<File> {
        self.open_relative(Path::new("ns/net"))
    }

    pub fn mount_namespace(&self) -> io::Result<File> {
        self.open_relative(Path::new("ns/mnt"))
    }

    pub fn pid_namespace(&self) -> io::Result<File> {
        self.open_relative(Path::new("ns/pid"))
    }

    pub fn root_directory(&self) -> io::Result<File> {
        let root = self.open_relative(Path::new("root"))?;
        if !root.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "process root is not a directory",
            ));
        }
        Ok(root)
    }

    /// Fixed relative proc paths only. `root` and `ns/net` intentionally
    /// follow kernel magic links within this held process directory; files
    /// of the process's own filesystem go through [`Process::read_root_text`].
    fn open_relative(&self, path: &Path) -> io::Result<File> {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid relative process path",
            ));
        }
        let fd = rustix::fs::openat(
            &self.directory,
            path,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(File::from(fd))
    }

    pub fn read_text(&self, path: &Path, limit: usize) -> io::Result<String> {
        read_bounded(self.open_relative(path)?, limit)
    }

    /// A regular file of the process's own filesystem, `path` relative to its
    /// root, bounded like [`Process::read_text`]. Symbolic links, absolute
    /// ones too, resolve inside that root; magic links are refused, and so is
    /// anything but a regular file (a FIFO or a device), without blocking.
    pub fn read_root_text(&self, path: &Path, limit: usize) -> io::Result<String> {
        let fd = rustix::fs::openat2(
            self.root_directory()?,
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        )?;
        let file = File::from(fd);
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "process file is not a regular file",
            ));
        }
        read_bounded(file, limit)
    }
}

/// At most `limit` bytes of UTF-8 text from `file`.
fn read_bounded(file: File, limit: usize) -> io::Result<String> {
    let bound = limit
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid process text limit"))?;
    let mut bytes = Vec::new();
    file.take(bound as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "process file exceeds its bound",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "process file is not UTF-8"))
}

/// The process that established this Unix connection, pinned by the kernel.
pub struct SocketPeer {
    pid: i32,
    pidfd: OwnedFd,
}

impl SocketPeer {
    pub fn capture(stream: &UnixStream) -> io::Result<Self> {
        // rustix's SO_PEERCRED keeps the pid as a nonzero Pid, but the kernel
        // reports 0 for a peer outside this PID namespace.
        let mut credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the stream is borrowed throughout; credentials/length are
        // valid writable objects of exactly the size supplied to getsockopt.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                std::ptr::from_mut(&mut credentials).cast(),
                &mut length,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // rustix has no SO_PEERPIDFD option.
        let mut fd: libc::c_int = -1;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: the stream is borrowed throughout; fd/length are valid
        // writable objects of exactly the size supplied to getsockopt.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                std::ptr::from_mut(&mut fd).cast(),
                &mut length,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(libc::ENOPROTOOPT) {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "qrab-node-agent requires SO_PEERPIDFD support (Linux 6.5+)",
                )
            } else {
                error
            });
        }
        if fd < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid socket peer pidfd",
            ));
        }
        // SAFETY: SO_PEERPIDFD installed a fresh caller-owned descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
        if length as usize != std::mem::size_of::<libc::c_int>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid socket peer pidfd length",
            ));
        }
        if !rustix::io::fcntl_getfd(&pidfd)?.contains(FdFlags::CLOEXEC) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "socket peer pidfd must be close-on-exec",
            ));
        }
        let peer = Self {
            pid: credentials.pid,
            pidfd,
        };
        peer.ensure_alive()?;
        Ok(peer)
    }

    pub fn ensure_alive(&self) -> io::Result<()> {
        // A zero timeout never waits. A readable/hung-up pidfd denotes the
        // original peer's exit.
        let mut poll = [PollFd::new(&self.pidfd, PollFlags::IN)];
        match rustix::event::poll(&mut poll, Some(&Timespec::default()))? {
            0 => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "original socket peer has exited",
            )),
        }
    }

    pub fn process(&self, proc_root: &Path) -> io::Result<(Process, String)> {
        self.ensure_alive()?;
        let process = Process::open(proc_root, self.pid)?;
        let uid = process.pod_uid()?;
        // If exit/reuse occurred before the directory opened, the original
        // pidfd is now ready even if /proc/PID refers to another process.
        self.ensure_alive()?;
        Ok((process, uid))
    }
}

/// Startup probe only; no Pod membership, namespace change or guest is needed.
pub fn check_peer_support() -> io::Result<()> {
    let (stream, _other) = UnixStream::pair()?;
    SocketPeer::capture(&stream)?.ensure_alive()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        os::unix::net::UnixListener,
        process::{Child, Command, Stdio},
    };

    const FIRST: &str = "6b9f0c44-0000-4000-8000-000000000001";
    const SECOND: &str = "6b9f0c44-0000-4000-8000-000000000002";

    fn fixture(root: &Path, pid: i32, uid: &str, marker: &str) {
        let directory = root.join(pid.to_string());
        for child in ["ns", "root/etc"] {
            std::fs::create_dir_all(directory.join(child)).unwrap();
        }
        for (path, text) in [
            ("cgroup", format!("0::/kubepods/pod{uid}/container\n")),
            ("ns/net", marker.into()),
            ("root/etc/resolv.conf", marker.into()),
        ] {
            std::fs::write(directory.join(path), text).unwrap();
        }
    }

    #[test]
    fn directory_and_namespace_handles_do_not_follow_a_reused_pid_path() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), 7, FIRST, "original");
        let process = Process::open(root.path(), 7).unwrap();
        assert_eq!(process.pod_uid().unwrap(), FIRST);
        let mut namespace = process.network_namespace().unwrap();
        std::fs::rename(root.path().join("7"), root.path().join("previous-7")).unwrap();
        fixture(root.path(), 7, SECOND, "replacement");
        // The old check-then-reopen design would now reach another resource.
        assert_eq!(
            std::fs::read_to_string(root.path().join("7/ns/net")).unwrap(),
            "replacement"
        );
        assert_eq!(
            Process::open(root.path(), 7).unwrap().pod_uid().unwrap(),
            SECOND
        );
        let mut text = String::new();
        namespace.read_to_string(&mut text).unwrap();
        assert_eq!(text, "original");
        for path in ["cgroup", "ns/net", "root/etc/resolv.conf"] {
            let text = process.read_text(Path::new(path), 4096).unwrap();
            assert!(text.contains(if path == "cgroup" { FIRST } else { "original" }));
        }
        assert_eq!(
            process
                .read_root_text(Path::new("etc/resolv.conf"), 4096)
                .unwrap(),
            "original"
        );
    }

    #[test]
    fn process_reads_are_bounded_relative_and_close_on_exec() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), 7, FIRST, "original");
        let process = Process::open(root.path(), 7).unwrap();
        for path in ["", "/etc/passwd", "../7/cgroup", "root/../../cgroup"] {
            assert_eq!(
                process.read_text(Path::new(path), 4096).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            process
                .read_text(Path::new("ns/net"), 2)
                .unwrap_err()
                .kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(
            process
                .read_text(Path::new("ns/net"), usize::MAX)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        for file in [&process.directory, &process.network_namespace().unwrap()] {
            assert!(
                rustix::io::fcntl_getfd(file)
                    .unwrap()
                    .contains(FdFlags::CLOEXEC)
            );
        }
        assert!(Process::open(root.path(), 0).is_err());
    }

    #[test]
    fn root_files_resolve_inside_the_root_and_must_be_regular() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), 7, FIRST, "original");
        let process = Process::open(root.path(), 7).unwrap();
        let etc = root.path().join("7/root/etc");
        std::fs::write(root.path().join("outside"), "the agent's own file").unwrap();
        // An absolute link resolves inside the process root, `..` stays there.
        std::os::unix::fs::symlink("/etc/resolv.conf", etc.join("absolute")).unwrap();
        std::os::unix::fs::symlink("../../../outside", etc.join("climbing")).unwrap();
        let read = |path: &str| process.read_root_text(Path::new(path), 4096);
        assert_eq!(read("etc/absolute").unwrap(), "original");
        assert_eq!(
            read("etc/climbing").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // A FIFO fails at once instead of waiting for a writer, as does a
        // directory.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            etc.join("fifo"),
            rustix::fs::FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        for path in ["etc/fifo", "etc"] {
            assert_eq!(
                read(path).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{path}"
            );
        }
        assert_eq!(read("etc/resolv.conf").unwrap(), "original");
    }

    #[test]
    fn a_symbolic_pid_directory_is_not_a_process_reference() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), 7, FIRST, "original");
        std::os::unix::fs::symlink(root.path().join("7"), root.path().join("8")).unwrap();
        assert!(Process::open(root.path(), 8).is_err());
    }

    #[test]
    #[ignore = "explicit Linux 6.5+ SO_PEERPIDFD fixture; private Unix socket/child only"]
    fn original_socket_peer_exit_cannot_become_a_replacement_process() {
        use std::os::unix::fs::MetadataExt;
        const CHILD_SOCKET: &str = "QRAB_NODE_AGENT_PEER_FIXTURE_SOCKET";
        if let Some(path) = std::env::var_os(CHILD_SOCKET) {
            let mut stream = UnixStream::connect(path).unwrap();
            stream.write_all(b"ready\n").unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            return;
        }
        check_peer_support().unwrap();
        struct Reap(Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("peer.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let name = format!(
            "{}::original_socket_peer_exit_cannot_become_a_replacement_process",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = Reap(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--ignored", "--nocapture"])
                .env(CHILD_SOCKET, &socket)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                other => panic!("fixture child did not connect: {other:?}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut ready = [0; 6];
        stream.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        let peer = SocketPeer::capture(&stream).unwrap();
        assert_eq!(peer.pid, child.0.id() as i32);
        let actual = Process::open(Path::new("/proc"), peer.pid).unwrap();
        assert!(
            !actual
                .read_text(Path::new("cgroup"), 16 * 1024)
                .unwrap()
                .is_empty()
        );
        let actual_namespace = actual.network_namespace().unwrap();
        let metadata = actual_namespace.metadata().unwrap();
        let namespace_key = (metadata.dev(), metadata.ino());
        fixture(root.path(), peer.pid, FIRST, "original");
        let (process, uid) = peer.process(root.path()).unwrap();
        assert_eq!(uid, FIRST);
        assert_eq!(process.pid(), peer.pid);
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        let metadata = actual_namespace.metadata().unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), namespace_key);
        if let Ok(namespace) = actual.network_namespace() {
            let metadata = namespace.metadata().unwrap();
            assert_eq!((metadata.dev(), metadata.ino()), namespace_key);
        }
        fixture(root.path(), peer.pid, SECOND, "replacement");
        assert_eq!(
            Process::open(root.path(), peer.pid)
                .unwrap()
                .pod_uid()
                .unwrap(),
            SECOND
        );
        assert!(peer.ensure_alive().is_err());
        assert!(peer.process(root.path()).is_err());
        // A late capture still refers to the original connector. It never
        // substitutes pidfd_open() of a currently reused numeric PID.
        assert!(
            SocketPeer::capture(&stream)
                .and_then(|p| p.process(root.path()))
                .is_err()
        );
    }
}
