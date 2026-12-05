use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

const BUNDLE: &str = "usr/local/libexec/pvisor-sched-ext";
const UNIT: &str = "pvisor-fair.service";
const UNIT_DIR: &str = "usr/local/lib/systemd/system";
const UNIT_LINK: &str = "../../../libexec/pvisor-sched-ext/pvisor-fair.service";
const SCX_STATE: &str = "/sys/kernel/sched_ext/state";
#[cfg(target_arch = "x86_64")]
const LOADER: &[u8] = include_bytes!("../../sched-ext/bundled/pvisor-fair.x86_64");
#[cfg(target_arch = "aarch64")]
const LOADER: &[u8] = include_bytes!("../../sched-ext/bundled/pvisor-fair.aarch64");
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const LOADER: &[u8] = &[];
const FILES: &[(&str, u32, &[u8])] = &[
    ("pvisor-fair", 0o755, LOADER),
    (
        "fair.bpf.o",
        0o644,
        include_bytes!("../../sched-ext/bundled/fair.bpf.o"),
    ),
    (
        UNIT,
        0o644,
        include_bytes!("../../sched-ext/pvisor-fair.service"),
    ),
];

#[derive(Debug, Subcommand)]
pub(super) enum Action {
    /// Install the bundled loader, BPF policy and systemd unit without enabling or starting it.
    Install {
        /// Stage files in an offline root without contacting systemd.
        #[arg(long)]
        destdir: Option<PathBuf>,
    },
    /// Show the kernel's active scheduler policy (read-only).
    Status,
    /// Remove the stopped, disabled installation.
    Uninstall {
        /// Remove files from an offline root without contacting systemd.
        #[arg(long)]
        destdir: Option<PathBuf>,
    },
}

fn systemctl(args: &[&str]) -> Result<String> {
    let output = Command::new("/usr/bin/systemctl")
        .arg("--system")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "systemctl {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn safe_path(path: &Path, live: bool) -> Result<()> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                ensure!(
                    !meta.is_symlink(),
                    "refusing symlink: {}",
                    ancestor.display()
                );
                if live {
                    ensure!(
                        meta.uid() == 0 && meta.mode() & 0o022 == 0,
                        "not a root-controlled path: {}",
                        ancestor.display()
                    );
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn check_layout(bundle: &Path, link: &Path, live: bool) -> Result<()> {
    ensure!(
        fs::read_link(link).ok().as_deref() == Some(Path::new(UNIT_LINK)),
        "not a pVisor-managed unit link: {}",
        link.display()
    );
    let entries = fs::read_dir(bundle)?.collect::<io::Result<Vec<_>>>()?;
    ensure!(
        entries.len() == FILES.len(),
        "unexpected files in {}; refusing to change it",
        bundle.display()
    );
    for &(name, _, _) in FILES {
        let path = bundle.join(name);
        safe_path(&path, live)?;
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "not a regular file: {}",
            path.display()
        );
    }
    Ok(())
}

fn mkdirs(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(path)
}

fn install(bundle: &Path, link: &Path, live: bool) -> Result<()> {
    mkdirs(bundle.parent().context("scheduler bundle has no parent")?)?;
    match fs::DirBuilder::new().mode(0o755).create(bundle) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            check_layout(bundle, link, live)?;
            for &(name, mode, data) in FILES {
                let path = bundle.join(name);
                ensure!(
                    fs::metadata(&path)?.mode() & 0o7777 == mode && fs::read(&path)? == data,
                    "different installation exists; stop, disable and uninstall before upgrading"
                );
            }
            return Ok(());
        }
        result => result?,
    }
    let result = (|| -> Result<()> {
        for &(name, mode, data) in FILES {
            let file = fs::File::create_new(bundle.join(name))?;
            (&file).write_all(data)?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        mkdirs(link.parent().context("systemd unit link has no parent")?)?;
        symlink(UNIT_LINK, link)
            .with_context(|| format!("install unit link {}", link.display()))?;
        Ok(())
    })();
    if result.is_err() {
        for &(name, _, _) in FILES {
            let _ = fs::remove_file(bundle.join(name));
        }
        let _ = fs::remove_dir(bundle);
    }
    result
}

pub(super) fn run(action: Action) -> Result<()> {
    let (destdir, installing) = match action {
        Action::Status => {
            let state =
                fs::read_to_string(SCX_STATE).context("cannot read kernel sched_ext state")?;
            let policy = if state.trim() == "enabled" {
                fs::read_to_string("/sys/kernel/sched_ext/root/ops")?
            } else {
                state
            };
            println!("kernel policy: {}", policy.trim());
            return Ok(());
        }
        Action::Install { destdir } => {
            ensure!(
                !LOADER.is_empty() && cfg!(target_endian = "little"),
                "no bundled pvisor_fair loader for this architecture"
            );
            (destdir, true)
        }
        Action::Uninstall { destdir } => (destdir, false),
    };
    let live = destdir.is_none();
    if live {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "live installation/removal requires root"
        );
        ensure!(
            Path::new("/run/systemd/system").is_dir(),
            "a running systemd system manager is required"
        );
    }
    let root = if let Some(dest) = destdir {
        ensure!(
            !dest.as_os_str().is_empty(),
            "--destdir must name an offline directory"
        );
        if installing {
            mkdirs(&dest)?;
        }
        let root = dest.canonicalize()?;
        ensure!(
            root != Path::new("/"),
            "--destdir cannot be /; omit it for a live installation"
        );
        root
    } else {
        PathBuf::from("/")
    };
    let bundle = root.join(BUNDLE);
    let unit_dir = root.join(UNIT_DIR);
    let link = unit_dir.join(UNIT);
    safe_path(&bundle, live)?;
    safe_path(&unit_dir, live)?;
    if live {
        let fragment = systemctl(&["show", "-p", "FragmentPath", "--value", UNIT])?;
        if !fragment.is_empty() && fs::canonicalize(&fragment)? != bundle.join(UNIT) {
            bail!("existing unit {fragment} is not managed by pVisor");
        }
    }
    if installing {
        ensure!(
            !live
                || (Path::new(SCX_STATE).is_file()
                    && Path::new("/sys/kernel/btf/vmlinux").is_file()),
            "boot a kernel with sched_ext and kernel BTF support first"
        );
        install(&bundle, &link, live)?;
    } else {
        check_layout(&bundle, &link, live)?;
        if live {
            ensure!(
                matches!(
                    systemctl(&["show", "-p", "ActiveState", "--value", UNIT])?.as_str(),
                    "inactive" | "failed"
                ) && matches!(
                    systemctl(&["show", "-p", "UnitFileState", "--value", UNIT])?.as_str(),
                    "disabled" | "linked"
                ),
                "run `systemctl disable --now {UNIT}` before uninstalling"
            );
        }
        fs::remove_file(link)?;
        for &(name, _, _) in FILES {
            fs::remove_file(bundle.join(name))?;
        }
        fs::remove_dir(&bundle)?;
    }
    if live {
        systemctl(&["daemon-reload"])?;
    }
    if installing {
        println!("install complete: {}", bundle.display());
        if live {
            println!("Start explicitly: systemctl start {UNIT}");
        }
    } else {
        println!("uninstall complete: {}", bundle.display());
    }
    Ok(())
}
