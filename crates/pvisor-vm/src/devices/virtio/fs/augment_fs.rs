// Virtual inode overlay for virtiofs.
//
// `AugmentFs<T>` wraps an inner `FileSystem` implementation and intercepts
// FUSE operations for virtual inodes — synthetic read-only files that exist
// only in memory. All other operations are delegated to the inner filesystem.
//
// Virtual inodes are injected into the root directory (parent = ROOT_ID).
// Ordinary readdir does not list them. READINDEX does: a finished guest
// directory image treats a missing name as absent, so `/init.pvisor` has to be
// part of that stream or the kernel cannot exec it.
//
// One-shot files can only be looked up once — the name is removed from the
// directory on first lookup so subsequent lookups return ENOENT.

#[cfg(target_os = "macos")]
use crossbeam_channel::Sender;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io;
use std::mem;
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[cfg(target_os = "macos")]
use crate::utils::worker_message::WorkerMessage;

use super::filesystem::{
    Context, DirEntry, Entry, Extensions, FileSystem, FsOptions, GetxattrReply, ListxattrReply,
    LowerDataObject, OpenOptions, OpenReply, SetattrValid, ZeroCopyReader, ZeroCopyWriter,
};
use super::fuse;
use super::inode_alloc::InodeAllocator;
use super::virtual_entry::{VirtualDirEntry, VirtualEntry, VirtualEntryContent, VIRTUAL_BLKSIZE};
use crate::devices::virtio::bindings;
use crate::devices::virtio::linux_errno;

type Inode = u64;
type Handle = u64;
type VirtualNames = HashMap<Inode, HashMap<CString, Inode>>;

/// Sentinel handle returned for all virtual file opens. This works because
/// virtual file operations dispatch on inode, not handle — there is no
/// per-open state. If per-fd state is ever needed (e.g. writable virtual
/// files), this must be replaced with a real handle allocator.
const VIRTUAL_HANDLE: Handle = 0;

/// Persistent virtual entries never change.
const VIRTUAL_TIMEOUT: Duration = Duration::MAX;

/// Overlay that injects virtual inodes into an inner `FileSystem`.
pub struct AugmentFs<T> {
    inner: T,
    /// One-shot names are removed on their first lookup.
    name_to_inode: RwLock<VirtualNames>,
    /// Maps virtual inode number → (mode, inode data). One-shot entries are
    /// removed from this map on release.
    inodes: RwLock<HashMap<Inode, VirtualEntry>>,
}

impl<T: FileSystem<Inode = Inode, Handle = Handle>> AugmentFs<T> {
    /// Create a new overlay.
    ///
    /// `entries` are registered as virtual inodes in the root directory.
    /// Inode numbers are obtained from `inode_alloc`, the same allocator
    /// used by the inner filesystem.
    pub fn new(inner: T, inode_alloc: &InodeAllocator, entries: Vec<VirtualDirEntry>) -> Self {
        let mut name_to_inode = HashMap::new();
        let mut inodes = HashMap::new();

        Self::register_entries(
            fuse::ROOT_ID,
            entries,
            inode_alloc,
            &mut name_to_inode,
            &mut inodes,
        );

        Self {
            inner,
            name_to_inode: RwLock::new(name_to_inode),
            inodes: RwLock::new(inodes),
        }
    }

    fn register_entries(
        parent: Inode,
        entries: Vec<VirtualDirEntry>,
        inode_alloc: &InodeAllocator,
        name_to_inode: &mut VirtualNames,
        inodes: &mut HashMap<Inode, VirtualEntry>,
    ) {
        for entry in entries {
            let ino = inode_alloc.next();
            name_to_inode
                .entry(parent)
                .or_default()
                .insert(entry.name, ino);

            // Recurse into directory children before moving the node.
            if let VirtualEntryContent::Dir { children } = entry.entry.content {
                Self::register_entries(ino, children, inode_alloc, name_to_inode, inodes);
                inodes.insert(
                    ino,
                    VirtualEntry {
                        mode: entry.entry.mode,
                        one_shot: entry.entry.one_shot,
                        content: VirtualEntryContent::Dir {
                            children: Vec::new(),
                        },
                    },
                );
            } else {
                inodes.insert(ino, entry.entry);
            }
        }
    }

