//! Two real Rust-native guests joined by an explicitly configured vsock link.
#![cfg(all(target_os = "linux", target_arch = "x86_64", feature = "init-blob"))]

use pvisor_vm::api::{RuntimeSupport, VmBuilder, VmConfiguration, VmPlatform, VmRuntime};
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const TEST: &str = "native_vsock_peer";
const CHILD_ROLE: &str = "PVISOR_TEST_VSOCK_PEER_ROLE";
const PORT: u32 = 4096;
const DIRECT_PORT: u32 = 0x5056_4950;
const CLIENT_ADDRESS: [u8; 4] = [10, 231, 70, 12];
const SERVER_ADDRESS: [u8; 4] = [10, 231, 70, 11];

#[test]
#[ignore = "requires /dev/kvm, embedded Rust native kernel and PVISOR_CASE_VSOCK_PEER_GUEST"]
fn native_vsock_peer() {
    run_pair(TEST, None, false, false);
}

#[test]
#[ignore = "requires /dev/kvm, embedded Rust native kernel and PVISOR_CASE_INET_PEER_GUEST"]
fn native_inet_peer() {
    run_pair(
        "native_inet_peer",
        Some("PVISOR_CASE_INET_PEER_GUEST"),
        false,
        false,
    );
}

#[test]
#[ignore = "requires /dev/kvm, embedded Rust native kernel and PVISOR_CASE_INET_PEER_GUEST"]
fn native_inet_peer_refused() {
    run_pair(
        "native_inet_peer_refused",
        Some("PVISOR_CASE_INET_PEER_GUEST"),
        true,
        false,
    );
}

#[test]
#[ignore = "requires /dev/kvm, embedded Rust native kernel and PVISOR_CASE_INET_PEER_GUEST"]
fn native_inet_shared_ring() {
    run_pair(
        "native_inet_shared_ring",
        Some("PVISOR_CASE_INET_PEER_GUEST"),
        false,
        true,
    );
}

fn ring_file() -> fs::File {
    use nix::{
        fcntl::{fcntl, FcntlArg, SealFlag},
        sys::memfd::{memfd_create, MFdFlags},
    };
    let file = fs::File::from(
        memfd_create(
            c"direct-ring",
            MFdFlags::MFD_ALLOW_SEALING | MFdFlags::MFD_CLOEXEC,
        )
        .unwrap(),
    );
    file.set_len(4096 + 2 * 1024 * 1024).unwrap();
    fcntl(
        &file,
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_SEAL,
        ),
    )
    .unwrap();
    file
}

