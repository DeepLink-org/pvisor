//! Portable copy-on-write overlay served directly over virtio-fs.
//!
//! `pvisor-overlay-core` owns union semantics. Platform passthrough adapters
//! provide Linux permission emulation and FUSE request I/O on each resolved layer.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use pvisor_overlay_core::{
    backend,
    service::{FilesystemService, OpenBacking, UpperNamespaceMutation},
};
use pvisor_overlay_core::{BackingIdentity, BackingResolution, OverlayCore};

use super::super::linux_errno::linux_error;
use super::bindings;
use super::filesystem::{
    Context, DirEntry, Entry, Extensions, FileSystem, FsOptions, GetxattrReply, ListxattrReply,
    LowerDataObject, OpenOptions, OpenReply, SetattrValid, ZeroCopyReader, ZeroCopyWriter,
};
use super::fuse;
use super::inode_alloc::InodeAllocator;
use super::passthrough::{self, PassthroughFs};
use super::write_buffer::{Target as BufferedWriteTarget, WriteBuffer, WriteBufferOptions};

const TTL: Duration = Duration::from_secs(1);
use crate::env::fs::{DEFAULT_DIRECTORY_CACHE_CAPACITY, MAX_DIRECTORY_CACHE_CAPACITY};
const MAX_DIRECTORY_NAMES_BYTES: usize = 4 << 20;
const RENAME_NOREPLACE: u32 = bindings::LINUX_RENAME_NOREPLACE as u32;
const RENAME_EXCHANGE: u32 = bindings::LINUX_RENAME_EXCHANGE as u32;
const RENAME_WHITEOUT: u32 = bindings::LINUX_RENAME_WHITEOUT as u32;

fn core_open_flags(flags: u32) -> i32 {
    // Linux O_APPEND equals native O_TRUNC on macOS.
    let mut native = (flags & 3) as i32;
    if flags & bindings::LINUX_O_APPEND as u32 != 0 {
        native |= libc::O_APPEND;
    }
    if flags & bindings::LINUX_O_TRUNC as u32 != 0 {
        native |= libc::O_TRUNC;
    }
    native
}

fn buffered_request_flags(flags: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        flags & (libc::O_DIRECT | libc::O_SYNC | libc::O_DSYNC | libc::O_APPEND) as u32 == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = flags;
        false
    }
}

/// Translate a guest overlayfs control xattr name (`trusted.overlay.*`,
/// `user.overlay.*`, `user.fuseoverlayfs.*`) onto its stored private name so a
/// guest kernel mounting overlayfs on the served view can persist its control
/// state without colliding with Core's own opaque-dir interpretation. Returns
/// `None` for every other name. The input comes from a FUSE `CStr`, and the
/// prefixes contain no NUL, so the stored name has no interior NUL.
fn stored_overlay_xattr(name: &CStr) -> Option<CString> {
    pvisor_overlay_core::stored_overlay_xattr_name(OsStr::from_bytes(name.to_bytes()))
        .map(|stored| CString::new(stored.as_bytes()).expect("stored xattr name has no NUL"))
}

/// Stack-owned evidence crossing only OPEN's native and response assembly.
/// It is never inserted into a handle, cache, or snapshot.
struct NativeOpenReply {
    reply: OpenReply,
    #[cfg(target_os = "linux")]
    data_identity: Option<Option<passthrough::LowerDataIdentity>>,
}

fn negative_entry_cache_local_roots(roots: &[PathBuf]) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        roots.iter().all(|root| {
            let Ok(file) = std::fs::File::open(root) else {
                return false;
            };
            let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
            // SAFETY: the opened directory is pinned and output is writable.
            if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
                return false;
            }
            // SAFETY: successful fstatfs initialized the output structure.
            let magic = unsafe { stat.assume_init() }.f_type as u64 & 0xffff_ffff;
            matches!(magic, 0xef53 | 0x5846_5342 | 0x9123_683e | 0x0102_1994)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = roots;
        false
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    serde(deny_unknown_fields)
)]
pub struct Config {
    pub lower_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lower_mutability: Vec<pvisor_overlay_core::LayerMutability>,
    #[serde(default)]
    pub apply_target: Option<String>,
    #[serde(default)]
    pub baseline_lower: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_content_index: Option<crate::api::BaselineContentIndex>,
    pub upper_dir: String,
    pub work_dir: Option<String>,
    pub preimage_dir: Option<String>,
    pub excluded_paths: Vec<String>,
    pub access_policy: pvisor_overlay_core::FileAccessPolicy,
    pub semantics: passthrough::PermissionSemantics,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    derive(serde::Serialize, serde::Deserialize)
)]
struct Layer(usize);

#[derive(Clone, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    serde(deny_unknown_fields)
)]
struct FileHandle {
    overlay_inode: u64,
    layer: Layer,
    inode: u64,
    handle: u64,
    #[serde(default)]
    relative_path: Vec<u8>,
}

/// The handle map and admission state jointly protect descriptor acquisition.
/// Namespace remains serialized, but a fence closes only affected handle IDs.
#[derive(Default)]
struct IoState {
    active: HashMap<u64, usize>,
    blocked: HashMap<u64, usize>,
    global: usize,
}

#[derive(Default)]
struct IoActivity {
    state: Mutex<IoState>,
    ready: Condvar,
}

struct IoFence {
    activity: Arc<IoActivity>,
    handles: Vec<u64>,
    global: bool,
}

impl IoActivity {
    fn fence(self: &Arc<Self>, handles: Vec<u64>, global: bool) -> IoFence {
        let fence = IoFence {
            activity: self.clone(),
            handles,
            global,
        };
        if !global && fence.handles.is_empty() {
            return fence;
        }
        let mut state = self.state.lock().unwrap();
        if global {
            state.global += 1;
        }
        for id in &fence.handles {
            *state.blocked.entry(*id).or_default() += 1;
        }
        fence
    }
}

impl IoFence {
    fn drain(&self) {
        if !self.global && self.handles.is_empty() {
            return;
        }
        let mut state = self.activity.state.lock().unwrap();
        while if self.global {
            !state.active.is_empty()
        } else {
            self.handles.iter().any(|id| state.active.contains_key(id))
        } {
            state = self.activity.ready.wait(state).unwrap();
        }
    }
}

impl Drop for IoFence {
    fn drop(&mut self) {
        if !self.global && self.handles.is_empty() {
            return;
        }
        let mut state = self.activity.state.lock().unwrap();
        if self.global {
            state.global -= 1;
        }
        for id in &self.handles {
            let count = state.blocked.get_mut(id).expect("missing I/O fence");
            *count -= 1;
            if *count == 0 {
                state.blocked.remove(id);
            }
        }
        self.activity.ready.notify_all();
    }
}

struct FileIoLease {
    id: u64,
    // Native descriptor ownership outlives removal from the backing map.
    native: passthrough::HandleLease,
    handle: Arc<FileHandle>,
    activity: Arc<IoActivity>,
}

impl Drop for FileIoLease {
    fn drop(&mut self) {
        let mut state = self.activity.state.lock().unwrap();
        let count = state
            .active
            .get_mut(&self.id)
            .expect("missing I/O admission");
        *count -= 1;
        if *count == 0 {
            state.active.remove(&self.id);
            // Only a global drain or a fence on this handle can be waiting
            // for its count to reach zero. Ordinary uncontended I/O neither
            // opens admission nor needs to wake unrelated fenced handles.
            if state.global != 0 || state.blocked.contains_key(&self.id) {
                self.activity.ready.notify_all();
            }
        }
    }
}

/// Owns native object admission and bytes without retaining a guest RAM lease.
struct BufferedWrite {
    lease: FileIoLease,
    fs: Arc<PassthroughFs>,
    kill_priv: bool,
    profile: pvisor_overlay_core::profile::Profile,
}

impl BufferedWriteTarget for BufferedWrite {
    fn merge_key(&self) -> (u64, bool) {
        (self.lease.id, self.kill_priv)
    }

    fn object_key(&self) -> u64 {
        // Each open owns a native lookup reference; hardlink/FD aliases share
        // the pinned upper inode. Old lower bindings have a different identity.
        self.lease.handle.inode
    }

    fn write(&self, chunks: &[&[u8]], offset: u64) -> io::Result<usize> {
        self.profile.add("host_writeback_backing_batches", 1);
        let result =
            self.fs
                .write_buffered_leased(&self.lease.native, chunks, offset, self.kill_priv);
        match &result {
            Ok(bytes) => {
                self.profile
                    .add("host_writeback_backing_bytes", *bytes as u64);
                if *bytes != chunks.iter().map(|chunk| chunk.len()).sum::<usize>() {
                    self.profile.add("host_writeback_backing_errors", 1);
                }
            }
            Err(_) => self.profile.add("host_writeback_backing_errors", 1),
        }
        result
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    serde(deny_unknown_fields)
)]
struct DirectoryItem {
    ino: u64,
    name: Vec<u8>,
    type_: u32,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    serde(tag = "kind", content = "state", deny_unknown_fields)
)]
enum Handle {
    // Immutable open metadata is shared by descriptor leases. Cloning a lease
    // must not allocate and copy the saved path for every WRITE/FLUSH/FSYNC.
    // Arc serializes transparently, preserving the persisted handle format.
    File(Arc<FileHandle>),
    Directory(Arc<Vec<DirectoryItem>>),
    // Keep the old Directory variant for snapshots with materialized entries.
    // New handles defer metadata/inode work until the caller consumes a page.
    DirectoryNames {
        parent: u64,
        names: Arc<Vec<Vec<u8>>>,
        #[serde(default)]
        types: Arc<Vec<u32>>,
    },
}

#[derive(Default)]
struct Nodes {
    by_inode: HashMap<u64, Arc<Path>>,
    // Guest LOOKUP references differ from the single native lookup lease held
    // for a detached writeback object. Namespace removal must not erase them.
    lookup_refs: HashMap<u64, u64>,
    // Old snapshots did not count guest references. Only this finite restored
    // set conservatively retains detached identities until session teardown.
    legacy_lookup_refs: BTreeSet<u64>,
    // Retain constant-time lookups on the hot path. The separate component-ordered
    // index makes namespace updates visit only the affected subtree.
    by_path: HashMap<Arc<Path>, u64>,
    ordered_paths: BTreeSet<Arc<Path>>,
    aliases: HashMap<u64, BTreeSet<Arc<Path>>>,
    by_object: HashMap<(usize, u64, u64), u64>,
    objects_by_inode: HashMap<u64, Vec<(usize, u64, u64)>>,
}

impl Nodes {
    fn insert_path(&mut self, path: PathBuf, inode: u64) {
        let path = match self.by_path.get_key_value(path.as_path()) {
            Some((existing, _)) => existing.clone(),
            None => Arc::<Path>::from(path),
        };
        self.ordered_paths.insert(path.clone());
        self.by_path.insert(path.clone(), inode);
        self.by_inode.entry(inode).or_insert_with(|| path.clone());
        self.aliases.entry(inode).or_default().insert(path);
    }

    fn set_canonical(&mut self, inode: u64, path: &Path) {
        let path = self.by_path.get_key_value(path)
            .map(|(registered, _)| registered.clone())
            .unwrap_or_else(|| Arc::from(path));
        self.by_inode.insert(inode, path);
    }

    fn bind_object(&mut self, inode: u64, object: (usize, u64, u64)) {
        if self.by_object.insert(object, inode) != Some(inode) {
            self.objects_by_inode.entry(inode).or_default().push(object);
        }
    }

    fn remove_path(&mut self, path: &Path) {
        self.ordered_paths.remove(path);
        let Some(inode) = self.by_path.remove(path) else {
            return;
        };
        let aliases = self.aliases.get_mut(&inode).unwrap();
        aliases.remove(path);
        if let Some(survivor) = aliases.first() {
            if self
                .by_inode
                .get(&inode)
                .is_some_and(|canonical| canonical.as_ref() == path)
            {
                self.by_inode.insert(inode, survivor.clone());
            }
        } else {
            self.aliases.remove(&inode);
            self.by_inode.remove(&inode);
            for object in self.objects_by_inode.remove(&inode).unwrap_or_default() {
                if self.by_object.get(&object) == Some(&inode) {
                    self.by_object.remove(&object);
                }
            }
        }
    }
}

// Transient fork snapshots can retain the identity selected by the frozen
// merged namespace. Physical identities are meaningful only on the same host.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ForkPathIdentity {
    inode: u64,
    device: u64,
    native_inode: u64,
    regular: bool,
}

fn fork_path_index_enabled() -> bool {
    crate::devices::virtio::live_fork_scope()
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlaySnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fork_path_index: Vec<ForkPathIdentity>,
    config: Config,
    // Exact lower index and authenticated owner; lazy placeholders must never
    // be restored as ordinary native files if their backend is absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lazy_lower_bindings: Vec<(usize, String)>,
    hard_links: Vec<(u64, u64, Vec<PathBuf>)>,
    /// Physical lower identities must be relocated too: a future copy-up of a
    /// previously unvisited alias must join the already copied upper inode.
    #[serde(default)]
    hard_link_origins: Vec<(u64, u64, usize, Vec<u8>)>,
    layers: Vec<super::snapshot::FsSnapshot>,
    nodes: Vec<(u64, Vec<u8>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    node_aliases: Vec<(u64, Vec<u8>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lookup_refs: Option<Vec<(u64, u64)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    legacy_lookup_refs: Vec<u64>,
    handles: Vec<(u64, Handle)>,
    next_handle: u64,
}

impl OverlaySnapshot {
    pub(super) fn validate_writeback(&self, enabled: bool) -> io::Result<()> {
        for layer in &self.layers {
            layer.validate_writeback(enabled)?;
        }
        Ok(())
    }

    fn refresh_lazy_bindings(&mut self) -> io::Result<()> {
        use super::snapshot::invalid;
        let mut seen = BTreeSet::new();
        for (index, binding) in &self.lazy_lower_bindings {
            let root = self
                .config
                .lower_dirs
                .get(*index)
                .ok_or_else(|| invalid("invalid lazy snapshot lower index"))?;
            if !seen.insert(*index)
                || self.config.lower_mutability.get(*index)
                    != Some(&pvisor_overlay_core::LayerMutability::Immutable)
            {
                return Err(invalid("invalid lazy snapshot lower binding"));
            }
            self.layers
                .get_mut(index + 1)
                .ok_or_else(|| invalid("missing lazy snapshot layer"))?
                .bind_lazy_projection(Path::new(root), binding, false)?;
        }
        Ok(())
    }

    pub(super) fn verify_frozen_backing(&self) -> io::Result<()> {
        let mut copy = self.clone();
        copy.refresh_lazy_bindings()?;
        for layer in &copy.layers {
            layer.verify_frozen_backing()?;
        }
        // Private backing remains strict. Only authenticated lazy lowers may
        // retain metadata changes caused by projecting another immutable name.
        let retained = copy
            .lazy_lower_bindings
            .iter()
            .map(|(index, _)| PathBuf::from(&copy.config.lower_dirs[*index]))
            .collect::<Vec<_>>();
        copy.rebind_roots(|root| Ok(root.to_owned()), &[], true, &retained)
    }
    pub(super) fn prepare_protected_workspace_seed(&mut self) -> io::Result<()> {
        use super::snapshot::invalid;
        if self.config.lower_dirs.len() != 1
            || self.layers.len() != 2
            || !self.hard_links.is_empty()
            || !self.hard_link_origins.is_empty()
        {
            return Err(invalid(
                "protected workspace seed requires one unmodified lower",
            ));
        }
        let baseline = Path::new(&self.config.lower_dirs[0]);
        for alias in [
            self.config.apply_target.as_deref(),
            self.config.baseline_lower.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if Path::new(alias) != baseline {
                return Err(invalid(
                    "protected workspace seed has a distinct target or baseline",
                ));
            }
        }
        for private in std::iter::once(self.config.upper_dir.as_str())
            .chain(self.config.work_dir.as_deref())
            .chain(self.config.preimage_dir.as_deref())
        {
            if baseline.starts_with(private) || Path::new(private).starts_with(baseline) {
                return Err(invalid("protected workspace seed overlaps private backing"));
            }
        }
        self.layers[1].validate_readonly_handles()?;
        // None means the last (here only) lower for both roles. This preserves
        // the live-baseline observation semantics, including existing journal
        // entries, rather than changing it into a frozen-baseline layout.
        // Only the coordinator's protected-apply profile may use this operation.
        self.config.apply_target = None;
        self.config.baseline_lower = None;
        Ok(())
    }

    pub(super) fn validate_shared_readonly_layers(
        &self,
        shared_lowers: &[PathBuf],
    ) -> io::Result<()> {
        use super::snapshot::invalid;
        let mut seen = std::collections::BTreeSet::new();
        if self.layers.len() != self.config.lower_dirs.len() + 1 {
            return Err(invalid("overlay snapshot layer count mismatch"));
        }
        for source in shared_lowers {
            if !seen.insert(source) {
                return Err(invalid("duplicate shared lower binding"));
            }
            if std::iter::once(self.config.upper_dir.as_str())
                .chain(self.config.work_dir.as_deref())
                .chain(self.config.preimage_dir.as_deref())
                .chain(self.config.apply_target.as_deref())
                .chain(self.config.baseline_lower.as_deref())
                .any(|mutable| {
                    Path::new(mutable).starts_with(source) || source.starts_with(mutable)
                })
            {
                return Err(invalid("shared lower overlaps a private backing role"));
            }
            let index = self
                .config
                .lower_dirs
                .iter()
                .position(|lower| Path::new(lower) == source)
                .ok_or_else(|| invalid("shared backing is not a lower layer"))?;
            self.layers[index + 1].validate_readonly_handles()?;
        }
        Ok(())
    }

    pub(super) fn rebind_owned_copy(
        &mut self,
        source: &Path,
        destination: &Path,
    ) -> io::Result<()> {
        use super::snapshot::invalid;
        if !source.is_absolute()
            || source.components().any(|part| {
                !matches!(
                    part,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
        {
            return Err(invalid("invalid overlay source binding"));
        }
        let destination = destination.canonicalize()?;
        if destination.starts_with(source) || source.starts_with(&destination) {
            return Err(invalid("copied overlay must have an independent root"));
        }
        let relocate = |path: &str| -> io::Result<String> {
            let original = Path::new(path);
            let relative = original
                .strip_prefix(source)
                .map_err(|_| invalid("overlay backing escapes owned source tree"))?;
            if relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(invalid("invalid overlay backing relative path"));
            }
            let copied = destination.join(relative);
            if !std::fs::symlink_metadata(&copied)?.is_dir()
                || !copied.canonicalize()?.starts_with(&destination)
            {
                return Err(invalid("copied overlay backing is not an owned directory"));
            }
            copied
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("overlay backing path is not UTF-8"))
        };
        self.rebind_roots(relocate, &[], false, &[])
    }

    pub(super) fn validate_shared_lower_copies(
        &self,
        copies: &[(PathBuf, PathBuf)],
    ) -> io::Result<()> {
        use super::snapshot::invalid;
        let shared = copies
            .iter()
            .map(|(source, _)| source.clone())
            .collect::<Vec<_>>();
        self.validate_shared_readonly_layers(&shared)?;
        for (source, destination) in copies {
            let destination = destination.canonicalize()?;
            for other in std::iter::once(self.config.upper_dir.as_str())
                .chain(self.config.work_dir.as_deref())
                .chain(self.config.preimage_dir.as_deref())
                .chain(self.config.apply_target.as_deref())
                .chain(self.config.baseline_lower.as_deref())
                .chain(
                    self.config
                        .lower_dirs
                        .iter()
                        .map(String::as_str)
                        .filter(|root| Path::new(root) != source),
                )
            {
                let other = Path::new(other);
                if destination.starts_with(other) || other.starts_with(&destination) {
                    return Err(invalid(
                        "shared lower destination overlaps unchanged backing",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn rebind_roots(
        &mut self,
        relocate: impl Fn(&str) -> io::Result<String>,
        shared_lowers: &[PathBuf],
        preserve_unmapped: bool,
        retained: &[PathBuf],
    ) -> io::Result<()> {
        use super::snapshot::invalid;
        use std::os::unix::fs::MetadataExt;
        for root in retained {
            if !self
                .config
                .lower_dirs
                .iter()
                .any(|lower| Path::new(lower) == root)
                || std::iter::once(Some(self.config.upper_dir.as_str()))
                    .chain([
                        self.config.work_dir.as_deref(),
                        self.config.preimage_dir.as_deref(),
                        self.config.apply_target.as_deref(),
                    ])
                    .flatten()
                    .any(|mutable| {
                        let mutable = Path::new(mutable);
                        mutable.starts_with(root) || root.starts_with(mutable)
                    })
            {
                return Err(invalid("retained binding must be an immutable lower"));
            }
        }
        let original_roots = std::iter::once(self.config.upper_dir.clone())
            .chain(self.config.lower_dirs.iter().cloned())
            .collect::<Vec<_>>();
        if self.layers.len() != original_roots.len() || self.config.lower_dirs.is_empty() {
            return Err(invalid("overlay snapshot layer count mismatch"));
        }
        let mut config = self.config.clone();
        config.upper_dir = relocate(&config.upper_dir)?;
        config.lower_dirs = config
            .lower_dirs
            .iter()
            .map(|root| relocate(root))
            .collect::<io::Result<_>>()?;
        for (index, binding) in &self.lazy_lower_bindings {
            let old = self
                .config
                .lower_dirs
                .get(*index)
                .ok_or_else(|| invalid("invalid lazy snapshot lower index"))?;
            if config.lower_dirs.get(*index) != Some(old)
                || !retained.iter().any(|root| root == Path::new(old))
                || backend::snapshot_binding(Path::new(old))?.as_ref() != Some(binding)
            {
                return Err(invalid(
                    "lazy snapshot lower must retain its authenticated owner",
                ));
            }
        }
        // Copies begin a new backing lifetime. Only explicitly retained, unchanged
        // lower owners may keep an existing stability promise.
        if !config.lower_mutability.is_empty() {
            if config.lower_mutability.len() != config.lower_dirs.len() {
                return Err(invalid("lower mutability length mismatch"));
            }
            for (index, promise) in config.lower_mutability.iter_mut().enumerate() {
                let old = &self.config.lower_dirs[index];
                if old != &config.lower_dirs[index]
                    || !retained.iter().any(|root| root == Path::new(old))
                {
                    *promise = pvisor_overlay_core::LayerMutability::Mutable;
                }
            }
        }
        config.work_dir = config.work_dir.as_deref().map(&relocate).transpose()?;
        config.preimage_dir = config.preimage_dir.as_deref().map(&relocate).transpose()?;
        config.apply_target = config.apply_target.as_deref().map(&relocate).transpose()?;
        if config
            .baseline_content_index
            .as_ref()
            .is_some_and(|index| !retained.iter().any(|root| root == &index.root))
        {
            // A copied generation has no lease on the original receipt. Its
            // fingerprints remain identical, but must read the copied bytes.
            config.baseline_content_index = None;
        }
        config.baseline_lower = config
            .baseline_lower
            .as_deref()
            .map(&relocate)
            .transpose()?;
        let roots = std::iter::once(config.upper_dir.clone())
            .chain(config.lower_dirs.iter().cloned())
            .collect::<Vec<_>>();
        let mut layers = self.layers.clone();
        for ((layer, original), copied) in layers.iter_mut().zip(&original_roots).zip(&roots) {
            if original == copied && retained.iter().any(|root| root == Path::new(original)) {
                continue;
            }
            if original == copied && shared_lowers.contains(&PathBuf::from(original)) {
                layer.retain_readonly_root(Path::new(original))?;
            } else if original == copied && preserve_unmapped {
                // Only the explicitly selected read-only lower roots change.
                // Private data/state was already captured and verified.
            } else {
                layer.rebind_owned_copy(Path::new(original), Path::new(copied))?;
            }
        }
        let mut origins = std::collections::BTreeMap::new();
        let mut rebound_origins = Vec::new();
        for (dev, ino, layer, relative) in &self.hard_link_origins {
            if *layer == 0 || *layer >= roots.len() || origins.contains_key(&(*dev, *ino)) {
                return Err(invalid("invalid overlay hard-link origin"));
            }
            let path = super::snapshot::relative_path(Path::new(&roots[*layer]), relative)?;
            let metadata = std::fs::symlink_metadata(path)?;
            if !metadata.is_file() || metadata.nlink() < 2 {
                return Err(invalid("copied overlay lost its lower hard-link origin"));
            }
            let identity = (metadata.dev(), metadata.ino());
            origins.insert((*dev, *ino), identity);
            rebound_origins.push((identity.0, identity.1, *layer, relative.clone()));
        }
        if origins.len() != self.hard_links.len() {
            return Err(invalid(
                "overlay hard-link origins are missing or duplicated",
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut hard_links = Vec::new();
        for (dev, ino, paths) in &self.hard_links {
            let &(dev, ino) = origins
                .get(&(*dev, *ino))
                .ok_or_else(|| invalid("overlay hard-link origin missing"))?;
            if !seen.insert((dev, ino)) {
                return Err(invalid("copied overlay collapsed hard-link origins"));
            }
            hard_links.push((dev, ino, paths.clone()));
        }
        // Validate upper aliases against their new physical inode before changing
        // any state. This also rejects escaping, absent or split link groups.
        let layout = pvisor_overlay_core::OverlayLayout::with_baseline(
            config.lower_dirs.iter().map(PathBuf::from).collect(),
            config
                .apply_target
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(config.lower_dirs.last().unwrap())),
            config.baseline_lower.as_deref().map(Path::new),
        )?
        .with_lower_mutability(config.lower_mutability.clone())?;
        // Topology validation does not take over the frozen workload's journal.
        let core = OverlayCore::open_existing_for_layout(
            layout,
            PathBuf::from(&config.upper_dir),
            config.work_dir.as_ref().map(PathBuf::from),
            config.excluded_paths.iter().map(PathBuf::from).collect(),
            None,
        )?;
        let core = if let Some(index) = &config.baseline_content_index {
            core.with_immutable_content_index(&index.root, index.file.clone(), &index.sha256)?
        } else {
            core
        };
        core.restore_hard_links(&hard_links)?;
        self.config = config;
        self.layers = layers;
        self.hard_links = hard_links;
        self.hard_link_origins = rebound_origins;
        Ok(())
    }
    pub(super) fn rebind_exclusions(&mut self, paths: &[PathBuf]) -> io::Result<()> {
        use super::snapshot::invalid;
        let names = paths
            .iter()
            .map(|path| {
                if path.as_os_str().is_empty()
                    || path
                        .components()
                        .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(invalid("invalid restored exclusion path"));
                }
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("non-UTF8 exclusion path"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        if self
            .config
            .excluded_paths
            .iter()
            .any(|old| !names.contains(old))
        {
            return Err(invalid(
                "restored exclusions cannot remove an existing rule",
            ));
        }
        for path in paths {
            if !self
                .config
                .excluded_paths
                .iter()
                .any(|old| Path::new(old) == path)
                && self
                    .nodes
                    .iter()
                    .chain(self.node_aliases.iter())
                    .any(|(_, node)| Path::new(OsStr::from_bytes(node)).starts_with(path))
            {
                return Err(invalid("restored exclusion would hide a saved inode"));
            }
        }
        self.config.excluded_paths = names;
        Ok(())
    }

    pub(super) fn rebind_policy(
        &mut self,
        policy: &pvisor_overlay_core::FileAccessPolicy,
    ) -> io::Result<()> {
        if !self.config.access_policy.same_rules(policy) {
            return Err(super::snapshot::invalid(
                "restored filesystem authorization rules changed",
            ));
        }
        self.config.access_policy = policy.clone();
        Ok(())
    }

    pub(crate) fn contains_inode(&self, inode: u64) -> bool {
        self.nodes.iter().any(|n| n.0 == inode)
            || self.layers.iter().any(|s| s.contains_inode(inode))
    }

    pub(crate) fn max_inode(&self) -> u64 {
        self.layers
            .iter()
            .map(super::snapshot::FsSnapshot::max_inode)
            .chain(self.nodes.iter().map(|n| n.0))
            .max()
            .unwrap_or(1)
    }
}

/// Own one native lookup reference. A borrower retains the inode even if its
/// cache entry is invalidated/evicted before the backing syscall completes.
struct DirectoryReference {
    fs: Arc<PassthroughFs>,
    inode: u64,
}

// A successful namespace removal retires a guest identity, not its metadata.
// Upper objects retain one native O_PATH lookup reference until guest FORGET.
// Immutable lower objects retain only their guest metadata view: writeback of
// unlink/rename timestamps must never modify the physical immutable lower.
enum DetachedWritebackInode {
    Upper {
        reference: DirectoryReference,
        projected: bindings::stat64,
        virtual_mode: bool,
    },
    Lower {
        reference: DirectoryReference,
        layer: Layer,
        path: PathBuf,
        attr: Mutex<bindings::stat64>,
    },
}
impl Drop for DirectoryReference {
    fn drop(&mut self) {
        if self.inode != fuse::ROOT_ID {
            self.fs.forget(
                Context {
                    uid: 0,
                    gid: 0,
                    pid: 0,
                },
                self.inode,
                1,
            );
        }
    }
}

struct CachedDirectory {
    identity: BackingIdentity,
    reference: Arc<DirectoryReference>,
    used: u64,
}

enum BackingLookup {
    Native(Entry),
    #[cfg(target_os = "linux")]
    RegularAttributes {
        attr: bindings::stat64,
        attr_timeout: Duration,
        entry_timeout: Duration,
    },
}

#[derive(Default)]
struct DirectoryCache {
    entries: HashMap<(usize, PathBuf), CachedDirectory>,
    clock: u64,
}

// Fields drop in declaration order. Clear/resume the Core namespace epoch
// while the VM still owns the exclusive operation lock, including on failure.
struct WriteOperation<'a> {
    _upper_namespace: UpperNamespaceMutation<'a>,
    _operation: std::sync::RwLockWriteGuard<'a, ()>,
    _mutation: Option<std::sync::MutexGuard<'a, ()>>,
}

// Shard count for per-parent create-family admission. Small enough to stay
// cache friendly, large enough that concurrent bulk creators (parallel
// extractors, docker pull) rarely collide outside the same directory.
const NAMESPACE_SHARDS: usize = 64;

fn namespace_shard_index(parent: Option<&Path>) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hasher::write(
        &mut hasher,
        parent
            .unwrap_or_else(|| Path::new("/"))
            .as_os_str()
            .as_bytes(),
    );
    (std::hash::Hasher::finish(&hasher) as usize) % NAMESPACE_SHARDS
}

/// Either admission mode for the create family. The global variant keeps the
/// historical exclusive semantics (also used whenever an experiment owns a
/// single-lock contract); the sharded variant holds only the shared guard
/// plus one parent-directory mutex.
enum NamespaceOperation<'a> {
    Global(WriteOperation<'a>),
    Sharded(ShardedWriteOperation<'a>),
}

// The release-side invalidation must run while the shard is still held, so a
// concurrent publication in another directory cannot install a listing that
// survived this mutation.
struct ShardedWriteOperation<'a> {
    fs: &'a OverlayFs,
    _read: std::sync::RwLockReadGuard<'a, ()>,
    _shard: MutexGuard<'a, ()>,
}

impl Drop for ShardedWriteOperation<'_> {
    fn drop(&mut self) {
        self.fs.invalidate_directory_names();
    }
}

const MAX_LOWER_DATA_OBJECTS: usize = 4096;

/// No eviction: a guest may retain pages after the native FH is released.
/// The layer ordinal is a generation within this fixed-root owner; the remaining
/// native fields are actual FD evidence, while logical fields are scoped to a
/// pinned namespace revision. The domains never collide; no descriptor is pinned.
#[derive(Default)]
struct LowerDataObjects {
    ids: HashMap<LowerDataKey, u32>,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
enum LowerDataKey {
    Native((usize, u64, u64, u64, u64)),
    Logical {
        layer: usize,
        object: u64,
        size: u64,
    },
}

impl LowerDataObjects {
    fn register(&mut self, key: LowerDataKey) -> Option<(LowerDataObject, bool)> {
        let size = match key {
            LowerDataKey::Native(key) => key.4,
            LowerDataKey::Logical { size, .. } => size,
        };
        if let Some(id) = self.ids.get(&key) {
            return Some((LowerDataObject { id: *id, size }, false));
        }
        if self.ids.len() >= MAX_LOWER_DATA_OBJECTS {
            return None;
        }
        let id = self.ids.len() as u32 + 1;
        self.ids.insert(key, id);
        Some((LowerDataObject { id, size }, true))
    }
}

// One bounded, name/type-only snapshot. READINDEX opens a fresh directory for
// every page; retaining this snapshot avoids rebuilding the complete inventory.
// Attributes and lookup references are deliberately not retained here.
struct DirectoryNames {
    path: PathBuf,
    names: Arc<Vec<Vec<u8>>>,
    types: Arc<Vec<u32>>,
}

impl DirectoryNames {
    fn retained_bytes(&self) -> usize {
        self.path.as_os_str().len()
            + self.names.capacity() * std::mem::size_of::<Vec<u8>>()
            + self.names.iter().map(Vec::capacity).sum::<usize>()
            + self.types.capacity() * std::mem::size_of::<u32>()
    }
}

/// Single-entry directory listing cache with the version used to keep the
/// entry coherent while create-family mutations run under sharded admission.
struct DirectoryNamesCache {
    entry: Option<DirectoryNames>,
    version: u64,
}

#[cfg(test)]
thread_local! {
    static VIRTUAL_NODE_FAULT: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn virtual_node_fault() -> io::Result<()> {
    if let Some(errno) = VIRTUAL_NODE_FAULT.take() {
        Err(io::Error::from_raw_os_error(errno))
    } else {
        Ok(())
    }
}

/// A device node recorded in the private `user.pvisor.virtual_node` attribute
/// of a host-safe placeholder regular file, encoded `<c|b>:<major>:<minor>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VirtualNode {
    block: bool,
    major: u32,
    minor: u32,
}

impl VirtualNode {
    fn encode(self) -> String {
        format!(
            "{}:{}:{}",
            if self.block { 'b' } else { 'c' },
            self.major,
            self.minor
        )
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut parts = std::str::from_utf8(bytes).ok()?.split(':');
        let block = match parts.next()? {
            "c" => false,
            "b" => true,
            _ => return None,
        };
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some(Self {
            block,
            major,
            minor,
        })
    }

    #[allow(clippy::useless_conversion)] // mode_t differs by platform
    fn mode_bits(self) -> u32 {
        if self.block {
            u32::from(libc::S_IFBLK)
        } else {
            u32::from(libc::S_IFCHR)
        }
    }

    fn rdev(self) -> u64 {
        // GNU makedev layout; libc does not expose the helper on musl.
        let major = self.major as u64;
        let minor = self.minor as u64;
        (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12) | ((major & !0xfff) << 32)
    }
}

fn is_virtual_node_xattr(name: &CStr) -> bool {
    name.to_bytes() == pvisor_overlay_core::VIRTUAL_NODE_XATTR.as_bytes()
}

pub struct OverlayFs {
    profile: pvisor_overlay_core::profile::Profile,
    // Structural namespace and metadata changes (rename, unlink, rmdir, link,
    // setattr, snapshot/restore, destroy) remain serialized by the exclusive
    // guard; the pure create family plus xattr writes admit through
    // per-parent-directory shards while holding only the shared guard, so
    // creations in disjoint directories overlap. Experiments with their own
    // single-lock contracts fall back to the exclusive admission. Descriptor
    // I/O admission uses the handle map and scoped fences without acquiring
    // this guard.
    operation_lock: RwLock<()>,
    // Shard mutexes keyed by parent directory path. Guard order is always
    // operation_lock.read() -> path resolution -> shard mutex: paths only
    // change under the exclusive guard, so a shard key stays stable while its
    // admission is held.
    namespace_shards: Box<[Mutex<()>]>,
    mutation_lock: Mutex<()>,
    prepared_copy_up_enabled: bool,
    logical_directory_cache_enabled: bool,
    stable_namespace_leases: HashMap<usize, backend::StableNamespaceLease>,
    logical_data_cache: bool,
    directory_names_cache_enabled: bool,
    // Entry plus a version under one mutex. Every mutation admission bumps
    // and clears the entry; a sharded admission also bumps and clears at
    // release. A publication may therefore overlap sharded mutations while
    // holding only the shared guard: it captures the version, builds, and
    // publishes only if the version is unchanged, so no cached listing ever
    // survives past the release of a mutation that overlapped it.
    directory_names_cache: Mutex<DirectoryNamesCache>,
    io_activity: Arc<IoActivity>,
    // Dropped before Core/layers. The worker owns only native object leases,
    // never guest Readers, descriptor chains, or RAM gate access.
    host_writeback: bool,
    host_writeback_options: WriteBufferOptions,
    write_buffer: RwLock<Option<Arc<WriteBuffer>>>,
    core: FilesystemService,
    // New INITs use the caller's current preference. Restoring an already
    // negotiated session must not silently change its saved writeback mode.
    new_session_writeback: bool,
    // Derived from INIT or restored native state, never a second snapshot field.
    writeback_active: AtomicBool,
    // Only the root device opts in, and each OPEN still requires an explicit
    // physical-lower stability promise. Guest-owned writeback separately keeps
    // upper cache pages. This preference is not a persisted handle/cache object.
    immutable_data_cache: bool,
    readonly_flush_elision: bool,
    readonly_flush_elision_configured: bool,
    readonly_flush_elision_active: AtomicBool,
    readonly_flush_elision_seen: AtomicBool,
    lower_data_cache: bool,
    lower_data_cache_configured: bool,
    lower_data_cache_active: AtomicBool,
    lower_data_cache_seen: AtomicBool,
    lower_data_objects: Mutex<LowerDataObjects>,
    shared_open_qualification: bool,
    negative_entry_cache: bool,
    negative_entry_cache_configured: bool,
    // Standard negative dentries can survive until their TTL after a reply.
    // Never clear this owner-lifetime snapshot fence during DESTROY/INIT.
    negative_entry_cache_seen: AtomicBool,
    negative_entry_cache_roots: Vec<PathBuf>,
    negative_entry_cache_protected_prefixes: Vec<PathBuf>,
    virtual_metadata: bool,
    #[cfg(target_os = "linux")]
    special_metadata: Option<super::linux::inode_metadata::Catalog>,
    snapshot_config: Config,
    roots: Vec<PathBuf>,
    layers: Vec<Arc<PassthroughFs>>,
    // Owns one lookup reference per entry, never attributes or policy results.
    // Checked against fresh Core parent identities before every use.
    directory_cache: Mutex<DirectoryCache>,
    // Runtime preference only: references are discarded before snapshots and
    // restored owners use their newly configured bound.
    directory_cache_capacity: usize,
    directory_cache_configured: bool,
    inode_alloc: Arc<InodeAllocator>,
    nodes: Mutex<Nodes>,
    detached_writeback: Mutex<HashMap<u64, Arc<DetachedWritebackInode>>>,
    handles: Mutex<HashMap<u64, Handle>>,
    next_handle: AtomicU64,
}

impl OverlayFs {
    #[cfg(test)]
    pub fn new(cfg: Config, inode_alloc: Arc<InodeAllocator>) -> io::Result<Self> {
        Self::build(cfg, inode_alloc, false)
    }

    #[cfg(test)]
    pub fn open_existing(cfg: Config, inode_alloc: Arc<InodeAllocator>) -> io::Result<Self> {
        Self::build(cfg, inode_alloc, true)
    }

    pub(super) fn configure_immutable_data_cache(&mut self, enabled: bool) {
        self.immutable_data_cache = enabled;
    }

    #[cfg(test)]
    pub(super) fn configure_host_writeback(&mut self, enabled: bool, dax: bool) -> io::Result<()> {
        self.configure_host_writeback_options(enabled, dax, WriteBufferOptions::default())
    }

    pub(super) fn configure_host_writeback_options(
        &mut self,
        enabled: bool,
        dax: bool,
        options: WriteBufferOptions,
    ) -> io::Result<()> {
        options.validate()?;
        if !enabled {
            return Ok(());
        }
        if !cfg!(target_os = "linux") || dax || self.new_session_writeback {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "host writeback requires Linux, DAX=0 and guest writeback=0",
            ));
        }
        let buffer = Arc::new(WriteBuffer::with_profile(options, self.profile.clone())?);
        *self.write_buffer.get_mut().unwrap() = Some(buffer);
        self.host_writeback = true;
        self.host_writeback_options = options;
        self.profile.add("host_writeback_enabled", 1);
        for name in [
            "host_writeback_accepted_requests",
            "host_writeback_accepted_bytes",
            "host_writeback_backing_batches",
            "host_writeback_backing_bytes",
            "host_writeback_backing_errors",
            "host_writeback_queue_sessions",
            "host_writeback_queue_peak_bytes_sum",
            "host_writeback_queue_peak_tasks_sum",
            "host_writeback_queue_batches",
            "host_writeback_queue_tasks",
            "host_writeback_reserve_wait_count",
            "host_writeback_reserve_wait_ns",
        ] {
            self.profile.add(name, 0);
        }
        for (name, value) in [
            ("host_writeback_capacity_bytes", options.budget_bytes as u64),
            ("host_writeback_max_tasks", options.max_tasks as u64),
            ("host_writeback_batch_bytes", options.batch_bytes as u64),
            ("host_writeback_max_chunks", options.max_chunks as u64),
            (
                "host_writeback_delay_us",
                options.max_delay.as_micros() as u64,
            ),
        ] {
            self.profile.add(name, value);
        }
        Ok(())
    }

    fn buffered_writes(&self) -> Option<Arc<WriteBuffer>> {
        if !self.host_writeback {
            return None;
        }
        self.write_buffer.read().unwrap().clone()
    }

    pub(super) fn configure_object_read_barriers(&mut self, requested: bool) {
        self.host_writeback_options.object_barriers = requested && self.host_writeback;
        self.profile.add(
            "object_read_barriers_enabled",
            u64::from(self.host_writeback_options.object_barriers),
        );
    }

    /// Wait for the accepted prefix. Errors remain sticky in the queue until
    /// FLUSH/FSYNC/SYNCFS or capture observes them; namespace cleanup still runs.
    fn drain_buffered_writes(&self) -> io::Result<()> {
        match self.buffered_writes() {
            Some(buffer) => buffer.flush(),
            None => Ok(()),
        }
    }

    /// The explicit preference promises exclusive upper namespace ownership,
    /// including physical roots/ancestors/mounts and directory permissions.
    /// All mutations use this VM connection; no overlapping backend may be
    /// attached later. Runtime-only: successful negative replies fence snapshots.
    pub(super) fn configure_negative_entry_cache(
        &mut self,
        requested: bool,
        guest_cache: bool,
        dax: bool,
        synthetic_names: Vec<PathBuf>,
    ) -> io::Result<()> {
        if self.negative_entry_cache_configured {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative entry cache must be configured once before requests",
            ));
        }
        let mut enabled = requested
            && cfg!(target_os = "linux")
            && guest_cache
            && !dax
            && !self.new_session_writeback
            && self.snapshot_config.semantics == passthrough::PermissionSemantics::LinuxComplete
            && self.supports_directory_image()
            && self
                .snapshot_config
                .access_policy
                .same_rules(&Default::default());
        let mut roots = Vec::new();
        if enabled {
            self.core.validate_exclusive_upper_namespace()?;
            roots = self
                .roots
                .iter()
                .map(|root| root.canonicalize())
                .collect::<io::Result<_>>()?;
            enabled = negative_entry_cache_local_roots(&roots);
            for root in &roots {
                if backend::attachment_overlaps(root)? {
                    enabled = false;
                    break;
                }
            }
        }
        self.negative_entry_cache = enabled;
        self.negative_entry_cache_roots = roots;
        // Core already validates exclusions as nonempty relative paths. Their
        // ENOENT is a visibility decision, never a cacheable absence; protect
        // ancestors too so a missing prefix cannot hide that distinction.
        let mut protected_prefixes = synthetic_names;
        protected_prefixes.extend(
            self.snapshot_config
                .excluded_paths
                .iter()
                .map(PathBuf::from),
        );
        protected_prefixes.sort();
        protected_prefixes.dedup();
        self.negative_entry_cache_protected_prefixes = protected_prefixes;
        self.negative_entry_cache_configured = true;
        self.profile
            .add("negative_entry_cache_requested", u64::from(requested));
        self.profile
            .add("negative_entry_cache_enabled", u64::from(enabled));
        self.profile.add("negative_entry_cache_replies", 0);
        self.profile.add("negative_entry_cache_fallbacks", 0);
        Ok(())
    }

    fn negative_entry_cache_path_eligible(&self, path: &Path) -> bool {
        !self
            .negative_entry_cache_protected_prefixes
            .iter()
            .any(|name| path.starts_with(name) || name.starts_with(path))
            && self.negative_entry_cache_roots.iter().all(|root| {
                // A late attachment violates the owner's promise. Refuse further
                // promises anyway; this cannot invalidate prior guest dentries.
                matches!(backend::attachment_overlaps(root), Ok(false))
            })
    }

    /// Runtime-only preference, configured once before INIT. A negotiated
    /// session retains all guest close barriers and skips only a qualified
    /// native read-only descriptor's backend FLUSH. Snapshots of such
    /// sessions are rejected rather than persisting a new contract implicitly.
    pub(super) fn configure_readonly_flush_elision(
        &mut self,
        requested: bool,
        guest_cache: bool,
        dax: bool,
    ) -> io::Result<()> {
        if self.readonly_flush_elision_configured {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read-only flush elision must be configured once before INIT",
            ));
        }
        self.readonly_flush_elision = requested
            && cfg!(target_os = "linux")
            && guest_cache
            && !dax
            && self.snapshot_config.semantics == passthrough::PermissionSemantics::LinuxComplete
            && (self.has_private_stage()
                || self
                    .snapshot_config
                    .lower_mutability
                    .contains(&pvisor_overlay_core::LayerMutability::Immutable));
        self.readonly_flush_elision_configured = true;
        self.profile
            .add("readonly_flush_elision_requested", u64::from(requested));
        self.profile.add("readonly_flush_elision_enabled", 0);
        self.profile.add("readonly_flush_elision_open_flags", 0);
        Ok(())
    }

    fn has_private_stage(&self) -> bool {
        self.snapshot_config.apply_target.is_some() && self.snapshot_config.preimage_dir.is_some()
    }

    /// Configure the private independent-lower-data protocol before INIT.
    /// The caller's immutable owner keeps physical contents, identity and mount
    /// stable through final device teardown; IDs never provide authorization.
    pub(super) fn configure_lower_data_cache(
        &mut self,
        requested: bool,
        guest_cache: bool,
        dax: bool,
    ) -> io::Result<()> {
        if self.lower_data_cache_configured {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lower data cache must be configured once before INIT",
            ));
        }
        self.lower_data_cache = requested
            && cfg!(target_os = "linux")
            && guest_cache
            && !dax
            && self.snapshot_config.semantics == passthrough::PermissionSemantics::LinuxComplete
            && (self
                .snapshot_config
                .lower_mutability
                .contains(&pvisor_overlay_core::LayerMutability::Immutable)
                || self.logical_data_cache);
        self.lower_data_cache_configured = true;
        self.profile
            .add("lower_data_cache_requested", u64::from(requested));
        for key in [
            "lower_data_cache_enabled",
            "lower_data_cache_open_flags",
            "lower_data_cache_object_registrations",
            "lower_data_cache_object_reuses",
            "lower_data_cache_object_rejections",
            "lower_data_cache_capacity_rejections",
        ] {
            self.profile.add(key, 0);
        }
        Ok(())
    }

    /// Opt in before serving requests or restoring state. The separate flag
    /// promises stable physical upper roots/ancestors/mounts, in addition to
    /// an exclusively owned upper namespace. Independent of lower mutability
    /// and guest cache negotiation; mutations still use the operation lock.
    pub(super) fn configure_exclusive_upper_absence_cache(
        &mut self,
        requested: bool,
    ) -> io::Result<()> {
        let enabled = requested
            && self.snapshot_config.semantics == passthrough::PermissionSemantics::LinuxComplete;
        self.core.configure_exclusive_upper_absence_cache(enabled)?;
        self.profile.add(
            "exclusive_upper_absence_cache_requested",
            u64::from(requested),
        );
        Ok(())
    }

    /// Configure a fresh owner before serving requests or restoring handles.
    /// This changes only retained native directory references, not metadata,
    /// authority, invalidation, or the snapshot's filesystem contract.
    pub(super) fn configure_directory_cache_capacity(&mut self, capacity: usize) -> io::Result<()> {
        if !(1..=MAX_DIRECTORY_CACHE_CAPACITY).contains(&capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory reference cache capacity must be between 1 and 4096",
            ));
        }
        if self.directory_cache_configured
            || !self.directory_cache.get_mut().unwrap().entries.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory reference cache capacity must be configured once before serving requests",
            ));
        }
        self.directory_cache_capacity = capacity;
        self.directory_cache_configured = true;
        // FsWorker calls this once per owner. The final per-instance units
        // value proves the chosen capacity in independent diagnostics.
        self.profile
            .add("directory_cache_capacity", capacity as u64);
        Ok(())
    }

    fn read_operation(&self) -> io::Result<std::sync::RwLockReadGuard<'_, ()>> {
        let _wait = self.profile.span("operation_read_lock_wait");
        let guard = self
            .operation_lock
            .read()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        // A completed WRITE reply must be reflected in subsequent metadata.
        // Preserve cleanup operations even after a recorded asynchronous error.
        let _ = self.drain_buffered_writes();
        Ok(guard)
    }

    fn write_operation(&self) -> io::Result<WriteOperation<'_>> {
        let mutation = if self.prepared_copy_up_enabled {
            Some(
                self.mutation_lock
                    .lock()
                    .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
            )
        } else {
            None
        };
        let mut operation = self.write_namespace_operation()?;
        operation._mutation = mutation;
        Ok(operation)
    }

    // Caller either holds mutation_lock or has preparation disabled.
    fn write_namespace_operation(&self) -> io::Result<WriteOperation<'_>> {
        let _wait = self.profile.span("operation_write_lock_wait");
        let operation = self
            .operation_lock
            .write()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        // All upper namespace/type/permission changes take this lock. Clear
        // before attempting them, including operations which subsequently fail.
        self.invalidate_directory_names();
        let _ = self.drain_buffered_writes();
        let upper_namespace = self.core.upper_namespace_mutation();
        Ok(WriteOperation {
            _upper_namespace: upper_namespace,
            _operation: operation,
            _mutation: None,
        })
    }

    // Bounded per-parent admission for the pure create family and xattr
    // writes. Structural operations (rename, unlink, rmdir, link, setattr,
    // create, snapshot/restore, destroy) keep the exclusive admission and
    // therefore still exclude every sharded admission and every reader.
    fn namespace_sharding_available(&self) -> bool {
        // Experiments with their own single-lock contracts (prepared copy-up
        // receipts, the Core absence-cache epoch, logical directory leases)
        // and the guest-visible negative-entry cache all rely on the
        // exclusive admission documented in this file and the Core README;
        // keep that contract verbatim for them.
        !self.prepared_copy_up_enabled
            && !self.logical_directory_cache_enabled
            && !self.negative_entry_cache
            && !self.core.exclusive_upper_absence_cache_enabled()
    }

    fn lock_namespace_shard(&self, parent: Option<&Path>) -> io::Result<MutexGuard<'_, ()>> {
        let index = namespace_shard_index(parent);
        self.namespace_shards[index]
            .lock()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))
    }

    fn invalidate_directory_names(&self) {
        if self.directory_names_cache_enabled {
            let mut cache = self
                .directory_names_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.version += 1;
            cache.entry = None;
        }
    }

    /// Admission for a new name under `parent`, covering mkdir, mknod and
    /// symlink. Returns the resolved child path together with the guard.
    fn write_child_operation(
        &self,
        parent: u64,
        name: &CStr,
    ) -> io::Result<(NamespaceOperation<'_>, PathBuf)> {
        if !self.namespace_sharding_available() {
            let operation = self.write_operation()?;
            let path = self.child(parent, name)?;
            return Ok((NamespaceOperation::Global(operation), path));
        }
        let _wait = self.profile.span("operation_shard_lock_wait");
        // Shared guard first: paths only change under the exclusive guard, so
        // the resolved parent directory stays stable while we hold it.
        let read = self
            .operation_lock
            .read()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        let path = self.child(parent, name)?;
        let _ = self.drain_buffered_writes();
        let shard = self.lock_namespace_shard(path.parent())?;
        self.invalidate_directory_names();
        Ok((
            NamespaceOperation::Sharded(ShardedWriteOperation {
                fs: self,
                _read: read,
                _shard: shard,
            }),
            path,
        ))
    }

    /// Admission for an xattr write on an existing inode, keyed by the
    /// inode's parent directory.
    fn write_inode_operation(&self, inode: u64) -> io::Result<(NamespaceOperation<'_>, PathBuf)> {
        if !self.namespace_sharding_available() {
            let operation = self.write_operation()?;
            let path = self.path(inode)?;
            return Ok((NamespaceOperation::Global(operation), path));
        }
        let _wait = self.profile.span("operation_shard_lock_wait");
        let read = self
            .operation_lock
            .read()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        let path = self.path(inode)?;
        let _ = self.drain_buffered_writes();
        let shard = self.lock_namespace_shard(path.parent())?;
        self.invalidate_directory_names();
        Ok((
            NamespaceOperation::Sharded(ShardedWriteOperation {
                fs: self,
                _read: read,
                _shard: shard,
            }),
            path,
        ))
    }

    // Caller holds the exclusive operation guard, so admission and handle
    // mappings cannot change while selecting and draining affected objects.
    fn fence_native_inode(&self, layer: Layer, inode: u64) -> IoFence {
        let handles = self.handles.lock().unwrap().iter().filter_map(|(id, handle)| {
            matches!(handle, Handle::File(file) if file.layer.0 == layer.0 && file.inode == inode).then_some(*id)
        }).collect();
        let fence = self.io_activity.fence(handles, false);
        fence.drain();
        fence
    }

    fn fence_paths(&self, paths: &[&Path]) -> IoFence {
        let handles = self.handles.lock().unwrap();
        if handles.is_empty() {
            return self.io_activity.fence(Vec::new(), false);
        }
        let nodes = self.nodes.lock().unwrap();
        let mut overlay_objects = BTreeSet::new();
        let mut native_objects = BTreeSet::new();
        for handle in handles.values() {
            if let Handle::File(h) = handle {
                // The namespace path can have moved while an opened backing
                // descriptor continues to own its original physical generation.
                if paths.iter().any(|path| {
                    Path::new(OsStr::from_bytes(&h.relative_path)).starts_with(path)
                        || nodes
                            .by_inode
                            .get(&h.overlay_inode)
                            .is_some_and(|p| p.starts_with(path))
                }) {
                    overlay_objects.insert(h.overlay_inode);
                    native_objects.insert((h.layer.0, h.inode));
                }
            }
        }
        drop(nodes);
        let ids: Vec<_> = handles
            .iter()
            .filter_map(|(id, handle)| match handle {
                Handle::File(h)
                    if overlay_objects.contains(&h.overlay_inode)
                        || native_objects.contains(&(h.layer.0, h.inode)) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        // Mark blocked under the handle-map lock: an I/O admission cannot
        // slip between selecting the IDs and closing those IDs to new leases.
        let fence = self.io_activity.fence(ids, false);
        drop(handles);
        fence.drain();
        fence
    }

    #[cfg(test)]
    fn build(cfg: Config, inode_alloc: Arc<InodeAllocator>, restoring: bool) -> io::Result<Self> {
        let profile = crate::env::fs::FsProfile::from_env(false)?;
        Self::build_with_profile(cfg, inode_alloc, restoring, &profile)
    }

    pub(super) fn build_with_profile(
        cfg: Config,
        inode_alloc: Arc<InodeAllocator>,
        restoring: bool,
        profile: &crate::env::fs::FsProfile,
    ) -> io::Result<Self> {
        Self::build_with_settings(
            cfg,
            inode_alloc,
            restoring,
            profile.writeback.as_deref(),
            *profile
                .shared_open
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?,
        )
    }

    #[cfg(test)]
    fn build_with_writeback(
        cfg: Config,
        inode_alloc: Arc<InodeAllocator>,
        restoring: bool,
        writeback_setting: Option<&str>,
    ) -> io::Result<Self> {
        let shared_open_qualification = crate::env::fs::FsProfile::from_env(false)?.shared_open?;
        Self::build_with_settings(
            cfg,
            inode_alloc,
            restoring,
            writeback_setting,
            shared_open_qualification,
        )
    }

    fn build_with_settings(
        cfg: Config,
        inode_alloc: Arc<InodeAllocator>,
        restoring: bool,
        writeback_setting: Option<&str>,
        shared_open_qualification: bool,
    ) -> io::Result<Self> {
        if cfg.lower_dirs.is_empty() || (cfg.baseline_lower.is_some() && cfg.apply_target.is_none())
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let lowers = cfg.lower_dirs.iter().map(PathBuf::from).collect::<Vec<_>>();
        let upper = PathBuf::from(&cfg.upper_dir);
        let work = cfg.work_dir.as_ref().map(PathBuf::from);
        let preimages = cfg.preimage_dir.as_ref().map(PathBuf::from);
        let excluded = cfg.excluded_paths.iter().map(PathBuf::from).collect();
        let target = cfg
            .apply_target
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| lowers.last().unwrap().clone());
        let private_host_root =
            cfg!(target_os = "linux") && target == Path::new("/") && lowers == [PathBuf::from("/")];
        let layout = pvisor_overlay_core::OverlayLayout::with_baseline(
            lowers.clone(),
            target,
            cfg.baseline_lower.as_deref().map(Path::new),
        )?
        .with_lower_mutability(cfg.lower_mutability.clone())?;
        let layout = if private_host_root {
            layout.with_private_backing()
        } else {
            layout
        };
        let open = if restoring {
            OverlayCore::open_existing_for_layout
        } else {
            OverlayCore::new_for_layout_with_compact_preimages
        };
        let core = open(layout, upper.clone(), work, excluded, preimages)?;
        let core = FilesystemService::new(core).with_access_policy(&cfg.access_policy);
        let core = if let Some(index) = &cfg.baseline_content_index {
            core.with_immutable_content_index(&index.root, index.file.clone(), &index.sha256)?
        } else {
            core
        };

        let mut roots = Vec::with_capacity(lowers.len() + 1);
        roots.push(upper);
        roots.extend(lowers);
        let new_session_writeback = writeback_setting.is_some_and(|value| value != "0");
        // Unset allows old enabled snapshots to restore, while explicit "0"
        // retains the existing refusal. Native restore still checks every
        // saved mode, backing identity and handle before installing the state.
        let restore_capability = writeback_setting.map_or(restoring, |value| value != "0");
        let layers = roots
            .iter()
            .map(|root| {
                PassthroughFs::new(
                    passthrough::Config {
                        root_dir: root.to_string_lossy().into_owned(),
                        semantics: cfg.semantics,
                        attr_timeout: TTL,
                        entry_timeout: TTL,
                        // The merged stage is guest-owned. Writeback READs on
                        // O_WRONLY and guest-managed append use native support.
                        writeback: restore_capability,
                        ..Default::default()
                    },
                    inode_alloc.clone(),
                )
                .map(Arc::new)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut nodes = Nodes::default();
        nodes.insert_path(PathBuf::new(), fuse::ROOT_ID);
        let virtual_metadata = roots.iter().try_fold(private_host_root, |found, root| {
            backend::attributes(root).map(|attr| {
                found
                    || attr.is_some()
                    || pvisor_overlay_core::sys::get_xattr(
                        root,
                        OsStr::new("user.containers.override_stat"),
                    )
                    .is_ok()
            })
        })?;
        let profile = pvisor_overlay_core::profile::Profile::from_env("virtio-fs-overlay");
        profile.add(
            "shared_open_qualification_enabled",
            u64::from(shared_open_qualification),
        );
        #[cfg(target_os = "linux")]
        for label in passthrough::OPEN_QUALIFICATION_COUNTERS {
            profile.add(label, 0);
        }
        for label in [
            "negative_entry_cache_requested",
            "negative_entry_cache_enabled",
            "negative_entry_cache_replies",
            "negative_entry_cache_fallbacks",
        ] {
            profile.add(label, 0);
        }
        Ok(Self {
            lower_data_cache: false,
            lower_data_cache_configured: false,
            lower_data_cache_active: AtomicBool::new(false),
            lower_data_cache_seen: AtomicBool::new(false),
            lower_data_objects: Mutex::new(LowerDataObjects::default()),
            shared_open_qualification,
            negative_entry_cache: false,
            negative_entry_cache_configured: false,
            negative_entry_cache_seen: AtomicBool::new(false),
            negative_entry_cache_roots: Vec::new(),
            negative_entry_cache_protected_prefixes: Vec::new(),
            virtual_metadata,
            #[cfg(target_os = "linux")]
            special_metadata: virtual_metadata
                .then(|| {
                    // Keep the existing reserved on-disk namespace and socket
                    // records; symlinks use the same pinned-inode identity rule.
                    super::linux::inode_metadata::Catalog::new(
                        &roots[0],
                        c".wh..pvisor-socket-metadata",
                    )
                })
                .transpose()?,
            profile,
            operation_lock: RwLock::new(()),
            namespace_shards: (0..NAMESPACE_SHARDS).map(|_| Mutex::new(())).collect(),
            mutation_lock: Mutex::new(()),
            prepared_copy_up_enabled: false,
            logical_directory_cache_enabled: false,
            stable_namespace_leases: HashMap::new(),
            logical_data_cache: false,
            directory_names_cache_enabled: false,
            directory_names_cache: Mutex::new(DirectoryNamesCache {
                entry: None,
                version: 0,
            }),
            io_activity: Arc::new(IoActivity::default()),
            host_writeback: false,
            host_writeback_options: WriteBufferOptions::default(),
            write_buffer: RwLock::new(None),
            core,
            new_session_writeback,
            writeback_active: AtomicBool::new(false),
            immutable_data_cache: false,
            readonly_flush_elision: false,
            readonly_flush_elision_configured: false,
            readonly_flush_elision_active: AtomicBool::new(false),
            readonly_flush_elision_seen: AtomicBool::new(false),
            snapshot_config: cfg,
            roots,
            layers,
            directory_cache: Mutex::new(DirectoryCache::default()),
            directory_cache_capacity: DEFAULT_DIRECTORY_CACHE_CAPACITY,
            directory_cache_configured: false,
            inode_alloc,
            nodes: Mutex::new(nodes),
            detached_writeback: Mutex::new(HashMap::new()),
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
        })
    }

    fn path(&self, inode: u64) -> io::Result<PathBuf> {
        self.nodes
            .lock()
            .unwrap()
            .by_inode
            .get(&inode)
            .map(|path| path.to_path_buf())
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn child(&self, parent: u64, name: &CStr) -> io::Result<PathBuf> {
        OverlayCore::child(&self.path(parent)?, OsStr::from_bytes(name.to_bytes()))
            .map_err(linux_error)
    }

    fn allocate_inode(&self, path: PathBuf) -> u64 {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(inode) = nodes.by_path.get(path.as_path()) {
            return *inode;
        }
        let inode = self.inode_alloc.next();
        nodes.insert_path(path, inode);
        inode
    }

    /// Single-critical-section publication of a fresh creation: inode
    /// allocation, the regular-file upper binding and the guest lookup
    /// reference previously took the nodes lock three times in a row.
    fn publish_created_inode(&self, path: &Path, attr: &bindings::stat64) -> u64 {
        let mut nodes = self.nodes.lock().unwrap();
        let inode = match nodes.by_path.get(path) {
            Some(&inode) => inode,
            None => {
                let inode = self.inode_alloc.next();
                nodes.insert_path(path.to_path_buf(), inode);
                inode
            }
        };
        if attr.st_mode & libc::S_IFMT == libc::S_IFREG {
            if attr.st_nlink > 1 || nodes.objects_by_inode.contains_key(&inode) {
                nodes.bind_object(inode, (0, attr.st_dev as _, attr.st_ino));
            }
            nodes.set_canonical(inode, path);
        }
        if inode != fuse::ROOT_ID && !nodes.legacy_lookup_refs.contains(&inode) {
            let count = nodes.lookup_refs.entry(inode).or_default();
            *count = count
                .checked_add(1)
                .expect("guest lookup reference overflow");
        }
        inode
    }

    fn inode_for_backing(&self, path: PathBuf, backing: &BackingResolution) -> u64 {
        let metadata = &backing.entry.metadata;
        if !metadata.is_file() || metadata.nlink() < 2 {
            return self.allocate_inode(path);
        }
        let object = (backing.entry.layer, metadata.dev(), metadata.ino());
        let mut nodes = self.nodes.lock().unwrap();
        let inode = nodes
            .by_path
            .get(path.as_path())
            .or_else(|| nodes.by_object.get(&object))
            .copied()
            .unwrap_or_else(|| self.inode_alloc.next());
        nodes.insert_path(path, inode);
        nodes.bind_object(inode, object);
        inode
    }

    fn bind_upper(&self, path: &Path, inode: u64, attr: &bindings::stat64) {
        let mut nodes = self.nodes.lock().unwrap();
        if attr.st_nlink > 1 || nodes.objects_by_inode.contains_key(&inode) {
            nodes.bind_object(inode, (0, attr.st_dev as _, attr.st_ino));
        }
        nodes.set_canonical(inode, path);
    }

    fn preserve_other_aliases(&self, path: &Path) -> io::Result<()> {
        let aliases = {
            let nodes = self.nodes.lock().unwrap();
            let Some(inode) = nodes.by_path.get(path) else {
                return Ok(());
            };
            nodes.aliases[inode]
                .iter()
                .filter(|alias| alias.as_ref() != path)
                .cloned()
                .collect::<Vec<_>>()
        };
        if !aliases.is_empty()
            && self
                .core
                .metadata_resolved(path)
                .map_err(linux_error)?
                .resolved
                .is_upper
        {
            for alias in aliases {
                self.core.copy_up(&alias).map_err(linux_error)?;
            }
        }
        Ok(())
    }

    fn acquire_guest_lookup(&self, inode: u64) {
        if inode == fuse::ROOT_ID {
            return;
        }
        let mut nodes = self.nodes.lock().unwrap();
        if !nodes.legacy_lookup_refs.contains(&inode) {
            let count = nodes.lookup_refs.entry(inode).or_default();
            *count = count
                .checked_add(1)
                .expect("guest lookup reference overflow");
        }
    }

    fn forget_guest_lookup(&self, inode: u64, count: u64) {
        if count == 0 {
            return;
        }
        let retired = {
            let mut nodes = self.nodes.lock().unwrap();
            if nodes.legacy_lookup_refs.contains(&inode) {
                return;
            }
            let Some(current) = nodes.lookup_refs.get_mut(&inode) else {
                return;
            };
            if count < *current {
                *current -= count;
                return;
            }
            nodes.lookup_refs.remove(&inode);
            self.detached_writeback.lock().unwrap().remove(&inode)
        };
        if retired.is_some() {
            self.profile.add("guest_writeback_detached_released", 1);
        }
        // A native FORGET may close an fd. Never run it under either registry.
        drop(retired);
    }

    fn prepare_detached_writeback(
        &self,
        ctx: Context,
        path: &Path,
    ) -> io::Result<Option<(u64, Arc<DetachedWritebackInode>)>> {
        let inode = {
            let nodes = self.nodes.lock().unwrap();
            let Some(&inode) = nodes.by_path.get(path) else {
                return Ok(None);
            };
            if !nodes.legacy_lookup_refs.contains(&inode)
                && nodes.lookup_refs.get(&inode).copied().unwrap_or(0) == 0
            {
                return Ok(None);
            }
            inode
        };
        let layer = self.layer(path)?;
        let entry = self.inner_entry(layer, path, ctx)?;
        let reference = DirectoryReference {
            fs: self.layers[layer.0].clone(),
            inode: entry.inode,
        };
        if entry.attr.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Ok(None);
        }
        let mut projected = entry.attr;
        self.backing_attributes(&self.roots[layer.0].join(path), &mut projected)?;
        let object = if layer.0 == 0 {
            self.layers[0].preserve_inode(entry.inode)?;
            DetachedWritebackInode::Upper {
                reference,
                projected,
                virtual_mode: projected.st_mode != entry.attr.st_mode,
            }
        } else {
            let mut attr = projected;
            attr.st_ino = inode as _;
            attr.st_nlink = attr.st_nlink.saturating_sub(1);
            DetachedWritebackInode::Lower {
                reference,
                layer,
                path: path.to_path_buf(),
                attr: Mutex::new(attr),
            }
        };
        Ok(Some((inode, Arc::new(object))))
    }

    fn commit_detached_writeback(&self, candidate: Option<(u64, Arc<DetachedWritebackInode>)>) {
        let Some((inode, object)) = candidate else {
            return;
        };
        // FORGET can run while the namespace mutation is in progress. Check
        // its final count atomically with publishing the retained identity.
        let nodes = self.nodes.lock().unwrap();
        if !nodes.by_inode.contains_key(&inode)
            && (nodes.legacy_lookup_refs.contains(&inode)
                || nodes.lookup_refs.get(&inode).copied().unwrap_or(0) != 0)
        {
            self.detached_writeback
                .lock()
                .unwrap()
                .insert(inode, object);
            self.profile.add("guest_writeback_detached_retained", 1);
        }
    }

    fn detached_attributes(
        &self,
        ctx: Context,
        inode: u64,
    ) -> io::Result<Option<(bindings::stat64, Duration)>> {
        let object = self.detached_writeback.lock().unwrap().get(&inode).cloned();
        let Some(object) = object else {
            return Ok(None);
        };
        let (mut attr, timeout) = match &*object {
            DetachedWritebackInode::Upper {
                reference,
                projected,
                virtual_mode,
            } => {
                let (mut attr, timeout) = reference.fs.getattr(ctx, reference.inode, None)?;
                if *virtual_mode {
                    attr.st_mode = projected.st_mode;
                }
                attr.st_uid = projected.st_uid;
                attr.st_gid = projected.st_gid;
                attr.st_rdev = projected.st_rdev;
                (attr, timeout)
            }
            DetachedWritebackInode::Lower { attr, .. } => (*attr.lock().unwrap(), TTL),
        };
        attr.st_ino = inode as _;
        Ok(Some((attr, timeout)))
    }

    fn remove_path(&self, prefix: &Path) {
        let mut nodes = self.nodes.lock().unwrap();
        let paths = nodes
            .ordered_paths
            .range::<Path, _>((std::ops::Bound::Included(prefix), std::ops::Bound::Unbounded))
            .take_while(|path| path.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>();
        self.profile.add("nodes_removed", paths.len() as u64);
        for path in paths {
            nodes.remove_path(&path);
        }
    }

    fn remap_path(&self, old: &Path, new: &Path) {
        let mut nodes = self.nodes.lock().unwrap();
        let changes = nodes
            .ordered_paths
            .range::<Path, _>((std::ops::Bound::Included(old), std::ops::Bound::Unbounded))
            .take_while(|path| path.starts_with(old))
            .map(|path| {
                let inode = nodes.by_path[path];
                let suffix = path.strip_prefix(old).unwrap();
                let replacement = if suffix.as_os_str().is_empty() {
                    new.to_path_buf()
                } else {
                    new.join(suffix)
                };
                (path.clone(), replacement, inode)
            })
            .collect::<Vec<_>>();
        self.profile.add("nodes_remapped", changes.len() as u64);
        for (old_path, _, inode) in &changes {
            nodes.ordered_paths.remove(old_path);
            nodes.by_path.remove(old_path);
            nodes.aliases.get_mut(inode).unwrap().remove(old_path);
        }
        for (_, new_path, inode) in changes {
            nodes.insert_path(new_path.clone(), inode);
            nodes.set_canonical(inode, &new_path);
        }
    }

    fn layer(&self, path: &Path) -> io::Result<Layer> {
        Ok(Layer(
            self.core
                .metadata_resolved(path)
                .map_err(linux_error)?
                .layer,
        ))
    }

    fn inner_entry(&self, layer: Layer, path: &Path, ctx: Context) -> io::Result<Entry> {
        self.inner_entry_with_parents(layer, path, ctx, &[])
    }

    fn cached_directory(
        &self,
        key: &(usize, PathBuf),
        identity: BackingIdentity,
    ) -> Option<Arc<DirectoryReference>> {
        let (reference, stale) = {
            let mut cache = self.directory_cache.lock().unwrap();
            cache.clock = cache.clock.saturating_add(1);
            let used = cache.clock;
            match cache.entries.get_mut(key) {
                Some(directory) if directory.identity == identity => {
                    directory.used = used;
                    (Some(directory.reference.clone()), None)
                }
                Some(_) => (None, cache.entries.remove(key)),
                None => (None, None),
            }
        };
        if stale.is_some() {
            self.profile.add("directory_cache_invalidations", 1);
        }
        // Native forget and close may take other locks; never run under the
        // directory-cache lock, including replacement and capacity eviction.
        drop(stale);
        reference
    }

    fn cache_directory(
        &self,
        key: (usize, PathBuf),
        identity: BackingIdentity,
        reference: Arc<DirectoryReference>,
    ) {
        let (replaced, evicted) = {
            let mut cache = self.directory_cache.lock().unwrap();
            cache.clock = cache.clock.saturating_add(1);
            let used = cache.clock;
            let replaced = cache.entries.insert(
                key,
                CachedDirectory {
                    identity,
                    reference,
                    used,
                },
            );
            let evicted = if cache.entries.len() > self.directory_cache_capacity {
                let oldest = cache
                    .entries
                    .iter()
                    .min_by_key(|(_, directory)| directory.used)
                    .map(|(key, _)| key.clone())
                    .expect("nonempty directory cache");
                cache.entries.remove(&oldest)
            } else {
                None
            };
            (replaced, evicted)
        };
        if evicted.is_some() {
            self.profile.add("directory_cache_evictions", 1);
        }
        drop((replaced, evicted));
    }

    // Native path resolution borrows ROOT_ID (getattr only); non-root entries
    // own a lookup reference that the caller must eventually forget.
    fn inner_entry_with_parents(
        &self,
        layer: Layer,
        path: &Path,
        ctx: Context,
        parents: &[BackingIdentity],
    ) -> io::Result<Entry> {
        match self.inner_lookup_with_parents(layer, path, ctx, parents, false)? {
            BackingLookup::Native(entry) => Ok(entry),
            #[cfg(target_os = "linux")]
            BackingLookup::RegularAttributes { .. } => Err(io::Error::from_raw_os_error(libc::EIO)),
        }
    }

    fn inner_lookup_with_parents(
        &self,
        layer: Layer,
        path: &Path,
        ctx: Context,
        parents: &[BackingIdentity],
        reply_attributes: bool,
    ) -> io::Result<BackingLookup> {
        let _span = self.profile.span("inner_inode");
        let fs = &self.layers[layer.0];
        let mut inode = fuse::ROOT_ID;
        let mut temporary_reference = false;
        let mut held_directory = None;
        let mut result = None;
        let mut prefix = PathBuf::new();
        #[cfg(not(target_os = "linux"))]
        let _ = reply_attributes;
        #[cfg(target_os = "linux")]
        let components = path.components().count();
        let cacheable = !parents.is_empty()
            && parents.len() + 1 == path.components().count()
            && parents
                .iter()
                .all(|id| cfg!(target_os = "macos") || id.mount_id.is_some());
        // Core freshly validated every physical ancestor. Keep a strong native
        // inode reference while using the deepest matching directory, without
        // holding the cache map lock across lookup, getattr or forget.
        let start = if cacheable {
            let key = (
                layer.0,
                path.parent().expect("validated parent count").to_path_buf(),
            );
            if let Some(reference) = self.cached_directory(&key, *parents.last().unwrap()) {
                inode = reference.inode;
                held_directory = Some(reference);
                self.profile.add("directory_cache_deep_hits", 1);
                parents.len()
            } else {
                0
            }
        } else {
            0
        };
        for (index, component) in path.components().enumerate().skip(start) {
            let key = if cacheable && index < parents.len() {
                prefix.push(component.as_os_str());
                Some((layer.0, prefix.clone()))
            } else {
                None
            };
            if let (Some(identity), Some(key)) = (parents.get(index), key.as_ref()) {
                if let Some(reference) = self.cached_directory(key, *identity) {
                    if temporary_reference {
                        fs.forget(ctx, inode, 1);
                    }
                    inode = reference.inode;
                    held_directory = Some(reference);
                    temporary_reference = false;
                    self.profile.add("directory_cache_hits", 1);
                    continue;
                }
                self.profile.add("directory_cache_misses", 1);
            }
            let name = CString::new(component.as_os_str().as_bytes())?;
            #[cfg(target_os = "linux")]
            if reply_attributes && index + 1 == components {
                let attributes = {
                    let _span = self.profile.span("backing_regular_attributes");
                    fs.regular_lookup_attributes(inode, &name)
                };
                match attributes {
                    Ok(Some((attr, attr_timeout, entry_timeout))) => {
                        if temporary_reference {
                            fs.forget(ctx, inode, 1);
                        }
                        drop(held_directory);
                        return Ok(BackingLookup::RegularAttributes {
                            attr,
                            attr_timeout,
                            entry_timeout,
                        });
                    }
                    Ok(None) => {} // Directory/symlink/replacement needs native lookup.
                    Err(error) => {
                        if temporary_reference {
                            fs.forget(ctx, inode, 1);
                        }
                        return Err(error);
                    }
                }
            }
            let entry = {
                let _span = self.profile.span("backing_lookup");
                fs.lookup(ctx, inode, &name)
            };
            if temporary_reference {
                fs.forget(ctx, inode, 1);
            }
            drop(held_directory.take()); // backing lookup no longer uses its parent
            let entry = entry?;
            inode = entry.inode;
            temporary_reference = inode != fuse::ROOT_ID;
            let matching_parent = parents.get(index).filter(|identity| {
                cacheable
                    && **identity
                        == BackingIdentity {
                            device: entry.attr.st_dev as _,
                            inode: entry.attr.st_ino as _,
                            mount_id: fs.lookup_mount_id(inode),
                        }
            });
            if let (Some(identity), Some(key)) = (matching_parent, key) {
                let reference = Arc::new(DirectoryReference {
                    fs: fs.clone(),
                    inode,
                });
                self.cache_directory(key, *identity, reference.clone());
                held_directory = Some(reference);
                temporary_reference = false; // ownership transferred to the Arc
            }
            result = Some(entry);
        }
        drop(held_directory);
        if let Some(entry) = result {
            return Ok(BackingLookup::Native(entry));
        }
        let (attr, timeout) = fs.getattr(ctx, fuse::ROOT_ID, None)?;
        Ok(BackingLookup::Native(Entry {
            inode: fuse::ROOT_ID,
            generation: 0,
            attr,
            attr_flags: 0,
            attr_timeout: timeout,
            entry_timeout: TTL,
        }))
    }

    fn inner_inode(&self, layer: Layer, path: &Path, ctx: Context) -> io::Result<u64> {
        Ok(self.inner_entry(layer, path, ctx)?.inode)
    }

    fn observed_inner(&self, ctx: Context, path: &Path) -> io::Result<(Layer, u64)> {
        let _io = self.fence_paths(&[path]);
        let backing = self
            .core
            .observe_read_for_backing_lookup(path)
            .map_err(linux_error)?;
        let layer = Layer(backing.entry.layer);
        let entry = self.inner_entry_with_parents(layer, path, ctx, &backing.parents)?;
        Ok((layer, entry.inode))
    }

    fn entry_on_backing(
        &self,
        ctx: Context,
        path: &Path,
        inode: u64,
        backing: &BackingResolution,
    ) -> io::Result<Entry> {
        let _span = self.profile.span("entry");
        let canonical = self.path(inode)?;
        if canonical != path {
            return self.entry(ctx, &canonical, inode);
        }
        let layer = Layer(backing.entry.layer);
        // Core still performs every namespace, alias and policy check. Its
        // path metadata is only a type hint: attributes must come from the
        // native parent's pinned FD, including after a host root replacement.
        let mut entry = match self.inner_lookup_with_parents(
            layer,
            path,
            ctx,
            &backing.parents,
            backing.entry.metadata.is_file(),
        )? {
            BackingLookup::Native(entry) => {
                if entry.inode != fuse::ROOT_ID {
                    self.layers[layer.0].forget(ctx, entry.inode, 1);
                }
                entry
            }
            #[cfg(target_os = "linux")]
            BackingLookup::RegularAttributes {
                attr,
                attr_timeout,
                entry_timeout,
            } => Entry {
                inode,
                generation: 0,
                attr,
                attr_flags: 0,
                attr_timeout,
                entry_timeout,
            },
        };
        self.backing_attributes(&backing.entry.resolved.path, &mut entry.attr)?;
        // Native mount boundaries belong to a backing layer, not this merged
        // namespace. Copy-up may replace that layer without replacing the object.
        entry.attr_flags &= !fuse::ATTR_SUBMOUNT;
        entry.inode = inode;
        entry.attr.st_ino = inode as _;
        Ok(entry)
    }

    fn entry(&self, ctx: Context, path: &Path, inode: u64) -> io::Result<Entry> {
        let backing = self
            .core
            .metadata_for_backing_lookup(path)
            .map_err(linux_error)?;
        self.entry_on_backing(ctx, path, inode, &backing)
    }

    // prepare_create already authorized this fresh object under the write guard.
    // Preserve virtual ownership while reusing its native creation attributes.
    fn created_entry(&self, path: PathBuf, mut entry: Entry) -> io::Result<Entry> {
        self.backing_attributes(&self.core.upper_path(&path), &mut entry.attr)?;
        entry.attr_flags &= !fuse::ATTR_SUBMOUNT;
        let inode = self.publish_created_inode(&path, &entry.attr);
        entry.inode = inode;
        entry.attr.st_ino = inode as _;
        Ok(entry)
    }

    fn backing_attributes(&self, path: &Path, attr: &mut bindings::stat64) -> io::Result<()> {
        let remote = backend::attributes(path).map_err(linux_error)?;
        if let Some(remote) = &remote {
            attr.st_mode = (remote.kind.mode() | u32::from(remote.perm)) as _;
            attr.st_uid = remote.uid;
            attr.st_gid = remote.gid;
            attr.st_nlink = remote.nlink as _;
            attr.st_size = remote.size as _;
            attr.st_blocks = remote.blocks as _;
            attr.st_rdev = remote.rdev as _;
            let (sec, nsec) = pvisor_overlay_core::sys::unix_timestamp(remote.atime);
            attr.st_atime = sec as _;
            attr.st_atime_nsec = nsec as _;
            let (sec, nsec) = pvisor_overlay_core::sys::unix_timestamp(remote.mtime);
            attr.st_mtime = sec as _;
            attr.st_mtime_nsec = nsec as _;
            let (sec, nsec) = pvisor_overlay_core::sys::unix_timestamp(remote.ctime);
            attr.st_ctime = sec as _;
            attr.st_ctime_nsec = nsec as _;
        }
        #[cfg(target_os = "linux")]
        if self.virtual_metadata && remote.is_none() {
            // Copy-up retains the source's virtual ownership when an unprivileged
            // host cannot chown the native upper. Native mode/size/times stay live.
            if let Ok(bytes) = pvisor_overlay_core::sys::get_xattr(
                path,
                OsStr::new("user.containers.override_stat"),
            ) {
                let identity = backend::UnixIdentity::parse(&bytes).map_err(linux_error)?;
                attr.st_uid = identity.uid;
                attr.st_gid = identity.gid;
                #[allow(clippy::unnecessary_cast)] // mode_t differs by platform
                let mode = if identity.mode & 0o170000 == 0 {
                    (attr.st_mode as u32 & 0o170000) | identity.mode
                } else {
                    identity.mode
                };
                attr.st_mode = mode as _;
            }
            if matches!(attr.st_mode & libc::S_IFMT, libc::S_IFSOCK | libc::S_IFLNK) {
                if let Some(catalog) = &self.special_metadata {
                    let file = super::snapshot::pin_inode(path)?;
                    if let Some(identity) = catalog.attributes(&file, *attr)? {
                        *attr = identity;
                    }
                }
            }
        }
        if remote.is_none() {
            // Virtual device nodes are placeholder regular files; project the
            // recorded type and numbers so the guest sees the device it
            // created. One attribute read per reply, ENODATA fast path.
            if let Some(node) = self.virtual_node(path)? {
                #[allow(clippy::useless_conversion)] // mode_t differs by platform
                let projected =
                    (u32::from(attr.st_mode) & !u32::from(libc::S_IFMT)) | node.mode_bits();
                // mode_t differs by platform; the narrowing store is exact.
                #[allow(clippy::unnecessary_cast)]
                let narrowed = projected as _;
                attr.st_mode = narrowed;
                attr.st_rdev = node.rdev() as _;
            }
        }
        Ok(())
    }

    fn rejects_native_acl(&self, _name: &[u8]) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.virtual_metadata && super::linux::fs_utils::is_posix_acl_xattr(_name)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[cfg(target_os = "linux")]
    fn store_private_identity(&self, path: &Path, attr: &bindings::stat64) -> io::Result<()> {
        if matches!(attr.st_mode & libc::S_IFMT, libc::S_IFSOCK | libc::S_IFLNK) {
            // Native symlinks and older host kernels' sockets reject user xattrs.
            // Never follow a link or chown a host inode to emulate guest ownership.
            // Persist the guest identity under Core's reserved
            // whiteout namespace, keyed by pinned device/inode/birth time.
            let file = super::snapshot::pin_inode(path)?;
            self.special_metadata
                .as_ref()
                .ok_or_else(|| io::Error::other("private inode catalog missing"))?
                .update(&file, *attr, |stored| {
                    stored.st_uid = attr.st_uid;
                    stored.st_gid = attr.st_gid;
                    stored.st_mode = attr.st_mode;
                    Ok(())
                })?;
            Ok(())
        } else {
            let identity = format!("{}:{}:0{:o}", attr.st_uid, attr.st_gid, attr.st_mode);
            pvisor_overlay_core::sys::set_xattr(
                path,
                OsStr::new("user.containers.override_stat"),
                identity.as_bytes(),
                0,
            )
        }
    }

    fn clear_directory_cache(&self) {
        let entries = std::mem::take(&mut self.directory_cache.lock().unwrap().entries);
        drop(entries); // final directory references release outside the map lock
    }

    pub(super) fn configure_directory_names_cache(&mut self, requested: bool) {
        // Unlike a read-only mount, this promise includes physical ancestors
        // and aliases. Mutable/lazy projections never qualify.
        self.directory_names_cache_enabled = requested && self.physical_lowers_immutable();
        self.profile.add(
            "directory_names_cache_enabled",
            u64::from(self.directory_names_cache_enabled),
        );
    }

    pub(super) fn configure_prepared_copy_up(&mut self, requested: bool) {
        self.prepared_copy_up_enabled = requested;
        self.profile
            .add("prepared_copy_up_enabled", u64::from(requested));
    }

    pub(super) fn configure_logical_directory_cache(
        &mut self,
        requested: bool,
        restoring: bool,
    ) -> io::Result<()> {
        if requested && restoring {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "logical directory cache does not support restore",
            ));
        }
        let mut leases = HashMap::new();
        // Local OPEN must not bypass a live target's first-read observation.
        // First version covers image/rootfs views with no apply journal only.
        let mut eligible = requested
            && self.snapshot_config.preimage_dir.is_none()
            && self.snapshot_config.apply_target.is_none()
            && self.snapshot_config.baseline_lower.is_none();
        if eligible {
            for (index, root) in self.roots.iter().skip(1).enumerate() {
                if self.snapshot_config.lower_mutability.get(index)
                    == Some(&pvisor_overlay_core::LayerMutability::Immutable)
                {
                    continue;
                }
                match backend::stable_namespace(root)? {
                    Some(lease) => {
                        leases.insert(index + 1, lease);
                    }
                    None => {
                        eligible = false;
                        break;
                    }
                }
            }
        }
        // No physical Core/native/data-cache qualification is changed.
        self.logical_directory_cache_enabled = eligible && !leases.is_empty();
        if self.logical_directory_cache_enabled {
            self.stable_namespace_leases = leases;
        }
        self.profile.add(
            "logical_directory_cache_enabled",
            u64::from(self.logical_directory_cache_enabled),
        );
        Ok(())
    }

    fn physical_lowers_immutable(&self) -> bool {
        !self.snapshot_config.lower_mutability.is_empty()
            && self
                .snapshot_config
                .lower_mutability
                .iter()
                .all(|m| *m == pvisor_overlay_core::LayerMutability::Immutable)
    }

    pub(super) fn configure_logical_data_cache(&mut self, requested: bool, per_layer: bool) {
        let eligible = requested
            && cfg!(target_os = "linux")
            && !self.host_writeback
            && !self.new_session_writeback;
        if eligible
            && per_layer
            && self.snapshot_config.semantics == passthrough::PermissionSemantics::LinuxComplete
        {
            // A data receipt still requires a normal, journal-observed OPEN. It needs only
            // this layer's pinned content provider, not a lease on every name in the mount.
            for (layer, root) in self.roots.iter().enumerate().skip(1) {
                let std::collections::hash_map::Entry::Vacant(slot) =
                    self.stable_namespace_leases.entry(layer)
                else {
                    continue;
                };
                if let Ok(Some(lease)) = backend::stable_namespace(root) {
                    slot.insert(lease);
                }
            }
        }
        self.logical_data_cache = eligible
            && !self.stable_namespace_leases.is_empty()
            && (per_layer || self.logical_directory_cache_enabled);
        self.profile.add(
            "logical_data_cache_enabled",
            u64::from(self.logical_data_cache),
        );
    }

    // The caller holds read_operation through handle publication. A writer
    // cannot invalidate and then race a stale insertion into the cache: the
    // exclusive admission still excludes this publication, and a sharded
    // create-family admission invalidates at both admission and release, so
    // a publication that overlapped one cannot install its listing.
    fn directory_names(&self, path: &Path) -> io::Result<DirectoryNames> {
        let mut publication_version = None;
        if self.directory_names_cache_enabled {
            let cache = self
                .directory_names_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = cache.entry.as_ref() {
                if cached.path == path {
                    self.profile.add("directory_names_cache_hits", 1);
                    return Ok(DirectoryNames {
                        path: path.to_owned(),
                        names: cached.names.clone(),
                        types: cached.types.clone(),
                    });
                }
            }
            publication_version = Some(cache.version);
            self.profile.add("directory_names_cache_misses", 1);
        }
        let (names, types): (Vec<Vec<u8>>, Vec<u32>) = self
            .core
            .directory_candidates(path)
            .map_err(linux_error)?
            .into_iter()
            .map(|(name, type_)| (name.as_bytes().to_vec(), type_))
            .unzip();
        let mut types = types;
        for (name, type_) in names.iter().zip(types.iter_mut()) {
            // Virtual device placeholders are physical regular files; plain
            // readdir reports their projected type from the private record.
            if *type_ == libc::DT_REG as u32 {
                if let Some(node) = self.virtual_node(
                    &self
                        .core
                        .upper_path(&path.join(OsStr::from_bytes(name.as_slice()))),
                )? {
                    *type_ = if node.block {
                        libc::DT_BLK as u32
                    } else {
                        libc::DT_CHR as u32
                    };
                }
            }
        }
        let snapshot = DirectoryNames {
            path: path.to_owned(),
            names: Arc::new(names),
            types: Arc::new(types),
        };
        if let Some(expected) = publication_version {
            let bytes = snapshot.retained_bytes();
            if bytes <= MAX_DIRECTORY_NAMES_BYTES {
                let mut cache = self
                    .directory_names_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cache.version == expected {
                    cache.entry = Some(DirectoryNames {
                        path: snapshot.path.clone(),
                        names: snapshot.names.clone(),
                        types: snapshot.types.clone(),
                    });
                } else {
                    // A create-family admission overlapped this build; the
                    // snapshot may predate its host effects, so only the
                    // uncached value goes out.
                    self.profile.add("directory_names_cache_discarded", 1);
                }
            } else {
                self.profile.add("directory_names_cache_oversize", 1);
            }
        }
        Ok(snapshot)
    }

    fn private_create_context(&self, ctx: Context) -> Context {
        #[cfg(target_os = "linux")]
        if self.virtual_metadata {
            // Guest VFS has authorized this request using the virtual owner and
            // mode. Native uid/gid zero means "retain the invoking host user"
            // in passthrough, not host root. Record the original guest identity
            // separately instead of attempting an unmapped host setuid/setgid.
            return Context {
                uid: 0,
                gid: 0,
                ..ctx
            };
        }
        ctx
    }

    // Caller excludes concurrent virtual metadata changes with write_operation.
    // Use the retained native inode, never its potentially replaced old path.
    #[cfg(target_os = "linux")]
    fn clear_virtual_privileges(&self, ctx: Context, layer: Layer, inode: u64) -> io::Result<()> {
        if !self.virtual_metadata || layer.0 != 0 {
            return Ok(());
        }
        let fs = &self.layers[layer.0];
        let name = c"user.containers.override_stat";
        let bytes = match fs.getxattr(ctx, inode, name, 128) {
            Ok(GetxattrReply::Value(bytes)) => bytes,
            Err(error) if error.raw_os_error() == Some(libc::ENODATA) => return Ok(()),
            Err(error) => return Err(error),
            _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
        };
        let mut identity = backend::UnixIdentity::parse(&bytes).map_err(linux_error)?;
        if identity.mode & (libc::S_ISUID | libc::S_ISGID) == 0 {
            return Ok(());
        }
        identity.mode &= !(libc::S_ISUID | libc::S_ISGID);
        let value = format!("{}:{}:0{:o}", identity.uid, identity.gid, identity.mode);
        fs.setxattr(ctx, inode, name, value.as_bytes(), 0)
    }

    fn writable_inner(&self, ctx: Context, path: &Path) -> io::Result<u64> {
        let _io = self.fence_paths(&[path]);
        // OverlayCore reports host errno; passthrough already reports Linux
        // errno. Convert only at the core boundary, never the whole request.
        self.core.copy_up(path).map_err(linux_error)?;
        self.writable_inner_settled(ctx, path)
    }

    /// Passthrough resolution for a path whose fence drained and copy-up
    /// settled earlier in the same exclusive admission: only the inner inode
    /// and the regular-file upper binding remain. Re-fencing and re-copying
    /// would repeat identical host work for every metadata-only setattr.
    fn writable_inner_settled(&self, ctx: Context, path: &Path) -> io::Result<u64> {
        let entry = self.inner_entry(Layer(0), path, ctx)?;
        if entry.attr.st_mode & libc::S_IFMT == libc::S_IFREG {
            let inode = self.nodes.lock().unwrap().by_path.get(path).copied();
            if let Some(inode) = inode {
                self.bind_upper(path, inode, &entry.attr);
            }
        }
        Ok(entry.inode)
    }

    fn upper_parent(&self, ctx: Context, path: &Path) -> io::Result<(u64, CString)> {
        self.core
            .prepare_create(path)
            .inspect_err(|error| {
                if std::env::var("PVISOR_FS_PROFILE").as_deref() == Ok("1") {
                    log::error!("overlay create preparation failed: {error}");
                }
            })
            .map_err(linux_error)?;
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Ok((
            self.inner_inode(Layer(0), parent, ctx)?,
            CString::new(name.as_bytes())?,
        ))
    }

    // Complete mandatory type metadata in a reserved, guest-invisible name.
    // The native file/temporary owner needs no passthrough handle or lookup ref.
    fn prepare_guest_whiteout(&self) -> io::Result<tempfile::TempPath> {
        let file = tempfile::Builder::new()
            .prefix(".wh..pvisor-node-")
            .tempfile_in(self.core.upper())
            .map_err(linux_error)?;
        #[cfg(test)]
        virtual_node_fault().map_err(linux_error)?;
        pvisor_overlay_core::sys::set_xattr(
            file.path(),
            OsStr::new(pvisor_overlay_core::VIRTUAL_NODE_XATTR),
            VirtualNode {
                block: false,
                major: 0,
                minor: 0,
            }
            .encode()
            .as_bytes(),
            0,
        )
        .map_err(linux_error)?;
        Ok(file.into_temp_path())
    }

    fn create_guest_whiteout(&self, ctx: Context, path: &Path) -> io::Result<Entry> {
        let prepared = self.prepare_guest_whiteout()?;
        self.core
            .create_guest_whiteout(path, &prepared)
            .map_err(linux_error)?;
        drop(prepared);
        let created = self.inner_entry(Layer(0), path, ctx)?;
        self.layers[0].forget(ctx, created.inode, 1);
        self.created_entry(path.to_path_buf(), created)
    }

    /// The virtual device recorded at `path`, if any.
    fn virtual_node(&self, path: &Path) -> io::Result<Option<VirtualNode>> {
        let bytes = match pvisor_overlay_core::sys::get_xattr(
            path,
            OsStr::new(pvisor_overlay_core::VIRTUAL_NODE_XATTR),
        ) {
            Ok(bytes) => bytes,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) =>
            {
                return Ok(None);
            }
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(libc::ENOATTR) => return Ok(None),
            // Native lower metadata remains stat-able without read access;
            // managed upper placeholders must never silently lose their type.
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && !path.starts_with(self.core.upper()) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(linux_error(error)),
        };
        VirtualNode::decode(&bytes)
            .map(Some)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))
    }

    fn allocate_handle(&self, handle: Handle) -> u64 {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles.lock().unwrap().insert(id, handle);
        id
    }

    fn with_file_handle<T>(
        &self,
        id: u64,
        f: impl FnOnce(&PassthroughFs, &FileHandle) -> io::Result<T>,
    ) -> io::Result<T> {
        // RELEASE shares the namespace read guard with metadata queries.
        // Admit the whole callback so it cannot lose its native mapping while
        // GETATTR or LSEEK is still using the opened object.
        let lease = self.file_io_lease(id)?;
        f(&self.layers[lease.handle.layer.0], &lease.handle)
    }

    fn file_io_lease(&self, id: u64) -> io::Result<FileIoLease> {
        loop {
            let handles = self.handles.lock().unwrap();
            let handle = match handles.get(&id) {
                Some(Handle::File(handle)) => handle.clone(),
                _ => return Err(io::Error::from_raw_os_error(libc::EBADF)),
            };
            let mut state = self.io_activity.state.lock().unwrap();
            if state.global != 0 || state.blocked.contains_key(&id) {
                drop(handles);
                // Wait without the operation or handle-map lock; after the
                // fence opens, revalidate the handle and its native mapping.
                state = self.io_activity.ready.wait(state).unwrap();
                drop(state);
                continue;
            }
            let native = self.layers[handle.layer.0].lease_handle(handle.inode, handle.handle)?;
            *state.active.entry(id).or_default() += 1;
            return Ok(FileIoLease {
                id,
                native,
                handle,
                activity: self.io_activity.clone(),
            });
        }
    }

    fn dtype(mode: u32) -> u32 {
        // POSIX file type occupies bits 12..15; FUSE d_type uses bits 0..3.
        (mode >> 12) & 0xf
    }
    fn open_native_for_reply(
        &self,
        ctx: Context,
        inode: u64,
        kill_priv: bool,
        flags: u32,
        share_data: bool,
    ) -> io::Result<NativeOpenReply> {
        let _span = self.profile.span("open");
        let native_flags = core_open_flags(flags);
        let writing = FilesystemService::is_write_open(native_flags);
        // Read-only opens observe a stable namespace and insert handles under
        // their own mutex; they need not exclude independent backing reads.
        // Privilege changes, copy-up and every writable open remain exclusive.
        let readonly = !writing && !kill_priv;
        // Declaration order keeps admission through receipt cancellation:
        // namespace guard drops first, prepared receipts next, admission last.
        let _mutation = if !readonly && self.prepared_copy_up_enabled {
            Some(
                self.mutation_lock
                    .lock()
                    .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
            )
        } else {
            None
        };
        let _prepared = if writing && self.prepared_copy_up_enabled {
            let path = self.path(inode).ok();
            let source = path.as_deref().and_then(|path| {
                self.core
                    .metadata_resolved(path)
                    .ok()
                    .filter(|entry| !entry.resolved.is_upper && entry.metadata.is_file())
                    .map(|_| path)
            });
            match source {
                Some(path) => {
                    let copies = self
                        .core
                        .prepare_copy_ups(&[path.to_owned()], native_flags & libc::O_TRUNC != 0)
                        .map_err(linux_error)?;
                    Some(
                        self.core
                            .use_prepared_copy_ups(copies)
                            .map_err(linux_error)?,
                    )
                }
                None => None, // original OPEN owns absent/nonregular/error handling
            }
        } else {
            None
        };
        let _read_operation = if readonly {
            Some(self.read_operation()?)
        } else {
            None
        };
        let _write_operation = if readonly {
            None
        } else if self.prepared_copy_up_enabled {
            Some(self.write_namespace_operation()?)
        } else {
            Some(self.write_operation()?)
        };
        let path = match self.path(inode) {
            Ok(path) => path,
            Err(error) => {
                let retained = self.detached_writeback.lock().unwrap().get(&inode).cloned();
                let Some(object) = retained else {
                    return Err(error);
                };
                let (reference, layer, path) = match &*object {
                    DetachedWritebackInode::Upper { reference, .. } => {
                        (reference, Layer(0), Path::new(""))
                    }
                    DetachedWritebackInode::Lower {
                        reference,
                        layer,
                        path,
                        ..
                    } if readonly => (reference, *layer, path.as_path()),
                    _ => return Err(error),
                };
                reference.fs.retain_inode(reference.inode)?;
                let opened = reference.fs.open(ctx, reference.inode, kill_priv, flags);
                let (native_handle, mut options) = match opened {
                    Ok((Some(handle), options)) => (handle, options),
                    result => {
                        reference.fs.forget(ctx, reference.inode, 1);
                        return Err(result
                            .err()
                            .unwrap_or_else(|| io::Error::from_raw_os_error(libc::EIO)));
                    }
                };
                if readonly && layer.0 != 0 {
                    options |= OpenOptions::PVISOR_HANDLE_CACHE;
                }
                if self.writeback_active.load(Ordering::Relaxed) {
                    options |= if layer.0 == 0 {
                        OpenOptions::KEEP_CACHE
                    } else {
                        OpenOptions::PVISOR_LOWER
                    };
                }
                let handle = self.allocate_handle(Handle::File(Arc::new(FileHandle {
                    overlay_inode: inode,
                    layer,
                    inode: reference.inode,
                    handle: native_handle,
                    relative_path: path.as_os_str().as_bytes().to_vec(),
                })));
                return Ok(NativeOpenReply {
                    reply: OpenReply::new(Some(handle), options),
                    #[cfg(target_os = "linux")]
                    data_identity: None,
                });
            }
        };
        let _io = (!readonly).then(|| self.fence_paths(&[&path]));
        let (layer, inner, immutable_regular, logical_regular, lower_file) = match self
            .core
            .prepare_open_for_backing_lookup(&path, native_flags)
            .map_err(linux_error)?
        {
            OpenBacking::Writable(_) => {
                self.preserve_other_aliases(&path)?;
                let entry = self.inner_entry(Layer(0), &path, ctx)?;
                self.bind_upper(&path, inode, &entry.attr);
                (Layer(0), entry.inode, false, false, false)
            }
            OpenBacking::ReadOnly(backing) => {
                let layer = Layer(backing.entry.layer);
                let immutable_regular = backing.entry.metadata.is_file()
                    && layer.0.checked_sub(1).is_some_and(|index| {
                        self.snapshot_config.lower_mutability.get(index)
                            == Some(&pvisor_overlay_core::LayerMutability::Immutable)
                    });
                let inner = self
                    .inner_entry_with_parents(layer, &path, ctx, &backing.parents)?
                    .inode;
                let logical_regular = self.logical_data_cache
                    && backing.entry.metadata.is_file()
                    && self.stable_namespace_leases.contains_key(&layer.0);
                (
                    layer,
                    inner,
                    immutable_regular,
                    logical_regular,
                    layer.0 != 0 && backing.entry.metadata.is_file(),
                )
            }
        };
        #[cfg(target_os = "linux")]
        if kill_priv {
            if let Err(error) = self.clear_virtual_privileges(ctx, layer, inner) {
                if inner != fuse::ROOT_ID {
                    self.layers[layer.0].forget(ctx, inner, 1);
                }
                return Err(error);
            }
        }
        let opened = self.layers[layer.0].open(ctx, inner, kill_priv, flags);
        let (handle, mut options) = match opened {
            Ok((Some(handle), options)) => (handle, options),
            result => {
                if inner != fuse::ROOT_ID {
                    self.layers[layer.0].forget(ctx, inner, 1);
                }
                return match result {
                    Err(error) => Err(error),
                    _ => Err(io::Error::from_raw_os_error(libc::EIO)),
                };
            }
        };
        // Keep OPEN's policy, baseline observation and native descriptor
        // checks. A writable/copy-up open must invalidate the merged inode's
        // old lower pages rather than reusing this read-only optimization.
        if self.immutable_data_cache && readonly && immutable_regular {
            options |= OpenOptions::KEEP_CACHE;
        }
        if readonly && lower_file {
            options |= OpenOptions::PVISOR_HANDLE_CACHE;
        }
        // The guest owns upper writes; reopening must not launder its dirty
        // pages one at a time through cache invalidation.
        if layer.0 == 0 && self.writeback_active.load(Ordering::Relaxed) {
            options |= OpenOptions::KEEP_CACHE;
        }
        if layer.0 != 0 && readonly && self.writeback_active.load(Ordering::Relaxed) {
            options |= OpenOptions::PVISOR_LOWER;
        }
        #[cfg(target_os = "linux")]
        let want_flush = self.readonly_flush_elision_active.load(Ordering::Relaxed)
            && readonly
            && (immutable_regular || (layer.0 == 0 && self.has_private_stage()));
        #[cfg(target_os = "linux")]
        if !share_data
            && want_flush
            && self.layers[layer.0].readonly_local_flush_eligible_profiled(
                inner,
                handle,
                &self.profile,
            )
        {
            options |= OpenOptions::PVISOR_LOCAL_FLUSH;
            self.profile.add("readonly_flush_elision_open_flags", 1);
        }
        if self.lower_data_cache_active.load(Ordering::Relaxed)
            && readonly
            && !options.contains(OpenOptions::DIRECT_IO)
            && (logical_regular
                || (immutable_regular
                    && matches!(
                        backend::attributes(&self.roots[layer.0].join(&path)),
                        Ok(None)
                    )))
        {
            options |= OpenOptions::PVISOR_DATA_OBJECT;
        }
        let id = self.allocate_handle(Handle::File(Arc::new(FileHandle {
            overlay_inode: inode,
            layer,
            inode: inner,
            handle,
            relative_path: path.as_os_str().as_bytes().to_vec(),
        })));
        let reply = OpenReply::new(Some(id), options);
        #[cfg(target_os = "linux")]
        let mut reply = reply;
        #[cfg(target_os = "linux")]
        let mut data_identity = None;
        #[cfg(target_os = "linux")]
        if share_data {
            let local_flush = if reply.allows_data_object(true) {
                let qualification = self.layers[layer.0].qualify_readonly_open(
                    inner,
                    handle,
                    want_flush,
                    &self.profile,
                );
                data_identity = Some(qualification.data_identity);
                qualification.local_flush
            } else {
                want_flush
                    && self.layers[layer.0].readonly_local_flush_eligible_profiled(
                        inner,
                        handle,
                        &self.profile,
                    )
            };
            if local_flush {
                reply.options |= OpenOptions::PVISOR_LOCAL_FLUSH;
                self.profile.add("readonly_flush_elision_open_flags", 1);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = share_data;
        Ok(NativeOpenReply {
            reply,
            #[cfg(target_os = "linux")]
            data_identity,
        })
    }

    #[cfg(target_os = "linux")]
    fn lower_data_object_with_identity(
        &self,
        inode: u64,
        handle: u64,
        qualification: Option<Option<passthrough::LowerDataIdentity>>,
    ) -> Option<LowerDataObject> {
        if !self.lower_data_cache_active.load(Ordering::Relaxed) {
            return None;
        }
        let receipt = (|| {
            let lease = self.file_io_lease(handle).ok()?;
            let h = &lease.handle;
            if h.overlay_inode != inode || h.layer.0 == 0 {
                return None;
            }
            let logical =
                self.logical_data_cache && self.stable_namespace_leases.contains_key(&h.layer.0);
            if !logical
                && h.layer
                    .0
                    .checked_sub(1)
                    .and_then(|i| self.snapshot_config.lower_mutability.get(i))
                    != Some(&pvisor_overlay_core::LayerMutability::Immutable)
            {
                return None;
            }
            // Remote-content projections are not identified by the native
            // placeholder's physical inode. Unrelated virtual files do not
            // affect this selected entry's qualification.
            let physical = self.roots[h.layer.0].join(OsStr::from_bytes(&h.relative_path));
            if !logical && !matches!(backend::attributes(&physical), Ok(None)) {
                return None;
            }
            let key = if logical {
                let pinned = self.stable_namespace_leases.get(&h.layer.0)?;
                let content = pinned
                    .content_identity(Path::new(OsStr::from_bytes(&h.relative_path)))
                    .ok()??;
                if !self.layers[h.layer.0].logical_data_fd_eligible(
                    &lease.native,
                    content.size,
                    &self.profile,
                ) {
                    return None;
                }
                LowerDataKey::Logical {
                    layer: h.layer.0,
                    object: content.object,
                    size: content.size,
                }
            } else {
                let identity = match qualification {
                    Some(identity) => {
                        self.profile.add("open_qualification_receipt_hits", 1);
                        identity?
                    }
                    None => {
                        self.profile.add("open_qualification_receipt_misses", 1);
                        self.layers[h.layer.0].lower_data_identity_profiled(
                            h.inode,
                            h.handle,
                            &self.profile,
                        )?
                    }
                };
                LowerDataKey::Native((
                    h.layer.0,
                    identity.dev,
                    identity.ino,
                    identity.mount_id,
                    identity.size,
                ))
            };
            match self.lower_data_objects.lock().unwrap().register(key) {
                Some((receipt, registered)) => {
                    self.profile.add(
                        if registered {
                            "lower_data_cache_object_registrations"
                        } else {
                            "lower_data_cache_object_reuses"
                        },
                        1,
                    );
                    Some(receipt)
                }
                None => {
                    self.profile.add("lower_data_cache_capacity_rejections", 1);
                    None
                }
            }
        })();
        if receipt.is_none() {
            self.profile.add("lower_data_cache_object_rejections", 1);
        } else {
            self.profile.add("lower_data_cache_open_flags", 1);
        }
        receipt
    }
}

impl FileSystem for OverlayFs {
    fn diagnostic_profiles(&self) -> Vec<pvisor_overlay_core::profile::ProfileReport> {
        self.profile
            .report()
            .into_iter()
            .chain(self.core.profile_report())
            .collect()
    }

    fn supports_directory_image(&self) -> bool {
        self.physical_lowers_immutable() || self.logical_directory_cache_enabled
    }

    fn capture_state(&self) -> io::Result<super::snapshot::FsSnapshot> {
        if self.logical_directory_cache_enabled {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "logical directory cache leases cannot be captured",
            ));
        }
        if self.lower_data_cache_seen.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshots of owners that negotiated lower-data-object sessions are unsupported",
            ));
        }

        if self.readonly_flush_elision_active.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshots of negotiated read-only flush-elision sessions are unsupported",
            ));
        }
        let _operation = self.write_operation().unwrap();
        if self.negative_entry_cache_seen.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshots after cacheable negative-entry replies are unsupported",
            ));
        }
        let _io = self.io_activity.fence(Vec::new(), true);
        _io.drain();
        self.drain_buffered_writes()?;
        if !self.detached_writeback.lock().unwrap().is_empty() {
            return Err(super::snapshot::unsupported(
                "detached guest-writeback identities must reach FORGET before snapshot",
            ));
        }
        self.core.sync_preimages()?;
        let mut lazy_lower_bindings = Vec::new();
        for (index, root) in self.roots.iter().skip(1).enumerate() {
            if self.snapshot_config.lower_mutability.get(index)
                == Some(&pvisor_overlay_core::LayerMutability::Immutable)
            {
                if let Some(binding) = backend::snapshot_binding(root)? {
                    lazy_lower_bindings.push((index, binding));
                    continue;
                }
            }
            backend::materialize_tree(root)?;
        }
        self.clear_directory_cache();
        self.profile.emit_checkpoint();
        self.core.emit_profile_checkpoint();
        let hard_links = self.core.capture_hard_links()?;
        let sources = self
            .core
            .capture_hard_link_sources()?
            .into_iter()
            .map(|(dev, ino, path)| ((dev, ino), path))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut hard_link_origins = Vec::new();
        let mut missing = std::collections::BTreeSet::new();
        for (dev, ino, _) in &hard_links {
            let Some(path) = sources.get(&(*dev, *ino)) else {
                missing.insert((*dev, *ino));
                continue;
            };
            let (layer, root) = self
                .roots
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, root)| path.starts_with(root))
                .ok_or_else(|| super::snapshot::invalid("hard-link source escaped lower"))?;
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(path)?;
            if !metadata.is_file()
                || metadata.nlink() < 2
                || (metadata.dev(), metadata.ino()) != (*dev, *ino)
            {
                return Err(super::snapshot::invalid("hard-link source changed"));
            }
            hard_link_origins.push((
                *dev,
                *ino,
                layer,
                path.strip_prefix(root)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec(),
            ));
        }
        // Legacy snapshots lack origin hints. Preserve their existing full-copy
        // capture semantics; new captures/restores use copy-up-time hints above.
        for (layer, root) in self.roots.iter().enumerate().skip(1) {
            use std::os::unix::fs::MetadataExt;
            let mut directories = vec![root.clone()];
            while !missing.is_empty() && !directories.is_empty() {
                for entry in std::fs::read_dir(directories.pop().unwrap())? {
                    let path = entry?.path();
                    let metadata = std::fs::symlink_metadata(&path)?;
                    if missing.is_empty() {
                        break;
                    }
                    if metadata.is_dir() {
                        directories.push(path);
                    } else if metadata.is_file()
                        && missing.remove(&(metadata.dev(), metadata.ino()))
                    {
                        hard_link_origins.push((
                            metadata.dev(),
                            metadata.ino(),
                            layer,
                            path.strip_prefix(root)
                                .map_err(|_| {
                                    super::snapshot::invalid("hard-link origin escaped lower")
                                })?
                                .as_os_str()
                                .as_bytes()
                                .to_vec(),
                        ));
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Err(super::snapshot::unsupported(
                "overlay hard-link source is no longer owned",
            ));
        }
        let (saved_nodes, node_aliases, lookup_refs, legacy_lookup_refs) = {
            let nodes = self.nodes.lock().unwrap();
            if nodes
                .lookup_refs
                .keys()
                .chain(nodes.legacy_lookup_refs.iter())
                .any(|inode| !nodes.by_inode.contains_key(inode))
            {
                return Err(super::snapshot::unsupported(
                    "unlinked guest lookup identities must reach FORGET before snapshot",
                ));
            }
            (
                nodes
                    .by_inode
                    .iter()
                    .map(|(inode, path)| (*inode, path.as_os_str().as_bytes().to_vec()))
                    .collect(),
                nodes
                    .by_path
                    .iter()
                    .filter(|(path, inode)| nodes.by_inode.get(inode) != Some(path))
                    .map(|(path, inode)| (*inode, path.as_os_str().as_bytes().to_vec()))
                    .collect(),
                Some({
                    nodes
                        .lookup_refs
                        .iter()
                        .map(|(inode, count)| (*inode, *count))
                        .collect()
                }),
                nodes.legacy_lookup_refs.iter().copied().collect(),
            )
        };
        let mut fork_path_index = Vec::new();
        if fork_path_index_enabled() && self.roots.len() == 2 && lazy_lower_bindings.len() == 1 {
            let nodes = self.nodes.lock().unwrap();
            let copied: BTreeSet<_> = hard_links.iter().map(|(d, i, _)| (*d, *i)).collect();
            for (&inode, aliases) in &nodes.aliases {
                if aliases.len() != 1 {
                    continue;
                }
                let path = aliases.first().unwrap();
                let Ok(Some(backing)) = self.core.metadata_for_backing_lookup_optional(path) else {
                    continue;
                };
                let meta = &backing.entry.metadata;
                if backing.entry.layer == 1
                    && (meta.is_file() || meta.is_dir())
                    && !copied.contains(&(meta.dev(), meta.ino()))
                {
                    fork_path_index.push(ForkPathIdentity {
                        inode,
                        device: meta.dev(),
                        native_inode: meta.ino(),
                        regular: meta.is_file(),
                    });
                }
            }
        }
        let mut layers = self
            .layers
            .iter()
            .map(|layer| layer.capture_state())
            .collect::<io::Result<Vec<_>>>()?;
        for (index, binding) in &lazy_lower_bindings {
            layers[index + 1].bind_lazy_projection(&self.roots[index + 1], binding, true)?;
        }
        Ok(super::snapshot::FsSnapshot::Overlay(Box::new(
            OverlaySnapshot {
                config: self.snapshot_config.clone(),
                fork_path_index,
                lazy_lower_bindings,
                hard_links,
                hard_link_origins,
                layers,
                nodes: saved_nodes,
                node_aliases,
                lookup_refs,
                legacy_lookup_refs,
                handles: self
                    .handles
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(id, handle)| (*id, handle.clone()))
                    .collect(),
                next_handle: self.next_handle.load(Ordering::Relaxed),
            },
        )))
    }
    fn restore_state(&self, state: &super::snapshot::FsSnapshot) -> io::Result<()> {
        if !self.detached_writeback.lock().unwrap().is_empty() {
            return Err(super::snapshot::unsupported(
                "cannot replace a session with retained detached writeback identities",
            ));
        }
        if self.lower_data_cache_seen.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshots of owners that negotiated lower-data-object sessions are unsupported",
            ));
        }

        if self.readonly_flush_elision_active.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot replace a negotiated read-only flush-elision session by restoring state",
            ));
        }
        use super::snapshot::{invalid, FsSnapshot};
        let FsSnapshot::Overlay(state) = state else {
            return Err(invalid("overlay filesystem type mismatch"));
        };
        let mut state = (**state).clone();
        state.refresh_lazy_bindings()?;
        let _operation = self.write_operation().unwrap();
        if self.negative_entry_cache_seen.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot restore an owner after cacheable negative-entry replies",
            ));
        }
        if self.negative_entry_cache
            && state
                .layers
                .iter()
                .any(|saved| matches!(saved, FsSnapshot::Passthrough(layer) if layer.writeback))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "negative entry cache cannot restore a writeback-enabled session",
            ));
        }
        if self.host_writeback
            && state
                .layers
                .iter()
                .any(|saved| matches!(saved, FsSnapshot::Passthrough(layer) if layer.writeback))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "host writeback cannot restore a guest-writeback session",
            ));
        }
        let _io = self.io_activity.fence(Vec::new(), true);
        _io.drain();
        self.drain_buffered_writes()?;
        if state.config != self.snapshot_config
            || state.layers.len() != self.layers.len()
            || state.next_handle == 0
            || state.next_handle == u64::MAX
        {
            return Err(invalid("overlay topology or handle allocator mismatch"));
        }
        let mut nodes = Nodes::default();
        for (inode, path) in &state.nodes {
            let path = PathBuf::from(OsStr::from_bytes(path));
            if *inode == 0
                || path
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
                || nodes.by_inode.contains_key(inode)
                || nodes.by_path.contains_key(path.as_path())
            {
                return Err(invalid("invalid overlay inode paths"));
            }
            nodes.insert_path(path, *inode);
        }
        for (inode, path) in &state.node_aliases {
            let path = PathBuf::from(OsStr::from_bytes(path));
            if path.as_os_str().is_empty()
                || OverlayCore::validate_rel(&path).is_err()
                || !nodes.by_inode.contains_key(inode)
                || nodes.by_path.contains_key(path.as_path())
            {
                return Err(invalid("invalid overlay inode aliases"));
            }
            nodes.insert_path(path, *inode);
        }
        if let Some(refs) = &state.lookup_refs {
            for &(inode, count) in refs {
                if count == 0
                    || !nodes.by_inode.contains_key(&inode)
                    || nodes.lookup_refs.insert(inode, count).is_some()
                {
                    return Err(invalid("invalid guest lookup references"));
                }
            }
            for &inode in &state.legacy_lookup_refs {
                if !nodes.by_inode.contains_key(&inode)
                    || nodes.lookup_refs.contains_key(&inode)
                    || !nodes.legacy_lookup_refs.insert(inode)
                {
                    return Err(invalid("invalid legacy guest lookup references"));
                }
            }
        } else {
            // Legacy snapshots did not save guest nlookup. Their finite inode
            // set remains conservative; newly created nodes are counted exactly.
            nodes
                .legacy_lookup_refs
                .extend(nodes.by_inode.keys().copied());
        }
        let mut handles = HashMap::new();
        for (id, handle) in &state.handles {
            if *id == 0 || *id >= state.next_handle || handles.insert(*id, handle.clone()).is_some()
            {
                return Err(invalid("invalid overlay handle"));
            }
            match handle {
                Handle::File(file) => {
                    OverlayCore::validate_rel(Path::new(OsStr::from_bytes(&file.relative_path)))
                        .map_err(|_| invalid("invalid file handle relative path"))?;
                    let Some(FsSnapshot::Passthrough(layer)) = state.layers.get(file.layer.0)
                    else {
                        return Err(invalid("invalid file handle layer"));
                    };
                    if !nodes.by_inode.contains_key(&file.overlay_inode)
                        || !layer
                            .handles
                            .iter()
                            .any(|h| h.handle == file.handle && h.inode == file.inode)
                    {
                        return Err(invalid("overlay handle without backing inode"));
                    }
                }
                Handle::DirectoryNames {
                    parent,
                    names,
                    types,
                } => {
                    if !nodes.by_inode.contains_key(parent)
                        || (!types.is_empty() && types.len() != names.len())
                        || types
                            .iter()
                            .any(|type_| !matches!(*type_, 0 | 1 | 2 | 4 | 6 | 8 | 10 | 12))
                        || names.iter().any(|name| {
                            name.is_empty()
                                || name.contains(&0)
                                || name.contains(&b'/')
                                || name == b"."
                                || name == b".."
                        })
                    {
                        return Err(invalid("invalid lazy directory cookie"));
                    }
                }
                Handle::Directory(entries) => {
                    if entries
                        .iter()
                        .any(|e| e.name.is_empty() || e.name.contains(&0) || e.name.contains(&b'/'))
                    {
                        return Err(invalid("invalid overlay directory cookie"));
                    }
                }
            }
        }
        self.clear_directory_cache();
        for (layer, saved) in self.layers.iter().zip(&state.layers) {
            layer.restore_state(saved)?;
        }
        self.writeback_active.store(
            matches!(state.layers.first(), Some(FsSnapshot::Passthrough(layer)) if layer.writeback),
            Ordering::Relaxed,
        );
        self.core.restore_hard_links(&state.hard_links)?;
        let sources = state
            .hard_link_origins
            .iter()
            .map(|(dev, ino, layer, relative)| {
                let root = self
                    .roots
                    .get(*layer)
                    .filter(|_| *layer > 0)
                    .ok_or_else(|| invalid("invalid lower hard-link source"))?;
                Ok((*dev, *ino, super::snapshot::relative_path(root, relative)?))
            })
            .collect::<io::Result<Vec<_>>>()?;
        self.core.restore_hard_link_sources(&sources)?;
        let reuse_index = fork_path_index_enabled()
            && self.roots.len() == 2
            && state.lazy_lower_bindings.len() == 1;
        let mut index = HashMap::new();
        if reuse_index {
            for hint in &state.fork_path_index {
                if index.insert(hint.inode, hint).is_some() {
                    return Err(invalid("duplicate fork path identity"));
                }
            }
        }

        for (inode, aliases) in nodes.aliases.clone() {
            // The sealed machine state identifies the frozen namespace. Only use
            // the hint after binding the same immutable projection and observing
            // the original native object. Other restores use full resolution.
            if aliases.len() == 1 {
                if let Some(hint) = index.get(&inode) {
                    if let Ok(meta) =
                        std::fs::symlink_metadata(self.roots[1].join(aliases.first().unwrap()))
                    {
                        if meta.dev() == hint.device
                            && meta.ino() == hint.native_inode
                            && ((hint.regular && meta.is_file())
                                || (!hint.regular && meta.is_dir()))
                        {
                            if hint.regular {
                                nodes.bind_object(inode, (1, meta.dev(), meta.ino()));
                            }

                            continue;
                        }
                    }
                }
            }
            let mut identity = None;
            for path in aliases {
                let Some(backing) = self
                    .core
                    .metadata_for_backing_lookup_optional(&path)
                    .map_err(linux_error)?
                else {
                    if state.node_aliases.iter().any(|(saved, _)| *saved == inode) {
                        return Err(invalid("missing overlay inode alias"));
                    }
                    continue;
                };
                let meta = &backing.entry.metadata;
                if meta.is_file() {
                    let (_, copied) = self
                        .core
                        .metadata_with_copied_hard_link(&path)
                        .map_err(linux_error)?;
                    let current = copied.as_ref().unwrap_or(meta);
                    let current = (current.dev(), current.ino());
                    if identity.is_some_and(|previous| previous != current) {
                        return Err(invalid("overlay inode aliases identify different files"));
                    }
                    identity = Some(current);
                    nodes.bind_object(inode, (backing.entry.layer, meta.dev(), meta.ino()));
                } else if state.node_aliases.iter().any(|(saved, _)| *saved == inode) {
                    return Err(invalid("non-file overlay inode alias"));
                }
            }
        }

        for (dev, ino, paths) in &state.hard_links {
            for path in paths {
                let metadata = std::fs::symlink_metadata(self.roots[0].join(path))?;
                if let Some(&inode) = nodes.by_object.get(&(0, metadata.dev(), metadata.ino())) {
                    for (_, _, layer, _) in
                        state
                            .hard_link_origins
                            .iter()
                            .filter(|(origin_dev, origin_ino, _, _)| {
                                origin_dev == dev && origin_ino == ino
                            })
                    {
                        nodes.bind_object(inode, (*layer, *dev, *ino));
                    }
                    break;
                }
            }
        }
        *self.nodes.lock().unwrap() = nodes;
        *self.handles.lock().unwrap() = handles;
        self.next_handle.store(state.next_handle, Ordering::Relaxed);
        Ok(())
    }

    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let _operation = self.write_operation()?;
        if self.host_writeback {
            let mut buffer = self.write_buffer.write().unwrap();
            if buffer.is_none() {
                *buffer = Some(Arc::new(WriteBuffer::with_profile(
                    self.host_writeback_options,
                    self.profile.clone(),
                )?));
            }
        }
        let mut capable = capable;
        // Exposing a native layer's submount would give the guest a new st_dev
        // when an ancestor copies up. OverlayFs owns one stable merged mount.
        capable.remove(FsOptions::SUBMOUNTS);
        if !self.new_session_writeback {
            capable.remove(FsOptions::WRITEBACK_CACHE);
        }
        let mut options = None;
        for layer in &self.layers {
            let layer_options = layer.init(capable)?;
            options = Some(options.map_or(layer_options, |current| current & layer_options));
        }
        let mut options = options.unwrap_or_else(FsOptions::empty);
        // Directory handles and enumeration belong to OverlayFs, not native
        // layers. macOS passthrough does not advertise these capabilities.
        let directory_options = FsOptions::DO_READDIRPLUS | FsOptions::READDIRPLUS_AUTO;
        options.remove(directory_options);
        if capable.contains(FsOptions::DO_READDIRPLUS) {
            options |= capable & directory_options;
        }
        if options.contains(FsOptions::WRITEBACK_CACHE) {
            options |= capable & FsOptions::PVISOR_WRITEBACK;
        }
        if capable.contains(FsOptions::PVISOR_HANDLE_CACHE)
            && !options.intersects(FsOptions::WRITEBACK_CACHE | FsOptions::HAS_INODE_DAX)
        {
            options |= FsOptions::PVISOR_HANDLE_CACHE;
        }
        let local_flush = self.readonly_flush_elision
            && !self.host_writeback
            && capable.contains(FsOptions::PVISOR_LOCAL_FLUSH)
            && !options.intersects(
                FsOptions::WRITEBACK_CACHE
                    | FsOptions::POSIX_LOCKS
                    | FsOptions::FLOCK_LOCKS
                    | FsOptions::HAS_INODE_DAX
                    | FsOptions::MAP_ALIGNMENT,
            );
        if self.readonly_flush_elision_active.load(Ordering::Relaxed) && !local_flush {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot remove a negotiated read-only flush contract from a live session",
            ));
        }
        if local_flush {
            options |= FsOptions::PVISOR_LOCAL_FLUSH;
            self.readonly_flush_elision_active
                .store(true, Ordering::Relaxed);
            if !self
                .readonly_flush_elision_seen
                .swap(true, Ordering::Relaxed)
            {
                self.profile.add("readonly_flush_elision_enabled", 1);
            }
        }
        let data_objects = self.lower_data_cache
            && capable.contains(FsOptions::PVISOR_DATA_OBJECT)
            && !options.intersects(
                FsOptions::WRITEBACK_CACHE
                    | FsOptions::POSIX_LOCKS
                    | FsOptions::FLOCK_LOCKS
                    | FsOptions::HAS_INODE_DAX
                    | FsOptions::MAP_ALIGNMENT,
            );
        if self.lower_data_cache_active.load(Ordering::Relaxed) && !data_objects {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot remove a negotiated lower-data-object contract from a live session",
            ));
        }
        if data_objects {
            options |= FsOptions::PVISOR_DATA_OBJECT;
            self.lower_data_cache_active.store(true, Ordering::Relaxed);
            if !self.lower_data_cache_seen.swap(true, Ordering::Relaxed) {
                self.profile.add("lower_data_cache_enabled", 1);
            }
        }
        self.profile.add(
            "guest_writeback_enabled",
            u64::from(options.contains(FsOptions::WRITEBACK_CACHE)),
        );
        self.profile.add(
            "guest_batched_writeback_enabled",
            u64::from(options.contains(FsOptions::PVISOR_WRITEBACK)),
        );
        self.writeback_active.store(
            options.contains(FsOptions::WRITEBACK_CACHE),
            Ordering::Relaxed,
        );
        Ok(options)
    }

    fn destroy(&self) {
        let _operation = self.write_operation().unwrap();
        let _io = self.io_activity.fence(Vec::new(), true);
        _io.drain();
        if let Some(buffer) = self.write_buffer.write().unwrap().take() {
            if let Err(error) = buffer.stop() {
                log::error!("host writeback teardown failed: {error}");
            }
        }
        self.clear_directory_cache();
        self.handles.lock().unwrap().clear();
        self.detached_writeback.lock().unwrap().clear();
        {
            let mut nodes = self.nodes.lock().unwrap();
            nodes.lookup_refs.clear();
            nodes.legacy_lookup_refs.clear();
        }
        for layer in &self.layers {
            layer.destroy();
        }
        self.readonly_flush_elision_active
            .store(false, Ordering::Relaxed);
        self.lower_data_cache_active.store(false, Ordering::Relaxed);
    }

    fn lookup(&self, ctx: Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        let _span = self.profile.span("lookup");
        let _operation = self.read_operation()?;
        let path = self.child(parent, name)?;
        let backing = if self.negative_entry_cache && self.negative_entry_cache_path_eligible(&path)
        {
            match self
                .core
                .metadata_for_backing_lookup_optional(&path)
                .map_err(linux_error)?
            {
                Some(backing) => backing,
                None => {
                    self.negative_entry_cache_seen
                        .store(true, Ordering::Relaxed);
                    self.profile.add("negative_entry_cache_replies", 1);
                    return Ok(Entry {
                        inode: 0,
                        generation: 0,
                        // No inode or lookup reference belongs to this name.
                        // SAFETY: stat64 is scalar POD; negative replies do
                        // not instantiate or consume these zero attributes.
                        attr: unsafe { std::mem::zeroed() },
                        attr_flags: 0,
                        attr_timeout: Duration::ZERO,
                        entry_timeout: TTL,
                    });
                }
            }
        } else {
            if self.negative_entry_cache {
                self.profile.add("negative_entry_cache_fallbacks", 1);
            }
            self.core
                .metadata_for_backing_lookup(&path)
                .map_err(linux_error)?
        };
        let inode = self.inode_for_backing(path.clone(), &backing);
        let entry = self.entry_on_backing(ctx, &path, inode, &backing)?;
        self.acquire_guest_lookup(inode);
        Ok(entry)
    }

    fn forget(&self, _ctx: Context, inode: u64, count: u64) {
        self.forget_guest_lookup(inode, count);
    }

    fn getattr(
        &self,
        ctx: Context,
        inode: u64,
        handle: Option<u64>,
    ) -> io::Result<(bindings::stat64, Duration)> {
        let _span = self.profile.span("getattr");
        let _operation = self.read_operation()?;
        // GETATTR may omit FH (e.g. stat through /proc/self/fd). An unlinked
        // inode still belongs to its open file, even after its path is gone.
        let (handle, path) = match handle {
            Some(handle) => (Some(handle), None),
            None => match self.path(inode) {
                Ok(path) => (None, Some(path)),
                Err(error) => {
                    if let Some(attributes) = self.detached_attributes(ctx, inode)? {
                        return Ok(attributes);
                    }
                    // Only detached inodes require a linear scan of open handles.
                    let handle = self.handles.lock().unwrap().iter().find_map(|(id, h)| {
                        matches!(h, Handle::File(h) if h.overlay_inode == inode).then_some(*id)
                    });
                    match handle {
                        Some(handle) => (Some(handle), None),
                        None => return Err(error),
                    }
                }
            },
        };
        if let Some(handle) = handle {
            return self.with_file_handle(handle, |fs, h| {
                if h.overlay_inode != inode {
                    return Err(io::Error::from_raw_os_error(libc::EBADF));
                }
                let (mut attr, timeout) = fs.getattr(ctx, h.inode, Some(h.handle))?;
                let path = self.roots[h.layer.0].join(OsStr::from_bytes(&h.relative_path));
                #[allow(clippy::unnecessary_cast)] // native dev_t differs by platform
                let same_object = h.layer.0 != 0
                    || !self.virtual_metadata
                    || std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                        metadata.ino() == attr.st_ino as u64 && metadata.dev() == attr.st_dev as u64
                    });
                if same_object && !h.relative_path.is_empty() {
                    self.backing_attributes(&path, &mut attr)?;
                }
                attr.st_ino = inode as _;
                Ok((attr, timeout))
            });
        }
        let entry = self.entry(ctx, &path.expect("GETATTR resolved the inode path"), inode)?;
        Ok((entry.attr, entry.attr_timeout))
    }

    fn setattr(
        &self,
        ctx: Context,
        inode: u64,
        attr: bindings::stat64,
        handle: Option<u64>,
        valid: SetattrValid,
    ) -> io::Result<(bindings::stat64, Duration)> {
        let _operation = self.write_operation()?;
        // ftruncate operates on the opened object even after unlink/rename.
        // Writable opens have already copied the object into the upper layer.
        // Never resolve a replacement at the old name or mutate a lower FD.
        if let Some(handle) = handle.filter(|_| {
            valid.contains(SetattrValid::SIZE)
                && !valid.intersects(SetattrValid::MODE | SetattrValid::UID | SetattrValid::GID)
        }) {
            let h = match self.handles.lock().unwrap().get(&handle) {
                Some(Handle::File(h)) if h.overlay_inode == inode && h.layer.0 == 0 => h.clone(),
                _ => return Err(io::Error::from_raw_os_error(libc::EBADF)),
            };
            // Drain every open alias of this native object before changing size.
            // The exclusive operation guard keeps its mapping alive through setattr.
            let _io = self.fence_native_inode(h.layer, h.inode);
            let fs = &self.layers[h.layer.0];
            let (mut attr, timeout) = fs.setattr(ctx, h.inode, attr, Some(h.handle), valid)?;
            #[cfg(target_os = "linux")]
            self.clear_virtual_privileges(ctx, h.layer, h.inode)?;
            let path = self.roots[0].join(OsStr::from_bytes(&h.relative_path));
            #[allow(clippy::unnecessary_cast)] // native dev_t differs by platform
            let same_object = std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.ino() == attr.st_ino as u64 && metadata.dev() == attr.st_dev as u64
            });
            if same_object {
                self.backing_attributes(&path, &mut attr)?;
            }
            attr.st_ino = inode as _;
            return Ok((attr, timeout));
        }
        let path = match self.path(inode) {
            Ok(path) => path,
            Err(error) => {
                // Writeback ctime/mtime may follow unlink or replacement. Never
                // resolve its former name, which could now name a different file.
                if valid.is_empty() || !(SetattrValid::MTIME | SetattrValid::CTIME).contains(valid)
                {
                    return Err(error);
                }
                let object = self.detached_writeback.lock().unwrap().get(&inode).cloned();
                if handle.is_none() {
                    if let Some(object) = object {
                        let (mut updated, timeout) = match &*object {
                            DetachedWritebackInode::Upper {
                                reference,
                                projected,
                                virtual_mode,
                            } => {
                                let _io = self.fence_native_inode(Layer(0), reference.inode);
                                let (mut updated, timeout) = reference.fs.setattr(
                                    ctx,
                                    reference.inode,
                                    attr,
                                    None,
                                    valid,
                                )?;
                                if *virtual_mode {
                                    updated.st_mode = projected.st_mode;
                                }
                                updated.st_uid = projected.st_uid;
                                updated.st_gid = projected.st_gid;
                                updated.st_rdev = projected.st_rdev;
                                (updated, timeout)
                            }
                            DetachedWritebackInode::Lower { attr: view, .. } => {
                                let mut view = view.lock().unwrap();
                                if valid.contains(SetattrValid::MTIME) {
                                    view.st_mtime = attr.st_mtime;
                                    view.st_mtime_nsec = attr.st_mtime_nsec;
                                }
                                if valid.contains(SetattrValid::CTIME) {
                                    view.st_ctime = attr.st_ctime;
                                    view.st_ctime_nsec = attr.st_ctime_nsec;
                                }
                                (*view, TTL)
                            }
                        };
                        updated.st_ino = inode as _;
                        return Ok((updated, timeout));
                    }
                }
                let handles = self.handles.lock().unwrap();
                let id = handle.or_else(|| handles.iter().find_map(|(id, h)| {
                    matches!(h, Handle::File(h) if h.overlay_inode == inode && h.layer.0 == 0).then_some(*id)
                })).ok_or(error)?;
                let h = match handles.get(&id) {
                    Some(Handle::File(h)) if h.overlay_inode == inode && h.layer.0 == 0 => {
                        h.clone()
                    }
                    _ => return Err(io::Error::from_raw_os_error(libc::EBADF)),
                };
                drop(handles);
                let _io = self.io_activity.fence(vec![id], false);
                _io.drain();
                let (mut attr, timeout) =
                    self.layers[0].setattr(ctx, h.inode, attr, Some(h.handle), valid)?;
                attr.st_ino = inode as _;
                return Ok((attr, timeout));
            }
        };
        let _io = self.fence_paths(&[&path]);
        self.core
            .prepare_metadata_change(&path)
            .map_err(linux_error)?;
        #[cfg(target_os = "linux")]
        let previous = if self.virtual_metadata {
            Some(self.entry(ctx, &path, inode)?.attr)
        } else {
            None
        };
        // prepare_metadata_change settled the copy-up under this exclusive
        // admission; skip the repeated fence and copy_up of writable_inner.
        let requested = attr;
        #[cfg(target_os = "linux")]
        let mut native_valid = valid;
        #[cfg(target_os = "macos")]
        let native_valid = valid;
        #[cfg(target_os = "linux")]
        if let Some(previous) = previous {
            if valid.intersects(SetattrValid::UID | SetattrValid::GID) {
                // OCI ownership belongs to the guest, not the invoking host
                // user. Never execution an unmapped host chown, or swallow its
                // EPERM. Guest root may assign owners; an unprivileged owner
                // may retain its UID and select its primary group.
                // Linux idmapped FUSE requests may omit credentials after the
                // guest VFS has authorized SETATTR. Both IDs are then invalid;
                // they are not a guest user to compare with virtual ownership.
                // This only changes metadata in this private image upper.
                let kernel_authorized = ctx.uid == u32::MAX && ctx.gid == u32::MAX;
                if ctx.uid != 0
                    && !kernel_authorized
                    && (ctx.uid != previous.st_uid
                        || (valid.contains(SetattrValid::UID)
                            && requested.st_uid != previous.st_uid)
                        || (valid.contains(SetattrValid::GID)
                            && requested.st_gid != previous.st_gid
                            && requested.st_gid != ctx.gid))
                {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                native_valid.remove(SetattrValid::UID | SetattrValid::GID);
            }
        }
        #[cfg(target_os = "linux")]
        let mut native_attr = attr;
        #[cfg(target_os = "macos")]
        let native_attr = attr;
        #[cfg(target_os = "linux")]
        if let Some(previous) = previous {
            if valid.contains(SetattrValid::MODE) {
                let owner_access = match previous.st_mode & libc::S_IFMT {
                    libc::S_IFREG | libc::S_IFSOCK => Some(0o600),
                    libc::S_IFDIR => Some(0o700),
                    _ => None,
                };
                if let Some(owner_access) = owner_access {
                    // The guest VFS enforces the virtual mode. The unprivileged
                    // host backend must still be able to access its private inode.
                    native_attr.st_mode = (native_attr.st_mode & !0o7777) | owner_access;
                }
            }
        }
        let inner = self.writable_inner_settled(ctx, &path)?;
        let result = self.layers[0].setattr(ctx, inner, native_attr, None, native_valid);
        if inner != fuse::ROOT_ID {
            self.layers[0].forget(ctx, inner, 1);
        }
        let (mut attr, timeout) = result?;
        #[cfg(target_os = "linux")]
        if let Some(previous) = previous {
            if valid.intersects(SetattrValid::MODE | SetattrValid::UID | SetattrValid::GID)
                || previous.st_mode & libc::S_IFMT == libc::S_IFSOCK
                || pvisor_overlay_core::sys::get_xattr(
                    &self.core.upper_path(&path),
                    OsStr::new("user.containers.override_stat"),
                )
                .is_ok()
            {
                if valid.contains(SetattrValid::MODE) {
                    attr.st_mode = (attr.st_mode & libc::S_IFMT) | (requested.st_mode & 0o7777);
                } else {
                    attr.st_mode = previous.st_mode;
                }
                attr.st_uid = if valid.contains(SetattrValid::UID) {
                    requested.st_uid
                } else {
                    previous.st_uid
                };
                attr.st_gid = if valid.contains(SetattrValid::GID) {
                    requested.st_gid
                } else {
                    previous.st_gid
                };
                // Native chown/truncate clears these privilege bits. Keep the
                // same behavior when the guest mode is stored separately.
                if valid.intersects(SetattrValid::UID | SetattrValid::GID | SetattrValid::SIZE)
                    && attr.st_mode & libc::S_IFMT == libc::S_IFREG
                {
                    attr.st_mode &= !(libc::S_ISUID | libc::S_ISGID);
                }
                self.store_private_identity(&self.core.upper_path(&path), &attr)?;
            }
        }
        #[cfg(target_os = "macos")]
        let _ = requested;
        attr.st_ino = inode as _;
        Ok((attr, timeout))
    }

    fn readlink(&self, ctx: Context, inode: u64) -> io::Result<Vec<u8>> {
        // Read-only view: the shared guard plus the drain in read_operation
        // keeps completed writes visible without serializing against
        // concurrent metadata mutations.
        let _operation = self.read_operation()?;
        let path = self.path(inode)?;
        let (layer, inner) = self.observed_inner(ctx, &path)?;
        let result = self.layers[layer.0].readlink(ctx, inner);
        if inner != fuse::ROOT_ID {
            self.layers[layer.0].forget(ctx, inner, 1);
        }
        result
    }

    fn symlink(
        &self,
        ctx: Context,
        linkname: &CStr,
        parent: u64,
        name: &CStr,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        let (_operation, path) = self.write_child_operation(parent, name)?;
        let (upper_parent, upper_name) = self.upper_parent(ctx, &path)?;
        let created = self.layers[0].symlink(ctx, linkname, upper_parent, &upper_name, extensions);
        if upper_parent != fuse::ROOT_ID {
            self.layers[0].forget(ctx, upper_parent, 1);
        }
        let created = created?;
        self.layers[0].forget(ctx, created.inode, 1);
        self.created_entry(path, created)
    }

    fn mknod(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        let (_operation, path) = self.write_child_operation(parent, name)?;
        #[cfg(target_os = "linux")]
        let virtual_parent = if self.virtual_metadata
            && matches!(mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFSOCK)
        {
            Some(self.entry(ctx, &self.path(parent)?, parent)?.attr)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let (native_ctx, native_mode, native_umask) = if virtual_parent.is_some() {
            // Like CREATE/MKDIR, unprivileged node types keep native backing
            // accessible to its host owner, with guest identity stored below.
            // FIFO/device nodes retain the original checks: Linux does not
            // support our user-xattr identity record on those native types.
            (
                self.private_create_context(ctx),
                (mode & libc::S_IFMT) | 0o600,
                0,
            )
        } else {
            (ctx, mode, umask)
        };
        #[cfg(target_os = "macos")]
        let (native_ctx, native_mode, native_umask) = (ctx, mode, umask);
        #[allow(clippy::useless_conversion)] // mode_t differs by platform
        let guest_whiteout =
            mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFCHR) && rdev == 0;
        if guest_whiteout {
            return self.create_guest_whiteout(ctx, &path);
        }
        let (upper_parent, upper_name) = self.upper_parent(ctx, &path)?;
        let created = self.layers[0].mknod(
            native_ctx,
            upper_parent,
            &upper_name,
            native_mode,
            rdev,
            native_umask,
            extensions,
        );
        #[cfg(target_os = "linux")]
        let created = created.and_then(|created| {
            if let Some(parent_attr) = virtual_parent {
                let gid = if parent_attr.st_mode & libc::S_ISGID != 0 {
                    parent_attr.st_gid
                } else {
                    ctx.gid
                };
                let guest_mode = (created.attr.st_mode & libc::S_IFMT) | (mode & !umask & 0o7777);
                let mut identity = created.attr;
                identity.st_uid = ctx.uid;
                identity.st_gid = gid;
                identity.st_mode = guest_mode;
                if let Err(error) =
                    self.store_private_identity(&self.core.upper_path(&path), &identity)
                {
                    // No guest lookup has been published. Do not leave a
                    // host-owned node behind after essential metadata failed.
                    let _ = self.layers[0].unlink(native_ctx, upper_parent, &upper_name);
                    self.layers[0].forget(ctx, created.inode, 1);
                    return Err(linux_error(error));
                }
            }
            Ok(created)
        });
        if upper_parent != fuse::ROOT_ID {
            self.layers[0].forget(ctx, upper_parent, 1);
        }
        let created = created?;
        self.layers[0].forget(ctx, created.inode, 1);
        self.created_entry(path, created)
    }

    fn mkdir(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        let (operation, path) = self.write_child_operation(parent, name)?;
        // Recreating lower state changes visibility of an entire subtree.
        // Fresh directories retain disjoint-parent creation concurrency.
        let (_operation, path) = if self
            .core
            .exists_in_lower_checked(&path)
            .map_err(linux_error)?
        {
            drop(operation);
            let operation = self.write_operation()?;
            let path = self.child(parent, name)?;
            (NamespaceOperation::Global(operation), path)
        } else {
            (operation, path)
        };
        #[cfg(target_os = "linux")]
        let virtual_parent = if self.virtual_metadata {
            Some(self.entry(ctx, &self.path(parent)?, parent)?.attr)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let native_mode = if virtual_parent.is_some() {
            0o700
        } else {
            mode & !umask
        };
        #[cfg(target_os = "macos")]
        let native_mode = mode & !umask;
        self.core
            .create_dir_with(&path, || {
                let upper_parent = self.inner_inode(
                    Layer(0),
                    path.parent().unwrap_or_else(|| Path::new("")),
                    ctx,
                )?;
                let created = self.layers[0].mkdir(
                    self.private_create_context(ctx),
                    upper_parent,
                    name,
                    native_mode,
                    0,
                    extensions,
                );
                if upper_parent != fuse::ROOT_ID {
                    self.layers[0].forget(ctx, upper_parent, 1);
                }
                let created = created?;
                self.layers[0].forget(ctx, created.inode, 1);
                #[cfg(target_os = "linux")]
                if let Some(parent_attr) = virtual_parent {
                    let inherit_group = parent_attr.st_mode & libc::S_ISGID != 0;
                    let gid = if inherit_group {
                        parent_attr.st_gid
                    } else {
                        ctx.gid
                    };
                    let guest_mode = libc::S_IFDIR
                        | (mode & !umask & 0o7777)
                        | if inherit_group { libc::S_ISGID } else { 0 };
                    let identity = format!("{}:{}:0{:o}", ctx.uid, gid, guest_mode);
                    pvisor_overlay_core::sys::set_xattr(
                        &self.core.upper_path(&path),
                        OsStr::new("user.containers.override_stat"),
                        identity.as_bytes(),
                        0,
                    )?;
                }
                Ok(())
            })
            .map_err(linux_error)?;
        let created = self.inner_entry(Layer(0), &path, ctx)?;
        self.layers[0].forget(ctx, created.inode, 1);
        self.created_entry(path, created)
    }

    fn unlink(&self, _ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        let _operation = self.write_operation()?;
        let path = self.child(parent, name)?;
        let _io = self.fence_paths(&[&path]);
        self.preserve_other_aliases(&path)?;
        let retired = self.prepare_detached_writeback(_ctx, &path)?;
        self.core.remove(&path, false).map_err(linux_error)?;
        self.remove_path(&path);
        self.commit_detached_writeback(retired);
        Ok(())
    }

    fn rmdir(&self, _ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        let _operation = self.write_operation()?;
        let path = self.child(parent, name)?;
        let _io = self.fence_paths(&[&path]);
        self.core.remove(&path, true).map_err(linux_error)?;
        self.remove_path(&path);
        Ok(())
    }

    fn rename(
        &self,
        ctx: Context,
        olddir: u64,
        oldname: &CStr,
        newdir: u64,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        if !matches!(
            flags,
            0 | RENAME_WHITEOUT | RENAME_NOREPLACE | RENAME_EXCHANGE
        ) && flags != RENAME_NOREPLACE | RENAME_WHITEOUT
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let _operation = self.write_operation()?;
        let old = self.child(olddir, oldname)?;
        let new = self.child(newdir, newname)?;
        let _io = self.fence_paths(&[&old, &new]);
        // Preserve same-inode no-ops even on hosts unable to create xattrs.
        if matches!(flags, RENAME_WHITEOUT) || flags == RENAME_NOREPLACE | RENAME_WHITEOUT {
            let (source, copied_source) = self
                .core
                .metadata_with_copied_hard_link(&old)
                .map_err(linux_error)?;
            if old == new
                || (source.is_file()
                    && self
                        .core
                        .resolve_checked(&new)
                        .map_err(linux_error)?
                        .is_some()
                    && {
                        let (target, copied_target) = self
                            .core
                            .metadata_with_copied_hard_link(&new)
                            .map_err(linux_error)?;
                        let source = copied_source.as_ref().unwrap_or(&source);
                        let target = copied_target.as_ref().unwrap_or(&target);
                        (source.dev(), source.ino()) == (target.dev(), target.ino())
                    })
            {
                return self
                    .core
                    .rename(&old, &new, flags & RENAME_NOREPLACE != 0)
                    .map_err(linux_error);
            }
        }
        let prepared = if flags & RENAME_WHITEOUT != 0 {
            Some(self.prepare_guest_whiteout()?)
        } else {
            None
        };
        // Plain renames and RENAME_WHITEOUT unconditionally replace an
        // existing target, so the overwritten entry needs detached writeback.
        // NOREPLACE (with or without WHITEOUT) fails with EEXIST instead and
        // must not retire anything.
        let overwrites = flags & RENAME_EXCHANGE == 0 && flags & RENAME_NOREPLACE == 0;
        let retired = if overwrites
            && old != new
            && self
                .core
                .resolve_checked(&new)
                .map_err(linux_error)?
                .is_some()
        {
            self.preserve_other_aliases(&new)?;
            self.prepare_detached_writeback(ctx, &new)?
        } else {
            None
        };
        match flags {
            0 => self.core.rename(&old, &new, false).map_err(linux_error)?,
            RENAME_NOREPLACE => self.core.rename(&old, &new, true).map_err(linux_error)?,
            RENAME_EXCHANGE => self.core.exchange(&old, &new).map_err(linux_error)?,
            combined
                if combined == RENAME_WHITEOUT
                    || combined == RENAME_NOREPLACE | RENAME_WHITEOUT =>
            {
                self.core
                    .rename_with_whiteout(
                        &old,
                        &new,
                        combined & RENAME_NOREPLACE != 0,
                        prepared.as_ref().unwrap(),
                    )
                    .map_err(linux_error)?;
            }
            _ => return Err(linux_error(io::Error::from_raw_os_error(libc::EINVAL))),
        }
        if old == new
            || (flags != RENAME_EXCHANGE
                && prepared.is_none()
                && self
                    .core
                    .resolve_checked(&old)
                    .map_err(linux_error)?
                    .is_some())
        {
            return Ok(());
        }
        if flags == RENAME_EXCHANGE {
            let marker = PathBuf::from(format!(".pvisor-exchange-{}", self.inode_alloc.next()));
            self.remap_path(&old, &marker);
            self.remap_path(&new, &old);
            self.remap_path(&marker, &new);
        } else {
            self.remove_path(&new);
            self.remap_path(&old, &new);
        }
        self.commit_detached_writeback(retired);
        Ok(())
    }

    fn link(&self, ctx: Context, inode: u64, newparent: u64, newname: &CStr) -> io::Result<Entry> {
        let _operation = self.write_operation()?;
        let source = self.path(inode)?;
        let destination = self.child(newparent, newname)?;
        let _io = self.fence_paths(&[&source, &destination]);
        self.core
            .hard_link(&source, &destination)
            .map_err(linux_error)?;
        self.nodes
            .lock()
            .unwrap()
            .insert_path(destination.clone(), inode);
        let backing = self
            .core
            .metadata_for_backing_lookup(&destination)
            .map_err(linux_error)?;
        let native = self.inner_entry(Layer(0), &destination, ctx)?;
        self.bind_upper(&destination, inode, &native.attr);
        self.layers[0].forget(ctx, native.inode, 1);
        let entry = self.entry_on_backing(ctx, &destination, inode, &backing)?;
        self.acquire_guest_lookup(inode);
        Ok(entry)
    }

    fn open(
        &self,
        ctx: Context,
        inode: u64,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        let opened = self.open_native_for_reply(ctx, inode, kill_priv, flags, false)?;
        Ok((opened.reply.handle, opened.reply.options))
    }

    fn open_for_reply(
        &self,
        ctx: Context,
        inode: u64,
        kill_priv: bool,
        flags: u32,
        request_eligible: bool,
    ) -> io::Result<OpenReply> {
        let opened = self.open_native_for_reply(
            ctx,
            inode,
            kill_priv,
            flags,
            self.shared_open_qualification && request_eligible,
        )?;
        let mut reply = opened.reply;
        #[cfg(target_os = "linux")]
        if let Some(identity) = opened.data_identity {
            if reply.allows_data_object(request_eligible) {
                reply.data_object = self.lower_data_object_with_identity(
                    inode,
                    reply.handle.unwrap(),
                    Some(identity),
                );
            }
            return Ok(reply);
        }
        reply.complete_legacy(self, inode, request_eligible);
        Ok(reply)
    }

    fn lower_data_object(&self, inode: u64, handle: u64) -> Option<LowerDataObject> {
        #[cfg(target_os = "linux")]
        {
            self.lower_data_object_with_identity(inode, handle, None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (inode, handle);
            None
        }
    }

    fn create(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        kill_priv: bool,
        flags: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions)> {
        let _operation = self.write_operation()?;
        let path = self.child(parent, name)?;
        let _io = self.fence_paths(&[&path]);
        let exists = self
            .core
            .resolve_checked(&path)
            .map_err(linux_error)?
            .is_some();
        if exists && flags & bindings::LINUX_O_EXCL as u32 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let existing_inode = exists.then(|| self.allocate_inode(path.clone()));
        #[cfg(target_os = "linux")]
        let virtual_parent = if self.virtual_metadata {
            Some(self.entry(ctx, &self.path(parent)?, parent)?.attr)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let previous = existing_inode
            .filter(|_| virtual_parent.is_some())
            .map(|inode| self.entry(ctx, &path, inode).map(|entry| entry.attr))
            .transpose()?;
        #[cfg(target_os = "linux")]
        let (native_mode, native_umask) = if virtual_parent.is_some() {
            ((mode & libc::S_IFMT) | 0o600, 0)
        } else {
            (mode, umask)
        };
        #[cfg(target_os = "macos")]
        let (native_mode, native_umask) = (mode, umask);
        if exists {
            // CREATE can race an earlier LOOKUP. Opening a visible lower file
            // must preserve its bytes, and must not manufacture an empty shadow.
            self.core.copy_up(&path).map_err(linux_error)?;
            self.preserve_other_aliases(&path)?;
        }
        let (upper_parent, upper_name) = self.upper_parent(ctx, &path)?;
        let created = self.layers[0].create(
            self.private_create_context(ctx),
            upper_parent,
            &upper_name,
            native_mode,
            kill_priv,
            flags,
            native_umask,
            extensions,
        );
        if upper_parent != fuse::ROOT_ID {
            self.layers[0].forget(ctx, upper_parent, 1);
        }
        let (mut entry, handle, options) = created?;
        #[cfg(target_os = "linux")]
        if let Some(parent_attr) = virtual_parent {
            let (uid, gid, mut guest_mode) = if let Some(previous) = previous {
                (previous.st_uid, previous.st_gid, previous.st_mode)
            } else {
                let gid = if parent_attr.st_mode & libc::S_ISGID != 0 {
                    parent_attr.st_gid
                } else {
                    ctx.gid
                };
                (
                    ctx.uid,
                    gid,
                    (entry.attr.st_mode & libc::S_IFMT) | (mode & !(umask & 0o777) & 0o7777),
                )
            };
            if kill_priv {
                guest_mode &= !(libc::S_ISUID | libc::S_ISGID);
            }
            let identity = format!("{uid}:{gid}:0{guest_mode:o}");
            let metadata = (|| {
                pvisor_overlay_core::sys::set_xattr(
                    &self.core.upper_path(&path),
                    OsStr::new("user.containers.override_stat"),
                    identity.as_bytes(),
                    0,
                )
                .map_err(linux_error)?;
                self.backing_attributes(&self.core.upper_path(&path), &mut entry.attr)
            })();
            if let Err(error) = metadata {
                if let Some(handle) = handle {
                    let _ =
                        self.layers[0].release(ctx, entry.inode, flags, handle, false, false, None);
                }
                self.layers[0].forget(ctx, entry.inode, 1);
                return Err(error);
            }
        }
        let inner_inode = entry.inode;
        let Some(handle) = handle else {
            self.layers[0].forget(ctx, inner_inode, 1);
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        let inode = if let Some(inode) = existing_inode {
            self.bind_upper(&path, inode, &entry.attr);
            self.acquire_guest_lookup(inode);
            inode
        } else {
            self.publish_created_inode(&path, &entry.attr)
        };
        entry.inode = inode;
        entry.attr.st_ino = inode as _;
        let id = self.allocate_handle(Handle::File(Arc::new(FileHandle {
            overlay_inode: inode,
            layer: Layer(0),
            inode: inner_inode,
            handle,
            relative_path: path.as_os_str().as_bytes().to_vec(),
        })));
        Ok((entry, Some(id), options))
    }

    fn read<W: io::Write + ZeroCopyWriter>(
        &self,
        _ctx: Context,
        _inode: u64,
        handle: u64,
        mut w: W,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        let _span = self.profile.span("read");
        let lease = self.file_io_lease(handle)?;
        if self.host_writeback_options.object_barriers {
            if let Some(buffer) = self.buffered_writes() {
                self.profile.add("object_read_barrier_requests", 1);
                if lease.handle.layer.0 == 0 {
                    buffer.flush_object(lease.handle.inode)?;
                } else {
                    // Buffered writes target upper objects only. A retained
                    // lower fd keeps its original generation across copy-up.
                    buffer.check_error()?;
                }
            }
        } else {
            self.drain_buffered_writes()?;
        }
        let h = &lease.handle;
        let backing = self.roots[h.layer.0].join(OsStr::from_bytes(&h.relative_path));
        if let Some(count) = self
            .core
            .read_remote_into(&backing, offset, size, &mut w)
            .map_err(linux_error)?
        {
            Ok(count)
        } else {
            self.layers[h.layer.0].read_leased(&lease.native, w, size, offset)
        }
    }

    fn write<R: io::Read + ZeroCopyReader>(
        &self,
        ctx: Context,
        _inode: u64,
        handle: u64,
        mut r: R,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        delayed_write: bool,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<usize> {
        let _span = self.profile.span("write");
        #[cfg(target_os = "linux")]
        let _privilege_operation = if self.virtual_metadata && kill_priv && size != 0 {
            Some(self.write_operation()?)
        } else {
            None
        };
        let lease = self.file_io_lease(handle)?;
        #[cfg(target_os = "linux")]
        if kill_priv && size != 0 {
            self.clear_virtual_privileges(ctx, lease.handle.layer, lease.handle.inode)?;
        }
        if let Some(buffer) = self.buffered_writes() {
            if lease.handle.layer.0 == 0
                && buffered_request_flags(flags)
                && self.layers[0].buffered_write_eligible(&lease.native)?
                && size != 0
            {
                if offset
                    .checked_add(u64::from(size))
                    .is_none_or(|end| end > i64::MAX as u64)
                {
                    return Err(io::Error::from_raw_os_error(libc::EFBIG));
                }
                // Reserve before allocation or copying. The permit also covers
                // the in-flight backend write, not just the pending FIFO.
                let permit = buffer.reserve(size as usize)?;
                let mut bytes = vec![0; size as usize];
                r.read_exact(&mut bytes)?;
                let target = BufferedWrite {
                    fs: self.layers[0].clone(),
                    lease,
                    kill_priv,
                    profile: self.profile.clone(),
                };
                permit.submit(Box::new(target), bytes, offset)?;
                self.profile.add("host_writeback_accepted_requests", 1);
                self.profile
                    .add("host_writeback_accepted_bytes", u64::from(size));
                return Ok(size as usize);
            }
            // Synchronous/direct/append paths cannot overtake accepted writes.
            buffer.flush()?;
        }
        self.layers[lease.handle.layer.0].write_leased(
            ctx,
            &lease.native,
            r,
            size,
            offset,
            delayed_write,
            kill_priv,
        )
    }

    fn flush(&self, _ctx: Context, _inode: u64, handle: u64, _lock_owner: u64) -> io::Result<()> {
        let lease = self.file_io_lease(handle)?;
        self.drain_buffered_writes()?;
        self.layers[lease.handle.layer.0].flush_leased(&lease.native)
    }

    fn fsync(&self, _ctx: Context, _inode: u64, datasync: bool, handle: u64) -> io::Result<()> {
        let lease = self.file_io_lease(handle)?;
        self.drain_buffered_writes()?;
        self.core.sync_preimages()?;
        self.layers[lease.handle.layer.0].sync_leased(&lease.native, datasync)
    }

    fn syncfs(&self, _ctx: Context) -> io::Result<()> {
        // Legacy sessions retain their existing ENOSYS behavior. For the new
        // cache this is also the supervisor's final asynchronous-error fence.
        if !self.host_writeback {
            return Err(io::Error::from_raw_os_error(bindings::LINUX_ENOSYS));
        }
        let _operation = self.write_operation()?;
        let _io = self.io_activity.fence(Vec::new(), true);
        _io.drain();
        self.drain_buffered_writes()?;
        self.core.sync_preimages().map_err(linux_error)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let upper = std::fs::File::open(&self.roots[0]).map_err(linux_error)?;
            // SAFETY: the opened upper root pins the target filesystem until
            // syncfs completes, including files closed before this request.
            if unsafe { libc::syncfs(upper.as_raw_fd()) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        Err(io::Error::from_raw_os_error(bindings::LINUX_ENOSYS))
    }

    fn fsyncdir(&self, _ctx: Context, inode: u64, _datasync: bool, _handle: u64) -> io::Result<()> {
        let _operation = self.write_operation()?;
        self.drain_buffered_writes()?;
        self.core.sync_preimages().map_err(linux_error)?;
        let entry = self
            .core
            .metadata_resolved(&self.path(inode)?)
            .map_err(linux_error)?;
        if !entry.metadata.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        std::fs::File::open(entry.resolved.path)
            .and_then(|file| file.sync_all())
            .map_err(linux_error)
    }

    fn release(
        &self,
        ctx: Context,
        _inode: u64,
        flags: u32,
        handle: u64,
        flush: bool,
        flock_release: bool,
        lock_owner: Option<u64>,
    ) -> io::Result<()> {
        // Closing an open description does not mutate the namespace. A shared
        // guard still orders it against capture/destroy and namespace changes;
        // only this handle's admitted operations need to finish first.
        let _operation = self.read_operation()?;
        let _io = self.io_activity.fence(vec![handle], false);
        _io.drain();
        let handle = self.handles.lock().unwrap().remove(&handle);
        match handle {
            Some(Handle::File(h)) => {
                let result = self.layers[h.layer.0].release(
                    ctx,
                    h.inode,
                    flags,
                    h.handle,
                    flush,
                    flock_release,
                    lock_owner,
                );
                if h.inode != fuse::ROOT_ID {
                    self.layers[h.layer.0].forget(ctx, h.inode, 1);
                }
                result.and_then(|()| self.drain_buffered_writes())
            }
            _ => Err(io::Error::from_raw_os_error(libc::EBADF)),
        }
    }

    fn statfs(&self, ctx: Context, inode: u64) -> io::Result<bindings::statvfs64> {
        let _operation = self.read_operation()?;
        let path = self.path(inode)?;
        let layer = self.layer(&path)?;
        let inner = self.inner_inode(layer, &path, ctx)?;
        let result = self.layers[layer.0].statfs(ctx, inner);
        if inner != fuse::ROOT_ID {
            self.layers[layer.0].forget(ctx, inner, 1);
        }
        result
    }

    fn setxattr(
        &self,
        ctx: Context,
        inode: u64,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> io::Result<()> {
        let (_operation, path) = self.write_inode_operation(inode)?;
        if pvisor_overlay_core::is_stored_overlay_xattr(OsStr::from_bytes(name.to_bytes())) {
            // The stored overlay-control namespace is server-private; a direct
            // guest write could forge nested-overlay control state.
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if is_virtual_node_xattr(name) {
            // The device-projection record is server-private; a direct guest
            // write could forge device nodes the host forbids.
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let stored = stored_overlay_xattr(name);
        let effective = stored.as_deref().unwrap_or(name);
        if self.virtual_metadata
            && pvisor_overlay_core::is_private_metadata_xattr(OsStr::from_bytes(
                effective.to_bytes(),
            ))
        {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if self.rejects_native_acl(effective.to_bytes()) {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        pvisor_overlay_core::validate_guest_xattr(OsStr::from_bytes(effective.to_bytes()))
            .map_err(linux_error)?;
        let _io = self.fence_paths(&[&path]);
        self.core
            .prepare_metadata_change(&path)
            .map_err(linux_error)?;
        let inner = self.writable_inner(ctx, &path)?;
        let result = self.layers[0].setxattr(ctx, inner, effective, value, flags);
        if inner != fuse::ROOT_ID {
            self.layers[0].forget(ctx, inner, 1);
        }
        result
    }

    fn getxattr(
        &self,
        ctx: Context,
        inode: u64,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        // Read-only view; the read_operation drain preserves the
        // completed-write visibility invariant.
        let _operation = self.read_operation()?;
        if pvisor_overlay_core::is_stored_overlay_xattr(OsStr::from_bytes(name.to_bytes())) {
            return Err(super::super::linux_errno::enodata());
        }
        if is_virtual_node_xattr(name) {
            return Err(super::super::linux_errno::enodata());
        }
        let stored = stored_overlay_xattr(name);
        let effective = stored.as_deref().unwrap_or(name);
        if self.virtual_metadata
            && pvisor_overlay_core::is_private_metadata_xattr(OsStr::from_bytes(
                effective.to_bytes(),
            ))
        {
            return Err(super::super::linux_errno::enodata());
        }
        if self.rejects_native_acl(effective.to_bytes()) {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let path = self.path(inode)?;
        let (layer, inner) = self.observed_inner(ctx, &path)?;
        let result = self.layers[layer.0].getxattr(ctx, inner, effective, size);
        if inner != fuse::ROOT_ID {
            self.layers[layer.0].forget(ctx, inner, 1);
        }
        result
    }

    fn listxattr(&self, ctx: Context, inode: u64, size: u32) -> io::Result<ListxattrReply> {
        // Read-only view; the read_operation drain preserves the
        // completed-write visibility invariant.
        let _operation = self.read_operation()?;
        let path = self.path(inode)?;
        let (layer, inner) = self.observed_inner(ctx, &path)?;
        let result = (|| {
            let ListxattrReply::Count(count) = self.layers[layer.0].listxattr(ctx, inner, 0)?
            else {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            };
            let mut projected = Vec::new();
            if count != 0 {
                let ListxattrReply::Names(names) =
                    self.layers[layer.0].listxattr(ctx, inner, count)?
                else {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                };
                for name in names
                    .split(|byte| *byte == 0)
                    .filter(|name| !name.is_empty())
                {
                    let name = OsStr::from_bytes(name);
                    if self.virtual_metadata && pvisor_overlay_core::is_private_metadata_xattr(name)
                    {
                        continue;
                    }
                    if self.rejects_native_acl(name.as_bytes())
                        || name.as_encoded_bytes()
                            == pvisor_overlay_core::VIRTUAL_NODE_XATTR.as_bytes()
                    {
                        continue;
                    }
                    if let Some(guest) = pvisor_overlay_core::guest_overlay_xattr_name(name) {
                        // Stored overlay-control names surface in the guest's
                        // own overlay spelling, never in the stored form.
                        projected.extend_from_slice(guest.as_bytes());
                        projected.push(0);
                        continue;
                    }
                    projected.extend_from_slice(name.as_bytes());
                    projected.push(0);
                }
            }
            if size == 0 {
                Ok(ListxattrReply::Count(projected.len() as u32))
            } else if (size as usize) < projected.len() {
                Err(io::Error::from_raw_os_error(libc::ERANGE))
            } else {
                Ok(ListxattrReply::Names(projected))
            }
        })();
        if inner != fuse::ROOT_ID {
            self.layers[layer.0].forget(ctx, inner, 1);
        }
        result
    }

    fn removexattr(&self, ctx: Context, inode: u64, name: &CStr) -> io::Result<()> {
        let (_operation, path) = self.write_inode_operation(inode)?;
        if pvisor_overlay_core::is_stored_overlay_xattr(OsStr::from_bytes(name.to_bytes())) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if is_virtual_node_xattr(name) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let stored = stored_overlay_xattr(name);
        let effective = stored.as_deref().unwrap_or(name);
        if self.virtual_metadata
            && pvisor_overlay_core::is_private_metadata_xattr(OsStr::from_bytes(
                effective.to_bytes(),
            ))
        {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if self.rejects_native_acl(effective.to_bytes()) {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        pvisor_overlay_core::validate_guest_xattr(OsStr::from_bytes(effective.to_bytes()))
            .map_err(linux_error)?;
        let _io = self.fence_paths(&[&path]);
        self.core
            .prepare_metadata_change(&path)
            .map_err(linux_error)?;
        let inner = self.writable_inner(ctx, &path)?;
        let result = self.layers[0].removexattr(ctx, inner, effective);
        if inner != fuse::ROOT_ID {
            self.layers[0].forget(ctx, inner, 1);
        }
        result
    }

    fn opendir(
        &self,
        _ctx: Context,
        inode: u64,
        _flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        let _span = self.profile.span("opendir");
        let _operation = self.read_operation()?;
        let path = self.path(inode)?;
        let snapshot = self.directory_names(&path)?;
        let handle = self.allocate_handle(Handle::DirectoryNames {
            parent: inode,
            names: snapshot.names,
            types: snapshot.types,
        });
        Ok((Some(handle), OpenOptions::empty()))
    }

    fn readdir<F>(
        &self,
        _ctx: Context,
        _inode: u64,
        handle: u64,
        _size: u32,
        offset: u64,
        mut add_entry: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry) -> io::Result<usize>,
    {
        let _operation = self.read_operation()?;
        let directory = self.handles.lock().unwrap().get(&handle).cloned();
        if let Some(Handle::DirectoryNames {
            parent,
            names,
            types,
        }) = directory
        {
            let directory = self.path(parent)?;
            OverlayCore::validate_rel(&directory).map_err(linux_error)?;
            for (index, name) in names.iter().enumerate().skip(offset as usize) {
                OverlayCore::validate_name(OsStr::from_bytes(name)).map_err(linux_error)?;
                let type_ = if let Some(type_) = types.get(index) {
                    *type_
                } else {
                    // Older name-only handles retain their checked fallback.
                    let Some(entry) = self
                        .core
                        .directory_entry(&directory, OsStr::from_bytes(name))
                        .map_err(linux_error)?
                    else {
                        continue;
                    };
                    Self::dtype(entry.backing.metadata.mode())
                };
                if add_entry(DirEntry {
                    // Keep this name/type snapshot unchanged by later LOOKUPs.
                    // glibc skips d_ino == 0 as deleted. Use libfuse's
                    // FUSE_UNKNOWN_INO for name-only entries; LOOKUP and
                    // READDIRPLUS still allocate the real overlay identities.
                    ino: u32::MAX as u64,
                    offset: (index + 1) as u64,
                    type_,
                    name,
                })? == 0
                {
                    break;
                }
            }
            return Ok(());
        }
        let items = match self.handles.lock().unwrap().get(&handle) {
            Some(Handle::Directory(items)) => items.clone(),
            _ => return Err(io::Error::from_raw_os_error(libc::EBADF)),
        };
        for (index, item) in items.iter().enumerate().skip(offset as usize) {
            if add_entry(DirEntry {
                ino: item.ino as _,
                offset: (index + 1) as u64,
                type_: item.type_,
                name: &item.name,
            })? == 0
            {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus<F>(
        &self,
        ctx: Context,
        _inode: u64,
        handle: u64,
        _size: u32,
        offset: u64,
        mut add_entry: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry, Entry) -> io::Result<usize>,
    {
        let _span = self.profile.span("readdirplus");
        let _operation = self.read_operation()?;
        let directory = self.handles.lock().unwrap().get(&handle).cloned();
        if let Some(Handle::DirectoryNames { parent, names, .. }) = directory {
            let directory = self.path(parent)?;
            for (index, name) in names.iter().enumerate().skip(offset as usize) {
                let path =
                    OverlayCore::child(&directory, OsStr::from_bytes(name)).map_err(linux_error)?;
                let Some(backing) = self
                    .core
                    .directory_entry_for_backing_lookup(&directory, OsStr::from_bytes(name))
                    .map_err(linux_error)?
                else {
                    continue;
                };
                let inode = self.inode_for_backing(path.clone(), &backing);
                let entry = self.entry_on_backing(ctx, &path, inode, &backing)?;
                self.acquire_guest_lookup(inode);
                let added = add_entry(
                    DirEntry {
                        ino: inode,
                        offset: (index + 1) as u64,
                        // The projected mode carries virtual device types.
                        type_: Self::dtype({
                            #[allow(clippy::useless_conversion)] // mode_t differs by platform
                            u32::from(entry.attr.st_mode)
                        }),
                        name,
                    },
                    entry,
                );
                match added {
                    Ok(0) => {
                        self.forget_guest_lookup(inode, 1);
                        break;
                    }
                    Err(error) => {
                        self.forget_guest_lookup(inode, 1);
                        return Err(error);
                    }
                    Ok(_) => {}
                }
            }
            return Ok(());
        }
        let items = match self.handles.lock().unwrap().get(&handle) {
            Some(Handle::Directory(items)) => items.clone(),
            _ => return Err(io::Error::from_raw_os_error(libc::EBADF)),
        };
        for (index, item) in items.iter().enumerate().skip(offset as usize) {
            let path = self.path(item.ino)?;
            let entry = self.entry(ctx, &path, item.ino)?;
            self.acquire_guest_lookup(item.ino);
            let added = add_entry(
                DirEntry {
                    ino: item.ino as _,
                    offset: (index + 1) as u64,
                    type_: item.type_,
                    name: &item.name,
                },
                entry,
            );
            match added {
                Ok(0) => {
                    self.forget_guest_lookup(item.ino, 1);
                    break;
                }
                Err(error) => {
                    self.forget_guest_lookup(item.ino, 1);
                    return Err(error);
                }
                Ok(_) => {}
            }
        }
        Ok(())
    }

    fn releasedir(&self, _ctx: Context, _inode: u64, _flags: u32, handle: u64) -> io::Result<()> {
        // An enumeration already owns an Arc snapshot. Removing its registry
        // entry cannot invalidate that snapshot or change namespace contents.
        let _operation = self.read_operation()?;
        match self.handles.lock().unwrap().remove(&handle) {
            Some(Handle::Directory(_) | Handle::DirectoryNames { .. }) => Ok(()),
            _ => Err(io::Error::from_raw_os_error(libc::EBADF)),
        }
    }

    fn access(&self, ctx: Context, inode: u64, mask: u32) -> io::Result<()> {
        let _operation = self.read_operation()?;
        let path = self.path(inode)?;
        if self.virtual_metadata {
            let attr = self.entry(ctx, &path, inode)?.attr;
            // mode_t is u16 on macOS and u32 on Linux.
            #[allow(clippy::unnecessary_cast)]
            let mode = attr.st_mode as u32;
            let requested = mask & 7;
            let allowed = if ctx.uid == 0 {
                if mode & 0o111 != 0 || mode & 0o170000 == 0o040000 {
                    7
                } else {
                    6
                }
            } else if ctx.uid == attr.st_uid {
                (mode >> 6) & 7
            } else if ctx.gid == attr.st_gid {
                (mode >> 3) & 7
            } else {
                mode & 7
            };
            return if requested & !allowed == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(libc::EACCES))
            };
        }
        let layer = self.layer(&path)?;
        let inner = self.inner_inode(layer, &path, ctx)?;
        let result = self.layers[layer.0].access(ctx, inner, mask);
        if inner != fuse::ROOT_ID {
            self.layers[layer.0].forget(ctx, inner, 1);
        }
        result
    }

    fn lseek(
        &self,
        ctx: Context,
        _inode: u64,
        handle: u64,
        offset: u64,
        whence: u32,
    ) -> io::Result<u64> {
        let _operation = self.write_operation()?;
        self.with_file_handle(handle, |fs, h| {
            backend::materialize_file(
                &self.roots[h.layer.0].join(OsStr::from_bytes(&h.relative_path)),
            )
            .map_err(linux_error)?;
            fs.lseek(ctx, h.inode, h.handle, offset, whence)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::filesystem::root_context;
    use crate::env::fs::shared_open_qualification_enabled;
    include!("overlay_correctness_tests.rs");
    #[cfg(target_os = "linux")]
    mod mutation_regressions {
        use super::*;

        fn fixture(virtual_parent: Option<&[u8]>) -> (tempfile::TempDir, OverlayFs, Context) {
            let temp = tempfile::tempdir().unwrap();
            let lower = temp.path().join("lower");
            let upper = temp.path().join("upper");
            std::fs::create_dir(&lower).unwrap();
            std::fs::create_dir(&upper).unwrap();
            if let Some(identity) = virtual_parent {
                pvisor_overlay_core::sys::set_xattr(
                    &upper,
                    OsStr::new("user.containers.override_stat"),
                    identity,
                    0,
                )
                .unwrap();
            }
            let fs = parent_cache_fixture(temp.path());
            (temp, fs, root_context())
        }

        fn assert_root_still_supports_file_lifecycle(fs: &OverlayFs, ctx: Context) {
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"result.tmp",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            fs.rename(
                ctx,
                fuse::ROOT_ID,
                c"result.tmp",
                fuse::ROOT_ID,
                c"result",
                0,
            )
            .unwrap();
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            fs.unlink(ctx, fuse::ROOT_ID, c"result").unwrap();
            fs.forget(ctx, entry.inode, 1);
        }

        #[test]
        fn root_missing_xattr_queries_preserve_borrowed_reference() {
            let (_temp, fs, ctx) = fixture(None);
            for _ in 0..16 {
                assert_eq!(
                    fs.getxattr(ctx, fuse::ROOT_ID, c"user.missing_root_test", 0)
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::ENODATA)
                );
            }
            assert_root_still_supports_file_lifecycle(&fs, ctx);
        }

        #[test]
        fn root_xattr_listing_preserves_borrowed_reference() {
            let (_temp, fs, ctx) = fixture(None);
            for _ in 0..16 {
                fs.listxattr(ctx, fuse::ROOT_ID, 0).unwrap();
            }
            assert_root_still_supports_file_lifecycle(&fs, ctx);
        }

        #[test]
        fn root_metadata_changes_preserve_borrowed_reference() {
            let (_temp, fs, ctx) = fixture(None);
            for _ in 0..16 {
                fs.setxattr(ctx, fuse::ROOT_ID, c"user.root_test", b"value", 0)
                    .unwrap();
                fs.getxattr(ctx, fuse::ROOT_ID, c"user.root_test", 5)
                    .unwrap();
                fs.removexattr(ctx, fuse::ROOT_ID, c"user.root_test")
                    .unwrap();
                assert_eq!(
                    fs.removexattr(ctx, fuse::ROOT_ID, c"user.root_test")
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::ENODATA)
                );
                let attr = fs.getattr(ctx, fuse::ROOT_ID, None).unwrap().0;
                fs.setattr(ctx, fuse::ROOT_ID, attr, None, SetattrValid::MODE)
                    .unwrap();
            }
            assert_root_still_supports_file_lifecycle(&fs, ctx);
        }

        #[test]
        fn root_failed_readlink_preserves_borrowed_reference() {
            let (_temp, fs, ctx) = fixture(None);
            let expected = fs.layers[0]
                .readlink(ctx, fuse::ROOT_ID)
                .unwrap_err()
                .raw_os_error();
            assert_ne!(expected, Some(libc::EBADF));
            for _ in 0..16 {
                assert_eq!(
                    fs.readlink(ctx, fuse::ROOT_ID)
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    expected
                );
            }
            assert_root_still_supports_file_lifecycle(&fs, ctx);
        }

        #[test]
        fn non_root_xattr_queries_release_owned_references() {
            let (temp, fs, ctx) = fixture(None);
            std::fs::write(temp.path().join("upper/file"), b"data").unwrap();
            let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            let native = fs.layers[0].lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            for _ in 0..16 {
                assert_eq!(
                    fs.getxattr(ctx, entry.inode, c"user.missing_root_test", 0)
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::ENODATA)
                );
                fs.listxattr(ctx, entry.inode, 0).unwrap();
            }
            fs.layers[0].forget(ctx, native.inode, 1);
            assert_eq!(
                fs.layers[0]
                    .getattr(ctx, native.inode, None)
                    .err()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EBADF)
            );
            fs.forget(ctx, entry.inode, 1);
        }

        #[test]
        fn root_open_release_preserves_borrowed_reference() {
            let (_temp, fs, ctx) = fixture(None);
            for _ in 0..16 {
                let (handle, _) = fs
                    .open(ctx, fuse::ROOT_ID, false, libc::O_RDONLY as u32)
                    .unwrap();
                fs.release(
                    ctx,
                    fuse::ROOT_ID,
                    libc::O_RDONLY as u32,
                    handle.unwrap(),
                    false,
                    false,
                    None,
                )
                .unwrap();
            }
            assert_root_still_supports_file_lifecycle(&fs, ctx);
        }

        #[test]
        fn private_native_backing_preserves_directory_modes_and_guest_access() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let (temp, fs, ctx) = fixture(None);
            drop(fs);
            let lower = temp.path().join("lower");
            let upper = temp.path().join("upper");
            std::fs::create_dir(lower.join("readonly")).unwrap();
            std::fs::set_permissions(
                lower.join("readonly"),
                std::fs::Permissions::from_mode(0o555),
            )
            .unwrap();
            std::fs::set_permissions(&lower, std::fs::Permissions::from_mode(0o555)).unwrap();
            let layout =
                pvisor_overlay_core::OverlayLayout::new(vec![lower.clone()], lower.clone())
                    .unwrap()
                    .with_private_backing();
            drop(OverlayCore::new_for_layout(layout, upper.clone(), None, vec![], None).unwrap());
            let fs = parent_cache_fixture(temp.path());
            assert!(fs.virtual_metadata);
            let root = fs.getattr(ctx, fuse::ROOT_ID, None).unwrap().0;
            assert_eq!(root.st_mode & 0o7777, 0o555);
            assert_eq!(std::fs::metadata(&upper).unwrap().mode() & 0o7777, 0o700);
            let directory = fs.lookup(ctx, fuse::ROOT_ID, c"readonly").unwrap();
            let child = fs
                .mkdir(
                    ctx,
                    directory.inode,
                    c"child",
                    0o000,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(child.attr.st_mode & 0o7777, 0);
            let native = upper.join("readonly/child");
            assert_eq!(std::fs::metadata(&native).unwrap().mode() & 0o7777, 0o700);
            let stranger = Context {
                uid: 12345,
                gid: 12345,
                ..ctx
            };
            assert_eq!(
                fs.access(stranger, child.inode, libc::W_OK as u32)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EACCES)
            );
            let mut requested = child.attr;
            requested.st_mode = libc::S_IFDIR | 0o555;
            let updated = fs
                .setattr(ctx, child.inode, requested, None, SetattrValid::MODE)
                .unwrap()
                .0;
            assert_eq!(updated.st_mode & 0o7777, 0o555);
            assert_eq!(
                fs.getattr(ctx, child.inode, None).unwrap().0.st_mode & 0o7777,
                0o555
            );
            assert_eq!(std::fs::metadata(&native).unwrap().mode() & 0o7777, 0o700);
            fs.mkdir(
                ctx,
                child.inode,
                c"grandchild",
                0o755,
                0,
                Extensions::default(),
            )
            .unwrap();
            for key in [
                c"user.pvisor.private_backing",
                c"user.containers.override_stat",
            ] {
                assert_eq!(
                    fs.setxattr(ctx, fuse::ROOT_ID, key, b"forged", 0)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EPERM)
                );
                assert_eq!(
                    fs.removexattr(ctx, fuse::ROOT_ID, key)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EPERM)
                );
                assert_eq!(
                    fs.getxattr(ctx, fuse::ROOT_ID, key, 128)
                        .err()
                        .expect("private xattr must be hidden")
                        .raw_os_error(),
                    Some(libc::ENODATA)
                );
            }
            let ListxattrReply::Count(count) = fs.listxattr(ctx, fuse::ROOT_ID, 0).unwrap() else {
                panic!("expected count")
            };
            assert_eq!(count, 0);
            assert_eq!(
                std::fs::metadata(lower.join("readonly")).unwrap().mode() & 0o7777,
                0o555
            );
            std::fs::set_permissions(&lower, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(
                lower.join("readonly"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }

        #[test]
        fn private_mknod_preserves_guest_identity_without_host_setid() {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let (temp, fs, root) = fixture(Some(b"0:4242:042777"));
            assert!(fs.virtual_metadata);
            let guest = Context {
                uid: 70,
                gid: 70,
                pid: 123,
            };
            for (name, kind) in [(c"socket", libc::S_IFSOCK), (c"regular", libc::S_IFREG)] {
                let created = fs
                    .mknod(
                        guest,
                        fuse::ROOT_ID,
                        name,
                        kind | 0o666,
                        0,
                        0o027,
                        Extensions::default(),
                    )
                    .unwrap();
                assert_eq!(created.attr.st_uid, 70);
                assert_eq!(
                    created.attr.st_gid, 4242,
                    "inherit the guest parent's setgid group"
                );
                assert_eq!(created.attr.st_mode, kind | 0o640);
                let path = temp
                    .path()
                    .join("upper")
                    .join(OsStr::from_bytes(name.to_bytes()));
                let native = std::fs::symlink_metadata(&path).unwrap();
                assert_eq!(native.uid(), unsafe { libc::geteuid() });
                assert_eq!(native.mode() & 0o7777, 0o600);
                assert_eq!(native.file_type().is_socket(), kind == libc::S_IFSOCK);
                let observed = fs.getattr(guest, created.inode, None).unwrap().0;
                assert_eq!(observed.st_uid, 70);
                assert_eq!(observed.st_gid, 4242);
                assert_eq!(observed.st_mode, kind | 0o640);
                let stranger = Context {
                    uid: 71,
                    gid: 71,
                    ..guest
                };
                assert_eq!(
                    fs.access(stranger, created.inode, libc::W_OK as u32)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EACCES)
                );
                fs.forget(guest, created.inode, 1);
            }
            drop(fs);
            let reopened = parent_cache_fixture(temp.path());
            for (name, kind) in [(c"socket", libc::S_IFSOCK), (c"regular", libc::S_IFREG)] {
                let entry = reopened.lookup(root, fuse::ROOT_ID, name).unwrap();
                assert_eq!(entry.attr.st_uid, 70);
                assert_eq!(entry.attr.st_gid, 4242);
                assert_eq!(entry.attr.st_mode, kind | 0o640);
            }
        }

        #[test]
        fn virtual_metadata_rejects_native_posix_acl_without_changing_guest_mode() {
            let (_temp, fs, root) = fixture(Some(b"0:0:040755"));
            let (entry, handle, _) = fs
                .create(
                    root,
                    fuse::ROOT_ID,
                    c"acl-temp",
                    libc::S_IFREG,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            let acl = [
                2, 0, 0, 0, 1, 0, 6, 0, 255, 255, 255, 255, 4, 0, 4, 0, 255, 255, 255, 255, 32, 0,
                4, 0, 255, 255, 255, 255,
            ];
            for name in [c"system.posix_acl_access", c"system.posix_acl_default"] {
                assert_eq!(
                    fs.setxattr(root, entry.inode, name, &acl, 0)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EOPNOTSUPP)
                );
                assert_eq!(
                    fs.getxattr(root, entry.inode, name, 0)
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::EOPNOTSUPP)
                );
                assert_eq!(
                    fs.removexattr(root, entry.inode, name)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EOPNOTSUPP)
                );
            }
            let mut attr = fs.getattr(root, entry.inode, handle).unwrap().0;
            assert_eq!(attr.st_mode & 0o7777, 0);
            attr.st_mode |= 0o644;
            fs.setattr(root, entry.inode, attr, handle, SetattrValid::MODE)
                .unwrap();
            assert_eq!(
                fs.getattr(root, entry.inode, handle).unwrap().0.st_mode & 0o7777,
                0o644
            );
            fs.release(
                root,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
        }

        #[test]
        fn private_symlink_chown_preserves_target_and_survives_rename_and_reopen() {
            use std::os::unix::fs::{symlink, MetadataExt};
            let (temp, fs, root) = fixture(Some(b"0:0:040755"));
            let lower = temp.path().join("lower");
            let upper = temp.path().join("upper");
            std::fs::write(lower.join("target"), b"unchanged target").unwrap();
            symlink("target", lower.join("link")).unwrap();
            let target = std::fs::metadata(lower.join("target")).unwrap();
            let original = std::fs::symlink_metadata(lower.join("link")).unwrap();
            let config = fs.snapshot_config.clone();
            let entry = fs.lookup(root, fuse::ROOT_ID, c"link").unwrap();
            let mut requested = entry.attr;
            requested.st_uid = 7474;
            requested.st_gid = 7475;
            let updated = fs
                .setattr(
                    root,
                    entry.inode,
                    requested,
                    None,
                    SetattrValid::UID | SetattrValid::GID,
                )
                .unwrap()
                .0;
            assert_eq!((updated.st_uid, updated.st_gid), (7474, 7475));
            let native = std::fs::symlink_metadata(upper.join("link")).unwrap();
            assert_eq!(
                (native.uid(), native.gid()),
                (original.uid(), original.gid())
            );
            assert_eq!(
                std::fs::read_link(upper.join("link")).unwrap(),
                Path::new("target")
            );
            let after = std::fs::metadata(lower.join("target")).unwrap();
            assert_eq!(
                (after.uid(), after.gid(), after.mode()),
                (target.uid(), target.gid(), target.mode())
            );
            assert_eq!(
                std::fs::read(lower.join("target")).unwrap(),
                b"unchanged target"
            );
            let owner = Context {
                uid: 7474,
                gid: 7475,
                ..root
            };
            requested.st_uid = 9999;
            assert_eq!(
                fs.setattr(owner, entry.inode, requested, None, SetattrValid::UID)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EPERM)
            );
            fs.rename(root, fuse::ROOT_ID, c"link", fuse::ROOT_ID, c"moved", 0)
                .unwrap();
            assert!(fs
                .lookup(root, fuse::ROOT_ID, c".wh..pvisor-socket-metadata")
                .is_err());
            drop(fs);
            let reopened = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            reopened.init(FsOptions::empty()).unwrap();
            let moved = reopened.lookup(root, fuse::ROOT_ID, c"moved").unwrap();
            assert_eq!((moved.attr.st_uid, moved.attr.st_gid), (7474, 7475));
            assert_eq!(reopened.readlink(root, moved.inode).unwrap(), b"target");
            reopened.unlink(root, fuse::ROOT_ID, c"moved").unwrap();
            symlink("replacement-target", upper.join("moved")).unwrap();
            let fresh = reopened.lookup(root, fuse::ROOT_ID, c"moved").unwrap();
            let native = std::fs::symlink_metadata(upper.join("moved")).unwrap();
            assert_eq!(
                (fresh.attr.st_uid, fresh.attr.st_gid),
                (native.uid(), native.gid())
            );
        }

        #[test]
        fn private_socket_catalog_preserves_aliases_modes_and_namespace_secrecy() {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let (temp, fs, root) = fixture(Some(b"0:0:040755"));
            // The general fixture denies some paths, which deliberately disables
            // every hardlink operation. This case exercises an unrestricted
            // private image while keeping Core's reserved-name guards.
            let mut config = fs.snapshot_config.clone();
            config.access_policy = Default::default();
            drop(fs);
            let fs = OverlayFs::new(config.clone(), Arc::new(InodeAllocator::new())).unwrap();
            fs.init(FsOptions::empty()).unwrap();
            let guest = Context {
                uid: 70,
                gid: 70,
                pid: 123,
            };
            let socket = fs
                .mknod(
                    guest,
                    fuse::ROOT_ID,
                    c"socket",
                    libc::S_IFSOCK | 0o644,
                    0,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            let alias = fs
                .link(root, socket.inode, fuse::ROOT_ID, c"alias")
                .unwrap();
            assert_eq!((alias.attr.st_uid, alias.attr.st_gid), (70, 70));
            let mut requested = socket.attr;
            requested.st_uid = 88;
            requested.st_gid = 99;
            requested.st_mode = libc::S_IFSOCK | 0o640;
            fs.setattr(
                root,
                socket.inode,
                requested,
                None,
                SetattrValid::UID | SetattrValid::GID | SetattrValid::MODE,
            )
            .unwrap();
            let observed = fs.getattr(root, alias.inode, None).unwrap().0;
            assert_eq!(
                (observed.st_uid, observed.st_gid, observed.st_mode),
                (88, 99, libc::S_IFSOCK | 0o640)
            );
            let native = std::fs::symlink_metadata(temp.path().join("upper/socket")).unwrap();
            assert!(native.file_type().is_socket());
            assert_eq!(native.uid(), unsafe { libc::geteuid() });
            assert_eq!(native.mode() & 0o7777, 0o600);
            assert!(
                pvisor_overlay_core::sys::get_xattr(
                    &temp.path().join("upper/socket"),
                    OsStr::new("user.containers.override_stat"),
                )
                .is_err(),
                "socket identities must not require native user xattrs"
            );
            let name = c".wh..pvisor-socket-metadata";
            assert!(fs.lookup(root, fuse::ROOT_ID, name).is_err());
            assert!(fs
                .mkdir(root, fuse::ROOT_ID, name, 0o700, 0, Extensions::default())
                .is_err());
            let handle = fs.opendir(root, fuse::ROOT_ID, 0).unwrap().0.unwrap();
            fs.readdir(root, fuse::ROOT_ID, handle, 4096, 0, |entry| {
                assert!(!entry.name.starts_with(b".wh."));
                Ok(1)
            })
            .unwrap();
            fs.releasedir(root, fuse::ROOT_ID, 0, handle).unwrap();
            fs.rename(root, fuse::ROOT_ID, c"alias", fuse::ROOT_ID, c"moved", 0)
                .unwrap();
            fs.unlink(root, fuse::ROOT_ID, c"socket").unwrap();
            drop(fs);
            let reopened = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            reopened.init(FsOptions::empty()).unwrap();
            let moved = reopened.lookup(root, fuse::ROOT_ID, c"moved").unwrap();
            assert_eq!(
                (moved.attr.st_uid, moved.attr.st_gid, moved.attr.st_mode),
                (88, 99, libc::S_IFSOCK | 0o640)
            );
        }

        fn truncate_detached(replace: bool) {
            let (temp, fs, ctx) = fixture(None);
            let upper = temp.path().join("upper");
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            std::fs::write(upper.join("file"), b"original").unwrap();
            if replace {
                std::fs::write(upper.join("replacement"), b"replacement").unwrap();
                fs.rename(
                    ctx,
                    fuse::ROOT_ID,
                    c"replacement",
                    fuse::ROOT_ID,
                    c"file",
                    0,
                )
                .unwrap();
            } else {
                fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
            }
            let mut attr = fs.getattr(ctx, entry.inode, handle).unwrap().0;
            assert_eq!(attr.st_nlink, 0);
            attr.st_size = 2;
            let result = fs.setattr(ctx, entry.inode, attr, handle, SetattrValid::SIZE);
            assert!(
                result.is_ok(),
                "ftruncate on a valid detached writable handle: {result:?}"
            );
            assert_eq!(fs.getattr(ctx, entry.inode, handle).unwrap().0.st_size, 2);
            if replace {
                assert_eq!(std::fs::read(upper.join("file")).unwrap(), b"replacement");
            } else {
                assert!(!upper.join("file").exists());
            }
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
        }
        #[test]
        fn truncate_unlink() {
            truncate_detached(false);
        }
        #[test]
        fn truncate_replacement() {
            truncate_detached(true);
        }

        #[test]
        fn truncate_detached_waits_for_io_on_another_open_handle() {
            use std::sync::mpsc::channel;
            use std::time::Instant;

            let (temp, fs, ctx) = fixture(None);
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            let handle = handle.unwrap();
            std::fs::write(temp.path().join("upper/file"), b"original").unwrap();
            let alias = fs
                .open(ctx, entry.inode, false, libc::O_RDWR as u32)
                .unwrap()
                .0
                .unwrap();
            fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
            let mut attr = fs.getattr(ctx, entry.inode, Some(handle)).unwrap().0;
            attr.st_size = 2;
            let lease = fs.file_io_lease(alias).unwrap();
            let (sent, received) = channel();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    sent.send(fs.setattr(ctx, entry.inode, attr, Some(handle), SetattrValid::SIZE))
                        .unwrap();
                });
                let deadline = Instant::now() + Duration::from_secs(2);
                let fenced = loop {
                    if fs
                        .io_activity
                        .state
                        .lock()
                        .unwrap()
                        .blocked
                        .contains_key(&alias)
                    {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::yield_now();
                };
                let premature = received.try_recv();
                drop(lease);
                let result = received.recv_timeout(Duration::from_secs(2));
                assert!(fenced, "truncate must fence I/O through every open alias");
                assert!(
                    premature.is_err(),
                    "truncate completed before admitted I/O drained"
                );
                assert_eq!(
                    result.expect("truncate did not resume").unwrap().0.st_size,
                    2
                );
            });
            assert_eq!(
                fs.getattr(ctx, entry.inode, Some(alias)).unwrap().0.st_size,
                2
            );
            assert!(!temp.path().join("upper/file").exists());
            for id in [handle, alias] {
                fs.release(
                    ctx,
                    entry.inode,
                    libc::O_RDWR as u32,
                    id,
                    false,
                    false,
                    None,
                )
                .unwrap();
            }
        }

        #[test]
        fn truncate_live_and_path_default() {
            let (temp, fs, ctx) = fixture(None);
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            std::fs::write(temp.path().join("upper/file"), b"original").unwrap();
            for (fh, size) in [(None, 5), (handle, 2)] {
                let mut attr = fs.getattr(ctx, entry.inode, handle).unwrap().0;
                attr.st_size = size;
                fs.setattr(ctx, entry.inode, attr, fh, SetattrValid::SIZE)
                    .unwrap();
                assert_eq!(
                    std::fs::metadata(temp.path().join("upper/file"))
                        .unwrap()
                        .len(),
                    size as u64
                );
            }
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
        }

        #[test]
        fn truncate_rejects_bad_handles() {
            let (temp, fs, ctx) = fixture(None);
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            std::fs::write(temp.path().join("upper/file"), b"original").unwrap();
            std::fs::write(temp.path().join("upper/other"), b"other").unwrap();
            let other = fs.lookup(ctx, fuse::ROOT_ID, c"other").unwrap();
            let mut attr = other.attr;
            attr.st_size = 1;
            for (inode, fh) in [(other.inode, handle), (entry.inode, Some(u64::MAX))] {
                assert_eq!(
                    fs.setattr(ctx, inode, attr, fh, SetattrValid::SIZE)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EBADF)
                );
            }
            assert_eq!(
                std::fs::read(temp.path().join("upper/file")).unwrap(),
                b"original"
            );
            assert_eq!(
                std::fs::read(temp.path().join("upper/other")).unwrap(),
                b"other"
            );
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
        }

        #[test]
        fn truncate_readonly_upper_and_lower() {
            let (temp, fs, ctx) = fixture(None);
            for (directory, name) in [("upper", c"upper-file"), ("lower", c"lower-file")] {
                let path = temp
                    .path()
                    .join(directory)
                    .join(OsStr::from_bytes(name.to_bytes()));
                std::fs::write(&path, b"original").unwrap();
                let entry = fs.lookup(ctx, fuse::ROOT_ID, name).unwrap();
                let (handle, _) = fs
                    .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
                    .unwrap();
                let mut attr = entry.attr;
                attr.st_size = 1;
                assert!(
                    fs.setattr(ctx, entry.inode, attr, handle, SetattrValid::SIZE)
                        .is_err(),
                    "readonly {directory} handle allowed truncate"
                );
                assert_eq!(std::fs::read(path).unwrap(), b"original");
                fs.release(
                    ctx,
                    entry.inode,
                    libc::O_RDONLY as u32,
                    handle.unwrap(),
                    false,
                    false,
                    None,
                )
                .unwrap();
            }
        }

        fn mkdir_virtual(setgid: bool) {
            let marker = if setgid {
                b"1234:2345:42777".as_slice()
            } else {
                b"1234:2345:40777".as_slice()
            };
            let (temp, fs, ctx) = fixture(Some(marker));
            let entry = fs
                .mkdir(
                    ctx,
                    fuse::ROOT_ID,
                    c"created",
                    0o755,
                    0o022,
                    Extensions::default(),
                )
                .unwrap();
            let expected_gid = if setgid { 2345 } else { 0 };
            assert_eq!(
                (entry.attr.st_uid, entry.attr.st_gid),
                (0, expected_gid),
                "guest creator and virtual parent group"
            );
            assert_eq!(
                entry.attr.st_mode & 0o7777,
                if setgid { 0o2755 } else { 0o755 }
            );
            let again = fs.lookup(ctx, fuse::ROOT_ID, c"created").unwrap();
            assert_eq!((again.attr.st_uid, again.attr.st_gid), (0, expected_gid));
            let identity = pvisor_overlay_core::sys::get_xattr(
                &temp.path().join("upper/created"),
                OsStr::new("user.containers.override_stat"),
            )
            .unwrap();
            let identity = backend::UnixIdentity::parse(&identity).unwrap();
            assert_eq!((identity.uid, identity.gid), (0, expected_gid));
        }
        #[test]
        fn mkdir_virtual_owner() {
            mkdir_virtual(false);
        }
        #[test]
        fn mkdir_virtual_setgid() {
            mkdir_virtual(true);
        }

        #[test]
        fn virtual_chmod_zero_keeps_backend_access_and_guest_denial() {
            let (temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            std::fs::write(temp.path().join("upper/file"), b"private payload").unwrap();
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            let mut requested = entry.attr;
            requested.st_mode = libc::S_IFREG;
            let (changed, _) = fs
                .setattr(ctx, entry.inode, requested, None, SetattrValid::MODE)
                .unwrap();
            assert_eq!(changed.st_mode & 0o7777, 0);
            assert_eq!(
                fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                0
            );
            let outsider = Context {
                uid: 1234,
                gid: 2345,
                ..ctx
            };
            assert_eq!(
                fs.access(outsider, entry.inode, libc::R_OK as u32)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EACCES)
            );
            fs.access(ctx, entry.inode, (libc::R_OK | libc::W_OK) as u32)
                .unwrap();
            let (handle, _) = fs
                .open(ctx, entry.inode, false, libc::O_RDWR as u32)
                .unwrap();
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                std::fs::read(temp.path().join("upper/file")).unwrap(),
                b"private payload"
            );
        }

        #[test]
        fn virtual_truncate_clears_privilege_bits_with_and_without_file_handle() {
            for use_handle in [false, true] {
                let (_temp, fs, ctx) = fixture(Some(b"0:0:40755"));
                let flags = libc::O_RDWR as u32;
                let (entry, handle, _) = fs
                    .create(
                        ctx,
                        fuse::ROOT_ID,
                        c"file",
                        libc::S_IFREG | 0o6755,
                        false,
                        flags,
                        0,
                        Extensions::default(),
                    )
                    .unwrap();
                let mut requested = entry.attr;
                requested.st_size = 123;
                let changed = fs
                    .setattr(
                        ctx,
                        entry.inode,
                        requested,
                        if use_handle { handle } else { None },
                        SetattrValid::SIZE,
                    )
                    .unwrap()
                    .0;
                assert_eq!(changed.st_size, 123);
                assert_eq!(changed.st_mode & 0o7777, 0o755);
                assert_eq!(
                    fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                    0o755
                );
                fs.release(ctx, entry.inode, flags, handle.unwrap(), false, false, None)
                    .unwrap();
            }
        }

        #[test]
        fn virtual_nonroot_create_uses_private_host_owner_and_preserves_guest_identity() {
            let (temp, fs, root) = fixture(Some(b"0:456:42777"));
            let creator = Context {
                uid: 1234,
                gid: 2345,
                ..root
            };
            let directory = fs
                .mkdir(
                    creator,
                    fuse::ROOT_ID,
                    c"owned",
                    0o777,
                    0o022,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(
                (
                    directory.attr.st_uid,
                    directory.attr.st_gid,
                    directory.attr.st_mode & 0o7777
                ),
                (1234, 456, 0o2755)
            );
            let flags = libc::O_RDWR as u32;
            let (entry, handle, _) = fs
                .create(
                    creator,
                    directory.inode,
                    c"file",
                    libc::S_IFREG | 0o666,
                    false,
                    flags,
                    0o027,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(
                (
                    entry.attr.st_uid,
                    entry.attr.st_gid,
                    entry.attr.st_mode & 0o7777
                ),
                (1234, 456, 0o640)
            );
            let outsider = Context {
                uid: 9876,
                gid: 8765,
                ..root
            };
            assert_eq!(
                fs.access(outsider, entry.inode, libc::R_OK as u32)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EACCES)
            );
            fs.access(creator, entry.inode, (libc::R_OK | libc::W_OK) as u32)
                .unwrap();
            fs.release(
                creator,
                entry.inode,
                flags,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            let native = std::fs::metadata(temp.path().join("upper/owned/file")).unwrap();
            assert_eq!(native.uid(), unsafe { libc::getuid() });
            assert_eq!(native.mode() & 0o7777, 0o600);
            // Plain host shares keep their existing native credential rules.
            if unsafe { libc::geteuid() } != 0 {
                let (_temp, plain, _) = fixture(None);
                assert_eq!(
                    plain
                        .mkdir(
                            creator,
                            fuse::ROOT_ID,
                            c"denied",
                            0o755,
                            0,
                            Extensions::default()
                        )
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(libc::EPERM)
                );
            }
        }

        #[test]
        fn fresh_create_publishes_one_lookup_for_the_open_inode() {
            let (_temp, fs, ctx) = fixture(None);
            let flags = (libc::O_RDWR | libc::O_EXCL) as u32;
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"fresh",
                    libc::S_IFREG | 0o600,
                    false,
                    flags,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            let handle = handle.unwrap();
            assert_eq!(fs.nodes.lock().unwrap().lookup_refs[&entry.inode], 1);
            let (opened, _) = fs.getattr(ctx, entry.inode, Some(handle)).unwrap();
            assert_eq!(opened.st_ino, entry.attr.st_ino);
            let looked_up = fs.lookup(ctx, fuse::ROOT_ID, c"fresh").unwrap();
            assert_eq!(looked_up.inode, entry.inode);
            assert_eq!(fs.nodes.lock().unwrap().lookup_refs[&entry.inode], 2);
            fs.release(ctx, entry.inode, flags, handle, false, false, None)
                .unwrap();
            fs.forget(ctx, entry.inode, 2);
            assert!(!fs.nodes.lock().unwrap().lookup_refs.contains_key(&entry.inode));
        }

        #[test]
        fn create_existing_lower_preserves_bytes_and_honors_exclusive_open() {
            for extra in [
                0,
                bindings::LINUX_O_APPEND,
                bindings::LINUX_O_TRUNC,
                bindings::LINUX_O_EXCL,
            ] {
                let (temp, fs, ctx) = fixture(None);
                std::fs::write(temp.path().join("lower/existing"), b"unchanged lower bytes")
                    .unwrap();
                let flags = (libc::O_RDWR | extra) as u32;
                let created = fs.create(
                    ctx,
                    fuse::ROOT_ID,
                    c"existing",
                    libc::S_IFREG | 0o600,
                    false,
                    flags,
                    0,
                    Extensions::default(),
                );
                if extra == bindings::LINUX_O_EXCL {
                    assert_eq!(created.err().unwrap().raw_os_error(), Some(libc::EEXIST));
                    assert!(!temp.path().join("upper/existing").exists());
                } else {
                    let (entry, handle, _) = created.unwrap();
                    let expected = if extra == bindings::LINUX_O_TRUNC {
                        b"".as_slice()
                    } else {
                        b"unchanged lower bytes".as_slice()
                    };
                    assert_eq!(
                        correctness_read(&fs, ctx, entry.inode, handle.unwrap()),
                        expected
                    );
                    fs.release(ctx, entry.inode, flags, handle.unwrap(), false, false, None)
                        .unwrap();
                }
                assert_eq!(
                    std::fs::read(temp.path().join("lower/existing")).unwrap(),
                    b"unchanged lower bytes"
                );
            }
        }

        #[test]
        fn virtual_open_and_write_kill_privileges_on_the_owned_inode() {
            let (temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            let flags = libc::O_RDWR as u32;
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"privileged",
                    libc::S_IFREG | 0o6755,
                    false,
                    flags,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            let handle = handle.unwrap();
            fs.write(
                ctx,
                entry.inode,
                handle,
                WriteReader(io::Cursor::new(vec![])),
                0,
                0,
                None,
                false,
                true,
                flags,
            )
            .unwrap();
            assert_eq!(
                fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                0o6755,
                "zero-length WRITE must leave the mode alone"
            );
            fs.write(
                ctx,
                entry.inode,
                handle,
                WriteReader(io::Cursor::new(b"X".to_vec())),
                1,
                0,
                None,
                false,
                true,
                flags,
            )
            .unwrap();
            assert_eq!(
                fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                0o755
            );
            let mut mode = entry.attr;
            mode.st_mode = libc::S_IFREG | 0o6755;
            fs.setattr(ctx, entry.inode, mode, None, SetattrValid::MODE)
                .unwrap();
            let (opened, _) = fs
                .open(ctx, entry.inode, true, flags | libc::O_TRUNC as u32)
                .unwrap();
            assert_eq!(
                fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                0o755
            );
            fs.release(ctx, entry.inode, flags, opened.unwrap(), false, false, None)
                .unwrap();
            fs.setattr(ctx, entry.inode, mode, None, SetattrValid::MODE)
                .unwrap();
            fs.unlink(ctx, fuse::ROOT_ID, c"privileged").unwrap();
            let (replacement, other, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"privileged",
                    libc::S_IFREG | 0o6755,
                    false,
                    flags,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            fs.write(
                ctx,
                entry.inode,
                handle,
                WriteReader(io::Cursor::new(b"Y".to_vec())),
                1,
                0,
                None,
                false,
                true,
                flags,
            )
            .unwrap();
            assert_eq!(
                fs.getattr(ctx, replacement.inode, None).unwrap().0.st_mode & 0o7777,
                0o6755,
                "orphaned WRITE changed the replacement's mode"
            );
            assert_eq!(
                std::fs::read(temp.path().join("upper/privileged")).unwrap(),
                b""
            );
            fs.release(
                ctx,
                replacement.inode,
                flags,
                other.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            fs.release(ctx, entry.inode, flags, handle, false, false, None)
                .unwrap();
        }

        #[test]
        fn virtual_create_existing_preserves_mode_and_obeys_kill_privilege_request() {
            let (_temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            let flags = libc::O_RDWR as u32;
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"privileged",
                    libc::S_IFREG | 0o6755,
                    false,
                    flags,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            fs.release(ctx, entry.inode, flags, handle.unwrap(), false, false, None)
                .unwrap();
            let (same, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"privileged",
                    libc::S_IFREG | 0o600,
                    false,
                    flags,
                    0o777,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(
                same.attr.st_mode & 0o7777,
                0o6755,
                "O_CREAT must not reset an existing file's mode"
            );
            fs.release(ctx, same.inode, flags, handle.unwrap(), false, false, None)
                .unwrap();
            let (changed, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"privileged",
                    libc::S_IFREG | 0o600,
                    true,
                    flags | libc::O_TRUNC as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(
                changed.attr.st_mode & 0o7777,
                0o755,
                "kill_priv must clear virtual setuid/setgid bits"
            );
            fs.release(
                ctx,
                changed.inode,
                flags,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                fs.getattr(ctx, changed.inode, None).unwrap().0.st_mode & 0o7777,
                0o755
            );
        }

        #[test]
        fn virtual_create_and_mkdir_zero_preserve_guest_modes_and_host_traversal() {
            let (temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            let directory = fs
                .mkdir(
                    ctx,
                    fuse::ROOT_ID,
                    c"locked",
                    0,
                    0o777,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(directory.attr.st_mode & 0o7777, 0);
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    directory.inode,
                    c"file",
                    libc::S_IFREG,
                    false,
                    libc::O_RDWR as u32,
                    0o777,
                    Extensions::default(),
                )
                .unwrap();
            assert_eq!(entry.attr.st_mode & 0o7777, 0);
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            let (handle, _) = fs
                .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
                .unwrap();
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDONLY as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                std::fs::read(temp.path().join("upper/locked/file")).unwrap(),
                b""
            );
            let outsider = Context {
                uid: 1234,
                gid: 2345,
                ..ctx
            };
            assert_eq!(
                fs.access(outsider, directory.inode, libc::X_OK as u32)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EACCES)
            );
        }

        #[test]
        fn chown_virtual_upper_retains_host_owner_and_updates_aliases() {
            let (temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            // Image mounts have no protected host paths. The general fixture's
            // private-path policy deliberately rejects hardlinks altogether.
            let mut config = fs.snapshot_config.clone();
            config.excluded_paths.clear();
            config.access_policy = pvisor_overlay_core::FileAccessPolicy::default();
            drop(fs);
            let fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            fs.init(FsOptions::empty()).unwrap();
            let file = temp.path().join("upper/file");
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"file",
                    libc::S_IFREG | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            let native = std::fs::metadata(&file).unwrap();
            fs.link(ctx, entry.inode, fuse::ROOT_ID, c"alias").unwrap();
            let mut requested = entry.attr;
            requested.st_uid = 123;
            requested.st_gid = 456;
            let (updated, _) = fs
                .setattr(
                    ctx,
                    entry.inode,
                    requested,
                    None,
                    SetattrValid::UID | SetattrValid::GID,
                )
                .unwrap();
            assert_eq!((updated.st_uid, updated.st_gid), (123, 456));
            let alias = fs.lookup(ctx, fuse::ROOT_ID, c"alias").unwrap();
            assert_eq!((alias.attr.st_uid, alias.attr.st_gid), (123, 456));
            let after = std::fs::metadata(&file).unwrap();
            assert_eq!((after.uid(), after.gid()), (native.uid(), native.gid()));
            assert_eq!(std::fs::read(&file).unwrap(), b"");

            let unprivileged = Context {
                uid: 123,
                gid: 456,
                ..ctx
            };
            requested = updated;
            requested.st_uid = 789;
            assert_eq!(
                fs.setattr(
                    unprivileged,
                    entry.inode,
                    requested,
                    None,
                    SetattrValid::UID,
                )
                .unwrap_err()
                .raw_os_error(),
                Some(libc::EPERM)
            );
            assert_eq!(fs.getattr(ctx, entry.inode, None).unwrap().0.st_uid, 123);
        }

        #[test]
        fn chown_virtual_lower_copies_up_and_clears_privilege_bits() {
            let (temp, fs, ctx) = fixture(Some(b"0:0:40755"));
            let lower = temp.path().join("lower/file");
            std::fs::write(&lower, b"immutable lower").unwrap();
            pvisor_overlay_core::sys::set_xattr(
                &lower,
                OsStr::new("user.containers.override_stat"),
                b"123:456:106750",
                0,
            )
            .unwrap();
            let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            let mut requested = entry.attr;
            requested.st_uid = 789;
            let kernel_authorized = Context {
                uid: u32::MAX,
                gid: u32::MAX,
                ..ctx
            };
            let (updated, _) = fs
                .setattr(
                    kernel_authorized,
                    entry.inode,
                    requested,
                    None,
                    SetattrValid::UID,
                )
                .unwrap();
            assert_eq!((updated.st_uid, updated.st_gid), (789, 456));
            assert_eq!(updated.st_mode & 0o7777, 0o750);
            assert_eq!(
                fs.getattr(ctx, entry.inode, None).unwrap().0.st_mode & 0o7777,
                0o750
            );
            assert_eq!(
                pvisor_overlay_core::sys::get_xattr(
                    &lower,
                    OsStr::new("user.containers.override_stat"),
                )
                .unwrap(),
                b"123:456:106750"
            );
            assert_eq!(
                std::fs::read(temp.path().join("upper/file")).unwrap(),
                b"immutable lower"
            );
        }

        #[test]
        fn mkdir_default_and_excluded_path() {
            let (temp, fs, ctx) = fixture(None);
            let entry = fs
                .mkdir(
                    ctx,
                    fuse::ROOT_ID,
                    c"created",
                    0o755,
                    0o022,
                    Extensions::default(),
                )
                .unwrap();
            let host = std::fs::metadata(temp.path().join("upper/created")).unwrap();
            assert_eq!(
                (entry.attr.st_uid, entry.attr.st_gid),
                (host.uid(), host.gid())
            );
            assert_eq!(entry.attr.st_mode & 0o7777, 0o755);
            assert!(fs
                .mkdir(
                    ctx,
                    fuse::ROOT_ID,
                    c"private",
                    0o755,
                    0,
                    Extensions::default()
                )
                .is_err());
            assert!(!temp.path().join("upper/private").exists());
        }
    }

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_names_cache_reuses_inventory_but_not_attributes_or_lookup_references() {
        let temp = tempfile::tempdir().unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.configure_directory_names_cache(true);
        let ctx = Context {
            uid: 0,
            gid: 0,
            pid: 1,
        };
        let (first, _) = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap();
        let (second, _) = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap();
        let names = |id| {
            let handles = fs.handles.lock().unwrap();
            match handles.get(&id) {
                Some(Handle::DirectoryNames { names, .. }) => names.clone(),
                _ => panic!("expected names-only directory"),
            }
        };
        let original = names(first.unwrap());
        assert!(Arc::ptr_eq(&original, &names(second.unwrap())));
        assert!(original.iter().any(|name| name == b"existing"));
        let count = fs.nodes.lock().unwrap().by_inode.len();
        assert_eq!(count, 1, "OPENDIR must not acquire child lookup references");
        // Attributes are still obtained by READDIRPLUS, not this names cache.
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_some());
        fs.releasedir(ctx, fuse::ROOT_ID, 0, first.unwrap())
            .unwrap();
        fs.releasedir(ctx, fuse::ROOT_ID, 0, second.unwrap())
            .unwrap();
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), count);
    }

    #[test]
    fn directory_names_cache_always_clears_at_namespace_admission() {
        for policy in [
            pvisor_overlay_core::FileAccessPolicy::default(),
            pvisor_overlay_core::FileAccessPolicy::new(vec!["private/**".into()], vec![]).unwrap(),
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            std::fs::write(temp.path().join("lower/file"), b"retained").unwrap();
            let mut config = parent_cache_fixture(temp.path()).snapshot_config.clone();
            config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
            config.access_policy = policy;
            let mut fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            fs.configure_directory_names_cache(true);
            fs.init(FsOptions::empty()).unwrap();
            for _ in 0..2 {
                let names = {
                    let _read = fs.read_operation().unwrap();
                    fs.directory_names(Path::new("")).unwrap().names
                };
                assert!(names.iter().any(|name| name == b"file"));
                assert!(fs.directory_names_cache.lock().unwrap().entry.is_some());
                let _write = fs.write_namespace_operation().unwrap();
                assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
                assert!(names.iter().any(|name| name == b"file"));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_names_cache_invalidates_before_successful_and_failed_mutations() {
        let temp = tempfile::tempdir().unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.configure_directory_names_cache(true);
        let ctx = Context {
            uid: 0,
            gid: 0,
            pid: 1,
        };
        let (old, _) = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap();
        fs.mkdir(ctx, fuse::ROOT_ID, c"new", 0o755, 0, Extensions::default())
            .unwrap();
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
        let current = {
            let _guard = fs.read_operation().unwrap();
            fs.directory_names(Path::new("")).unwrap()
        };
        assert!(current.names.iter().any(|name| name == b"new"));
        let handles = fs.handles.lock().unwrap();
        match handles.get(&old.unwrap()) {
            Some(Handle::DirectoryNames { names, .. }) => {
                assert!(!names.iter().any(|name| name == b"new"))
            }
            _ => panic!("old enumeration must survive invalidation"),
        }
        drop(handles);
        assert!(fs.unlink(ctx, fuse::ROOT_ID, c"missing").is_err());
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
        fs.releasedir(ctx, fuse::ROOT_ID, 0, old.unwrap()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_names_invalidates_unrelated_changes_and_rename_subtrees() {
        let temp = tempfile::tempdir().unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.configure_directory_names_cache(true);
        let ctx = root_context();
        let dir = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;
        let cache = |fs: &OverlayFs| {
            let _guard = fs.read_operation().unwrap();
            fs.directory_names(Path::new("dir")).unwrap().names
        };
        let initial = cache(&fs);
        fs.mkdir(
            ctx,
            fuse::ROOT_ID,
            c"unrelated",
            0o755,
            0,
            Extensions::default(),
        )
        .unwrap();
        let after_create = cache(&fs);
        assert!(!Arc::ptr_eq(&initial, &after_create));
        fs.rename(ctx, fuse::ROOT_ID, c"unrelated", fuse::ROOT_ID, c"other", 0)
            .unwrap();
        assert!(!Arc::ptr_eq(&after_create, &cache(&fs)));
        fs.mkdir(ctx, dir, c"child", 0o755, 0, Extensions::default())
            .unwrap();
        let changed = cache(&fs);
        assert!(!Arc::ptr_eq(&initial, &changed));
        assert!(changed.iter().any(|name| name == b"child"));
        fs.rename(ctx, fuse::ROOT_ID, c"dir", fuse::ROOT_ID, c"moved", 0)
            .unwrap();
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
        {
            let _guard = fs.read_operation().unwrap();
            fs.directory_names(Path::new("moved")).unwrap();
        }
        fs.snapshot_config.access_policy =
            pvisor_overlay_core::FileAccessPolicy::new(vec!["private/**".into()], vec![]).unwrap();
        assert!(fs.unlink(ctx, dir, c"missing").is_err());
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_names_cache_is_bounded_and_rejects_mutable_lowers() {
        let temp = tempfile::tempdir().unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.snapshot_config.lower_mutability[0] = pvisor_overlay_core::LayerMutability::Mutable;
        fs.configure_directory_names_cache(true);
        assert!(!fs.directory_names_cache_enabled);
        {
            let _guard = fs.read_operation().unwrap();
            fs.directory_names(Path::new("")).unwrap();
        }
        assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
        let snapshot = DirectoryNames {
            path: PathBuf::from("dir"),
            names: Arc::new(vec![vec![b'x'; MAX_DIRECTORY_NAMES_BYTES]]),
            types: Arc::new(vec![libc::DT_REG as u32]),
        };
        assert!(snapshot.retained_bytes() > MAX_DIRECTORY_NAMES_BYTES);
        // Returned and cached snapshots share the allocations, rather than
        // duplicating name payload for every open directory.
        assert_eq!(Arc::strong_count(&snapshot.names), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn overlay_does_not_negotiate_backing_submounts() {
        let temp = tempfile::tempdir().unwrap();
        let fs = negative_entry_fixture(temp.path());
        let options = fs
            .init(FsOptions::SUBMOUNTS | FsOptions::DO_READDIRPLUS)
            .unwrap();
        assert!(
            !options.contains(FsOptions::SUBMOUNTS),
            "copy-up must not turn a backing mount boundary into a new guest device"
        );
        assert!(options.contains(FsOptions::DO_READDIRPLUS));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn created_overlay_entry_drops_only_the_backing_submount_flag() {
        let temp = tempfile::tempdir().unwrap();
        let fs = negative_entry_fixture(temp.path());
        std::fs::create_dir(temp.path().join("upper/created")).unwrap();
        let ctx = Context {
            uid: 0,
            gid: 0,
            pid: 1,
        };
        let mut entry = fs.layers[0].lookup(ctx, fuse::ROOT_ID, c"created").unwrap();
        // Native flags can survive a restored old layer even when new sessions
        // no longer negotiate submounts. Preserve unrelated attribute flags.
        entry.attr_flags = fuse::ATTR_SUBMOUNT | 2;
        let projected = fs.created_entry(PathBuf::from("created"), entry).unwrap();
        assert_eq!(projected.attr_flags, 2);
        assert_eq!(projected.attr.st_ino, projected.inode);
    }

    #[cfg(target_os = "linux")]
    mod host_writeback {
        use super::*;
        include!("overlay_host_writeback_tests.rs");
    }

    #[cfg(target_os = "linux")]
    fn negative_entry_fixture(root: &Path) -> OverlayFs {
        negative_entry_fixture_with_exclusions(root, Vec::new())
    }

    #[cfg(target_os = "linux")]
    fn negative_entry_fixture_with_exclusions(
        root: &Path,
        excluded_paths: Vec<String>,
    ) -> OverlayFs {
        std::fs::create_dir_all(root.join("lower/dir")).unwrap();
        std::fs::write(root.join("lower/existing"), b"lower").unwrap();
        let mut fs = OverlayFs::build_with_writeback(
            Config {
                lower_dirs: vec![root.join("lower").to_string_lossy().into_owned()],
                lower_mutability: vec![pvisor_overlay_core::LayerMutability::Immutable],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: root.join("upper").to_string_lossy().into_owned(),
                work_dir: None,
                preimage_dir: None,
                excluded_paths,
                access_policy: Default::default(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            },
            Arc::new(InodeAllocator::new()),
            false,
            Some("0"),
        )
        .unwrap();
        fs.profile = pvisor_overlay_core::profile::Profile::enabled("negative-entry-test");
        fs.init(FsOptions::empty()).unwrap();
        fs
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entries_require_owned_default_local_views_and_keep_explicit_profiles() {
        for case in 0..8 {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            let mut fs = negative_entry_fixture(temp.path());
            let requested = case != 0;
            let guest_cache = case != 1;
            let dax = case == 2;
            match case {
                3 => fs.new_session_writeback = true,
                4 => fs.snapshot_config.lower_mutability.clear(),
                5 => {
                    fs.snapshot_config.lower_mutability[0] =
                        pvisor_overlay_core::LayerMutability::Mutable
                }
                6 => {
                    fs.snapshot_config.semantics = passthrough::PermissionSemantics::LinuxSimplified
                }
                7 => {
                    fs.snapshot_config.access_policy =
                        pvisor_overlay_core::FileAccessPolicy::new(vec!["denied".into()], vec![])
                            .unwrap()
                }
                _ => {}
            }
            fs.configure_negative_entry_cache(requested, guest_cache, dax, vec![])
                .unwrap();
            let profile = fs.profile.report().unwrap();
            assert_eq!(
                profile.measurements["negative_entry_cache_requested"].units,
                u64::from(requested)
            );
            assert_eq!(
                profile.measurements["negative_entry_cache_enabled"].units,
                0
            );
            assert_eq!(
                profile.measurements["negative_entry_cache_replies"].units,
                0
            );
            assert_eq!(
                fs.lookup(
                    Context {
                        uid: 0,
                        gid: 0,
                        pid: 1
                    },
                    fuse::ROOT_ID,
                    c"missing"
                )
                .err()
                .expect("operation must fail")
                .raw_os_error(),
                Some(libc::ENOENT)
            );
            assert_eq!(
                fs.configure_negative_entry_cache(true, true, false, vec![])
                    .expect_err("operation must fail")
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entry_exclusions_protect_ancestors_and_subtrees_without_disabling_siblings() {
        let ctx = root_context();
        for enabled in [false, true] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            std::fs::create_dir_all(temp.path().join("lower/tmp/pvisor-host-0")).unwrap();
            std::fs::write(
                temp.path().join("lower/tmp/pvisor-host-0/secret"),
                b"host authority",
            )
            .unwrap();
            let mut fs = negative_entry_fixture_with_exclusions(
                temp.path(),
                vec!["tmp/pvisor-host-0".into(), "absent/protected".into()],
            );
            fs.configure_negative_entry_cache(enabled, true, false, vec![PathBuf::from("once")])
                .unwrap();
            let initial_nodes = fs.nodes.lock().unwrap().by_inode.len();
            // This missing ancestor must use ordinary ENOENT, just like the
            // existing excluded object and the worker's synthetic name.
            for name in [c"absent", c"once"] {
                assert_eq!(
                    fs.lookup(ctx, fuse::ROOT_ID, name)
                        .err()
                        .expect("protected names retain ordinary lookup")
                        .raw_os_error(),
                    Some(libc::ENOENT)
                );
            }
            assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), initial_nodes);
            let tmp = fs.lookup(ctx, fuse::ROOT_ID, c"tmp").unwrap();
            assert_ne!(tmp.inode, 0);
            assert_eq!((tmp.attr_timeout, tmp.entry_timeout), (TTL, TTL));
            assert_eq!(
                fs.lookup(ctx, tmp.inode, c"pvisor-host-0")
                    .err()
                    .expect("physically present host authority stays excluded")
                    .raw_os_error(),
                Some(libc::ENOENT)
            );
            // Even a retained protocol inode must not turn an excluded
            // descendant into a successful nodeid=0 response.
            let protected = fs.allocate_inode(PathBuf::from("tmp/pvisor-host-0"));
            assert_eq!(
                fs.lookup(ctx, protected, c"secret")
                    .err()
                    .expect("excluded descendants retain Core's visibility error")
                    .raw_os_error(),
                Some(libc::ENOENT)
            );
            let before = fs.profile.report().unwrap();
            assert_eq!(
                before.measurements["negative_entry_cache_enabled"].units,
                u64::from(enabled)
            );
            assert_eq!(before.measurements["negative_entry_cache_replies"].units, 0);
            assert_eq!(
                before.measurements["negative_entry_cache_fallbacks"].units,
                if enabled { 5 } else { 0 }
            );
            for (parent, name) in [
                (fuse::ROOT_ID, c"unrelated"),
                (fuse::ROOT_ID, c"tmp-other"),
                (tmp.inode, c"pvisor-host-01"),
                (tmp.inode, c"unrelated"),
            ] {
                let result = fs.lookup(ctx, parent, name);
                if enabled {
                    let negative = result.unwrap();
                    assert_eq!(
                        (
                            negative.inode,
                            negative.attr_timeout,
                            negative.entry_timeout
                        ),
                        (0, Duration::ZERO, TTL)
                    );
                } else {
                    assert_eq!(
                        result
                            .err()
                            .expect("feature-off absence remains an error")
                            .raw_os_error(),
                        Some(libc::ENOENT)
                    );
                }
            }
            let after = fs.profile.report().unwrap();
            assert_eq!(
                after.measurements["negative_entry_cache_replies"].units,
                if enabled { 4 } else { 0 }
            );
            assert_eq!(
                after.measurements["negative_entry_cache_fallbacks"].units,
                before.measurements["negative_entry_cache_fallbacks"].units
            );
            // Neither a forbidden object nor cacheable absence materializes
            // a host-authority inode or changes the native file.
            assert_eq!(
                std::fs::read(temp.path().join("lower/tmp/pvisor-host-0/secret")).unwrap(),
                b"host authority"
            );
            assert!(!fs
                .nodes
                .lock()
                .unwrap()
                .by_path
                .contains_key(Path::new("tmp/pvisor-host-0/secret")));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entries_allocate_no_inode_preserve_errors_and_never_extend_positive_ttls() {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.snapshot_config
            .access_policy
            .bind_session("run", "execution", "workspace");
        fs.snapshot_config.access_policy = fs.snapshot_config.access_policy.for_view("rootfs");
        fs.configure_negative_entry_cache(true, true, false, vec![PathBuf::from("once")])
            .unwrap();
        let ctx = root_context();
        let count = fs.nodes.lock().unwrap().by_inode.len();
        let missing = fs.lookup(ctx, fuse::ROOT_ID, c"missing").unwrap();
        assert_eq!(
            (
                missing.inode,
                missing.generation,
                missing.attr_timeout,
                missing.entry_timeout
            ),
            (0, 0, Duration::ZERO, TTL)
        );
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), count);
        assert!(!fs
            .nodes
            .lock()
            .unwrap()
            .by_path
            .contains_key(Path::new("missing")));
        let wire = super::super::fuse::EntryOut::from(missing);
        assert_eq!((wire.nodeid, wire.entry_valid, wire.attr_valid), (0, 1, 0));
        let existing = fs.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap();
        assert_ne!(existing.inode, 0);
        assert_eq!((existing.attr_timeout, existing.entry_timeout), (TTL, TTL));
        assert_eq!(
            fs.lookup(ctx, existing.inode, c"child")
                .err()
                .expect("operation must fail")
                .raw_os_error(),
            Some(libc::ENOTDIR)
        );
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"once")
                .err()
                .expect("operation must fail")
                .raw_os_error(),
            Some(libc::ENOENT)
        );
        let profile = fs.profile.report().unwrap();
        assert_eq!(
            profile.measurements["negative_entry_cache_enabled"].units,
            1
        );
        assert_eq!(
            profile.measurements["negative_entry_cache_replies"].units,
            1
        );
        assert_eq!(
            profile.measurements["negative_entry_cache_fallbacks"].units,
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entry_replies_do_not_hide_native_create_rename_link_or_unlink_results() {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.configure_negative_entry_cache(true, true, false, vec![])
            .unwrap();
        let ctx = root_context();
        for name in [c"created", c"renamed", c"linked", c"directory", c"symlink"] {
            assert_eq!(fs.lookup(ctx, fuse::ROOT_ID, name).unwrap().inode, 0);
        }
        let (created, handle, _) = fs
            .create(
                ctx,
                fuse::ROOT_ID,
                c"created",
                libc::S_IFREG | 0o640,
                false,
                libc::O_RDWR as u32,
                0,
                Extensions::default(),
            )
            .unwrap();
        fs.release(
            ctx,
            created.inode,
            libc::O_RDWR as u32,
            handle.unwrap(),
            false,
            false,
            None,
        )
        .unwrap();
        assert_ne!(fs.lookup(ctx, fuse::ROOT_ID, c"created").unwrap().inode, 0);
        fs.rename(ctx, fuse::ROOT_ID, c"created", fuse::ROOT_ID, c"renamed", 0)
            .unwrap();
        assert_eq!(fs.lookup(ctx, fuse::ROOT_ID, c"created").unwrap().inode, 0);
        let renamed = fs.lookup(ctx, fuse::ROOT_ID, c"renamed").unwrap();
        assert_ne!(renamed.inode, 0);
        fs.link(ctx, renamed.inode, fuse::ROOT_ID, c"linked")
            .unwrap();
        assert_ne!(fs.lookup(ctx, fuse::ROOT_ID, c"linked").unwrap().inode, 0);
        fs.unlink(ctx, fuse::ROOT_ID, c"linked").unwrap();
        assert_eq!(fs.lookup(ctx, fuse::ROOT_ID, c"linked").unwrap().inode, 0);
        fs.mkdir(
            ctx,
            fuse::ROOT_ID,
            c"directory",
            0o755,
            0,
            Extensions::default(),
        )
        .unwrap();
        assert_ne!(
            fs.lookup(ctx, fuse::ROOT_ID, c"directory").unwrap().inode,
            0
        );
        fs.symlink(
            ctx,
            c"renamed",
            fuse::ROOT_ID,
            c"symlink",
            Extensions::default(),
        )
        .unwrap();
        assert_ne!(fs.lookup(ctx, fuse::ROOT_ID, c"symlink").unwrap().inode, 0);
        assert_eq!(
            fs.rename(
                ctx,
                fuse::ROOT_ID,
                c"absent-source",
                fuse::ROOT_ID,
                c"failed",
                0
            )
            .expect_err("operation must fail")
            .raw_os_error(),
            Some(libc::ENOENT)
        );
        assert_eq!(fs.lookup(ctx, fuse::ROOT_ID, c"failed").unwrap().inode, 0);
        assert_eq!(
            std::fs::read(temp.path().join("lower/existing")).unwrap(),
            b"lower"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entry_snapshot_fence_is_not_serialized_and_survives_destroy() {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let mut fs = negative_entry_fixture(temp.path());
        fs.configure_negative_entry_cache(true, true, false, vec![])
            .unwrap();
        let before = fs.capture_state().unwrap();
        assert!(!serde_json::to_string(&before)
            .unwrap()
            .contains("negative_entry_cache"));
        fs.restore_state(&before).unwrap();
        fs.lookup(root_context(), fuse::ROOT_ID, c"missing")
            .unwrap();
        assert_eq!(
            fs.capture_state().expect_err("operation must fail").kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            fs.restore_state(&before)
                .expect_err("operation must fail")
                .kind(),
            io::ErrorKind::Unsupported
        );
        fs.destroy();
        fs.init(FsOptions::empty()).unwrap();
        assert_eq!(
            fs.capture_state().expect_err("operation must fail").kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            fs.restore_state(&before)
                .expect_err("operation must fail")
                .kind(),
            io::ErrorKind::Unsupported
        );
        let mut restored =
            OverlayFs::open_existing(fs.snapshot_config.clone(), Arc::new(InodeAllocator::new()))
                .unwrap();
        assert!(!restored.negative_entry_cache);
        assert!(!restored.negative_entry_cache_seen.load(Ordering::Relaxed));
        restored
            .configure_negative_entry_cache(false, true, false, vec![])
            .unwrap();
        restored.restore_state(&before).unwrap();
        assert_eq!(
            restored
                .lookup(
                    Context {
                        uid: 0,
                        gid: 0,
                        pid: 1
                    },
                    fuse::ROOT_ID,
                    c"missing"
                )
                .err()
                .expect("operation must fail")
                .raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entries_reject_existing_projections_and_fall_back_after_late_attachment() {
        use pvisor_overlay_core::backend::{BackendAttachment, FileAttr, ReadOnlyBackend};
        struct Projection;
        impl ReadOnlyBackend for Projection {
            fn prepare_metadata(&self, _: &Path) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            }
            fn prepare_directory(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
            fn attributes(&self, _: &Path) -> io::Result<FileAttr> {
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            }
            fn read_at(&self, _: &Path, _: u64, _: u32) -> io::Result<Vec<u8>> {
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            }
            fn materialize_file(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
            fn materialize_tree(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
        }
        for late in [false, true] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            let mut fs = negative_entry_fixture(temp.path());
            if late {
                fs.configure_negative_entry_cache(true, true, false, vec![])
                    .unwrap();
            }
            let _attachment =
                BackendAttachment::new(&temp.path().join("lower"), Arc::new(Projection)).unwrap();
            if !late {
                fs.configure_negative_entry_cache(true, true, false, vec![])
                    .unwrap();
            }
            assert_eq!(
                fs.lookup(
                    Context {
                        uid: 0,
                        gid: 0,
                        pid: 1
                    },
                    fuse::ROOT_ID,
                    c"missing"
                )
                .err()
                .expect("operation must fail")
                .raw_os_error(),
                Some(libc::ENOENT)
            );
            let profile = fs.profile.report().unwrap();
            assert_eq!(
                profile.measurements["negative_entry_cache_enabled"].units,
                u64::from(late)
            );
            assert_eq!(
                profile.measurements["negative_entry_cache_replies"].units,
                0
            );
            assert!(!fs.negative_entry_cache_seen.load(Ordering::Relaxed));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entry_configuration_rejects_journal_overlap_without_enabling_core_caches() {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let mut config = negative_entry_fixture(temp.path()).snapshot_config.clone();
        config.preimage_dir = Some(
            temp.path()
                .join("upper/journal")
                .to_string_lossy()
                .into_owned(),
        );
        // Legacy layouts permit this journal position. Initialize one through
        // its real constructor so open_existing reaches preference validation.
        let legacy = OverlayCore::new_with_exclusions_and_preimages(
            vec![PathBuf::from(&config.lower_dirs[0])],
            PathBuf::from(&config.upper_dir),
            None,
            vec![],
            config.preimage_dir.as_ref().map(PathBuf::from),
        )
        .unwrap();
        drop(legacy);
        let mut fs = OverlayFs::build_with_writeback(
            config,
            Arc::new(InodeAllocator::new()),
            true,
            Some("0"),
        )
        .unwrap();
        assert_eq!(
            fs.configure_negative_entry_cache(true, true, false, vec![])
                .expect_err("operation must fail")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!fs.negative_entry_cache_configured);
        assert!(!fs.core.exclusive_upper_absence_cache_enabled());
        fs.configure_negative_entry_cache(false, true, false, vec![])
            .unwrap();
        assert!(!fs.negative_entry_cache);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn negative_entry_restore_preserves_unset_writeback_compatibility_only_when_disabled() {
        for (saved_writeback, negative, accepted) in [
            (true, true, false),
            (true, false, true),
            (false, true, true),
        ] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            let config = negative_entry_fixture(temp.path()).snapshot_config.clone();
            let source = OverlayFs::build_with_writeback(
                config.clone(),
                Arc::new(InodeAllocator::new()),
                false,
                Some(if saved_writeback { "1" } else { "0" }),
            )
            .unwrap();
            let options = source.init(FsOptions::WRITEBACK_CACHE).unwrap();
            assert_eq!(
                options.contains(FsOptions::WRITEBACK_CACHE),
                saved_writeback
            );
            let ctx = root_context();
            let existing = source.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap();
            let saved = source.capture_state().unwrap();
            drop(source);

            // Unset permits native restoration of a WB1 snapshot,
            // while the preference for a future INIT remains writeback-off.
            let mut restored = OverlayFs::build_with_writeback(
                config,
                Arc::new(InodeAllocator::new()),
                true,
                None,
            )
            .unwrap();
            assert!(!restored.new_session_writeback);
            assert!(!restored.writeback_active.load(Ordering::Relaxed));
            restored.profile =
                pvisor_overlay_core::profile::Profile::enabled("negative-restore-test");
            restored
                .configure_negative_entry_cache(negative, true, false, vec![])
                .unwrap();
            assert_eq!(
                restored.profile.report().unwrap().measurements["negative_entry_cache_enabled"]
                    .units,
                u64::from(negative)
            );
            if accepted {
                restored.restore_state(&saved).unwrap();
                assert_eq!(
                    restored.writeback_active.load(Ordering::Relaxed),
                    saved_writeback
                );
                assert_eq!(
                    restored
                        .getattr(ctx, existing.inode, None)
                        .unwrap()
                        .0
                        .st_size,
                    5
                );
                if negative {
                    assert_eq!(
                        restored
                            .lookup(ctx, fuse::ROOT_ID, c"missing")
                            .unwrap()
                            .inode,
                        0
                    );
                    assert_eq!(
                        restored.profile.report().unwrap().measurements
                            ["negative_entry_cache_replies"]
                            .units,
                        1
                    );
                }
            } else {
                assert_eq!(
                    restored
                        .restore_state(&saved)
                        .expect_err("WB1 must be refused")
                        .kind(),
                    io::ErrorKind::Unsupported
                );
                assert!(!restored.writeback_active.load(Ordering::Relaxed));
                assert_eq!(restored.nodes.lock().unwrap().by_inode.len(), 1);
                assert!(!restored.negative_entry_cache_seen.load(Ordering::Relaxed));
            }
        }
    }

    #[test]
    fn directory_images_require_every_physical_lower_to_be_immutable() {
        use pvisor_overlay_core::LayerMutability::{Immutable, Mutable};
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let other = temp.path().join("other");
        std::fs::create_dir(&lower).unwrap();
        std::fs::create_dir(&other).unwrap();
        for (i, (mutability, allowed)) in [
            (vec![], false),
            (vec![Mutable, Mutable], false),
            (vec![Immutable, Mutable], false),
            (vec![Immutable, Immutable], true),
        ]
        .into_iter()
        .enumerate()
        {
            let fs = OverlayFs::new(
                Config {
                    lower_dirs: vec![
                        lower.to_string_lossy().into(),
                        other.to_string_lossy().into(),
                    ],
                    lower_mutability: mutability,
                    upper_dir: temp
                        .path()
                        .join(format!("upper-{i}"))
                        .to_string_lossy()
                        .into(),
                    work_dir: None,
                    preimage_dir: None,
                    apply_target: None,
                    baseline_lower: None,
                    baseline_content_index: None,
                    excluded_paths: vec![],
                    access_policy: Default::default(),
                    semantics: passthrough::PermissionSemantics::LinuxComplete,
                },
                Arc::new(InodeAllocator::new()),
            )
            .unwrap();
            assert_eq!(fs.supports_directory_image(), allowed);
        }
    }

    struct ReadWriter {
        gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
        bytes: Vec<u8>,
    }
    impl io::Write for ReadWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl ZeroCopyWriter for ReadWriter {
        fn write_from(
            &mut self,
            file: &std::fs::File,
            count: usize,
            off: u64,
        ) -> io::Result<usize> {
            use std::os::unix::fs::FileExt;
            if let Some((started, resume)) = self.gate.take() {
                started.send(()).unwrap();
                resume.recv().unwrap();
            }
            let mut bytes = vec![0; count];
            let len = file.read_at(&mut bytes, off)?;
            self.bytes.extend_from_slice(&bytes[..len]);
            Ok(len)
        }
    }

    struct WriteReader(io::Cursor<Vec<u8>>);

    #[cfg(target_os = "linux")]
    struct WritebackTestFs(Arc<OverlayFs>);

    #[cfg(target_os = "linux")]
    impl FileSystem for WritebackTestFs {
        type Inode = u64;
        type Handle = u64;

        fn capture_state(&self) -> io::Result<super::super::snapshot::FsSnapshot> {
            self.0.capture_state()
        }

        fn restore_state(&self, state: &super::super::snapshot::FsSnapshot) -> io::Result<()> {
            self.0.restore_state(state)
        }

        fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
            self.0.init(capable)
        }

        fn destroy(&self) {
            self.0.destroy();
        }
    }

    #[cfg(target_os = "linux")]
    fn writeback_test_overlay(
        root: &Path,
        restoring: bool,
        setting: Option<&str>,
    ) -> Arc<OverlayFs> {
        Arc::new(
            OverlayFs::build_with_writeback(
                Config {
                    lower_mutability: Vec::new(),
                    lower_dirs: vec![root.join("lower").to_string_lossy().into_owned()],
                    apply_target: None,
                    baseline_lower: None,
                    baseline_content_index: None,
                    upper_dir: root.join("upper").to_string_lossy().into_owned(),
                    work_dir: None,
                    preimage_dir: None,
                    excluded_paths: Vec::new(),
                    access_policy: Default::default(),
                    semantics: passthrough::PermissionSemantics::LinuxComplete,
                },
                Arc::new(InodeAllocator::new()),
                restoring,
                setting,
            )
            .unwrap(),
        )
    }

    #[cfg(target_os = "linux")]
    fn writeback_test_control_request(
        server: &super::super::server::Server<WritebackTestFs>,
        opcode: fuse::Opcode,
        body: &[u8],
    ) -> (vm_memory::GuestMemoryMmap, vm_memory::GuestAddress, usize) {
        use super::super::descriptor_utils::{
            create_descriptor_chain, DescriptorType, OwnedDescriptorChain,
        };
        use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let chain = create_descriptor_chain(
            &mem,
            GuestAddress(0),
            GuestAddress(0x100),
            vec![
                (DescriptorType::Readable, body.len() as u32),
                (DescriptorType::Writable, 256),
            ],
            0,
        )
        .unwrap();
        mem.write_slice(body, GuestAddress(0x100)).unwrap();
        let plan = OwnedDescriptorChain::new(chain).unwrap();
        let (reader, writer) = plan.reader_writer(&mem).unwrap();
        let len = server
            .handle_message(
                (
                    fuse::InHeader {
                        len: (std::mem::size_of::<fuse::InHeader>() + body.len()) as u32,
                        opcode: opcode as u32,
                        unique: 1,
                        ..Default::default()
                    },
                    reader,
                ),
                writer,
                false,
                &None,
                &Arc::new(std::sync::atomic::AtomicI32::new(0)),
            )
            .unwrap();
        (mem, GuestAddress(0x100 + body.len() as u64), len)
    }

    #[cfg(target_os = "linux")]
    fn negotiate_writeback_test_session(
        server: &super::super::server::Server<WritebackTestFs>,
        capable: FsOptions,
    ) -> FsOptions {
        use vm_memory::{Address, ByteValued, Bytes};
        let body = fuse::InitInCompat {
            major: fuse::KERNEL_VERSION,
            minor: fuse::KERNEL_MINOR_VERSION,
            flags: capable.bits() as u32,
            ..Default::default()
        };
        let (mem, address, len) =
            writeback_test_control_request(server, fuse::Opcode::Init, body.as_slice());
        let reply: fuse::OutHeader = mem.read_obj(address).unwrap();
        assert_eq!(reply.error, 0);
        assert!(
            len >= std::mem::size_of::<fuse::OutHeader>() + std::mem::size_of::<fuse::InitOut>()
        );
        let out: fuse::InitOut = mem
            .read_obj(
                address
                    .checked_add(std::mem::size_of::<fuse::OutHeader>() as u64)
                    .unwrap(),
            )
            .unwrap();
        FsOptions::from_bits((u64::from(out.flags2) << 32) | u64::from(out.flags)).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn new_overlay_sessions_require_explicit_writeback_and_guest_capability() {
        for (setting, capable, expected) in [
            (None, FsOptions::WRITEBACK_CACHE, false),
            (Some("0"), FsOptions::WRITEBACK_CACHE, false),
            (Some("1"), FsOptions::WRITEBACK_CACHE, true),
            (Some("1"), FsOptions::empty(), false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let fs = writeback_test_overlay(temp.path(), false, setting);
            let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
            let options = negotiate_writeback_test_session(&server, capable);
            assert_eq!(options.contains(FsOptions::WRITEBACK_CACHE), expected);
            let state = server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap();
            assert_eq!(state.options, options.bits());
            state.fs.validate_writeback(expected).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_restore_preserves_enabled_session_and_write_only_append_handles() {
        use super::super::snapshot::{FsSnapshot, ServerSnapshot};
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"abcd").unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
        let options = negotiate_writeback_test_session(&server, FsOptions::WRITEBACK_CACHE);
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let flags = (libc::O_WRONLY | libc::O_APPEND) as u32;
        let handle = fs.open(ctx, inode, false, flags).unwrap().0.unwrap();
        let saved = server
            .capture_state(fs.inode_alloc.snapshot_next())
            .unwrap();
        let saved: ServerSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        drop((server, fs));

        let fs = writeback_test_overlay(temp.path(), true, None);
        let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
        server.restore_state(&saved).unwrap();
        fs.inode_alloc.restore_next(saved.next_inode).unwrap();
        let recaptured = server
            .capture_state(fs.inode_alloc.snapshot_next())
            .unwrap();
        assert_eq!(recaptured.options, options.bits());
        let (FsSnapshot::Overlay(old), FsSnapshot::Overlay(new)) = (&saved.fs, &recaptured.fs)
        else {
            panic!("overlay snapshots expected")
        };
        assert_eq!(
            serde_json::to_value(&new.handles).unwrap(),
            serde_json::to_value(&old.handles).unwrap()
        );
        for (old, new) in old.layers.iter().zip(&new.layers) {
            let (FsSnapshot::Passthrough(old), FsSnapshot::Passthrough(new)) = (old, new) else {
                panic!("native snapshots expected")
            };
            assert!(new.writeback);
            // Existing restore reopens the verified path with O_NOFOLLOW,
            // while normal OPEN follows the retained /proc/self/fd symlink.
            // All other flags and the saved handle state must be preserved.
            let mut expected_handles = old.handles.clone();
            for handle in &mut expected_handles {
                handle.flags |= libc::O_NOFOLLOW;
            }
            assert_eq!(
                serde_json::to_value(&new.handles).unwrap(),
                serde_json::to_value(&expected_handles).unwrap()
            );
        }
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        assert_eq!(
            fs.read(ctx, inode, handle, &mut output, 4, 0, None, 0)
                .unwrap(),
            4
        );
        assert_eq!(output.bytes, b"abcd");
        // WB allows partial-page READ on O_WRONLY; guest append offsets must
        // still reach the restored native FD without host O_APPEND rewriting.
        fs.write(
            ctx,
            inode,
            handle,
            WriteReader(io::Cursor::new(b"X".to_vec())),
            1,
            0,
            None,
            true,
            false,
            flags,
        )
        .unwrap();
        fs.fsync(ctx, inode, false, handle).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("upper/file")).unwrap(),
            b"Xbcd"
        );
        fs.release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
        assert_eq!(
            fs.release(ctx, inode, 0, handle, false, false, None)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EBADF)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_pre_init_snapshot_uses_the_new_session_preference() {
        for (setting, expected) in [(None, false), (Some("1"), true)] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let fs = writeback_test_overlay(temp.path(), false, None);
            let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
            let saved = server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap();
            assert_eq!(saved.options, 0);
            saved.fs.validate_writeback(false).unwrap();
            drop((server, fs));

            let fs = writeback_test_overlay(temp.path(), true, setting);
            let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
            server.restore_state(&saved).unwrap();
            fs.inode_alloc.restore_next(saved.next_inode).unwrap();
            assert_eq!(
                server
                    .capture_state(fs.inode_alloc.snapshot_next())
                    .unwrap()
                    .options,
                0
            );
            let options = negotiate_writeback_test_session(&server, FsOptions::WRITEBACK_CACHE);
            assert_eq!(options.contains(FsOptions::WRITEBACK_CACHE), expected);
            let recaptured = server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap();
            assert_eq!(recaptured.options, options.bits());
            recaptured.fs.validate_writeback(expected).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_enabled_session_reinitializes_using_the_new_session_preference() {
        for (setting, expected) in [(None, false), (Some("1"), true)] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let fs = writeback_test_overlay(temp.path(), false, Some("1"));
            let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
            negotiate_writeback_test_session(&server, FsOptions::WRITEBACK_CACHE);
            let saved = server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap();
            drop((server, fs));

            let fs = writeback_test_overlay(temp.path(), true, setting);
            let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
            server.restore_state(&saved).unwrap();
            fs.inode_alloc.restore_next(saved.next_inode).unwrap();
            server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap()
                .fs
                .validate_writeback(true)
                .unwrap();
            assert_eq!(
                writeback_test_control_request(&server, fuse::Opcode::Destroy, &[]).2,
                0
            );
            let options = negotiate_writeback_test_session(&server, FsOptions::WRITEBACK_CACHE);
            assert_eq!(options.contains(FsOptions::WRITEBACK_CACHE), expected);
            let recaptured = server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap();
            assert_eq!(recaptured.options, options.bits());
            recaptured.fs.validate_writeback(expected).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enabled_snapshot_restore_keeps_explicit_off_and_session_mismatch_rejections() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
        negotiate_writeback_test_session(&server, FsOptions::WRITEBACK_CACHE);
        let saved = server
            .capture_state(fs.inode_alloc.snapshot_next())
            .unwrap();
        drop((server, fs));

        let fs = writeback_test_overlay(temp.path(), true, Some("0"));
        let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
        assert!(server.restore_state(&saved).is_err());
        assert_eq!(
            server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap()
                .options,
            0
        );
        drop((server, fs));

        let fs = writeback_test_overlay(temp.path(), true, None);
        let server = super::super::server::Server::new(WritebackTestFs(fs.clone()), true);
        let mut mismatched = saved.clone();
        mismatched.options &= !FsOptions::WRITEBACK_CACHE.bits();
        assert!(server.restore_state(&mismatched).is_err());
        assert_eq!(
            server
                .capture_state(fs.inode_alloc.snapshot_next())
                .unwrap()
                .options,
            0
        );
    }

    #[test]
    fn writeback_mode_and_write_only_append_handles_survive_snapshot_restore() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"abcd").unwrap();
        let config = passthrough::Config {
            root_dir: temp.path().to_string_lossy().into_owned(),
            writeback: true,
            ..Default::default()
        };
        let fs = PassthroughFs::new(config.clone(), Arc::new(InodeAllocator::new())).unwrap();
        assert!(fs
            .init(FsOptions::WRITEBACK_CACHE)
            .unwrap()
            .contains(FsOptions::WRITEBACK_CACHE));
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let flags = (libc::O_WRONLY | libc::O_APPEND) as u32;
        let handle = fs.open(ctx, inode, false, flags).unwrap().0.unwrap();
        let state = fs.capture_state().unwrap();
        state.validate_writeback(true).unwrap();
        assert!(state.validate_writeback(false).is_err());
        let state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        drop(fs);
        let restored = PassthroughFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        restored.restore_state(&state).unwrap();
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        assert_eq!(
            restored
                .read(ctx, inode, handle, &mut output, 4, 0, None, 0)
                .unwrap(),
            4
        );
        assert_eq!(output.bytes, b"abcd");
        // Guest supplies append offsets after merging; the native fd must not
        // retain O_APPEND, which would override this explicit offset.
        restored
            .write(
                ctx,
                inode,
                handle,
                WriteReader(io::Cursor::new(b"X".to_vec())),
                1,
                0,
                None,
                true,
                false,
                flags,
            )
            .unwrap();
        restored.fsync(ctx, inode, false, handle).unwrap();
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"Xbcd");
    }

    impl io::Read for WriteReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            io::Read::read(&mut self.0, bytes)
        }
    }

    impl ZeroCopyReader for WriteReader {
        fn read_to(
            &mut self,
            file: &std::fs::File,
            count: usize,
            offset: u64,
        ) -> io::Result<usize> {
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; count];
            let count = io::Read::read(&mut self.0, &mut bytes)?;
            file.write_at(&bytes[..count], offset)
        }
    }

    #[test]
    fn detached_writeback_times_use_the_open_object_after_name_reuse() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"original").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let handle = fs
            .open(ctx, inode, false, libc::O_RDWR as u32)
            .unwrap()
            .0
            .unwrap();
        let mut attrs = fs.getattr(ctx, inode, Some(handle)).unwrap().0;
        fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        let (replacement, replacement_handle, _) = fs
            .create(
                ctx,
                fuse::ROOT_ID,
                c"file",
                0o600,
                false,
                (libc::O_RDWR | libc::O_CREAT) as u32,
                0,
                Extensions::default(),
            )
            .unwrap();
        attrs.st_mtime = 12345;
        attrs.st_mtime_nsec = 0;
        let (updated, _) = fs
            .setattr(
                ctx,
                inode,
                attrs,
                Some(handle),
                SetattrValid::MTIME | SetattrValid::CTIME,
            )
            .unwrap();
        assert_eq!(updated.st_mtime, 12345);
        assert_ne!(
            fs.getattr(ctx, replacement.inode, replacement_handle)
                .unwrap()
                .0
                .st_mtime,
            12345
        );
        attrs.st_size = 2;
        let (truncated, _) = fs
            .setattr(ctx, inode, attrs, Some(handle), SetattrValid::SIZE)
            .unwrap();
        assert_eq!(truncated.st_size, 2);
        assert_eq!(fs.getattr(ctx, inode, Some(handle)).unwrap().0.st_size, 2);
        assert_eq!(
            fs.getattr(ctx, replacement.inode, replacement_handle)
                .unwrap()
                .0
                .st_size,
            0
        );
        assert_eq!(
            std::fs::read(temp.path().join("lower/file")).unwrap(),
            b"original"
        );
        assert!(fs
            .setattr(ctx, inode, attrs, replacement_handle, SetattrValid::MTIME)
            .is_err());
        fs.release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
        fs.release(
            ctx,
            replacement.inode,
            0,
            replacement_handle.unwrap(),
            false,
            false,
            None,
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_writeback_after_release_keeps_identity_until_last_forget() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        fs.init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        std::fs::write(temp.path().join("upper/file"), b"old").unwrap();
        std::fs::hard_link(
            temp.path().join("upper/file"),
            temp.path().join("upper/alias"),
        )
        .unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        assert_eq!(fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode, inode);
        let mut attrs = fs.getattr(ctx, inode, None).unwrap().0;
        let handle = fs
            .open(ctx, inode, false, libc::O_RDWR as u32)
            .unwrap()
            .0
            .unwrap();
        fs.release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
        fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        std::fs::write(temp.path().join("upper/file"), b"replacement").unwrap();
        attrs.st_mtime = 12345;
        attrs.st_mtime_nsec = 0;
        fs.setattr(
            ctx,
            inode,
            attrs,
            None,
            SetattrValid::MTIME | SetattrValid::CTIME,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(temp.path().join("upper/alias"))
                .unwrap()
                .mtime(),
            12345
        );
        assert_ne!(
            std::fs::metadata(temp.path().join("upper/file"))
                .unwrap()
                .mtime(),
            12345
        );
        assert_eq!(
            fs.capture_state().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        fs.forget(ctx, inode, 1);
        assert_eq!(fs.getattr(ctx, inode, None).unwrap().0.st_mtime, 12345);
        fs.forget(ctx, inode, 1);
        assert_eq!(
            fs.setattr(ctx, inode, attrs, None, SetattrValid::MTIME)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOENT)
        );
        assert!(fs.capture_state().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_writeback_lower_times_are_logical_and_never_touch_backing() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let lower = temp.path().join("lower/file");
        std::fs::write(&lower, b"immutable").unwrap();
        pvisor_overlay_core::sys::set_xattr(
            &lower,
            OsStr::new("user.containers.override_stat"),
            b"77:88:0100640",
            0,
        )
        .unwrap();
        pvisor_overlay_core::sys::set_xattr(
            &temp.path().join("lower"),
            OsStr::new("user.containers.override_stat"),
            b"0:0:040755",
            0,
        )
        .unwrap();
        let before = std::fs::metadata(&lower).unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        fs.init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let mut attrs = fs.getattr(ctx, inode, None).unwrap().0;
        fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        attrs.st_mtime = 12345;
        attrs.st_mtime_nsec = 0;
        attrs.st_ctime = 12346;
        let updated = fs
            .setattr(
                ctx,
                inode,
                attrs,
                None,
                SetattrValid::MTIME | SetattrValid::CTIME,
            )
            .unwrap()
            .0;
        assert_eq!(
            (updated.st_uid, updated.st_gid, updated.st_mtime),
            (77, 88, 12345)
        );
        let after = std::fs::metadata(&lower).unwrap();
        assert_eq!(
            (
                after.mtime(),
                after.mtime_nsec(),
                after.ctime(),
                after.ctime_nsec()
            ),
            (
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec()
            )
        );
        assert_eq!(std::fs::read(&lower).unwrap(), b"immutable");
        assert!(fs
            .setattr(ctx, inode, attrs, None, SetattrValid::SIZE)
            .is_err());
        assert!(fs
            .setattr(ctx, inode + 9999, attrs, None, SetattrValid::MTIME)
            .is_err());
        fs.forget(ctx, inode, 1);
        assert!(fs.getattr(ctx, inode, None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_writeback_rename_victim_survives_closed_handle_and_failed_mutation() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        fs.init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        std::fs::write(temp.path().join("upper/victim"), b"victim").unwrap();
        std::fs::write(temp.path().join("upper/source"), b"source").unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"victim").unwrap().inode;
        let mut attrs = fs.getattr(ctx, inode, None).unwrap().0;
        assert!(fs
            .rename(ctx, fuse::ROOT_ID, c"missing", fuse::ROOT_ID, c"victim", 0)
            .is_err());
        assert!(fs.detached_writeback.lock().unwrap().is_empty());
        assert!(fs.capture_state().is_ok());
        fs.rename(ctx, fuse::ROOT_ID, c"source", fuse::ROOT_ID, c"victim", 0)
            .unwrap();
        attrs.st_mtime = 12345;
        attrs.st_mtime_nsec = 0;
        fs.setattr(ctx, inode, attrs, None, SetattrValid::MTIME)
            .unwrap();
        assert_eq!(fs.getattr(ctx, inode, None).unwrap().0.st_mtime, 12345);
        assert_ne!(
            std::fs::metadata(temp.path().join("upper/victim"))
                .unwrap()
                .mtime(),
            12345
        );
        assert_eq!(
            std::fs::read(temp.path().join("upper/victim")).unwrap(),
            b"source"
        );
        fs.forget(ctx, inode, 1);
        assert!(fs.capture_state().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_writeback_orphaned_directory_lookup_cannot_emit_invalid_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        fs.init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        let ctx = root_context();
        let inode = fs
            .mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
            .unwrap()
            .inode;
        fs.rmdir(ctx, fuse::ROOT_ID, c"dir").unwrap();
        assert_eq!(
            fs.capture_state().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        fs.forget(ctx, inode, 1);
        assert!(fs.capture_state().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_writeback_lookup_counts_roundtrip_and_legacy_retirement_is_conservative() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"original").unwrap();
        let fs = writeback_test_overlay(temp.path(), false, Some("1"));
        fs.init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        let snapshot = fs.capture_state().unwrap();
        let restored = writeback_test_overlay(temp.path(), true, None);
        restored.init(FsOptions::empty()).unwrap();
        restored.restore_state(&snapshot).unwrap();
        restored.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        fs.forget(ctx, inode, 1); // independent original owner cannot retire restored refs
        restored.forget(ctx, inode, 1);
        assert!(restored.getattr(ctx, inode, None).is_ok());
        restored.forget(ctx, inode, 1);
        assert!(restored.getattr(ctx, inode, None).is_err());
        // Independent unchanged backing for a legacy snapshot without nlookup.
        let legacy_temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(legacy_temp.path().join("lower")).unwrap();
        std::fs::write(legacy_temp.path().join("lower/file"), b"original").unwrap();
        let original = writeback_test_overlay(legacy_temp.path(), false, Some("1"));
        original
            .init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        let legacy_inode = original.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let super::super::snapshot::FsSnapshot::Overlay(mut state) =
            original.capture_state().unwrap()
        else {
            unreachable!()
        };
        state.lookup_refs = None;
        state.legacy_lookup_refs.clear();
        let legacy = writeback_test_overlay(legacy_temp.path(), true, None);
        legacy.init(FsOptions::empty()).unwrap();
        legacy
            .restore_state(&super::super::snapshot::FsSnapshot::Overlay(state))
            .unwrap();
        legacy.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        legacy.forget(ctx, legacy_inode, u64::MAX);
        assert!(legacy.getattr(ctx, legacy_inode, None).is_ok());
        legacy.destroy();
        assert!(legacy.detached_writeback.lock().unwrap().is_empty());
    }

    #[test]
    fn frozen_profile_restore_preserves_writeback_unset_and_rejects_explicit_zero() {
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let config = parent_cache_fixture(temp.path()).snapshot_config.clone();
        let enabled = crate::env::fs::FsProfile::parse(|key| {
            (key == crate::env::fs::WRITEBACK).then(|| "arbitrary".into())
        })
        .unwrap();
        let source = OverlayFs::build_with_profile(
            config.clone(),
            Arc::new(InodeAllocator::new()),
            false,
            &enabled,
        )
        .unwrap();
        source
            .init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap();
        let snapshot = source.capture_state().unwrap();
        drop(source);
        for value in [
            None,
            Some(std::ffi::OsString::from_vec(vec![0xff])),
            Some("0".into()),
        ] {
            let profile = crate::env::fs::FsProfile::parse(|key| {
                if key == crate::env::fs::WRITEBACK {
                    value.clone()
                } else {
                    None
                }
            })
            .unwrap();
            let restored = OverlayFs::build_with_profile(
                config.clone(),
                Arc::new(InodeAllocator::new()),
                true,
                &profile,
            )
            .unwrap();
            restored.init(FsOptions::empty()).unwrap();
            let result = restored.restore_state(&snapshot);
            assert_eq!(result.is_ok(), profile.writeback.as_deref() != Some("0"));
        }
    }

    #[test]
    fn invalid_shared_open_setting_still_rejects_overlay() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let config = parent_cache_fixture(temp.path()).snapshot_config.clone();
        let profile = crate::env::fs::FsProfile::parse(|key| {
            (key == crate::env::fs::SHARED_OPEN_QUALIFICATION).then(|| "invalid".into())
        })
        .unwrap();
        let error =
            OverlayFs::build_with_profile(config, Arc::new(InodeAllocator::new()), false, &profile)
                .err()
                .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "PVISOR_VM_FS_SHARED_OPEN_QUALIFICATION must be 0 or 1"
        );
    }

    #[test]
    fn writeback_keeps_owned_upper_pages_after_restore() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"original").unwrap();
        let config = parent_cache_fixture(temp.path()).snapshot_config.clone();
        let fs = OverlayFs::build_with_writeback(
            config.clone(),
            Arc::new(InodeAllocator::new()),
            false,
            Some("1"),
        )
        .unwrap();
        assert!(fs
            .init(FsOptions::WRITEBACK_CACHE | FsOptions::PVISOR_WRITEBACK)
            .unwrap()
            .contains(FsOptions::PVISOR_WRITEBACK));
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let (handle, flags) = fs.open(ctx, inode, false, libc::O_RDWR as u32).unwrap();
        assert!(flags.contains(OpenOptions::KEEP_CACHE));
        fs.release(ctx, inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
        let snapshot = fs.capture_state().unwrap();
        drop(fs);
        let restored =
            OverlayFs::build_with_writeback(config, Arc::new(InodeAllocator::new()), true, None)
                .unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored.restore_state(&snapshot).unwrap();
        let (handle, flags) = restored
            .open(ctx, inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(flags.contains(OpenOptions::KEEP_CACHE));
        restored
            .release(ctx, inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
    }

    #[test]
    fn restored_open_file_handles_support_leased_io_and_release() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"before").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let handle = fs
            .open(ctx, inode, false, libc::O_RDWR as u32)
            .unwrap()
            .0
            .unwrap();
        let config = fs.snapshot_config.clone();
        let wire = serde_json::to_vec(&fs.capture_state().unwrap()).unwrap();
        drop(fs);

        let restored = OverlayFs::open_existing(config, Arc::new(InodeAllocator::new())).unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored
            .restore_state(&serde_json::from_slice(&wire).unwrap())
            .unwrap();
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        assert_eq!(
            restored
                .read(ctx, inode, handle, &mut output, 6, 0, None, 0)
                .unwrap(),
            6
        );
        assert_eq!(output.bytes, b"before");
        assert_eq!(
            restored
                .write(
                    ctx,
                    inode,
                    handle,
                    WriteReader(io::Cursor::new(b"after!".to_vec())),
                    6,
                    0,
                    None,
                    false,
                    false,
                    0,
                )
                .unwrap(),
            6
        );
        restored.fsync(ctx, inode, false, handle).unwrap();
        restored
            .release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
        assert_eq!(
            restored.file_io_lease(handle).err().unwrap().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(
            std::fs::read(temp.path().join("upper/file")).unwrap(),
            b"after!"
        );
        assert_eq!(
            std::fs::read(temp.path().join("lower/file")).unwrap(),
            b"before"
        );
    }

    #[test]
    fn prepared_copy_up_allows_metadata_but_serializes_other_mutations() {
        use pvisor_overlay_core::backend::{
            BackendAttachment, FileAttr, FileType, ReadOnlyBackend,
        };
        use std::sync::mpsc::{channel, Receiver, Sender};
        struct Source {
            root: PathBuf,
            entered: Sender<()>,
            resume: Mutex<Receiver<()>>,
        }
        impl ReadOnlyBackend for Source {
            fn prepare_metadata(&self, path: &Path) -> io::Result<()> {
                std::fs::symlink_metadata(self.root.join(path)).map(|_| ())
            }
            fn prepare_directory(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
            fn attributes(&self, path: &Path) -> io::Result<FileAttr> {
                let m = std::fs::symlink_metadata(self.root.join(path))?;
                Ok(FileAttr {
                    ino: m.ino(),
                    size: m.len(),
                    blocks: m.blocks(),
                    atime: m.accessed()?,
                    mtime: m.modified()?,
                    ctime: std::time::UNIX_EPOCH,
                    crtime: std::time::UNIX_EPOCH,
                    kind: if m.is_dir() {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    },
                    perm: (m.mode() & 0o7777) as u16,
                    uid: m.uid(),
                    gid: m.gid(),
                    nlink: m.nlink() as u32,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                })
            }
            fn read_at(&self, path: &Path, _offset: u64, _size: u32) -> io::Result<Vec<u8>> {
                std::fs::read(self.root.join(path))
            }
            fn materialize_file(&self, _path: &Path) -> io::Result<()> {
                self.entered.send(()).unwrap();
                self.resume.lock().unwrap().recv().unwrap();
                Ok(())
            }
            fn materialize_tree(&self, path: &Path) -> io::Result<()> {
                self.materialize_file(path)
            }
        }
        for enabled in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let lower = temp.path().join("lower");
            std::fs::create_dir(&lower).unwrap();
            std::fs::write(lower.join("copy"), b"original").unwrap();
            std::fs::write(lower.join("other"), b"independent").unwrap();
            let (entered, waiting) = channel();
            let (resume, gate) = channel();
            let _attachment = BackendAttachment::new(
                &lower,
                Arc::new(Source {
                    root: lower.clone(),
                    entered,
                    resume: Mutex::new(gate),
                }),
            )
            .unwrap();
            let mut fs = parent_cache_fixture(temp.path());
            fs.configure_prepared_copy_up(enabled);
            let ctx = root_context();
            let copy = fs.lookup(ctx, fuse::ROOT_ID, c"copy").unwrap().inode;
            let other = fs.lookup(ctx, fuse::ROOT_ID, c"other").unwrap().inode;
            std::thread::scope(|scope| {
                let fs = &fs;
                let writer = scope.spawn(move || fs.open(ctx, copy, false, libc::O_RDWR as u32));
                waiting.recv_timeout(Duration::from_secs(2)).unwrap();
                let (sent, metadata) = channel();
                scope.spawn(move || sent.send(fs.getattr(ctx, other, None)).unwrap());
                let query = metadata.recv_timeout(if enabled {
                    Duration::from_secs(2)
                } else {
                    Duration::from_millis(100)
                });
                let (sent, mutation) = channel();
                scope.spawn(move || {
                    sent.send(fs.mkdir(
                        ctx,
                        fuse::ROOT_ID,
                        c"created",
                        0o755,
                        0,
                        Extensions::default(),
                    ))
                    .unwrap()
                });
                let premature = mutation.recv_timeout(Duration::from_millis(20));
                resume.send(()).unwrap();
                let opened = writer.join().unwrap().unwrap();
                assert_eq!(
                    query.is_ok(),
                    enabled,
                    "metadata overlap differs from selected mode"
                );
                match query {
                    Ok(result) => {
                        result.unwrap();
                    }
                    Err(_) => {
                        metadata
                            .recv_timeout(Duration::from_secs(2))
                            .unwrap()
                            .unwrap();
                    }
                }
                assert!(premature.is_err(), "a mutation overtook copy preparation");
                mutation
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .unwrap();
                fs.release(
                    ctx,
                    copy,
                    libc::O_RDWR as u32,
                    opened.0.unwrap(),
                    false,
                    false,
                    None,
                )
                .unwrap();
            });
            assert_eq!(
                std::fs::read(temp.path().join("upper/copy")).unwrap(),
                b"original"
            );
            assert_eq!(std::fs::read(lower.join("copy")).unwrap(), b"original");
        }
    }

    #[test]
    fn backing_read_releases_the_operation_lock_and_allows_independent_write_and_fsync() {
        use std::sync::mpsc::channel;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/a"), b"first").unwrap();
        std::fs::write(temp.path().join("lower/b"), b"second").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let a = fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode;
        let b = fs.lookup(ctx, fuse::ROOT_ID, c"b").unwrap().inode;
        let ah = fs
            .open(ctx, a, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let bh = fs
            .open(ctx, b, false, libc::O_RDWR as u32)
            .unwrap()
            .0
            .unwrap();
        let (started, entered) = channel();
        let (resume, waiting) = channel();
        let (sent, completed) = channel();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let mut writer = ReadWriter {
                    gate: Some((started, waiting)),
                    bytes: Vec::new(),
                };
                let result = fs.read(ctx, a, ah, &mut writer, 16, 0, None, 0);
                (result, writer.bytes)
            });
            if let Err(error) = entered.recv_timeout(Duration::from_secs(2)) {
                let _ = resume.send(());
                panic!("READ did not reach backing I/O: {error}");
            }
            let lock_is_free = fs.operation_lock.try_write().is_ok();
            scope.spawn(|| {
                let result = fs
                    .write(
                        ctx,
                        b,
                        bh,
                        WriteReader(io::Cursor::new(b"updated".to_vec())),
                        7,
                        0,
                        None,
                        false,
                        false,
                        0,
                    )
                    .and_then(|count| fs.fsync(ctx, b, false, bh).map(|()| count));
                sent.send(result).unwrap();
            });
            let result = completed.recv_timeout(Duration::from_secs(2));
            resume.send(()).unwrap();
            let (read, bytes) = first.join().unwrap();
            assert!(lock_is_free, "READ retained the global operation lock");
            assert_eq!(
                result
                    .expect("unrelated WRITE/FSYNC blocked on READ")
                    .unwrap(),
                7
            );
            assert_eq!(read.unwrap(), 5);
            assert_eq!(bytes, b"first");
        });
        fs.release(ctx, a, 0, ah, false, false, None).unwrap();
        fs.release(ctx, b, 0, bh, false, false, None).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("upper/b")).unwrap(),
            b"updated"
        );
        assert_eq!(
            std::fs::read(temp.path().join("lower/b")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn snapshot_global_drain_is_woken_by_the_last_file_io_lease() {
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/a"), b"first").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode;
        let handle = fs
            .open(ctx, inode, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let lease = fs.file_io_lease(handle).unwrap();
        let (sent, received) = channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sent.send(fs.capture_state()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let installed = loop {
                if fs.io_activity.state.lock().unwrap().global != 0 {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::yield_now();
            };
            let premature = received.try_recv();
            drop(lease);
            let completed = received.recv_timeout(Duration::from_secs(2));
            assert!(installed, "snapshot did not install its global drain");
            assert!(premature.is_err(), "snapshot captured admitted I/O");
            completed
                .expect("last lease did not wake the global drain")
                .unwrap();
        });
        fs.release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
    }

    #[test]
    fn native_descriptor_lease_survives_native_handle_removal() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/a"), b"first").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode;
        let handle = fs
            .open(ctx, inode, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let lease = fs.file_io_lease(handle).unwrap();
        let native = &fs.layers[lease.handle.layer.0];
        native
            .release(
                ctx,
                lease.handle.inode,
                0,
                lease.handle.handle,
                false,
                false,
                None,
            )
            .unwrap();
        assert!(native
            .lease_handle(lease.handle.inode, lease.handle.handle)
            .is_err());
        let mut writer = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        assert_eq!(
            native
                .read_leased(&lease.native, &mut writer, 16, 0)
                .unwrap(),
            5
        );
        assert_eq!(writer.bytes, b"first");
        drop(lease);
        assert!(fs.io_activity.state.lock().unwrap().active.is_empty());
    }
    #[test]
    fn cached_directory_borrow_survives_eviction_and_releases_the_final_reference() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("lower/parent")).unwrap();
        std::fs::write(temp.path().join("lower/parent/file"), b"content").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let backing = fs
            .core
            .metadata_for_backing_lookup(Path::new("parent/file"))
            .unwrap();
        let entry = fs
            .inner_entry_with_parents(Layer(1), Path::new("parent/file"), ctx, &backing.parents)
            .unwrap();
        fs.layers[1].forget(ctx, entry.inode, 1);
        let reference = fs
            .directory_cache
            .lock()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .reference
            .clone();
        let inode = reference.inode;
        fs.clear_directory_cache();
        assert!(fs.directory_cache.lock().unwrap().entries.is_empty());
        assert!(fs.layers[1].getattr(ctx, inode, None).is_ok());
        let child = fs.layers[1].lookup(ctx, inode, c"file").unwrap();
        fs.layers[1].forget(ctx, child.inode, 1);
        drop(reference);
        assert!(fs.layers[1].getattr(ctx, inode, None).is_err());
    }

    #[test]
    fn concurrent_native_lookup_has_one_identity_and_keeps_each_returned_inode_alive() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        for index in 0..32 {
            std::fs::create_dir(temp.path().join(format!("lower/d{index}"))).unwrap();
        }
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let barrier = std::sync::Barrier::new(8);
        let results = Mutex::new(vec![Vec::new(); 32]);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let native = &fs.layers[1];
                let barrier = &barrier;
                let results = &results;
                scope.spawn(move || {
                    let ctx = root_context();
                    for index in 0..32 {
                        let name = CString::new(format!("d{index}")).unwrap();
                        barrier.wait();
                        let entry = native.lookup(ctx, fuse::ROOT_ID, &name);
                        barrier.wait(); // every lookup still owns a reference
                        let outcome = match entry {
                            Ok(entry) => {
                                let live = native.getattr(ctx, entry.inode, None).is_ok();
                                let inode = entry.inode;
                                native.forget(ctx, inode, 1);
                                (inode, live)
                            }
                            Err(_) => (0, false),
                        };
                        results.lock().unwrap()[index].push(outcome);
                    }
                });
            }
        });
        for round in results.into_inner().unwrap() {
            assert_eq!(round.len(), 8);
            assert!(
                round
                    .iter()
                    .all(|&(inode, live)| live && inode == round[0].0),
                "duplicate or prematurely forgotten native inode: {round:?}"
            );
        }
    }

    #[test]
    fn reads_overlap_but_release_waits_for_backing_io() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/a"), b"first").unwrap();
        std::fs::write(temp.path().join("lower/b"), b"second").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let a = fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode;
        let b = fs.lookup(ctx, fuse::ROOT_ID, c"b").unwrap().inode;
        let ah = fs
            .open(ctx, a, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let bh = fs
            .open(ctx, b, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let (started, entered) = channel();
        let (resume, waiting) = channel();
        let (finished, completed) = channel();
        let fs = &fs;
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                let mut writer = ReadWriter {
                    gate: Some((started, waiting)),
                    bytes: Vec::new(),
                };
                let result = fs.read(ctx, a, ah, &mut writer, 16, 0, None, 0);
                (result, writer.bytes)
            });
            if let Err(error) = entered.recv_timeout(Duration::from_secs(2)) {
                let _ = resume.send(());
                panic!("backing READ did not reach its blocking point: {error}");
            }
            scope.spawn(move || {
                let mut writer = ReadWriter {
                    gate: None,
                    bytes: Vec::new(),
                };
                let result = fs.read(ctx, b, bh, &mut writer, 16, 0, None, 0);
                finished.send((result, writer.bytes)).unwrap();
            });
            let second = completed.recv_timeout(Duration::from_secs(2));
            if second.is_err() {
                resume.send(()).unwrap();
                panic!("independent READ serialized behind backing I/O");
            }
            let (result, bytes) = second.unwrap();
            let (released, done) = channel();
            scope.spawn(move || {
                let result = fs.release(ctx, a, libc::O_RDONLY as u32, ah, false, false, None);
                released.send(result).unwrap();
            });
            let premature = done.recv_timeout(Duration::from_millis(20));
            let (queried, query_done) = channel();
            scope.spawn(move || {
                queried
                    .send(
                        fs.lookup(ctx, fuse::ROOT_ID, c"b")
                            .map(|entry| entry.attr.st_size),
                    )
                    .unwrap();
            });
            // A blocked close must not exclude metadata on another object.
            let unrelated_metadata = query_done.recv_timeout(Duration::from_secs(2));
            resume.send(()).unwrap();
            assert_eq!(result.unwrap(), 6);
            assert_eq!(bytes, b"second");
            assert!(premature.is_err(), "release raced retained backing handle");
            assert_eq!(
                unrelated_metadata
                    .expect("RELEASE blocked unrelated LOOKUP")
                    .unwrap(),
                6
            );
            done.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
            let (result, bytes) = first.join().unwrap();
            assert_eq!(result.unwrap(), 5);
            assert_eq!(bytes, b"first");
        });
        fs.release(ctx, b, libc::O_RDONLY as u32, bh, false, false, None)
            .unwrap();
    }

    #[test]
    fn readonly_open_overlaps_backing_read_but_writable_open_waits() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/a"), b"first").unwrap();
        std::fs::write(temp.path().join("lower/b"), b"second").unwrap();
        std::fs::write(temp.path().join("lower/c"), b"third").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let a = fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode;
        let b = fs.lookup(ctx, fuse::ROOT_ID, c"b").unwrap().inode;
        let ah = fs
            .open(ctx, a, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let c = fs.lookup(ctx, fuse::ROOT_ID, c"c").unwrap().inode;
        let ch = fs
            .open(ctx, c, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let (started, entered) = channel();
        let (resume, waiting) = channel();
        let (opened, ready) = channel();
        let (write_started, write_entered) = channel();
        let (write_opened, write_ready) = channel();
        let fs = &fs;
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                let mut writer = ReadWriter {
                    gate: Some((started, waiting)),
                    bytes: Vec::new(),
                };
                fs.read(ctx, a, ah, &mut writer, 16, 0, None, 0).unwrap();
                assert_eq!(writer.bytes, b"first");
            });
            if let Err(error) = entered.recv_timeout(Duration::from_secs(2)) {
                let _ = resume.send(());
                panic!("backing READ did not reach its blocking point: {error}");
            }
            scope.spawn(move || {
                opened
                    .send(fs.open(ctx, b, false, libc::O_RDONLY as u32))
                    .unwrap();
            });
            let readonly = ready.recv_timeout(Duration::from_secs(2));
            if readonly.is_err() {
                resume.send(()).unwrap();
                panic!("independent read-only OPEN serialized behind backing READ");
            }
            let bh = match readonly.unwrap() {
                Ok((Some(handle), _)) => handle,
                result => {
                    resume.send(()).unwrap();
                    panic!("read-only OPEN failed: {result:?}");
                }
            };
            let (changed, change_ready) = channel();
            scope.spawn(move || {
                let result = (|| {
                    let wh = fs.open(ctx, b, false, libc::O_RDWR as u32)?.0.unwrap();
                    fs.release(ctx, b, libc::O_RDWR as u32, wh, false, false, None)?;
                    fs.rename(ctx, fuse::ROOT_ID, c"b", fuse::ROOT_ID, c"renamed", 0)?;
                    fs.unlink(ctx, fuse::ROOT_ID, c"renamed")?;
                    fs.release(ctx, b, libc::O_RDONLY as u32, bh, false, false, None)
                })();
                changed.send(result).unwrap();
            });
            let independent = change_ready.recv_timeout(Duration::from_secs(2));
            if independent.is_err() {
                resume.send(()).unwrap();
                panic!("independent namespace mutation waited for unrelated READ");
            }
            independent.unwrap().unwrap();
            scope.spawn(move || {
                write_started.send(()).unwrap();
                write_opened
                    .send(fs.open(ctx, a, false, libc::O_RDWR as u32))
                    .unwrap();
            });
            if let Err(error) = write_entered.recv_timeout(Duration::from_secs(2)) {
                resume.send(()).unwrap();
                panic!("writable OPEN did not start: {error}");
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !fs
                .io_activity
                .state
                .lock()
                .unwrap()
                .blocked
                .contains_key(&ah)
            {
                if std::time::Instant::now() >= deadline {
                    resume.send(()).unwrap();
                    panic!("same-object writer did not install its fence");
                }
                std::thread::yield_now();
            }
            // The namespace writer is now waiting for a, holding the metadata
            // write guard. New I/O admission on c must still proceed.
            let (read_done, read_ready) = channel();
            scope.spawn(move || {
                let mut writer = ReadWriter {
                    gate: None,
                    bytes: Vec::new(),
                };
                let result = fs.read(ctx, c, ch, &mut writer, 16, 0, None, 0);
                read_done.send((result, writer.bytes)).unwrap();
            });
            let other = read_ready.recv_timeout(Duration::from_secs(2));
            if other.is_err() {
                resume.send(()).unwrap();
                panic!("new unrelated I/O admission waited for the namespace writer");
            }
            let (result, bytes) = other.unwrap();
            assert_eq!(result.unwrap(), 5);
            assert_eq!(bytes, b"third");
            let premature = write_ready.recv_timeout(Duration::from_millis(20));
            resume.send(()).unwrap();
            assert!(
                premature.is_err(),
                "writable OPEN bypassed the mutation barrier"
            );
            let wh = write_ready
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
                .0
                .unwrap();
            first.join().unwrap();
            fs.release(ctx, a, libc::O_RDWR as u32, wh, false, false, None)
                .unwrap();
        });
        fs.release(ctx, a, libc::O_RDONLY as u32, ah, false, false, None)
            .unwrap();
        fs.release(ctx, c, libc::O_RDONLY as u32, ch, false, false, None)
            .unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("lower/b")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn sharded_creations_in_disjoint_parents_overlap() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        // Pick two directories that land on different shards deterministically.
        let mut picked: Vec<&str> = Vec::new();
        for candidate in [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
        ] {
            if picked.is_empty() {
                picked.push(candidate);
                continue;
            }
            let different = namespace_shard_index(Some(Path::new(&format!("/{candidate}"))))
                != namespace_shard_index(Some(Path::new(&format!("/{}", picked[0]))));
            if different {
                picked.push(candidate);
                break;
            }
        }
        assert_eq!(picked.len(), 2, "expected two distinct-shard directories");
        let first_name = CString::new(picked[0]).unwrap();
        let second_name = CString::new(picked[1]).unwrap();
        fs.mkdir(
            ctx,
            fuse::ROOT_ID,
            first_name.as_c_str(),
            0o755,
            0,
            Extensions::default(),
        )
        .unwrap();
        fs.mkdir(
            ctx,
            fuse::ROOT_ID,
            second_name.as_c_str(),
            0o755,
            0,
            Extensions::default(),
        )
        .unwrap();
        let first_dir = fs
            .lookup(ctx, fuse::ROOT_ID, first_name.as_c_str())
            .unwrap()
            .inode;
        let second_dir = fs
            .lookup(ctx, fuse::ROOT_ID, second_name.as_c_str())
            .unwrap()
            .inode;

        let (guard, _held) = fs.write_child_operation(first_dir, c"held").unwrap();
        let fs_ref = &fs;
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                done.send(fs_ref.mkdir(ctx, second_dir, c"other", 0o755, 0, Extensions::default()))
                    .unwrap();
            });
            let result = ready.recv_timeout(Duration::from_secs(2));
            drop(guard);
            result
                .expect("creation in a disjoint parent serialized behind a shard")
                .unwrap();
        });
        assert!(
            fs.lookup(ctx, second_dir, c"other").unwrap().attr.st_mode & libc::S_IFMT
                == libc::S_IFDIR
        );
    }

    #[test]
    fn sharded_creations_in_the_same_parent_serialize() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        fs.mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
            .unwrap();
        let dir = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;

        let guard = fs.write_child_operation(dir, c"held").unwrap().0;
        let fs_ref = &fs;
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                done.send(fs_ref.mkdir(ctx, dir, c"child", 0o755, 0, Extensions::default()))
                    .unwrap();
            });
            let blocked = ready.recv_timeout(Duration::from_millis(150));
            drop(guard);
            assert!(
                blocked.is_err(),
                "same-parent creation did not serialize behind the shard"
            );
            ready
                .recv_timeout(Duration::from_secs(2))
                .expect("same-parent creation never completed after release")
                .unwrap();
        });
    }

    #[test]
    fn sharded_admission_still_excludes_structural_mutations() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        fs.mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
            .unwrap();
        let dir = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;

        // A sharded admission blocks the exclusive (structural) admission...
        let guard = fs.write_child_operation(dir, c"held").unwrap().0;
        let fs_ref = &fs;
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                done.send(fs_ref.rename(ctx, fuse::ROOT_ID, c"dir", fuse::ROOT_ID, c"moved", 0))
                    .unwrap();
            });
            let blocked = ready.recv_timeout(Duration::from_millis(150));
            drop(guard);
            assert!(blocked.is_err(), "rename bypassed a sharded admission");
            ready
                .recv_timeout(Duration::from_secs(2))
                .expect("rename never completed after release")
                .unwrap();
        });

        // ...and the exclusive admission blocks every sharded admission.
        let exclusive = fs.write_operation().unwrap();
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                done.send(fs_ref.mkdir(ctx, dir, c"child", 0o755, 0, Extensions::default()))
                    .unwrap();
            });
            let blocked = ready.recv_timeout(Duration::from_millis(150));
            drop(exclusive);
            assert!(
                blocked.is_err(),
                "sharded creation bypassed the exclusive admission"
            );
            ready
                .recv_timeout(Duration::from_secs(2))
                .expect("sharded creation never completed after release")
                .unwrap();
        });
    }

    #[test]
    fn sharded_admission_falls_back_when_prepared_copy_up_is_enabled() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        fs.configure_prepared_copy_up(true);
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        fs.mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
            .unwrap();
        let dir = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;

        // The child admission must have fallen back to the exclusive guard,
        // so an unrelated exclusive admission cannot overtake it.
        let guard = fs.write_child_operation(dir, c"held").unwrap().0;
        let fs_ref = &fs;
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                done.send(fs_ref.rename(ctx, fuse::ROOT_ID, c"dir", fuse::ROOT_ID, c"moved", 0))
                    .unwrap();
            });
            let blocked = ready.recv_timeout(Duration::from_millis(150));
            drop(guard);
            assert!(
                blocked.is_err(),
                "fallback admission did not hold the exclusive guard"
            );
            ready
                .recv_timeout(Duration::from_secs(2))
                .expect("rename never completed after release")
                .unwrap();
        });
    }

    #[test]
    fn sharded_admission_releases_directory_names_at_drop() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        if fs.physical_lowers_immutable() {
            fs.configure_directory_names_cache(true);
        }
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        fs.mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
            .unwrap();
        let dir = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;

        {
            let (handle, _) = fs.opendir(ctx, dir, 0).unwrap();
            fs.releasedir(ctx, dir, 0, handle.unwrap()).unwrap();
        }
        {
            let guard = fs.write_child_operation(dir, c"held").unwrap().0;
            if fs.directory_names_cache_enabled {
                assert!(
                    fs.directory_names_cache.lock().unwrap().entry.is_none(),
                    "admission must invalidate the listing cache"
                );
            }
            drop(guard);
        }
        if fs.directory_names_cache_enabled {
            // The release-side invalidation keeps no listing from a mutation
            // window even when the mutation itself never touched the host.
            assert!(fs.directory_names_cache.lock().unwrap().entry.is_none());
            let (handle, _) = fs.opendir(ctx, dir, 0).unwrap();
            fs.releasedir(ctx, dir, 0, handle.unwrap()).unwrap();
            let cached = fs.directory_names_cache.lock().unwrap();
            assert!(
                cached.entry.is_some(),
                "a clean publication after the mutation must be cacheable"
            );
        }
    }

    #[test]
    fn new_stages_use_compact_journals_and_reopening_preserves_both_formats() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("file"), b"original").unwrap();
        for legacy in [false, true] {
            let stage = temp.path().join(format!("stage-{legacy}"));
            let journal = stage.join("preimages");
            let cfg = Config {
                lower_mutability: Vec::new(),
                lower_dirs: vec![target.to_str().unwrap().into()],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: stage.join("upper").to_str().unwrap().into(),
                work_dir: None,
                preimage_dir: Some(journal.to_str().unwrap().into()),
                excluded_paths: vec![],
                access_policy: Default::default(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            };
            if legacy {
                let core = OverlayCore::new_with_exclusions_and_preimages(
                    vec![target.clone()],
                    stage.join("upper"),
                    None,
                    vec![],
                    Some(journal.clone()),
                )
                .unwrap();
                core.observe_read(Path::new("file")).unwrap();
            }
            let fs = OverlayFs::new(cfg.clone(), Arc::new(InodeAllocator::new())).unwrap();
            fs.core.observe_read(Path::new("file")).unwrap();
            let original = pvisor_overlay_core::load_preimages(&journal).unwrap();
            assert_eq!(original.len(), 1);
            assert_eq!(journal.join("log-v2").exists(), !legacy);
            assert_eq!(journal.join("entries/format-v2.json").exists(), !legacy);
            drop(fs);
            let restored = OverlayFs::open_existing(cfg, Arc::new(InodeAllocator::new())).unwrap();
            std::fs::write(target.join("file"), b"later host edit").unwrap();
            restored.core.observe_read(Path::new("file")).unwrap();
            restored.core.copy_up(Path::new("file")).unwrap();
            assert_eq!(
                pvisor_overlay_core::load_preimages(&journal).unwrap()[0].state,
                original[0].state
            );
            std::fs::write(target.join("file"), b"original").unwrap();
        }
    }

    fn parent_cache_config(root: &Path) -> Config {
        Config {
            lower_mutability: Vec::new(),
            lower_dirs: vec![root.join("lower").to_string_lossy().into_owned()],
            apply_target: None,
            baseline_lower: None,
            baseline_content_index: None,
            upper_dir: root.join("upper").to_string_lossy().into_owned(),
            work_dir: None,
            preimage_dir: None,
            excluded_paths: vec!["private".into()],
            access_policy: pvisor_overlay_core::FileAccessPolicy::new(
                vec!["private/**".into()],
                vec![],
            )
            .unwrap(),
            semantics: passthrough::PermissionSemantics::LinuxComplete,
        }
    }

    fn parent_cache_fixture(root: &Path) -> OverlayFs {
        let fs =
            OverlayFs::new(parent_cache_config(root), Arc::new(InodeAllocator::new())).unwrap();
        fs.init(FsOptions::empty()).unwrap();
        fs
    }

    #[test]
    fn layer_selection_uses_the_resolved_index_and_preserves_policy_errors() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let nested = lower.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("file"), b"nested layer").unwrap();
        let mut config = parent_cache_fixture(temp.path()).snapshot_config.clone();
        config
            .lower_dirs
            .push(nested.to_string_lossy().into_owned());
        let fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        assert_eq!(fs.layer(Path::new("file")).unwrap().0, 2);
        assert_eq!(fs.layer(Path::new("nested/file")).unwrap().0, 1);
        assert_eq!(
            fs.layer(Path::new("private/secret"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        assert_eq!(
            fs.layer(Path::new("missing")).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    #[cfg(target_os = "linux")]
    fn local_flush_fixture(root: &Path, immutable: bool, writeback: bool) -> OverlayFs {
        let mut config = parent_cache_fixture(root).snapshot_config.clone();
        config.lower_mutability = vec![if immutable {
            pvisor_overlay_core::LayerMutability::Immutable
        } else {
            pvisor_overlay_core::LayerMutability::Mutable
        }];
        let mut fs = OverlayFs::build_with_writeback(
            config,
            Arc::new(InodeAllocator::new()),
            false,
            Some(if writeback { "1" } else { "0" }),
        )
        .unwrap();
        fs.profile = pvisor_overlay_core::profile::Profile::enabled("local-flush-test");
        fs
    }

    #[cfg(target_os = "linux")]
    fn shared_qualification_fixture(
        root: &Path,
        shared: bool,
        data: bool,
        flush: bool,
    ) -> OverlayFs {
        let mut fs = negative_entry_fixture(root);
        fs.shared_open_qualification = shared;
        fs.profile
            .add("shared_open_qualification_enabled", u64::from(shared));
        for label in passthrough::OPEN_QUALIFICATION_COUNTERS {
            fs.profile.add(label, 0);
        }
        fs.configure_lower_data_cache(true, true, false).unwrap();
        fs.configure_readonly_flush_elision(true, true, false)
            .unwrap();
        let caps = if data {
            FsOptions::PVISOR_DATA_OBJECT
        } else {
            FsOptions::empty()
        } | if flush {
            FsOptions::PVISOR_LOCAL_FLUSH
        } else {
            FsOptions::empty()
        };
        let negotiated = fs.init(caps).unwrap();
        assert_eq!(negotiated.contains(FsOptions::PVISOR_DATA_OBJECT), data);
        assert_eq!(negotiated.contains(FsOptions::PVISOR_LOCAL_FLUSH), flush);
        fs
    }

    #[test]
    fn shared_open_qualification_setting_is_strict_and_defaults_off() {
        assert!(!shared_open_qualification_enabled(None).unwrap());
        assert!(!shared_open_qualification_enabled(Some(OsStr::new("0"))).unwrap());
        assert!(shared_open_qualification_enabled(Some(OsStr::new("1"))).unwrap());
        for value in [b"".as_slice(), b"true", b"2", b" 1", b"\xff"] {
            assert_eq!(
                shared_open_qualification_enabled(Some(OsStr::from_bytes(value)))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_open_qualification_preserves_ids_fixed_eof_copyup_and_fresh_fd_checks() {
        let ctx = root_context();
        for shared in [false, true] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            let fs = shared_qualification_fixture(temp.path(), shared, true, true);
            let inode = fs.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap().inode;
            let first = fs
                .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            let second = fs
                .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            assert!(first.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
            assert!(second.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
            let receipt = first.data_object.unwrap();
            assert_eq!(receipt.size, 5);
            assert_eq!(second.data_object, Some(receipt));
            assert_ne!(first.handle, second.handle);
            let profile = fs.profile.report().unwrap();
            for (label, legacy, combined) in [
                ("open_qualification_fgetfl_executions", 4, 2),
                ("open_qualification_fstat_executions", 4, 0),
                ("open_qualification_statx_executions", 2, 2),
                ("open_qualification_fstatfs_executions", 4, 2),
                ("open_qualification_shared_executions", 0, 2),
                ("open_qualification_receipt_hits", 0, 2),
            ] {
                assert_eq!(
                    profile.measurements[label].units,
                    if shared { combined } else { legacy }
                );
            }
            assert_eq!(
                profile.measurements["lower_data_cache_object_registrations"].units,
                1
            );
            assert_eq!(
                profile.measurements["lower_data_cache_object_reuses"].units,
                1
            );
            // The old receipt API has no saved evidence: a later call must
            // perform fresh native qualification even when sharing is enabled.
            assert_eq!(
                fs.lower_data_object(inode, first.handle.unwrap()),
                Some(receipt)
            );
            let after = fs.profile.report().unwrap();
            for label in [
                "open_qualification_fgetfl_executions",
                "open_qualification_fstat_executions",
                "open_qualification_statx_executions",
                "open_qualification_fstatfs_executions",
            ] {
                assert_eq!(
                    after.measurements[label].units,
                    profile.measurements[label].units + 1
                );
            }
            let writer = fs
                .open_for_reply(ctx, inode, false, libc::O_RDWR as u32, false)
                .unwrap();
            assert!(writer.data_object.is_none());
            assert!(!writer.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
            std::fs::write(temp.path().join("upper/existing"), b"longer upper bytes").unwrap();
            let upper = fs
                .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            assert!(upper.data_object.is_none());
            assert!(!upper.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
            let mut bytes = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            fs.read(
                ctx,
                inode,
                first.handle.unwrap(),
                &mut bytes,
                64,
                0,
                None,
                0,
            )
            .unwrap();
            assert_eq!(bytes.bytes, b"lower");
            for opened in [first, second, writer, upper] {
                let handle = opened.handle.unwrap();
                fs.release(ctx, inode, 0, handle, false, false, None)
                    .unwrap();
                assert!(fs.lower_data_object(inode, handle).is_none());
            }
            assert!(fs.handles.lock().unwrap().is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_open_qualification_preserves_feature_independence_and_snapshot_schema() {
        let ctx = root_context();
        for (data, flush) in [(false, false), (false, true), (true, false), (true, true)] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            std::fs::write(temp.path().join("lower/linked"), b"aliased").unwrap();
            std::fs::hard_link(
                temp.path().join("lower/linked"),
                temp.path().join("lower/alias"),
            )
            .unwrap();
            let fs = shared_qualification_fixture(temp.path(), true, data, flush);
            let inode = fs.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap().inode;
            let reply = fs
                .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, data)
                .unwrap();
            assert_eq!(reply.data_object.is_some(), data);
            assert_eq!(
                reply.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH),
                flush
            );
            let profile = fs.profile.report().unwrap();
            assert_eq!(
                profile.measurements["open_qualification_fgetfl_executions"].units,
                u64::from(data || flush)
            );
            assert_eq!(
                profile.measurements["open_qualification_fstat_executions"].units,
                u64::from(!data && flush)
            );
            assert_eq!(
                profile.measurements["open_qualification_statx_executions"].units,
                u64::from(data)
            );
            assert_eq!(
                profile.measurements["open_qualification_fstatfs_executions"].units,
                u64::from(data || flush)
            );
            let linked = fs.lookup(ctx, fuse::ROOT_ID, c"linked").unwrap().inode;
            let linked_reply = fs
                .open_for_reply(ctx, linked, false, libc::O_RDONLY as u32, data)
                .unwrap();
            assert!(linked_reply.data_object.is_none());
            assert_eq!(
                linked_reply
                    .options
                    .contains(OpenOptions::PVISOR_LOCAL_FLUSH),
                flush
            );
            let mut bytes = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            fs.read(
                ctx,
                linked,
                linked_reply.handle.unwrap(),
                &mut bytes,
                32,
                0,
                None,
                0,
            )
            .unwrap();
            assert_eq!(bytes.bytes, b"aliased");
            fs.release(
                ctx,
                linked,
                0,
                linked_reply.handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            if !data && !flush {
                let state = fs.capture_state().unwrap();
                let serialized = serde_json::to_value(&state).unwrap();
                assert!(!serialized.to_string().contains("qualification"));
                let mut restored = OverlayFs::open_existing(
                    fs.snapshot_config.clone(),
                    Arc::new(InodeAllocator::new()),
                )
                .unwrap();
                restored.shared_open_qualification = false;
                restored.restore_state(&state).unwrap();
                assert!(!restored.shared_open_qualification);
                let restored_reply = restored
                    .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, false)
                    .unwrap();
                assert!(restored_reply.data_object.is_none());
                restored
                    .release(
                        ctx,
                        inode,
                        0,
                        restored_reply.handle.unwrap(),
                        false,
                        false,
                        None,
                    )
                    .unwrap();
            } else {
                assert_eq!(
                    fs.capture_state().unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
            }
            fs.release(ctx, inode, 0, reply.handle.unwrap(), false, false, None)
                .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_open_qualification_keeps_core_denials_and_live_mutable_reopens() {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("file"), b"before").unwrap();
        std::fs::write(lower.join("private/key"), b"denied").unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        fs.shared_open_qualification = true;
        fs.configure_lower_data_cache(true, true, false).unwrap();
        fs.configure_readonly_flush_elision(true, true, false)
            .unwrap();
        let negotiated = fs
            .init(FsOptions::PVISOR_DATA_OBJECT | FsOptions::PVISOR_LOCAL_FLUSH)
            .unwrap();
        assert!(
            !negotiated.intersects(FsOptions::PVISOR_DATA_OBJECT | FsOptions::PVISOR_LOCAL_FLUSH)
        );
        let ctx = root_context();
        let denied = fs.allocate_inode(PathBuf::from("private/key"));
        assert_eq!(
            fs.open_for_reply(ctx, denied, false, libc::O_RDONLY as u32, true)
                .err()
                .expect("Core denial must precede native qualification")
                .raw_os_error(),
            Some(libc::EACCES)
        );
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        for expected in [b"before".as_slice(), b"after external change".as_slice()] {
            std::fs::write(lower.join("file"), expected).unwrap();
            let reply = fs
                .open_for_reply(ctx, inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            assert!(reply.data_object.is_none());
            assert!(!reply.options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
            let mut bytes = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            fs.read(
                ctx,
                inode,
                reply.handle.unwrap(),
                &mut bytes,
                64,
                0,
                None,
                0,
            )
            .unwrap();
            assert_eq!(bytes.bytes, expected);
            fs.release(ctx, inode, 0, reply.handle.unwrap(), false, false, None)
                .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_open_qualification_keeps_second_backend_check_and_no_reusable_evidence() {
        use pvisor_overlay_core::backend::{BackendAttachment, FileAttr, ReadOnlyBackend};
        struct UnavailableProjection;
        impl ReadOnlyBackend for UnavailableProjection {
            fn prepare_metadata(&self, _: &Path) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn prepare_directory(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
            fn attributes(&self, _: &Path) -> io::Result<FileAttr> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn read_at(&self, _: &Path, _: u64, _: u32) -> io::Result<Vec<u8>> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn materialize_file(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
            fn materialize_tree(&self, path: &Path) -> io::Result<()> {
                self.prepare_metadata(path)
            }
        }
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let fs = shared_qualification_fixture(temp.path(), true, true, true);
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap().inode;
        let opened = fs
            .open_native_for_reply(ctx, inode, false, libc::O_RDONLY as u32, true)
            .unwrap();
        assert!(opened.data_identity.as_ref().unwrap().is_some());
        let handle = opened.reply.handle.unwrap();
        let attachment =
            BackendAttachment::new(&temp.path().join("lower"), Arc::new(UnavailableProjection))
                .unwrap();
        assert!(fs
            .lower_data_object_with_identity(inode, handle, opened.data_identity)
            .is_none());
        assert!(fs.lower_data_objects.lock().unwrap().ids.is_empty());
        let before = fs.profile.report().unwrap();
        assert_eq!(
            before.measurements["open_qualification_receipt_hits"].units,
            0
        );
        drop(attachment);
        assert!(fs.lower_data_object(inode, handle).is_some());
        let after = fs.profile.report().unwrap();
        assert_eq!(
            after.measurements["open_qualification_legacy_data_executions"].units,
            1
        );
        fs.release(ctx, inode, 0, handle, false, false, None)
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_open_qualification_flows_through_augmentation_without_marking_virtual_files() {
        use super::super::augment_fs::AugmentFs;
        use super::super::virtual_entry::{VirtualDirEntry, VirtualEntry, VirtualEntryContent};
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let inner = shared_qualification_fixture(temp.path(), true, true, true);
        let allocator = inner.inode_alloc.clone();
        let fs = AugmentFs::new(
            inner,
            &allocator,
            vec![VirtualDirEntry {
                name: CString::new("synthetic").unwrap(),
                entry: VirtualEntry {
                    mode: 0o444,
                    one_shot: false,
                    content: VirtualEntryContent::File {
                        data: Arc::from(b"virtual".as_slice()),
                    },
                },
            }],
        );
        let ctx = root_context();
        let ordinary = fs.lookup(ctx, fuse::ROOT_ID, c"existing").unwrap().inode;
        let ordinary_reply = fs
            .open_for_reply(ctx, ordinary, false, libc::O_RDONLY as u32, true)
            .unwrap();
        assert!(ordinary_reply.data_object.is_some());
        assert!(ordinary_reply
            .options
            .contains(OpenOptions::PVISOR_LOCAL_FLUSH));
        let virtual_inode = fs.lookup(ctx, fuse::ROOT_ID, c"synthetic").unwrap().inode;
        let virtual_reply = fs
            .open_for_reply(ctx, virtual_inode, false, libc::O_RDONLY as u32, true)
            .unwrap();
        assert!(virtual_reply.data_object.is_none());
        assert_eq!(virtual_reply.handle, Some(0));
        assert!(!virtual_reply
            .options
            .contains(OpenOptions::PVISOR_LOCAL_FLUSH));
        let profile = fs
            .diagnostic_profiles()
            .into_iter()
            .find(|p| {
                p.measurements
                    .contains_key("open_qualification_shared_executions")
            })
            .unwrap();
        assert_eq!(
            profile.measurements["open_qualification_shared_executions"].units,
            1
        );
        for (inode, reply, expected) in [
            (ordinary, ordinary_reply, b"lower".as_slice()),
            (virtual_inode, virtual_reply, b"virtual".as_slice()),
        ] {
            let mut bytes = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            fs.read(
                ctx,
                inode,
                reply.handle.unwrap(),
                &mut bytes,
                32,
                0,
                None,
                0,
            )
            .unwrap();
            assert_eq!(bytes.bytes, expected);
            fs.release(ctx, inode, 0, reply.handle.unwrap(), false, false, None)
                .unwrap();
        }
    }

    #[test]
    fn lower_data_object_ids_are_bounded_never_recycled_and_layer_specific() {
        let mut table = LowerDataObjects::default();
        let mut domains = LowerDataObjects::default();
        let native = domains
            .register(LowerDataKey::Native((1, 2, 3, 4, 5)))
            .unwrap()
            .0;
        let key = LowerDataKey::Logical {
            layer: 1,
            object: 3,
            size: 5,
        };
        let logical = domains.register(key).unwrap().0;
        assert_ne!(native.id, logical.id);
        assert_eq!(domains.register(key), Some((logical, false)));
        let first = LowerDataKey::Native((1, 2, 3, 4, 5));
        let (a, fresh) = table.register(first).unwrap();
        assert!(fresh);
        assert_eq!(a, LowerDataObject { id: 1, size: 5 });
        assert_eq!(table.register(first), Some((a, false)));
        for index in 1..MAX_LOWER_DATA_OBJECTS {
            let key = LowerDataKey::Native((1, 2, index as u64 + 3, 4, 5));
            assert_eq!(table.register(key).unwrap().0.id, index as u32 + 1);
        }
        assert!(table
            .register(LowerDataKey::Native((2, 2, 3, 4, 5)))
            .is_none());
        assert_eq!(table.register(first), Some((a, false))); // hit still works at limit
        assert_eq!(table.ids.len(), MAX_LOWER_DATA_OBJECTS);
        let mut layers = LowerDataObjects::default();
        assert_ne!(
            layers.register(first).unwrap().0.id,
            layers
                .register(LowerDataKey::Native((2, 2, 3, 4, 5)))
                .unwrap()
                .0
                .id
        );
        assert_ne!(
            layers.register(first).unwrap().0.id,
            layers
                .register(LowerDataKey::Native((1, 2, 3, 4, 6)))
                .unwrap()
                .0
                .id
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lower_data_objects_preserve_open_checks_fixed_eof_and_old_lower_binding() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("file"), b"lower").unwrap();
        std::fs::write(lower.join("private/key"), b"denied").unwrap();
        std::fs::write(lower.join("linked"), b"linked").unwrap();
        std::fs::hard_link(lower.join("linked"), lower.join("alias")).unwrap();
        let mut fs = local_flush_fixture(temp.path(), true, false);
        fs.configure_lower_data_cache(true, true, false).unwrap();
        assert!(fs
            .init(FsOptions::PVISOR_DATA_OBJECT)
            .unwrap()
            .contains(FsOptions::PVISOR_DATA_OBJECT));
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let (h1, opts) = fs.open(ctx, inode, false, libc::O_RDONLY as u32).unwrap();
        assert!(opts.contains(OpenOptions::PVISOR_DATA_OBJECT));
        let h1 = h1.unwrap();
        let receipt = fs.lower_data_object(inode, h1);
        if let Some(receipt) = receipt {
            assert_ne!(receipt.id, 0);
            assert_eq!(receipt.size, 5);
        }
        assert!(fs.lower_data_object(inode + 100, h1).is_none());
        let (h2, _) = fs.open(ctx, inode, false, libc::O_RDONLY as u32).unwrap();
        let h2 = h2.unwrap();
        assert_eq!(fs.lower_data_object(inode, h2), receipt);
        fs.release(ctx, inode, 0, h2, false, false, None).unwrap();
        let (writer, opts) = fs.open(ctx, inode, false, libc::O_RDWR as u32).unwrap();
        assert!(!opts.contains(OpenOptions::PVISOR_DATA_OBJECT));
        assert!(fs.lower_data_object(inode, writer.unwrap()).is_none());
        std::fs::write(temp.path().join("upper/file"), b"upper grew substantially").unwrap();
        assert_eq!(fs.lower_data_object(inode, h1), receipt); // fixed lower EOF
        let mut bytes = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        fs.read(ctx, inode, h1, &mut bytes, 64, 0, None, 0).unwrap();
        assert_eq!(bytes.bytes, b"lower");
        let (upper, opts) = fs.open(ctx, inode, false, libc::O_RDONLY as u32).unwrap();
        assert!(!opts.contains(OpenOptions::PVISOR_DATA_OBJECT));
        assert!(fs.lower_data_object(inode, upper.unwrap()).is_none());
        // This fixture denies private/**. Core conservatively rejects every
        // multi-link regular file when any denial exists, before native OPEN.
        // The native descriptor test independently covers nlink qualification.
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"linked")
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        let denied = fs.allocate_inode(PathBuf::from("private/key"));
        assert!(fs.open(ctx, denied, false, libc::O_RDONLY as u32).is_err());
        for (node, handle) in [
            (inode, h1),
            (inode, writer.unwrap()),
            (inode, upper.unwrap()),
        ] {
            fs.release(ctx, node, 0, handle, false, false, None)
                .unwrap();
        }
        assert!(fs.handles.lock().unwrap().is_empty());
        if receipt.is_some() {
            assert_eq!(fs.lower_data_objects.lock().unwrap().ids.len(), 1);
        }
        assert_eq!(std::fs::read(lower.join("file")).unwrap(), b"lower");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lower_data_configuration_fallback_snapshot_and_destroy_lifetime() {
        for (requested, guest_cache, dax, immutable, wb, guest, expected) in [
            (false, true, false, true, false, true, false),
            (true, false, false, true, false, true, false),
            (true, true, true, true, false, true, false),
            (true, true, false, false, false, true, false),
            (true, true, false, true, true, true, false),
            (true, true, false, true, false, false, false),
            (true, true, false, true, false, true, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let mut fs = local_flush_fixture(temp.path(), immutable, wb);
            fs.configure_lower_data_cache(requested, guest_cache, dax)
                .unwrap();
            assert_eq!(
                fs.configure_lower_data_cache(requested, guest_cache, dax)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
            let old_state = fs.capture_state().unwrap();
            let caps = FsOptions::WRITEBACK_CACHE
                | if guest {
                    FsOptions::PVISOR_DATA_OBJECT
                } else {
                    FsOptions::empty()
                };
            assert_eq!(
                fs.init(caps)
                    .unwrap()
                    .contains(FsOptions::PVISOR_DATA_OBJECT),
                expected
            );
            assert_eq!(
                fs.profile.report().unwrap().measurements["lower_data_cache_enabled"].units,
                u64::from(expected)
            );
            if expected {
                assert_eq!(
                    fs.capture_state().unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
                assert_eq!(
                    fs.restore_state(&old_state).unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
                fs.lower_data_objects
                    .lock()
                    .unwrap()
                    .register(LowerDataKey::Native((1, 2, 3, 4, 5)))
                    .unwrap();
            } else {
                fs.capture_state().unwrap();
            }
            fs.destroy();
            assert!(!fs.lower_data_cache_active.load(Ordering::Relaxed));
            if expected {
                assert_eq!(fs.lower_data_objects.lock().unwrap().ids.len(), 1);
            }
            fs.init(FsOptions::empty()).unwrap();
            if expected {
                assert_eq!(
                    fs.capture_state().unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
            } else {
                fs.capture_state().unwrap();
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_flush_negotiation_requires_explicit_compatible_configuration() {
        for (requested, guest_cache, dax, immutable, complete, writeback, guest, expected) in [
            (false, true, false, true, true, false, true, false),
            (true, false, false, true, true, false, true, false),
            (true, true, true, true, true, false, true, false),
            (true, true, false, false, true, false, true, false),
            (true, true, false, true, false, false, true, false),
            (true, true, false, true, true, true, true, false),
            (true, true, false, true, true, false, false, false),
            (true, true, false, true, true, false, true, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let mut fs = local_flush_fixture(temp.path(), immutable, writeback);
            if !complete {
                fs.snapshot_config.semantics = passthrough::PermissionSemantics::LinuxSimplified;
            }
            fs.configure_readonly_flush_elision(requested, guest_cache, dax)
                .unwrap();
            assert_eq!(
                fs.configure_readonly_flush_elision(requested, guest_cache, dax)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
            let capable = FsOptions::WRITEBACK_CACHE
                | if guest {
                    FsOptions::PVISOR_LOCAL_FLUSH
                } else {
                    FsOptions::empty()
                };
            let options = fs.init(capable).unwrap();
            assert_eq!(options.contains(FsOptions::PVISOR_LOCAL_FLUSH), expected);
            let profile = fs.profile.report().unwrap();
            assert_eq!(
                profile.measurements["readonly_flush_elision_requested"].units,
                u64::from(requested)
            );
            assert_eq!(
                profile.measurements["readonly_flush_elision_enabled"].units,
                u64::from(expected)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_flush_open_flags_preserve_native_binding_and_exclude_upper_writes_and_denials() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("file"), b"lower").unwrap();
        std::fs::write(lower.join("private/key"), b"denied").unwrap();
        let mut fs = local_flush_fixture(temp.path(), true, false);
        std::fs::write(temp.path().join("upper/upper"), b"upper").unwrap();
        fs.configure_readonly_flush_elision(true, true, false)
            .unwrap();
        fs.init(FsOptions::PVISOR_LOCAL_FLUSH).unwrap();
        let ctx = root_context();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        let (handle, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        let handle = handle.unwrap();
        let native = fs.handles.lock().unwrap().get(&handle).cloned().unwrap();
        let Handle::File(native) = native else {
            panic!("expected native file")
        };
        let qualified =
            fs.layers[native.layer.0].readonly_local_flush_eligible(native.inode, native.handle);
        assert_eq!(options.contains(OpenOptions::PVISOR_LOCAL_FLUSH), qualified);
        assert_eq!(native.layer.0, 1);
        assert!(!options.contains(OpenOptions::KEEP_CACHE)); // workspace data policy is unchanged
        let (writable, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDWR as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
        let (upper, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::PVISOR_LOCAL_FLUSH));
        let denied = fs.allocate_inode(PathBuf::from("private/key"));
        assert!(fs.open(ctx, denied, false, libc::O_RDONLY as u32).is_err());
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"private").is_err());
        for handle in [Some(handle), writable, upper].into_iter().flatten() {
            fs.release(ctx, entry.inode, 0, handle, false, false, None)
                .unwrap();
        }
        assert_eq!(std::fs::read(lower.join("file")).unwrap(), b"lower");
        assert!(fs.handles.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::ordinary_overlay(false, false)]
    #[case::stage(true, false)]
    #[case::host_writeback(true, true)]
    fn local_flush_for_stage_is_confined_to_readonly_upper_handles(
        #[case] stage: bool,
        #[case] host_writeback: bool,
    ) {
        let temp = tempfile::tempdir_in("/dev/shm").unwrap();
        let lower = temp.path().join("lower");
        let upper = temp.path().join("upper");
        std::fs::create_dir_all(&lower).unwrap();
        std::fs::write(lower.join("input"), b"original").unwrap();
        let mut config = parent_cache_config(temp.path());
        config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Mutable];
        if stage {
            let journal = temp.path().join("preimages");
            pvisor_overlay_core::stage::begin(
                &journal,
                pvisor_overlay_core::stage::StageDurability::Checkpoint,
            )
            .unwrap();
            config.apply_target = Some(lower.to_str().unwrap().into());
            config.preimage_dir = Some(journal.to_str().unwrap().into());
        }
        let mut fs =
            OverlayFs::build_with_writeback(config, Arc::new(InodeAllocator::new()), false, Some("0"))
                .unwrap();
        fs.configure_host_writeback(host_writeback, false).unwrap();
        fs.configure_readonly_flush_elision(true, true, false).unwrap();
        let negotiated = fs.init(FsOptions::PVISOR_LOCAL_FLUSH).unwrap();
        let qualified = stage && !host_writeback;
        assert_eq!(negotiated.contains(FsOptions::PVISOR_LOCAL_FLUSH), qualified);
        let ctx = root_context();
        let inode = fs.lookup(ctx, fuse::ROOT_ID, c"input").unwrap().inode;
        for (flags, expected) in [
            (libc::O_RDONLY, false),
            (libc::O_RDWR, false),
            (libc::O_RDONLY, qualified),
        ] {
            let (handle, opts) = fs.open(ctx, inode, false, flags as u32).unwrap();
            assert_eq!(opts.contains(OpenOptions::PVISOR_LOCAL_FLUSH), expected);
            assert!(!opts.contains(OpenOptions::KEEP_CACHE));
            fs.release(ctx, inode, flags as u32, handle.unwrap(), false, false, None)
                .unwrap();
        }
        assert_eq!(std::fs::read(lower.join("input")).unwrap(), b"original");
        assert_eq!(std::fs::read(upper.join("input")).unwrap(), b"original");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_flush_snapshot_boundary_and_destroy_reset_keep_old_sessions_compatible() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let mut fs = local_flush_fixture(temp.path(), true, false);
        fs.configure_readonly_flush_elision(true, true, false)
            .unwrap();
        fs.init(FsOptions::empty()).unwrap(); // old firmware never negotiates
        fs.capture_state().unwrap();
        fs.init(FsOptions::PVISOR_LOCAL_FLUSH).unwrap();
        assert_eq!(
            fs.capture_state().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        fs.destroy();
        assert!(!fs.readonly_flush_elision_active.load(Ordering::Relaxed));
        fs.init(FsOptions::empty()).unwrap();
        fs.capture_state().unwrap();
        fs.destroy();
        fs.init(FsOptions::PVISOR_LOCAL_FLUSH).unwrap();
        assert!(fs.readonly_flush_elision_active.load(Ordering::Relaxed));
        assert_eq!(
            fs.profile.report().unwrap().measurements["readonly_flush_elision_enabled"].units,
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regular_metadata_reply_keeps_the_pinned_root_after_host_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let original = temp.path().join("original-lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"old root").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        std::fs::rename(&lower, &original).unwrap();
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"different root contents").unwrap();
        assert_eq!(fs.core.metadata(Path::new("file")).unwrap().len(), 23);
        let before = std::fs::symlink_metadata(original.join("file")).unwrap();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!(entry.attr.st_size, 8);
        assert_eq!(fs.getattr(ctx, entry.inode, None).unwrap().0.st_size, 8);
        let after = std::fs::symlink_metadata(original.join("file")).unwrap();
        assert_eq!(
            (after.atime(), after.atime_nsec()),
            (before.atime(), before.atime_nsec())
        );
        let handle = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        assert_eq!(
            fs.read(ctx, entry.inode, handle, &mut output, 64, 0, None, 0)
                .unwrap(),
            8
        );
        assert_eq!(output.bytes, b"old root");
        fs.release(ctx, entry.inode, 0, handle, false, false, None)
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regular_metadata_reply_revalidates_parents_and_rejects_symlink_retargeting() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("directory")).unwrap();
        std::fs::write(lower.join("directory/file"), b"old").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let directory = fs.lookup(ctx, fuse::ROOT_ID, c"directory").unwrap().inode;
        let original = fs.lookup(ctx, directory, c"file").unwrap();
        assert_eq!(original.attr.st_size, 3);
        assert_eq!(fs.getattr(ctx, original.inode, None).unwrap().0.st_size, 3);
        std::fs::rename(lower.join("directory"), lower.join("old-directory")).unwrap();
        std::fs::create_dir(lower.join("directory")).unwrap();
        std::fs::write(lower.join("directory/file"), b"updated").unwrap();
        let replaced = fs.lookup(ctx, directory, c"file").unwrap();
        assert_eq!(replaced.attr.st_size, 7);
        let handle = fs
            .open(ctx, replaced.inode, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        fs.read(ctx, replaced.inode, handle, &mut output, 64, 0, None, 0)
            .unwrap();
        assert_eq!(output.bytes, b"updated");
        fs.release(ctx, replaced.inode, 0, handle, false, false, None)
            .unwrap();
        std::fs::rename(lower.join("directory"), lower.join("replaced-directory")).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), b"must not follow the ancestor link").unwrap();
        std::os::unix::fs::symlink(&outside, lower.join("directory")).unwrap();
        assert_eq!(
            fs.lookup(ctx, directory, c"file")
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::ENOTDIR)
        );
        let symlink = fs.lookup(ctx, fuse::ROOT_ID, c"directory").unwrap();
        assert_eq!(symlink.attr.st_mode & libc::S_IFMT, libc::S_IFLNK);
        assert_eq!(
            fs.getattr(ctx, symlink.inode, None).unwrap().0.st_mode & libc::S_IFMT,
            libc::S_IFLNK
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regular_metadata_hint_preserves_leaf_replacement_type_and_absence() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"original").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let path = Path::new("file");
        let inode = fs.allocate_inode(path.to_path_buf());
        let backing = fs.core.metadata_for_backing_lookup(path).unwrap();
        std::fs::remove_file(lower.join("file")).unwrap();
        std::os::unix::fs::symlink("outside", lower.join("file")).unwrap();
        let entry = fs.entry_on_backing(ctx, path, inode, &backing).unwrap();
        assert_eq!(entry.attr.st_mode & libc::S_IFMT, libc::S_IFLNK);
        assert_eq!(entry.attr.st_size, 7);
        std::fs::remove_file(lower.join("file")).unwrap();
        std::fs::create_dir(lower.join("file")).unwrap();
        let entry = fs.entry_on_backing(ctx, path, inode, &backing).unwrap();
        assert_eq!(entry.attr.st_mode & libc::S_IFMT, libc::S_IFDIR);
        std::fs::remove_dir(lower.join("file")).unwrap();
        assert_eq!(
            fs.entry_on_backing(ctx, path, inode, &backing)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regular_metadata_reply_keeps_upper_virtual_owners_and_hardlink_denials() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let upper = temp.path().join("upper");
        std::fs::create_dir(&lower).unwrap();
        std::fs::create_dir(&upper).unwrap();
        let marker = OsStr::new("user.containers.override_stat");
        pvisor_overlay_core::sys::set_xattr(&upper, marker, b"1234:2345:700", 0).unwrap();
        std::fs::write(upper.join("file"), b"upper bytes").unwrap();
        pvisor_overlay_core::sys::set_xattr(&upper.join("file"), marker, b"1234:2345:751", 0)
            .unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!((entry.attr.st_uid, entry.attr.st_gid), (1234, 2345));
        assert_eq!(entry.attr.st_mode & libc::S_IFMT, libc::S_IFREG);
        assert_eq!(entry.attr.st_mode & 0o7777, 0o751);
        assert_eq!(entry.attr.st_size, 11);
        std::fs::write(upper.join("file"), b"fresh upper metadata").unwrap();
        let (attr, _) = fs.getattr(ctx, entry.inode, None).unwrap();
        assert_eq!((attr.st_uid, attr.st_gid), (1234, 2345));
        assert_eq!(attr.st_mode & 0o7777, 0o751);
        assert_eq!(attr.st_size, 20);
        std::fs::write(lower.join("public"), b"protected alias").unwrap();
        std::fs::create_dir(lower.join("private")).unwrap();
        std::fs::hard_link(lower.join("public"), lower.join("private/alias")).unwrap();
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"public")
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"private").is_err());
    }

    #[test]
    fn restored_exclusions_only_add_unobserved_private_paths() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(mut state) = fs.capture_state().unwrap()
        else {
            panic!("overlay expected")
        };
        state.nodes.push((123, b"visible/file".to_vec()));
        let original = state.config.excluded_paths.clone();
        for paths in [
            vec![],
            vec![PathBuf::from("private"), PathBuf::from("visible")],
            vec![PathBuf::from("private"), PathBuf::from("../outside")],
            vec![PathBuf::from("private"), PathBuf::from("/absolute")],
        ] {
            assert!(state.rebind_exclusions(&paths).is_err());
            assert_eq!(
                state.config.excluded_paths, original,
                "failed rebinding changed exclusions"
            );
        }
        state
            .rebind_exclusions(&[PathBuf::from("private"), PathBuf::from("tmp/new-control")])
            .unwrap();
        assert_eq!(state.config.excluded_paths, ["private", "tmp/new-control"]);
        assert_eq!(state.nodes.last().unwrap().1, b"visible/file");
    }

    #[test]
    fn overlay_negotiates_its_directory_capabilities_independently_of_layers() {
        let directory = FsOptions::DO_READDIRPLUS | FsOptions::READDIRPLUS_AUTO;
        for capable in [
            FsOptions::empty(),
            FsOptions::READDIRPLUS_AUTO,
            FsOptions::DO_READDIRPLUS,
            directory,
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            let fs = parent_cache_fixture(temp.path());
            let negotiated = fs.init(capable).unwrap();
            let expected = if capable.contains(FsOptions::DO_READDIRPLUS) {
                capable & directory
            } else {
                FsOptions::empty()
            };
            assert_eq!(negotiated & directory, expected);
            fs.destroy();
        }
    }

    #[test]
    fn protected_workspace_seed_branches_share_lower_and_isolate_copy_up_and_journal() {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let source = temp.path().join("seed");
        std::fs::create_dir_all(source.join("lower")).unwrap();
        std::fs::write(source.join("lower/file"), b"original").unwrap();
        let mut config = parent_cache_fixture(&source).snapshot_config.clone();
        config.apply_target = Some(config.lower_dirs[0].clone());
        config.preimage_dir = Some(source.join("journal").to_string_lossy().into_owned());
        let fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        fs.init(FsOptions::empty()).unwrap();
        fs.core.observe_read(Path::new("file")).unwrap();
        let observations = pvisor_overlay_core::load_preimages(&source.join("journal")).unwrap();
        let super::super::snapshot::FsSnapshot::Overlay(mut seed) = fs.capture_state().unwrap()
        else {
            panic!("overlay");
        };
        drop(fs);
        seed.prepare_protected_workspace_seed().unwrap();
        let baseline = source.join("lower");
        let mut branches = Vec::new();
        for name in ["a", "b"] {
            let branch = temp.path().join(name);
            std::fs::create_dir(&branch).unwrap();
            for role in ["upper", "journal"] {
                pvisor::environment_snapshot::copy_owned_tree(
                    &source.join(role),
                    &branch.join(role),
                )
                .unwrap();
            }
            let mut state = seed.clone();
            state
                .validate_shared_readonly_layers(std::slice::from_ref(&baseline))
                .unwrap();
            state
                .rebind_roots(
                    |path| {
                        let path = Path::new(path);
                        Ok(if path == baseline {
                            path.to_owned()
                        } else {
                            branch.join(path.strip_prefix(&source).unwrap())
                        }
                        .to_string_lossy()
                        .into_owned())
                    },
                    std::slice::from_ref(&baseline),
                    false,
                    &[],
                )
                .unwrap();
            let restored =
                OverlayFs::open_existing(state.config.clone(), Arc::new(InodeAllocator::new()))
                    .unwrap();
            restored.init(FsOptions::empty()).unwrap();
            restored
                .restore_state(&super::super::snapshot::FsSnapshot::Overlay(state))
                .unwrap();
            assert_eq!(
                pvisor_overlay_core::load_preimages(&branch.join("journal")).unwrap(),
                observations
            );
            branches.push((branch, restored));
        }
        branches[0].1.core.copy_up(Path::new("file")).unwrap();
        std::fs::write(branches[0].0.join("upper/file"), b"branch-a").unwrap();
        assert_eq!(std::fs::read(baseline.join("file")).unwrap(), b"original");
        assert!(!branches[1].0.join("upper/file").exists());
        branches[1].1.core.copy_up(Path::new("file")).unwrap();
        assert_eq!(
            std::fs::read(branches[1].0.join("upper/file")).unwrap(),
            b"original"
        );
        assert_eq!(
            pvisor_overlay_core::load_preimages(&branches[1].0.join("journal")).unwrap(),
            observations
        );
    }

    #[test]
    fn protected_workspace_seed_preserves_baseline_and_rejects_distinct_targets() {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"original").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(mut state) = fs.capture_state().unwrap()
        else {
            panic!("overlay");
        };
        let baseline = state.config.lower_dirs[0].clone();
        state.config.apply_target = Some(baseline.clone());
        state.config.baseline_lower = Some(baseline.clone());
        state.prepare_protected_workspace_seed().unwrap();
        state
            .validate_shared_readonly_layers(&[PathBuf::from(&baseline)])
            .unwrap();
        assert!(state.config.apply_target.is_none());
        assert!(state.config.baseline_lower.is_none());
        assert_eq!(
            state.config.lower_dirs.as_slice(),
            std::slice::from_ref(&baseline)
        );
        state.config.apply_target =
            Some(temp.path().join("distinct").to_string_lossy().into_owned());
        let before = serde_json::to_value(&state).unwrap();
        assert!(state.prepare_protected_workspace_seed().is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
        state.config.apply_target = Some(baseline.clone());
        state.config.work_dir = Some(format!("{baseline}/work"));
        assert!(state.prepare_protected_workspace_seed().is_err());
        state.config.work_dir = None;
        let super::super::snapshot::FsSnapshot::Passthrough(lower) = &mut state.layers[1] else {
            panic!("passthrough");
        };
        lower.handles.push(super::super::snapshot::HandleSnapshot {
            handle: 42,
            inode: 1,
            flags: libc::O_RDWR,
            offset: 0,
            entries: vec![],
            directory_ready: false,
            #[cfg(target_os = "linux")]
            directory_entries: None,
        });
        let before = serde_json::to_value(&state).unwrap();
        assert!(state.prepare_protected_workspace_seed().is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }

    #[test]
    fn copied_snapshot_discards_receipts_from_the_original_generation() {
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let source = temp.path().join("source");
        let copied = temp.path().join("copied");
        std::fs::create_dir_all(source.join("lower")).unwrap();
        std::fs::write(source.join("lower/file"), b"content").unwrap();
        let mut fs = parent_cache_fixture(&source);
        let digest = |bytes: &[u8]| {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let content_digest = digest(b"content");
        let index = pvisor_overlay_core::encode_content_index([(
            Path::new("file"),
            content_digest.as_str(),
        )])
        .unwrap();
        let receipt = temp.path().join("content-index.bin");
        std::fs::write(&receipt, &index).unwrap();
        let index = crate::api::BaselineContentIndex {
            root: source.join("lower"),
            file: receipt,
            sha256: digest(&index),
        };
        fs.core = fs
            .core
            .with_immutable_content_index(&index.root, index.file.clone(), &index.sha256)
            .unwrap();
        fs.snapshot_config.baseline_content_index = Some(index);
        let super::super::snapshot::FsSnapshot::Overlay(mut snapshot) = fs.capture_state().unwrap()
        else {
            panic!("expected overlay");
        };
        pvisor::environment_snapshot::copy_owned_tree(&source, &copied).unwrap();
        snapshot.rebind_owned_copy(&source, &copied).unwrap();
        assert!(snapshot.config.baseline_content_index.is_none());
        let restored =
            OverlayFs::open_existing(snapshot.config.clone(), Arc::new(InodeAllocator::new()))
                .unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored
            .restore_state(&super::super::snapshot::FsSnapshot::Overlay(snapshot))
            .unwrap();
        assert_eq!(restored.core.metadata(Path::new("file")).unwrap().len(), 7);
    }

    #[test]
    fn subtree_index_keeps_component_siblings_and_inode_identities() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        let paths = ["a", "a/x", "a/x/y", "a-b", "a0", "ab/x", "z"];
        let inodes = paths.map(|path| fs.allocate_inode(PathBuf::from(path)));
        fs.remap_path(Path::new("a"), Path::new("renamed"));
        for (index, path) in paths.iter().enumerate() {
            let expected = if index < 3 {
                path.replacen('a', "renamed", 1)
            } else {
                path.to_string()
            };
            assert_eq!(fs.path(inodes[index]).unwrap(), PathBuf::from(expected));
        }
        fs.remove_path(Path::new("renamed/x"));
        assert!(fs.path(inodes[1]).is_err());
        assert!(fs.path(inodes[2]).is_err());
        for index in [0, 3, 4, 5, 6] {
            assert!(fs.path(inodes[index]).is_ok());
        }
        let nodes = fs.nodes.lock().unwrap();
        assert_eq!(nodes.by_path.len(), nodes.by_inode.len());
        assert_eq!(nodes.by_path.len(), nodes.ordered_paths.len());
        for path in &nodes.ordered_paths {
            assert!(nodes.by_path.contains_key(path));
        }
        for (path, inode) in &nodes.by_path {
            assert_eq!(nodes.by_inode.get(inode), Some(path));
        }
    }

    #[test]
    fn directory_cookie_survives_partial_reads_deletion_and_snapshot_restore() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(lower.join(name), name).unwrap();
        }
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let handle = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap().0.unwrap();
        assert_eq!(
            fs.nodes.lock().unwrap().by_inode.len(),
            1,
            "OPENDIR must not allocate every child inode"
        );
        let mut first = Vec::new();
        fs.readdir(ctx, fuse::ROOT_ID, handle, 4096, 0, |entry| {
            if !first.is_empty() {
                return Ok(0);
            }
            first.push((entry.name.to_vec(), entry.offset));
            Ok(1)
        })
        .unwrap();
        assert_eq!(first, vec![(b"a".to_vec(), 1)]);
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), 1);
        fs.unlink(ctx, fuse::ROOT_ID, c"b").unwrap();
        std::fs::write(lower.join("d"), b"new entry after OPENDIR").unwrap();
        let snapshot = fs.capture_state().unwrap();
        let restored =
            OverlayFs::open_existing(fs.snapshot_config.clone(), Arc::new(InodeAllocator::new()))
                .unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored.restore_state(&snapshot).unwrap();
        let mut remaining = Vec::new();
        restored
            .readdirplus(ctx, fuse::ROOT_ID, handle, 4096, 1, |entry, attr| {
                assert_eq!(attr.attr.st_size, 1);
                remaining.push((entry.name.to_vec(), entry.offset));
                Ok(1)
            })
            .unwrap();
        assert_eq!(remaining, vec![(b"c".to_vec(), 3)]);
        restored.releasedir(ctx, fuse::ROOT_ID, 0, handle).unwrap();
        assert_eq!(
            restored
                .readdir(ctx, fuse::ROOT_ID, handle, 4096, 0, |_| Ok(1))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EBADF)
        );
    }

    #[test]
    fn plain_directory_types_preserve_layer_priority_without_child_inode_allocation() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("a"), b"file").unwrap();
        std::os::unix::fs::symlink("a", lower.join("link")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        std::fs::create_dir(fs.core.upper().join("a")).unwrap();
        let ctx = root_context();
        let handle = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap().0.unwrap();
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), 1);
        // Plain READDIR retains the type snapshot. READDIRPLUS must still
        // resolve the changed object, rather than treating types as metadata.
        std::fs::remove_dir(fs.core.upper().join("a")).unwrap();
        let mut plain = Vec::new();
        fs.readdir(ctx, fuse::ROOT_ID, handle, 4096, 0, |entry| {
            assert_eq!(
                entry.ino,
                u32::MAX as u64,
                "plain READDIR must not register unknown children"
            );
            plain.push((entry.name.to_vec(), entry.type_));
            Ok(1)
        })
        .unwrap();
        assert_eq!(
            plain,
            vec![
                (b"a".to_vec(), libc::DT_DIR as u32),
                (b"link".to_vec(), libc::DT_LNK as u32)
            ]
        );
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), 1);
        assert_ne!(fs.lookup(ctx, fuse::ROOT_ID, c"a").unwrap().inode, 0);
        fs.readdir(ctx, fuse::ROOT_ID, handle, 4096, 0, |entry| {
            assert_eq!(
                entry.ino,
                u32::MAX as u64,
                "later LOOKUP must not change the saved directory reply"
            );
            Ok(1)
        })
        .unwrap();
        assert_eq!(fs.nodes.lock().unwrap().by_inode.len(), 2);
        let mut plus = Vec::new();
        fs.readdirplus(ctx, fuse::ROOT_ID, handle, 4096, 0, |entry, attr| {
            plus.push((
                entry.name.to_vec(),
                entry.type_,
                attr.attr.st_mode & libc::S_IFMT,
            ));
            Ok(1)
        })
        .unwrap();
        assert_eq!(
            plus,
            vec![
                (b"a".to_vec(), libc::DT_REG as u32, libc::S_IFREG),
                (b"link".to_vec(), libc::DT_LNK as u32, libc::S_IFLNK)
            ]
        );
        let mut snapshot = fs.capture_state().unwrap();
        let super::super::snapshot::FsSnapshot::Overlay(state) = &mut snapshot else {
            panic!("overlay snapshot");
        };
        let (_, Handle::DirectoryNames { types, .. }) = state
            .handles
            .iter_mut()
            .find(|(id, _)| *id == handle)
            .unwrap()
        else {
            panic!("lazy directory handle");
        };
        *types = Arc::new(vec![libc::DT_REG as u32]);
        assert!(
            fs.restore_state(&snapshot).is_err(),
            "reject misaligned type snapshots"
        );
    }

    #[test]
    fn creation_replies_reuse_native_attributes_and_keep_overlay_identities() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        let profile = pvisor_overlay_core::profile::Profile::enabled("creation-reuse");
        fs.core = fs.core.with_profile(profile.clone());
        let ctx = root_context();
        let entries = [
            (
                c"link",
                fs.symlink(
                    ctx,
                    c"target",
                    fuse::ROOT_ID,
                    c"link",
                    Extensions::default(),
                )
                .unwrap(),
            ),
            (
                c"fifo",
                fs.mknod(
                    ctx,
                    fuse::ROOT_ID,
                    c"fifo",
                    backend::FileType::NamedPipe.mode() | 0o644,
                    0,
                    0,
                    Extensions::default(),
                )
                .unwrap(),
            ),
            (
                c"dir",
                fs.mkdir(ctx, fuse::ROOT_ID, c"dir", 0o755, 0, Extensions::default())
                    .unwrap(),
            ),
        ];
        assert!(
            !profile
                .report()
                .unwrap()
                .measurements
                .contains_key("resolve"),
            "fresh creation replies must not rewalk the merged namespace"
        );
        for (name, created) in entries {
            assert_ne!(created.inode, 0);
            assert_eq!(created.attr.st_ino, created.inode);
            let looked_up = fs.lookup(ctx, fuse::ROOT_ID, name).unwrap();
            assert_eq!(created.inode, looked_up.inode);
            assert_eq!(
                (
                    created.attr.st_mode,
                    created.attr.st_size,
                    created.attr.st_uid,
                    created.attr.st_gid
                ),
                (
                    looked_up.attr.st_mode,
                    looked_up.attr.st_size,
                    looked_up.attr.st_uid,
                    looked_up.attr.st_gid
                )
            );
        }
        assert_eq!(
            std::fs::read_link(temp.path().join("upper/link")).unwrap(),
            Path::new("target")
        );
    }

    #[test]
    fn readdirplus_preserves_fresh_attributes_offsets_and_alias_denials() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("a"), b"old").unwrap();
        std::fs::write(lower.join("b"), b"data").unwrap();
        std::fs::write(lower.join("private/secret"), b"secret").unwrap();
        let fs = parent_cache_fixture(temp.path());
        fs.init(FsOptions::DO_READDIRPLUS | FsOptions::READDIRPLUS_AUTO)
            .unwrap();
        let ctx = root_context();
        let handle = fs.opendir(ctx, fuse::ROOT_ID, 0).unwrap().0.unwrap();
        std::fs::write(lower.join("a"), b"changed").unwrap();
        let mut accepted = Vec::new();
        fs.readdirplus(ctx, fuse::ROOT_ID, handle, 4096, 0, |dir, entry| {
            if !accepted.is_empty() {
                return Ok(0);
            }
            assert_eq!(dir.ino, entry.inode);
            accepted.push((dir.name.to_vec(), dir.offset, entry.attr.st_size));
            Ok(1)
        })
        .unwrap();
        assert_eq!(accepted, vec![(b"a".to_vec(), 1, 7)]);
        let mut remaining = Vec::new();
        fs.readdirplus(ctx, fuse::ROOT_ID, handle, 4096, 1, |dir, entry| {
            remaining.push((dir.name.to_vec(), dir.offset, entry.attr.st_size));
            Ok(1)
        })
        .unwrap();
        assert_eq!(remaining, vec![(b"b".to_vec(), 2, 4)]);
        std::fs::remove_file(lower.join("b")).unwrap();
        std::fs::hard_link(lower.join("private/secret"), lower.join("b")).unwrap();
        let error = fs
            .readdirplus(ctx, fuse::ROOT_ID, handle, 4096, 1, |_, _| {
                panic!("denied alias must not return attributes")
            })
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        fs.releasedir(ctx, fuse::ROOT_ID, 0, handle).unwrap();
        fs.destroy();
    }

    #[test]
    fn observed_backing_follows_live_parent_replacement_and_rejects_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("allowed")).unwrap();
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("private/secret"), b"secret").unwrap();
        std::os::unix::fs::symlink("old", lower.join("allowed/link")).unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let parent = fs.lookup(ctx, fuse::ROOT_ID, c"allowed").unwrap();
        let link = fs.lookup(ctx, parent.inode, c"link").unwrap();
        assert_eq!(fs.readlink(ctx, link.inode).unwrap(), b"old");
        std::fs::rename(lower.join("allowed"), lower.join("old-allowed")).unwrap();
        std::fs::create_dir(lower.join("allowed")).unwrap();
        std::os::unix::fs::symlink("replacement", lower.join("allowed/link")).unwrap();
        assert_eq!(fs.readlink(ctx, link.inode).unwrap(), b"replacement");
        std::fs::remove_file(lower.join("allowed/link")).unwrap();
        std::fs::hard_link(lower.join("private/secret"), lower.join("allowed/link")).unwrap();
        assert_eq!(
            fs.getxattr(ctx, link.inode, c"user.test", 0)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        assert_eq!(
            fs.listxattr(ctx, link.inode, 0)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        fs.destroy();
    }

    #[test]
    fn deepest_cached_parent_uses_fresh_ancestors_and_file_attributes() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("allowed/a/b")).unwrap();
        std::fs::write(lower.join("allowed/a/b/file"), b"old").unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        fs.profile = pvisor_overlay_core::profile::Profile::enabled("deep-cache-test");
        let ctx = root_context();
        let path = Path::new("allowed/a/b/file");
        let inode = fs.allocate_inode(path.to_path_buf());
        assert_eq!(fs.entry(ctx, path, inode).unwrap().attr.st_size, 3);
        std::fs::write(lower.join(path), b"fresh attributes").unwrap();
        assert_eq!(fs.entry(ctx, path, inode).unwrap().attr.st_size, 16);
        let report = fs.profile.report().unwrap();
        assert_eq!(report.measurements["directory_cache_deep_hits"].units, 1);
        // Replace ancestors while retaining the deepest directory's identity.
        // The cached inode remains useful only after a fresh complete Core walk.
        std::fs::rename(lower.join("allowed"), lower.join("old-allowed")).unwrap();
        std::fs::create_dir_all(lower.join("allowed/a")).unwrap();
        std::fs::rename(lower.join("old-allowed/a/b"), lower.join("allowed/a/b")).unwrap();
        assert_eq!(fs.entry(ctx, path, inode).unwrap().attr.st_size, 16);
        std::fs::rename(lower.join("allowed/a"), lower.join("moved-a")).unwrap();
        std::os::unix::fs::symlink(lower.join("moved-a"), lower.join("allowed/a")).unwrap();
        assert!(fs.entry(ctx, path, inode).is_err());
        assert_eq!(
            fs.profile.report().unwrap().measurements["directory_cache_deep_hits"].units,
            2
        );
        fs.destroy();
    }

    #[test]
    fn cached_parents_follow_replacement_and_do_not_authorize_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("allowed")).unwrap();
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("allowed/file"), b"old").unwrap();
        std::fs::write(lower.join("private/secret"), b"secret").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let parent = fs.lookup(ctx, fuse::ROOT_ID, c"allowed").unwrap();
        assert_eq!(
            fs.lookup(ctx, parent.inode, c"file").unwrap().attr.st_size,
            3
        );
        assert_eq!(fs.directory_cache.lock().unwrap().entries.len(), 1);
        std::fs::rename(lower.join("allowed"), lower.join("old-allowed")).unwrap();
        std::fs::create_dir(lower.join("allowed")).unwrap();
        std::fs::write(lower.join("allowed/file"), b"replacement").unwrap();
        let file = fs.lookup(ctx, parent.inode, c"file").unwrap();
        assert_eq!(file.attr.st_size, 11);
        std::fs::write(lower.join("allowed/file"), b"live attributes").unwrap();
        assert_eq!(fs.getattr(ctx, file.inode, None).unwrap().0.st_size, 15);
        std::fs::remove_file(lower.join("allowed/file")).unwrap();
        std::fs::hard_link(lower.join("private/secret"), lower.join("allowed/file")).unwrap();
        assert_eq!(
            fs.lookup(ctx, parent.inode, c"file")
                .err()
                .expect("excluded hard-link alias must be denied")
                .raw_os_error(),
            Some(libc::EACCES)
        );
        std::fs::rename(lower.join("allowed"), lower.join("replaced-allowed")).unwrap();
        std::os::unix::fs::symlink(lower.join("private"), lower.join("allowed")).unwrap();
        assert!(fs.lookup(ctx, parent.inode, c"secret").is_err());
    }

    #[test]
    fn larger_directory_capacity_retains_a_reused_working_set_without_caching_attributes() {
        // The same 288-parent demand exceeds the default but fits the candidate.
        // Check actual native-lookup reuse and fresh attributes, rather than just
        // asserting the configured field or the cache container's length.
        for capacity in [256, 1024] {
            let temp = tempfile::tempdir().unwrap();
            let lower = temp.path().join("lower");
            let working_set = 288;
            for index in 0..working_set {
                let directory = lower.join(format!("d{index}"));
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(directory.join("file"), b"data").unwrap();
            }
            let mut fs = parent_cache_fixture(temp.path());
            fs.profile = pvisor_overlay_core::profile::Profile::enabled("directory-capacity");
            fs.configure_directory_cache_capacity(capacity).unwrap();
            let ctx = root_context();
            let visit = |fs: &OverlayFs| {
                for index in 0..working_set {
                    let path = PathBuf::from(format!("d{index}/file"));
                    let inode = fs.allocate_inode(path.clone());
                    assert_eq!(fs.entry(ctx, &path, inode).unwrap().attr.st_size, 4);
                }
            };
            visit(&fs);
            let before = fs.profile.report().unwrap();
            visit(&fs);
            let after = fs.profile.report().unwrap();
            let units = |report: &pvisor_overlay_core::profile::ProfileReport, label: &str| {
                report
                    .measurements
                    .get(label)
                    .map_or(0, |value| value.units)
            };
            let repeated_misses =
                units(&after, "directory_cache_misses") - units(&before, "directory_cache_misses");
            let repeated_evictions = units(&after, "directory_cache_evictions")
                - units(&before, "directory_cache_evictions");
            if capacity == 256 {
                assert!(repeated_misses > 0);
                assert!(repeated_evictions > 0);
            } else {
                assert_eq!(repeated_misses, 0);
                assert_eq!(repeated_evictions, 0);
            }
            assert_eq!(units(&after, "directory_cache_capacity"), capacity as u64);
            std::fs::write(lower.join("d287/file"), b"updated contents").unwrap();
            let path = Path::new("d287/file");
            let inode = fs.allocate_inode(path.to_path_buf());
            assert_eq!(fs.entry(ctx, path, inode).unwrap().attr.st_size, 16);
        }
    }

    #[test]
    fn directory_capacity_configuration_is_once_per_owner_and_not_snapshot_state() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("lower")).unwrap();
        let mut fs = parent_cache_fixture(temp.path());
        assert_eq!(
            fs.directory_cache_capacity,
            DEFAULT_DIRECTORY_CACHE_CAPACITY
        );
        for invalid in [0, MAX_DIRECTORY_CACHE_CAPACITY + 1] {
            assert_eq!(
                fs.configure_directory_cache_capacity(invalid)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        fs.configure_directory_cache_capacity(1024).unwrap();
        assert_eq!(
            fs.configure_directory_cache_capacity(256)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let snapshot = fs.capture_state().unwrap();
        let mut restored =
            OverlayFs::open_existing(fs.snapshot_config.clone(), Arc::new(InodeAllocator::new()))
                .unwrap();
        assert_eq!(
            restored.directory_cache_capacity,
            DEFAULT_DIRECTORY_CACHE_CAPACITY
        );
        restored.configure_directory_cache_capacity(1).unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored.restore_state(&snapshot).unwrap();
        assert_eq!(restored.directory_cache_capacity, 1);
    }

    #[test]
    fn cached_parents_are_bounded_and_released_before_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        for i in 0..DEFAULT_DIRECTORY_CACHE_CAPACITY + 4 {
            let name = format!("d{i}");
            std::fs::create_dir(lower.join(&name)).unwrap();
            std::fs::write(lower.join(&name).join("file"), b"data").unwrap();
            let parent = fs
                .lookup(ctx, fuse::ROOT_ID, &CString::new(name).unwrap())
                .unwrap();
            fs.lookup(ctx, parent.inode, c"file").unwrap();
            assert!(
                fs.directory_cache.lock().unwrap().entries.len() <= fs.directory_cache_capacity
            );
        }
        let snapshot = fs.capture_state().unwrap();
        assert!(fs.directory_cache.lock().unwrap().entries.is_empty());
        let restored =
            OverlayFs::open_existing(fs.snapshot_config.clone(), Arc::new(InodeAllocator::new()))
                .unwrap();
        restored.init(FsOptions::empty()).unwrap();
        restored.restore_state(&snapshot).unwrap();
        let parent = restored.lookup(ctx, fuse::ROOT_ID, c"d0").unwrap();
        assert_eq!(
            restored
                .lookup(ctx, parent.inode, c"file")
                .unwrap()
                .attr
                .st_size,
            4
        );
    }

    #[test]
    fn failed_file_opens_do_not_retain_native_lookup_references() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("lower/dir")).unwrap();
        std::fs::write(temp.path().join("lower/dir/file"), b"data").unwrap();
        let fs = parent_cache_fixture(temp.path());
        let ctx = root_context();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap();
        for _ in 0..16 {
            assert!(fs
                .open(ctx, entry.inode, false, libc::O_WRONLY as u32)
                .is_err());
        }
        assert!(fs.handles.lock().unwrap().is_empty());
        let super::super::snapshot::FsSnapshot::Overlay(snapshot) = fs.capture_state().unwrap()
        else {
            panic!("expected an overlay snapshot");
        };
        for layer in &snapshot.layers {
            let super::super::snapshot::FsSnapshot::Passthrough(native) = layer else {
                panic!("expected a native layer");
            };
            assert!(native.handles.is_empty());
            assert!(native
                .inodes
                .iter()
                .all(|inode| inode.inode == fuse::ROOT_ID));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_lazy_snapshot_requires_owner_without_expanding_lower() {
        use pvisor_overlay_core::backend::{
            BackendAttachment, FileAttr, FileType, ReadOnlyBackend,
        };
        struct Lazy {
            root: PathBuf,
            binding: Mutex<Option<String>>,
            expanded: AtomicU64,
        }
        impl ReadOnlyBackend for Lazy {
            fn prepare_metadata(&self, _: &Path) -> io::Result<()> {
                Ok(())
            }
            fn prepare_directory(&self, _: &Path) -> io::Result<()> {
                Ok(())
            }
            fn attributes(&self, path: &Path) -> io::Result<FileAttr> {
                let m = std::fs::symlink_metadata(self.root.join(path))?;
                Ok(FileAttr {
                    ino: m.ino(),
                    size: m.len(),
                    blocks: m.blocks(),
                    atime: m.accessed()?,
                    mtime: m.modified()?,
                    ctime: std::time::UNIX_EPOCH,
                    crtime: std::time::UNIX_EPOCH,
                    kind: if m.is_dir() {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    },
                    perm: (m.mode() & 0o7777) as u16,
                    uid: m.uid(),
                    gid: m.gid(),
                    nlink: m.nlink() as u32,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                })
            }
            fn read_at(&self, _: &Path, _: u64, _: u32) -> io::Result<Vec<u8>> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn materialize_file(&self, _: &Path) -> io::Result<()> {
                Ok(())
            }
            fn materialize_tree(&self, _: &Path) -> io::Result<()> {
                self.expanded.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            fn snapshot_binding(&self) -> io::Result<Option<String>> {
                let binding = self.binding.lock().unwrap().clone();
                if binding.as_deref() == Some("invalid") {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(binding)
            }
        }
        for (immutable, retained) in [(true, true), (true, false), (false, true)] {
            let temp = tempfile::tempdir_in("/dev/shm").unwrap();
            let lower = temp.path().join("lower");
            std::fs::create_dir(&lower).unwrap();
            std::fs::write(lower.join("referenced"), b"image bytes").unwrap();
            let mut config = parent_cache_fixture(temp.path()).snapshot_config.clone();
            config.lower_mutability = vec![if immutable {
                pvisor_overlay_core::LayerMutability::Immutable
            } else {
                pvisor_overlay_core::LayerMutability::Mutable
            }];
            // This fixture models the OCI root, which permits image hardlinks.
            // Protected-workspace denial policy is covered by separate tests.
            config.access_policy = Default::default();
            config.excluded_paths.clear();
            let fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            fs.init(FsOptions::empty()).unwrap();
            let inode = fs
                .lookup(root_context(), fuse::ROOT_ID, c"referenced")
                .unwrap()
                .inode;
            let _handle = fs
                .open(root_context(), inode, false, libc::O_RDONLY as u32)
                .unwrap()
                .0
                .unwrap();
            std::fs::write(temp.path().join("upper/private"), b"private change").unwrap();
            let backend = Arc::new(Lazy {
                root: lower.clone(),
                binding: Mutex::new(retained.then(|| "owner-v1".into())),
                expanded: AtomicU64::new(0),
            });
            let attachment =
                BackendAttachment::new_stable_namespace(&lower, backend.clone()).unwrap();
            let snapshot = fs.capture_state().unwrap();
            assert_eq!(
                backend.expanded.load(Ordering::Relaxed),
                u64::from(!(immutable && retained))
            );
            // Serialization must preserve the dependency; restore is never allowed
            // to treat absent-backend placeholders as native file contents.
            let wire = serde_json::to_vec(&snapshot).unwrap();
            let snapshot: super::super::snapshot::FsSnapshot =
                serde_json::from_slice(&wire).unwrap();
            fs.restore_state(&snapshot).unwrap();
            assert_eq!(
                std::fs::read(temp.path().join("upper/private")).unwrap(),
                b"private change"
            );
            if immutable && retained {
                // A new lazy lookup in another branch changes native directory
                // metadata but not the authenticated logical namespace.
                std::fs::create_dir(lower.join("later-projected-directory")).unwrap();
                std::fs::hard_link(lower.join("referenced"), lower.join("later-alias")).unwrap();
                fs.restore_state(&snapshot).unwrap();
                snapshot.verify_frozen_backing().unwrap();
                *backend.binding.lock().unwrap() = Some("invalid".into());
                assert!(fs.capture_state().is_err());
                assert_eq!(backend.expanded.load(Ordering::Relaxed), 0);
                *backend.binding.lock().unwrap() = Some("different-owner".into());
                assert!(fs.restore_state(&snapshot).is_err());
                *backend.binding.lock().unwrap() = Some("owner-v1".into());
                let super::super::snapshot::FsSnapshot::Overlay(saved) = &snapshot else {
                    panic!("overlay")
                };
                let mut changed = saved.clone();
                assert!(changed
                    .rebind_roots(|p| Ok(p.to_owned()), &[], false, &[])
                    .is_err());
                let mut changed = saved.clone();
                changed
                    .rebind_roots(|p| Ok(p.to_owned()), &[], true, std::slice::from_ref(&lower))
                    .unwrap();
                let mut changed = saved.clone();
                assert!(changed
                    .rebind_roots(
                        |p| Ok(if Path::new(p) == lower {
                            format!("{p}-copy")
                        } else {
                            p.to_owned()
                        }),
                        &[],
                        false,
                        std::slice::from_ref(&lower)
                    )
                    .is_err());
                std::fs::write(lower.join("referenced"), b"bad content").unwrap();
                assert!(fs.restore_state(&snapshot).is_err());
                assert!(snapshot.verify_frozen_backing().is_err());
                drop(attachment);
                assert!(fs.restore_state(&snapshot).is_err());
            }
        }
    }

    #[test]
    fn overlay_snapshot_preserves_the_unboxed_json_contract() {
        let state = OverlaySnapshot {
            fork_path_index: vec![],
            lazy_lower_bindings: vec![],
            config: Config {
                lower_mutability: Vec::new(),
                lower_dirs: vec!["/lower".into()],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: "/upper".into(),
                work_dir: None,
                preimage_dir: None,
                excluded_paths: vec![],
                access_policy: Default::default(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            },
            hard_links: vec![],
            hard_link_origins: vec![],
            layers: vec![],
            nodes: vec![(1, b"/".to_vec())],
            node_aliases: vec![],
            lookup_refs: None,
            legacy_lookup_refs: vec![],
            handles: vec![(
                1,
                Handle::File(Arc::new(FileHandle {
                    overlay_inode: 1,
                    layer: Layer(0),
                    inode: 1,
                    handle: 7,
                    relative_path: b"file".to_vec(),
                })),
            )],
            next_handle: 2,
        };
        let legacy = serde_json::to_value(&state.config).unwrap();
        assert!(legacy.get("lower_mutability").is_none());
        let decoded: Config = serde_json::from_value(legacy).unwrap();
        assert!(decoded.lower_mutability.is_empty());
        let mut declared = decoded;
        declared.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        let roundtrip: Config =
            serde_json::from_value(serde_json::to_value(&declared).unwrap()).unwrap();
        assert_eq!(roundtrip.lower_mutability, declared.lower_mutability);
        // Shared in-memory ownership adds no fields or wrapper to old handles.
        let legacy_handle = serde_json::json!({
            "kind": "File",
            "state": { "overlay_inode": 1, "layer": 0, "inode": 1,
                       "handle": 7, "relative_path": [102, 105, 108, 101] }
        });
        assert_eq!(
            serde_json::to_value(&state.handles[0].1).unwrap(),
            legacy_handle
        );
        let decoded_handle: Handle = serde_json::from_value(legacy_handle.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded_handle).unwrap(), legacy_handle);
        // Box must add no wrapper to the tagged enum's persisted state format,
        // including when nested in layers.
        let old_wire = serde_json::json!({
            "kind": "Overlay",
            "state": serde_json::to_value(&state).unwrap(),
        });
        let snapshot = super::super::snapshot::FsSnapshot::Overlay(Box::new(state));
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), old_wire);
        let restored: super::super::snapshot::FsSnapshot =
            serde_json::from_value(old_wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), old_wire);
    }

    #[test]
    fn access_policy_reaches_virtiofs_lookup_and_open() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("private.key"), b"dummy-private").unwrap();
        std::fs::write(lower.join(".env"), b"warn-only").unwrap();
        std::os::unix::fs::symlink("private.key", lower.join("alias")).unwrap();
        let fs = OverlayFs::new(
            Config {
                lower_mutability: Vec::new(),
                lower_dirs: vec![lower.to_string_lossy().into_owned()],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: temp.path().join("upper").to_string_lossy().into_owned(),
                work_dir: None,
                preimage_dir: None,
                excluded_paths: vec![],
                access_policy: pvisor_overlay_core::FileAccessPolicy::new(
                    vec!["private.key".into()],
                    vec![".env".into()],
                )
                .unwrap(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            },
            Arc::new(InodeAllocator::new()),
        )
        .unwrap();
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        assert!(fs
            .lookup(ctx, fuse::ROOT_ID, &CString::new("private.key").unwrap())
            .is_err());
        let alias = fs
            .lookup(ctx, fuse::ROOT_ID, &CString::new("alias").unwrap())
            .unwrap();
        assert!(fs
            .open(ctx, alias.inode, false, libc::O_RDONLY as u32)
            .is_err());
        let env = fs
            .lookup(ctx, fuse::ROOT_ID, &CString::new(".env").unwrap())
            .unwrap();
        assert!(fs
            .open(ctx, env.inode, false, libc::O_RDONLY as u32)
            .is_ok());
    }

    fn exclusive_upper_config(root: &Path) -> Config {
        let fixture = parent_cache_fixture(root);
        let mut config = fixture.snapshot_config.clone();
        config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        config.excluded_paths.clear();
        config.access_policy = Default::default();
        config
    }

    fn exclusive_upper_owner(config: Config, preference: Option<bool>) -> OverlayFs {
        let mut fs = OverlayFs::build_with_writeback(
            config,
            Arc::new(InodeAllocator::new()),
            false,
            Some("0"),
        )
        .unwrap();
        fs.core = fs
            .core
            .with_profile(pvisor_overlay_core::profile::Profile::enabled(
                "upper-epoch",
            ));
        if let Some(requested) = preference {
            fs.configure_exclusive_upper_absence_cache(requested)
                .unwrap();
        }
        fs.init(FsOptions::empty()).unwrap();
        fs
    }

    fn upper_absence_units(fs: &OverlayFs, label: &str) -> u64 {
        fs.core
            .profile_report()
            .unwrap()
            .measurements
            .get(label)
            .map_or(0, |measurement| measurement.units)
    }

    #[test]
    fn exclusive_upper_absence_is_independent_of_lower_mutability_and_guest_features() {
        use pvisor_overlay_core::LayerMutability::{Immutable, Mutable};
        for (mutability, semantics, preference, expected) in [
            (
                vec![Immutable],
                passthrough::PermissionSemantics::LinuxComplete,
                None,
                false,
            ),
            (
                vec![Immutable],
                passthrough::PermissionSemantics::LinuxComplete,
                Some(false),
                false,
            ),
            (
                vec![],
                passthrough::PermissionSemantics::LinuxComplete,
                Some(true),
                true,
            ),
            (
                vec![Mutable],
                passthrough::PermissionSemantics::LinuxComplete,
                Some(true),
                true,
            ),
            (
                vec![Mutable, Immutable],
                passthrough::PermissionSemantics::LinuxComplete,
                Some(true),
                true,
            ),
            (
                vec![Immutable],
                passthrough::PermissionSemantics::LinuxSimplified,
                Some(true),
                false,
            ),
            (
                vec![Immutable],
                passthrough::PermissionSemantics::LinuxComplete,
                Some(true),
                true,
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join("lower")).unwrap();
            std::fs::write(temp.path().join("lower/file"), b"lower").unwrap();
            let mut config = exclusive_upper_config(temp.path());
            if mutability.len() == 2 {
                let other = temp.path().join("other");
                std::fs::create_dir(&other).unwrap();
                config
                    .lower_dirs
                    .insert(0, other.to_string_lossy().into_owned());
            }
            config.lower_mutability = mutability;
            config.semantics = semantics;
            let fs = exclusive_upper_owner(config, preference);
            assert_eq!(fs.core.exclusive_upper_absence_cache_enabled(), expected);
            let ctx = root_context();
            let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            assert_eq!(entry.attr.st_size, 5);
            assert_eq!(entry.entry_timeout, TTL);
            if semantics == passthrough::PermissionSemantics::LinuxComplete {
                assert_eq!(entry.attr_timeout, TTL);
            }
        }
    }

    #[test]
    fn exclusive_upper_write_epoch_bypasses_cache_and_clears_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("lower/directory")).unwrap();
        std::fs::write(temp.path().join("lower/directory/file"), b"lower").unwrap();
        let fs = exclusive_upper_owner(exclusive_upper_config(temp.path()), Some(true));
        let ctx = root_context();
        let directory = fs.lookup(ctx, fuse::ROOT_ID, c"directory").unwrap();
        for _ in 0..2 {
            assert_eq!(
                fs.lookup(ctx, directory.inode, c"file")
                    .unwrap()
                    .attr
                    .st_size,
                5
            );
        }
        let hits = upper_absence_units(&fs, "exclusive_upper_absence_cache_hits");
        assert!(hits > 0);
        assert!(
            upper_absence_units(&fs, "exclusive_upper_absence_cache_hits_unavailable_parent") > 0
        );
        let failed = (|| -> io::Result<()> {
            let _operation = fs.write_operation()?;
            for _ in 0..2 {
                assert_eq!(fs.core.metadata(Path::new("directory/file"))?.len(), 5);
            }
            assert_eq!(
                upper_absence_units(&fs, "exclusive_upper_absence_cache_hits"),
                hits
            );
            // Model a native upper publication followed by an operation error.
            // Its earlier missing result must not survive either side of Drop.
            std::fs::create_dir(temp.path().join("upper/directory"))?;
            std::fs::write(temp.path().join("upper/directory/file"), b"new upper")?;
            assert_eq!(fs.core.metadata(Path::new("directory/file"))?.len(), 9);
            Err(io::Error::from_raw_os_error(libc::EIO))
        })();
        assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
        let entry = fs.lookup(ctx, directory.inode, c"file").unwrap();
        assert_eq!(entry.attr.st_size, 9);
        assert_eq!(entry.attr_timeout, TTL);
        assert_eq!(entry.entry_timeout, TTL);
    }

    #[test]
    fn exclusive_upper_absence_keeps_policy_and_hardlink_denials() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("file"), b"allowed").unwrap();
        std::fs::write(lower.join("private/key"), b"secret").unwrap();
        std::fs::write(lower.join("linked"), b"shared").unwrap();
        std::fs::hard_link(lower.join("linked"), lower.join("alias")).unwrap();
        let mut config = exclusive_upper_config(temp.path());
        config.access_policy = pvisor_overlay_core::FileAccessPolicy::new(
            vec!["private".into(), "private/**".into()],
            vec![],
        )
        .unwrap();
        let fs = exclusive_upper_owner(config, Some(true));
        let ctx = root_context();
        for _ in 0..2 {
            let allowed = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            assert_eq!((allowed.attr.st_size, allowed.attr_timeout), (7, TTL));
            for name in [c"private", c"linked", c"alias"] {
                assert_eq!(
                    fs.lookup(ctx, fuse::ROOT_ID, name)
                        .err()
                        .expect("policy must deny this name")
                        .raw_os_error(),
                    Some(libc::EACCES)
                );
            }
            let denied = fs.allocate_inode(PathBuf::from("private/key"));
            assert!(fs.getattr(ctx, denied, None).is_err());
            assert!(fs.open(ctx, denied, false, libc::O_RDONLY as u32).is_err());
        }
        assert!(upper_absence_units(&fs, "exclusive_upper_absence_cache_hits") > 0);
    }

    #[test]
    fn exclusive_upper_absence_preserves_copyup_native_creation_and_alias_checks() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"lower").unwrap();
        let fs = exclusive_upper_owner(exclusive_upper_config(temp.path()), Some(true));
        let ctx = root_context();
        let file = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!(fs.getattr(ctx, file.inode, None).unwrap().0.st_size, 5);
        let old = fs
            .open(ctx, file.inode, false, libc::O_RDONLY as u32)
            .unwrap()
            .0
            .unwrap();
        let writable = fs
            .open(ctx, file.inode, false, libc::O_RDWR as u32)
            .unwrap()
            .0
            .unwrap();
        fs.write(
            ctx,
            file.inode,
            writable,
            WriteReader(io::Cursor::new(b"changed upper".to_vec())),
            13,
            0,
            None,
            false,
            false,
            libc::O_RDWR as u32,
        )
        .unwrap();
        assert_eq!(fs.getattr(ctx, file.inode, None).unwrap().0.st_size, 13);
        let mut output = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        fs.read(ctx, file.inode, old, &mut output, 64, 0, None, 0)
            .unwrap();
        assert_eq!(output.bytes, b"lower");
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"newdir").is_err());
        let directory = fs
            .mkdir(
                ctx,
                fuse::ROOT_ID,
                c"newdir",
                0o755,
                0,
                Extensions::default(),
            )
            .unwrap();
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"newdir").unwrap().inode,
            directory.inode
        );
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"newlink").is_err());
        let link = fs
            .symlink(
                ctx,
                c"file",
                fuse::ROOT_ID,
                c"newlink",
                Extensions::default(),
            )
            .unwrap();
        assert_eq!(fs.readlink(ctx, link.inode).unwrap(), b"file");
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"newlink").unwrap().inode,
            link.inode
        );
        assert!(fs
            .symlink(
                ctx,
                c"file",
                fuse::ROOT_ID,
                c"newlink",
                Extensions::default()
            )
            .is_err());
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"newlink").unwrap().inode,
            link.inode
        );
        let alias = fs.link(ctx, file.inode, fuse::ROOT_ID, c"alias").unwrap();
        assert_eq!(alias.attr.st_nlink, 2);
        assert_eq!(fs.getattr(ctx, file.inode, None).unwrap().0.st_nlink, 2);
        fs.rename(ctx, fuse::ROOT_ID, c"alias", fuse::ROOT_ID, c"renamed", 0)
            .unwrap();
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"alias").is_err());
        assert_eq!(
            fs.lookup(ctx, fuse::ROOT_ID, c"renamed")
                .unwrap()
                .attr
                .st_nlink,
            2
        );
        fs.unlink(ctx, fuse::ROOT_ID, c"renamed").unwrap();
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"renamed").is_err());
        assert_eq!(fs.getattr(ctx, file.inode, None).unwrap().0.st_nlink, 1);
        for handle in [old, writable] {
            fs.release(ctx, file.inode, 0, handle, false, false, None)
                .unwrap();
        }
        assert_eq!(std::fs::read(lower.join("file")).unwrap(), b"lower");
    }

    #[test]
    fn exclusive_upper_epoch_clears_at_capture_restore_and_teardown_without_persistence() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("lower")).unwrap();
        std::fs::write(temp.path().join("lower/file"), b"lower").unwrap();
        let config = exclusive_upper_config(temp.path());
        let fs = exclusive_upper_owner(config.clone(), Some(true));
        let ctx = root_context();
        let file = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        let hits = upper_absence_units(&fs, "exclusive_upper_absence_cache_hits");
        assert!(hits > 0);
        let saved = fs.capture_state().unwrap();
        let encoded = serde_json::to_vec(&saved).unwrap();
        assert!(!String::from_utf8_lossy(&encoded).contains("exclusive_upper_absence_cache"));
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!(
            upper_absence_units(&fs, "exclusive_upper_absence_cache_hits"),
            hits
        );
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert!(upper_absence_units(&fs, "exclusive_upper_absence_cache_hits") > hits);
        for enabled in [false, true] {
            let mut restored = OverlayFs::build_with_writeback(
                config.clone(),
                Arc::new(InodeAllocator::new()),
                true,
                Some("0"),
            )
            .unwrap();
            restored
                .configure_exclusive_upper_absence_cache(enabled)
                .unwrap();
            restored.restore_state(&saved).unwrap();
            assert_eq!(
                restored.core.exclusive_upper_absence_cache_enabled(),
                enabled
            );
            assert_eq!(
                restored.getattr(ctx, file.inode, None).unwrap().0.st_size,
                5
            );
            assert_eq!(restored.getattr(ctx, file.inode, None).unwrap().1, TTL);
        }
        let invalidations = upper_absence_units(&fs, "exclusive_upper_absence_cache_invalidations");
        fs.destroy();
        assert!(
            upper_absence_units(&fs, "exclusive_upper_absence_cache_invalidations") > invalidations
        );
        fs.init(FsOptions::empty()).unwrap();
        let hits = upper_absence_units(&fs, "exclusive_upper_absence_cache_hits");
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!(
            upper_absence_units(&fs, "exclusive_upper_absence_cache_hits"),
            hits
        );
    }

    #[test]
    fn immutable_data_cache_preserves_open_checks_and_invalidates_copy_up() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir_all(lower.join("private")).unwrap();
        std::fs::write(lower.join("file"), b"lower").unwrap();
        std::fs::write(lower.join("private/key"), b"secret").unwrap();
        let fixture = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(state) = fixture.capture_state().unwrap()
        else {
            panic!("overlay expected")
        };
        let mut config = state.config;
        config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        let mut fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        fs.configure_immutable_data_cache(true);
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert_eq!(entry.entry_timeout, TTL);
        assert_eq!(entry.attr_timeout, TTL);
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"private").is_err());
        let denied = fs.allocate_inode(PathBuf::from("private/key"));
        assert!(fs.open(ctx, denied, false, libc::O_RDONLY as u32).is_err());
        let (old, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(options.contains(OpenOptions::KEEP_CACHE));
        let old = old.unwrap();
        fs.configure_immutable_data_cache(false);
        let (uncached, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::KEEP_CACHE));
        fs.release(ctx, entry.inode, 0, uncached.unwrap(), false, false, None)
            .unwrap();
        fs.configure_immutable_data_cache(true);
        let (writable, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDWR as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::KEEP_CACHE));
        let writable = writable.unwrap();
        fs.write(
            ctx,
            entry.inode,
            writable,
            WriteReader(io::Cursor::new(b"upper".to_vec())),
            5,
            0,
            None,
            false,
            false,
            libc::O_RDWR as u32,
        )
        .unwrap();
        let (new, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::KEEP_CACHE));
        for (handle, expected) in [(old, b"lower"), (new.unwrap(), b"upper")] {
            let mut writer = ReadWriter {
                gate: None,
                bytes: Vec::new(),
            };
            fs.read(ctx, entry.inode, handle, &mut writer, 5, 0, None, 0)
                .unwrap();
            assert_eq!(&writer.bytes, expected);
            fs.release(ctx, entry.inode, 0, handle, false, false, None)
                .unwrap();
        }
        fs.release(ctx, entry.inode, 0, writable, false, false, None)
            .unwrap();
        assert_eq!(std::fs::read(lower.join("file")).unwrap(), b"lower");
        fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"file").is_err());
    }

    #[test]
    fn data_cache_requires_the_selected_physical_lower_to_be_immutable() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let mutable = temp.path().join("mutable");
        std::fs::create_dir(&lower).unwrap();
        std::fs::create_dir(&mutable).unwrap();
        std::fs::write(lower.join("stable"), b"stable").unwrap();
        std::fs::write(mutable.join("live"), b"before").unwrap();
        let fixture = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(state) = fixture.capture_state().unwrap()
        else {
            panic!("overlay expected")
        };
        let mut config = state.config;
        config
            .lower_dirs
            .insert(0, mutable.to_string_lossy().into_owned());
        config.lower_mutability = vec![
            pvisor_overlay_core::LayerMutability::Mutable,
            pvisor_overlay_core::LayerMutability::Immutable,
        ];
        let mut fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        fs.configure_immutable_data_cache(true);
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        for (name, cached) in [(c"live", false), (c"stable", true)] {
            let entry = fs.lookup(ctx, fuse::ROOT_ID, name).unwrap();
            let (handle, options) = fs
                .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
                .unwrap();
            assert_eq!(options.contains(OpenOptions::KEEP_CACHE), cached);
            fs.release(ctx, entry.inode, 0, handle.unwrap(), false, false, None)
                .unwrap();
        }
        std::fs::write(mutable.join("live"), b"after!").unwrap();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"live").unwrap();
        let (handle, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(!options.contains(OpenOptions::KEEP_CACHE));
        let mut writer = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        fs.read(
            ctx,
            entry.inode,
            handle.unwrap(),
            &mut writer,
            6,
            0,
            None,
            0,
        )
        .unwrap();
        assert_eq!(writer.bytes, b"after!");
        fs.release(ctx, entry.inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
    }

    #[test]
    fn immutable_data_cache_restores_backing_without_persisting_a_new_cache_object() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"stable").unwrap();
        let fixture = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(state) = fixture.capture_state().unwrap()
        else {
            panic!("overlay expected")
        };
        let mut config = state.config;
        config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        let mut fs = OverlayFs::new(config.clone(), Arc::new(InodeAllocator::new())).unwrap();
        fs.configure_immutable_data_cache(true);
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        let (handle, options) = fs
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(options.contains(OpenOptions::KEEP_CACHE));
        let saved = fs.capture_state().unwrap();
        let encoded = serde_json::to_vec(&saved).unwrap();
        assert!(!String::from_utf8_lossy(&encoded).contains("immutable_data_cache"));
        let saved = serde_json::from_slice(&encoded).unwrap();
        let mut restored =
            OverlayFs::open_existing(config, Arc::new(InodeAllocator::new())).unwrap();
        restored.configure_immutable_data_cache(true);
        restored.restore_state(&saved).unwrap();
        let mut writer = ReadWriter {
            gate: None,
            bytes: Vec::new(),
        };
        restored
            .read(
                ctx,
                entry.inode,
                handle.unwrap(),
                &mut writer,
                6,
                0,
                None,
                0,
            )
            .unwrap();
        assert_eq!(writer.bytes, b"stable");
        restored
            .release(ctx, entry.inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
        let (handle, options) = restored
            .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
            .unwrap();
        assert!(options.contains(OpenOptions::KEEP_CACHE));
        restored
            .release(ctx, entry.inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
    }

    #[test]
    fn explicit_immutable_lower_reaches_core_without_caching_merged_whiteouts() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        std::fs::write(lower.join("file"), b"stable").unwrap();
        let fixture = parent_cache_fixture(temp.path());
        let super::super::snapshot::FsSnapshot::Overlay(state) = fixture.capture_state().unwrap()
        else {
            panic!("overlay expected")
        };
        let mut config = state.config;
        config.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        let mut fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
        let profile = pvisor_overlay_core::profile::Profile::enabled("immutable-adapter");
        fs.core = fs.core.with_profile(profile.clone());
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert!(profile.report().unwrap().measurements["immutable_lower_cache_hits"].units > 0);
        fs.unlink(ctx, fuse::ROOT_ID, c"file").unwrap();
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"file").is_err());
        assert_eq!(std::fs::read(lower.join("file")).unwrap(), b"stable");
        assert!(temp.path().join("upper/.wh.file").is_file());
    }

    #[test]
    fn mutations_land_in_upper_and_lower_stays_immutable() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let upper = temp.path().join("upper");
        let work = temp.path().join("work");
        std::fs::create_dir_all(&lower).unwrap();
        std::fs::write(lower.join("original"), b"lower").unwrap();
        let fs = OverlayFs::new(
            Config {
                lower_mutability: Vec::new(),
                lower_dirs: vec![lower.to_string_lossy().into_owned()],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: upper.to_string_lossy().into_owned(),
                work_dir: Some(work.to_string_lossy().into_owned()),
                preimage_dir: None,
                excluded_paths: Vec::new(),
                access_policy: Default::default(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            },
            Arc::new(InodeAllocator::new()),
        )
        .unwrap();
        fs.init(FsOptions::empty()).unwrap();
        let ctx = root_context();
        // Linux ENOTEMPTY is 39; macOS 66 would become EREMOTE in the guest,
        // preventing dpkg from falling back to recursive directory cleanup.
        std::fs::create_dir(lower.join("directory")).unwrap();
        std::fs::write(lower.join("directory/file"), b"data").unwrap();
        for copy_up in [false, true] {
            if copy_up {
                fs.core.copy_up(Path::new("directory")).unwrap();
            }
            assert_eq!(
                fs.rmdir(ctx, fuse::ROOT_ID, c"directory")
                    .unwrap_err()
                    .raw_os_error(),
                Some(39),
            );
        }
        let directory = fs.lookup(ctx, fuse::ROOT_ID, c"directory").unwrap();
        fs.unlink(ctx, directory.inode, c"file").unwrap();
        fs.rmdir(ctx, fuse::ROOT_ID, c"directory").unwrap();
        assert!(fs.lookup(ctx, fuse::ROOT_ID, c"directory").is_err());

        let original = CString::new("original").unwrap();
        fs.lookup(ctx, fuse::ROOT_ID, &original).unwrap();
        fs.unlink(ctx, fuse::ROOT_ID, &original).unwrap();
        assert_eq!(std::fs::read(lower.join("original")).unwrap(), b"lower");
        assert!(upper.join(".wh.original").is_file());

        // mode_t is u16 on macOS and u32 on Linux.
        #[allow(clippy::unnecessary_cast)]
        let regular_file_mode = libc::S_IFREG as u32;
        let created = CString::new("created").unwrap();
        let (entry, handle, _) = fs
            .create(
                ctx,
                fuse::ROOT_ID,
                &created,
                regular_file_mode | 0o640,
                false,
                libc::O_RDWR as u32,
                0,
                Extensions::default(),
            )
            .unwrap();
        fs.release(
            ctx,
            entry.inode,
            libc::O_RDWR as u32,
            handle.unwrap(),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(upper.join("created").is_file());
        assert!(!lower.join("created").exists());
    }

    #[test]
    fn getattr_keeps_open_file_identity_after_unlink_or_replacement() {
        for rename in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let lower = temp.path().join("lower");
            let upper = temp.path().join("upper");
            std::fs::create_dir(&lower).unwrap();
            let fs = OverlayFs::new(
                Config {
                    lower_mutability: Vec::new(),
                    lower_dirs: vec![lower.to_string_lossy().into_owned()],
                    apply_target: None,
                    baseline_lower: None,
                    baseline_content_index: None,
                    upper_dir: upper.to_string_lossy().into_owned(),
                    work_dir: None,
                    preimage_dir: None,
                    excluded_paths: vec![],
                    access_policy: Default::default(),
                    semantics: passthrough::PermissionSemantics::LinuxComplete,
                },
                Arc::new(InodeAllocator::new()),
            )
            .unwrap();
            fs.init(FsOptions::empty()).unwrap();
            let ctx = root_context();
            // mode_t is u16 on macOS and u32 on Linux.
            #[allow(clippy::unnecessary_cast)]
            let regular_file_mode = libc::S_IFREG as u32;
            let (entry, handle, _) = fs
                .create(
                    ctx,
                    fuse::ROOT_ID,
                    c"temporary",
                    regular_file_mode | 0o600,
                    false,
                    libc::O_RDWR as u32,
                    0,
                    Extensions::default(),
                )
                .unwrap();
            std::fs::write(upper.join("temporary"), b"original").unwrap();
            assert_eq!(fs.getattr(ctx, entry.inode, handle).unwrap().0.st_size, 8);
            if rename {
                std::fs::write(upper.join("replacement"), b"new").unwrap();
                fs.rename(
                    ctx,
                    fuse::ROOT_ID,
                    c"replacement",
                    fuse::ROOT_ID,
                    c"temporary",
                    0,
                )
                .unwrap();
            } else {
                fs.unlink(ctx, fuse::ROOT_ID, c"temporary").unwrap();
                assert!(fs.lookup(ctx, fuse::ROOT_ID, c"temporary").is_err());
            }
            for fh in [handle, None] {
                let (attr, _) = fs.getattr(ctx, entry.inode, fh).unwrap();
                assert_eq!(attr.st_size, 8);
                assert_eq!(attr.st_ino, entry.inode);
                assert_eq!(attr.st_nlink, 0);
            }
            if !rename {
                std::fs::write(upper.join("temporary"), b"new").unwrap();
            }
            let replacement = fs.lookup(ctx, fuse::ROOT_ID, c"temporary").unwrap();
            assert_ne!(replacement.inode, entry.inode);
            assert_eq!(replacement.attr.st_size, 3);
            assert_eq!(fs.getattr(ctx, entry.inode, None).unwrap().0.st_size, 8);
            assert_eq!(
                fs.getattr(ctx, replacement.inode, handle)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EBADF)
            );
            fs.release(
                ctx,
                entry.inode,
                libc::O_RDWR as u32,
                handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert!(fs.getattr(ctx, entry.inode, handle).is_err());
        }
    }

    #[test]
    fn shares_inode_allocator_with_virtual_entries() {
        let temp = tempfile::tempdir().unwrap();
        let lower = temp.path().join("lower");
        let upper = temp.path().join("upper");
        std::fs::create_dir_all(&lower).unwrap();
        std::fs::write(lower.join("real"), b"data").unwrap();
        let inode_alloc = Arc::new(InodeAllocator::new());
        let fs = OverlayFs::new(
            Config {
                lower_mutability: Vec::new(),
                lower_dirs: vec![lower.to_string_lossy().into_owned()],
                apply_target: None,
                baseline_lower: None,
                baseline_content_index: None,
                upper_dir: upper.to_string_lossy().into_owned(),
                work_dir: None,
                preimage_dir: None,
                excluded_paths: Vec::new(),
                access_policy: Default::default(),
                semantics: passthrough::PermissionSemantics::LinuxComplete,
            },
            inode_alloc.clone(),
        )
        .unwrap();
        fs.init(FsOptions::empty()).unwrap();

        // AugmentFs registers /init.pvisor after constructing its inner
        // filesystem. Simulate that allocation and verify the first real
        // lookup cannot reuse the virtual inode number.
        let virtual_inode = inode_alloc.next();
        let entry = fs.lookup(root_context(), fuse::ROOT_ID, c"real").unwrap();
        assert_ne!(entry.inode, virtual_inode);
    }
    #[rstest::rstest]
    #[case::whole_directory_lease(false)]
    #[case::mixed_live_journal(true)]
    fn direct_lower_reads_virtual_bytes_and_keeps_guest_metadata_through_copy_up(
        #[case] per_layer: bool,
    ) {
        use pvisor_overlay_core::backend::{
            BackendAttachment, FileAttr, FileType, ReadOnlyBackend,
        };
        use std::os::unix::fs::PermissionsExt;
        struct Image {
            root: PathBuf,
        }
        impl ReadOnlyBackend for Image {
            fn prepare_metadata(&self, relative: &Path) -> io::Result<()> {
                std::fs::symlink_metadata(self.root.join(relative)).map(|_| ())
            }
            fn prepare_directory(&self, relative: &Path) -> io::Result<()> {
                self.prepare_metadata(relative)
            }
            fn attributes(&self, relative: &Path) -> io::Result<FileAttr> {
                let metadata = std::fs::symlink_metadata(self.root.join(relative))?;
                let time = std::time::UNIX_EPOCH + Duration::from_secs(1000);
                Ok(FileAttr {
                    ino: metadata.ino(),
                    size: metadata.len(),
                    blocks: metadata.len().div_ceil(512),
                    atime: time,
                    mtime: time,
                    ctime: time,
                    crtime: time,
                    kind: if metadata.is_dir() {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    },
                    perm: 0o755,
                    uid: 1234,
                    gid: 2345,
                    nlink: 1,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                })
            }
            fn read_at(&self, _relative: &Path, offset: u64, size: u32) -> io::Result<Vec<u8>> {
                let data = b"real image data";
                let start = (offset as usize).min(data.len());
                Ok(data[start..start.saturating_add(size as usize).min(data.len())].to_vec())
            }
            fn materialize_file(&self, relative: &Path) -> io::Result<()> {
                if !relative.as_os_str().is_empty() {
                    std::fs::write(self.root.join(relative), b"real image data")?;
                }
                Ok(())
            }
            fn materialize_tree(&self, _relative: &Path) -> io::Result<()> {
                self.materialize_file(Path::new("file"))
            }
        }
        for stable in [false, true] {
            let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
            let lower = temp.path().join("lower");
            std::fs::create_dir(&lower).unwrap();
            std::fs::write(lower.join("file"), [0; 15]).unwrap();
            std::fs::set_permissions(lower.join("file"), std::fs::Permissions::from_mode(0o600))
                .unwrap();
            let image = Arc::new(Image {
                root: lower.clone(),
            });
            let _attachment = if stable {
                BackendAttachment::new_stable_namespace(&lower, image)
            } else {
                BackendAttachment::new(&lower, image)
            }
            .unwrap();
            let target = temp.path().join("project");
            let journal = temp.path().join("journal");
            let mut config = parent_cache_config(temp.path());
            if per_layer {
                std::fs::create_dir(&target).unwrap();
                std::fs::write(target.join("file"), b"live project baseline").unwrap();
                config.lower_dirs.push(target.to_str().unwrap().into());
                config.preimage_dir = Some(journal.to_str().unwrap().into());
            }
            config.lower_mutability =
                vec![pvisor_overlay_core::LayerMutability::Mutable; config.lower_dirs.len()];
            let mut fs = OverlayFs::new(config, Arc::new(InodeAllocator::new())).unwrap();
            assert!(fs.configure_logical_directory_cache(true, true).is_err());
            fs.configure_logical_directory_cache(!per_layer, false).unwrap();
            assert_eq!(fs.supports_directory_image(), stable && !per_layer);
            assert!(!fs.physical_lowers_immutable());
            fs.configure_directory_names_cache(true);
            assert!(
                !fs.directory_names_cache_enabled,
                "physical cache qualification must not expand"
            );
            if stable && !per_layer {
                fs.snapshot_config.preimage_dir = Some("observation-journal".into());
                fs.configure_logical_directory_cache(true, false).unwrap();
                assert!(
                    !fs.supports_directory_image(),
                    "live read observations must not be bypassed"
                );
                fs.snapshot_config.preimage_dir = None;
                fs.configure_logical_directory_cache(true, false).unwrap();
            }
            fs.configure_logical_data_cache(true, per_layer);
            assert_eq!(fs.supports_directory_image(), stable && !per_layer);
            fs.configure_lower_data_cache(true, true, false).unwrap();
            let data_contract = stable && cfg!(target_os = "linux");
            let negotiated = fs.init(FsOptions::PVISOR_DATA_OBJECT).unwrap();
            assert_eq!(negotiated.contains(FsOptions::PVISOR_DATA_OBJECT), data_contract);
            let ctx = root_context();
            let page = super::super::guest_index::read_directory_page(
                &fs,
                ctx,
                fuse::ROOT_ID,
                0,
                4096,
            );
            if stable && !per_layer {
                let mut page = page.unwrap();
                assert!(page.complete && !page.records.is_empty());
                super::super::guest_index::cancel_directory_page(&fs, ctx, &mut page);
            } else {
                assert_eq!(page.unwrap_err().raw_os_error(), Some(bindings::LINUX_ENOSYS));
            }
            let entry = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap();
            let receipt = fs
                .open_for_reply(ctx, entry.inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            assert_eq!(receipt.data_object.is_some(), data_contract);
            if per_layer {
                let preimages = pvisor_overlay_core::load_preimages(&journal).unwrap();
                let expected = pvisor_overlay_core::fingerprint_at(&target, Path::new("file")).unwrap();
                assert!(preimages.iter().any(|p| p.path == b"file" && p.state == expected));
            }
            fs.release(
                ctx,
                entry.inode,
                0,
                receipt.handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(entry.attr.st_uid, 1234);
            assert_eq!(entry.attr.st_gid, 2345);
            assert_eq!(entry.attr.st_mode as u32 & 0o7777, 0o755);
            fs.access(ctx, entry.inode, libc::X_OK as u32).unwrap();
            assert!(fs
                .access(
                    Context {
                        uid: 3456,
                        gid: 3456,
                        pid: 1
                    },
                    entry.inode,
                    libc::W_OK as u32
                )
                .is_err());
            let handle = fs
                .open(ctx, entry.inode, false, libc::O_RDONLY as u32)
                .unwrap()
                .0
                .unwrap();
            let mut writer = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            assert_eq!(
                fs.read(ctx, entry.inode, handle, &mut writer, 15, 0, None, 0)
                    .unwrap(),
                15
            );
            assert_eq!(writer.bytes, b"real image data");
            let (attr, _) = fs.getattr(ctx, entry.inode, Some(handle)).unwrap();
            assert_eq!(attr.st_uid, 1234);
            fs.core.copy_up(Path::new("file")).unwrap();
            let upper_reply = fs
                .open_for_reply(ctx, entry.inode, false, libc::O_RDONLY as u32, true)
                .unwrap();
            assert!(
                upper_reply.data_object.is_none(),
                "upper must not reuse lower content identity"
            );
            fs.release(
                ctx,
                entry.inode,
                0,
                upper_reply.handle.unwrap(),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                std::fs::read(temp.path().join("upper/file")).unwrap(),
                b"real image data"
            );
            let mut writer = ReadWriter {
                gate: None,
                bytes: vec![],
            };
            fs.read(ctx, entry.inode, handle, &mut writer, 15, 0, None, 0)
                .unwrap();
            assert_eq!(
                writer.bytes, b"real image data",
                "the opened lower identity survives copy-up"
            );
            // A directory lease or a negotiated data contract prevents capture.
            if (stable && !per_layer) || data_contract {
                assert_eq!(
                    fs.capture_state().expect_err("live cache contract").kind(),
                    io::ErrorKind::Unsupported
                );
            } else {
                fs.capture_state().unwrap();
            }
            assert_eq!(
                std::fs::read(lower.join("file")).unwrap(),
                b"real image data"
            );
        }
    }
}
/// Adapter-only benchmark: no VM boot or guest/kernel cache. Use nextest
/// --run-ignored ignored-only and --no-capture. Setup is outside the timer.
#[test]
#[ignore = "manual small-file performance measurement"]
fn small_file_adapter_benchmark() {
    use pvisor_overlay_core::profile::Profile;
    use std::time::Instant;
    let temp = tempfile::tempdir().unwrap();
    let lower = temp.path().join("lower");
    let deep = temp.path().join("deep");
    for directory in 0..32 {
        for root in [
            lower.join(format!("d{directory:02}")),
            deep.join(format!("d{directory:02}/a/b/c/d/e/f/g")),
        ] {
            std::fs::create_dir_all(&root).unwrap();
            for file in 0..64 {
                std::fs::write(root.join(format!("f{file:04}")), b"small-file-fixture").unwrap();
            }
        }
    }
    for case in [
        "lookup_getattr",
        "lookup_open_getattr",
        "deep_lookup_open_getattr",
        "directory_plus",
    ] {
        for trial in 0..11 {
            let backing_root = if case == "deep_lookup_open_getattr" {
                &deep
            } else {
                &lower
            };
            let mut fs = OverlayFs::new(
                Config {
                    lower_mutability: Vec::new(),
                    lower_dirs: vec![backing_root.to_string_lossy().into_owned()],
                    apply_target: None,
                    baseline_lower: None,
                    baseline_content_index: None,
                    upper_dir: temp
                        .path()
                        .join(format!("upper-{case}-{trial}"))
                        .to_string_lossy()
                        .into_owned(),
                    work_dir: None,
                    preimage_dir: None,
                    excluded_paths: vec![],
                    access_policy: Default::default(),
                    semantics: passthrough::PermissionSemantics::LinuxComplete,
                },
                Arc::new(InodeAllocator::new()),
            )
            .unwrap();
            fs.init(FsOptions::empty()).unwrap();
            if trial == 10 {
                fs.profile = Profile::enabled("virtio-fs-overlay");
                fs.core = fs.core.with_profile(Profile::enabled("overlay-core"));
            }
            let ctx = super::filesystem::root_context();
            let started = Instant::now();
            let mut count = 0;
            for directory in 0..32 {
                let name = CString::new(format!("d{directory:02}")).unwrap();
                let mut parent = fs.lookup(ctx, fuse::ROOT_ID, &name).unwrap();
                if case == "deep_lookup_open_getattr" {
                    for component in [c"a", c"b", c"c", c"d", c"e", c"f", c"g"] {
                        parent = fs.lookup(ctx, parent.inode, component).unwrap();
                    }
                }
                if case != "directory_plus" {
                    for file in 0..64 {
                        let name = CString::new(format!("f{file:04}")).unwrap();
                        let entry = fs.lookup(ctx, parent.inode, &name).unwrap();
                        let handle =
                            if matches!(case, "lookup_open_getattr" | "deep_lookup_open_getattr") {
                                Some(
                                    fs.open(ctx, entry.inode, false, libc::O_RDONLY as u32)
                                        .unwrap()
                                        .0
                                        .expect("opened file must have a handle"),
                                )
                            } else {
                                None
                            };
                        let (attr, _) = fs.getattr(ctx, entry.inode, handle).unwrap();
                        assert_eq!(attr.st_size, 18);
                        if let Some(handle) = handle {
                            fs.release(
                                ctx,
                                entry.inode,
                                libc::O_RDONLY as u32,
                                handle,
                                false,
                                false,
                                None,
                            )
                            .unwrap();
                        }
                        count += 1;
                    }
                } else {
                    let handle = fs.opendir(ctx, parent.inode, 0).unwrap().0.unwrap();
                    fs.readdirplus(ctx, parent.inode, handle, 1 << 20, 0, |_, entry| {
                        assert_eq!(entry.attr.st_size, 18);
                        count += 1;
                        Ok(1)
                    })
                    .unwrap();
                    fs.releasedir(ctx, parent.inode, 0, handle).unwrap();
                }
            }
            assert_eq!(count, 2048);
            let record = serde_json::json!({"scope":"adapter-only, host cache warm, fresh inode tables; no guest kernel/VM",
                    "case":case,"trial":trial,"warmup":trial<2,"profiled":trial==10,
                    "elapsed_ms":started.elapsed().as_secs_f64()*1000.0,
                    "adapter_profile":fs.profile.report(),"core_profile":fs.core.profile_report()});
            println!("PVISOR_FS_BENCH {record}");
        }
    }
}
