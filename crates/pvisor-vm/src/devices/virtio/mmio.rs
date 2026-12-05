// Copyright 2018 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//
// Portions Copyright 2017 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the THIRD-PARTY file.

use std::fmt::{Display, Formatter};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::utils::eventfd::EFD_NONBLOCK;
use virtio_bindings::virtio_ring::VIRTIO_RING_F_EVENT_IDX;

use super::device_status;
use super::*;
use crate::devices::bus::{BusDevice, WriteAction};
use crate::devices::legacy::IrqChip;
use crate::utils::{byte_order, eventfd::EventFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const VENDOR_ID: u32 = 0;
const PVISOR_VENDOR_ID: u32 = u32::from_le_bytes(*b"pVis");
pub(super) const FS_IRQ_READ_ACK: u64 = 1 << 22;
// Private virtio-fs configuration word, not a standard transport register.
const FS_IRQ_TAKE: u64 = 0x1fc;
const INLINE_KICK: u32 = 1 << 31;

//required by the virtio mmio device register layout at offset 0 from base
const MMIO_MAGIC_VALUE: u32 = 0x7472_6976;

//current version specified by the mmio standard (legacy devices used 1 here)
const MMIO_VERSION: u32 = 2;

#[derive(Debug)]
pub enum CreateMmioTransportError {
    CreateInterruptEventFd(io::Error),
}

impl Display for CreateMmioTransportError {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            CreateMmioTransportError::CreateInterruptEventFd(err) => {
                write!(f, "failed to create interrupt eventfd: {err}")
            }
        }
    }
}

/// Implements the
/// [MMIO](http://docs.oasis-open.org/virtio/virtio/v1.0/cs04/virtio-v1.0-cs04.html#x1-1090002)
/// transport for virtio devices.
///
/// This requires 3 points of installation to work with a VM:
///
/// 1. Mmio reads and writes must be sent to this device at what is referred to here as MMIO base.
/// 1. `Mmio::queue_evts` must be installed at `virtio::NOTIFY_REG_OFFSET` offset from the MMIO
///    base. Each event in the array must be signaled if the index is written at that offset.
/// 1. `Mmio::interrupt_evt` must signal an interrupt that the guest driver is listening to when it
///    is written to.
///
/// Typically one page (4096 bytes) of MMIO address space is sufficient to handle this transport
/// and inner virtio device.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MmioSnapshot {
    version: u32,
    device_type: u32,
    avail_features: u64,
    acked_features: u64,
    features_select: u32,
    acked_features_select: u32,
    queue_select: u32,
    device_status: u32,
    config_generation: u32,
    shm_region_select: u32,
    interrupt_status: u32,
    irq_line: Option<u32>,
    queues: Option<Vec<QueueSnapshot>>,
    device: DeviceSnapshot,
}

