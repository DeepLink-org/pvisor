//! Direct lazy lower attachment for virtio-fs: metadata projections, no FUSE mount.
use super::{
    CacheClient,
    backend::{ContentReader, Node, RemoteFs},
    client::ClientBinding,
};
use crate::env::{
    self,
    cache::{
        DIRECT_LAZY_COPY_ENV, REUSE_LAZY_NODES_ENV, STREAM_LAZY_READS_ENV, experiment_setting,
    },
};
use anyhow::{Context, ensure};
use fs2::FileExt;
use pvisor_journal::api::{DurableFiles, Persistence};
use pvisor_overlay_core::{
    backend::{BackendAttachment, FileAttr, FileType, ReadOnlyBackend},
    sys,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt as UnixFileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const DESCRIPTOR: &str = "backend.json";
const PREFIX: &str = ".pvisor-direct-image-";

pub(crate) fn private_owner(root: &Path) -> Option<&Path> {
    root.parent().filter(|parent| {
        root.file_name() == Some(OsStr::new("lower"))
            && parent
                .file_name()
                .is_some_and(|name| name.as_bytes().starts_with(PREFIX.as_bytes()))
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u32,
    client: ClientBinding,
    handle: String,
    cache: PathBuf,
    metadata_cache: Option<PathBuf>,
    #[serde(default)]
    metadata_pages: bool,
}

struct Projection {
    root: PathBuf,
    objects: PathBuf,
    source: Mutex<RemoteFs>,
    reader: Arc<ContentReader>,
    projected: Mutex<HashSet<PathBuf>>,
    complete: Mutex<HashSet<u64>>,
    reuse_resolved_nodes: bool,
    stream_reads: bool,
    direct_copy: bool,
    snapshot_owner: Arc<Mutex<Option<RetainedImage>>>,
}

fn io_error(error: anyhow::Error) -> io::Error {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        if let Some(errno) = error.raw_os_error() {
            return io::Error::from_raw_os_error(errno);
        }
        return io::Error::new(error.kind(), error.to_string());
    }
    io::Error::other(error.to_string())
}

impl Projection {
    fn source(&self) -> io::Result<std::sync::MutexGuard<'_, RemoteFs>> {
        self.source
            .lock()
            .map_err(|_| io::Error::other("image metadata lock poisoned"))
    }
    fn node(&self, relative: &Path) -> io::Result<Node> {
        pvisor_overlay_core::OverlayCore::validate_rel(relative)?;
        // `projected` is populated only after a successful full no-symlink
        // walk and native publication. Never reuse speculative/listed paths or
        // negative results as traversal/permission proof.
        let already_validated =
            self.reuse_resolved_nodes && self.projected.lock().unwrap().contains(relative);
        if already_validated && let Some(node) = self.source()?.cached_node(relative) {
            return Ok(node.clone());
        }
        // Resolve through parent names so a remote symlink is never an ancestor.
        let mut source = self.source()?;
        let mut node = source.node(1).map_err(io_error)?.clone();
        for component in relative.components() {
            node = source
                .child(node.attr.ino, component.as_os_str())
                .map_err(io_error)?;
        }
        Ok(node)
    }
    fn projection_lock(&self) -> io::Result<fs::File> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.objects.join("projection.lock"))?;
        lock.lock_exclusive()?;
        Ok(lock)
    }
    fn project(&self, relative: &Path) -> io::Result<Node> {
        let node = self.node(relative)?;
        if self.projected.lock().unwrap().contains(relative) {
            return Ok(node);
        }
        if let Some(parent) = relative.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.project(parent)?;
        }
        let lock = self.projection_lock()?;
        self.project_locked(relative, node, &lock)
    }
    fn project_locked(&self, relative: &Path, node: Node, _lock: &fs::File) -> io::Result<Node> {
        if self.projected.lock().unwrap().contains(relative) {
            return Ok(node);
        }
        let path = self.root.join(relative);
        let missing = match fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
        };
        if missing {
            match node.attr.kind {
                FileType::Directory => fs::create_dir(&path)?,
                FileType::RegularFile => {
                    let object = self.objects.join(node.object_id.to_string());
                    let file = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&object)?;
                    if !file.metadata()?.is_file() {
                        return Err(io::Error::from_raw_os_error(libc::EINVAL));
                    }
                    if file.metadata()?.len() != node.attr.size {
                        file.set_len(node.attr.size)?;
                    }
                    match fs::hard_link(&object, &path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                }
                FileType::Symlink => std::os::unix::fs::symlink(
                    OsStr::from_bytes(
                        node.target
                            .as_deref()
                            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?,
                    ),
                    &path,
                )?,
                FileType::NamedPipe => sys::mknod(&path, FileType::NamedPipe.mode() | 0o600, 0)?,
                FileType::Socket => {
                    drop(std::os::unix::net::UnixListener::bind(&path)?);
                }
                _ => return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
            }
        }
        // Projection permissions protect host cache files; guest Unix ownership
        // is supplied by the immutable metadata and the existing override contract.
        if node.attr.kind != FileType::Symlink {
            let permission = if node.attr.kind == FileType::Directory {
                0o700
            } else {
                0o600
            };
            if fs::symlink_metadata(&path)?.mode() & 0o7777 != permission {
                fs::set_permissions(&path, fs::Permissions::from_mode(permission))?;
            }
            let key = OsStr::new("user.containers.override_stat");
            if sys::get_xattr(&path, key).ok().as_deref() != Some(node.override_stat.as_slice()) {
                sys::set_xattr(&path, key, &node.override_stat, 0)?;
            }
        }
        #[cfg(target_os = "macos")]
        if node.attr.kind == FileType::Symlink {
            // macOS supports no-follow symlink xattrs; passthrough and owned
            // copies use this same contract for Linux guest ownership.
            let key = OsStr::new("user.containers.override_stat");
            if sys::get_xattr(&path, key).ok().as_deref() != Some(node.override_stat.as_slice()) {
                sys::set_xattr(&path, key, &node.override_stat, 0)?;
            }
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.modified()? != node.attr.mtime {
            sys::set_times(
                &path,
                Some(node.attr.atime),
                Some(node.attr.mtime),
                node.attr.kind == FileType::Symlink,
            )?;
        }
        self.projected.lock().unwrap().insert(relative.to_owned());
        Ok(node)
    }
    fn read_node(&self, node: &Node, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        self.reader.read(node, offset, size).map_err(io_error)
    }
    fn restore_directory_time(&self, relative: &Path, node: &Node) -> io::Result<()> {
        let path = self.root.join(relative);
        if fs::symlink_metadata(&path)?.modified()? != node.attr.mtime {
            sys::set_times(&path, Some(node.attr.atime), Some(node.attr.mtime), false)?;
        }
        Ok(())
    }
}

