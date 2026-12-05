// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//
// Portions Copyright 2017 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the THIRD-PARTY file.

use std::sync::Arc;

use super::{ActivateResult, InterruptTransport, Queue};
use crate::devices::bus::WriteAction;
use crate::devices::virtio::AsAny;
use crate::utils::eventfd::EventFd;
use vm_memory::GuestMemoryMmap;

/// Read the available configuration bytes, leaving any trailing destination bytes intact.
pub(super) fn read_config_space(config: &[u8], offset: u64, data: &mut [u8]) {
    let config_len = config.len() as u64;
    if offset >= config_len {
        error!("Failed to read config space");
        return;
    }
    if let Some(end) = offset.checked_add(data.len() as u64) {
        let bytes = &config[offset as usize..end.min(config_len) as usize];
        data[..bytes.len()].copy_from_slice(bytes);
    }
}

/// Configuration for a single virtqueue.
/// This is used by devices to declare their queue requirements,
/// and by the transport to construct the actual queues.
#[derive(Clone, Copy, Debug)]
pub struct QueueConfig {
    /// Maximum size of the queue.
    pub size: u16,
}

impl QueueConfig {
    pub const fn new(size: u16) -> Self {
        Self { size }
    }
}

/// A virtqueue combined with its notification eventfd.
/// This is passed to devices during activation.
pub struct DeviceQueue {
    pub queue: Queue,
    pub event: Arc<EventFd>,
}

impl DeviceQueue {
    pub fn new(queue: Queue, event: Arc<EventFd>) -> Self {
        Self { queue, event }
    }
}

/// Enum that indicates if a VirtioDevice is inactive or has been activated
/// and memory attached to it.
pub enum DeviceState {
    Inactive,
    Activated(GuestMemoryMmap, InterruptTransport),
}

impl DeviceState {
    pub fn signal_used_queue(&self) {
        match self {
            Self::Inactive => {
                warn!("DeviceState::signal_used_queue() called, but device is not activated")
            }
            Self::Activated(_, ref interrupt) => interrupt.signal_used_queue(),
        }
    }
}

impl DeviceState {
    pub fn is_activated(&self) -> bool {
        matches!(self, DeviceState::Activated(..))
    }
}

#[derive(Clone)]
pub struct VirtioShmRegion {
    pub host_addr: u64,
    pub guest_addr: u64,
    pub size: usize,
}

/// Concrete state for supported devices. No empty default for unsupported devices.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSnapshot {
    pub queues: Option<Vec<super::QueueSnapshot>>,
    pub state: DeviceSnapshotState,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "state", deny_unknown_fields)]
pub enum DeviceSnapshotState {
    Rng,
    Console(super::console::ConsoleSnapshot),
    Vsock(super::vsock::VsockSnapshot),
    Balloon([u32; 4]),
    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    Fs {
        tag: Vec<u8>,
        allow_idmap: bool,
        server: Box<super::fs::snapshot::ServerSnapshot>,
    },
}

/// Trait for virtio devices to be driven by a virtio transport.
///
/// The lifecycle of a virtio device is to be moved to a virtio transport, which will then query the
/// device. The transport constructs queues based on queue_config() and passes them to the device
/// during activation, transferring ownership. After reset, the transport recreates queues
/// from queue_config() for the next negotiation cycle.
pub trait VirtioDevice: AsAny + Send {
    /// Qualify the private kick under the transport lock. Finish it without the lock.
    fn prepare_inline_queue_kick(
        &self,
        _queue: usize,
        _event: &Arc<EventFd>,
    ) -> Option<WriteAction> {
        None
    }

