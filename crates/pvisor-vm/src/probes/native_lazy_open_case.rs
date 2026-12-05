//! KVM probe for repeated open/close on an immutable or ordinary read-only share.
use pvisor_vm::api::{OverlayConfig, PermissionSemantics, VmBuilder, VmConfiguration, VmRuntime};
use std::{fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [rootfs, share, attachment, workload] = args.as_slice() else {
        return Err("expected ROOTFS SHARE {immutable|readonly} {close|bind|H01|H02|H03}".into());
    };
    if !matches!(workload.as_str(), "close" | "bind" | "H01" | "H02" | "H03") {
        return Err("unknown workload".into());
    }
    let stage = tempfile::tempdir()?;
    let upper = stage.path().join("upper");
    let work = stage.path().join("work");
    fs::create_dir(&upper)?;
    fs::create_dir(&work)?;
    let mut vm = VmBuilder::new(2, 512)?;
    vm.overlay(
        "/dev/root",
        OverlayConfig {
            lower_dirs: vec![PathBuf::from(rootfs)],
            lower_mutability: vec![],
            upper_dir: upper,
            work_dir: Some(work),
            preimage_dir: None,
            apply_target: None,
            baseline_lower: None,
            baseline_content_index: None,
            excluded_paths: vec![],
            access_policy: Default::default(),
            semantics: PermissionSemantics::LinuxComplete,
        },
        0,
    )?;
    let share = fs::canonicalize(share)?;
    match attachment.as_str() {
        "immutable" => vm.immutable_filesystem("lazy-open", &share, 2 << 20)?,
        "readonly" => vm.read_only_filesystem("lazy-open", &share)?,
        _ => return Err("unknown attachment".into()),
    }
    let script = r#"
import concurrent.futures, ctypes, errno, mmap, os, sys, time
c = ctypes.CDLL(None, use_errno=True)
def mount(source, target, kind, flags):
    if c.mount(source, target, kind, ctypes.c_ulong(flags), None):
        raise OSError(ctypes.get_errno(), target)
mount(b'tmpfs', b'/tmp', b'tmpfs', 0)
os.mkdir('/tmp/share')
mount(b'lazy-open', b'/tmp/share', b'virtiofs', 1)
if sys.argv[1] in ('H01', 'H02', 'H03'):
    executable = '/bench-artifacts/payload'
    os.execv(executable, [executable, sys.argv[1], '/tmp/output', '/tmp/share', '3', '512'])
p = '/tmp/share/probe'
os.close(os.open(p, os.O_RDONLY))
begin = time.monotonic_ns()
for _ in range(4096):
    os.close(os.open(p, os.O_RDONLY))
print('LAZY_OPEN_CLOSE_NS', time.monotonic_ns() - begin)
if sys.argv[1] == 'bind':
    f = os.open(p, os.O_RDONLY)
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        assert list(pool.map(lambda _: os.pread(f, 4, 0), range(16))) == [b'abc\n'] * 16
    assert os.lseek(f, 0, os.SEEK_END) == 4
    os.fsync(f)
    os.close(f)
    f = os.open(p, os.O_RDONLY)
    with mmap.mmap(f, 0, access=mmap.ACCESS_COPY) as mapped:
        os.close(f)
        assert mapped[:] == b'abc\n'
        mapped[0] = ord('z')
        assert mapped[:] == b'zbc\n'
    with open(p, 'rb') as f:
        assert f.read() == b'abc\n'
    for op in (lambda: os.open(p, os.O_WRONLY), lambda: os.unlink(p)):
        try:
            op()
        except OSError as e:
            assert e.errno == errno.EROFS
        else:
            raise AssertionError('changed the read-only share')
    f = os.open(p, os.O_RDONLY)
    pid = os.fork()
    if pid == 0:
        os.setgid(65534)
        os.setuid(65534)
        try:
            os.open(p, os.O_RDONLY)
        except OSError as e:
            assert e.errno == errno.EACCES
        else:
            raise AssertionError('open reused another credential')
        assert os.pread(f, 4, 0) == b'abc\n'
        os._exit(0)
    assert os.waitpid(pid, 0)[1] == 0
    os.close(f)
print('NATIVE_LAZY_OPEN_PASS', flush=True)
"#;
    let launch = serde_json::json!({
        "argv": ["/usr/bin/python3", "-B", "-u", "-c", script, workload],
        "cwd": "/",
        "env": {"PYTHONDONTWRITEBYTECODE": "1"}
    });
    vm.virtual_file(
        "/dev/root",
        "/.pvisor-guest.json",
        serde_json::to_vec(&launch)?,
        0o400,
        true,
    )?;
    vm.run(|_| Ok(()))?;
    Ok(())
}