impl MmioSnapshot {
    pub(crate) fn rebind_vsock_listener(
        &mut self,
        port: u32,
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> Result<bool, String> {
        if let super::DeviceSnapshotState::Vsock(vsock) = &mut self.device.state {
            vsock.rebind_listener(port, source, destination)
        } else {
            Ok(false)
        }
    }
    /// Recreate the queue layout and optional feature offer before registering kick eventfds.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub(crate) fn filesystem_transport(
        &self,
        expected_tag: &[u8],
    ) -> Result<Option<(usize, u64)>, String> {
        let DeviceSnapshotState::Fs { tag, .. } = &self.device.state else {
            return Ok(None);
        };
        let end = tag.iter().position(|byte| *byte == 0).unwrap_or(tag.len());
        if &tag[..end] != expected_tag {
            return Ok(None);
        }
        let queues = self
            .device
            .queues
            .as_ref()
            .or(self.queues.as_ref())
            .ok_or("filesystem snapshot has no queues")?;
        if !(2..=9).contains(&queues.len()) {
            return Err("invalid filesystem snapshot queue count".into());
        }
        Ok(Some((queues.len() - 1, self.avail_features)))
    }

    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_exclusions(
        &mut self,
        tag: &[u8],
        excluded_paths: &[std::path::PathBuf],
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_overlay_exclusions(excluded_paths)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Rebind a matching overlay's audit identity without changing its rules.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_policy(
        &mut self,
        tag: &[u8],
        policy: &pvisor_overlay_core::FileAccessPolicy,
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_overlay_policy(policy)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Rebind all backing layers of a matching filesystem to separately
    /// verified full copies. The coordinator requires exactly one match per tag.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_layers(
        &mut self,
        tag: &[u8],
        copies: &[(std::path::PathBuf, std::path::PathBuf)],
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_owned_layers(copies)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Rebind private copies while retaining leased immutable stage bases.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_stage(
        &mut self,
        tag: &[u8],
        copies: &[(std::path::PathBuf, std::path::PathBuf)],
        immutable_lowers: &[std::path::PathBuf],
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_stage(copies, immutable_lowers)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Rebind verified private copies plus explicitly shared read-only lowers.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_shared_lowers(
        &mut self,
        tag: &[u8],
        copies: &[(std::path::PathBuf, std::path::PathBuf)],
        shared_lowers: &[std::path::PathBuf],
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_shared_readonly_layers(copies, shared_lowers)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Normalize only the protected single-lower workspace seed profile.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn prepare_protected_workspace_seed(&mut self, tag: &[u8]) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.prepare_protected_workspace_seed()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Verify original frozen filesystem identities and content without rebinding.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn verify_frozen_filesystem_backing(&self, tag: &[u8]) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &self.device.state
        {
            if saved_tag == tag {
                server.verify_frozen_backing()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Frozen supervisor relocation of selected immutable lowers only.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_lower_copies(
        &mut self,
        tag: &[u8],
        copies: &[(std::path::PathBuf, std::path::PathBuf)],
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_shared_lower_copies(copies)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Explicit relocation of a single filesystem binding after the caller
    /// verifies an independently owned environment copy. Other devices are
    /// untouched; the coordinator must require exactly one matching binding.
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn rebind_filesystem_copy(
        &mut self,
        tag: &[u8],
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> std::io::Result<bool> {
        if let super::DeviceSnapshotState::Fs {
            tag: saved_tag,
            server,
            ..
        } = &mut self.device.state
        {
            if saved_tag == tag {
                server.rebind_owned_copy(source, destination)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub struct MmioTransport {
    device: Arc<Mutex<dyn VirtioDevice>>,
    // The register where feature bits are stored.
    pub(crate) features_select: u32,
    // The register where features page is selected.
    pub(crate) acked_features_select: u32,
    pub(crate) queue_select: u32,
    pub(crate) device_status: u32,
    pub(crate) config_generation: u32,
    mem: GuestMemoryMmap,
    // Queues owned by the transport during negotiation.
    // These are moved to the device on activation.
    queues: Option<Vec<Queue>>,
    // Queue eventfds - kept by transport to send notifications.
    // Arc clones are passed to the device on activation.
    queue_evts: Vec<Arc<EventFd>>,
    // Stored queue config from device for recreating queues after reset.
    queue_config: Vec<QueueConfig>,
    shm_region_select: u32,
    interrupt: InterruptTransport,
    fs_irq_read_ack_offered: bool,
}

struct InterruptTransportInner {
    log_target: String,
    status: AtomicUsize,
    event: EventFd,
    intc: IrqChip,
    irq_line: Option<u32>,
    idle: Option<Arc<crate::guest_idle::IdleGate>>,
}

#[derive(Clone)]
pub struct InterruptTransport(Arc<InterruptTransportInner>);

impl InterruptTransport {
    pub fn new(intc: IrqChip, log_target: String) -> Result<Self, CreateMmioTransportError> {
        Ok(Self(Arc::new(InterruptTransportInner {
            log_target,
            status: AtomicUsize::new(0),
            event: EventFd::new(0).map_err(CreateMmioTransportError::CreateInterruptEventFd)?,
            intc,
            irq_line: None,
            idle: None,
        })))
    }

    pub fn status(&self) -> &AtomicUsize {
        &self.0.status
    }

    pub fn event(&self) -> &EventFd {
        &self.0.event
    }

    pub fn intc(&self) -> &IrqChip {
        &self.0.intc
    }

    pub fn irq_line(&self) -> Option<u32> {
        self.0.irq_line
    }

    fn set_irq_line(&mut self, irq_line: u32) {
        debug!(target: &self.0.log_target, "set_irq_line: {irq_line}");
        match Arc::get_mut(&mut self.0) {
            None => {
                error!("Cannot change irq_line of activated device");
            }
            Some(interrupt) => {
                interrupt.irq_line = Some(irq_line);
            }
        }
    }

    fn try_signal(&self, status: u32) -> Result<(), crate::devices::Error> {
        if let Some(idle) = &self.0.idle {
            idle.wake("virtio_interrupt");
        }
        self.status().fetch_or(status as usize, Ordering::SeqCst);
        self.intc()
            .lock()
            .unwrap()
            .set_irq(self.0.irq_line, Some(&self.0.event))?;
        Ok(())
    }

    pub fn try_signal_used_queue(&self) -> Result<(), crate::devices::Error> {
        debug!(target: &self.0.log_target, "interrupt: signal_used_queue");
        self.try_signal(VIRTIO_MMIO_INT_VRING)
    }

    pub fn try_signal_config_change(&self) -> Result<(), crate::devices::Error> {
        debug!(target: &self.0.log_target, "interrupt: signal_config_change");
        self.try_signal(VIRTIO_MMIO_INT_CONFIG)
    }

    pub fn signal_used_queue(&self) {
        if let Err(e) = self.try_signal_used_queue() {
            warn!(target: &self.0.log_target, "Failed to signal used queue: {e:?}");
        }
    }

    pub fn signal_config_change(&self) {
        if let Err(e) = self.try_signal_config_change() {
            warn!(target: &self.0.log_target, "Failed to signal config change: {e:?}");
        }
    }
}

impl MmioTransport {
    /// Nonblocking pre-freeze channel probe while CPUs and workers run.
    pub fn snapshot_blocker(&self) -> Result<Option<String>, String> {
        match self.device.try_lock() {
            Ok(device) => device.snapshot_blocker(),
            Err(std::sync::TryLockError::WouldBlock) => Ok(Some("virtio_device_busy".into())),
            Err(_) => Err("virtio device poisoned".into()),
        }
    }

    /// Requires a parked CPU and frozen backend. A busy worker is an error,
    /// never wait on its lock while the memory gate is closed.
    /// Keep polling with the VMM lock released between calls. Close the RAM
    /// gate only after every device has returned true.
    pub fn freeze(&mut self) -> Result<bool, String> {
        match self.device.try_lock() {
            Ok(mut device) => device.freeze(),
            Err(std::sync::TryLockError::WouldBlock) => Ok(false),
            Err(_) => Err("virtio device poisoned".into()),
        }
    }

    /// Open the RAM gate before waking workers; resume CPUs last.
    pub fn thaw(&mut self) -> Result<(), String> {
        // Frozen event handlers can briefly hold this lock while consuming
        // activation notifications. Contention is not a failed restore. RAM
        // gate is already open and CPUs remain parked throughout this wait.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match self.device.try_lock() {
                Ok(mut device) => return device.thaw(),
                Err(std::sync::TryLockError::WouldBlock)
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err("virtio thaw lock timed out".into());
                }
                Err(_) => return Err("virtio device poisoned".into()),
            }
        }
    }

    pub fn capture_state(&self) -> Result<MmioSnapshot, String> {
        let device = self
            .device
            .try_lock()
            .map_err(|_| "virtio device busy or poisoned")?;
        if device.shm_region().is_some() {
            return Err("DAX/SHM snapshot unsupported".into());
        }
        let state = device.capture_state()?;
        if state.queues.is_some() != device.is_activated() {
            return Err("device queue ownership inconsistent".into());
        }
        Ok(MmioSnapshot {
            version: 1,
            device_type: device.device_type(),
            avail_features: device.avail_features(),
            acked_features: device.acked_features(),
            features_select: self.features_select,
            acked_features_select: self.acked_features_select,
            queue_select: self.queue_select,
            device_status: self.device_status,
            config_generation: self.config_generation,
            shm_region_select: self.shm_region_select,
            interrupt_status: self.interrupt.status().load(Ordering::SeqCst) as u32,
            irq_line: self.interrupt.irq_line(),
            queues: self
                .queues
                .as_ref()
                .map(|queues| queues.iter().map(Queue::capture_state).collect()),
            device: state,
        })
    }

    /// Fresh topology and RAM must already exist; all workers stay quiescent
    /// until the caller opens the memory gate. On error discard this destination.
    pub fn restore_state(&mut self, state: &MmioSnapshot) -> Result<(), String> {
        let mut device = self
            .device
            .try_lock()
            .map_err(|_| "virtio device busy or poisoned")?;
        let active = state.device.queues.is_some();
        if state.version != 1
            || state.device_type != device.device_type()
            || state.avail_features != device.avail_features()
            || state.acked_features & !state.avail_features != 0
            || state.irq_line != self.interrupt.irq_line()
            || state.interrupt_status & !3 != 0
            || device.is_activated()
            || device.shm_region().is_some()
            || active == state.queues.is_some()
            || active != (state.device_status & device_status::DRIVER_OK != 0)
        {
            return Err("virtio topology, features or lifecycle mismatch".into());
        }
        let saved = if active {
            state.device.queues.as_ref()
        } else {
            state.queues.as_ref()
        }
        .ok_or("missing virtqueues")?;
        if saved.len() != self.queue_config.len() {
            return Err("virtqueue count mismatch".into());
        }
        if active
            && saved.iter().any(|queue| {
                queue.event_idx_enabled
                    != (state.acked_features & (1 << VIRTIO_RING_F_EVENT_IDX) != 0)
            })
        {
            return Err("virtqueue notification feature mismatch".into());
        }
        let queues = saved
            .iter()
            .zip(&self.queue_config)
            .map(|(queue, cfg)| queue.restore(cfg.size, &self.mem))
            .collect::<Result<Vec<_>, _>>()?;
        device.restore_state(&state.device.state)?;
        device.set_acked_features(state.acked_features);
        if active {
            // Fresh restore owns RAM exclusively. Do not use Queue::len here:
            // it acquires the deliberately closed memory gate. Read only the
            // validated avail index to avoid inventing empty queue requests.
            let pending = queues
                .iter()
                .map(|queue| {
                    if !queue.ready {
                        return Ok(false);
                    }
                    let available: u16 = self
                        .mem
                        .read_obj(GuestAddress(queue.avail_ring.0 + 2))
                        .map_err(|e| e.to_string())?;
                    Ok(u16::from_le(available) != queue.next_avail.0)
                })
                .collect::<Result<Vec<_>, String>>()?;
            let queues = queues
                .into_iter()
                .zip(self.queue_evts.iter().cloned())
                .map(|(queue, event)| DeviceQueue::new(queue, event))
                .collect();
            device
                .activate(self.mem.clone(), self.interrupt.clone(), queues)
                .map_err(|error| format!("restored device activation: {error:?}"))?;
            // Host notification counters are not persisted. Wake workers to
            // inspect restored rings, including work submitted just before pause.
            for (event, pending) in self.queue_evts.iter().zip(pending) {
                if pending {
                    event.write(1).map_err(|e| e.to_string())?;
                }
            }
            self.queues = None;
        } else {
            self.queues = Some(queues);
        }
        self.features_select = state.features_select;
        self.acked_features_select = state.acked_features_select;
        self.queue_select = state.queue_select;
        self.device_status = state.device_status;
        self.config_generation = state.config_generation;
        self.shm_region_select = state.shm_region_select;
        self.interrupt
            .status()
            .store(state.interrupt_status as usize, Ordering::SeqCst);
        // Pending controller interrupts are restored separately. Do not inject twice.
        Ok(())
    }

    /// Constructs a new MMIO transport for the given virtio device.
    pub fn new(
        mem: GuestMemoryMmap,
        intc: IrqChip,
        device: Arc<Mutex<dyn VirtioDevice>>,
    ) -> Result<MmioTransport, CreateMmioTransportError> {
        let locked = device
            .try_lock()
            .expect("Mutex of VirtioDevice should not be locked when calling MmioTransport::new");

        let debug_log_target = format!("{}[{}]", module_path!(), locked.device_name());
        let queue_config: Vec<QueueConfig> = locked.queue_config().to_vec();
        #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
        let fs_irq_read_ack_offered =
            locked.device_type() == fs::TYPE_FS && locked.avail_features() & FS_IRQ_READ_ACK != 0;
        #[cfg(any(feature = "tee", feature = "aws-nitro"))]
        let fs_irq_read_ack_offered = false;
        drop(locked);

        let queues = Self::create_queues(&queue_config);
        let queue_evts = Self::create_queue_evts(queue_config.len())?;

        let mut interrupt = InterruptTransport::new(intc, debug_log_target)?;
        Arc::get_mut(&mut interrupt.0).unwrap().idle = super::memory_gate::idle_gate(&mem);
        Ok(MmioTransport {
            interrupt,
            device,
            features_select: 0,
            acked_features_select: 0,
            queue_select: 0,
            device_status: device_status::INIT,
            config_generation: 0,
            mem,
            queues: Some(queues),
            queue_evts,
            queue_config,
            shm_region_select: 0,
            fs_irq_read_ack_offered,
        })
    }

    /// Create queues from queue configuration.
    fn create_queues(queue_config: &[QueueConfig]) -> Vec<Queue> {
        queue_config.iter().map(|c| Queue::new(c.size)).collect()
    }

    /// Create eventfds for queue notifications.
    fn create_queue_evts(count: usize) -> Result<Vec<Arc<EventFd>>, CreateMmioTransportError> {
        let mut queue_evts = Vec::with_capacity(count);
        for _ in 0..count {
            queue_evts.push(Arc::new(
                EventFd::new(EFD_NONBLOCK)
                    .map_err(CreateMmioTransportError::CreateInterruptEventFd)?,
            ));
        }
        Ok(queue_evts)
    }

    /// Set the irq line for the device.
    /// NOTE: Can only be called when the device is not activated
    pub fn set_irq_line(&mut self, irq_line: u32) {
        self.interrupt.set_irq_line(irq_line);
    }

    pub fn interrupt_evt(&self) -> &EventFd {
        self.interrupt.event()
    }

    pub fn locked_device(&self) -> MutexGuard<'_, dyn VirtioDevice + 'static> {
        self.device.lock().expect("Poisoned device lock")
    }

    // Gets the encapsulated VirtioDevice.
    pub fn device(&self) -> Arc<Mutex<dyn VirtioDevice>> {
        self.device.clone()
    }

    /// Returns a reference to the queue eventfds. Used by the VMM to register
    /// queue notifications with KVM.
    pub fn queue_evts(&self) -> &[Arc<EventFd>] {
        &self.queue_evts
    }

    fn check_device_status(&self, set: u32, clr: u32) -> bool {
        self.device_status & (set | clr) == set
    }

    fn with_queue<U, F>(&self, d: U, f: F) -> U
    where
        F: FnOnce(&Queue) -> U,
    {
        match &self.queues {
            Some(queues) => match queues.get(self.queue_select as usize) {
                Some(queue) => f(queue),
                None => d,
            },
            None => d,
        }
    }

    fn with_queue_mut<F: FnOnce(&mut Queue)>(&mut self, f: F) -> bool {
        match &mut self.queues {
            Some(queues) => {
                if let Some(queue) = queues.get_mut(self.queue_select as usize) {
                    f(queue);
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    fn update_queue_field<F: FnOnce(&mut Queue)>(&mut self, f: F) {
        if self.check_device_status(device_status::FEATURES_OK, device_status::FAILED) {
            // Activation is not checked here; only the device status gates updates.
            self.with_queue_mut(f);
        } else {
            warn!(
                "update virtio queue in invalid state 0x{:x}",
                self.device_status
            );
        }
    }

    fn reset(&mut self) {
        if self.locked_device().is_activated() {
            debug!("reset device while it's still in active state");
        }
        self.locked_device().set_acked_features(0);
        self.features_select = 0;
        self.acked_features_select = 0;
        self.queue_select = 0;
        self.interrupt.0.status.store(0, Ordering::SeqCst);
        self.device_status = device_status::INIT;
        // Do not reset config_generation and keep it monotonically increasing.
        // Recreate queues from queue_config for the next negotiation cycle.
        // Queue event descriptors and their counters are reused without reset.
        self.queues = Some(Self::create_queues(&self.queue_config));
    }

    fn activate(&mut self) {
        let Some(queues) = self.queues.take() else {
            return;
        };

        let mut device_queues: Vec<DeviceQueue> = queues
            .into_iter()
            .zip(self.queue_evts.iter().cloned())
            .map(|(queue, event)| DeviceQueue::new(queue, event))
            .collect();

        let mut locked_device = self.locked_device();
        let event_idx_enabled =
            (locked_device.acked_features() & (1 << VIRTIO_RING_F_EVENT_IDX)) != 0;
        for dq in &mut device_queues {
            dq.queue.set_event_idx(event_idx_enabled);
        }
        locked_device
            .activate(self.mem.clone(), self.interrupt.clone(), device_queues)
            .expect("Failed to activate device");
    }

    /// Update device status according to the state machine defined by VirtIO Spec 1.0.
    /// Please refer to VirtIO Spec 1.0, section 2.1.1 and 3.1.1.
    ///
    /// The driver MUST update device status, setting bits to indicate the completed steps
    /// of the driver initialization sequence specified in 3.1. The driver MUST NOT clear
    /// a device status bit. If the driver sets the FAILED bit, the driver MUST later reset
    /// the device before attempting to re-initialize.
    #[allow(unused_assignments)]
    fn set_device_status(&mut self, status: u32) {
        use device_status::*;
        // match changed bits
        match !self.device_status & status {
            ACKNOWLEDGE if self.device_status == INIT => {
                self.device_status = status;
                if crate::startup_profile::enabled()
                    && self.locked_device().device_type() == console::TYPE_CONSOLE
                {
                    crate::startup_profile::Span::new("vmm.console_ack", "runner").complete(None);
                }
            }
            DRIVER if self.device_status == ACKNOWLEDGE => {
                self.device_status = status;
            }
            FEATURES_OK if self.device_status == (ACKNOWLEDGE | DRIVER) => {
                self.device_status = status;
            }
            DRIVER_OK if self.device_status == (ACKNOWLEDGE | DRIVER | FEATURES_OK) => {
                self.device_status = status;
                let device_activated = self.locked_device().is_activated();
                if !device_activated {
                    self.activate();
                }
            }
            _ if (status & FAILED) != 0 => {
                // TODO: notify backend driver to stop the device
                self.device_status |= FAILED;
            }
            _ if status == 0 => {
                if self.locked_device().is_activated() && !self.locked_device().reset() {
                    self.device_status |= FAILED;
                } else {
                    self.reset();
                }
            }
            _ => {
                warn!(
                    "invalid virtio driver status transition: 0x{:x} -> 0x{:x}",
                    self.device_status, status
                );
            }
        }
    }
}

impl BusDevice for MmioTransport {
    fn read(&mut self, _vcpuid: u64, offset: u64, data: &mut [u8]) {
        match offset {
            0x00..=0xff if data.len() == 4 => {
                let v = match offset {
                    0x0 => MMIO_MAGIC_VALUE,
                    0x04 => MMIO_VERSION,
                    0x08 => self.locked_device().device_type(),
                    0x0c if self.fs_irq_read_ack_offered => PVISOR_VENDOR_ID,
                    0x0c => VENDOR_ID,
                    0x10 => {
                        let mut features = self
                            .locked_device()
                            .avail_features_by_page(self.features_select);
                        if self.features_select == 1 {
                            features |= 0x1; // enable support of VirtIO Version 1
                        }
                        features
                    }
                    0x34 => self
                        .queue_config
                        .get(self.queue_select as usize)
                        .map_or(0, |c| c.size as u32),
                    0x44 => self.with_queue(0, |q| q.ready as u32),
                    0x60 => self.interrupt.status().load(Ordering::SeqCst) as u32,
                    0x70 => self.device_status,
                    0xfc => self.config_generation,
                    0xb0..=0xbc => {
                        // For no SHM region or invalid region the kernel looks for length of -1
                        let device = self.locked_device();
                        let (shm_base, shm_len) =
                            if self.shm_region_select != device.shm_region_id() {
                                (0, !0)
                            } else {
                                match device.shm_region() {
                                    Some(region) => (region.guest_addr, region.size as u64),
                                    None => (0, !0),
                                }
                            };
                        match offset {
                            0xb0 => shm_len as u32,
                            0xb4 => (shm_len >> 32) as u32,
                            0xb8 => shm_base as u32,
                            0xbc => (shm_base >> 32) as u32,
                            _ => {
                                error!("invalid shm region offset");
                                0
                            }
                        }
                    }
                    _ => {
                        warn!("unknown virtio mmio register read: 0x{offset:x}");
                        return;
                    }
                };
                byte_order::write_le_u32(data, v);
            }
            FS_IRQ_TAKE if self.fs_irq_read_ack_offered && data.len() == 4 => {
                let causes = if self.check_device_status(
                    device_status::FEATURES_OK | device_status::DRIVER_OK,
                    device_status::FAILED,
                ) && self.locked_device().acked_features() & FS_IRQ_READ_ACK != 0
                {
                    self.interrupt.status().swap(0, Ordering::SeqCst) as u32
                } else {
                    0
                };
                byte_order::write_le_u32(data, causes);
            }
            0x100..=0xfff => self.locked_device().read_config(offset - 0x100, data),
            _ => {
                warn!(
                    "invalid virtio mmio read: 0x{:x}:0x{:x}",
                    offset,
                    data.len()
                );
            }
        };
    }

    fn prepare_write(&mut self, vcpuid: u64, offset: u64, data: &[u8]) -> Option<WriteAction> {
        if offset == 0x50 && data.len() == 4 {
            let value = byte_order::read_le_u32(data);
            if value & INLINE_KICK != 0 {
                if !self.check_device_status(device_status::DRIVER_OK, device_status::FAILED) {
                    return None;
                }
                let queue = (value & !INLINE_KICK) as usize;
                let event = self.queue_evts.get(queue)?;
                return self.locked_device().prepare_inline_queue_kick(queue, event);
            }
        }
        self.write(vcpuid, offset, data);
        None
    }

    fn write(&mut self, _vcpuid: u64, offset: u64, data: &[u8]) {
        fn hi(v: &mut GuestAddress, x: u32) {
            *v = (*v & 0xffff_ffff) | (u64::from(x) << 32)
        }

        fn lo(v: &mut GuestAddress, x: u32) {
            *v = (*v & !0xffff_ffff) | u64::from(x)
        }

        match offset {
            0x00..=0xff if data.len() == 4 => {
                let v = byte_order::read_le_u32(data);
                match offset {
                    0x14 => self.features_select = v,
                    0x20 => {
                        if self.check_device_status(
                            device_status::DRIVER,
                            device_status::FEATURES_OK | device_status::FAILED,
                        ) {
                            self.locked_device()
                                .ack_features_by_page(self.acked_features_select, v);
                        } else {
                            warn!(
                                "ack virtio features in invalid state 0x{:x}",
                                self.device_status
                            );
                        }
                    }
                    0x24 => self.acked_features_select = v,
                    0x30 => self.queue_select = v,
                    0x38 => self.update_queue_field(|q| q.size = v as u16),
                    0x44 => self.update_queue_field(|q| q.ready = v == 1),
                    0x50 => {
                        // Queue notification - write to the eventfd for the specified queue.
                        if let Some(eventfd) = self.queue_evts.get(v as usize) {
                            eventfd.write(1).unwrap();
                        } else {
                            warn!("invalid queue index for notification: {v}");
                        }
                    }
                    0x64 => {
                        if self.check_device_status(device_status::DRIVER_OK, 0) {
                            self.interrupt
                                .status()
                                .fetch_and(!(v as usize), Ordering::SeqCst);
                        }
                    }
                    0x70 => self.set_device_status(v),
                    0x80 => self.update_queue_field(|q| lo(&mut q.desc_table, v)),
                    0x84 => self.update_queue_field(|q| hi(&mut q.desc_table, v)),
                    0x90 => self.update_queue_field(|q| lo(&mut q.avail_ring, v)),
                    0x94 => self.update_queue_field(|q| hi(&mut q.avail_ring, v)),
                    0xa0 => self.update_queue_field(|q| lo(&mut q.used_ring, v)),
                    0xa4 => self.update_queue_field(|q| hi(&mut q.used_ring, v)),
                    0xac => self.shm_region_select = v,
                    _ => {
                        warn!("unknown virtio mmio register write: 0x{offset:x}");
                    }
                }
            }
            0x100..=0xfff => {
                if self.check_device_status(device_status::DRIVER, device_status::FAILED) {
                    self.locked_device().write_config(offset - 0x100, data)
                } else {
                    warn!("can not write to device config data area before driver is ready");
                }
            }
            _ => {
                warn!(
                    "invalid virtio mmio write: 0x{:x}:0x{:x}",
                    offset,
                    data.len()
                );
            }
        }
    }

    fn interrupt(&self, irq_mask: u32) -> std::io::Result<()> {
        self.interrupt
            .status()
            .fetch_or(irq_mask as usize, Ordering::SeqCst);
        // interrupt_evt() is safe to unwrap because the inner interrupt_evt is initialized in the
        // constructor.
        // write() is safe to unwrap because the inner syscall is tailored to be safe as well.
        self.interrupt.event().write(1).unwrap();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::utils::byte_order::{read_le_u32, write_le_u32};

    use super::*;
    use crate::devices::legacy::DummyIrqChip;
    use vm_memory::GuestMemoryMmap;

    static QUEUE_CONFIG: [QueueConfig; 2] = [QueueConfig::new(16), QueueConfig::new(32)];

    pub(crate) struct DummyDevice {
        acked_features: u64,
        avail_features: u64,
        device_activated: bool,
        config_bytes: [u8; 0xeff],
        shm: Option<VirtioShmRegion>,
        shm_id: u32,
    }

    impl DummyDevice {
        pub(crate) fn new() -> Self {
            DummyDevice {
                acked_features: 0,
                avail_features: 0,
                device_activated: false,
                config_bytes: [0; 0xeff],
                shm: None,
                shm_id: 0,
            }
        }

        fn set_avail_features(&mut self, avail_features: u64) {
            self.avail_features = avail_features;
        }
    }

    impl VirtioDevice for DummyDevice {
        fn device_type(&self) -> u32 {
            123
        }

        fn device_name(&self) -> &str {
            "dummy"
        }

        fn read_config(&self, offset: u64, data: &mut [u8]) {
            device::read_config_space(&self.config_bytes, offset, data);
        }

        fn write_config(&mut self, offset: u64, data: &[u8]) {
            for (i, item) in data.iter().enumerate() {
                self.config_bytes[offset as usize + i] = *item;
            }
        }

        fn avail_features(&self) -> u64 {
            self.avail_features
        }

        fn acked_features(&self) -> u64 {
            self.acked_features
        }

        fn set_acked_features(&mut self, acked_features: u64) {
            self.acked_features = acked_features;
        }

        fn queue_config(&self) -> &[QueueConfig] {
            &QUEUE_CONFIG
        }

        fn activate(
            &mut self,
            _mem: GuestMemoryMmap,
            _interrupt: InterruptTransport,
            _queues: Vec<DeviceQueue>,
        ) -> ActivateResult {
            self.device_activated = true;
            Ok(())
        }

        fn is_activated(&self) -> bool {
            self.device_activated
        }

        fn shm_region(&self) -> Option<&VirtioShmRegion> {
            self.shm.as_ref()
        }

        fn shm_region_id(&self) -> u32 {
            self.shm_id
        }
    }

    fn set_device_status(d: &mut MmioTransport, status: u32) {
        let mut buf = [0; 4];
        write_le_u32(&mut buf[..], status);
        d.write(0, 0x70, &buf[..]);
    }

    #[test]
    fn test_new() {
        let m = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let dummy = DummyDevice::new();
        let mut d =
            MmioTransport::new(m, DummyIrqChip::new().into(), Arc::new(Mutex::new(dummy))).unwrap();

        // Queue events are owned by the transport, not the device.
        assert_eq!(d.queue_evts().len(), 2);

        d.queue_select = 0;
        assert_eq!(d.with_queue(0, Queue::get_max_size), 16);
        assert!(d.with_queue_mut(|q| q.size = 16));
        assert_eq!(d.queues.as_ref().unwrap()[d.queue_select as usize].size, 16);

        d.queue_select = 1;
        assert_eq!(d.with_queue(0, Queue::get_max_size), 32);
        assert!(d.with_queue_mut(|q| q.size = 16));
        assert_eq!(d.queues.as_ref().unwrap()[d.queue_select as usize].size, 16);

        d.queue_select = 2;
        assert_eq!(d.with_queue(0, Queue::get_max_size), 0);
        assert!(!d.with_queue_mut(|q| q.size = 16));
    }

    #[test]
    fn shared_memory_selection_exposes_only_the_device_region_id() {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let dummy = Arc::new(Mutex::new(DummyDevice::new()));
        dummy.lock().unwrap().shm = Some(VirtioShmRegion {
            host_addr: 0,
            guest_addr: 0x1234_5678_9000,
            size: 2 << 20,
        });
        let mut device =
            MmioTransport::new(memory, DummyIrqChip::new().into(), dummy.clone()).unwrap();
        let mut bytes = [0; 4];
        // Test both virtio-fs (0) and GPU host-visible (1) ID contracts.
        for id in [0, 1] {
            dummy.lock().unwrap().shm_id = id;
            for selected in [0, 1, 2, u32::MAX] {
                write_le_u32(&mut bytes, selected);
                device.write(0, 0xac, &bytes);
                device.read(0, 0xb0, &mut bytes);
                assert_eq!(
                    read_le_u32(&bytes),
                    if selected == id { 2 << 20 } else { u32::MAX }
                );
                device.read(0, 0xb4, &mut bytes);
                assert_eq!(
                    read_le_u32(&bytes),
                    if selected == id { 0 } else { u32::MAX }
                );
                device.read(0, 0xb8, &mut bytes);
                assert_eq!(
                    read_le_u32(&bytes),
                    if selected == id { 0x5678_9000 } else { 0 }
                );
                device.read(0, 0xbc, &mut bytes);
                assert_eq!(read_le_u32(&bytes), if selected == id { 0x1234 } else { 0 });
            }
        }
        dummy.lock().unwrap().shm = None;
        write_le_u32(&mut bytes, 1);
        device.write(0, 0xac, &bytes);
        device.read(0, 0xb0, &mut bytes);
        assert_eq!(read_le_u32(&bytes), u32::MAX);
    }

    #[test]
    fn test_bus_device_read() {
        let m = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        // The same device-specific bit on another device does not redefine its config space.
        let mut dummy = DummyDevice::new();
        dummy.set_avail_features(FS_IRQ_READ_ACK);
        dummy.config_bytes[0xfc..0x100].copy_from_slice(b"test");
        let mut d =
            MmioTransport::new(m, DummyIrqChip::new().into(), Arc::new(Mutex::new(dummy))).unwrap();

        let mut buf = vec![0xff, 0, 0xfe, 0];
        let buf_copy = buf.to_vec();

        // The following read shouldn't be valid, because the length of the buf is not 4.
        buf.push(0);
        d.read(0, 0, &mut buf[..]);
        assert_eq!(buf[..4], buf_copy[..]);

        buf.pop();

        d.read(0, 0, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), MMIO_MAGIC_VALUE);

        d.read(0, 0x04, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), MMIO_VERSION);

        d.read(0, 0x08, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), d.locked_device().device_type());

        d.read(0, 0x0c, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), VENDOR_ID);

        d.features_select = 0;
        d.read(0, 0x10, &mut buf[..]);
        assert_eq!(
            read_le_u32(&buf[..]),
            d.locked_device().avail_features_by_page(0)
        );

        d.features_select = 1;
        d.read(0, 0x10, &mut buf[..]);
        assert_eq!(
            read_le_u32(&buf[..]),
            d.locked_device().avail_features_by_page(1) | 0x1
        );

        d.read(0, 0x34, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), 16);

        d.read(0, 0x44, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), false as u32);

        d.interrupt.status().store(111, Ordering::SeqCst);
        d.read(0, FS_IRQ_TAKE, &mut buf);
        assert_eq!(&buf, b"test");
        d.read(0, 0x60, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), 111);

        d.read(0, 0x70, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), 0);

        d.config_generation = 5;
        d.read(0, 0xfc, &mut buf[..]);
        assert_eq!(read_le_u32(&buf[..]), 5);

        // This read shouldn't do anything, as it's past the readable generic registers, and
        // before the device specific configuration space. Btw, reads from the device specific
        // conf space are going to be tested a bit later, alongside writes.
        buf = buf_copy.to_vec();
        d.read(0, 0xfd, &mut buf[..]);
        assert_eq!(buf[..], buf_copy[..]);

        // Read from an invalid address in generic register range.
        d.read(0, 0xfb, &mut buf[..]);
        assert_eq!(buf[..], buf_copy[..]);

        // Read from an invalid length in generic register range.
        d.read(0, 0xfc, &mut buf[..3]);
        assert_eq!(buf[..], buf_copy[..]);
    }

    #[test]
    fn test_bus_device_write() {
        let m = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let dummy_dev = Arc::new(Mutex::new(DummyDevice::new()));
        let mut d = MmioTransport::new(m, DummyIrqChip::new().into(), dummy_dev.clone()).unwrap();
        let mut buf = vec![0; 5];
        write_le_u32(&mut buf[..4], 1);

        // Nothing should happen, because the slice len > 4.
        d.features_select = 0;
        d.write(0, 0x14, &buf[..]);
        assert_eq!(d.features_select, 0);

        buf.pop();

        assert_eq!(d.device_status, device_status::INIT);
        set_device_status(&mut d, device_status::ACKNOWLEDGE);

        // Acking features in invalid state shouldn't take effect.
        assert_eq!(d.locked_device().acked_features(), 0x0);
        d.acked_features_select = 0x0;
        write_le_u32(&mut buf[..], 1);
        d.write(0, 0x20, &buf[..]);
        assert_eq!(d.locked_device().acked_features(), 0x0);

        // Write to device specific configuration space should be ignored before setting device_status::DRIVER
        let buf1 = vec![1; 0xeff];
        for i in (0..0xeff).rev() {
            let mut buf2 = vec![0; 0xeff];

            d.write(0, 0x100 + i as u64, &buf1[i..]);
            d.read(0, 0x100, &mut buf2[..]);

            for item in buf2.iter().take(0xeff) {
                assert_eq!(*item, 0);
            }
        }

        set_device_status(&mut d, device_status::ACKNOWLEDGE | device_status::DRIVER);
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE | device_status::DRIVER
        );

        // Feature selection writes require ACKNOWLEDGE | DRIVER.
        d.features_select = 0;
        write_le_u32(&mut buf[..], 1);
        d.write(0, 0x14, &buf[..]);
        assert_eq!(d.features_select, 1);

        // Test acknowledging features on bus.
        d.acked_features_select = 0;
        write_le_u32(&mut buf[..], 0x124);

        // Set the device available features in order to make acknowledging possible.
        dummy_dev.lock().unwrap().set_avail_features(0x124);
        d.write(0, 0x20, &buf[..]);
        assert_eq!(d.locked_device().acked_features(), 0x124);

        d.acked_features_select = 0;
        write_le_u32(&mut buf[..], 2);
        d.write(0, 0x24, &buf[..]);
        assert_eq!(d.acked_features_select, 2);
        set_device_status(
            &mut d,
            device_status::ACKNOWLEDGE | device_status::DRIVER | device_status::FEATURES_OK,
        );

        // Acking features in invalid state shouldn't take effect.
        assert_eq!(d.locked_device().acked_features(), 0x124);
        d.acked_features_select = 0x0;
        write_le_u32(&mut buf[..], 1);
        d.write(0, 0x20, &buf[..]);
        assert_eq!(d.locked_device().acked_features(), 0x124);

        // Setup queues
        d.queue_select = 0;
        write_le_u32(&mut buf[..], 3);
        d.write(0, 0x30, &buf[..]);
        assert_eq!(d.queue_select, 3);

        d.queue_select = 0;
        assert_eq!(d.queues.as_ref().unwrap()[0].size, 0);
        write_le_u32(&mut buf[..], 16);
        d.write(0, 0x38, &buf[..]);
        assert_eq!(d.queues.as_ref().unwrap()[0].size, 16);

        assert!(!d.queues.as_ref().unwrap()[0].ready);
        write_le_u32(&mut buf[..], 1);
        d.write(0, 0x44, &buf[..]);
        assert!(d.queues.as_ref().unwrap()[0].ready);

        assert_eq!(d.queues.as_ref().unwrap()[0].desc_table.0, 0);
        write_le_u32(&mut buf[..], 123);
        d.write(0, 0x80, &buf[..]);
        assert_eq!(d.queues.as_ref().unwrap()[0].desc_table.0, 123);
        d.write(0, 0x84, &buf[..]);
        assert_eq!(
            d.queues.as_ref().unwrap()[0].desc_table.0,
            123 + (123 << 32)
        );

        assert_eq!(d.queues.as_ref().unwrap()[0].avail_ring.0, 0);
        write_le_u32(&mut buf[..], 124);
        d.write(0, 0x90, &buf[..]);
        assert_eq!(d.queues.as_ref().unwrap()[0].avail_ring.0, 124);
        d.write(0, 0x94, &buf[..]);
        assert_eq!(
            d.queues.as_ref().unwrap()[0].avail_ring.0,
            124 + (124 << 32)
        );

        assert_eq!(d.queues.as_ref().unwrap()[0].used_ring.0, 0);
        write_le_u32(&mut buf[..], 125);
        d.write(0, 0xa0, &buf[..]);
        assert_eq!(d.queues.as_ref().unwrap()[0].used_ring.0, 125);
        d.write(0, 0xa4, &buf[..]);
        assert_eq!(d.queues.as_ref().unwrap()[0].used_ring.0, 125 + (125 << 32));

        set_device_status(
            &mut d,
            device_status::ACKNOWLEDGE
                | device_status::DRIVER
                | device_status::FEATURES_OK
                | device_status::DRIVER_OK,
        );

        d.interrupt.status().store(0b10_1010, Ordering::Relaxed);
        write_le_u32(&mut buf[..], 0b111);
        d.write(0, 0x64, &buf[..]);
        assert_eq!(d.interrupt.status().load(Ordering::Relaxed), 0b10_1000);

        // Write to an invalid address in generic register range.
        write_le_u32(&mut buf[..], 0xf);
        d.config_generation = 0;
        d.write(0, 0xfb, &buf[..]);
        assert_eq!(d.config_generation, 0);

        // Write to an invalid length in generic register range.
        d.write(0, 0xfc, &buf[..2]);
        assert_eq!(d.config_generation, 0);

        // Here we test writes/read into/from the device specific configuration space.
        let buf1 = vec![1; 0xeff];
        for i in (0..0xeff).rev() {
            let mut buf2 = vec![0; 0xeff];

            d.write(0, 0x100 + i as u64, &buf1[i..]);
            d.read(0, 0x100, &mut buf2[..]);

            for item in buf2.iter().take(i) {
                assert_eq!(*item, 0);
            }

            assert_eq!(buf1[i..], buf2[i..]);
        }
    }

    #[test]
    fn test_bus_device_activate() {
        let m = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let mut d = MmioTransport::new(
            m,
            DummyIrqChip::new().into(),
            Arc::new(Mutex::new(DummyDevice::new())),
        )
        .unwrap();

        assert!(!d.locked_device().is_activated());
        assert_eq!(d.device_status, device_status::INIT);

        set_device_status(&mut d, device_status::ACKNOWLEDGE);
        set_device_status(&mut d, device_status::ACKNOWLEDGE | device_status::DRIVER);
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE | device_status::DRIVER
        );

        // invalid state transition should have no effect
        set_device_status(
            &mut d,
            device_status::ACKNOWLEDGE | device_status::DRIVER | device_status::DRIVER_OK,
        );
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE | device_status::DRIVER
        );

        set_device_status(
            &mut d,
            device_status::ACKNOWLEDGE | device_status::DRIVER | device_status::FEATURES_OK,
        );
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE | device_status::DRIVER | device_status::FEATURES_OK
        );

        let mut buf = [0; 4];
        let queue_len = d.queues.as_ref().unwrap().len();
        for q in 0..queue_len {
            d.queue_select = q as u32;
            write_le_u32(&mut buf[..], 16);
            d.write(0, 0x38, &buf[..]);
            write_le_u32(&mut buf[..], 1);
            d.write(0, 0x44, &buf[..]);
        }
        assert!(!d.locked_device().is_activated());

        // A couple of invalid writes; will trigger warnings; shouldn't activate the device.
        d.write(0, 0xa8, &buf[..]);
        d.write(0, 0x1000, &buf[..]);
        assert!(!d.locked_device().is_activated());

        set_device_status(
            &mut d,
            device_status::ACKNOWLEDGE
                | device_status::DRIVER
                | device_status::FEATURES_OK
                | device_status::DRIVER_OK,
        );
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE
                | device_status::DRIVER
                | device_status::FEATURES_OK
                | device_status::DRIVER_OK
        );
        assert!(d.locked_device().is_activated());
    }

