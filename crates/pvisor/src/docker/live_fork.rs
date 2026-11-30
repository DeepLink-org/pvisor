//! Same-host fork of a quiescent OCI container, using a sealed shared RAM file.
use super::*;
use crate::environment_snapshot::{TreeInventory, copy_live_tree};
use crate::image::cache::RetainedImage;
use pvisor_journal::api::{DurableFiles, Persistence};
use pvisor_vm::api::{
    MachineRestore, MachineSnapshot, RamRestoreExtent, SnapshotCapture, SnapshotControl,
    SnapshotState, VmmHandle,
};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixListener;
use std::sync::Arc;

const RAM_FD: &str = "PVISOR_INTERNAL_COW_RAM_FD";
const SEALS: i32 = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;

fn check_disjoint_cgroup(group: &Path, previous: &[PathBuf]) -> anyhow::Result<()> {
    ensure!(
        previous
            .iter()
            .all(|other| !group.starts_with(other) && !other.starts_with(group)),
        "overlapping child cgroups"
    );
    Ok(())
}

pub(super) fn validate(config: &Create) -> anyhow::Result<()> {
    ensure!(
        config.branchable
            && !config.network
            && config.ports.is_empty()
            && config.mounts.is_empty()
            && config.peers.is_none()
            && !config.interactive
            && config.tty.is_none()
            && config.healthcheck.is_none()
            && !config.auto_remove
            && config.restart == RestartPolicy::No
            && config.memory_pool.is_none()
            && config.shared_kernel_base.is_none(),
        "live fork requires an isolated detached VM without mounts, networking, restart policy, health checks or memory pool"
    );
    Ok(())
}

