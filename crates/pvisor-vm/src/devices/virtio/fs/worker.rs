#[cfg(target_os = "macos")]
use crate::utils::worker_message::WorkerMessage;
#[cfg(target_os = "macos")]
use crossbeam_channel::Sender;

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
#[cfg(test)]
use std::time::Instant;

use crate::utils::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use crate::utils::eventfd::{EventFd, EFD_NONBLOCK};
use vm_memory::{ByteValued, GuestMemoryMmap};

use super::super::Queue;
use super::augment_fs::AugmentFs;
use super::defs::{HPQ_INDEX, REQ_INDEX};
use super::descriptor_utils::{OwnedDescriptorChain, Reader, Writer};
use super::fuse::{InHeader, Opcode};
use super::fuse::{InitInCompat, OpenIn, OutHeader, ReadIn};
use super::inode_alloc::InodeAllocator;
use super::null_fs::NullFs;
use super::overlay::{Config as OverlayConfig, OverlayFs};
use super::passthrough::{self, PassthroughFs};
use super::read_only::PassthroughFsRo;
use super::server::{reply_error, Server};
use super::virtual_entry::{VirtualDirEntry, VirtualEntry, VirtualEntryContent};
use crate::devices::virtio::{InterruptTransport, VirtioShmRegion};
use crate::env::fs::FsProfile;
#[cfg(test)]
use crate::env::fs::{
    directory_cache_capacity, directory_names_cache_enabled, exclusive_upper_absence_cache_enabled,
    guest_cache_enabled, host_writeback_config, host_writeback_enabled,
    logical_directory_cache_enabled, negative_entry_cache_enabled, object_read_barriers_enabled,
    prepared_copy_up_enabled, readonly_flush_elision_enabled, root_data_cache_enabled,
};
use crate::vmm::vmm_config::fs::{DeferredOverlay, OverlaySource};

mod scheduler;

enum HostReadRequest {
    Read(ReadIn),
    Open(OpenIn),
}

type OverlayServer = Server<AugmentFs<OverlayFs>>;

struct DeferredServer {
    source: DeferredOverlay,
    profile: Arc<FsProfile>,
    dispatch_profile: pvisor_overlay_core::profile::Profile,
    inode_alloc: Arc<InodeAllocator>,
    resolved: OnceLock<Result<Box<OverlayServer>, i32>>,
}

impl DeferredServer {
    fn initialize(&self) -> Result<&OverlayServer, i32> {
        self.resolved
            .get_or_init(|| {
                self.prepare().map_err(|error| {
                    error!("virtio-fs deferred root failed: {error}");
                    libc::EIO
                })
            })
            .as_deref()
            .map_err(|&errno| errno)
    }

    fn prepare(&self) -> io::Result<Box<OverlayServer>> {
        let prepare = self
            .source
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("deferred root already consumed"))?;
        let (config, bytes) = prepare()?;
        let launch = VirtualDirEntry {
            name: std::ffi::CString::new(pvisor_guest::api::CONFIG_PATH.trim_start_matches('/'))
                .expect("launch filename literal"),
            entry: VirtualEntry {
                mode: 0o400,
                one_shot: true,
                content: VirtualEntryContent::File { data: bytes.into() },
            },
        };
        let mut server = overlay_server(
            config,
            &self.inode_alloc,
            &self.profile,
            true,
            false,
            false,
            vec![launch],
        )?;
        server.configure_profile_scope(pvisor_guest::api::DEFERRED_ROOT_TAG);
        server.set_dispatch_profile(self.dispatch_profile.clone());
        Ok(server)
    }

    fn server(&self) -> Result<&OverlayServer, i32> {
        self.resolved
            .get()
            .ok_or(libc::EIO)?
            .as_deref()
            .map_err(|&errno| errno)
    }
}

fn owned_error(header: InHeader, errno: i32) -> Vec<u8> {
    OutHeader {
        len: std::mem::size_of::<OutHeader>() as u32,
        error: -errno,
        unique: header.unique,
    }
    .as_slice()
    .to_vec()
}

enum FsServer {
    ReadWrite(Server<AugmentFs<PassthroughFs>>),
    ReadOnly(Server<AugmentFs<PassthroughFsRo>>),
    Null(Server<AugmentFs<NullFs>>),
    Overlay(Box<OverlayServer>),
    Deferred(Box<DeferredServer>),
}

impl FsServer {
    fn configure_profile_scope(&mut self, scope: &str) {
        match self {
            Self::ReadWrite(server) => server.configure_profile_scope(scope),
            Self::ReadOnly(server) => server.configure_profile_scope(scope),
            Self::Null(server) => server.configure_profile_scope(scope),
            Self::Overlay(server) => server.configure_profile_scope(scope),
            Self::Deferred(_) => {}
        }
    }

    fn dispatch_profile(&self) -> pvisor_overlay_core::profile::Profile {
        match self {
            Self::ReadWrite(server) => server.dispatch_profile(),
            Self::ReadOnly(server) => server.dispatch_profile(),
            Self::Null(server) => server.dispatch_profile(),
            Self::Overlay(server) => server.dispatch_profile(),
            Self::Deferred(server) => server.dispatch_profile.clone(),
        }
    }

    fn owned_open(&self, header: InHeader, arg: OpenIn) -> Vec<u8> {
        match self {
            Self::ReadWrite(s) => s.owned_open(header, arg),
            Self::ReadOnly(s) => s.owned_open(header, arg),
            Self::Null(s) => s.owned_open(header, arg),
            Self::Overlay(s) => s.owned_open(header, arg),
            Self::Deferred(s) => s.server().map_or_else(
                |errno| owned_error(header, errno),
                |server| server.owned_open(header, arg),
            ),
        }
    }
    fn owned_read(&self, header: InHeader, arg: ReadIn) -> Vec<u8> {
        match self {
            Self::ReadWrite(s) => s.owned_read(header, arg),
            Self::ReadOnly(s) => s.owned_read(header, arg),
            Self::Null(s) => s.owned_read(header, arg),
            Self::Overlay(s) => s.owned_read(header, arg),
            Self::Deferred(s) => s.server().map_or_else(
                |errno| owned_error(header, errno),
                |server| server.owned_read(header, arg),
            ),
        }
    }
    fn handle_message(
        &self,
        r: (InHeader, Reader),
        w: Writer,
        allow_idmap: bool,
        shm_region: &Option<VirtioShmRegion>,
        exit_code: &Arc<AtomicI32>,
        #[cfg(target_os = "macos")] map_sender: &Option<Sender<WorkerMessage>>,
    ) -> super::Result<usize> {
        match self {
            FsServer::ReadWrite(s) => s.handle_message(
                r,
                w,
                allow_idmap,
                shm_region,
                exit_code,
                #[cfg(target_os = "macos")]
                map_sender,
            ),
            FsServer::ReadOnly(s) => s.handle_message(
                r,
                w,
                allow_idmap,
                shm_region,
                exit_code,
                #[cfg(target_os = "macos")]
                map_sender,
            ),
            FsServer::Null(s) => s.handle_message(
                r,
                w,
                allow_idmap,
                shm_region,
                exit_code,
                #[cfg(target_os = "macos")]
                map_sender,
            ),
            FsServer::Overlay(s) => s.handle_message(
                r,
                w,
                allow_idmap,
                shm_region,
                exit_code,
                #[cfg(target_os = "macos")]
                map_sender,
            ),
            FsServer::Deferred(s) => {
                let opcode = r.0.opcode;
                let server = if opcode == Opcode::Init as u32 {
                    match r.1.clone().read_obj::<InitInCompat>() {
                        Ok(_) => s.initialize(),
                        Err(_) => Err(libc::EINVAL),
                    }
                } else {
                    s.server()
                };
                match server {
                    Ok(server) => server.handle_message(
                        r,
                        w,
                        allow_idmap,
                        shm_region,
                        exit_code,
                        #[cfg(target_os = "macos")]
                        map_sender,
                    ),
                    Err(_)
                        if opcode == Opcode::Forget as u32
                            || opcode == Opcode::BatchForget as u32 =>
                    {
                        Ok(0)
                    }
                    Err(errno) => reply_error(io::Error::from_raw_os_error(errno), r.0.unique, w),
                }
            }
        }
    }
}

