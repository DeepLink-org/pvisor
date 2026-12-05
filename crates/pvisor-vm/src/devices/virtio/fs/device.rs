#[cfg(target_os = "macos")]
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::utils::eventfd::{EventFd, EFD_NONBLOCK};
#[cfg(target_os = "macos")]
use crate::utils::worker_message::WorkerMessage;
use virtio_bindings::{virtio_config::VIRTIO_F_VERSION_1, virtio_ring::VIRTIO_RING_F_EVENT_IDX};
use vm_memory::{ByteValued, GuestMemoryMmap};

use super::super::{
    ActivateError, ActivateResult, DeviceQueue, DeviceState, FsError, QueueConfig, VirtioDevice,
    VirtioShmRegion,
};
use super::defs::REQ_INDEX;
#[cfg(test)]
use super::overlay::Config as OverlayConfig;
use super::passthrough;
use super::virtual_entry::VirtualDirEntry;
use super::worker::FsWorker;
use super::ExportTable;
use super::{defs, defs::uapi};
use crate::devices::virtio::passthrough::PermissionSemantics;
use crate::devices::virtio::InterruptTransport;
use crate::env::fs::QueueHandoff;
use crate::vmm::vmm_config::fs::OverlaySource;

const DATA_OBJECT_FEATURE: u64 = 1 << 19;
const AUTO_HANDOFF_FEATURE: u64 = 1 << 20;
const QUEUE_HANDOFF_FEATURE: u64 = 1 << 21;
const HANDOFF_FEATURES: u64 = AUTO_HANDOFF_FEATURE | QUEUE_HANDOFF_FEATURE;
const INLINE_METADATA_FEATURE: u64 = 1 << 23;
const READ_INDEX_FEATURE: u64 = 1 << 24;
const SMP_INLINE_GETATTR_FEATURE: u64 = 1 << 25;
const SMP_INLINE_LOOKUP_FEATURE: u64 = 1 << 26;
const IMMUTABLE_LAZY_OPEN_FEATURE: u64 = 1 << 27;
const SMP_INLINE_FEATURES: u64 = SMP_INLINE_GETATTR_FEATURE | SMP_INLINE_LOOKUP_FEATURE;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn can_run_handoff_peers() -> bool {
    use nix::sched::{sched_getaffinity, CpuSet};
    use nix::unistd::Pid;

    if !std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        return false;
    }
    let Ok(affinity) = sched_getaffinity(Pid::from_raw(0)) else {
        return false;
    };
    let groups = (0..CpuSet::count())
        .filter(|&cpu| affinity.is_set(cpu) == Ok(true))
        .filter_map(|cpu| {
            // Linux lists the same logical CPUs for all threads of one core.
            std::fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
            ))
            .ok()
        });
    has_distinct_core_groups(groups)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn has_distinct_core_groups(groups: impl Iterator<Item = String>) -> bool {
    let mut known = groups.filter(|group| !group.trim().is_empty());
    known
        .next()
        .is_some_and(|first| known.any(|group| group.trim() != first.trim()))
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn can_run_handoff_peers() -> bool {
    false
}

#[derive(Copy, Clone)]
#[repr(C, packed)]
struct VirtioFsConfig {
    tag: [u8; 36],
    num_request_queues: u32,
}

impl Default for VirtioFsConfig {
    fn default() -> Self {
        VirtioFsConfig {
            tag: [0; 36],
            num_request_queues: 0,
        }
    }
}

unsafe impl ByteValued for VirtioFsConfig {}

pub struct Fs {
    profile: Arc<crate::env::fs::FsProfile>,
    avail_features: u64,
    acked_features: u64,
    device_state: DeviceState,
    config: VirtioFsConfig,
    queue_config: Vec<QueueConfig>,
    allow_idmap: bool,
    shm_region: Option<VirtioShmRegion>,
    passthrough_cfg: Option<passthrough::Config>,
    overlay_cfg: Option<OverlaySource>,
    read_only: bool,
    virtual_entries: Vec<VirtualDirEntry>,
    worker_thread: Option<JoinHandle<FsWorker>>,
    inline_dispatch: Option<super::worker::InlineDispatch>,
    parked_worker: Option<FsWorker>,
    freeze_requested: bool,
    restore: Option<super::snapshot::ServerSnapshot>,
    worker_stopfd: EventFd,
    exit_code: Arc<AtomicI32>,
    #[cfg(target_os = "macos")]
    map_sender: Option<Sender<WorkerMessage>>,
}

impl Fs {
    #[cfg(test)]
    pub fn new(
        fs_id: String,
        semantics: PermissionSemantics,
        shared_dir: Option<String>,
        exit_code: Arc<AtomicI32>,
        read_only: bool,
        virtual_entries: Vec<VirtualDirEntry>,
        overlay_cfg: Option<OverlayConfig>,
    ) -> super::Result<Fs> {
        let profile = crate::env::fs::FsProfile::from_env(false).map_err(FsError::EventFd)?;
        Self::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id,
                semantics,
                shared_dir,
                read_only,
                virtual_entries,
                overlay: overlay_cfg.map(|config| OverlaySource::Config(Box::new(config))),
                shm_size: None,
                managed: false,
                metadata_ttl: Duration::ZERO,
            },
            exit_code,
            Arc::new(profile),
        )
    }

    pub(crate) fn new_with_profile(
        device_config: &crate::vmm::vmm_config::fs::FsDeviceConfig,
        exit_code: Arc<AtomicI32>,
        profile: Arc<crate::env::fs::FsProfile>,
    ) -> super::Result<Fs> {
        let mut avail_features = (1u64 << VIRTIO_F_VERSION_1) | (1u64 << VIRTIO_RING_F_EVENT_IDX);
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) && profile.irq_read_ack {
            avail_features |= super::super::FS_IRQ_READ_ACK;
            if profile.queue_handoff != QueueHandoff::Off
                && device_config.fs_id == "/dev/root"
                && !device_config.read_only
                && !device_config.managed
                && device_config.overlay.is_none()
                && device_config.shm_size.is_none()
                && device_config.shared_dir.is_some()
                && can_run_handoff_peers()
            {
                avail_features |= match profile.queue_handoff {
                    QueueHandoff::Auto => AUTO_HANDOFF_FEATURE,
                    QueueHandoff::Forced => QUEUE_HANDOFF_FEATURE,
                    QueueHandoff::Off => 0,
                };
            }
        }

        let tag = device_config.fs_id.as_bytes();
        let mut config = VirtioFsConfig::default();
        config.tag[..tag.len()].copy_from_slice(tag);
        config.num_request_queues = profile.workers as u32;
        let queue_config =
            vec![QueueConfig::new(defs::QUEUE_SIZE); config.num_request_queues as usize + 1];

        let metadata_timeout = device_config.metadata_ttl;
        let fs_cfg = device_config
            .shared_dir
            .clone()
            .map(|root_dir| passthrough::Config {
                root_dir,
                semantics: device_config.semantics,
                attr_timeout: metadata_timeout,
                entry_timeout: metadata_timeout,
                // A nonzero TTL is the caller's exclusive-ownership promise;
                // synchronous writes then need no close-time FLUSH round trip.
                #[cfg(target_os = "linux")]
                no_flush: !metadata_timeout.is_zero(),
                ..Default::default()
            });

        let allow_idmap = matches!(device_config.semantics, PermissionSemantics::LinuxComplete);

        let inline_dispatch = (cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && profile.inline_metadata
            && !device_config.managed
            && device_config.overlay.is_none()
            && device_config.shm_size.is_none()
            && device_config.shared_dir.is_some())
        .then(super::worker::InlineDispatch::default);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if inline_dispatch.is_some()
            && avail_features & super::super::FS_IRQ_READ_ACK != 0
            && device_config.shared_dir.as_deref().is_some_and(|path| {
                nix::sys::statfs::statfs(path).is_ok_and(|fs| {
                    matches!(
                        fs.filesystem_type().0 as u32,
                        0xef53 | 0x5846_5342 | 0x9123_683e | 0x0102_1994
                    )
                })
            })
        {
            avail_features |= SMP_INLINE_FEATURES;
        }

        Ok(Fs {
            profile,
            avail_features,
            acked_features: 0,
            device_state: DeviceState::Inactive,
            config,
            queue_config,
            allow_idmap,
            shm_region: None,
            passthrough_cfg: fs_cfg,
            overlay_cfg: device_config.overlay.clone(),
            read_only: device_config.read_only,
            virtual_entries: device_config.virtual_entries.clone(),
            worker_thread: None,
            inline_dispatch,
            parked_worker: None,
            freeze_requested: false,
            restore: None,
            worker_stopfd: EventFd::new(EFD_NONBLOCK).map_err(FsError::EventFd)?,
            exit_code,
            #[cfg(target_os = "macos")]
            map_sender: None,
        })
    }

    pub fn id(&self) -> &str {
        defs::FS_DEV_ID
    }

    pub(crate) fn configure_request_queues(&mut self, count: usize) -> Result<(), String> {
        if self.is_activated() || !(1..=8).contains(&count) {
            return Err("invalid filesystem queue topology or lifecycle".into());
        }
        self.config.num_request_queues = count as u32;
        self.queue_config = vec![QueueConfig::new(defs::QUEUE_SIZE); count + 1];
        Ok(())
    }

    pub(crate) fn restore_transport(&mut self, count: usize, offered: u64) -> Result<(), String> {
        self.configure_request_queues(count)?;
        // Preserve the source's optional doorbells and vendor ID even before DRIVER_OK.
        // Never add a capability disallowed by this host; MMIO checks exact equality.
        self.avail_features &= offered
            | !(super::super::FS_IRQ_READ_ACK | HANDOFF_FEATURES | SMP_INLINE_FEATURES);
        if offered & INLINE_METADATA_FEATURE == 0 {
            self.inline_dispatch = None;
        }
        Ok(())
    }

    pub fn set_shm_region(&mut self, shm_region: VirtioShmRegion) {
        self.shm_region = Some(shm_region);
        self.avail_features &= !HANDOFF_FEATURES;
    }
    pub(crate) fn set_managed(&mut self, managed: bool) {
        if let Some(cfg) = self.passthrough_cfg.as_mut() {
            cfg.managed = managed;
        }
        if managed {
            self.avail_features &= !HANDOFF_FEATURES;
        }
    }

    fn queue_handoff_selected(&self) -> QueueHandoff {
        let selected = self.avail_features & self.acked_features;
        let required = super::super::FS_IRQ_READ_ACK | (1 << VIRTIO_F_VERSION_1);
        if selected & required != required || selected & (1 << VIRTIO_RING_F_EVENT_IDX) != 0 {
            return QueueHandoff::Off;
        }
        match selected & HANDOFF_FEATURES {
            AUTO_HANDOFF_FEATURE => QueueHandoff::Auto,
            QUEUE_HANDOFF_FEATURE => QueueHandoff::Forced,
            _ => QueueHandoff::Off,
        }
    }

    pub fn set_export_table(&mut self, export_table: ExportTable) -> u64 {
        static FS_UNIQUE_ID: AtomicU64 = AtomicU64::new(0);

        let Some(cfg) = self.passthrough_cfg.as_mut() else {
            // NullFs-backed devices have no passthrough config and don't
            // participate in cross-domain fd export. Consume (and waste) an
            // fsid so numbering stays dense, but don't store the table.
            return FS_UNIQUE_ID.fetch_add(1, Ordering::Relaxed);
        };
        cfg.export_fsid = FS_UNIQUE_ID.fetch_add(1, Ordering::Relaxed);
        cfg.export_table = Some(export_table);

        cfg.export_fsid
    }

    #[cfg(target_os = "macos")]
    pub fn set_map_sender(&mut self, map_sender: Sender<WorkerMessage>) {
        self.map_sender = Some(map_sender);
    }
}