    fn activate_device(d: &mut MmioTransport) {
        set_device_status(d, device_status::ACKNOWLEDGE);
        set_device_status(d, device_status::ACKNOWLEDGE | device_status::DRIVER);
        set_device_status(
            d,
            device_status::ACKNOWLEDGE | device_status::DRIVER | device_status::FEATURES_OK,
        );

        // Setup queue data structures
        let mut buf = [0; 4];
        let queues_count = d.queues.as_ref().unwrap().len();
        for q in 0..queues_count {
            d.queue_select = q as u32;
            write_le_u32(&mut buf[..], 16);
            d.write(0, 0x38, &buf[..]);
            write_le_u32(&mut buf[..], 1);
            d.write(0, 0x44, &buf[..]);
        }
        assert!(!d.locked_device().is_activated());

        set_device_status(
            d,
            device_status::ACKNOWLEDGE
                | device_status::DRIVER
                | device_status::FEATURES_OK
                | device_status::DRIVER_OK,
        );
        assert_eq!(
            d.device_status,
            device_status::ACKNOWLEDGE
                | device_status::DRIVER
                | device_status::FEATURES_OK
                | device_status::DRIVER_OK
        );
        assert!(d.locked_device().is_activated());
    }

    #[test]
    fn test_bus_device_reset() {
        let m = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();

        let mut d = MmioTransport::new(
            m,
            DummyIrqChip::new().into(),
            Arc::new(Mutex::new(DummyDevice::new())),
        )
        .unwrap();
        let mut buf = [0; 4];

        assert!(!d.locked_device().is_activated());
        assert_eq!(d.device_status, 0);
        activate_device(&mut d);

        // Marking device as FAILED should not affect device_activated state
        write_le_u32(&mut buf[..], 0x8f);
        d.write(0, 0x70, &buf[..]);
        assert_eq!(d.device_status, 0x8f);
        assert!(d.locked_device().is_activated());

        // Nothing happens when backend driver doesn't support reset
        write_le_u32(&mut buf[..], 0x0);
        d.write(0, 0x70, &buf[..]);
        assert_eq!(d.device_status, 0x8f);
        assert!(d.locked_device().is_activated());
    }

