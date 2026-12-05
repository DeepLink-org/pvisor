// SPDX-License-Identifier: MPL-2.0

//! Open regular-file handles for `virtiofs`.

use aster_fuse::{FsyncFlags, FuseFileHandle, FuseOpenFlags, ops::init::FuseInitFlags2};
use ostd::warn;
use spin::Once;

use super::{
    data_object::LowerObject,
    inode::{VirtioFsInode, WriteOffset},
    open_handle::VirtioFsOpenHandle,
};
use crate::{
    events::IoEvents,
    fs::{
        file::{MappableObject, PerOpenFileOps, StatusFlags, SyncMode},
        vfs::inode::{FileOps, Inode},
    },
    prelude::*,
    process::signal::{PollHandle, Pollable},
    thread::work_queue::{self, WorkPriority},
    util::read_segments,
    vm::vmar::FileMmapRequest,
};

/// A per-open file object backed by a FUSE file handle.
///
/// Each instance owns one server-issued `fh` returned by `FUSE_OPEN`. Read,
/// write, seek, and release requests carry this handle, while access rights
/// are inherited from the VFS open path that created the object.
///
/// The handle also records whether I/O should use the page cache or bypass it,
/// according to the flags returned by the server.
pub(super) struct VirtioFsFile {
    inode: Arc<VirtioFsInode>,
    open_handle: Arc<VirtioFsOpenHandle>,
    cache_policy: CachePolicy,
}

impl VirtioFsFile {
    pub(super) fn supports_lazy_open(&self) -> bool {
        matches!(self.cache_policy, CachePolicy::Cached)
            && (self.open_handle.open_flags()
                - (FuseOpenFlags::FOPEN_KEEP_CACHE | FuseOpenFlags::FOPEN_NOFLUSH))
                .is_empty()
    }

    pub(super) fn lower_handle(&self) -> Option<FuseFileHandle> {
        matches!(self.cache_policy, CachePolicy::Lower(_)).then(|| self.open_handle.fh())
    }

    pub(super) fn new(
        inode: Arc<VirtioFsInode>,
        open_handle: Arc<VirtioFsOpenHandle>,
        cache_policy: CachePolicy,
    ) -> Self {
        Self {
            inode,
            open_handle,
            cache_policy,
        }
    }
}

impl Drop for VirtioFsFile {
    fn drop(&mut self) {
        match core::mem::replace(&mut self.cache_policy, CachePolicy::Direct) {
            CachePolicy::Lower(object) => {
                self.inode.fs_ref().lower_objects().lock().release(object);
                return;
            }
            CachePolicy::Direct => return,
            CachePolicy::Cached => (),
        }

        let fs = self.inode.fs_ref();
        let inode = self.inode.clone();
        let open_handle = self.open_handle.clone();
        let keep_cache = open_handle
            .open_flags()
            .contains(FuseOpenFlags::FOPEN_KEEP_CACHE);

        work_queue::submit_work_func(
            move || {
                // Keep the filesystem alive until the deferred flush completes.
                let _fs_guard = &fs;
                let result = if keep_cache {
                    inode.sync(SyncMode::Data)
                } else {
                    inode.invalidate_whole_page_cache()
                };
                if let Err(err) = result {
                    warn!(
                        "virtiofs flush before release failed for inode {:?}: {:?}",
                        inode.nodeid(),
                        err
                    );
                }

                // Keep the handle alive through writeback and eviction.
                let _ = &open_handle;
            },
            WorkPriority::Normal,
        );
    }
}

impl Pollable for VirtioFsFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        let events = IoEvents::IN | IoEvents::OUT;
        events & mask
    }
}

impl FileOps for VirtioFsFile {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        self.read_vectored_at(offset, core::slice::from_mut(writer), status_flags)
    }

    fn read_vectored_at(
        &self,
        offset: usize,
        writers: &mut [VmWriter],
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let fh = self.open_handle.fh();
        if !status_flags.contains(StatusFlags::O_DIRECT) {
            match &self.cache_policy {
                CachePolicy::Lower(object) => return object.read_at(offset, writers),
                CachePolicy::Cached => return self.inode.cached_read_at(offset, writers, fh),
                CachePolicy::Direct => (),
            }
        }
        let file_flags = self.open_handle.access_mode() as u32 | status_flags.bits();
        read_segments(writers, |done, writer| {
            self.inode
                .direct_read_at(offset + done, writer, fh, file_flags)
        })
    }

    fn write_at(
        &self,
        offset: usize,
        reader: &mut VmReader,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        let fh = self.open_handle.fh();
        let file_flags = self.open_handle.access_mode() as u32 | status_flags.bits();

        let write_offset = if status_flags.contains(StatusFlags::O_APPEND) {
            self.inode.revalidate_attr(Some(fh))?;
            WriteOffset::Append
        } else {
            WriteOffset::Absolute(offset)
        };

        // FIXME: Cached writeback currently submits whole-page writes with the
        // original open flags. With `O_APPEND`, the server may append cached
        // bytes that precede the user write. Keep append writes on the direct
        // path until writeback can issue precise positional ranges without
        // append semantics.
        if matches!(self.cache_policy, CachePolicy::Cached)
            && !status_flags.intersects(StatusFlags::O_APPEND | StatusFlags::O_DIRECT)
        {
            self.inode
                .cached_write_at(write_offset, reader, fh, file_flags)
        } else {
            self.inode
                .direct_write_at(write_offset, reader, fh, file_flags)
        }
    }
}