impl VirtioDevice for Fs {
    fn prepare_inline_queue_kick(
        &self,
        queue: usize,
        event: &Arc<EventFd>,
    ) -> Option<crate::devices::bus::WriteAction> {
        let selected = self.acked_features & self.avail_features();
        if !(REQ_INDEX..self.queue_config.len()).contains(&queue)
            || selected & INLINE_METADATA_FEATURE == 0
            || self.freeze_requested
        {
            return None;
        }
        let getattr_only = selected & SMP_INLINE_FEATURES == SMP_INLINE_GETATTR_FEATURE;
        let attempt = self
            .inline_dispatch
            .as_ref()
            .filter(|_| self.queue_handoff_selected() != QueueHandoff::Forced)
            .and_then(|dispatch| dispatch.prepare(queue, getattr_only));
        let event = event.clone();
        Some(Box::new(move || {
            if !attempt.is_some_and(|finish| finish()) {
                event.write(1).unwrap();
            }
        }))
    }

    fn freeze(&mut self) -> Result<bool, String> {
        if matches!(self.overlay_cfg, Some(OverlaySource::Deferred(_))) {
            return Err("deferred-root filesystem freeze unsupported".into());
        }
        if self.shm_region.is_some() {
            return Err("filesystem DAX/SHM freeze unsupported".into());
        }
        if self.parked_worker.is_some() || !self.is_activated() {
            return Ok(true);
        }
        let worker = self
            .worker_thread
            .as_ref()
            .ok_or("active filesystem worker missing")?;
        if !self.freeze_requested {
            self.worker_stopfd.write(1).map_err(|e| e.to_string())?;
            self.freeze_requested = true;
        }
        if !worker.is_finished() {
            return Ok(false);
        }
        self.parked_worker = Some(
            self.worker_thread
                .take()
                .unwrap()
                .join()
                .map_err(|_| "filesystem worker panicked")?,
        );
        Ok(true)
    }
    fn thaw(&mut self) -> Result<(), String> {
        if self.freeze_requested && self.worker_thread.is_some() {
            return Err("filesystem freeze still pending".into());
        }
        if let Some(worker) = self.parked_worker.take() {
            self.worker_thread = Some(worker.run());
        }
        self.freeze_requested = false;
        Ok(())
    }
    fn capture_state(&self) -> Result<super::super::DeviceSnapshot, String> {
        if self.is_activated() {
            let (queues, server) = self
                .parked_worker
                .as_ref()
                .ok_or("filesystem worker must be frozen")?
                .capture_state()
                .map_err(|e| e.to_string())?;
            return Ok(super::super::DeviceSnapshot {
                queues: Some(queues),
                state: super::super::DeviceSnapshotState::Fs {
                    tag: self.config.tag.to_vec(),
                    allow_idmap: self.allow_idmap,
                    server: Box::new(server),
                },
            });
        }
        Err("inactive filesystem snapshot unsupported".into())
    }
    fn restore_state(&mut self, state: &super::super::DeviceSnapshotState) -> Result<(), String> {
        if self.is_activated() || self.worker_thread.is_some() || self.parked_worker.is_some() {
            return Err("filesystem restore requires a fresh device".into());
        }
        let super::super::DeviceSnapshotState::Fs {
            tag,
            allow_idmap,
            server,
        } = state
        else {
            return Err("filesystem state type mismatch".into());
        };
        if tag.as_slice() != self.config.tag || *allow_idmap != self.allow_idmap {
            return Err("filesystem tag or idmap mismatch".into());
        }
        self.restore = Some((**server).clone());
        Ok(())
    }