pub struct FsWorker {
    queues: Vec<Queue>,
    queue_evts: Vec<Arc<EventFd>>,
    interrupt: InterruptTransport,
    execution: Arc<Execution>,
    dispatch_profile: pvisor_overlay_core::profile::Profile,
    inode_alloc: Arc<InodeAllocator>,
    inline_dispatch: Option<InlineDispatch>,
    stop_fd: EventFd,
}

pub(super) use scheduler::InlineDispatch;

/// Shared execution state, never virtqueue indices. The session guard also
/// protects INIT/DESTROY against a driver issuing overlapping control requests.
struct Execution {
    mem: GuestMemoryMmap,
    server: FsServer,
    session: RwLock<()>,
    allow_idmap: bool,
    shm_region: Option<VirtioShmRegion>,
    exit_code: Arc<AtomicI32>,
    #[cfg(target_os = "macos")]
    map_sender: Option<Sender<WorkerMessage>>,
}

impl Execution {
    fn handle(&self, request: &Request) -> usize {
        let decoded = request
            .buffers
            // The owner captured the header exactly once. Skip its guest bytes
            // without constructing or decoding another header reader.
            .reader_writer_after(&self.mem, std::mem::size_of::<InHeader>());
        match decoded {
            Ok((mut reader, writer)) => {
                if matches!(request.header.opcode, x if x == Opcode::Read as u32 || x == Opcode::Open as u32)
                {
                    if let Some(pending) = crate::devices::virtio::memory_gate::host_read(&self.mem)
                    {
                        let arg = if request.header.opcode == Opcode::Read as u32 {
                            reader.read_obj::<ReadIn>().ok().map(HostReadRequest::Read)
                        } else {
                            reader
                                .read_obj::<OpenIn>()
                                .ok()
                                .filter(|arg| {
                                    !pvisor_overlay_core::service::FilesystemService::is_write_open(
                                        arg.flags as i32,
                                    ) && arg.open_flags & super::fuse::OPEN_KILL_SUIDGID == 0
                                })
                                .map(HostReadRequest::Open)
                        };
                        drop(reader);
                        drop(writer);
                        if let Some(arg) = arg {
                            if request.buffers.detach() {
                                let reply = {
                                    let _session =
                                        self.session.read().expect("FUSE session poisoned");
                                    match arg {
                                        HostReadRequest::Read(arg) => {
                                            self.server.owned_read(request.header, arg)
                                        }
                                        HostReadRequest::Open(arg) => {
                                            self.server.owned_open(request.header, arg)
                                        }
                                    }
                                };
                                drop(pending); // publish wake BEFORE touching/waiting for guest RAM
                                request.buffers.reattach(&self.mem);
                                let Ok((_, mut writer)) =
                                    request.buffers.reader_writer_after(&self.mem, 0)
                                else {
                                    return 0;
                                };
                                use std::io::Write;
                                return if writer.write_all(&reply).is_ok() {
                                    reply.len()
                                } else {
                                    0
                                };
                            }
                        }
                        drop(pending);
                        let Ok((reader, writer)) = request
                            .buffers
                            .reader_writer_after(&self.mem, std::mem::size_of::<InHeader>())
                        else {
                            return 0;
                        };
                        return self.handle_decoded(request.header, reader, writer);
                    }
                }
                self.handle_decoded(request.header, reader, writer)
            }
            Err(error) => {
                error!("invalid filesystem buffers: {error}");
                0
            }
        }
    }

    fn handle_decoded(&self, header: InHeader, reader: Reader, writer: Writer) -> usize {
        let phase_checkpoint = header.opcode == Opcode::Ioctl as u32
            && reader
                .clone()
                .read_obj::<super::fuse::IoctlIn>()
                .is_ok_and(|ioctl| ioctl.cmd == super::server::PROFILE_PHASE_IOCTL);
        let run = || {
            self.server.handle_message(
                (header, reader),
                writer,
                self.allow_idmap,
                &self.shm_region,
                &self.exit_code,
                #[cfg(target_os = "macos")]
                &self.map_sender,
            )
        };
        let result = if header.opcode == Opcode::Init as u32
            || header.opcode == Opcode::Destroy as u32
            || phase_checkpoint
        {
            let _session = self.session.write().expect("FUSE session poisoned");
            run()
        } else {
            let _session = self.session.read().expect("FUSE session poisoned");
            run()
        };
        match result {
            Ok(len) => len,
            Err(error) => {
                error!("error handling filesystem request: {error:?}");
                0
            }
        }
    }
}

// Test pool for descriptor, memory-lease and wakeup regressions.
#[cfg(test)]
fn parallel_candidate(header: &InHeader, body: &Reader) -> bool {
    match header.opcode {
        x if x == Opcode::Read as u32 => body
            .clone()
            .read_obj::<ReadIn>()
            .is_ok_and(|read| read.size >= 64 * 1024),
        x if x == Opcode::Opendir as u32
            || x == Opcode::Readdir as u32
            || x == Opcode::Readdirplus as u32 =>
        {
            true
        }
        _ => false,
    }
}

struct Request {
    queue: usize,
    index: u16,
    header: InHeader,
    buffers: OwnedDescriptorChain,
    #[cfg(test)]
    profile_timestamp: Option<Instant>,
}

#[cfg(test)]
struct Completion {
    // Keep both captured descriptors and the RAM lease until add_used finishes.
    request: Request,
    len: usize,
}

/// A per-device bounded blocking-I/O pool. Completion is asynchronous to the
/// queue owner; the existing pread/pwrite implementation remains zero-copy.
/// No borrowed VolatileSlice or unsafe Send implementation crosses threads.
#[cfg(test)]
struct RequestPool {
    tasks: Option<crossbeam_channel::Sender<Request>>,
    idle_tasks: Option<crossbeam_channel::Sender<Request>>,
    completed: crossbeam_channel::Receiver<Completion>,
    wake: Arc<EventFd>,
    awaiting_wake: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
    in_flight: usize,
    limit: usize,
    profile: pvisor_overlay_core::profile::Profile,
}

#[cfg(test)]
impl RequestPool {
    fn new(
        handle: impl Fn(&Request) -> usize + Send + Sync + 'static,
        workers: usize,
        limit: usize,
        profile: pvisor_overlay_core::profile::Profile,
    ) -> io::Result<Self> {
        if workers == 0 || limit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty filesystem pool",
            ));
        }
        let handle = Arc::new(handle);
        let (tasks, receive) = crossbeam_channel::bounded::<Request>(limit);
        // Keep isolated requests on one warm worker. Bursts still use the
        // shared FIFO; this slot counts against the same in-flight bound.
        let (idle_tasks, idle_receive) = crossbeam_channel::bounded::<Request>(1);
        // Although this channel is unbounded, at most `limit` accepted requests
        // can exist, including queued, executing and unpublished completions.
        let (completed, completions) = crossbeam_channel::unbounded();
        let wake = Arc::new(EventFd::new(EFD_NONBLOCK)?);
        let mut pool = Self {
            tasks: Some(tasks),
            idle_tasks: Some(idle_tasks),
            completed: completions,
            wake,
            awaiting_wake: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            in_flight: 0,
            limit,
            profile,
        };
        for id in 0..workers {
            let receive = receive.clone();
            let idle_receive = idle_receive.clone();
            let completed = completed.clone();
            let wake = pool.wake.clone();
            let awaiting_wake = pool.awaiting_wake.clone();
            let handle = handle.clone();
            let profile = pool.profile.clone();
            pool.threads
                .push(
                    thread::Builder::new()
                        .name(format!("fs io {id}"))
                        .spawn(move || {
                            loop {
                                let received = if id == 0 {
                                    crossbeam_channel::select_biased! {
                                        recv(idle_receive) -> result => result.or_else(|_| receive.recv()),
                                        recv(receive) -> result => result,
                                    }
                                } else {
                                    receive.recv()
                                };
                                let Ok(mut request) = received else { break };
                                profile.record_since("pool_queue_wait", request.profile_timestamp);
                                let service = profile.span("pool_service");
                                // A lost worker would make freeze wait forever. Fail the
                                // isolated VMM rather than publish a successful snapshot.
                                let len =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        handle(&request)
                                    }))
                                    .unwrap_or_else(|_| {
                                        error!("filesystem request worker panicked");
                                        std::process::abort();
                                    });
                                drop(service);
                                request.profile_timestamp = profile.timestamp();
                                if completed.send(Completion { request, len }).is_err() {
                                    break;
                                }
                                if awaiting_wake.swap(false, Ordering::AcqRel) {
                                    if let Err(error) = wake.write(1) {
                                        error!("filesystem completion wake failed: {error}");
                                        std::process::abort();
                                    }
                                }
                            }
                        })?,
                );
        }
        Ok(pool)
    }

    fn wait_timeout(&self) -> i32 {
        // Pair the owner's arm with the worker's disarm after channel send.
        // If completion wins, acquire makes it visible before the empty check;
        // if arm wins, that worker signals the sleeping owner. Never park with
        // an already queued completion, but still poll stop/kick events first.
        self.awaiting_wake.swap(true, Ordering::AcqRel);
        if self.completed.is_empty() {
            -1
        } else {
            0
        }
    }

    fn submit(&mut self, mut request: Request) {
        request.profile_timestamp = self.profile.timestamp();
        assert!(self.in_flight < self.limit);
        // Capacity covers every in-flight request, so the owner never blocks
        // behind I/O and can always service the dedicated high-priority queue.
        let sender = if self.in_flight == 0 {
            &self.idle_tasks
        } else {
            &self.tasks
        };
        sender
            .as_ref()
            .expect("filesystem pool closed")
            .try_send(request)
            .unwrap_or_else(|_| panic!("filesystem pool capacity invariant violated"));
        self.in_flight += 1;
    }
}