impl PerOpenFileOps for VirtioFsFile {
    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        if let CachePolicy::Lower(object) = &self.cache_policy {
            return Ok(MappableObject::ImmutableFile(object.pages.as_vmo().clone()));
        }
        // `FuseOpenFlags::FOPEN_DIRECT_IO` permits private mappings. Shared
        // mappings additionally require `FuseInitFlags2::DIRECT_IO_ALLOW_MMAP`
        // to have been negotiated.
        let is_mmap_allowed = !self
            .open_handle
            .open_flags()
            .contains(FuseOpenFlags::FOPEN_DIRECT_IO)
            || !request.is_shared()
            || self
                .inode
                .fs_ref()
                .session()
                .negotiated_flags2()
                .contains(FuseInitFlags2::DIRECT_IO_ALLOW_MMAP);

        if !is_mmap_allowed {
            return_errno_with_message!(Errno::ENODEV, "the file is not mappable");
        }

        Ok(MappableObject::Vmo(self.inode.expose_page_cache()?))
    }

    fn check_seekable(&self) -> Result<()> {
        if self
            .open_handle
            .open_flags()
            .intersects(FuseOpenFlags::FOPEN_STREAM | FuseOpenFlags::FOPEN_NONSEEKABLE)
        {
            return_errno_with_message!(Errno::ESPIPE, "the file is not seekable");
        }
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        if let CachePolicy::Lower(object) = &self.cache_policy {
            return Ok(Some(object.size()));
        }
        // The cached inode size may be stale. Refreshing attributes here keeps
        // `SEEK_END` consistent with the latest file size on the server.
        self.inode.revalidate_attr(Some(self.open_handle.fh()))?;

        Ok(Some(self.inode.size()))
    }

    fn sync(&self, mode: SyncMode) -> Result<()> {
        if !matches!(self.cache_policy, CachePolicy::Lower(_)) {
            self.inode.sync(mode)?;
        }

        let fsync_flags = match mode {
            SyncMode::Data => FsyncFlags::FDATASYNC,
            SyncMode::Full => FsyncFlags::empty(),
        };

        self.inode.fs_ref().session().fsync(
            self.inode.nodeid(),
            self.open_handle.fh(),
            fsync_flags,
        )?;

        Ok(())
    }
}

/// A previously authorized open of a regular file on an immutable share.
/// The inode stays alive while unbound, retaining its server lookup reference.
pub(super) struct LazyReadOnlyFile {
    inode: Arc<VirtioFsInode>,
    opener: (u32, u32, u32),
    bind_lock: Mutex<()>,
    bound: Once<VirtioFsFile>,
}

impl LazyReadOnlyFile {
    pub(super) fn new(inode: Arc<VirtioFsInode>, opener: (u32, u32, u32)) -> Self {
        Self {
            inode,
            opener,
            bind_lock: Mutex::new(()),
            bound: Once::new(),
        }
    }

    fn bind(&self) -> Result<&VirtioFsFile> {
        if let Some(file) = self.bound.get() {
            return Ok(file);
        }
        let _guard = self.bind_lock.lock();
        if let Some(file) = self.bound.get() {
            return Ok(file);
        }
        // OPEN can sleep; never do it inside the spin::Once initializer.
        let file = self.inode.bind_readonly(self.opener)?;
        Ok(self.bound.call_once(|| file))
    }
}

impl Pollable for LazyReadOnlyFile {
    fn poll(&self, mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        mask & (IoEvents::IN | IoEvents::OUT)
    }
}

impl FileOps for LazyReadOnlyFile {
    fn read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        status_flags: StatusFlags,
    ) -> Result<usize> {
        self.bind()?.read_at(offset, writer, status_flags)
    }

    fn read_vectored_at(
        &self,
        offset: usize,
        writers: &mut [VmWriter],
        status_flags: StatusFlags,
    ) -> Result<usize> {
        self.bind()?.read_vectored_at(offset, writers, status_flags)
    }

    fn write_at(&self, _: usize, _: &mut VmReader, _: StatusFlags) -> Result<usize> {
        return_errno_with_message!(Errno::EBADF, "file is open for reading only");
    }
}

impl PerOpenFileOps for LazyReadOnlyFile {
    fn mappable(&self, request: FileMmapRequest) -> Result<MappableObject<'_>> {
        self.bind()?.mappable(request)
    }

    fn check_seekable(&self) -> Result<()> {
        Ok(())
    }

    fn is_offset_aware(&self) -> bool {
        true
    }

    fn seek_end(&self) -> Result<Option<usize>> {
        self.bind()?.seek_end()
    }

    fn sync(&self, mode: SyncMode) -> Result<()> {
        self.bind()?.sync(mode)
    }
}

/// The virtio-fs file I/O caching policy.
pub(super) enum CachePolicy {
    /// Pages and EOF belong to this OPEN's immutable backing object.
    Lower(Arc<LowerObject>),
    /// I/O goes through the page cache.
    Cached,
    /// I/O bypasses the page cache and hits the FUSE server directly, due to
    /// either `O_DIRECT` or `FOPEN_DIRECT_IO`.
    Direct,
}