    fn avail_features(&self) -> u64 {
        let inline = self.inline_dispatch.is_some()
            && self.shm_region.is_none()
            && self
                .passthrough_cfg
                .as_ref()
                .is_some_and(|cfg| !cfg.managed);
        // FUSE bit 41 also means io_uring. This bit advertises the protocol;
        // the server checks directory eligibility before serving READINDEX.
        let read_index = self.profile.rngk_readindex
            && self.profile.guest_cache
            && !self.profile.host_writeback
            && self.overlay_cfg.as_ref().is_some_and(|overlay| {
                self.profile.logical_directory_cache
                    || matches!(
                        overlay,
                        OverlaySource::Config(cfg)
                            if !cfg.lower_mutability.is_empty()
                                && cfg.lower_mutability.iter().all(|m| {
                                    *m == pvisor_overlay_core::LayerMutability::Immutable
                                })
                    )
            })
            && self.shm_region.is_none();
        // This advertises the OPEN wire format, not stability of the merged namespace.
        // OverlayFs qualifies the selected layer, descriptor and session separately.
        let data_objects = cfg!(target_os = "linux")
            && self.profile.rust_native_guest
            && (self.profile.lower_data_cache || self.profile.logical_data_cache)
            && self.profile.guest_cache
            && !self.profile.host_writeback
            && self.overlay_cfg.is_some()
            && self.shm_region.is_none();
        // Only immutable_filesystem creates a read-only passthrough window.
        // Synthetic entries can have independent authorization and lifetimes.
        let immutable_lazy_open = cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && self.profile.rust_native_guest
            && self.profile.guest_cache
            && self.read_only
            && self.allow_idmap
            && self.shm_region.is_some()
            && self.overlay_cfg.is_none()
            && self.passthrough_cfg.is_some()
            && self.virtual_entries.is_empty();
        let offered = if inline {
            self.avail_features | INLINE_METADATA_FEATURE
        } else {
            self.avail_features & !SMP_INLINE_FEATURES
        };
        offered
            | if read_index { READ_INDEX_FEATURE } else { 0 }
            | if data_objects { DATA_OBJECT_FEATURE } else { 0 }
            | if immutable_lazy_open {
                IMMUTABLE_LAZY_OPEN_FEATURE
            } else {
                0
            }
    }