pub(super) fn memory_file() -> io::Result<File> {
    let fd = unsafe {
        libc::memfd_create(
            c"pvisor-live-fork".as_ptr(),
            libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn pass_ram(command: &mut Command, ram: Option<&File>) {
    command.env_remove(RAM_FD);
    if let Some(ram) = ram {
        let fd = ram.as_raw_fd();
        command.env(RAM_FD, fd.to_string());
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

pub(super) fn inherited_ram(directory: &Path) -> anyhow::Result<Option<File>> {
    if !directory.join("fork.json").try_exists()? {
        return Ok(None);
    }
    let fd = std::env::var(RAM_FD)
        .context("live fork RAM handle missing")?
        .parse::<i32>()?;
    ensure!(fd > 2, "invalid inherited RAM descriptor");
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    ensure!(
        seals >= 0 && seals & SEALS == SEALS,
        "live fork RAM must be sealed"
    );
    let file = File::open(format!("/proc/self/fd/{fd}"))?;
    ensure!(
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "could not isolate RAM descriptor"
    );
    Ok(Some(file))
}

#[derive(Serialize, Deserialize)]
pub(super) struct ForkState {
    machine: MachineSnapshot,
    frozen_root: PathBuf,
    extents: Vec<RamRestoreExtent>,
    image: ForkLower,
    ram_identity: (u64, u64),
    source_control: PathBuf,
    upper: TreeInventory,
    work: TreeInventory,
}

pub(super) fn load(directory: &Path) -> anyhow::Result<Option<ForkState>> {
    match File::open(directory.join("fork.json")) {
        Ok(file) => Ok(Some(serde_json::from_reader(io::BufReader::new(file))?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ForkLower {
    Published(RetainedImage),
    Extracted { root: PathBuf },
}
impl ForkLower {
    fn root(&self) -> &Path {
        match self {
            Self::Published(image) => image.root(),
            Self::Extracted { root } => root,
        }
    }
}
impl ForkState {
    pub(super) fn open_image(&self, store: &Store, image: &Image) -> anyhow::Result<ImageRoot> {
        match &self.image {
            ForkLower::Published(image) => {
                let owner = image.open()?;
                Ok(ImageRoot {
                    root: owner.root().to_owned(),
                    _owner: Some(owner),
                    _import_lease: None,
                    native_lower_immutable: false,
                })
            }
            ForkLower::Extracted { root } => {
                let opened = super::early_image::open(store, image)?;
                ensure!(opened.rootfs() == root, "fork image root changed");
                Ok(opened)
            }
        }
    }
    pub(super) fn restore(mut self, dir: &Path, control: &Path) -> anyhow::Result<MachineRestore> {
        let ram = inherited_ram(dir)?.context("missing fork RAM")?;
        let stat = ram.metadata()?;
        ensure!(
            self.ram_identity == (stat.dev(), stat.ino()),
            "foreign RAM handle"
        );
        rebind(&mut self.machine, &self.frozen_root, dir, &self.image)?;
        self.machine
            .rebind_vsock_listener(control::CONTROL_PORT, &self.source_control, control)?;
        Ok(MachineRestore {
            state: self.machine,
            ram_file: Arc::new(ram),
            ram_extents: self.extents,
        })
    }
}

pub(super) struct RunningRecord(std::thread::JoinHandle<anyhow::Result<tempfile::NamedTempFile>>);

impl RunningRecord {
    pub(super) fn prepare(store: &Store, instance: &Instance) -> anyhow::Result<Self> {
        let dir = store.directory(&instance.id);
        let mut copy = instance.clone();
        copy.state = "running".into();
        let session = store.session_record(&copy)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        let worker = std::thread::Builder::new()
            .name("fork-running-record".into())
            .spawn(move || {
                temp.write_all(&session.record_bytes()?)?;
                temp.as_file().sync_all()?;
                Ok(temp)
            })?;
        Ok(Self(worker))
    }
    pub(super) fn publish(self, store: &Store, dir: &Path) -> anyhow::Result<()> {
        let temp = self
            .0
            .join()
            .map_err(|_| anyhow::anyhow!("Session record preparation panicked"))??;
        let guard = store.lock()?;
        temp.persist(dir.join(crate::runtime::session_execution::STATE))?;
        drop(guard);
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

pub(super) struct Source {
    listener: UnixListener,
    store_root: PathBuf,
    dir: PathBuf,
    control: PathBuf,
    retained: ForkLower,
    image: Option<ImageRoot>,
}
impl Source {
    pub(super) fn new<B>(
        store: &Store,
        instance: &Instance<B>,
        image: &mut ImageRoot,
    ) -> anyhow::Result<Self> {
        let control = socket(instance)?;
        let listener = UnixListener::bind(control.with_extension("fork"))?;
        let retained = match image._owner.as_mut() {
            Some(owner) => ForkLower::Published(owner.retain_for_branch()?),
            None if image._import_lease.is_some() => ForkLower::Extracted {
                root: image.root.clone(),
            },
            None => bail!("missing OCI image owner"),
        };
        let dir = store.directory(&instance.id);
        register_image(&dir, &retained)?;
        Ok(Self {
            listener,
            store_root: store.root.clone(),
            dir,
            control,
            retained,
            image: None,
        })
    }
    pub(super) fn keep_image(&mut self, image: ImageRoot) {
        self.image = Some(image);
    }
    pub(super) fn serve(self, handle: VmmHandle) -> io::Result<()> {
        std::thread::Builder::new()
            .name("oci-live-fork".into())
            .spawn(move || {
                let _backend = self.image;
                for stream in self.listener.incoming() {
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    if crate::host_transport::authorize_host_peer_sync(&stream).is_err() {
                        continue;
                    }
                    let outcome = (|| -> anyhow::Result<File> {
                        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                        let mut id = [0; 32];
                        stream.read_exact(&mut id)?;
                        ensure!(id.iter().all(u8::is_ascii_hexdigit), "invalid fork request");
                        let stage = self
                            .store_root
                            .join(format!("fork-{}", std::str::from_utf8(&id)?));
                        ensure!(
                            stage.canonicalize()? == stage && stage.is_dir(),
                            "invalid staging directory"
                        );
                        crate::util::startup_mark("oci-fork.source.capture.begin");
                        let ram = memory_file()?;
                        let (machine, extents, upper, work) = handle
                            .with_snapshot_quiesced(Duration::from_secs(30), |frozen| {
                                let op = (|| -> anyhow::Result<_> {
                                    let (mut state, extents) = frozen
                                        .capture_branch_state(&ram)
                                        .map_err(anyhow::Error::msg)?;
                                    crate::util::startup_mark("oci-fork.source.ram.captured");
                                    let upper = copy_live_tree(
                                        &self.dir.join("upper"),
                                        &stage.join("upper"),
                                    )?;
                                    let work = copy_live_tree(
                                        &self.dir.join("work"),
                                        &stage.join("work"),
                                    )?;
                                    rebind(&mut state, &self.dir, &stage, &self.retained)?;
                                    Ok((state, extents.unwrap_or_default(), upper, work))
                                })();
                                op.map_err(|e| format!("{e:#}"))
                            })
                            .map_err(anyhow::Error::msg)?;
                        crate::util::startup_mark("oci-fork.source.thawed");
                        ensure!(
                            unsafe { libc::fcntl(ram.as_raw_fd(), libc::F_ADD_SEALS, SEALS) } == 0,
                            "seal captured RAM: {}",
                            io::Error::last_os_error()
                        );
                        let m = ram.metadata()?;
                        let saved = ForkState {
                            machine,
                            frozen_root: stage.clone(),
                            extents,
                            image: self.retained.clone(),
                            ram_identity: (m.dev(), m.ino()),
                            source_control: self.control.clone(),
                            upper,
                            work,
                        };
                        let mut writer =
                            io::BufWriter::new(File::create_new(stage.join("fork.json"))?);
                        serde_json::to_writer(&mut writer, &saved)?;
                        writer.flush()?;
                        Ok(ram)
                    })();
                    match outcome {
                        Ok(file) => {
                            if stream.write_all(&[1]).is_ok() {
                                let _ = crate::ram_backing::ipc::send_mapping_fd(
                                    &stream,
                                    file.as_raw_fd(),
                                );
                            }
                        }
                        Err(e) => {
                            let _ = stream.write_all(&[0]);
                            let _ = write!(stream, "{e:#}");
                        }
                    }
                }
            })?;
        Ok(())
    }
}

fn rebind(
    state: &mut MachineSnapshot,
    old: &Path,
    new: &Path,
    image: &ForkLower,
) -> anyhow::Result<()> {
    let copies = ["upper", "work"].map(|part| (old.join(part), new.join(part)));
    ensure!(
        state.rebind_filesystem_stage("/dev/root", &copies, &[image.root().to_owned()])? == 1,
        "expected one OCI root"
    );
    Ok(())
}

fn register_image(dir: &Path, image: &ForkLower) -> anyhow::Result<()> {
    let ForkLower::Published(image) = image else {
        // Extracted images are pinned by the Session's own immutable image binding.
        return Ok(());
    };
    let lease = dir.join("fork-images");
    private_directory(&lease)?;
    let file = File::create_new(lease.join(uuid()))?;
    serde_json::to_writer(file, image)?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(super) struct ProjectionRemoval {
    owner: PathBuf,
    device: u64,
    inode: u64,
}

fn read_image_refs(dir: &Path) -> anyhow::Result<Vec<RetainedImage>> {
    let refs = dir.join("fork-images");
    if !refs.try_exists()? {
        return Ok(Vec::new());
    }
    fs::read_dir(refs)?
        .map(|entry| Ok(serde_json::from_reader(File::open(entry?.path())?)?))
        .collect()
}

fn referenced_image_roots(
    store: &Store,
    exclude: Option<&Path>,
) -> anyhow::Result<std::collections::BTreeSet<PathBuf>> {
    let mut roots = std::collections::BTreeSet::new();
    for entry in fs::read_dir(store.root.join("instances"))? {
        let directory = entry?.path();
        if exclude != Some(directory.as_path()) {
            for image in read_image_refs(&directory)? {
                roots.insert(image.root().to_path_buf());
            }
        }
    }
    Ok(roots)
}

fn projection_owner_pool<'a>(store: &Store, owner: &'a Path) -> anyhow::Result<&'a Path> {
    let pool = owner.parent().context("missing projection pool")?;
    ensure!(
        pool == store.images.projections() || pool == store.root.join("images/projections"),
        "projection outside container image store"
    );
    ensure!(
        crate::image::cache::direct_image_owner(&owner.join("lower")) == Some(owner),
        "invalid retained projection"
    );
    Ok(pool)
}

// Record the verified owner identity while holding the catalog lock. Retry may
// no longer find the descriptor if an earlier removal deleted it.
pub(super) fn unreferenced_projection_removals(
    store: &Store,
    directory: &Path,
) -> anyhow::Result<Vec<ProjectionRemoval>> {
    let candidates = read_image_refs(directory)?;
    let mut owners = std::collections::BTreeSet::new();
    if !candidates.is_empty() {
        let referenced = referenced_image_roots(store, Some(directory))?;
        for image in candidates {
            if referenced.contains(image.root()) {
                continue;
            }
            image.verify()?;
            let owner = crate::image::cache::direct_image_owner(image.root())
                .context("invalid retained projection")?;
            projection_owner_pool(store, owner)?;
            owners.insert(owner.to_path_buf());
        }
    }

    owners
        .into_iter()
        .map(|owner| {
            let metadata = owner.symlink_metadata()?;
            Ok(ProjectionRemoval {
                owner,
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        })
        .collect()
}

pub(super) fn reap_projections(store: &Store, plan: Vec<ProjectionRemoval>) -> anyhow::Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let referenced = referenced_image_roots(store, None)?;
    for entry in plan {
        let pool = projection_owner_pool(store, &entry.owner)?;
        if referenced.contains(&entry.owner.join("lower")) {
            continue;
        }
        let metadata = match entry.owner.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if pool.try_exists()? {
                    Persistence::sync_directory(pool)?;
                }
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && (metadata.dev(), metadata.ino()) == (entry.device, entry.inode)
                && entry.owner.canonicalize()? == entry.owner,
            "retained projection owner changed during removal"
        );
        fs::remove_dir_all(&entry.owner)
            .with_context(|| format!("remove projection {}", entry.owner.display()))?;
        Persistence::sync_directory(pool)?;
    }
    Ok(())
}

struct NewDirectory(Option<PathBuf>);
impl NewDirectory {
    fn create(path: PathBuf) -> io::Result<Self> {
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(Some(path)))
    }
    fn path(&self) -> &Path {
        self.0.as_deref().expect("owned directory")
    }
    fn keep(mut self) {
        self.0.take();
    }
}
impl Drop for NewDirectory {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Serve control on the child generation's host-only socket.
pub(super) fn serve_memory(listener: UnixListener, handle: VmmHandle) -> io::Result<()> {
    use pvisor_vm::api::VmControl;
    std::thread::Builder::new()
        .name("fork-memory".into())
        .spawn(move || {
            let mut offloaded = false;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                if crate::host_transport::authorize_host_peer_sync(&stream).is_err()
                    || stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .is_err()
                    || stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .is_err()
                {
                    continue;
                }
                let mut op = [0];
                if stream.read_exact(&mut op).is_err() {
                    continue;
                }
                let result = match op[0] {
                    b'O' if !offloaded => handle.offload_ram().map(|_| {
                        offloaded = true;
                    }),
                    b'R' if offloaded => handle.resume().map(|_| {
                        offloaded = false;
                    }),
                    b'O' if offloaded => Ok(()),
                    b'R' if !offloaded => Ok(()),
                    _ => Err("invalid branch memory request".into()),
                };
                let failed_transition = result.is_err() && matches!(op[0], b'O' | b'R');
                let _ = serde_json::to_writer(&mut stream, &result);
                if failed_transition {
                    // A partial writeback/remap must never be followed by a resume.
                    std::process::exit(1);
                }
            }
        })?;
    Ok(())
}

impl Store {
    /// Reclaim a running fork child's RAM or resume it from its private delta.
    pub fn set_branch_offloaded(&self, selector: &str, offload: bool) -> anyhow::Result<()> {
        let child = self.resolve(selector)?;
        ensure!(
            self.directory(&child.id).join("offload-enabled").is_file() && self.active(&child)?,
            "expected an active fork child created with --offload"
        );
        let mut stream = UnixStream::connect(socket(&child)?.with_extension("ram"))?;
        stream.write_all(if offload { b"O" } else { b"R" })?;
        let response: Result<(), String> = serde_json::from_reader(stream)?;
        response.map_err(anyhow::Error::msg)
    }

    /// Fork a quiescent branchable Linux OCI VM and wait for every child to answer Ping.
    /// Children retain private CPU/device state and disk writes, and map one sealed
    /// RAM object privately. This live generation cannot be restarted after it exits.
    pub fn fork_running(&self, selector: &str, names: &[String]) -> anyhow::Result<Vec<Instance>> {
        self.fork_running_with_offload(selector, names, false)
    }

    /// Fork children with optional host-controlled private delta offload.
    pub fn fork_running_with_offload(
        &self,
        selector: &str,
        names: &[String],
        offload: bool,
    ) -> anyhow::Result<Vec<Instance>> {
        self.fork_configured(selector, names, offload, &[], None)
    }

    /// Fork into distinct empty cgroup v2 subtrees reserved by the replay owner.
    /// The owner must bind each child's generation before issuing guest work.
    pub fn fork_running_with_pressure(
        &self,
        selector: &str,
        names: &[String],
        groups: &[PathBuf],
        pool: Option<&Path>,
    ) -> anyhow::Result<Vec<Instance>> {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            !groups.is_empty() && names.len() == groups.len(),
            "supply one pressure cgroup per child"
        );
        let mut placements = Vec::with_capacity(groups.len());
        let mut seen = std::collections::BTreeSet::new();
        let mut paths = Vec::with_capacity(groups.len());
        for group in groups {
            let group = group.canonicalize()?;
            ensure!(
                group.starts_with("/sys/fs/cgroup") && group != Path::new("/sys/fs/cgroup"),
                "expected a delegated cgroup v2 subtree"
            );
            check_disjoint_cgroup(&group, &paths)?;
            let procs = fs::OpenOptions::new()
                .write(true)
                .open(group.join("cgroup.procs"))?;
            let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(procs.as_raw_fd(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            ensure!(
                i128::from(unsafe { info.assume_init() }.f_type)
                    == i128::from(libc::CGROUP2_SUPER_MAGIC),
                "expected cgroup v2"
            );
            let meta = procs.metadata()?;
            ensure!(
                seen.insert((meta.dev(), meta.ino())),
                "duplicate child cgroup"
            );
            ensure!(
                fs::read_to_string(group.join("cgroup.events"))?
                    .lines()
                    .any(|line| line == "populated 0"),
                "child cgroup is populated"
            );
            paths.push(group);
            placements.push(procs);
        }
        let pool = pool.map(fs::canonicalize).transpose()?;
        self.fork_configured(selector, names, false, &placements, pool.as_deref())
    }

    fn fork_configured(
        &self,
        selector: &str,
        names: &[String],
        offload: bool,
        placements: &[File],
        pool: Option<&Path>,
    ) -> anyhow::Result<Vec<Instance>> {
        ensure!(
            !names.is_empty()
                && names.iter().all(|n| valid_name(n))
                && names
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == names.len(),
            "invalid or duplicate child names"
        );
        let deadline = StartupDeadline::from_env()?;
        let source = self.resolve(selector)?;
        validate(&source.config)?;
        ensure!(
            source.state == "running" && self.active(&source)?,
            "source must be running"
        );
        let id = uuid();
        let stage = self.root.join(format!("fork-{id}"));
        let stage = NewDirectory::create(stage)?;
        ensure!(
            !self.directory(&source.id).join("fork.json").try_exists()?,
            "nested OCI fork is unsupported"
        );
        let mut stream = UnixStream::connect(socket(&source)?.with_extension("fork"))?;
        stream.set_read_timeout(Some(deadline.limit(Duration::from_secs(120))?))?;
        stream.write_all(id.as_bytes())?;
        let mut ok = [0];
        stream.read_exact(&mut ok)?;
        stream.set_read_timeout(Some(deadline.limit(Duration::from_secs(120))?))?;
        if ok != [1] {
            let mut error = String::new();
            stream.take(8192).read_to_string(&mut error)?;
            bail!("source capture failed: {error}");
        }
        crate::util::startup_mark("oci-fork.client.capture.received");
        let ram = File::from(crate::ram_backing::ipc::receive_fork_fd(&mut stream)?);
        let saved = load(stage.path())?.context("missing captured machine")?;
        let mut children = Vec::new();
        let mut staged = Vec::new();
        for name in names {
            deadline.check()?;
            let mut child = source.clone();
            child.id = format!("{}{}", uuid(), uuid());
            child.name = name.clone();
            child.config.name = Some(name.clone());
            child.generation = uuid();
            child.owner_epoch = child.generation.clone();
            child.state = "starting".into();
            child.exit_code = None;
            child.created_ms = crate::unix_now_ms();
            child.started_ms = crate::unix_now_ms();
            child.restart_count = 0;
            let dir = self.directory(&child.id);
            let guard = NewDirectory::create(dir.clone())?;
            for (part, inventory) in [("upper", &saved.upper), ("work", &saved.work)] {
                ensure!(
                    &copy_live_tree(&stage.path().join(part), &dir.join(part))? == inventory,
                    "fork filesystem changed"
                );
            }
            fs::hard_link(stage.path().join("fork.json"), dir.join("fork.json"))?;
            if !placements.is_empty() {
                fs::write(dir.join("pressure-managed"), serde_json::to_vec(&pool)?)?;
            } else if offload {
                File::create_new(dir.join("offload-enabled"))?;
            }
            register_image(&dir, &saved.image)?;
            staged.push(guard);
            children.push(child);
        }
        crate::util::startup_mark("oci-fork.client.children.prepared");
        let leases = children
            .iter()
            .map(|child| acquire_lease(&self.directory(&child.id).join("owner.lock")))
            .collect::<anyhow::Result<Vec<_>>>()?;
        {
            let _guard = self.lock_for_start(deadline)?;
            let current = self.resolve(&source.id)?;
            ensure!(
                current.generation == source.generation && current.state == "running",
                "source generation changed"
            );
            let existing = self.all()?;
            ensure!(
                names
                    .iter()
                    .all(|name| !existing.iter().any(|i| &i.name == name)),
                "child name already in use"
            );
            deadline.check()?;
            std::thread::scope(|scope| {
                let writes: Vec<_> = children
                    .iter()
                    .map(|c| scope.spawn(|| self.save(c)))
                    .collect();
                for w in writes {
                    w.join()
                        .map_err(|_| anyhow::anyhow!("Session publication panicked"))??;
                }
                Ok::<_, anyhow::Error>(())
            })?;
            for guard in staged {
                guard.keep();
            }
        }
        crate::util::startup_mark("oci-fork.client.children.registered");
        let result = std::thread::scope(|s| {
            let workers: Vec<_> = children
                .iter()
                .zip(leases)
                .enumerate()
                .map(|(index, (c, lease))| {
                    let placement = placements.get(index);
                    let ram = &ram;
                    s.spawn(move || {
                        let spawn = deadline
                            .check()
                            .and_then(|()| self.spawn_owner(c, lease, Some(ram), placement));
                        if let Err(error) = spawn {
                            let _guard = self.lock()?;
                            finish_instance(self, &mut c.clone(), 125, Some(format!("{error:#}")))?;
                            return Err(error);
                        }
                        let child = self.wait_for_start(c.clone(), deadline)?;
                        ensure!(
                            child.state == "running",
                            "fork child exited before readiness"
                        );
                        Ok(child)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .map_err(|_| anyhow::anyhow!("child startup panicked"))?
                })
                .collect::<anyhow::Result<Vec<_>>>()
        });
        crate::util::startup_mark("oci-fork.client.children.started");
        if result.is_err() {
            for c in &children {
                let _ = self.stop(&c.id, Duration::from_secs(2), None);
                let _ = self.remove(&c.id, false);
            }
        }
        result
    }
}
use std::os::unix::fs::DirBuilderExt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_removal_survives_reopen_and_rejects_a_replaced_owner() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("catalog");
        let store = Store::open(root.clone()).unwrap();
        let pool = store.images.projections();
        let owner = pool.join(".pvisor-direct-image-fixture");
        private_directory(&owner).unwrap();
        let metadata = owner.symlink_metadata().unwrap();
        let id = "a".repeat(64);
        let retired = store.retired_directory(&id);
        private_directory(&retired).unwrap();
        let plan = RetiredImages {
            collect_cold_imports: false,
            projections: vec![ProjectionRemoval {
                owner: owner.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
            }],
        };
        fs::write(
            retired.join(RETIRED_IMAGES),
            serde_json::to_vec(&plan).unwrap(),
        )
        .unwrap();
        drop(store);

        let original = pool.join("original");
        fs::rename(&owner, &original).unwrap();
        private_directory(&owner).unwrap();
        fs::write(owner.join("keep"), b"replacement").unwrap();
        let store = Store::open(root).unwrap();
        let error = store.remove_retired(&id).unwrap_err();
        assert!(format!("{error:#}").contains("retained projection owner changed"));
        assert!(retired.is_dir());
        assert_eq!(fs::read(owner.join("keep")).unwrap(), b"replacement");

        let replacement = pool.join("replacement");
        fs::rename(&owner, &replacement).unwrap();
        fs::rename(&original, &owner).unwrap();
        store.remove_retired(&id).unwrap();
        store.remove_retired(&id).unwrap();
        assert!(!retired.exists() && !owner.exists());
        assert_eq!(fs::read(replacement.join("keep")).unwrap(), b"replacement");
    }

    #[test]
    fn pressure_children_require_disjoint_cgroups_in_either_order() {
        let previous = [PathBuf::from("/group/vm")];
        for path in ["/group/vm", "/group", "/group/vm/nested"] {
            assert!(check_disjoint_cgroup(Path::new(path), &previous).is_err());
        }
        assert!(check_disjoint_cgroup(Path::new("/group/vm2"), &previous).is_ok());
    }

    #[test]
    fn live_fork_mapping_is_read_only_and_independent_of_the_source_handle() {
        use std::os::unix::fs::FileExt;
        let file = memory_file().unwrap();
        file.write_all_at(b"fork", 0).unwrap();
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, SEALS) },
            0
        );
        let (tx, mut rx) = UnixStream::pair().unwrap();
        crate::ram_backing::ipc::send_mapping_fd(&tx, file.as_raw_fd()).unwrap();
        drop(file);
        let received = File::from(crate::ram_backing::ipc::receive_fork_fd(&mut rx).unwrap());
        assert!(received.write_all_at(b"x", 0).is_err());
        let mut bytes = [0; 4];
        received.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"fork");
    }
}