    #[test]
    fn test_get_avail_features() {
        let dummy_dev = DummyDevice::new();
        assert_eq!(dummy_dev.avail_features(), dummy_dev.avail_features);
    }

    #[test]
    fn test_get_acked_features() {
        let dummy_dev = DummyDevice::new();
        assert_eq!(dummy_dev.acked_features(), dummy_dev.acked_features);
    }

    #[test]
    fn test_set_acked_features() {
        let mut dummy_dev = DummyDevice::new();

        assert_eq!(dummy_dev.acked_features(), 0);
        dummy_dev.set_acked_features(16);
        assert_eq!(dummy_dev.acked_features(), dummy_dev.acked_features);
    }

    #[test]
    fn test_ack_features_by_page() {
        let mut dummy_dev = DummyDevice::new();
        dummy_dev.set_avail_features((1 << 32) | 24);
        dummy_dev.ack_features_by_page(1, 1);
        dummy_dev.ack_features_by_page(0, 16);
        dummy_dev.ack_features_by_page(0, 8);
        dummy_dev.ack_features_by_page(2, 0);
        assert_eq!(dummy_dev.acked_features(), (1 << 32) | 8);
    }

    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    #[rstest::rstest]
    #[case::default(None, None, true)]
    #[case::disabled(Some("0"), None, false)]
    #[case::enabled(Some("1"), None, true)]
    #[case::legacy_single_queue(None, Some(1 << 23), false)]
    #[case::legacy_multiqueue(None, Some(0), false)]
    #[case::restored(None, Some(FS_IRQ_READ_ACK), true)]
    fn fs_irq_read_ack_lifecycle(
        #[case] irq_ack: Option<&str>,
        #[case] saved: Option<u64>,
        #[case] offer: bool,
    ) {
        use crate::env::fs::{FsProfile, IRQ_READ_ACK};
        use crate::vmm::vmm_config::fs::FsDeviceConfig;
        use device_status::{ACKNOWLEDGE, DRIVER, DRIVER_OK, FAILED, FEATURES_OK};
        fn read(d: &mut MmioTransport, reg: u64) -> u32 {
            let mut data = [0; 4];
            d.read(0, reg, &mut data);
            u32::from_le_bytes(data)
        }

        let kvm = cfg!(all(target_os = "linux", target_arch = "x86_64"));
        let offer = kvm && offer;
        let profile = FsProfile::parse(|key| match key {
            IRQ_READ_ACK => irq_ack.map(Into::into),
            crate::env::fs::WORKERS => Some("1".into()),
            _ => None,
        })
        .unwrap();
        let share = tempfile::tempdir().unwrap();
        let mut fs = Fs::new_with_profile(
            &FsDeviceConfig {
                fs_id: "irq".into(),
                semantics: crate::api::PermissionSemantics::LinuxComplete,
                shared_dir: Some(share.path().to_str().unwrap().into()),
                shm_size: None,
                read_only: false,
                managed: false,
                metadata_ttl: std::time::Duration::ZERO,
                virtual_entries: vec![],
                overlay: None,
            },
            Arc::new(0.into()),
            Arc::new(profile),
        )
        .unwrap();
        if let Some(features) = saved {
            fs.restore_transport(if features == 0 { 4 } else { 1 }, features)
                .unwrap();
        }
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let mut d =
            MmioTransport::new(mem, DummyIrqChip::new().into(), Arc::new(Mutex::new(fs))).unwrap();
        assert_eq!(read(&mut d, 0x10) & FS_IRQ_READ_ACK as u32 != 0, offer);
        assert_eq!(
            read(&mut d, 0x0c),
            if offer { PVISOR_VENDOR_ID } else { VENDOR_ID }
        );
        let running = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;
        for select in [true, false] {
            set_device_status(&mut d, ACKNOWLEDGE);
            set_device_status(&mut d, ACKNOWLEDGE | DRIVER);
            if select {
                d.write(0, 0x20, &(FS_IRQ_READ_ACK as u32).to_le_bytes());
            }
            set_device_status(&mut d, running & !DRIVER_OK);
            d.interrupt.try_signal_config_change().unwrap();
            assert_eq!(read(&mut d, FS_IRQ_TAKE), 0);
            set_device_status(&mut d, running);
            // Publishing a newer used ring entry while CONFIG is pending.
            d.interrupt.try_signal_used_queue().unwrap();
            assert_eq!(read(&mut d, 0x60), 3);
            let mut short = [0; 2];
            d.read(0, FS_IRQ_TAKE, &mut short);
            assert_eq!(read(&mut d, 0x60), 3);
            if offer && select {
                assert_eq!(read(&mut d, FS_IRQ_TAKE), 3);
                assert_eq!(read(&mut d, FS_IRQ_TAKE), 0);
                d.interrupt(VIRTIO_MMIO_INT_CONFIG).unwrap();
                assert_eq!(read(&mut d, FS_IRQ_TAKE), 2);
                d.interrupt.try_signal_used_queue().unwrap();
                assert_eq!(read(&mut d, FS_IRQ_TAKE), 1);
                let interrupt = d.interrupt.clone();
                d.interrupt.try_signal_used_queue().unwrap();
                let first = std::thread::scope(|scope| {
                    scope.spawn(|| interrupt.try_signal_config_change().unwrap());
                    read(&mut d, FS_IRQ_TAKE)
                });
                assert!(matches!(
                    (first, read(&mut d, FS_IRQ_TAKE)),
                    (3, 0) | (1, 2)
                ));
            } else {
                assert_eq!(read(&mut d, FS_IRQ_TAKE), 0);
                assert_eq!(read(&mut d, 0x60), 3);
                d.write(0, 0x64, &1u32.to_le_bytes());
                assert_eq!(read(&mut d, 0x60), 2);
                d.write(0, 0x64, &2u32.to_le_bytes());
            }
            assert_eq!(read(&mut d, 0x60), 0);
            set_device_status(&mut d, running | FAILED);
            d.interrupt.try_signal_config_change().unwrap();
            assert_eq!(read(&mut d, FS_IRQ_TAKE), 0);
            assert_eq!(read(&mut d, 0x60), 2);
            set_device_status(&mut d, 0);
            assert_eq!(read(&mut d, 0x70), 0);
            assert_eq!(read(&mut d, 0x60), 0);
            assert_eq!(d.locked_device().acked_features(), 0);
        }
    }
}