    fn acked_features(&self) -> u64 {
        self.acked_features
    }

    fn set_acked_features(&mut self, acked_features: u64) {
        self.acked_features = acked_features
    }

    fn device_type(&self) -> u32 {
        uapi::VIRTIO_ID_FS
    }

    fn device_name(&self) -> &str {
        "fs"
    }

    fn queue_config(&self) -> &[QueueConfig] {
        &self.queue_config
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        super::super::device::read_config_space(self.config.as_slice(), offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        warn!(
            "fs: guest driver attempted to write device config (offset={:x}, len={:x})",
            offset,
            data.len()
        );
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: InterruptTransport,
        queues: Vec<DeviceQueue>,
    ) -> ActivateResult {
        if queues.len() != self.queue_config.len() {
            return Err(ActivateError::BadActivate);
        }
        if self.worker_thread.is_some() {
            panic!("virtio_fs: worker thread already exists");
        }

        // Extract queues and eventfds from DeviceQueues.
        let mut worker_queues = Vec::with_capacity(queues.len());
        let mut queue_evts = Vec::with_capacity(queues.len());
        for (index, mut dq) in queues.into_iter().enumerate() {
            if index >= REQ_INDEX {
                dq.queue.fs_handoff = self.queue_handoff_selected();
            }
            worker_queues.push(dq.queue);
            queue_evts.push(dq.event);
        }

        let virtual_entries = self.virtual_entries.clone();
        let worker = FsWorker::new(super::worker::FsWorkerConfig {
            profile: self.profile.clone(),
            fs_tag: String::from_utf8_lossy(&self.config.tag)
                .trim_end_matches('\0')
                .into(),
            queues: worker_queues,
            queue_evts,
            interrupt: interrupt.clone(),
            mem: mem.clone(),
            allow_idmap: self.allow_idmap,
            shm_region: self.shm_region.clone(),
            passthrough_cfg: self.passthrough_cfg.clone(),
            overlay_cfg: self.overlay_cfg.clone(),
            read_only: self.read_only,
            virtual_entries,
            stop_fd: self.worker_stopfd.try_clone().unwrap(),
            exit_code: self.exit_code.clone(),
            restoring: self.restore.is_some(),
            #[cfg(target_os = "macos")]
            map_sender: self.map_sender.clone(),
        })
        .map_err(|e| {
            error!("virtio_fs: failed to create worker: {}", e);
            ActivateError::BadActivate
        })?;
        let worker = worker.with_inline_dispatch(self.inline_dispatch.clone());
        if let Some(state) = self.restore.take() {
            worker.restore_state(&state).map_err(|error| {
                error!("virtio_fs: failed restoring worker: {error}");
                ActivateError::SnapshotRestore(error.to_string())
            })?;
            self.parked_worker = Some(worker);
            self.freeze_requested = true;
        } else {
            self.worker_thread = Some(worker.run());
        }

        self.device_state = DeviceState::Activated(mem, interrupt);
        Ok(())
    }

    fn is_activated(&self) -> bool {
        self.device_state.is_activated()
    }

    fn shm_region(&self) -> Option<&VirtioShmRegion> {
        self.shm_region.as_ref()
    }

    fn reset(&mut self) -> bool {
        if let Some(worker) = self.worker_thread.take() {
            let _ = self.worker_stopfd.write(1);
            if let Err(e) = worker.join() {
                error!("error waiting for worker thread: {e:?}");
            }
        }
        self.parked_worker = None;
        self.freeze_requested = false;
        {
            self.restore = None;
        }
        self.device_state = DeviceState::Inactive;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[rstest::rstest]
    #[case::immutable(true, true, true, true, true)]
    #[case::ordinary_readonly(true, true, false, true, false)]
    #[case::writable(true, false, true, true, false)]
    #[case::linux_firmware(false, true, true, true, false)]
    #[case::disabled(true, true, true, false, false)]
    fn immutable_lazy_open_offer(
        #[case] native: bool,
        #[case] read_only: bool,
        #[case] window: bool,
        #[case] cache: bool,
        #[case] offered: bool,
    ) {
        let profile = crate::env::fs::FsProfile::parse_for_guest(native, |key| {
            (key == crate::env::fs::GUEST_CACHE).then(|| if cache { "1" } else { "0" }.into())
        })
        .unwrap();
        let mut fs = Fs::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id: "share".into(),
                semantics: PermissionSemantics::LinuxComplete,
                shared_dir: Some("/shared".into()),
                shm_size: window.then_some(2 << 20),
                read_only,
                managed: false,
                metadata_ttl: Duration::ZERO,
                virtual_entries: vec![],
                overlay: None,
            },
            Arc::new(AtomicI32::new(0)),
            Arc::new(profile),
        )
        .unwrap();
        if window {
            fs.set_shm_region(VirtioShmRegion {
                host_addr: 0,
                guest_addr: 0,
                size: 2 << 20,
            });
        }
        assert_eq!(fs.avail_features() & IMMUTABLE_LAZY_OPEN_FEATURE != 0, offered);
    }

