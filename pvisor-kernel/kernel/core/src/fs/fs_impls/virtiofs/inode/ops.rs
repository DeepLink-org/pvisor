// SPDX-License-Identifier: MPL-2.0

//! Methods and constructors for `VirtioFsInode`.

#![short_vis_path::add(virtiofs)]

use core::time::Duration;

use aster_fuse::{
    EntryReply, FuseAttrReply, FuseDirEntry, FuseFileHandle, FuseOpenFlags, GetattrFlags, ReadReq,
    ReleaseFlags, ReleaseKind, SetattrReq, SetattrValid, WriteFlags, WriteReq,
    ops::{
        getattr::{GetattrOperation, GetattrReq},
        init::FuseInitFlags2,
        open::{OpenOperation, OpenReq, OpendirOperation},
        release::ReleaseOptions,
        setattr::SetattrOperation,
    },
};
use aster_virtio::device::filesystem::device::AttrVersion;
use ostd::mm::{VmIo, io::util::HasVmReaderWriter};

use super::{
    super::{
        dir::VirtioFsDir,
        file::{CachePolicy, LazyReadOnlyFile, VirtioFsFile},
        open_handle::VirtioFsOpenHandle,
    },
    InodeInner, TimeField, VirtioFsInode, WriteOffset,
    metadata::{StaleAttrAction, metadata_from_attr},
};
use crate::{
    fs::{
        file::{AccessMode, PerOpenFileOps, StatusFlags},
        utils::DirentVisitor,
        vfs::inode::Metadata,
    },
    prelude::*,
    time::clocks::MonotonicCoarseClock,
    util::read_segments,
};

const MAX_READDIR_BYTES: usize = 32 * 1024;
type OpenedHandle = (
    Arc<VirtioFsOpenHandle>,
    Option<(u32, usize)>,
    Option<FuseAttrReply>,
);

pub(in virtiofs) fn read_cached(
    pages: &crate::vm::page_cache::PageCache,
    size: usize,
    offset: usize,
    writers: &mut [VmWriter],
) -> Result<usize> {
    read_segments(writers, |done, writer| {
        let start = offset + done;
        let len = writer.avail().min(size.saturating_sub(start));
        if len == 0 {
            return Ok(0);
        }
        let mut dst = writer.clone_exclusive();
        dst.limit(len);
        let result = pages.read(start, &mut dst);
        let copied = len - dst.avail();
        if copied == 0 {
            result?;
        }
        writer.skip(copied);
        Ok(copied)
    })
}

impl VirtioFsInode {
    /// Reads file data through the page cache.
    pub(in virtiofs) fn cached_read_at(
        &self,
        offset: usize,
        writers: &mut [VmWriter],
        fh: FuseFileHandle,
    ) -> Result<usize> {
        self.revalidate_attr(Some(fh))?;

        let mut inner = self.inner.read();
        if inner.page_cache().is_none() {
            drop(inner);
            self.ensure_page_cache(&mut self.inner.write())?;
            inner = self.inner.read();
        }
        let page_cache = inner.page_cache().unwrap();
        read_cached(page_cache, self.size(), offset, writers)
    }

    /// Reads file data directly from the server.
    pub(in virtiofs) fn direct_read_at(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let _inner = self.inner.read();
        let read_len = writer.avail();

        if read_len == 0 {
            return Ok(0);
        }

        // FIXME: A direct read must observe writes already staged in the page cache.
        // With the current write-through policy, this usually has no dirty pages to
        // submit, but it is still required for future write-back semantics.

        let fs = self.fs_ref();
        let data_buf = fs.session().alloc_read_buf(read_len)?;

        let copied = fs.session().read(
            self.nodeid(),
            ReadReq::new(fh, offset as u64, read_len as u32, flags),
            data_buf.clone(),
        )?;

        let mut segment_reader = data_buf.reader()?;
        segment_reader.limit(copied);
        segment_reader
            .read_fallible(writer)
            .map_err(|(err, _)| Error::from(err))?;

        Ok(copied)
    }