#[cfg(test)]
impl Drop for RequestPool {
    fn drop(&mut self) {
        self.tasks.take();
        self.idle_tasks.take();
        for worker in self.threads.drain(..) {
            if worker.join().is_err() {
                std::process::abort();
            }
        }
    }
}

#[cfg(test)]
#[test]
fn logical_data_cache_default_follows_native_data_policy_not_directory_images() {
    use crate::env::fs::{LOGICAL_DATA_CACHE, LOWER_DATA_CACHE};
    for rust_guest in [false, true] {
        let parse = |data: Option<&str>, logical: Option<&str>| {
            FsProfile::parse_for_guest(rust_guest, |key| match key {
                LOWER_DATA_CACHE => data.map(Into::into),
                LOGICAL_DATA_CACHE => logical.map(Into::into),
                _ => None,
            })
            .map(|profile| profile.logical_data_cache)
        };
        assert_eq!(
            parse(None, None).unwrap(),
            rust_guest && cfg!(target_os = "linux")
        );
        assert!(!parse(Some("0"), None).unwrap());
        assert!(!parse(Some("1"), Some("0")).unwrap());
        assert!(parse(Some("0"), Some("1")).unwrap());
        assert!(parse(None, Some("true")).is_err());
    }
}

#[cfg(test)]
#[test]
fn directory_names_cache_setting_defaults_off_and_is_strict() {
    use std::ffi::OsStr;
    assert!(!directory_names_cache_enabled(None).unwrap());
    assert!(!directory_names_cache_enabled(Some(OsStr::new("0"))).unwrap());
    assert!(directory_names_cache_enabled(Some(OsStr::new("1"))).unwrap());
    for invalid in ["", "true", "2", " 1"] {
        assert!(directory_names_cache_enabled(Some(OsStr::new(invalid))).is_err());
    }
    use std::os::unix::ffi::OsStrExt;
    assert!(directory_names_cache_enabled(Some(OsStr::from_bytes(&[0xff]))).is_err());
}

#[cfg(test)]
#[test]
fn prepared_copy_up_setting_defaults_off_and_is_strict() {
    use std::ffi::OsStr;
    assert!(!prepared_copy_up_enabled(None).unwrap());
    assert!(!prepared_copy_up_enabled(Some(OsStr::new("0"))).unwrap());
    assert!(prepared_copy_up_enabled(Some(OsStr::new("1"))).unwrap());
    for invalid in ["", "true", "2"] {
        assert!(prepared_copy_up_enabled(Some(OsStr::new(invalid))).is_err());
    }
}

#[cfg(test)]
#[test]
fn logical_directory_cache_setting_defaults_off_and_is_strict() {
    use std::ffi::OsStr;
    assert!(!logical_directory_cache_enabled(None).unwrap());
    assert!(!logical_directory_cache_enabled(Some(OsStr::new("0"))).unwrap());
    assert!(logical_directory_cache_enabled(Some(OsStr::new("1"))).unwrap());
    assert!(logical_directory_cache_enabled(Some(OsStr::new("true"))).is_err());
}

#[cfg(test)]
#[test]
fn object_read_barriers_setting_defaults_off_and_is_strict() {
    use std::ffi::OsStr;
    assert!(!object_read_barriers_enabled(None).unwrap());
    assert!(!object_read_barriers_enabled(Some(OsStr::new("0"))).unwrap());
    assert!(object_read_barriers_enabled(Some(OsStr::new("1"))).unwrap());
    assert!(object_read_barriers_enabled(Some(OsStr::new("true"))).is_err());
}

fn overlay_server(
    config: OverlayConfig,
    inode_alloc: &Arc<InodeAllocator>,
    profile: &FsProfile,
    root: bool,
    restoring: bool,
    shared_memory: bool,
    virtual_entries: Vec<VirtualDirEntry>,
) -> io::Result<Box<OverlayServer>> {
    let mut inner = OverlayFs::build_with_profile(config, inode_alloc.clone(), restoring, profile)?;
    inner.configure_host_writeback_options(
        profile.host_writeback,
        shared_memory,
        profile.host_writeback_config.options()?,
    )?;
    inner.configure_object_read_barriers(profile.object_read_barriers);
    inner.configure_immutable_data_cache(profile.root_data_cache && root);
    inner.configure_directory_cache_capacity(profile.directory_cache_capacity)?;
    inner.configure_directory_names_cache(profile.directory_names_cache);
    inner.configure_prepared_copy_up(profile.prepared_copy_up);
    inner.configure_logical_directory_cache(profile.logical_directory_cache, restoring)?;
    inner.configure_logical_data_cache(
        profile.logical_data_cache,
        profile.rust_native_guest && profile.guest_cache && !shared_memory && !restoring,
    );
    inner.configure_exclusive_upper_absence_cache(profile.exclusive_upper_absence_cache)?;
    inner.configure_readonly_flush_elision(
        profile.readonly_flush_elision,
        profile.guest_cache,
        shared_memory,
    )?;
    inner.configure_lower_data_cache(
        profile.lower_data_cache || profile.logical_data_cache,
        profile.guest_cache,
        shared_memory,
    )?;
    inner.configure_negative_entry_cache(
        profile.negative_entry_cache,
        profile.guest_cache,
        shared_memory,
        virtual_entries
            .iter()
            .map(|entry| {
                std::path::PathBuf::from(std::ffi::OsStr::from_bytes(entry.name.to_bytes()))
            })
            .collect(),
    )?;
    Ok(Box::new(Server::new(
        AugmentFs::new(inner, inode_alloc, virtual_entries),
        profile.guest_cache,
    )))
}

pub(super) struct FsWorkerConfig {
    pub profile: Arc<FsProfile>,
    pub fs_tag: String,
    pub queues: Vec<Queue>,
    pub queue_evts: Vec<Arc<EventFd>>,
    pub interrupt: InterruptTransport,
    pub mem: GuestMemoryMmap,
    pub allow_idmap: bool,
    pub shm_region: Option<VirtioShmRegion>,
    pub passthrough_cfg: Option<passthrough::Config>,
    pub overlay_cfg: Option<OverlaySource>,
    pub read_only: bool,
    pub virtual_entries: Vec<VirtualDirEntry>,
    pub stop_fd: EventFd,
    pub exit_code: Arc<AtomicI32>,
    pub restoring: bool,
    #[cfg(target_os = "macos")]
    pub map_sender: Option<Sender<WorkerMessage>>,
}

