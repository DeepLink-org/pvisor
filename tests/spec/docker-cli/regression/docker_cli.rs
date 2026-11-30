//! Docker-profile command routing and opt-in native VM acceptance.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "../../docker-compose/regression/compose_acceptance.rs"]
mod compose_acceptance;
#[path = "../../docker-compose/regression/compose_chaos.rs"]
mod compose_chaos;
#[path = "../../docker-compose/regression/compose_edge_cases.rs"]
mod compose_edge_cases;
#[path = "common/docker_p0_acceptance.rs"]
mod docker_p0_acceptance;

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pvisor"));
    command.env("PVISOR_DOCKER_HOME", home);
    command.env_remove("PVISOR_IMAGE_STORE");
    command
}

#[test]
fn grouped_commands_and_hostname_help_boundary_are_inert() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for args in [
        vec!["container", "--help"],
        vec!["image", "--help"],
        vec!["container", "run", "--help"],
        vec!["container", "exec", "--help"],
        vec!["container", "list", "--help"],
        vec!["container", "ps", "--help"],
        vec!["container", "remove", "--help"],
        vec!["image", "build", "--help"],
        vec!["image", "pull", "--help"],
        vec!["image", "list", "--help"],
        vec!["image", "remove", "--help"],
    ] {
        let output = command(&home).args(&args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
    for (args, code) in [
        (vec!["run", "-h"], 125),
        (vec!["run", "-h", "guest", "image"], 125),
        (vec!["container", "run", "-h", "guest", "image"], 125),
        (vec!["container", "unsupported"], 2),
        (vec!["image", "unsupported"], 2),
    ] {
        let output = command(&home)
            .env("PVISOR_RUN_HOME", directory.path().join("sessions"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
    }
    assert!(!home.exists());
    assert!(!directory.path().join("sessions").exists());
}

#[test]
fn attached_start_rejects_multiple_selectors_without_initializing_storage() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for args in [
        &["start", "-a", "first", "second"][..],
        &["container", "start", "--attach", "first", "second"][..],
    ] {
        let output = command(&home).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("requires exactly one container"));
        assert!(!home.exists());
    }
}

#[test]
fn redirected_default_lists_retain_their_tab_separated_headers() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for (args, header) in [
        (
            &["container", "ls"][..],
            "CONTAINER ID\tIMAGE\tCOMMAND\tSTATUS\tPORTS\tNAMES\n",
        ),
        (&["image", "ls"][..], "REPOSITORY\tTAG\tIMAGE ID\n"),
    ] {
        let output = command(&home).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, header.as_bytes());
        assert!(output.stderr.is_empty());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_default_lists_use_aligned_headers() {
    use std::{
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
        ptr::null_mut,
    };

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for (args, header) in [
        (
            &["ps"][..],
            "CONTAINER ID  IMAGE  COMMAND  CREATED  STATUS  PORTS  NAMES\r\n",
        ),
        (&["images"][..], "REPOSITORY  TAG  IMAGE ID\r\n"),
    ] {
        let mut master = -1;
        let mut slave = -1;
        assert_eq!(
            unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()) },
            0
        );
        // The master stays in the test; neither raw descriptor is inherited.
        let mut master = unsafe { fs::File::from_raw_fd(master) };
        let slave = unsafe { fs::File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let output = command(&home)
            .args(args)
            .stdout(Stdio::from(slave))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        let mut received = vec![0; header.len()];
        master.read_exact(&mut received).unwrap();
        assert_eq!(received, header.as_bytes());
    }
}

#[test]
fn grouped_queries_and_failures_match_direct_commands() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for (direct, grouped) in [
        (vec!["ps", "-aq"], vec!["container", "ls", "-aq"]),
        (vec!["images", "-q"], vec!["image", "ls", "-q"]),
        (
            vec!["start", "missing"],
            vec!["container", "start", "missing"],
        ),
        (
            vec!["stop", "missing"],
            vec!["container", "stop", "missing"],
        ),
        (vec!["rm", "missing"], vec!["container", "rm", "missing"]),
        (
            vec!["logs", "missing"],
            vec!["container", "logs", "missing"],
        ),
        (vec!["rmi", "missing"], vec!["image", "rm", "missing"]),
    ] {
        let expected = command(&home).args(&direct).output().unwrap();
        let actual = command(&home).args(&grouped).output().unwrap();
        assert_eq!(actual.status.code(), expected.status.code(), "{grouped:?}");
        assert_eq!(actual.stdout, expected.stdout, "{grouped:?}");
        assert_eq!(actual.stderr, expected.stderr, "{grouped:?}");
    }
}