    /// Pre-freeze channel drain probe; no mutation and no worker shutdown.
    /// Only channel-owning devices need an extra running-state gate.
    fn snapshot_blocker(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Poll a request-boundary freeze without blocking the event loop. The
    /// memory gate must remain open until all workers have returned true.
    fn freeze(&mut self) -> Result<bool, String> {
        Err(format!("freeze unsupported for {}", self.device_name()))
    }
    fn thaw(&mut self) -> Result<(), String> {
        Err(format!("thaw unsupported for {}", self.device_name()))
    }

    /// Only after the device owner has frozen its worker and in-flight I/O.
    fn capture_state(&self) -> Result<DeviceSnapshot, String> {
        Err(format!("snapshot unsupported for {}", self.device_name()))
    }
    /// Apply backend configuration to a fresh inactive device. Queue activation
    /// belongs to the transport, using new host eventfds and restored indices.
    fn restore_state(&mut self, _state: &DeviceSnapshotState) -> Result<(), String> {
        Err(format!(
            "snapshot restore unsupported for {}",
            self.device_name()
        ))
    }

    /// Get the available features offered by device.
    fn avail_features(&self) -> u64;

    /// Get acknowledged features of the driver.
    fn acked_features(&self) -> u64;

    /// Set acknowledged features of the driver.
    /// This function must maintain the following invariant:
    /// - self.avail_features() & self.acked_features() = self.get_acked_features()
    fn set_acked_features(&mut self, acked_features: u64);

    /// The virtio device type.
    fn device_type(&self) -> u32;

    /// Device name used for logging information about the device at the transport layer
    fn device_name(&self) -> &str;

    /// Returns the queue configuration for this device.
    /// The transport uses this to construct the queues during initialization and after reset.
    fn queue_config(&self) -> &[QueueConfig];

    /// The set of feature bits shifted by `page * 32`.
    fn avail_features_by_page(&self, page: u32) -> u32 {
        let avail_features = self.avail_features();
        match page {
            // Get the lower 32-bits of the features bitfield.
            0 => avail_features as u32,
            // Get the upper 32-bits of the features bitfield.
            1 => (avail_features >> 32) as u32,
            _ => {
                warn!("Received request for unknown features page.");
                0u32
            }
        }
    }

    /// Acknowledges that this set of features should be enabled.
    fn ack_features_by_page(&mut self, page: u32, value: u32) {
        let shift = match page {
            0 => 0,
            1 => 32,
            _ => {
                warn!("Cannot acknowledge unknown features page: {page}");
                return;
            }
        };
        let mut v = u64::from(value) << shift;

        // Check if the guest is ACK'ing a feature that we didn't claim to have.
        let avail_features = self.avail_features();
        let unrequested_features = v & !avail_features;
        if unrequested_features != 0 {
            warn!("Received acknowledge request for unknown feature: {v:x}");
            // Don't count these features as acked.
            v &= !unrequested_features;
        }
        let other_page = self.acked_features() & !(u64::from(u32::MAX) << shift);
        self.set_acked_features(other_page | v);
    }

    /// Reads this device configuration space at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Writes to this device configuration space at `offset`.
    fn write_config(&mut self, offset: u64, data: &[u8]);

    /// Performs the formal activation for a device, which can be verified also with `is_activated`.
    /// Ownership of the queues is transferred to the device.
    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: InterruptTransport,
        queues: Vec<DeviceQueue>,
    ) -> ActivateResult;

    /// Checks if the resources of this device are activated.
    fn is_activated(&self) -> bool;

    /// Optionally deactivates this device. The device should drop its queues.
    /// After reset, the transport will recreate queues from queue_config().
    fn reset(&mut self) -> bool {
        false
    }

    /// Get base and size of the SHM region
    fn shm_region(&self) -> Option<&VirtioShmRegion> {
        None
    }

    /// Device-specific ID of the single advertised shared-memory region.
    /// virtio-fs uses zero.
    fn shm_region_id(&self) -> u32 {
        0
    }
}

pub trait VmmExitObserver: Send {
    /// Callback to finish processing or cleanup the device resources
    fn on_vmm_exit(&mut self) {}
}

impl<F: Fn() + Send> VmmExitObserver for F {
    fn on_vmm_exit(&mut self) {
        self()
    }
}

impl std::fmt::Debug for dyn VirtioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "VirtioDevice type {}", self.device_type())
    }
}

#[cfg(test)]
mod tests {
    use super::read_config_space;

    #[test]
    fn config_reads_preserve_bytes_outside_the_available_range() {
        let config = [1, 2, 3, 4];
        let mut data = [0xaa; 4];
        read_config_space(&config, 1, &mut data);
        assert_eq!(data, [2, 3, 4, 0xaa]);

        for offset in [config.len() as u64, u64::MAX] {
            let mut data = [0xaa; 4];
            read_config_space(&config, offset, &mut data);
            assert_eq!(data, [0xaa; 4]);
        }
        read_config_space(&[], 0, &mut data);
        assert_eq!(data, [2, 3, 4, 0xaa]);
        read_config_space(&config, 1, &mut []);
    }
}