fn run_pair(test: &'static str, inet_probe: Option<&str>, refused: bool, shared: bool) {
    let direct = inet_probe.is_some();
    if let Ok(role) = std::env::var(CHILD_ROLE) {
        run_vm(
            &std::env::current_dir().unwrap(),
            &role,
            direct,
            refused,
            shared,
        );
        panic!("VM returned without a guest exit");
    }

    let probe = std::env::var_os(inet_probe.unwrap_or("PVISOR_CASE_VSOCK_PEER_GUEST"))
        .expect("path to the static peer probe binary");
    let ring = shared.then(ring_file);
    let ring_path = ring
        .as_ref()
        .map(|file| format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()));
    let pair = tempfile::tempdir().unwrap();
    for role in ["server", "client"] {
        let root = pair.path().join(role);
        fs::create_dir(&root).unwrap();
        for dir in ["dev", "proc", "sys", "tmp"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::copy(&probe, root.join("probe")).unwrap();
    }

    let net = direct.then(|| {
        ["server", "client"].map(|role| {
            let listener = UnixListener::bind(pair.path().join(format!("{role}.net"))).unwrap();
            listener.set_nonblocking(true).unwrap();
            listener
        })
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut server = Guest::start(pair.path(), "server", test, direct, ring_path.as_deref());
    server.expect(b'R', deadline);
    let mut client = Guest::start(pair.path(), "client", test, direct, ring_path.as_deref());
    if shared {
        client.expect(b'B', deadline);
        server.control.write_all(b"G").unwrap();
    }
    client.expect(b'D', deadline);
    server.expect(b'D', deadline);
    for guest in [&mut client, &mut server] {
        guest.control.write_all(b"Q").unwrap();
    }
    client.expect_exit(deadline);
    server.expect_exit(deadline);
    if let Some(listeners) = net {
        for listener in listeners {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0, "virtio-net emitted data");
        }
    }
    if let Some(file) = ring {
        use std::os::unix::fs::FileExt;
        let mut cursor = [0; 8];
        for offset in [0, 64, 128, 192] {
            file.read_exact_at(&mut cursor, offset).unwrap();
            assert_eq!(u64::from_le_bytes(cursor), 3 * 1024 * 1024 + 123);
        }
        let mut last = [0; 123];
        for offset in [4096, 4096 + 1024 * 1024] {
            file.read_exact_at(&mut last, offset).unwrap();
            assert!(last
                .iter()
                .enumerate()
                .all(|(i, &byte)| byte == ((3 * 1024 * 1024 + i) % 251) as u8));
        }
    }
}

fn run_vm(root: &Path, role: &str, direct: bool, refused: bool, shared: bool) {
    VmPlatform::init_logging("warn");
    let mut vm = VmBuilder::new(1, 256).unwrap();
    vm.filesystem("/dev/root", root, 0).unwrap();
    // Only the host can reach this path; neither guest root includes its parent.
    let socket = root.parent().unwrap().join("peer.sock");
    let server = role == "server";
    let mut network = None;
    if direct {
        let address = if server {
            SERVER_ADDRESS
        } else {
            CLIENT_ADDRESS
        };
        let stream =
            UnixStream::connect(root.parent().unwrap().join(format!("{role}.net"))).unwrap();
        vm.network(stream, [2, 80, 86, 0, 0, address[3]]).unwrap();
        network = Some(pvisor_guest::api::NetworkConfig {
            address,
            gateway: [10, 231, 70, 1],
        });
    }
    vm.vsock_port(if direct { DIRECT_PORT } else { PORT }, socket, server)
        .unwrap();
    vm.task_stdio(0, 0, 2).unwrap();
    let mut argv = vec![
        "/probe".into(),
        if refused {
            format!("{role}-refused")
        } else {
            role.into()
        },
    ];
    if shared {
        argv.push("large".into());
    }
    let config = pvisor_guest::api::GuestConfig {
        argv,
        cwd: "/".into(),
        network,
        stdio_ports: Some([true, true, true]),
        ..Default::default()
    };
    vm.virtual_file(
        "/dev/root",
        pvisor_guest::api::CONFIG_PATH,
        serde_json::to_vec(&config).unwrap(),
        0o400,
        true,
    )
    .unwrap();
    vm.run(|_| Ok(())).unwrap();
}

struct Guest {
    child: Child,
    control: UnixStream,
    role: &'static str,
    stderr: PathBuf,
}

impl Guest {
    fn start(
        pair: &Path,
        role: &'static str,
        test: &'static str,
        direct: bool,
        ring: Option<&str>,
    ) -> Self {
        let (control, stdin) = UnixStream::pair().unwrap();
        let stderr = pair.join(format!("{role}.stderr"));
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env_remove("PVISOR_DIAG_NATIVE_DIRECT_INET");
        cmd.env_remove("PVISOR_DIAG_NATIVE_DIRECT_RING");
        if let Some(ring) = ring {
            cmd.env("PVISOR_DIAG_NATIVE_DIRECT_RING", ring);
        }
        if direct {
            let route = if role == "server" {
                "listen,10.231.70.11:4096,10.231.70.12:58000"
            } else {
                "connect,10.231.70.12:58000,10.231.70.11:4096"
            };
            cmd.env("PVISOR_DIAG_NATIVE_DIRECT_INET", route);
        }
        let child = cmd
            .args(["--ignored", "--exact", test, "--nocapture"])
            .env(CHILD_ROLE, role)
            .env("PVISOR_GUEST_KERNEL", "rust-native")
            .current_dir(pair.join(role))
            .stdin(Stdio::from(OwnedFd::from(stdin)))
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            control,
            role,
            stderr,
        }
    }

    fn expect(&mut self, expected: u8, deadline: Instant) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "{} guest timed out", self.role);
        self.control.set_read_timeout(Some(remaining)).unwrap();
        let mut received = [0];
        self.control
            .read_exact(&mut received)
            .unwrap_or_else(|err| {
                panic!(
                    "{} guest did not report {}: {err}\n{}",
                    self.role,
                    char::from(expected),
                    self.diagnostics()
                )
            });
        assert_eq!(received, [expected], "{} guest marker", self.role);
    }

    fn expect_exit(&mut self, deadline: Instant) {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "{} guest: {status}\n{}",
                    self.role,
                    self.diagnostics()
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} guest did not exit",
                self.role
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn diagnostics(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