#[test]
fn docker_help_and_empty_queries_are_inert_and_reject_unsupported_commands() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for name in [
        "run", "build", "pull", "images", "rmi", "exec", "ps", "start", "stop", "rm", "logs",
    ] {
        let output = command(&home).args([name, "--help"]).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
    }
    assert!(!home.exists(), "help created a catalog or owner");
    for args in [
        vec!["build", "--privileged", "."],
        vec!["run", "--privileged", "image"],
        vec!["compose", "up", "--privileged"],
    ] {
        assert!(!command(&home).args(args).output().unwrap().status.success());
    }
    assert!(!home.exists(), "invalid commands changed storage");
    let output = command(&home)
        .args(["run", "--privileged", "image"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    for args in [vec!["images", "-q"], vec!["ps", "-aq"]] {
        let output = command(&home).args(args).output().unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    assert_eq!(fs::read_dir(home.join("instances")).unwrap().count(), 0);
}

#[test]
fn docker_run_rejects_a_foreign_platform_before_pulling() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    let foreign = if cfg!(target_arch = "aarch64") {
        "linux/amd64"
    } else {
        "linux/arm64"
    };
    let output = command(&home)
        .args(["run", "--platform", foreign, "unused-image", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cross-architecture emulation"), "{stderr}");
    assert!(!stderr.contains("Pulling"), "{stderr}");
    assert_eq!(fs::read_dir(home.join("instances")).unwrap().count(), 0);
}

#[test]
fn stop_infinite_timeout_reaches_container_lookup_and_invalid_negative_is_inert() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    let invalid = command(&home)
        .args(["stop", "-t", "-2", "missing"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(!home.exists(), "invalid timeout changed storage");
    for arguments in [
        vec!["stop", "-t", "-1", "missing"],
        vec!["stop", "--timeout=-1", "missing"],
    ] {
        let output = command(&home).args(arguments).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("No such container"));
    }
}

#[test]
fn pull_and_implicit_run_report_waiting_before_network_or_vm_start() {
    use fs2::FileExt;
    use sha2::{Digest, Sha256};
    use std::{
        io::{BufRead, BufReader},
        sync::mpsc,
        time::Duration,
    };
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().join("store");
    pvisor::docker::Store::open(home.clone()).unwrap();
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => panic!("unsupported test architecture: {other}"),
    };
    // Hold the isolated Docker pool's preparation lock. Neither command can
    // reach a registry; progress must be flushed while the request is waiting.
    let key =
        serde_json::to_vec(&("registry-1.docker.io/library/ubuntu@latest", architecture)).unwrap();
    let locks = home.join("images/pull-locks");
    fs::create_dir_all(&locks).unwrap();
    let hash: String = Sha256::digest(key)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let lock = fs::File::create(locks.join(hash)).unwrap();
    lock.lock_exclusive().unwrap();
    for args in [
        vec!["pull", "ubuntu:latest"],
        vec!["run", "ubuntu:latest", "echo", "hello"],
    ] {
        let mut child = command(&home)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let lines: Vec<_> = BufReader::new(stderr)
                .lines()
                .take(2)
                .map(Result::unwrap)
                .collect();
            let _ = send.send(lines);
        });
        let lines = receive.recv_timeout(Duration::from_secs(5));
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        reader.join().unwrap();
        assert_eq!(
            lines.unwrap(),
            ["Pulling ubuntu:latest", "Waiting for image preparation..."]
        );
        assert!(output.stdout.is_empty());
    }
}