impl ReadOnlyBackend for Projection {
    fn prepare_metadata(&self, relative: &Path) -> io::Result<()> {
        self.project(relative).map(|_| ())
    }
    fn attributes(&self, relative: &Path) -> io::Result<FileAttr> {
        self.node(relative).map(|node| node.attr)
    }
    fn prepare_directory(&self, relative: &Path) -> io::Result<()> {
        let node = self.project(relative)?;
        let entries = self
            .source()?
            .entries(node.attr.ino)
            .map_err(io_error)?
            .clone();
        let mut children = Vec::with_capacity(entries.len());
        for (_, _, name) in entries {
            if name != "." && name != ".." {
                let child = relative.join(name);
                let child_node = self.node(&child)?;
                children.push((child, child_node));
            }
        }
        if !children.is_empty() {
            // One lock for the whole directory instead of one per child.
            let lock = self.projection_lock()?;
            for (child, child_node) in children {
                self.project_locked(&child, child_node, &lock)?;
            }
        }
        // Creating children must not change the immutable directory's guest mtime.
        self.restore_directory_time(relative, &node)?;
        Ok(())
    }
    fn read_at(&self, relative: &Path, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        let node = self.node(relative)?;
        self.read_node(&node, offset, size)
    }
    fn read_into(
        &self,
        relative: &Path,
        offset: u64,
        size: u32,
        sink: &mut dyn io::Write,
    ) -> io::Result<usize> {
        let node = self.node(relative)?;
        if self.stream_reads {
            self.reader
                .read_into(&node, offset, size, sink)
                .map_err(io_error)
        } else {
            let bytes = self.read_node(&node, offset, size)?;
            sink.write_all(&bytes)?;
            Ok(bytes.len())
        }
    }
    fn immutable_file_object(&self, relative: &Path) -> io::Result<Option<(u64, u64)>> {
        let node = self.node(relative)?;
        Ok((node.attr.kind == FileType::RegularFile).then_some((node.object_id, node.attr.size)))
    }
    fn materialize_file(&self, relative: &Path) -> io::Result<()> {
        let node = self.project(relative)?;
        if node.attr.kind != FileType::RegularFile {
            return Ok(());
        }
        if self.complete.lock().unwrap().contains(&node.object_id) {
            return Ok(());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(
                self.objects
                    .join(format!("{}.content.lock", node.object_id)),
            )?;
        lock.lock_exclusive()?;
        if self.complete.lock().unwrap().contains(&node.object_id) {
            return Ok(());
        }
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join(relative))?;
        let metadata = file.metadata()?;
        let receipt = [
            metadata.dev().to_le_bytes(),
            metadata.ino().to_le_bytes(),
            node.attr.size.to_le_bytes(),
        ]
        .concat();
        let marker = self.objects.join(format!("{}.complete", node.object_id));
        if metadata.len() == node.attr.size
            && fs::read(&marker).ok().as_deref() == Some(receipt.as_slice())
        {
            self.complete.lock().unwrap().insert(node.object_id);
            return Ok(());
        }
        let mut offset = 0;
        while offset < node.attr.size {
            let bytes = self.read_node(&node, offset, super::MAX_READ)?;
            if bytes.is_empty() {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            file.write_all_at(&bytes, offset)?;
            offset += bytes.len() as u64;
        }
        sys::set_times(
            &self.root.join(relative),
            Some(node.attr.atime),
            Some(node.attr.mtime),
            false,
        )?;
        // Publish only after the complete file is durable. A different VM
        // runner can reuse it without rewriting a checkpoint's backing inode.
        file.sync_all()?;
        Persistence::atomic_write(&marker, &receipt, 0o600).map_err(io::Error::other)?;
        self.complete.lock().unwrap().insert(node.object_id);
        Ok(())
    }
    fn supports_direct_copy(&self) -> bool {
        self.direct_copy
    }
    fn copy_file_direct(&self, relative: &Path, destination: &fs::File) -> io::Result<u64> {
        if !self.direct_copy {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let node = self.node(relative)?;
        if node.attr.kind != FileType::RegularFile {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut output = destination;
        let mut offset = 0;
        while offset < node.attr.size {
            let size = (node.attr.size - offset).min(u64::from(super::MAX_READ)) as u32;
            let copied = self
                .reader
                .read_into(&node, offset, size, &mut output)
                .map_err(io_error)?;
            if copied != size as usize {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            offset += copied as u64;
        }
        Ok(offset)
    }

    fn snapshot_binding(&self) -> io::Result<Option<String>> {
        let owner = self
            .snapshot_owner
            .lock()
            .map_err(|_| io::Error::other("snapshot owner lock poisoned"))?;
        let Some(owner) = owner.as_ref() else {
            return Ok(None);
        };
        owner.verify().map_err(io_error)?;
        serde_json::to_string(owner)
            .map(Some)
            .map_err(io::Error::other)
    }

    fn materialize_tree(&self, relative: &Path) -> io::Result<()> {
        let node = self.project(relative)?;
        if node.attr.kind == FileType::Directory {
            self.prepare_directory(relative)?;
            let entries = self
                .source()?
                .entries(node.attr.ino)
                .map_err(io_error)?
                .clone();
            for (_, _, name) in entries {
                if name != "." && name != ".." {
                    self.materialize_tree(&relative.join(name))?;
                }
            }
            self.restore_directory_time(relative, &node)?;
        } else {
            self.materialize_file(relative)?;
        }
        if relative.as_os_str().is_empty() {
            // Once every image name exists, aliases can use those native
            // links. Retire the private indexing links so an owned export
            // passes the ordinary no-external-hardlinks check unchanged.
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.objects.join("projection.lock"))?;
            lock.lock_exclusive()?;
            for entry in fs::read_dir(&self.objects)? {
                let entry = entry?;
                let name = entry.file_name();
                if !name.as_bytes().is_empty() && name.as_bytes().iter().all(u8::is_ascii_digit) {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(())
    }
}

pub struct DirectImage {
    attachment: BackendAttachment,
    snapshot_owner: Arc<Mutex<Option<RetainedImage>>>,
    _directory: Option<tempfile::TempDir>,
    _lease: Option<std::fs::File>,
    _network: Vec<super::network::NetworkAccess>,
}

/// Host-only reference to an immutable V2 image projection. Its logical contents
/// remain authenticated by the cache; retaining it does not materialize files.
/// The source and branches may populate placeholders, but never mutate image
/// contents. No automatic GC of this experimental retained projection exists.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetainedImage {
    root: PathBuf,
    descriptor_sha256: String,
    device: u64,
    inode: u64,
}

impl RetainedImage {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    // Authenticate the exact owner/descriptor before starting any backend or
    // reading guest files. Directory timestamps are deliberately not pinned:
    // legitimate lazy lookups populate the shared projection after capture.
    pub(crate) fn verify(&self) -> anyhow::Result<()> {
        ensure!(
            self.root.canonicalize()? == self.root,
            "retained image path changed"
        );
        let parent = private_owner(&self.root).context("invalid retained image owner")?;
        for path in [parent, self.root.as_path()] {
            let m = fs::symlink_metadata(path)?;
            ensure!(
                m.is_dir() && m.uid() == unsafe { libc::geteuid() },
                "unsafe retained image directory"
            );
        }
        let owner = fs::symlink_metadata(parent)?;
        ensure!(
            owner.mode() & 0o077 == 0,
            "unsafe retained image permissions"
        );
        let m = fs::symlink_metadata(&self.root)?;
        ensure!(
            (m.dev(), m.ino()) == (self.device, self.inode),
            "retained image inode changed"
        );
        let descriptor = parent.join(DESCRIPTOR);
        let m = fs::symlink_metadata(&descriptor)?;
        ensure!(
            m.is_file()
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o077 == 0
                && m.len() < 1024 * 1024,
            "unsafe retained image descriptor"
        );
        ensure!(
            crate::environment_snapshot::file_hash(&descriptor)? == self.descriptor_sha256,
            "retained image descriptor changed"
        );
        Ok(())
    }

    pub(crate) fn open(&self) -> anyhow::Result<DirectImage> {
        self.verify()?;
        let mut owners = attach_runner_lowers(std::iter::once(&self.root))?;
        ensure!(
            owners._attachments.len() == 1,
            "retained image backend missing"
        );
        let snapshot_owner = owners
            .snapshot_owners
            .pop()
            .context("snapshot owner missing")?;
        *snapshot_owner
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot owner lock poisoned"))? = Some(self.clone());
        Ok(DirectImage {
            snapshot_owner,
            attachment: owners._attachments.pop().unwrap(),
            _directory: None,
            _lease: None,
            _network: owners._network,
        })
    }
}

impl DirectImage {
    pub(super) fn new(source: RemoteFs, store: &Path) -> anyhow::Result<Self> {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir_in(store)?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
        let root = directory.path().join("lower");
        fs::create_dir(&root)?;
        // Held for this attachment's lifetime; projection pruning try-locks it.
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.path().join("lease"))?;
        lease.lock_exclusive()?;
        let binding = Binding {
            version: 1,
            client: source.client.binding(),
            handle: source.digest.clone(),
            cache: source.cache.clone(),
            metadata_cache: source.metadata_cache.clone(),
            metadata_pages: source.metadata_pages,
        };
        let descriptor = directory.path().join(DESCRIPTOR);
        Persistence::atomic_write(&descriptor, &serde_json::to_vec(&binding)?, 0o600)?;
        let (attachment, snapshot_owner) = attach(&root, source)?;
        Ok(Self {
            attachment,
            snapshot_owner,
            _directory: Some(directory),
            _lease: Some(lease),
            _network: Vec::new(),
        })
    }
    pub(crate) fn root(&self) -> &Path {
        self.attachment.root()
    }

    pub(crate) fn bind_runner_to_image(&mut self) -> anyhow::Result<()> {
        let parent = private_owner(self.root()).context("missing direct image owner")?;
        let descriptor = parent.join(DESCRIPTOR);
        let mut binding: Binding = serde_json::from_reader(fs::File::open(&descriptor)?)?;
        let (access, client) =
            super::network::NetworkAccess::start(parent, binding.client, &binding.handle)?;
        binding.client = client;
        Persistence::atomic_write(&descriptor, &serde_json::to_vec(&binding)?, 0o600)?;
        self._network.push(access);
        Ok(())
    }

    /// Transfer only directory lifetime to a branch baseline; keep this process's
    /// backend attachment until its VM exits. Ordinary images still auto-remove.
    /// Call only on an image opened against the pinned OCI digest/platform.
    pub(crate) fn retain_for_branch(&mut self) -> anyhow::Result<RetainedImage> {
        let root = self.root().canonicalize()?;
        let descriptor = private_owner(&root)
            .context("missing image owner")?
            .join(DESCRIPTOR);
        let binding: Binding = serde_json::from_reader(std::fs::File::open(&descriptor)?)?;
        ensure!(
            binding.version == 1 && super::portable::immutable_handle(&binding.handle),
            "branch retention requires an authenticated immutable image"
        );
        let m = fs::symlink_metadata(&root)?;
        let retained = RetainedImage {
            root,
            descriptor_sha256: crate::environment_snapshot::file_hash(&descriptor)?,
            device: m.dev(),
            inode: m.ino(),
        };
        retained.verify()?;
        if let Some(directory) = self._directory.take() {
            let _retained_directory = directory.keep();
        }
        *self
            .snapshot_owner
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot owner lock poisoned"))? = Some(retained.clone());
        Ok(retained)
    }
}

type SnapshotOwner = Arc<Mutex<Option<RetainedImage>>>;
fn attach(root: &Path, source: RemoteFs) -> anyhow::Result<(BackendAttachment, SnapshotOwner)> {
    let stable_namespace = super::portable::immutable_handle(&source.digest);
    let reuse_resolved_nodes = experiment_setting(
        REUSE_LAZY_NODES_ENV,
        env::os(REUSE_LAZY_NODES_ENV).as_deref(),
    )? && stable_namespace;
    let stream_reads = experiment_setting(
        STREAM_LAZY_READS_ENV,
        env::os(STREAM_LAZY_READS_ENV).as_deref(),
    )?;
    let direct_copy = experiment_setting(
        DIRECT_LAZY_COPY_ENV,
        env::os(DIRECT_LAZY_COPY_ENV).as_deref(),
    )? && stable_namespace;
    let objects = root
        .parent()
        .context("direct lower has no owner")?
        .join("objects");
    fs::create_dir_all(&objects)?;
    let snapshot_owner = Arc::new(Mutex::new(None));
    let projection = Arc::new(Projection {
        root: root.to_owned(),
        objects,
        reader: source.reader.clone(),
        source: Mutex::new(source),
        projected: Mutex::default(),
        complete: Mutex::default(),
        reuse_resolved_nodes,
        stream_reads,
        direct_copy,
        snapshot_owner: snapshot_owner.clone(),
    });
    projection.prepare_metadata(Path::new(""))?;
    let attachment = if stable_namespace {
        BackendAttachment::new_stable_namespace(root, projection)?
    } else {
        BackendAttachment::new(root, projection)?
    };
    Ok((attachment, snapshot_owner))
}

pub(crate) struct RunnerLowers {
    _attachments: Vec<BackendAttachment>,
    snapshot_owners: Vec<SnapshotOwner>,
    _network: Vec<super::network::NetworkAccess>,
    pub(crate) read_only: Vec<PathBuf>,
    pub(crate) read_write: Vec<PathBuf>,
}

/// Reopen explicit immutable sources in the self-exec VM runner before Landlock.
pub(crate) fn attach_runner_lowers<'a>(
    roots: impl Iterator<Item = &'a PathBuf>,
) -> anyhow::Result<RunnerLowers> {
    attach_lowers(roots, false)
}

pub(crate) fn attach_warm_lower(root: &PathBuf) -> anyhow::Result<RunnerLowers> {
    let owners = attach_lowers(std::iter::once(root), true)?;
    ensure!(
        owners._attachments.len() == 1,
        "warm root is not a pinned image projection"
    );
    Ok(owners)
}

fn attach_lowers<'a>(
    roots: impl Iterator<Item = &'a PathBuf>,
    brokered: bool,
) -> anyhow::Result<RunnerLowers> {
    let mut owners = RunnerLowers {
        _attachments: vec![],
        snapshot_owners: vec![],
        _network: vec![],
        read_only: vec![],
        read_write: vec![],
    };
    let mut seen = HashSet::new();
    for root in roots {
        let root = root.canonicalize()?;
        if !seen.insert(root.clone()) {
            continue;
        }
        let Some(parent) = private_owner(&root) else {
            continue;
        };
        let parent_metadata = fs::symlink_metadata(parent)?;
        ensure!(
            parent_metadata.is_dir()
                && parent_metadata.uid() == unsafe { libc::geteuid() }
                && parent_metadata.mode() & 0o077 == 0,
            "unsafe direct image owner"
        );
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(parent.join(DESCRIPTOR))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && metadata.len() < 1024 * 1024,
            "unsafe direct image descriptor"
        );
        let binding: Binding = serde_json::from_reader(file)?;
        ensure!(binding.version == 1, "unsupported direct image binding");
        let mut client_binding = binding.client;
        // Linux namespace setup must precede opening network I/O workers.
        let needs_read_bridge = client_binding.needs_read_bridge()?;
        if brokered {
            ensure!(
                !needs_read_bridge
                    && matches!(
                        client_binding.resolved_source()?,
                        super::config::ResolvedSource::Server(super::transport::Endpoint::Unix(_))
                    ),
                "warm root requires a private image broker"
            );
        } else if cfg!(target_os = "linux") && needs_read_bridge {
            let (access, local_binding) =
                super::network::NetworkAccess::start(parent, client_binding, &binding.handle)?;
            owners._network.push(access);
            client_binding = local_binding;
        }
        let client = CacheClient::from_binding(client_binding)?;
        if let Some(location) = client.local_directory() {
            owners.read_only.push(location.into());
        }
        owners.read_write.push(parent.to_owned());
        fs::create_dir_all(&binding.cache)?;
        owners.read_write.push(binding.cache.clone());
        if let Some(metadata) = &binding.metadata_cache {
            fs::create_dir_all(metadata)?;
            owners.read_write.push(metadata.clone());
        }
        if let Some(objects) = client.local_objects_directory() {
            fs::create_dir_all(&objects)?;
            owners.read_write.push(objects);
        }
        let source = RemoteFs::new(
            client,
            binding.handle,
            binding.cache,
            binding.metadata_cache,
            binding.metadata_pages,
        )?;
        let (attachment, snapshot_owner) = attach(&root, source)?;
        owners._attachments.push(attachment);
        owners.snapshot_owners.push(snapshot_owner);
    }
    Ok(owners)
}

#[cfg(test)]
mod tests;