    fn is_virtual(&self, inode: Inode) -> bool {
        self.inodes.read().unwrap().contains_key(&inode)
    }

    fn virtual_lookup(
        &self,
        names: &VirtualNames,
        parent: Inode,
        name: &CStr,
    ) -> Option<(Entry, bool)> {
        let &inode = names.get(&parent)?.get(name)?;
        let inodes = self.inodes.read().unwrap();
        let vnode = inodes.get(&inode)?;
        let (attr, timeout) = Self::virtual_stat(inode, vnode);
        Some((
            Entry {
                inode,
                generation: 0,
                attr,
                attr_flags: 0,
                attr_timeout: timeout,
                entry_timeout: timeout,
            },
            vnode.one_shot,
        ))
    }

    fn virtual_stat(ino: Inode, vnode: &VirtualEntry) -> (bindings::stat64, Duration) {
        let mut st: bindings::stat64 = unsafe { mem::zeroed() };
        st.st_ino = ino;
        st.st_mode = vnode.st_mode() as _;
        st.st_blksize = VIRTUAL_BLKSIZE as _;
        let timeout = if vnode.one_shot {
            Duration::ZERO
        } else {
            VIRTUAL_TIMEOUT
        };
        match &vnode.content {
            VirtualEntryContent::File { data, .. } => {
                st.st_size = data.len() as i64;
                st.st_nlink = 1;
                st.st_blocks = ((data.len() as i64) + 511) / 512;
            }
            VirtualEntryContent::Dir { .. } => {
                st.st_nlink = 2;
            }
        }
        (st, timeout)
    }
}

impl<T: FileSystem<Inode = Inode, Handle = Handle>> FileSystem for AugmentFs<T> {
    type Inode = Inode;
    type Handle = Handle;
    fn diagnostic_profiles(&self) -> Vec<pvisor_overlay_core::profile::ProfileReport> {
        self.inner.diagnostic_profiles()
    }

    fn pvisor_sync_killpriv(&self) -> bool {
        self.inner.pvisor_sync_killpriv()
    }