pub(crate) struct Native {
    pub(crate) _temporary: tempfile::TempDir,
    pub(crate) home: PathBuf,
    pub(crate) binary: PathBuf,
}
impl Native {
    pub(crate) fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let binary = temporary.path().join("pvisor");
        let source_binary = std::env::var_os("PVISOR_DOCKER_TEST_BINARY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_pvisor")));
        fs::copy(&source_binary, &binary).unwrap();
        #[cfg(target_os = "linux")]
        {
            let firmware = std::env::var_os("PVISOR_TEST_LIBRARY_DIR")
                .map(PathBuf::from)
                .and_then(|directory| {
                    ["libkrunfw.so.5", "libkrunfw.so.5.6.2"]
                        .into_iter()
                        .map(|name| directory.join(name))
                        .find(|path| path.is_file())
                })
                .unwrap_or_else(|| source_binary.parent().unwrap().join("libkrunfw.so.5"));
            if firmware.is_file() {
                std::os::unix::fs::symlink(
                    firmware.canonicalize().unwrap(),
                    temporary.path().join("libkrunfw.so.5"),
                )
                .unwrap();
            }
        }
        #[cfg(target_os = "macos")]
        {
            let firmware = source_binary
                .as_path()
                .parent()
                .unwrap()
                .join("libkrunfw.5.dylib")
                .canonicalize()
                .expect("build the packaged macOS firmware first");
            std::os::unix::fs::symlink(firmware, temporary.path().join("libkrunfw.5.dylib"))
                .unwrap();
            assert!(
                Command::new("codesign")
                    .args(["--force", "--sign", "-", "--entitlements"])
                    .arg(
                        Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("../pvisor/macos-hypervisor.entitlements")
                    )
                    .arg(&binary)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let home = temporary.path().join("store");
        pvisor::docker::Store::open(home.clone()).unwrap();
        let mut image = if let Some(reference) = std::env::var_os("PVISOR_DOCKER_TEST_IMAGE") {
            let image = pvisor::docker::Store::open(home.clone())
                .unwrap()
                .pull(reference.to_str().unwrap())
                .unwrap();
            assert!(image.cache.handle.starts_with("pvisor-image-pack:v1:"));
            image
        } else {
            let rootfs = PathBuf::from(std::env::var_os("PVISOR_DOCKER_TEST_ROOTFS").expect(
                "set PVISOR_DOCKER_TEST_ROOTFS to a native Linux rootfs with sh/cat/sleep",
            ));
            let dockerfile = temporary.path().join("Dockerfile");
            fs::write(&dockerfile, "FROM scratch\nCOPY . /\n").unwrap();
            pvisor::docker::build::build(
                &pvisor::docker::Store::open(home.clone()).unwrap(),
                &pvisor::docker::build::BuildOptions {
                    context: rootfs,
                    file: dockerfile,
                    tags: vec!["fixture:latest".into()],
                    build_args: std::collections::BTreeMap::new(),
                    target: None,
                    platform: None,
                    pull: false,
                    no_cache: false,
                    cpus: 1,
                    memory_mib: 32,
                    network: false,
                    timeout: Duration::from_secs(30),
                    quiet: true,
                    output: None,
                },
            )
            .unwrap()
        };
        image.reference = "fixture:latest".into();
        // This is an isolated catalog fixture, never a real user's image store.
        fs::write(
            home.join("images.json"),
            serde_json::to_vec(&[image]).unwrap(),
        )
        .unwrap();
        Self {
            _temporary: temporary,
            home,
            binary,
        }
    }
    fn call(&self, args: &[&str], stdin: Option<&[u8]>, expected: i32) -> Output {
        let mut child = Command::new(&self.binary)
            .env("PVISOR_DOCKER_HOME", &self.home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(stdin) = stdin {
            use std::io::Write;
            child.stdin.as_mut().unwrap().write_all(stdin).unwrap();
        }
        drop(child.stdin.take());
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn session(&self, script: &str, expected: i32) {
        let root = self._temporary.path();
        let mut command = Command::new(&self.binary);
        for (key, directory) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "runtime"),
        ] {
            fs::create_dir(root.join(directory)).unwrap();
            command.env(key, root.join(directory));
        }
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let output = command
            .current_dir(workspace)
            .env("PVISOR_RUN_HOME", root.join("sessions"))
            .env("PVISOR_STARTUP_TIMING", "0")
            .args(["spawn", "--executor", "vm", "--rootfs"])
            .arg(std::env::var_os("PVISOR_DOCKER_TEST_ROOTFS").unwrap())
            .args(["--stdio", "capture", "--", "/bin/sh", "-c", script])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        let _ = Command::new(&self.binary)
            .env("PVISOR_DOCKER_HOME", &self.home)
            .args(["rm", "-f", "native-test"])
            .output();
    }
}