    /// Write the caller's exact range unless external VMO users require page writeback.
    pub(in virtiofs) fn cached_write_at(
        &self,
        write_offset: WriteOffset,
        reader: &mut VmReader,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let write_len = reader.remain();
        if write_len == 0 {
            return Ok(0);
        }

        let mut inner = self.inner.write();
        let Some(page_cache) = inner.writeback_cache() else {
            return self.direct_write_locked(&mut inner, write_offset, reader, fh, flags);
        };
        let offset = self.resolve_write_offset(write_offset);
        let requested_end = offset
            .checked_add(write_len)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "virtiofs write size overflow"))?;

        let old_size = self.size();
        if requested_end > old_size {
            // Extend the visible EOF before growing the page cache.
            self.set_size(requested_end);
            page_cache
                .resize(requested_end, old_size)
                .expect("expanding the page cache should not fail");
        }

        let mut write_through_page_cache = || -> Result<()> {
            page_cache.write(offset, reader).map_err(Error::from)?;
            page_cache.flush_range(offset..requested_end)
        };

        if let Err(err) = write_through_page_cache() {
            if requested_end > old_size {
                // Roll back in truncate order: shrink the page cache before
                // restoring the old visible EOF.
                page_cache.resize(old_size, requested_end)?;
                self.set_size(old_size);
            }
            return Err(err);
        }

        let new_size = self.size().max(requested_end);
        let attr_version = self.fs_ref().session().bump_attr_version();

        inner.commit_local_write(new_size, attr_version);

        Ok(write_len)
    }

    /// Writes file data directly to the server.
    pub(in virtiofs) fn direct_write_at(
        &self,
        write_offset: WriteOffset,
        reader: &mut VmReader,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let mut inner = self.inner.write();
        self.direct_write_locked(&mut inner, write_offset, reader, fh, flags)
    }

    fn direct_write_locked(
        &self,
        inner: &mut InodeInner,
        write_offset: WriteOffset,
        reader: &mut VmReader,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let write_len = reader.remain();
        let offset = self.resolve_write_offset(write_offset);
        let write_end = offset
            .checked_add(write_len)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "virtiofs write size overflow"))?;

        if let Some(cache) = &inner.page_cache {
            cache.invalidate(offset..write_end)?;
        }

        let written = self.do_direct_write(offset, reader, fh, flags)?;
        if written == 0 {
            return Ok(0);
        }

        let new_size = offset
            .checked_add(written)
            .ok_or_else(|| Error::with_message(Errno::EOVERFLOW, "virtiofs write size overflow"))?;

        let old_size = self.size();
        let new_size = old_size.max(new_size);
        if new_size > old_size
            && let Some(cache) = inner.page_cache_mut()
        {
            cache.resize_from_backing(new_size, old_size)?;
        }
        let attr_version = self.fs_ref().session().bump_attr_version();
        inner.commit_local_write(new_size, attr_version);
        self.set_size(new_size);

        Ok(written)
    }

    fn resolve_write_offset(&self, write_offset: WriteOffset) -> usize {
        match write_offset {
            WriteOffset::Absolute(offset) => offset,
            WriteOffset::Append => self.size(),
        }
    }

    fn open_handle(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
        release_flags: ReleaseFlags,
        opener: Option<(u32, u32, u32)>,
        request_attributes: bool,
    ) -> Result<OpenedHandle> {
        let fs = self.fs_ref();
        let flags = access_mode as u32 | status_flags.bits();
        let extended = fs
            .session()
            .negotiated_flags2()
            .contains(FuseInitFlags2::PVISOR_DATA_OBJECT);
        let operation = OpenOperation::new(OpenReq::new(flags), extended);
        let request_attributes = request_attributes
            && access_mode == AccessMode::O_RDONLY
            && extended
            && fs
                .session()
                .negotiated_flags2()
                .contains(FuseInitFlags2::PVISOR_OPEN_ATTR);
        let operation = if request_attributes {
            operation.with_attributes()
        } else {
            operation
        };
        let (open_out, size, attributes) = if let Some(credentials) = opener {
            fs.session()
                .open_as(self.nodeid(), operation, credentials)?
        } else {
            fs.session().do_fuse_op(self.nodeid(), operation)?
        };
        let handle = VirtioFsOpenHandle::new(
            open_out.fh(),
            self.nodeid(),
            access_mode,
            status_flags,
            open_out.open_flags(),
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::File, release_flags),
        );
        let object = open_out.data_object(size)?;
        if attributes.is_some() && (!request_attributes || object.is_some()) {
            return_errno_with_message!(Errno::EIO, "unexpected attributes on open");
        }
        if object.is_some()
            && (access_mode != AccessMode::O_RDONLY
                || status_flags.intersects(StatusFlags::O_DIRECT | StatusFlags::O_PATH))
        {
            return_errno_with_message!(Errno::EIO, "unexpected immutable object on open");
        }
        Ok((handle, object, attributes))
    }

    pub(super) fn open_transient_handle(
        &self,
        access_mode: AccessMode,
    ) -> Result<Arc<VirtioFsOpenHandle>> {
        self.open_handle(
            access_mode,
            StatusFlags::empty(),
            ReleaseFlags::empty(),
            None,
            false,
        )
        .map(|(handle, _, _)| handle)
    }

    fn do_direct_write(
        &self,
        offset: usize,
        reader: &mut VmReader,
        fh: FuseFileHandle,
        flags: u32,
    ) -> Result<usize> {
        let fs = self.fs_ref();
        let max_write = fs.session().max_write() as usize;
        let mut total_written = 0usize;

        // `FUSE_WRITE` replies carry the accepted byte count. Submit and wait
        // for one chunk at a time. Once any bytes are accepted, a later error
        // is reported as a successful partial write.
        while reader.has_remain() {
            let write_size = reader.remain().min(max_write);
            let data_buf = match fs.session().alloc_write_buf(write_size) {
                Ok(data_buf) => data_buf,
                Err(_) if total_written > 0 => return Ok(total_written),
                Err(err) => return Err(err.into()),
            };

            let mut segment_writer = data_buf.writer().unwrap();
            let mut request_reader = reader.clone();
            request_reader.limit(write_size);
            if let Err((err, _)) = segment_writer.write_fallible(&mut request_reader) {
                if total_written > 0 {
                    return Ok(total_written);
                }

                return Err(err.into());
            }

            let request_offset = match offset.checked_add(total_written) {
                Some(request_offset) => request_offset,
                None if total_written > 0 => return Ok(total_written),
                None => {
                    return Err(Error::with_message(
                        Errno::EOVERFLOW,
                        "virtiofs write offset overflow",
                    ));
                }
            };
            let ret = fs
                .session()
                .write(
                    self.nodeid(),
                    WriteReq::new(
                        fh,
                        request_offset as u64,
                        write_size as u32,
                        flags,
                        WriteFlags::empty(),
                    ),
                    data_buf,
                )
                .map_err(Error::from);

            let written = match ret {
                Ok(written) => written,
                Err(_) if total_written > 0 => return Ok(total_written),
                Err(err) => return Err(err),
            };

            if written > write_size {
                if total_written > 0 {
                    return Ok(total_written);
                }

                return_errno_with_message!(Errno::EIO, "virtiofs write response is too large");
            }
            if written == 0 {
                break;
            }

            let Some(new_total_written) = total_written.checked_add(written) else {
                return Ok(total_written);
            };
            reader.skip(written);
            total_written = new_total_written;
            if written < write_size {
                break;
            }
        }

        Ok(total_written)
    }

    pub(super) fn open_file(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let inode = self
            .weak_self
            .upgrade()
            .ok_or_else(|| Error::with_message(Errno::EIO, "virtiofs inode is unavailable"))?;
        let opener = if access_mode == AccessMode::O_RDONLY && status_flags.is_empty() {
            self.fs_ref().session().immutable_open_credentials()
        } else {
            None
        };
        if let Some(credentials) = opener
            && *self.immutable_open_proof.lock() == Some(credentials)
        {
            return Ok(Box::new(LazyReadOnlyFile::new(inode, credentials)));
        }
        let file = self.open_bound(inode, access_mode, status_flags, None)?;
        if let Some(credentials) = opener
            && file.supports_lazy_open()
        {
            *self.immutable_open_proof.lock() = Some(credentials);
        }
        Ok(Box::new(file))
    }

    pub(in virtiofs) fn bind_readonly(
        self: &Arc<Self>,
        opener: (u32, u32, u32),
    ) -> Result<VirtioFsFile> {
        self.open_bound(
            self.clone(),
            AccessMode::O_RDONLY,
            StatusFlags::empty(),
            Some(opener),
        )
    }

    fn open_bound(
        &self,
        inode: Arc<Self>,
        access_mode: AccessMode,
        status_flags: StatusFlags,
        opener: Option<(u32, u32, u32)>,
    ) -> Result<VirtioFsFile> {
        let attr_version = self.fs_ref().session().snapshot_attr_version();
        let (open_handle, receipt, attributes) = self.open_handle(
            access_mode,
            status_flags,
            ReleaseFlags::RELEASE_FLUSH,
            opener,
            true,
        )?;
        if let Some(receipt) = receipt {
            let fs = self.fs_ref();
            let object = fs
                .lower_objects()
                .lock()
                .bind(receipt, fs.session(), &open_handle)?;
            return Ok(VirtioFsFile::new(
                inode,
                open_handle,
                CachePolicy::Lower(object),
            ));
        }
        let cache_policy = if !status_flags.contains(StatusFlags::O_DIRECT)
            && !open_handle
                .open_flags()
                .contains(FuseOpenFlags::FOPEN_DIRECT_IO)
        {
            CachePolicy::Cached
        } else {
            CachePolicy::Direct
        };
        if !open_handle
            .open_flags()
            .contains(FuseOpenFlags::FOPEN_KEEP_CACHE)
        {
            self.invalidate_whole_page_cache()?;
            if self
                .fs_ref()
                .session()
                .negotiated_flags2()
                .contains(FuseInitFlags2::PVISOR_DATA_OBJECT)
            {
                let accepted = match attributes {
                    Some(attrs) => self
                        .commit_attr_reply(attrs, attr_version, StaleAttrAction::Open)?
                        .is_some(),
                    None => false,
                };
                if !accepted {
                    // Fallback OPEN can bind a different layer before the lookup TTL expires.
                    self.refresh_attr(Some(open_handle.fh()))?;
                }
            }
        }

        // Cache the open handle for later page cache I/O.
        if matches!(cache_policy, CachePolicy::Cached) {
            self.open_handles.insert(&open_handle);
        }

        Ok(VirtioFsFile::new(inode, open_handle, cache_policy))
    }

    pub(super) fn open_directory(
        &self,
        access_mode: AccessMode,
        status_flags: StatusFlags,
    ) -> Result<Box<dyn PerOpenFileOps>> {
        let inode = self
            .weak_self
            .upgrade()
            .ok_or_else(|| Error::with_message(Errno::EIO, "virtiofs inode is unavailable"))?;
        let fs = self.fs_ref();

        let open_out = fs
            .session()
            .do_fuse_op(self.nodeid(), OpendirOperation::new(OpenReq::new(0)))?;
        let open_handle = VirtioFsOpenHandle::new(
            open_out.fh(),
            self.nodeid(),
            access_mode,
            status_flags,
            open_out.open_flags(),
            self.fs.clone(),
            ReleaseOptions::new(ReleaseKind::Directory, ReleaseFlags::empty()),
        );

        Ok(Box::new(VirtioFsDir::new(inode, open_handle)))
    }

    /// Commits an `EntryReply` reply for this cached inode.
    ///
    /// `EntryReply` replies carry both attributes and one new lookup reference.
    /// Updating the two together keeps the client-side `nlookup` mirror in sync
    /// with the server-side count.
    pub(super) fn commit_entry_reply(
        &self,
        entry_reply: &EntryReply,
        request_attr_version: AttrVersion,
        stale_action: StaleAttrAction,
    ) -> Result<Option<Metadata>> {
        debug_assert_eq!(entry_reply.nodeid(), self.nodeid());
        self.lookup_count.acquire();

        self.commit_attr_reply(
            FuseAttrReply::from(entry_reply),
            request_attr_version,
            stale_action,
        )
    }

    /// Reads directory entries and expires this directory's attribute cache.
    ///
    /// `READDIR` does not return a complete attribute reply for the directory,
    /// but successful directory reads may observe server-side changes. Expiring
    /// attributes forces later metadata-sensitive operations to revalidate.
    pub(in virtiofs) fn readdir(
        &self,
        fh: FuseFileHandle,
        offset: usize,
        flags: u32,
        visitor: &mut dyn DirentVisitor,
    ) -> Result<usize> {
        let fs = self.fs_ref();
        let session = fs.session();
        let size = visitor
            .remaining_bytes()
            .unwrap_or(PAGE_SIZE)
            .clamp(PAGE_SIZE, MAX_READDIR_BYTES);
        let (data_buf, size) = match session.alloc_read_buf(size) {
            Ok(buf) => (buf, size),
            Err(_) if size > PAGE_SIZE => (session.alloc_read_buf(PAGE_SIZE)?, PAGE_SIZE),
            Err(err) => return Err(err.into()),
        };
        let entries: Vec<FuseDirEntry> = session.readdir(
            self.nodeid(),
            ReadReq::new(fh, offset as u64, size as u32, flags),
            data_buf,
        )?;

        let offset_read = {
            let try_readdir_fn = |offset: &mut usize,
                                  visitor: &mut dyn DirentVisitor|
             -> Result<()> {
                for entry in &entries {
                    let next_offset = entry.offset().get() as usize;
                    visitor.visit(entry.name(), entry.ino(), entry.type_().into(), next_offset)?;
                    *offset = next_offset;
                }

                Ok(())
            };

            let mut iterate_offset = offset;
            match try_readdir_fn(&mut iterate_offset, visitor) {
                Err(e) if iterate_offset == offset => Err(e),
                // FIXME: FUSE directory offsets are opaque cookies, but this
                // path currently treats them as linear values that can be
                // subtracted to produce a cursor delta.
                _ => Ok(iterate_offset - offset),
            }?
        };

        self.expire_attr_cache();

        Ok(offset_read)
    }

    /// Sets one inode timestamp through `SETATTR`.
    ///
    /// Calls this from VFS timestamp setters whose trait signature cannot
    /// return an error. Failures are logged and the cached metadata is left to be
    /// repaired by a later revalidation.
    pub(super) fn set_time(&self, field: TimeField, time: Duration) {
        let setattr_req = match field {
            TimeField::Access => SetattrReq::new(SetattrValid::empty())
                .set_atime(time.as_secs(), time.subsec_nanos()),
            TimeField::Modify => SetattrReq::new(SetattrValid::empty())
                .set_mtime(time.as_secs(), time.subsec_nanos()),
            TimeField::Change => SetattrReq::new(SetattrValid::empty())
                .set_ctime(time.as_secs(), time.subsec_nanos()),
        };
        if let Err(err) = self.setattr(setattr_req) {
            warn!(
                "virtiofs set_time failed for inode {}: {:?}",
                self.nodeid().as_u64(),
                err
            );
        }
    }

    /// Applies a FUSE `SETATTR` request and commits its returned attributes.
    ///
    /// If the reply loses the attr-version race, only fields selected by the
    /// request's `SetattrValid` mask remain safe to merge into cached metadata.
    pub(super) fn setattr(&self, setattr_req: SetattrReq) -> Result<()> {
        let fs = self.fs_ref();
        let request_attr_version = fs.session().snapshot_attr_version();
        let valid = setattr_req.valid();
        let attr_reply = fs
            .session()
            .do_fuse_op(self.nodeid(), SetattrOperation::new(setattr_req))?;

        self.commit_attr_reply(
            attr_reply,
            request_attr_version,
            StaleAttrAction::MergeSetattr(valid),
        )?;

        Ok(())
    }

    /// Revalidates a cached directory entry with `LOOKUP`.
    ///
    /// The entry TTL and attribute TTL are independent caches. A successful
    /// revalidation refreshes the dentry deadline and commits the returned
    /// attributes as an observation, so a stale attribute reply is discarded.
    pub(super) fn revalidate_lookup(
        &self,
        parent_nodeid: aster_fuse::FuseNodeId,
        name: &str,
    ) -> Result<Option<Metadata>> {
        let now = MonotonicCoarseClock::get().read_time();
        if now < *self.entry_valid_until.lock() {
            return Ok(None);
        }

        let old_nodeid = self.nodeid();
        let fs = self.fs_ref();
        if let Some(attr) =
            fs.dir_index()
                .observe(parent_nodeid, name, old_nodeid, self.generation())
        {
            return Ok(Some(metadata_from_attr(attr, fs.container_device_id())));
        }
        let (lookup_reply, request_attr_version) = fs.dir_index().lookup(parent_nodeid, name)?;

        if lookup_reply.nodeid() != old_nodeid || lookup_reply.generation() != self.generation() {
            if let Err(err) = fs.session().forget(lookup_reply.nodeid(), 1) {
                warn!(
                    "virtiofs forget failed for stale lookup inode {}: {:?}",
                    lookup_reply.nodeid().as_u64(),
                    err
                );
            }
            return_errno_with_message!(Errno::ESTALE, "virtiofs stale dentry after revalidate");
        }

        self.update_from_entry_reply(&lookup_reply, request_attr_version)
    }

    /// A pinned lower handle's attributes must not be committed to the merged inode.
    pub(in virtiofs) fn handle_metadata(&self, fh: FuseFileHandle) -> Result<Metadata> {
        let fs = self.fs_ref();
        let reply = fs.session().do_fuse_op(
            self.nodeid(),
            GetattrOperation::new(GetattrReq::new(GetattrFlags::GETATTR_FH, fh)),
        )?;
        Ok(metadata_from_attr(reply.attr(), fs.container_device_id()))
    }

    /// Refreshes cached attributes when their server TTL has expired.
    ///
    /// Calls this before operations that depend on a current size or on
    /// page-cache coherency, such as reads, `O_APPEND` writes, and `SEEK_END`.
    /// It is a cheap no-op while the cached attributes are still valid. When a
    /// refresh is needed, the supplied FUSE file handle is passed to `GETATTR`
    /// so the server may return handle-specific attributes.
    pub(in virtiofs) fn revalidate_attr(&self, fh: Option<FuseFileHandle>) -> Result<()> {
        let now = MonotonicCoarseClock::get().read_time();
        if self.inner.read().is_attr_valid(now) {
            return Ok(());
        }

        self.refresh_attr(fh)
    }

    fn refresh_attr(&self, fh: Option<FuseFileHandle>) -> Result<()> {
        let fs = self.fs_ref();
        let request_attr_version = fs.session().snapshot_attr_version();
        let getattr_req = match fh {
            Some(fh) => GetattrReq::new(GetattrFlags::GETATTR_FH, fh),
            None => GetattrReq::new(GetattrFlags::empty(), FuseFileHandle::new(0)),
        };
        let attr_reply = fs
            .session()
            .do_fuse_op(self.nodeid(), GetattrOperation::new(getattr_req))?;

        self.commit_attr_reply(attr_reply, request_attr_version, StaleAttrAction::Discard)?;

        Ok(())
    }
}

impl Drop for VirtioFsInode {
    // FUSE forgets must run outside Drop: the session may sleep and
    // may need VFS locks; defer to the work queue.
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            fs.remove_inode_from_cache(self);
            fs.defer_forget(self.nodeid(), self.lookup_count.drain());
        }
    }
}