    fn capture_state(&self) -> io::Result<super::snapshot::FsSnapshot> {
        use sha2::{Digest, Sha256};
        let names = self
            .name_to_inode
            .read()
            .unwrap()
            .iter()
            .flat_map(|(&parent, names)| {
                names
                    .iter()
                    .map(move |(name, &inode)| (parent, name.to_bytes().to_vec(), inode))
            })
            .collect();
        let inodes = self
            .inodes
            .read()
            .unwrap()
            .iter()
            .map(|(inode, entry)| {
                let digest = match &entry.content {
                    VirtualEntryContent::File { data, .. } => {
                        Some(Sha256::digest(data.as_ref()).into())
                    }
                    VirtualEntryContent::Dir { .. } => None,
                };
                (*inode, entry.mode, entry.one_shot, digest)
            })
            .collect();
        Ok(super::snapshot::FsSnapshot::Augment {
            inner: Box::new(self.inner.capture_state()?),
            names,
            inodes,
        })
    }
    fn restore_state(&self, state: &super::snapshot::FsSnapshot) -> io::Result<()> {
        use super::snapshot::{invalid, FsSnapshot};
        use sha2::{Digest, Sha256};
        let FsSnapshot::Augment {
            inner,
            names,
            inodes,
        } = state
        else {
            return Err(invalid("virtual filesystem type mismatch"));
        };
        let mut restored_inodes = HashMap::new();
        let current = self.inodes.read().unwrap();
        if current.keys().any(|inode| inner.contains_inode(*inode)) {
            return Err(invalid("virtual and backing inode namespaces overlap"));
        }
        for (inode, mode, once, digest) in inodes {
            let entry = current
                .get(inode)
                .ok_or_else(|| invalid("virtual inode missing from configuration"))?;
            let expected = match &entry.content {
                VirtualEntryContent::File { data, .. } => {
                    Some(<[u8; 32]>::from(Sha256::digest(data.as_ref())))
                }
                VirtualEntryContent::Dir { .. } => None,
            };
            if entry.mode != *mode
                || entry.one_shot != *once
                || expected != *digest
                || restored_inodes.insert(*inode, entry.clone()).is_some()
            {
                return Err(invalid("virtual inode configuration mismatch"));
            }
        }
        if current
            .iter()
            .any(|(inode, entry)| !entry.one_shot && !restored_inodes.contains_key(inode))
        {
            return Err(invalid("persistent virtual inode removed"));
        }
        drop(current);
        let original_names = self.name_to_inode.read().unwrap();
        let mut restored_names = VirtualNames::new();
        for (parent, name, inode) in names {
            let name =
                CString::new(name.as_slice()).map_err(|_| invalid("invalid virtual name"))?;
            if !restored_inodes.contains_key(inode)
                || original_names
                    .get(parent)
                    .and_then(|names| names.get(name.as_c_str()))
                    != Some(inode)
                || restored_names
                    .entry(*parent)
                    .or_default()
                    .insert(name, *inode)
                    .is_some()
            {
                return Err(invalid("virtual name configuration mismatch"));
            }
        }
        if original_names.iter().any(|(parent, names)| {
            names.iter().any(|(name, inode)| {
                restored_inodes
                    .get(inode)
                    .is_some_and(|entry| !entry.one_shot)
                    && !restored_names
                        .get(parent)
                        .is_some_and(|names| names.contains_key(name))
            })
        }) {
            return Err(invalid("persistent virtual name removed"));
        }
        drop(original_names);
        self.inner.restore_state(inner)?;
        *self.inodes.write().unwrap() = restored_inodes;
        *self.name_to_inode.write().unwrap() = restored_names;
        Ok(())
    }

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        self.inner.init(capable)
    }

    fn attribute_flags(&self, inode: Inode, attr: &bindings::stat64) -> u32 {
        if self.is_virtual(inode) {
            0
        } else {
            self.inner.attribute_flags(inode, attr)
        }
    }

    fn destroy(&self) {
        self.inner.destroy()
    }

    fn syncfs(&self, ctx: Context) -> io::Result<()> {
        self.inner.syncfs(ctx)
    }

    fn lookup(&self, ctx: Context, parent: Inode, name: &CStr) -> io::Result<Entry> {
        let found = self.virtual_lookup(&self.name_to_inode.read().unwrap(), parent, name);
        if let Some((entry, one_shot)) = found {
            if !one_shot {
                return Ok(entry);
            }
            // Recheck after acquiring exclusive access: a concurrent lookup or
            // release may already have consumed the name.
            let mut names = self.name_to_inode.write().unwrap();
            if let Some((entry, one_shot)) = self.virtual_lookup(&names, parent, name) {
                if let (true, Some(children)) = (one_shot, names.get_mut(&parent)) {
                    children.remove(name);
                    if children.is_empty() {
                        names.remove(&parent);
                    }
                }
                return Ok(entry);
            }
        }
        self.inner.lookup(ctx, parent, name)
    }

    fn forget(&self, ctx: Context, inode: Inode, count: u64) {
        if !self.is_virtual(inode) {
            self.inner.forget(ctx, inode, count)
        }
    }

    fn batch_forget(&self, ctx: Context, mut requests: Vec<(Inode, u64)>) {
        {
            let inodes = self.inodes.read().unwrap();
            requests.retain(|(ino, _)| !inodes.contains_key(ino));
        }
        self.inner.batch_forget(ctx, requests);
    }

    fn getattr(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Option<Handle>,
    ) -> io::Result<(bindings::stat64, Duration)> {
        {
            let inodes = self.inodes.read().unwrap();
            if let Some(vnode) = inodes.get(&inode) {
                return Ok(Self::virtual_stat(inode, vnode));
            }
        }
        self.inner.getattr(ctx, inode, handle)
    }

    fn setattr(
        &self,
        ctx: Context,
        inode: Inode,
        attr: bindings::stat64,
        handle: Option<Handle>,
        valid: SetattrValid,
    ) -> io::Result<(bindings::stat64, Duration)> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner.setattr(ctx, inode, attr, handle, valid)
    }

    fn readlink(&self, ctx: Context, inode: Inode) -> io::Result<Vec<u8>> {
        if self.is_virtual(inode) {
            return Err(linux_errno::einval());
        }
        self.inner.readlink(ctx, inode)
    }

    fn symlink(
        &self,
        ctx: Context,
        linkname: &CStr,
        parent: Inode,
        name: &CStr,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        self.inner.symlink(ctx, linkname, parent, name, extensions)
    }

    fn mknod(
        &self,
        ctx: Context,
        inode: Inode,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        self.inner
            .mknod(ctx, inode, name, mode, rdev, umask, extensions)
    }

    fn mkdir(
        &self,
        ctx: Context,
        parent: Inode,
        name: &CStr,
        mode: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        if self
            .name_to_inode
            .read()
            .unwrap()
            .get(&parent)
            .is_some_and(|names| names.contains_key(name))
        {
            return Err(linux_errno::eexist());
        }
        self.inner.mkdir(ctx, parent, name, mode, umask, extensions)
    }

    fn unlink(&self, ctx: Context, parent: Inode, name: &CStr) -> io::Result<()> {
        self.inner.unlink(ctx, parent, name)
    }

    fn rmdir(&self, ctx: Context, parent: Inode, name: &CStr) -> io::Result<()> {
        self.inner.rmdir(ctx, parent, name)
    }

    fn rename(
        &self,
        ctx: Context,
        olddir: Inode,
        oldname: &CStr,
        newdir: Inode,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        self.inner
            .rename(ctx, olddir, oldname, newdir, newname, flags)
    }

    fn link(
        &self,
        ctx: Context,
        inode: Inode,
        newparent: Inode,
        newname: &CStr,
    ) -> io::Result<Entry> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner.link(ctx, inode, newparent, newname)
    }

    fn lower_data_object(&self, inode: Inode, handle: Handle) -> Option<LowerDataObject> {
        if self.is_virtual(inode) || handle == VIRTUAL_HANDLE {
            return None;
        }
        self.inner.lower_data_object(inode, handle)
    }

    fn open(
        &self,
        ctx: Context,
        inode: Inode,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<(Option<Handle>, OpenOptions)> {
        {
            let inodes = self.inodes.read().unwrap();
            if let Some(vnode) = inodes.get(&inode) {
                if vnode.is_dir() {
                    return Err(linux_errno::eisdir());
                }
                if (flags as i32 & libc::O_ACCMODE) != libc::O_RDONLY {
                    return Err(linux_errno::eacces());
                }
                return Ok((Some(VIRTUAL_HANDLE), OpenOptions::empty()));
            }
        }
        self.inner.open(ctx, inode, kill_priv, flags)
    }

    fn open_for_reply(
        &self,
        ctx: Context,
        inode: Inode,
        kill_priv: bool,
        flags: u32,
        request_eligible: bool,
    ) -> io::Result<OpenReply> {
        if self.is_virtual(inode) {
            let (handle, options) = self.open(ctx, inode, kill_priv, flags)?;
            return Ok(OpenReply::new(handle, options));
        }
        self.inner
            .open_for_reply(ctx, inode, kill_priv, flags, request_eligible)
    }

    fn create(
        &self,
        ctx: Context,
        parent: Inode,
        name: &CStr,
        mode: u32,
        kill_priv: bool,
        flags: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<(Entry, Option<Handle>, OpenOptions)> {
        self.inner
            .create(ctx, parent, name, mode, kill_priv, flags, umask, extensions)
    }

    fn read<W: io::Write + ZeroCopyWriter>(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        mut w: W,
        size: u32,
        offset: u64,
        lock_owner: Option<u64>,
        flags: u32,
    ) -> io::Result<usize> {
        {
            let inodes = self.inodes.read().unwrap();
            if let Some(vnode) = inodes.get(&inode) {
                let data = vnode.data().ok_or_else(linux_errno::eisdir)?;
                let off: usize = offset.try_into().map_err(|_| linux_errno::einval())?;
                if off >= data.len() {
                    return Ok(0);
                }
                let remaining = data.len() - off;
                let len = remaining.min(size as usize);
                return w.write(&data[off..(off + len)]);
            }
        }
        self.inner
            .read(ctx, inode, handle, w, size, offset, lock_owner, flags)
    }

    fn write<R: io::Read + ZeroCopyReader>(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        r: R,
        size: u32,
        offset: u64,
        lock_owner: Option<u64>,
        delayed_write: bool,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<usize> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner.write(
            ctx,
            inode,
            handle,
            r,
            size,
            offset,
            lock_owner,
            delayed_write,
            kill_priv,
            flags,
        )
    }

    fn flush(&self, ctx: Context, inode: Inode, handle: Handle, lock_owner: u64) -> io::Result<()> {
        if self.is_virtual(inode) {
            return Ok(());
        }
        self.inner.flush(ctx, inode, handle, lock_owner)
    }

    fn fsync(&self, ctx: Context, inode: Inode, datasync: bool, handle: Handle) -> io::Result<()> {
        if self.is_virtual(inode) {
            return Ok(());
        }
        self.inner.fsync(ctx, inode, datasync, handle)
    }

    fn fallocate(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        mode: u32,
        offset: u64,
        length: u64,
    ) -> io::Result<()> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner
            .fallocate(ctx, inode, handle, mode, offset, length)
    }

    fn release(
        &self,
        ctx: Context,
        inode: Inode,
        flags: u32,
        handle: Handle,
        flush: bool,
        flock_release: bool,
        lock_owner: Option<u64>,
    ) -> io::Result<()> {
        let virtual_kind = self
            .inodes
            .read()
            .unwrap()
            .get(&inode)
            .map(|node| node.one_shot);
        if virtual_kind == Some(false) {
            return Ok(());
        }
        if virtual_kind == Some(true) {
            let mut names = self.name_to_inode.write().unwrap();
            let mut inodes = self.inodes.write().unwrap();
            if let Some(vnode) = inodes.get(&inode) {
                if vnode.one_shot {
                    inodes.remove(&inode);
                    names.retain(|_, children| {
                        children.retain(|_, child| *child != inode);
                        !children.is_empty()
                    });
                }
                return Ok(());
            }
        }
        self.inner
            .release(ctx, inode, flags, handle, flush, flock_release, lock_owner)
    }

    fn statfs(&self, ctx: Context, inode: Inode) -> io::Result<bindings::statvfs64> {
        self.inner.statfs(ctx, inode)
    }

    fn getxattr(
        &self,
        ctx: Context,
        inode: Inode,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        if self.is_virtual(inode) {
            return Err(linux_errno::enodata());
        }
        self.inner.getxattr(ctx, inode, name, size)
    }

    fn listxattr(&self, ctx: Context, inode: Inode, size: u32) -> io::Result<ListxattrReply> {
        if self.is_virtual(inode) {
            if size == 0 {
                return Ok(ListxattrReply::Count(0));
            }
            return Ok(ListxattrReply::Names(Vec::new()));
        }
        self.inner.listxattr(ctx, inode, size)
    }

    fn setxattr(
        &self,
        ctx: Context,
        inode: Inode,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> io::Result<()> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner.setxattr(ctx, inode, name, value, flags)
    }

    fn removexattr(&self, ctx: Context, inode: Inode, name: &CStr) -> io::Result<()> {
        if self.is_virtual(inode) {
            return Err(linux_errno::eperm());
        }
        self.inner.removexattr(ctx, inode, name)
    }

    fn supports_directory_image(&self) -> bool {
        self.inner.supports_directory_image()
    }

    fn synthetic_entries(&self, inode: Inode) -> Vec<(Vec<u8>, Entry)> {
        let names = self.name_to_inode.read().unwrap();
        let Some(children) = names.get(&inode) else {
            return Vec::new();
        };
        let inodes = self.inodes.read().unwrap();
        let mut found: Vec<(Vec<u8>, Inode)> = children
            .iter()
            .map(|(name, ino)| (name.to_bytes().to_vec(), *ino))
            .collect();
        found.sort_by(|left, right| left.0.cmp(&right.0));
        found
            .into_iter()
            .filter_map(|(name, ino)| {
                let vnode = inodes.get(&ino)?;
                let (attr, timeout) = Self::virtual_stat(ino, vnode);
                Some((
                    name,
                    Entry {
                        inode: ino,
                        generation: 0,
                        attr,
                        attr_flags: 0,
                        attr_timeout: timeout,
                        entry_timeout: timeout,
                    },
                ))
            })
            .collect()
    }

    fn opendir(
        &self,
        ctx: Context,
        inode: Inode,
        flags: u32,
    ) -> io::Result<(Option<Handle>, OpenOptions)> {
        self.inner.opendir(ctx, inode, flags)
    }

    fn readdir<F>(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        size: u32,
        offset: u64,
        add_entry: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry) -> io::Result<usize>,
    {
        self.inner
            .readdir(ctx, inode, handle, size, offset, add_entry)
    }

    fn readdirplus<F>(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        size: u32,
        offset: u64,
        add_entry: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry, Entry) -> io::Result<usize>,
    {
        self.inner
            .readdirplus(ctx, inode, handle, size, offset, add_entry)
    }

    fn fsyncdir(
        &self,
        ctx: Context,
        inode: Inode,
        datasync: bool,
        handle: Handle,
    ) -> io::Result<()> {
        self.inner.fsyncdir(ctx, inode, datasync, handle)
    }

    fn releasedir(&self, ctx: Context, inode: Inode, flags: u32, handle: Handle) -> io::Result<()> {
        self.inner.releasedir(ctx, inode, flags, handle)
    }

    fn access(&self, ctx: Context, inode: Inode, mask: u32) -> io::Result<()> {
        if self.is_virtual(inode) {
            if mask & (libc::W_OK as u32) != 0 {
                return Err(linux_errno::eacces());
            }
            return Ok(());
        }
        self.inner.access(ctx, inode, mask)
    }

    fn lseek(
        &self,
        ctx: Context,
        inode: Inode,
        _handle: Handle,
        offset: u64,
        whence: u32,
    ) -> io::Result<u64> {
        {
            let inodes = self.inodes.read().unwrap();
            if let Some(vnode) = inodes.get(&inode) {
                let size = vnode.data().ok_or_else(linux_errno::eisdir)?.len() as u64;
                // FUSE lseek is only called for SEEK_DATA/SEEK_HOLE.
                return match whence as i32 {
                    libc::SEEK_DATA => {
                        if offset < size {
                            Ok(offset)
                        } else {
                            Err(linux_errno::enxio())
                        }
                    }
                    libc::SEEK_HOLE => {
                        if offset < size {
                            Ok(size)
                        } else {
                            Err(linux_errno::enxio())
                        }
                    }
                    _ => Err(linux_errno::einval()),
                };
            }
        }
        self.inner.lseek(ctx, inode, _handle, offset, whence)
    }

    fn copyfilerange(
        &self,
        ctx: Context,
        inode_in: Inode,
        handle_in: Handle,
        offset_in: u64,
        inode_out: Inode,
        handle_out: Handle,
        offset_out: u64,
        len: u64,
        flags: u64,
    ) -> io::Result<usize> {
        // Virtual inodes don't have real file descriptors, so copy_file_range
        // cannot work. Return EXDEV to tell the kernel to fall back to
        // read+write.
        if self.is_virtual(inode_in) || self.is_virtual(inode_out) {
            return Err(linux_errno::exdev());
        }
        self.inner.copyfilerange(
            ctx, inode_in, handle_in, offset_in, inode_out, handle_out, offset_out, len, flags,
        )
    }

    fn setupmapping(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        foffset: u64,
        len: u64,
        flags: u64,
        moffset: u64,
        host_shm_base: u64,
        shm_size: u64,
        #[cfg(target_os = "macos")] map_sender: &Option<Sender<WorkerMessage>>,
    ) -> io::Result<()> {
        // Synthetic/one-shot files are not immutable backing files and never
        // receive a DAX hint. Reject even forged mapping requests; ordinary
        // reads retain their existing lifecycle and ownership semantics.
        if self.is_virtual(inode) {
            return Err(io::Error::from_raw_os_error(libc::ENOSYS));
        }

        self.inner.setupmapping(
            ctx,
            inode,
            handle,
            foffset,
            len,
            flags,
            moffset,
            host_shm_base,
            shm_size,
            #[cfg(target_os = "macos")]
            map_sender,
        )
    }

    fn removemapping(
        &self,
        ctx: Context,
        requests: Vec<fuse::RemovemappingOne>,
        host_shm_base: u64,
        shm_size: u64,
        #[cfg(target_os = "macos")] map_sender: &Option<Sender<WorkerMessage>>,
    ) -> io::Result<()> {
        self.inner.removemapping(
            ctx,
            requests,
            host_shm_base,
            shm_size,
            #[cfg(target_os = "macos")]
            map_sender,
        )
    }

    fn ioctl(
        &self,
        ctx: Context,
        inode: Inode,
        handle: Handle,
        flags: u32,
        cmd: u32,
        arg: u64,
        in_size: u32,
        out_size: u32,
        exit_code: &Arc<AtomicI32>,
    ) -> io::Result<Vec<u8>> {
        // We can't use nix::request_code_none here since it's system-dependent
        // and we need the value from Linux.
        const VIRTIO_IOC_EXIT_CODE_REQ: u32 = 0x7602;

        match cmd {
            VIRTIO_IOC_EXIT_CODE_REQ => {
                // Legacy unauthenticated reports cannot bypass the root server's channel.
                Err(io::Error::from_raw_os_error(libc::ENOTTY))
            }
            _ => self.inner.ioctl(
                ctx, inode, handle, flags, cmd, arg, in_size, out_size, exit_code,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{filesystem::root_context, null_fs::NullFs};
    use super::*;

    fn persistent_file() -> VirtualDirEntry {
        VirtualDirEntry {
            name: c"file".to_owned(),
            entry: VirtualEntry {
                mode: 0o444,
                one_shot: false,
                content: VirtualEntryContent::File { data: Arc::from([]) },
            },
        }
    }

    #[rstest::rstest]
    #[case::persistent(c"file", true)]
    #[case::backing_miss(c"absent", false)]
    fn lookup_and_ordinary_release_do_not_need_virtual_name_write_access(
        #[case] name: &CStr,
        #[case] found: bool,
    ) {
        let fs = AugmentFs::new(NullFs, &InodeAllocator::new(), vec![persistent_file()]);
        let names = fs.name_to_inode.read().unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let fs = &fs;
            scope.spawn(move || {
                let ctx = root_context();
                let lookup = fs.lookup(ctx, fuse::ROOT_ID, name);
                let release = fs.release(ctx, fuse::ROOT_ID, 0, 0, false, false, None);
                send.send((lookup, release)).unwrap();
            });
            let result = recv.recv_timeout(Duration::from_secs(2));
            drop(names);
            let (lookup, release) = result.unwrap();
            if found {
                assert_eq!(lookup.unwrap().entry_timeout, VIRTUAL_TIMEOUT);
            } else {
                assert_eq!(lookup.err().unwrap().raw_os_error(), Some(libc::ENOENT));
            }
            assert_eq!(
                release.unwrap_err().raw_os_error(),
                Some(bindings::LINUX_ENOSYS)
            );
        });
    }

    #[rstest::rstest]
    fn equal_names_under_different_parents_roundtrip_through_snapshot() {
        let fixture = || {
            AugmentFs::new(
                NullFs,
                &InodeAllocator::new(),
                vec![
                    persistent_file(),
                    VirtualDirEntry {
                        name: c"dir".to_owned(),
                        entry: VirtualEntry {
                            mode: 0o555,
                            one_shot: false,
                            content: VirtualEntryContent::Dir {
                                children: vec![persistent_file()],
                            },
                        },
                    },
                ],
            )
        };
        let fs = fixture();
        let ctx = root_context();
        let outer = fs.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode;
        let parent = fs.lookup(ctx, fuse::ROOT_ID, c"dir").unwrap().inode;
        let inner = fs.lookup(ctx, parent, c"file").unwrap().inode;
        assert_ne!(outer, inner);
        let restored = fixture();
        restored.restore_state(&fs.capture_state().unwrap()).unwrap();
        assert_eq!(restored.lookup(ctx, fuse::ROOT_ID, c"file").unwrap().inode, outer);
        let children = restored.synthetic_entries(parent);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0, b"file");
        assert_eq!(children[0].1.inode, inner);
    }
}