fn native_interactive_run(auto_remove: bool, script: &str, stdin: Option<&[u8]>) -> Output {
    use std::io::Write;

    let native = Native::new();
    let mut command = Command::new(&native.binary);
    command
        .env("PVISOR_DOCKER_HOME", &native.home)
        .env_remove("PVISOR_IMAGE_STORE")
        .arg("run");
    if auto_remove {
        command.arg("--rm");
    }
    let mut child = command
        .args([
            "-i",
            "--name",
            "native-test",
            "--network",
            "none",
            "--cpus",
            "1",
            "--memory",
            "128m",
            "fixture",
            "sh",
            "-c",
            script,
        ])
        .stdin(stdin.map_or_else(Stdio::null, |_| Stdio::piped()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(stdin) = stdin {
        child.stdin.take().unwrap().write_all(stdin).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(75);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("interactive run timed out: {command:?}: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(37), "{command:?}: {output:?}");
    let listed = native.call(&["ps", "-aq"], None, 0);
    assert_eq!(listed.stdout.is_empty(), auto_remove, "{listed:?}");
    output
}

const IMMEDIATE_EXIT: &str = "printf output; printf error >&2; exit 37";

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_native_interactive_immediate_exit_retained() {
    let output = native_interactive_run(false, IMMEDIATE_EXIT, None);
    assert_eq!(output.stdout, b"output");
    assert_eq!(output.stderr, b"error");
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_native_interactive_immediate_exit_auto_remove() {
    let output = native_interactive_run(true, IMMEDIATE_EXIT, None);
    assert_eq!(output.stdout, b"output");
    assert_eq!(output.stderr, b"error");
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_native_interactive_stdin_forwards_bytes_and_eof() {
    let input = b"first\0second\n";
    let output = native_interactive_run(true, "cat; printf error >&2; exit 37", Some(input));
    assert_eq!(output.stdout, input);
    assert_eq!(output.stderr, b"error");
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn compose_native_command_overrides_and_yaml_fragments() {
    let native = Native::new();
    let directory = native.home.parent().unwrap();
    let context = directory.join("argv-context");
    fs::create_dir(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        r#"FROM fixture:latest
ENTRYPOINT ["sh", "-c", "printf 'zero=<%s> count=%s\\n' \"$0\" \"$#\"; for arg; do printf '<%s>\\n' \"$arg\"; done; sleep 300", "image-entry"]
CMD ["image-cmd"]
"#,
    ).unwrap();
    native.call(
        &[
            "build",
            "-t",
            "argv-fixture:latest",
            context.to_str().unwrap(),
        ],
        None,
        0,
    );
    let file = directory.join("argv-compose.yaml");
    fs::write(&file, r#"
name: compose-argv
x-base: &base
  image: argv-fixture:latest
  cpus: 1
  mem_limit: 128m
x-entry: &entry
  - sh
  - -c
  - 'printf "zero=<%s> count=%s\n" "$$0" "$$#"; for arg; do printf "<%s>\n" "$$arg"; done; sleep 300'
  - override-entry
services:
  inherited:
    <<: *base
    entrypoint: null
    command: null
  empty-list:
    <<: *base
    command: []
  empty-string:
    <<: *base
    command: ''
  replaced:
    <<: *base
    entrypoint: *entry
    command: null
  arguments:
    <<: *base
    entrypoint: *entry
    command: ['two words', '', '$$HOME']
  cleared-list:
    <<: *base
    entrypoint: []
    command: [sh, -c, 'echo direct-list; sleep 300']
  cleared-string:
    <<: *base
    entrypoint: ''
    command: [sh, -c, 'echo direct-string; sleep 300']
"#).unwrap();
    let store = pvisor::docker::Store::open(native.home.clone()).unwrap();
    struct Cleanup(pvisor::docker::Store);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for instance in self.0.instances(true).unwrap_or_default() {
                if instance
                    .compose
                    .as_ref()
                    .is_some_and(|member| member.project == "compose-argv")
                {
                    let _ = self.0.stop(&instance.id, Duration::ZERO, None);
                    let _ = self.0.remove(&instance.id, false);
                }
            }
        }
    }
    let _cleanup = Cleanup(store.clone());
    let compose = |args: &[&str]| {
        let mut command = vec!["compose", "-f", file.to_str().unwrap()];
        command.extend_from_slice(args);
        native.call(&command, None, 0)
    };
    compose(&["up", "--wait"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    for (service, expected) in [
        ("inherited", "zero=<image-entry> count=1\n<image-cmd>\n"),
        ("empty-list", "zero=<image-entry> count=0\n"),
        ("empty-string", "zero=<image-entry> count=0\n"),
        ("replaced", "zero=<override-entry> count=0\n"),
        (
            "arguments",
            "zero=<override-entry> count=3\n<two words>\n<>\n<$HOME>\n",
        ),
        ("cleared-list", "direct-list\n"),
        ("cleared-string", "direct-string\n"),
    ] {
        let name = format!("compose-argv-{service}-1");
        loop {
            let output = native.call(&["logs", &name], None, 0);
            if output.stdout == expected.as_bytes() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{service}: {output:?}, wanted {expected:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let identities: Vec<_> = store
        .instances(true)
        .unwrap()
        .into_iter()
        .map(|instance| (instance.id, instance.generation))
        .collect();
    compose(&["up", "--wait"]);
    for (id, generation) in identities {
        assert_eq!(store.resolve(&id).unwrap().generation, generation);
    }
    compose(&["down", "-t", "0"]);
    assert!(store.instances(true).unwrap().is_empty());
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn compose_native_vm_project_lifecycle_preserves_identity_and_exec_status() {
    let native = Native::new();
    let directory = native.home.parent().unwrap();
    let file = directory.join("compose.yaml");
    let context = directory.join("compose-context");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("Dockerfile"), "FROM fixture:latest\n").unwrap();
    fs::write(
        &file,
        r#"
name: compose-native
services:
  first:
    image: fixture:latest
    cpus: 1
    mem_limit: 128m
    command: [sh, -c, "echo first-ready; sleep 300"]
  second:
    build: ./compose-context
    cpus: 1
    mem_limit: 128m
    depends_on: [first]
    environment:
      COMPOSE_MESSAGE: hello-compose
    volumes: [data:/data]
    command: [sh, -c, "echo second-ready; sleep 300"]
volumes:
  data: {}
"#,
    )
    .unwrap();
    let store = pvisor::docker::Store::open(native.home.clone()).unwrap();
    struct Cleanup(pvisor::docker::Store);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for instance in self.0.instances(true).unwrap_or_default() {
                if instance
                    .compose
                    .as_ref()
                    .is_some_and(|member| member.project == "compose-native")
                {
                    let _ = self.0.stop(&instance.id, Duration::ZERO, None);
                    let _ = self.0.remove(&instance.id, false);
                }
            }
        }
    }
    let _cleanup = Cleanup(store.clone());
    let compose = |args: &[&str], expected| {
        let mut command = vec!["compose", "-f", file.to_str().unwrap()];
        command.extend_from_slice(args);
        native.call(&command, None, expected)
    };
    compose(&["up", "-d", "second"], 0);
    let initial = store.instances(true).unwrap();
    assert_eq!(initial.len(), 2);
    assert!(initial.iter().all(|instance| instance.state == "running"));
    let first = store.resolve("compose-native-first-1").unwrap();
    let second = store.resolve("compose-native-second-1").unwrap();
    assert!(first.created_ms <= second.created_ms);
    assert!(
        second
            .config
            .peers
            .as_ref()
            .unwrap()
            .aliases
            .contains(&"second".into())
    );
    compose(&["up", "-d"], 0);
    assert_eq!(
        store.resolve(&second.id).unwrap().generation,
        second.generation
    );
    let output = compose(
        &[
            "exec",
            "-T",
            "--interactive=false",
            "second",
            "sh",
            "-c",
            "echo \"$COMPOSE_MESSAGE\"; echo kept > /compose-kept; echo persistent > /data/keep; exit 23",
        ],
        23,
    );
    assert_eq!(output.stdout, b"hello-compose\n");
    let logs = compose(&["logs"], 0);
    assert!(String::from_utf8_lossy(&logs.stdout).contains("first | first-ready"));
    assert!(String::from_utf8_lossy(&logs.stdout).contains("second | second-ready"));
    compose(&["stop", "-t", "0"], 0);
    compose(&["start"], 0);
    assert_eq!(
        store.resolve("compose-native-second-1").unwrap().id,
        second.id
    );
    let output = compose(
        &[
            "exec",
            "-T",
            "--interactive=false",
            "second",
            "cat",
            "/compose-kept",
        ],
        0,
    );
    assert_eq!(output.stdout, b"kept\n");
    fs::write(
        &file,
        fs::read_to_string(&file)
            .unwrap()
            .replace("hello-compose", "updated-compose"),
    )
    .unwrap();
    compose(&["up", "-d", "--no-recreate", "second"], 0);
    assert_eq!(
        store.resolve("compose-native-second-1").unwrap().id,
        second.id
    );
    compose(&["up", "-d", "--build", "second"], 0);
    let replaced = store.resolve("compose-native-second-1").unwrap();
    assert_ne!(replaced.id, second.id);
    assert_eq!(
        store.resolve("compose-native-first-1").unwrap().id,
        first.id
    );
    let output = compose(
        &[
            "exec",
            "-T",
            "--interactive=false",
            "second",
            "sh",
            "-c",
            "echo \"$COMPOSE_MESSAGE\"; cat /data/keep; test ! -e /compose-kept",
        ],
        0,
    );
    assert_eq!(output.stdout, b"updated-compose\npersistent\n");
    let data = replaced
        .config
        .mounts
        .iter()
        .find(|mount| mount.target == Path::new("/data"))
        .unwrap()
        .source
        .clone();
    compose(&["down", "-t", "0"], 0);
    assert!(data.is_dir());
    compose(&["down", "-v"], 0);
    assert!(!data.exists());
    compose(&["down"], 0);
    assert!(store.instances(true).unwrap().is_empty());
    assert_eq!(store.networks().unwrap().len(), 2);
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_stop_infinite_timeout_waits_past_default_grace_without_escalating() {
    use std::time::{Duration, Instant};
    let native = Native::new();
    native.call(&["run", "-d", "--name", "native-test", "--cpus", "1", "-m", "256m", "--network", "none", "fixture",
        "sh", "-c", "trap 'touch /stop-requested; sleep 11; echo graceful; exit 0' TERM; touch /stop-ready; while :; do sleep 1; done"], None, 0);
    native.call(
        &[
            "exec",
            "native-test",
            "sh",
            "-c",
            "while test ! -f /stop-ready; do sleep 0.01; done",
        ],
        None,
        0,
    );
    let invalid = native.call(
        &["stop", "--timeout", "9223372036854775807", "native-test"],
        None,
        1,
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("stop timeout exceeds monotonic clock range")
    );
    native.call(
        &[
            "exec",
            "native-test",
            "sh",
            "-c",
            "test ! -e /stop-requested",
        ],
        None,
        0,
    );
    let started = Instant::now();
    let mut child = Command::new(&native.binary)
        .env("PVISOR_DOCKER_HOME", &native.home)
        .args(["stop", "-t", "-1", "native-test"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(25) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("infinite stop did not finish after the guest's graceful exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"native-test\n");
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert_eq!(
        native.call(&["logs", "native-test"], None, 0).stdout,
        b"graceful\n"
    );
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_ROOTFS"]
fn session_native_vm_uses_shared_supervision() {
    Native::new().session(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pvisor-guest/tests/fixtures/reap_orphans.sh"
        )),
        0,
    );
    Native::new().session("echo session-stderr >&2; exit 7", 7);
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_IMAGE or PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_native_attached_start_streams_only_the_new_generation() {
    let native = Native::new();
    let args = [
        "run",
        "--name",
        "native-test",
        "--network",
        "none",
        "fixture",
        "/bin/sh",
        "-c",
        "n=$(cat /attempt 2>/dev/null || printf 0); n=$((n+1)); \
         printf '%s' \"$n\" > /attempt; printf 'out-%s\\n' \"$n\"; \
         printf 'err-%s\\n' \"$n\" >&2; exit 23",
    ];
    let first = native.call(&args, None, 23);
    assert_eq!(first.stdout, b"out-1\n");
    assert_eq!(first.stderr, b"err-1\n");
    for (args, attempt) in [
        (&["start", "-a", "native-test"][..], 2),
        (&["container", "start", "--attach", "native-test"][..], 3),
    ] {
        let output = native.call(args, None, 23);
        assert_eq!(output.stdout, format!("out-{attempt}\n").as_bytes());
        assert_eq!(output.stderr, format!("err-{attempt}\n").as_bytes());
    }
    let logs = native.call(&["logs", "native-test"], None, 0);
    assert_eq!(logs.stdout, b"out-1\nout-2\nout-3\n");
    assert_eq!(logs.stderr, b"err-1\nerr-2\nerr-3\n");

    native.call(&["rm", "native-test"], None, 0);
    native.call(
        &[
            "run",
            "-d",
            "--name",
            "native-test",
            "--network",
            "none",
            "fixture",
            "/bin/sleep",
            "180",
        ],
        None,
        0,
    );
    let rejected = native.call(&["start", "-a", "native-test"], None, 1);
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("requires an inactive container"));
    native.call(&["exec", "native-test", "/bin/true"], None, 0);
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_native_vm_lifecycle_streams_terminal_and_persistent_upper() {
    let native = Native::new();
    let reap_orphans = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../pvisor-guest/tests/fixtures/reap_orphans.sh"
    ));
    native.call(
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "fixture",
            "/bin/sh",
            "-c",
            reap_orphans,
        ],
        None,
        0,
    );
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mapping = format!("127.0.0.1:{}:8080", occupied.local_addr().unwrap().port());
    let output = native.call(
        &[
            "run",
            "-d",
            "--rm",
            "-p",
            &mapping,
            "fixture",
            "/bin/sleep",
            "60",
        ],
        None,
        125,
    );
    assert!(
        output.stdout.is_empty(),
        "failed startup printed a container ID"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to start"));
    drop(occupied);
    native.call(
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "fixture",
            "/no-such-command",
        ],
        None,
        127,
    );
    let output = native.call(
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "fixture",
            "/bin/sh",
            "-c",
            "echo out; echo err >&2; exit 7",
        ],
        None,
        7,
    );
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"err\n");
    let output = native.call(
        &[
            "run",
            "-d",
            "--name",
            "native-test",
            "--network",
            "none",
            "fixture",
            "/bin/sh",
            "-c",
            "echo retained >/retained; trap 'exit 0' TERM; while :; do sleep 1; done",
        ],
        None,
        0,
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim().len(), 64);
    native.call(&["exec", "native-test", "/no-such-command"], None, 127);
    native.call(
        &["exec", "native-test", "/bin/sh", "-c", reap_orphans],
        None,
        0,
    );
    std::thread::scope(|scope| {
        for code in [7, 23, 0, 19] {
            let native = &native;
            scope.spawn(move || {
                native.call(
                    &[
                        "exec",
                        "native-test",
                        "/bin/sh",
                        "-c",
                        &format!("exit {code}"),
                    ],
                    None,
                    code,
                );
            });
        }
    });
    let output = native.call(
        &["exec", "-i", "native-test", "/bin/cat"],
        Some(b"input\n"),
        0,
    );
    assert_eq!(output.stdout, b"input\n");
    let output = native.call(
        &[
            "exec",
            "-t",
            "native-test",
            "/bin/sh",
            "-c",
            "test -t 0 && test -t 1 && echo tty",
        ],
        None,
        0,
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("tty"));
    native.call(&["stop", "-t", "2", "native-test"], None, 0);
    native.call(&["start", "native-test"], None, 0);
    let output = native.call(&["exec", "native-test", "/bin/cat", "/retained"], None, 0);
    assert_eq!(output.stdout, b"retained\n");
    native.call(&["rm", "-f", "native-test"], None, 0);

    let mut child = Command::new(&native.binary)
        .env("PVISOR_DOCKER_HOME", &native.home)
        .args([
            "run",
            "--rm",
            "-i",
            "--name",
            "native-test",
            "--network",
            "none",
            "fixture",
            "/bin/sh",
            "-c",
            "read ready; trap 'exit 0' TERM; echo ready; while :; do sleep 1; done",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::{Read, Write};
    child.stdin.as_mut().unwrap().write_all(b"ready\n").unwrap();
    let mut ready = [0; 6];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready\n");
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn docker_build_cli_exports_scratch_image_and_keeps_tags_on_error() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().join("store");
    let context = temporary.path().join("context");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("payload"), "hello").unwrap();
    fs::write(context.join("Dockerfile"), "FROM scratch AS source\nARG MESSAGE=default\nENV MESSAGE=$MESSAGE LITERAL='${MESSAGE}'\nCOPY payload /payload\nFROM source AS final\nARG MESSAGE\nENV INHERITED=$MESSAGE\nCMD [\"/payload\"]\n").unwrap();
    let iid = temporary.path().join("iid");
    let archive = temporary.path().join("image.tar");
    let output = command(&home)
        .args([
            "build",
            "--no-cache",
            "-q",
            "-t",
            "built:test",
            "--build-arg",
            "MESSAGE=custom",
            "--iidfile",
        ])
        .arg(&iid)
        .arg("--output")
        .arg(format!("type=oci,dest={}", archive.display()))
        .arg(&context)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read(&iid).unwrap(), output.stdout);
    let images = pvisor::docker::Store::open(home.clone())
        .unwrap()
        .images()
        .unwrap();
    let image = images.iter().find(|i| i.reference == "built:test").unwrap();
    assert_eq!(image.env["MESSAGE"], "custom");
    assert_eq!(image.env["INHERITED"], "custom");
    assert_eq!(image.env["LITERAL"], "${MESSAGE}");
    let store = pvisor::docker::Store::open(home.clone()).unwrap();
    let opened = store.open_image(image).unwrap();
    assert_eq!(
        pvisor_overlay_core::backend::read_at(&opened.rootfs().join("payload"), 0, 5)
            .unwrap()
            .unwrap(),
        b"hello"
    );
    assert!(image.cache.handle.starts_with("pvisor-image-pack:v1:"));
    assert!(serde_json::to_value(image).unwrap().get("rootfs").is_none());
    assert!(archive.is_file());
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY absent /payload\n",
    )
    .unwrap();
    assert!(
        !command(&home)
            .args(["build", "-q", "-t", "built:test"])
            .arg(&context)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        pvisor::docker::Store::open(home).unwrap().images().unwrap()[0].id,
        image.id
    );
}

#[test]
#[ignore = "requires native virtualization, local sockets and PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_build_native_vm_multistep_roundtrip_failure_and_timeout() {
    let native = Native::new();
    let context = native._temporary.path().join("context");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("payload"), "copied").unwrap();
    let dockerfile = context.join("Dockerfile");
    fs::write(&dockerfile, "FROM fixture AS compiler\nARG MESSAGE=hello\nCOPY payload /input\nRUN printf '%s' \"$MESSAGE\" > /result; cat /input >> /result; cp /result /removed; ln /result /alias; chmod 0750 /result; chown 123:456 /result\nRUN test -f /result && rm /removed\nRUN (sleep 2; echo leaked > /late) >/dev/null 2>&1 & echo ready > /ready\nRUN sleep 3; test ! -e /late\nFROM fixture\nCOPY --from=compiler /result /output\nCMD [\"/bin/cat\",\"/output\"]\n").unwrap();
    let context = context.to_str().unwrap();
    native.call(
        &[
            "build",
            "--network=none",
            "--timeout=30",
            "-t",
            "built:native",
            context,
        ],
        None,
        0,
    );
    let output = native.call(&["run", "--rm", "--network=none", "built:native"], None, 0);
    assert_eq!(output.stdout, b"hellocopied");
    let old = pvisor::docker::Store::open(native.home.clone())
        .unwrap()
        .images()
        .unwrap()
        .into_iter()
        .find(|i| i.reference == "built:native")
        .unwrap()
        .id;
    fs::write(
        &dockerfile,
        "FROM fixture\nRUN echo failed > /not-published; exit 7\n",
    )
    .unwrap();
    let failed = native.call(
        &["build", "--network=none", "-t", "built:native", context],
        None,
        1,
    );
    assert!(String::from_utf8_lossy(&failed.stderr).contains("status 7"));
    fs::write(&dockerfile, "FROM fixture\nRUN sleep 30\n").unwrap();
    let start = std::time::Instant::now();
    let failed = native.call(
        &[
            "build",
            "--network=none",
            "--timeout=2",
            "-t",
            "built:native",
            context,
        ],
        None,
        1,
    );
    assert!(String::from_utf8_lossy(&failed.stderr).contains("time budget"));
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    let images = pvisor::docker::Store::open(native.home.clone())
        .unwrap()
        .images()
        .unwrap();
    assert_eq!(
        images
            .iter()
            .find(|i| i.reference == "built:native")
            .unwrap()
            .id,
        old
    );
    assert_eq!(
        fs::read_dir(native.home.join("builds/workspaces-v1"))
            .unwrap()
            .count(),
        0
    );
    for entry in fs::read_dir(native.home.join("instances")).unwrap() {
        let entry = entry.unwrap();
        // A completed --rm can leave the empty retirement directory.
        assert_eq!(entry.file_name(), ".retired");
        assert!(entry.file_type().unwrap().is_dir());
        assert!(fs::read_dir(entry.path()).unwrap().next().is_none());
    }
}

#[test]
#[ignore = "requires native virtualization, process inspection and PVISOR_DOCKER_TEST_ROOTFS"]
fn docker_build_frontend_death_terminates_its_vm() {
    let native = Native::new();
    let context = native._temporary.path().join("context");
    fs::create_dir(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM fixture\nRUN echo running > /marker; sleep 60\n",
    )
    .unwrap();
    let mut frontend = Command::new(&native.binary)
        .env("PVISOR_DOCKER_HOME", &native.home)
        .args(["build", "--network=none", "-t", "never:published"])
        .arg(&context)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Kill only this test's frontend/VM, identified by both parent PID and private store.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let vm = loop {
        let listing = Command::new("ps")
            .args(["-axo", "pid=,ppid=,command="])
            .output()
            .unwrap();
        let pid = String::from_utf8_lossy(&listing.stdout)
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let pid: i32 = fields.next()?.parse().ok()?;
                let parent: u32 = fields.next()?.parse().ok()?;
                (parent == frontend.id()
                    && fields.any(|arg| arg == "--pvisor-internal-docker-build-vm")
                    && line.contains(native.home.to_str().unwrap()))
                .then_some(pid)
            });
        if let Some(pid) = pid {
            break pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "build VM did not start"
        );
        assert!(
            frontend.try_wait().unwrap().is_none(),
            "build ended prematurely"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let managed = native.home.join("builds/workspaces-v1");
    let workspaces = fs::read_dir(&managed)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(workspaces.len(), 1, "expected one active build workspace");
    // Allow the self-exec VM to install its lifetime reader, then simulate SIGKILL.
    std::thread::sleep(std::time::Duration::from_millis(500));
    frontend.kill().unwrap();
    frontend.wait().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let status = Command::new("ps")
            .args(["-o", "stat=", "-p", &vm.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&status.stdout);
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "VMM survived frontend death: {vm} {state}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(workspaces[0].is_dir(), "abandoned workspace disappeared");
    native.call(&["builder", "prune", "--all", "--force"], None, 0);
    assert!(
        !workspaces[0].exists(),
        "prune left the abandoned workspace"
    );
    assert!(
        pvisor::docker::Store::open(native.home.clone())
            .unwrap()
            .images()
            .unwrap()
            .iter()
            .all(|i| i.reference != "never:published")
    );
}

#[test]
fn docker_network_cli_create_list_inspect_remove_and_reject_unsupported_modes() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().join("store");
    for args in [
        vec!["network", "--help"],
        vec!["network", "create", "--help"],
        vec!["network", "ls", "--help"],
    ] {
        assert!(command(&home).args(args).output().unwrap().status.success());
    }
    assert!(!home.exists());
    let run = |args: &[&str]| {
        let output = command(&home).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let created = run(&[
        "network",
        "create",
        "--driver",
        "bridge",
        "--subnet",
        "172.25.0.0/24",
        "--gateway",
        "172.25.0.254",
        "dev",
    ]);
    let id = String::from_utf8(created.stdout).unwrap().trim().to_owned();
    assert_eq!(id.len(), 64);
    let list = run(&["network", "ls"]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("dev"));
    let quiet = run(&["network", "ls", "-q", "--no-trunc"]);
    assert!(
        String::from_utf8_lossy(&quiet.stdout)
            .lines()
            .any(|line| line == id)
    );
    let inspect = run(&["network", "inspect", "dev"]);
    let networks: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(networks[0]["Name"], "dev");
    assert_eq!(networks[0]["Id"], id);
    assert_eq!(networks[0]["IPAM"]["Config"][0]["Gateway"], "172.25.0.254");
    assert_eq!(networks[0]["IPAM"]["Config"][0]["Subnet"], "172.25.0.0/24");
    for args in [
        vec!["network", "create", "dev"],
        vec!["network", "create", "--subnet", "172.25.0.0/16", "large"],
        vec!["network", "rm", "bridge"],
        vec!["network", "connect", "dev", "container"],
        vec!["run", "--peer-network", "dev", "image"],
        vec!["run", "--network", "host", "image"],
    ] {
        let output = command(&home).args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
    run(&["network", "rm", &id]);
    run(&["network", "rm", "--force", "absent"]);
    assert!(
        !command(&home)
            .args(["network", "inspect", "dev"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
#[cfg(unix)]
fn network_closed_output_reports_io_error_without_panicking() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("store");
    for args in [
        vec!["network", "create", "closed-output"],
        vec!["network", "ls"],
        vec!["network", "ls", "-q"],
        vec!["network", "inspect", "closed-output"],
        vec!["network", "rm", "closed-output"],
    ] {
        // Close the consumer before spawn so failure does not depend on scheduling.
        let (writer, reader) = UnixStream::pair().unwrap();
        drop(reader);
        let output = command(&home)
            .args(&args)
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Broken pipe"), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
    // Output failure does not roll back an already committed catalog mutation.
    let output = command(&home).args(["network", "ls"]).output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("closed-output"));
}
