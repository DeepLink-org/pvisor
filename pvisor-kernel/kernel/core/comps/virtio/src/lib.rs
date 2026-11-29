// SPDX-License-Identifier: MPL-2.0

//! The virtio of Rust native kernel.
#![no_std]
#![deny(unsafe_code)]
#![feature(custom_inner_attributes)]

extern crate alloc;
#[macro_use]
extern crate ostd_pod;

use alloc::boxed::Box;
use core::hint::spin_loop;

use bitflags::bitflags;
use component::{ComponentInitError, init_component};
use device::{
    VirtioDeviceType, console::device::ConsoleDevice, entropy::device::EntropyDevice,
    filesystem::device::FileSystemDevice, network::device::NetworkDevice,
    socket::device::SocketDevice,
};
use ostd::{error, warn};
use transport::{DeviceStatus, mmio::VIRTIO_MMIO_DRIVER, pci::VIRTIO_PCI_DRIVER};

use crate::transport::{DeviceTransport, VirtioTransport};

// Set this crate's log prefix for `ostd::log`.
macro_rules! __log_prefix {
    () => {
        "virtio: "
    };
}

pub mod device;
mod dma_buf;
#[cfg(target_arch = "x86_64")]
mod free_report;
#[cfg(target_arch = "x86_64")]
pub use free_report::{has_free_page_reporter, run_free_page_reporting};
mod queue;
mod transport;

#[init_component]
fn virtio_component_init() -> Result<(), ComponentInitError> {
    // Find all devices and register them to the corresponding crate
    transport::init();

    device::entropy::init();
    device::socket::init();

    while let Some(mut transport) = pop_device_transport() {
        let device_type = transport.device_type();

        // Follow VirtIO 1.3, 3.1.1 "Driver Requirements: Device Initialization".
        // Reference: <https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html#x1-1230001>

        // Reset the device.
        transport
            .write_device_status(DeviceStatus::empty())
            .unwrap();
        while transport.read_device_status() != DeviceStatus::empty() {
            spin_loop();
        }

        // Set `ACKNOWLEDGE` to report that the guest OS has noticed the device.
        transport
            .write_device_status(DeviceStatus::ACKNOWLEDGE)
            .unwrap();

        // Set `DRIVER` to report that the guest OS knows how to drive the device.
        transport
            .write_device_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER)
            .unwrap();

        // Negotiate the feature subset supported by the driver.
        let selected = negotiate_features(&mut transport);

        if !transport.is_legacy_version() {
            // Set `FEATURES_OK` to report that feature negotiation is complete.
            let status =
                DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER | DeviceStatus::FEATURES_OK;
            transport.write_device_status(status).unwrap();

            let status = transport.read_device_status();
            if !status.contains(DeviceStatus::FEATURES_OK) {
                error!(
                    "Device rejected negotiated features, device type: {:?}",
                    device_type
                );
                transport
                    .write_device_status(status | DeviceStatus::FAILED)
                    .unwrap();
                continue;
            }
        }

        let device_transport = DeviceTransport::new(transport);

        let res = match device_type {
            VirtioDeviceType::Console => ConsoleDevice::init(device_transport),
            VirtioDeviceType::Entropy => EntropyDevice::init(device_transport),
            VirtioDeviceType::Network => NetworkDevice::init(device_transport),
            VirtioDeviceType::Socket => SocketDevice::init(device_transport),
            VirtioDeviceType::FileSystem => FileSystemDevice::init(device_transport, selected),
            #[cfg(target_arch = "x86_64")]
            VirtioDeviceType::TraditionalMemoryBalloon if free_report::enabled() => {
                free_report::init(device_transport, selected)
            }
            _ => {
                warn!("Found unimplemented device: {:?}", device_type);
                Ok(())
            }
        };
        if res.is_err() {
            error!(
                "Device initialization error: {:?}, device type: {:?}",
                res, device_type
            );
        }
    }
    Ok(())
}

fn pop_device_transport() -> Option<Box<dyn VirtioTransport>> {
    if let Some(device) = VIRTIO_PCI_DRIVER.get().unwrap().pop_device_transport() {
        return Some(device);
    }
    if let Some(device) = VIRTIO_MMIO_DRIVER.get().unwrap().pop_device_transport() {
        return Some(Box::new(device));
    }
    None
}

fn negotiate_features(transport: &mut Box<dyn VirtioTransport>) -> u64 {
    let features = transport.read_device_features();
    let mask = ((1u64 << 24) - 1) | (((1u64 << 24) - 1) << 50);
    let device_specified_features = features & mask;
    let device_support_features = match transport.device_type() {
        VirtioDeviceType::Network => NetworkDevice::negotiate_features(device_specified_features),
        VirtioDeviceType::Console => ConsoleDevice::negotiate_features(device_specified_features),
        VirtioDeviceType::Socket => SocketDevice::negotiate_features(device_specified_features),
        VirtioDeviceType::FileSystem => {
            FileSystemDevice::negotiate_features(device_specified_features)
        }
        #[cfg(target_arch = "x86_64")]
        VirtioDeviceType::TraditionalMemoryBalloon if free_report::enabled() => {
            device_specified_features & free_report::REPORTING
        }
        _ => device_specified_features,
    };
    let mut support_feature = Feature::from_bits_truncate(features);
    support_feature.remove(Feature::RING_EVENT_IDX);
    let selected = support_feature.bits
        | device_support_features
        | transport.select_transport_features(features);
    transport
        .write_driver_features(features & selected)
        .unwrap();
    features & selected
}

bitflags! {
    /// all device features, bits 0~23 and 50~63 are specified by device.
    /// if using this struct to translate u64, use from_bits_truncate function instead of from_bits
    ///
    struct Feature: u64 {

        // device independent
        const NOTIFY_ON_EMPTY       = 1 << 24; // legacy
        const ANY_LAYOUT            = 1 << 27; // legacy
        const RING_INDIRECT_DESC    = 1 << 28;
        const RING_EVENT_IDX        = 1 << 29;
        const UNUSED                = 1 << 30; // legacy
        const VERSION_1             = 1 << 32; // detect legacy

        // since virtio v1.1
        const ACCESS_PLATFORM       = 1 << 33;
        const RING_PACKED           = 1 << 34;
        const IN_ORDER              = 1 << 35;
        const ORDER_PLATFORM        = 1 << 36;
        const SR_IOV                = 1 << 37;
        const NOTIFICATION_DATA     = 1 << 38;
        const NOTIF_CONFIG_DATA     = 1 << 39;
        const RING_RESET            = 1 << 40;
    }
}