    #[rstest::rstest]
    #[case::physical(Some(true), &[], true)]
    #[case::mutable_without_opt_in(Some(false), &[], false)]
    #[case::logical(Some(false), &[(crate::env::fs::LOGICAL_DIRECTORY_CACHE, "1")], true)]
    #[case::passthrough(None, &[(crate::env::fs::LOGICAL_DIRECTORY_CACHE, "1")], false)]
    #[case::guest_cache_off(Some(true), &[(crate::env::fs::GUEST_CACHE, "0")], false)]
    #[case::readindex_off(Some(true), &[(crate::env::fs::RNGK_READINDEX, "0")], false)]
    #[case::host_writeback(Some(true), &[(crate::env::fs::HOST_WRITEBACK, "1")], false)]
    fn readindex_feature_offer(
        #[case] overlay: Option<bool>,
        #[case] settings: &[(&str, &str)],
        #[case] offered: bool,
    ) {
        use pvisor_overlay_core::LayerMutability::{Immutable, Mutable};
        let profile = crate::env::fs::FsProfile::parse(|key| {
            settings
                .iter()
                .find_map(|(name, value)| (*name == key).then(|| (*value).into()))
        })
        .unwrap();
        let semantics = PermissionSemantics::LinuxComplete;
        let fs = Fs::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id: "/dev/root".into(),
                semantics,
                shared_dir: overlay.is_none().then(|| "/shared".into()),
                shm_size: None,
                read_only: false,
                managed: false,
                metadata_ttl: Duration::ZERO,
                virtual_entries: vec![],
                overlay: overlay.map(|immutable| {
                    OverlaySource::Config(Box::new(OverlayConfig {
                        lower_dirs: vec!["/lower".into()],
                        lower_mutability: vec![if immutable { Immutable } else { Mutable }],
                        upper_dir: "/upper".into(),
                        work_dir: None,
                        preimage_dir: None,
                        apply_target: None,
                        baseline_lower: None,
                        baseline_content_index: None,
                        excluded_paths: vec![],
                        access_policy: Default::default(),
                        semantics,
                    }))
                }),
            },
            Arc::new(AtomicI32::new(0)),
            Arc::new(profile),
        )
        .unwrap();
        assert_eq!(fs.avail_features() & READ_INDEX_FEATURE != 0, offered);
    }

    #[test]
    fn caller_declared_metadata_ttl_applies_to_passthrough() {
        for semantics in [
            PermissionSemantics::LinuxComplete,
            PermissionSemantics::LinuxSimplified,
        ] {
            let profile = Arc::new(crate::env::fs::FsProfile::parse(|_| None).unwrap());
            let fs = Fs::new_with_profile(
                &crate::vmm::vmm_config::fs::FsDeviceConfig {
                    fs_id: "/dev/root".into(),
                    semantics,
                    shared_dir: Some("/root".into()),
                    shm_size: None,
                    read_only: false,
                    managed: false,
                    metadata_ttl: Duration::from_secs(1),
                    virtual_entries: vec![],
                    overlay: None,
                },
                Arc::new(AtomicI32::new(0)),
                profile,
            )
            .unwrap();
            let cfg = fs.passthrough_cfg.unwrap();
            assert_eq!(cfg.attr_timeout, Duration::from_secs(1));
            assert_eq!(cfg.entry_timeout, Duration::from_secs(1));
            #[cfg(target_os = "linux")]
            assert!(cfg.no_flush);
            assert_eq!(cfg.cache_policy, passthrough::CachePolicy::Auto);
        }
    }

    #[test]
    fn root_passthrough_default_keeps_zero_metadata_validity() {
        for read_only in [false, true] {
            for semantics in [
                PermissionSemantics::LinuxComplete,
                PermissionSemantics::LinuxSimplified,
            ] {
                let fs = Fs::new(
                    "/dev/root".into(),
                    semantics,
                    Some("/root".into()),
                    Arc::new(AtomicI32::new(0)),
                    read_only,
                    vec![],
                    None,
                )
                .unwrap();
                let cfg = fs.passthrough_cfg.unwrap();
                assert_eq!(cfg.attr_timeout, Duration::ZERO);
                assert_eq!(cfg.entry_timeout, Duration::ZERO);
                #[cfg(target_os = "linux")]
                assert!(!cfg.no_flush);
                assert_eq!(cfg.cache_policy, passthrough::CachePolicy::Auto);
            }
        }
    }

    #[test]
    fn managed_root_tag_keeps_zero_metadata_validity() {
        let profile = Arc::new(crate::env::fs::FsProfile::parse(|_| None).unwrap());
        let fs = Fs::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id: "/dev/root".into(),
                semantics: PermissionSemantics::LinuxComplete,
                shared_dir: Some("/root".into()),
                shm_size: None,
                read_only: false,
                managed: true,
                metadata_ttl: Duration::ZERO,
                virtual_entries: vec![],
                overlay: None,
            },
            Arc::new(AtomicI32::new(0)),
            profile,
        )
        .unwrap();
        let cfg = fs.passthrough_cfg.unwrap();
        assert_eq!(cfg.attr_timeout, Duration::ZERO);
        assert_eq!(cfg.entry_timeout, Duration::ZERO);
        #[cfg(target_os = "linux")]
        assert!(!cfg.no_flush);
    }

    #[test]
    fn passthrough_mounts_revalidate_metadata_without_disabling_mmap() {
        for read_only in [false, true] {
            for semantics in [
                PermissionSemantics::LinuxComplete,
                PermissionSemantics::LinuxSimplified,
            ] {
                let fs = Fs::new(
                    "shared".into(),
                    semantics,
                    Some("/shared".into()),
                    Arc::new(AtomicI32::new(0)),
                    read_only,
                    vec![],
                    None,
                )
                .unwrap();
                let cfg = fs.passthrough_cfg.unwrap();
                assert_eq!(cfg.attr_timeout, Duration::ZERO);
                assert_eq!(cfg.entry_timeout, Duration::ZERO);
                #[cfg(target_os = "linux")]
                assert!(!cfg.no_flush);
                assert_eq!(cfg.cache_policy, passthrough::CachePolicy::Auto);
            }
        }
    }

    #[rstest::rstest]
    #[case::new_multiqueue(4, None, true, true, true)]
    #[case::old_single_queue(1, Some(INLINE_METADATA_FEATURE), true, true, false)]
    #[case::old_multiqueue(4, Some(0), true, false, false)]
    #[case::saved_irq_only(4, Some(crate::devices::virtio::FS_IRQ_READ_ACK), true, false, true)]
    #[case::saved_getattr_only(
        4,
        Some(INLINE_METADATA_FEATURE | SMP_INLINE_GETATTR_FEATURE | crate::devices::virtio::FS_IRQ_READ_ACK),
        true,
        true,
        true
    )]
    #[case::cannot_restore_disabled_inline(1, Some(INLINE_METADATA_FEATURE), false, false, false)]
    fn transport_feature_offer(
        #[case] queues: usize,
        #[case] saved: Option<u64>,
        #[case] enabled: bool,
        #[case] inline: bool,
        #[case] irq: bool,
    ) {
        use crate::env::fs;

        let profile = fs::FsProfile::parse(|key| match key {
            fs::WORKERS => Some("4".into()),
            fs::INLINE_METADATA if !enabled => Some("0".into()),
            _ => None,
        })
        .unwrap();
        let mut fs = Fs::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id: "shared".into(),
                semantics: PermissionSemantics::LinuxComplete,
                shared_dir: Some("/shared".into()),
                shm_size: None,
                read_only: false,
                managed: false,
                metadata_ttl: Duration::ZERO,
                virtual_entries: vec![],
                overlay: None,
            },
            Arc::new(AtomicI32::new(0)),
            Arc::new(profile),
        )
        .unwrap();
        let kvm = cfg!(all(target_os = "linux", target_arch = "x86_64"));
        // Fix the host offer for this test rather than depending on `/shared`'s filesystem.
        if kvm && enabled {
            fs.avail_features |= SMP_INLINE_FEATURES;
        }
        if let Some(offered) = saved {
            fs.restore_transport(queues, offered).unwrap();
        }
        assert_eq!(fs.queue_config.len(), queues + 1);
        assert_eq!(
            fs.avail_features() & INLINE_METADATA_FEATURE != 0,
            kvm && inline
        );
        assert_eq!(
            fs.avail_features() & crate::devices::virtio::FS_IRQ_READ_ACK != 0,
            kvm && irq
        );
        assert_eq!(
            fs.avail_features() & SMP_INLINE_FEATURES,
            if kvm && inline {
                saved.unwrap_or(SMP_INLINE_FEATURES) & SMP_INLINE_FEATURES
            } else {
                0
            }
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[rstest::rstest]
    #[case::unavailable(&[], false)]
    #[case::one_core(&["0,8\n"], false)]
    #[case::smt_only(&["0,8\n", "0,8\n"], false)]
    #[case::missing_group_not_a_core(&["\n", "0,8\n"], false)]
    #[case::different_cores(&["0,8\n", "0,8\n", "2,10\n"], true)]
    fn handoff_needs_two_known_cores(#[case] groups: &[&str], #[case] eligible: bool) {
        assert_eq!(
            has_distinct_core_groups(groups.iter().map(|g| (*g).to_owned())),
            eligible
        );
    }

    #[rstest::rstest]
    #[case::default(None, QUEUE_HANDOFF_FEATURE, QueueHandoff::Forced)]
    #[case::forced(Some("1"), QUEUE_HANDOFF_FEATURE, QueueHandoff::Forced)]
    #[case::auto(Some("auto"), AUTO_HANDOFF_FEATURE, QueueHandoff::Auto)]
    fn queue_handoff_requires_a_host_offer_and_compatible_ack(
        #[case] setting: Option<&str>,
        #[case] feature: u64,
        #[case] mode: QueueHandoff,
    ) {
        use crate::env::fs;
        let private = feature | super::super::super::FS_IRQ_READ_ACK;
        let required = private | (1 << VIRTIO_F_VERSION_1);
        let profile = Arc::new(
            fs::FsProfile::parse(|key| match key {
                fs::QUEUE_HANDOFF => setting.map(Into::into),
                _ => None,
            })
            .unwrap(),
        );
        let mut config = crate::vmm::vmm_config::fs::FsDeviceConfig {
            fs_id: "/dev/root".into(),
            semantics: PermissionSemantics::LinuxComplete,
            shared_dir: Some("/shared".into()),
            shm_size: None,
            read_only: false,
            managed: false,
            metadata_ttl: Duration::ZERO,
            virtual_entries: vec![],
            overlay: None,
        };
        let make = |cfg: &crate::vmm::vmm_config::fs::FsDeviceConfig| {
            Fs::new_with_profile(cfg, Arc::new(AtomicI32::new(0)), profile.clone()).unwrap()
        };
        let mut dev = make(&config);
        let eligible = can_run_handoff_peers();
        assert_eq!(dev.avail_features() & HANDOFF_FEATURES, if eligible { feature } else { 0 });
        for ack in [
            0,
            feature,
            required ^ HANDOFF_FEATURES,
            private,
            required | (1 << VIRTIO_RING_F_EVENT_IDX),
        ] {
            dev.set_acked_features(ack);
            assert_eq!(dev.queue_handoff_selected(), QueueHandoff::Off);
        }
        dev.set_acked_features(required);
        assert_eq!(dev.queue_handoff_selected(), if eligible { mode } else { QueueHandoff::Off });
        dev.restore_transport(1, !feature).unwrap();
        assert_eq!(dev.queue_handoff_selected(), QueueHandoff::Off);

        config.read_only = true;
        assert_eq!(make(&config).avail_features() & HANDOFF_FEATURES, 0);
        config.read_only = false;
        config.managed = true;
        assert_eq!(make(&config).avail_features() & HANDOFF_FEATURES, 0);
        config.managed = false;
        config.fs_id = "bind".into();
        assert_eq!(make(&config).avail_features() & HANDOFF_FEATURES, 0);
    }

    #[test]
    fn request_queue_configuration_preserves_hiprio_and_rejects_invalid_counts() {
        let profile = Arc::new(
            crate::env::fs::FsProfile::parse(|key| {
                (key == crate::env::fs::WORKERS).then(|| "8".into())
            })
            .unwrap(),
        );
        let mut fs = Fs::new_with_profile(
            &crate::vmm::vmm_config::fs::FsDeviceConfig {
                fs_id: "queue-test".into(),
                semantics: PermissionSemantics::LinuxComplete,
                shared_dir: None,
                shm_size: None,
                read_only: false,
                managed: false,
                metadata_ttl: Duration::ZERO,
                virtual_entries: vec![],
                overlay: None,
            },
            Arc::new(AtomicI32::new(0)),
            profile.clone(),
        )
        .unwrap();
        assert_eq!(fs.queue_config().len(), 9);
        fs.configure_request_queues(3).unwrap();
        assert_eq!(profile.workers, 8);
        let count = fs.config.num_request_queues;
        assert_eq!(count, 3);
        assert_eq!(fs.queue_config().len(), 4);
        assert!(fs
            .queue_config()
            .iter()
            .all(|queue| queue.size == defs::QUEUE_SIZE));
        assert!(fs.configure_request_queues(0).is_err());
        assert!(fs.configure_request_queues(9).is_err());
        assert_eq!(fs.queue_config().len(), 4);
    }
}