impl FsWorker {
    pub fn new(config: FsWorkerConfig) -> Result<Self, io::Error> {
        let FsWorkerConfig {
            profile,
            fs_tag,
            queues,
            queue_evts,
            interrupt,
            mem,
            allow_idmap,
            shm_region,
            passthrough_cfg,
            overlay_cfg,
            read_only,
            virtual_entries,
            stop_fd,
            exit_code,
            restoring,
            #[cfg(target_os = "macos")]
            map_sender,
        } = config;
        let guest_cache = profile.guest_cache;
        let inode_alloc = Arc::new(InodeAllocator::new());
        let mut server = match (overlay_cfg, passthrough_cfg) {
            (Some(OverlaySource::Config(cfg)), _) => FsServer::Overlay(overlay_server(
                *cfg,
                &inode_alloc,
                &profile,
                fs_tag == "/dev/root",
                restoring,
                shm_region.is_some(),
                virtual_entries,
            )?),
            (Some(OverlaySource::Deferred(source)), None) => {
                FsServer::Deferred(Box::new(DeferredServer {
                    source,
                    profile: profile.clone(),
                    dispatch_profile: pvisor_overlay_core::profile::Profile::from_env(
                        "virtio-fs-dispatch",
                    ),
                    inode_alloc: inode_alloc.clone(),
                    resolved: OnceLock::new(),
                }))
            }
            (Some(OverlaySource::Deferred(_)), Some(_)) => {
                return Err(io::Error::other("deferred root conflicts with passthrough"));
            }
            (None, Some(mut cfg)) if read_only => {
                // A shared-memory window on a read-only attachment is created
                // only by immutable_filesystem, whose caller owns physical
                // contents and namespace for this VM's lifetime. Ordinary ro
                // mounts do not imply that guarantee. Extend only metadata and
                // entry TTLs; keep the existing data-cache policy with dax=never.
                if shm_region.is_some() {
                    cfg.entry_timeout = std::time::Duration::from_secs(60);
                    // LinuxSimplified attributes depend on the requesting uid.
                    if !matches!(
                        cfg.semantics,
                        crate::api::PermissionSemantics::LinuxSimplified
                    ) {
                        cfg.attr_timeout = std::time::Duration::from_secs(60);
                    }
                }
                let inner = PassthroughFsRo::new(cfg, inode_alloc.clone())?;
                #[cfg(target_os = "linux")]
                let inner = {
                    let mut inner = inner;
                    if let Some(region) = shm_region.as_ref() {
                        inner.enable_dax(region.clone())?;
                    }
                    inner
                };
                FsServer::ReadOnly(Server::new(
                    AugmentFs::new(inner, &inode_alloc, virtual_entries),
                    guest_cache,
                ))
            }
            (None, Some(cfg)) => {
                let inner = PassthroughFs::new(cfg, inode_alloc.clone())?;
                FsServer::ReadWrite(Server::new(
                    AugmentFs::new(inner, &inode_alloc, virtual_entries),
                    guest_cache,
                ))
            }
            (None, None) => FsServer::Null(Server::new(
                AugmentFs::new(NullFs, &inode_alloc, virtual_entries),
                guest_cache,
            )),
        };
        server.configure_profile_scope(&fs_tag);
        let dispatch_profile = server.dispatch_profile();
        Ok(Self {
            queues,
            queue_evts,
            interrupt,
            execution: Arc::new(Execution {
                mem,
                allow_idmap,
                shm_region,
                server,
                session: RwLock::new(()),
                exit_code,
                #[cfg(target_os = "macos")]
                map_sender,
            }),
            dispatch_profile,
            inode_alloc,
            inline_dispatch: None,
            stop_fd,
        })
    }

