#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_endian = "little"
))]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};

fn invoke(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pvisor"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn assert_elf(path: &Path, machine: u16) {
    let bytes = fs::read(path).unwrap();
    assert_eq!(&bytes[..6], b"\x7fELF\x02\x01");
    assert_eq!(u16::from_le_bytes([bytes[18], bytes[19]]), machine);
}

const INSTALL: &[&str] = &["sched-ext", "install", "--destdir", "image"];
const REMOVE: &[&str] = &["sched-ext", "uninstall", "--destdir", "image"];
const BUNDLE: &str = "image/usr/local/libexec/pvisor-sched-ext";
const LINK: &str = "image/usr/local/lib/systemd/system/pvisor-fair.service";

#[test]
fn builtin_help_and_offline_install_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(success(invoke(dir, &["--help"])).contains("  sched-ext "));
    let help = success(invoke(dir, &["help", "sched-ext"]));
    for action in ["install", "uninstall", "status"] {
        assert!(help.contains(action));
    }
    success(invoke(dir, INSTALL));
    success(invoke(dir, INSTALL));
    let bundle = dir.join(BUNDLE);
    assert_elf(&bundle.join("fair.bpf.o"), 247); // EM_BPF
    assert_elf(
        &bundle.join("pvisor-fair"),
        if cfg!(target_arch = "aarch64") {
            183
        } else {
            62
        },
    );
    assert_eq!(
        fs::read(bundle.join("fair.bpf.o")).unwrap(),
        include_bytes!("../sched-ext/bundled/fair.bpf.o").as_slice()
    );
    assert_eq!(
        fs::metadata(bundle.join("pvisor-fair"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
    assert_eq!(
        dir.join(LINK).canonicalize().unwrap(),
        bundle.join("pvisor-fair.service")
    );
    assert!(!dir.join("image/usr/local/bin/pvisor-sched-ext").exists());
    assert!(!dir.join("image/etc/systemd").exists());
    success(invoke(dir, REMOVE));
    assert!(!bundle.exists());
    assert!(fs::symlink_metadata(dir.join(LINK)).is_err());
}

#[test]
fn local_files_are_ignored_and_unmanaged_files_are_not_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let link = dir.join(LINK);
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, b"other unit").unwrap();
    assert!(!invoke(dir, INSTALL).status.success());
    assert_eq!(fs::read(&link).unwrap(), b"other unit");
    assert!(!dir.join(BUNDLE).exists());

    fs::remove_file(&link).unwrap();
    fs::create_dir(dir.join(".build")).unwrap();
    for name in ["pvisor-fair", "fair.bpf.o", "pvisor-fair.service"] {
        fs::write(dir.join(".build").join(name), b"untrusted local file").unwrap();
    }
    success(invoke(dir, INSTALL));
    let loader = dir.join(BUNDLE).join("pvisor-fair");
    assert_ne!(fs::read(&loader).unwrap(), b"untrusted local file");
    assert_eq!(
        fs::read(dir.join(BUNDLE).join("fair.bpf.o")).unwrap(),
        include_bytes!("../sched-ext/bundled/fair.bpf.o").as_slice()
    );
    fs::write(&loader, b"changed installation").unwrap();
    assert!(!invoke(dir, INSTALL).status.success());
    fs::remove_file(&link).unwrap();
    fs::write(&link, b"other unit").unwrap();
    assert!(!invoke(dir, REMOVE).status.success());
    assert_eq!(
        fs::read(dir.join(BUNDLE).join("pvisor-fair")).unwrap(),
        b"changed installation"
    );
    assert_eq!(fs::read(&link).unwrap(), b"other unit");
}

#[test]
fn staging_refuses_external_payload_override_and_symlink_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let output = invoke(
        dir,
        &[
            "sched-ext",
            "install",
            "--destdir",
            "image",
            "--build-dir",
            "missing",
        ],
    );
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--build-dir"));
    assert!(!dir.join("image").exists());
    fs::create_dir(dir.join("image")).unwrap();
    fs::create_dir(dir.join(".build")).unwrap();
    symlink(dir.join(".build"), dir.join("image/usr")).unwrap();
    assert!(!invoke(dir, INSTALL).status.success());
    assert!(!dir.join(".build/local").exists());
    assert!(
        !invoke(dir, &["sched-ext", "uninstall", "--destdir", "/"])
            .status
            .success()
    );
}