    pub fn capture_state(
        &self,
    ) -> io::Result<(
        Vec<super::super::QueueSnapshot>,
        super::snapshot::ServerSnapshot,
    )> {
        let next = self.inode_alloc.snapshot_next();
        let state = match &self.execution.server {
            FsServer::ReadWrite(s) => s.capture_state(next),
            FsServer::ReadOnly(s) => s.capture_state(next),
            FsServer::Null(s) => s.capture_state(next),
            FsServer::Overlay(s) => s.capture_state(next),
            FsServer::Deferred(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "deferred root snapshot",
            )),
        }?;
        Ok((
            self.queues.iter().map(Queue::capture_state).collect(),
            state,
        ))
    }
    pub fn restore_state(&self, state: &super::snapshot::ServerSnapshot) -> io::Result<()> {
        if state.next_inode <= state.fs.max_inode()
            || state.next_inode < self.inode_alloc.snapshot_next()
            || state.next_inode == u64::MAX
        {
            return Err(super::snapshot::invalid(
                "invalid filesystem inode allocator",
            ));
        }
        match &self.execution.server {
            FsServer::ReadWrite(s) => s.restore_state(state),
            FsServer::ReadOnly(s) => s.restore_state(state),
            FsServer::Null(s) => s.restore_state(state),
            FsServer::Overlay(s) => s.restore_state(state),
            FsServer::Deferred(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "deferred root restore",
            )),
        }?;
        self.inode_alloc.restore_next(state.next_inode)
    }

    pub(super) fn with_inline_dispatch(mut self, dispatch: Option<InlineDispatch>) -> Self {
        self.inline_dispatch = dispatch;
        self
    }

    pub fn run(self) -> thread::JoinHandle<Self> {
        thread::Builder::new()
            .name("fs worker".into())
            .spawn(|| self.work())
            .unwrap()
    }

    fn work(mut self) -> Self {
        self.queues = scheduler::serve(
            std::mem::take(&mut self.queues),
            &self.queue_evts,
            &self.stop_fd,
            self.interrupt.clone(),
            self.execution.clone(),
            self.dispatch_profile.clone(),
            self.inline_dispatch.as_ref(),
        );
        self.dispatch_profile.emit_checkpoint();
        self
    }

    #[cfg(test)]
    fn complete(&mut self, completion: Completion) {
        let index = completion.request.queue;
        self.publish_completion(completion);
        let mut completed = [false; 2];
        completed[index] = true;
        self.notify_completed(completed);
    }

    #[cfg(test)]
    fn publish_completion(&mut self, completion: Completion) {
        self.dispatch_profile
            .record_since("pool_completion_wait", completion.request.profile_timestamp);
        let queue = &mut self.queues[completion.request.queue];
        if let Err(error) = queue.add_used(
            &self.execution.mem,
            completion.request.index,
            completion.len as u32,
        ) {
            error!("failed to add filesystem used element: {error}");
        }
        // Keep the RAM lease through publication. Only already-ready pool
        // completions are batched; inline responses still notify immediately.
        self.dispatch_profile.add("published_completions", 1);
    }

    #[cfg(test)]
    fn notify_completed(&mut self, completed: [bool; 2]) {
        let mut notify = false;
        for (index, completed) in completed.into_iter().enumerate() {
            if completed {
                self.dispatch_profile.add("notification_checks", 1);
                notify |= self.queues[index]
                    .needs_notification(&self.execution.mem)
                    .unwrap();
            }
        }
        if notify {
            self.dispatch_profile.add("used_interrupts", 1);
            self.interrupt.signal_used_queue();
        }
    }

    #[cfg(test)]
    fn service_queues(&mut self, pool: &mut Option<RequestPool>, workers: usize, epoll: &Epoll) {
        let profile = self.dispatch_profile.clone();
        let _span = profile.span("admission");
        for index in [HPQ_INDEX, REQ_INDEX] {
            loop {
                self.queues[index]
                    .disable_notification(&self.execution.mem)
                    .unwrap();
                loop {
                    let Some(head) = self.queues[index].pop(&self.execution.mem) else {
                        break;
                    };
                    let head_index = head.index;
                    let buffers = match OwnedDescriptorChain::new(head) {
                        Ok(buffers) => buffers,
                        Err(error) => {
                            error!("invalid filesystem descriptor chain: {error}");
                            self.queues[index]
                                .add_used(&self.execution.mem, head_index, 0)
                                .unwrap();
                            if self.queues[index]
                                .needs_notification(&self.execution.mem)
                                .unwrap()
                            {
                                self.interrupt.signal_used_queue();
                            }
                            continue;
                        }
                    };
                    let decoded = buffers
                        .reader_writer(&self.execution.mem)
                        .map_err(super::FsError::QueueReader)
                        .and_then(|(mut reader, writer)| {
                            reader
                                .read_obj::<InHeader>()
                                .map(|header| (header, reader, writer))
                                .map_err(super::FsError::DecodeMessage)
                        });
                    let (header, reader, writer) = match decoded {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            error!("invalid filesystem message: {error:?}");
                            self.complete(Completion {
                                request: Request {
                                    queue: index,
                                    index: head_index,
                                    header: InHeader::default(),
                                    buffers,
                                    profile_timestamp: None,
                                },
                                len: 0,
                            });
                            continue;
                        }
                    };
                    let parallel =
                        index == REQ_INDEX && workers > 1 && parallel_candidate(&header, &reader);
                    if parallel && pool.as_ref().is_some_and(|p| p.in_flight == p.limit) {
                        // Short inline requests may run even at pool capacity.
                        // Leave an expensive head in the ring rather than
                        // retaining another RAM lease or overflowing the pool.
                        self.queues[index].undo_pop();
                        self.dispatch_profile.add("pool_capacity_stalls", 1);
                        break;
                    }
                    let request = Request {
                        queue: index,
                        index: head_index,
                        header,
                        buffers,
                        profile_timestamp: None,
                    };
                    if parallel {
                        if pool.is_none() {
                            let execution = self.execution.clone();
                            match RequestPool::new(
                                move |request| execution.handle(request),
                                workers,
                                // Admit a complete bounded virtqueue, not just
                                // 2*workers: an I/O burst must not hide metadata
                                // behind the next long request in the avail ring.
                                usize::from(self.queues[REQ_INDEX].actual_size()),
                                self.dispatch_profile.clone(),
                            ) {
                                Ok(new_pool) => {
                                    let fd = new_pool.wake.as_raw_fd();
                                    epoll
                                        .ctl(
                                            ControlOperation::Add,
                                            fd,
                                            &EpollEvent::new(EventSet::IN, fd as u64),
                                        )
                                        .expect("filesystem completion registration");
                                    self.dispatch_profile.add("pool_workers", workers as u64);
                                    *pool = Some(new_pool);
                                }
                                Err(error) => {
                                    error!("filesystem pool unavailable; using inline I/O: {error}")
                                }
                            }
                        }
                        if let Some(pool) = pool {
                            self.dispatch_profile.add("pool_requests", 1);
                            pool.submit(request);
                            continue;
                        }
                    }
                    // Inline for short requests and hiprio FORGET/INTERRUPT.
                    // This retains the low-latency path and cannot queue behind
                    // an exhausted normal-request pool.
                    self.dispatch_profile.add("inline_requests", 1);
                    let len = self.execution.handle_decoded(header, reader, writer);
                    self.complete(Completion { request, len });
                }
                let pending = self.queues[index]
                    .enable_notification(&self.execution.mem)
                    .unwrap();
                if !pending
                    || (index == REQ_INDEX && pool.as_ref().is_some_and(|p| p.in_flight == p.limit))
                {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::fs as env;
    use crate::devices::virtio::descriptor_utils::{create_descriptor_chain, DescriptorType};
    use std::time::Duration;
    use vm_memory::GuestAddress;

    #[test]
    fn profile_preserves_defaults_validation_and_writeback_tristate() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let defaults = FsProfile::parse(|_| None).unwrap();
        assert!(defaults.guest_cache && defaults.root_data_cache);
        assert!(!defaults.host_writeback && !defaults.negative_entry_cache);
        assert!(defaults.inline_metadata && defaults.rngk_readindex);
        assert_eq!(defaults.queue_handoff, env::QueueHandoff::Forced);
        let disabled = FsProfile::parse(|key| {
            matches!(key, env::INLINE_METADATA | env::RNGK_READINDEX).then(|| "0".into())
        })
        .unwrap();
        assert!(!disabled.inline_metadata && !disabled.rngk_readindex);
        assert!(!defaults.directory_names_cache);
        assert!(!defaults.prepared_copy_up);
        assert!(!defaults.object_read_barriers);
        assert!(!defaults.logical_directory_cache);
        assert!(!defaults.logical_data_cache);
        assert_eq!(defaults.writeback, None);
        for value in ["0", "1", "", "false", "arbitrary"] {
            let profile =
                FsProfile::parse(|key| (key == env::WRITEBACK).then(|| value.into()))
                    .unwrap();
            assert_eq!(profile.writeback.as_deref(), Some(value));
        }
        let non_unicode = FsProfile::parse(|key| {
            (key == env::WRITEBACK).then(|| OsString::from_vec(vec![0xff]))
        })
        .unwrap();
        assert!(non_unicode.writeback.is_none());
        for key in [
            env::CACHE_EXPERIMENT,
            env::GUEST_CACHE,
            env::INLINE_METADATA,
            env::QUEUE_HANDOFF,
            env::RNGK_READINDEX,
            env::HOST_WRITEBACK,
            env::HOST_WRITEBACK_CONFIG,
            env::DIRECTORY_CACHE_CAPACITY,
            env::EXCLUSIVE_UPPER_ABSENCE_CACHE,
            env::READONLY_FLUSH_ELISION,
            env::LOWER_DATA_CACHE,
            env::NEGATIVE_ENTRY_CACHE,
            env::DIRECTORY_NAMES_CACHE,
            env::PREPARED_COPY_UP,
            env::OBJECT_READ_BARRIERS,
            env::LOGICAL_DIRECTORY_CACHE,
            env::LOGICAL_DATA_CACHE,
        ] {
            assert!(
                FsProfile::parse(|candidate| (candidate == key).then(|| "invalid".into())).is_err(),
                "{key}"
            );
        }
        for value in ["0", "9", "invalid"] {
            let profile =
                FsProfile::parse(|key| (key == env::WORKERS).then(|| value.into()))
                    .unwrap();
            assert!((1..=4).contains(&profile.workers));
        }
    }

    #[test]
    fn followup_profile_reads_each_setting_once_and_keeps_explicit_values() {
        for value in ["0", "1"] {
            let mut reads = std::collections::HashMap::new();
            let profile = FsProfile::parse(|key| {
                *reads.entry(key.to_owned()).or_insert(0) += 1;
                [
                    env::DIRECTORY_NAMES_CACHE,
                    env::PREPARED_COPY_UP,
                    env::OBJECT_READ_BARRIERS,
                    env::LOGICAL_DIRECTORY_CACHE,
                    env::LOGICAL_DATA_CACHE,
                ]
                .contains(&key)
                .then(|| value.into())
            })
            .unwrap();
            assert!(reads.values().all(|count| *count == 1));
            for enabled in [
                profile.directory_names_cache,
                profile.prepared_copy_up,
                profile.object_read_barriers,
                profile.logical_directory_cache,
                profile.logical_data_cache,
            ] {
                assert_eq!(enabled, value == "1");
            }
        }
    }

    pub(super) fn queue_worker(mem: GuestMemoryMmap, queues: Vec<Queue>) -> FsWorker {
        queue_worker_with_profile(
            mem,
            queues,
            Arc::new(FsProfile::parse(|_| None).unwrap()),
            None,
        )
    }

    fn queue_worker_with_profile(
        mem: GuestMemoryMmap,
        queues: Vec<Queue>,
        profile: Arc<FsProfile>,
        passthrough_cfg: Option<passthrough::Config>,
    ) -> FsWorker {
        use crate::devices::legacy::DummyIrqChip;
        let queue_count = queues.len();
        let mut worker = FsWorker::new(FsWorkerConfig {
            profile,
            fs_tag: "test".into(),
            queues,
            queue_evts: (0..queue_count)
                .map(|_| Arc::new(EventFd::new(EFD_NONBLOCK).unwrap()))
                .collect(),
            interrupt: InterruptTransport::new(DummyIrqChip::new().into(), "test".into()).unwrap(),
            mem,
            allow_idmap: false,
            shm_region: None,
            passthrough_cfg,
            overlay_cfg: None,
            read_only: false,
            virtual_entries: vec![],
            stop_fd: EventFd::new(EFD_NONBLOCK).unwrap(),
            exit_code: Arc::new(AtomicI32::new(0)),
            restoring: false,
            #[cfg(target_os = "macos")]
            map_sender: None,
        })
        .unwrap();
        worker.dispatch_profile =
            pvisor_overlay_core::profile::Profile::enabled("virtio-fs-dispatch");
        worker
    }

    #[test]
    fn invalid_shared_open_setting_does_not_reject_passthrough_or_null_worker() {
        let profile = Arc::new(
            FsProfile::parse(|key| {
                (key == env::SHARED_OPEN_QUALIFICATION).then(|| "invalid".into())
            })
            .unwrap(),
        );
        assert!(profile.shared_open.is_err());
        let root = tempfile::tempdir().unwrap();
        for passthrough_cfg in [
            None,
            Some(passthrough::Config {
                root_dir: root.path().to_str().unwrap().into(),
                ..Default::default()
            }),
        ] {
            let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
            let _worker = queue_worker_with_profile(mem, vec![], profile.clone(), passthrough_cfg);
        }
    }

    #[test]
    fn host_writeback_config_is_bounded_and_rejects_unknown_fields() {
        use std::ffi::OsStr;
        let default = host_writeback_config(None).unwrap();
        assert_eq!(default.options().unwrap().budget_bytes, 64 << 20);
        let unmerged = host_writeback_config(Some(OsStr::new(
            r#"{"chunks":1,"delay_us":0,"capacity_mib":4,"batch_kib":4}"#,
        )))
        .unwrap();
        assert_eq!(unmerged.options().unwrap().max_chunks, 1);
        for value in [
            b"".as_slice(),
            b"null",
            b"[]",
            b"{\"unknown\":1}",
            b"{\"capacity_mib\":0}",
            b"{\"capacity_mib\":257}",
            b"{\"tasks\":0}",
            b"{\"chunks\":65}",
            b"{\"delay_us\":50001}",
            b"{\"batch_kib\":8192}",
            b"{\"tasks\":-1}",
            b"{\"qualification_lock\":1}",
            b"{\"qualification_lock\":true}",
            b"{\"qualification_lock\":false}",
            b"{\"synchronous\":true}",
            b"{\"synchronous\":false}",
            b"\xff",
        ] {
            assert_eq!(
                host_writeback_config(Some(OsStr::from_bytes(value)))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "{value:?}"
            );
        }
    }

    #[test]
    fn host_writeback_defaults_off_and_rejects_invalid_settings() {
        use std::ffi::OsStr;

        assert!(!host_writeback_enabled(None).unwrap());
        assert!(!host_writeback_enabled(Some(OsStr::new("0"))).unwrap());
        assert!(host_writeback_enabled(Some(OsStr::new("1"))).unwrap());
        for value in [
            b"".as_slice(),
            b"false",
            b"true",
            b"2",
            b"-1",
            b"01",
            b" 1",
            b"1 ",
            b"1\n",
            b"\xff",
        ] {
            let error = host_writeback_enabled(Some(OsStr::from_bytes(value))).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains(env::HOST_WRITEBACK));
        }
    }

    #[test]
    fn negative_entry_cache_defaults_off_and_rejects_invalid_settings() {
        use std::ffi::OsStr;
        assert!(!negative_entry_cache_enabled(None).unwrap());
        assert!(!negative_entry_cache_enabled(Some(OsStr::new("0"))).unwrap());
        assert!(negative_entry_cache_enabled(Some(OsStr::new("1"))).unwrap());
        for value in [b"".as_slice(), b"true", b"2", b" 1", b"1 ", b"\xff"] {
            assert_eq!(
                negative_entry_cache_enabled(Some(OsStr::from_bytes(value)))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn lower_data_cache_is_automatic_only_for_native_linux_guests() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        for rust_guest in [true, false] {
            let parse = |setting: Option<&OsStr>| {
                FsProfile::parse_for_guest(rust_guest, |key| {
                    setting
                        .filter(|_| key == env::LOWER_DATA_CACHE)
                        .map(OsStr::to_owned)
                })
                .map(|profile| profile.lower_data_cache)
            };
            assert_eq!(
                parse(None).unwrap(),
                rust_guest && cfg!(target_os = "linux")
            );
            assert!(!parse(Some(OsStr::new("0"))).unwrap());
            assert!(parse(Some(OsStr::new("1"))).unwrap());
            for value in [b"".as_slice(), b"true", b"2", b" 1", b"1 ", b"\xff"] {
                assert_eq!(
                    parse(Some(OsStr::from_bytes(value))).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                );
            }
        }
    }

    #[test]
    fn readonly_flush_elision_defaults_off_and_rejects_invalid_settings() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        assert!(!readonly_flush_elision_enabled(None).unwrap());
        assert!(!readonly_flush_elision_enabled(Some(OsStr::new("0"))).unwrap());
        assert!(readonly_flush_elision_enabled(Some(OsStr::new("1"))).unwrap());
        for invalid in ["", "false", "true", "2", " 1", "1 "] {
            assert_eq!(
                readonly_flush_elision_enabled(Some(OsStr::new(invalid)))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            readonly_flush_elision_enabled(Some(OsStr::from_bytes(b"\xff")))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn guest_cache_defaults_on_and_rejects_invalid_settings() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        assert!(guest_cache_enabled(None).unwrap());
        assert!(guest_cache_enabled(Some(OsStr::new("1"))).unwrap());
        assert!(!guest_cache_enabled(Some(OsStr::new("0"))).unwrap());
        for invalid in [
            OsStr::new(""),
            OsStr::new("off"),
            OsStr::from_bytes(b"\xff"),
        ] {
            assert_eq!(
                guest_cache_enabled(Some(invalid)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
            );
        }
    }

    #[test]
    fn exclusive_upper_absence_experiment_defaults_off_and_rejects_invalid_settings() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        assert!(!exclusive_upper_absence_cache_enabled(None).unwrap());
        assert!(!exclusive_upper_absence_cache_enabled(Some(OsStr::new("0"))).unwrap());
        assert!(exclusive_upper_absence_cache_enabled(Some(OsStr::new("1"))).unwrap());
        for invalid in [
            OsStr::new(""),
            OsStr::new("off"),
            OsStr::new("true"),
            OsStr::new("2"),
            OsStr::new(" 1"),
            OsStr::new("1 "),
            OsStr::from_bytes(b"\xff"),
        ] {
            assert_eq!(
                exclusive_upper_absence_cache_enabled(Some(invalid))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
            );
        }
    }

    #[test]
    fn directory_reference_capacity_defaults_and_bounds_are_explicit() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        assert_eq!(directory_cache_capacity(None).unwrap(), 256);
        for capacity in [1, 256, 1024, 4096] {
            assert_eq!(
                directory_cache_capacity(Some(OsStr::new(&capacity.to_string()))).unwrap(),
                capacity
            );
        }
        for invalid in [
            OsStr::new(""),
            OsStr::new("0"),
            OsStr::new("4097"),
            OsStr::new("-1"),
            OsStr::new("+1024"),
            OsStr::new(" 1024"),
            OsStr::new("1024 "),
            OsStr::new("1.5"),
            OsStr::new("184467440737095516160"),
            OsStr::from_bytes(b"\xff"),
        ] {
            assert_eq!(
                directory_cache_capacity(Some(invalid)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
            );
        }
    }

    #[test]
    fn root_data_cache_defaults_to_root_only_and_has_an_off_control() {
        for setting in [None, Some("root-data")] {
            assert!(root_data_cache_enabled("/dev/root", setting).unwrap());
            assert!(!root_data_cache_enabled("pvisor-workspace", setting).unwrap());
            assert!(!root_data_cache_enabled("tools", setting).unwrap());
        }
        assert!(!root_data_cache_enabled("/dev/root", Some("off")).unwrap());
        for unsupported in ["", "combined", "root-meta", "work-meta", "ro-noopen"] {
            assert_eq!(
                root_data_cache_enabled("/dev/root", Some(unsupported))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
            );
        }
    }

    fn check_metadata_admission(opcodes: [Opcode; 2], limit: usize, pooled: usize, remaining: u16) {
        use crate::devices::virtio::queue::tests::VirtQueue;
        use vm_memory::Bytes;
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let high = VirtQueue::new(GuestAddress(0), &mem, 8);
        let normal = VirtQueue::new(GuestAddress(0x400), &mem, 8);
        for (slot, opcode) in opcodes.into_iter().enumerate().map(|(i, op)| (i * 2, op)) {
            let address = 0x4000 + slot as u64 * 0x200;
            let len = if matches!(opcode, Opcode::Read) {
                std::mem::size_of::<InHeader>() + std::mem::size_of::<ReadIn>()
            } else {
                64
            } as u32;
            normal.dtable[slot].addr.set(address);
            normal.dtable[slot].len.set(len);
            normal.dtable[slot]
                .flags
                .set(crate::devices::virtio::queue::VIRTQ_DESC_F_NEXT);
            normal.dtable[slot].next.set((slot + 1) as u16);
            normal.dtable[slot + 1].addr.set(address + 0x100);
            normal.dtable[slot + 1].len.set(256);
            normal.dtable[slot + 1]
                .flags
                .set(crate::devices::virtio::queue::VIRTQ_DESC_F_WRITE);
            mem.write_obj(
                InHeader {
                    len,
                    opcode: opcode as u32,
                    nodeid: 1,
                    ..Default::default()
                },
                GuestAddress(address),
            )
            .unwrap();
            if matches!(opcode, Opcode::Read) {
                mem.write_obj(
                    ReadIn {
                        size: 64 * 1024,
                        ..Default::default()
                    },
                    GuestAddress(address + std::mem::size_of::<InHeader>() as u64),
                )
                .unwrap();
            }
        }
        normal.avail.ring[0].set(0);
        normal.avail.ring[1].set(2);
        normal.avail.idx.set(2);
        let mut worker = queue_worker(
            mem.clone(),
            vec![high.create_queue(), normal.create_queue()],
        );
        let (resume, waiting) = crossbeam_channel::unbounded();
        let mut full = RequestPool::new(
            move |_| {
                waiting.recv().unwrap();
                0
            },
            2,
            limit,
            Default::default(),
        )
        .unwrap();
        // Fill the old 2*workers budget, without releasing either I/O worker.
        for index in 0..4 {
            let chain = create_descriptor_chain(
                &mem,
                GuestAddress(0x1000 + index as u64 * 0x100),
                GuestAddress(0x2000 + index as u64 * 0x100),
                vec![(DescriptorType::Readable, 8), (DescriptorType::Writable, 8)],
                0,
            )
            .unwrap();
            full.submit(Request {
                queue: REQ_INDEX,
                index: index as u16,
                header: InHeader::default(),
                buffers: OwnedDescriptorChain::new(chain).unwrap(),
                profile_timestamp: None,
            });
        }
        let mut pool = Some(full);
        worker.service_queues(&mut pool, 2, &Epoll::new().unwrap());
        let in_flight = pool.as_ref().unwrap().in_flight;
        for _ in 0..in_flight {
            resume.send(()).unwrap();
        }
        let report = worker.dispatch_profile.report().unwrap();
        drop(pool);
        assert_eq!(normal.used.idx.get(), 1);
        assert_eq!(worker.queues[REQ_INDEX].len(&mem), remaining);
        assert_eq!(report.measurements["inline_requests"].units, 1);
        assert_eq!(in_flight, 4 + pooled);
        if pooled == 0 {
            assert_eq!(report.measurements["pool_capacity_stalls"].units, 1);
        } else {
            assert_eq!(report.measurements["pool_requests"].units, pooled as u64);
            assert!(!report.measurements.contains_key("pool_capacity_stalls"));
        }
    }

    #[test]
    fn full_pool_admits_inline_metadata_but_leaves_expensive_head_in_ring() {
        check_metadata_admission([Opcode::Getattr, Opcode::Opendir], 4, 0, 1);
    }

    #[test]
    fn metadata_behind_a_long_request_bypasses_busy_io_workers() {
        check_metadata_admission([Opcode::Opendir, Opcode::Getattr], 8, 1, 0);
    }

    #[test]
    fn metadata_behind_a_large_read_bypasses_busy_io_workers() {
        check_metadata_admission([Opcode::Read, Opcode::Getattr], 8, 1, 0);
    }

    #[test]
    fn lone_directory_request_is_offloaded_and_published_by_the_owner() {
        use crate::devices::virtio::queue::tests::VirtQueue;
        use vm_memory::Bytes;
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let high = VirtQueue::new(GuestAddress(0), &mem, 8);
        let normal = VirtQueue::new(GuestAddress(0x400), &mem, 8);
        normal.dtable[0].addr.set(0x4000);
        normal.dtable[0].len.set(64);
        normal.dtable[0]
            .flags
            .set(crate::devices::virtio::queue::VIRTQ_DESC_F_NEXT);
        normal.dtable[0].next.set(1);
        normal.dtable[1].addr.set(0x4100);
        normal.dtable[1].len.set(256);
        normal.dtable[1]
            .flags
            .set(crate::devices::virtio::queue::VIRTQ_DESC_F_WRITE);
        mem.write_obj(
            InHeader {
                len: 64,
                opcode: Opcode::Opendir as u32,
                nodeid: 1,
                ..Default::default()
            },
            GuestAddress(0x4000),
        )
        .unwrap();
        normal.avail.ring[0].set(0);
        normal.avail.idx.set(1);
        let mut worker = queue_worker(
            mem.clone(),
            vec![high.create_queue(), normal.create_queue()],
        );
        let mut pool = None;
        worker.service_queues(&mut pool, 2, &Epoll::new().unwrap());
        assert_eq!(normal.used.idx.get(), 0);
        assert_eq!(worker.queues[REQ_INDEX].len(&mem), 0);
        let pool = pool
            .as_mut()
            .expect("lone directory request must use I/O pool");
        assert_eq!(pool.limit, 8);
        assert_eq!(pool.in_flight, 1);
        let completion = pool.completed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(completion.len >= std::mem::size_of::<super::super::fuse::OutHeader>());
        worker.complete(completion);
        pool.in_flight -= 1;
        assert_eq!(normal.used.idx.get(), 1);
        let report = worker.dispatch_profile.report().unwrap();
        assert_eq!(report.measurements["pool_requests"].units, 1);
        assert!(!report.measurements.contains_key("inline_requests"));
    }

    #[test]
    fn ready_completions_publish_before_a_single_event_idx_notification_check() {
        use crate::devices::virtio::queue::tests::VirtQueue;
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let high = VirtQueue::new(GuestAddress(0), &mem, 8);
        let normal = VirtQueue::new(GuestAddress(0x400), &mem, 8);
        let mut queue = normal.create_queue();
        queue.set_event_idx(true);
        let mut worker = queue_worker(mem.clone(), vec![high.create_queue(), queue]);
        for index in 0..2 {
            let chain = create_descriptor_chain(
                &mem,
                GuestAddress(0x1000 + index as u64 * 0x100),
                GuestAddress(0x2000 + index as u64 * 0x100),
                vec![(DescriptorType::Readable, 8), (DescriptorType::Writable, 8)],
                0,
            )
            .unwrap();
            worker.publish_completion(Completion {
                request: Request {
                    queue: REQ_INDEX,
                    index,
                    header: InHeader::default(),
                    buffers: OwnedDescriptorChain::new(chain).unwrap(),
                    profile_timestamp: None,
                },
                len: 8,
            });
        }
        assert_eq!(normal.used.idx.get(), 2);
        assert!(!worker
            .dispatch_profile
            .report()
            .unwrap()
            .measurements
            .contains_key("notification_checks"));
        worker.notify_completed([false, true]);
        let report = worker.dispatch_profile.report().unwrap();
        assert_eq!(report.measurements["published_completions"].units, 2);
        assert_eq!(report.measurements["notification_checks"].units, 1);
        assert_eq!(report.measurements["used_interrupts"].units, 1);
    }

    #[test]
    fn pool_eligibility_keeps_short_metadata_and_all_opens_inline() {
        use super::super::fuse::OpenIn;
        use vm_memory::Bytes;
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let chain = create_descriptor_chain(
            &mem,
            GuestAddress(0),
            GuestAddress(0x100),
            vec![
                (
                    DescriptorType::Readable,
                    std::mem::size_of::<OpenIn>() as u32,
                ),
                (DescriptorType::Writable, 256),
            ],
            0,
        )
        .unwrap();
        let buffers = OwnedDescriptorChain::new(chain).unwrap();
        let (reader, _) = buffers.reader_writer(&mem).unwrap();
        let header = InHeader {
            opcode: Opcode::Open as u32,
            ..Default::default()
        };
        for (flags, open_flags, expected) in [
            (libc::O_RDONLY, 0, false),
            (libc::O_WRONLY, 0, false),
            (libc::O_RDWR, 0, false),
            (libc::O_RDONLY | libc::O_TRUNC, 0, false),
            (libc::O_RDONLY | libc::O_APPEND, 0, false),
            (libc::O_RDONLY, super::super::fuse::OPEN_KILL_SUIDGID, false),
        ] {
            mem.write_obj(
                OpenIn {
                    flags: flags as u32,
                    open_flags,
                },
                GuestAddress(0x100),
            )
            .unwrap();
            assert_eq!(
                parallel_candidate(&header, &reader),
                expected,
                "flags={flags} open_flags={open_flags}"
            );
        }
        for opcode in [Opcode::Lookup, Opcode::Getattr] {
            assert!(!parallel_candidate(
                &InHeader {
                    opcode: opcode as u32,
                    ..Default::default()
                },
                &reader
            ));
        }
        // A short body must not be classified as a large read.
        assert!(!parallel_candidate(
            &InHeader {
                opcode: Opcode::Read as u32,
                ..Default::default()
            },
            &reader
        ));
    }

    #[test]
    fn guest_header_changes_do_not_replace_an_admitted_request() {
        use vm_memory::{ByteValued, Bytes};
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let header = InHeader {
            len: (std::mem::size_of::<InHeader>()
                + std::mem::size_of::<super::super::fuse::GetattrIn>()) as u32,
            opcode: Opcode::Getattr as u32,
            nodeid: 1,
            unique: 99,
            ..Default::default()
        };
        let chain = create_descriptor_chain(
            &mem,
            GuestAddress(0),
            GuestAddress(0x100),
            vec![
                (DescriptorType::Readable, header.len),
                (DescriptorType::Writable, 256),
            ],
            0,
        )
        .unwrap();
        mem.write_slice(header.as_slice(), GuestAddress(0x100))
            .unwrap();
        let request = Request {
            queue: REQ_INDEX,
            index: 0,
            header,
            buffers: OwnedDescriptorChain::new(chain).unwrap(),
            profile_timestamp: None,
        };
        mem.write_obj(
            InHeader {
                opcode: Opcode::Destroy as u32,
                ..Default::default()
            },
            GuestAddress(0x100),
        )
        .unwrap();
        let allocator = InodeAllocator::new();
        let execution = Execution {
            mem: mem.clone(),
            server: FsServer::Null(Server::new(
                AugmentFs::new(NullFs, &allocator, vec![]),
                true,
            )),
            session: RwLock::new(()),
            allow_idmap: false,
            shm_region: None,
            exit_code: Arc::new(AtomicI32::new(0)),
            #[cfg(target_os = "macos")]
            map_sender: None,
        };
        let len = execution.handle(&request);
        assert!(len > std::mem::size_of::<super::super::fuse::OutHeader>());
        let reply: super::super::fuse::OutHeader = mem
            .read_obj(GuestAddress(0x100 + u64::from(header.len)))
            .unwrap();
        assert_eq!(reply.error, 0);
        assert_eq!(reply.unique, 99);
    }

    #[test]
    fn completion_wakes_only_an_armed_owner_and_ready_completion_never_parks() {
        for armed in [false, true] {
            let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
            let chain = create_descriptor_chain(
                &mem,
                GuestAddress(0),
                GuestAddress(0x2000),
                vec![(DescriptorType::Readable, 8), (DescriptorType::Writable, 8)],
                0,
            )
            .unwrap();
            let mut pool = RequestPool::new(|_| 8, 2, 8, Default::default()).unwrap();
            if armed {
                assert_eq!(pool.wait_timeout(), -1);
            }
            pool.submit(Request {
                queue: REQ_INDEX,
                index: 0,
                header: InHeader::default(),
                buffers: OwnedDescriptorChain::new(chain).unwrap(),
                profile_timestamp: None,
            });
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while pool.completed.is_empty() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let wake = pool.wake.clone();
            // Joining ensures the worker finished the send/disarm/wake sequence.
            for worker in pool.threads.drain(..) {
                // Disconnect both session inputs before joining.
                pool.tasks.take();
                pool.idle_tasks.take();
                worker.join().unwrap();
            }
            assert_eq!(wake.read().is_ok(), armed);
            assert_eq!(pool.wait_timeout(), 0);
            assert_eq!(pool.completed.try_recv().unwrap().len, 8);
            pool.in_flight -= 1;
        }
    }

    #[test]
    fn isolated_requests_reuse_the_primary_worker_without_losing_completion() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let caller = thread::current().id();
        let mut pool = RequestPool::new(
            move |_| {
                assert_ne!(thread::current().id(), caller);
                assert_eq!(thread::current().name(), Some("fs io 0"));
                8
            },
            4,
            8,
            Default::default(),
        )
        .unwrap();
        for index in 0..16 {
            let chain = create_descriptor_chain(
                &mem,
                GuestAddress(index as u64 * 0x100),
                GuestAddress(0x2000 + index as u64 * 0x100),
                vec![(DescriptorType::Readable, 8), (DescriptorType::Writable, 8)],
                0,
            )
            .unwrap();
            pool.submit(Request {
                queue: REQ_INDEX,
                index,
                header: InHeader::default(),
                buffers: OwnedDescriptorChain::new(chain).unwrap(),
                profile_timestamp: None,
            });
            let completed = pool
                .completed
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            assert_eq!(completed.request.index, index);
            assert_eq!(completed.len, 8);
            pool.in_flight -= 1;
        }
        drop(pool);
    }

    #[test]
    fn pool_completes_out_of_order_and_retains_unpublished_memory_leases() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let gate = crate::devices::virtio::memory_gate::register(&mem);
        let request = |index| {
            let chain = create_descriptor_chain(
                &mem,
                GuestAddress(index as u64 * 0x100),
                GuestAddress(0x1000 + index as u64 * 0x100),
                vec![(DescriptorType::Readable, 8), (DescriptorType::Writable, 8)],
                0,
            )
            .unwrap();
            Request {
                queue: REQ_INDEX,
                index,
                header: InHeader::default(),
                buffers: OwnedDescriptorChain::new(chain).unwrap(),
                profile_timestamp: None,
            }
        };
        let (started, waiting) = crossbeam_channel::bounded(1);
        let (resume, released) = crossbeam_channel::bounded(1);
        let mut pool = RequestPool::new(
            move |request| {
                if request.index == 0 {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                }
                8
            },
            2,
            4,
            pvisor_overlay_core::profile::Profile::default(),
        )
        .unwrap();
        assert_eq!(pool.limit, 4);
        pool.submit(request(0));
        pool.submit(request(1));
        let started = waiting.recv_timeout(Duration::from_secs(2));
        let fast = pool.completed.recv_timeout(Duration::from_secs(2));
        let retained = gate.try_close();
        // Unblock before every fallible assertion so a regression cannot hang
        // RequestPool::drop while it joins the deliberately blocked worker.
        resume.send(()).unwrap();
        let slow = pool.completed.recv_timeout(Duration::from_secs(2));
        pool.in_flight -= 2;
        drop(pool); // shutdown joins every executing thread
        started.unwrap();
        let fast = fast.unwrap();
        let slow = slow.unwrap();
        assert_eq!(fast.request.index, 1);
        assert_eq!(fast.len, 8);
        assert!(!retained.unwrap());
        assert!(!gate.try_close().unwrap());
        drop((fast, slow));
        assert!(gate.try_close().unwrap());
    }
}
