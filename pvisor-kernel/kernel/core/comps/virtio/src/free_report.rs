// SPDX-License-Identifier: MPL-2.0

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

use osdk_frame_allocator::free_report::{self, REPORT_BYTES, ReservedBlock};
use ostd::{
    mm::{Daddr, HasDaddr},
    sync::{Mutex, WaitQueue},
};
use spin::Once;

use crate::{
    device::VirtioDeviceError, dma_buf::DmaBuf, queue::VirtQueue, transport::DeviceTransport,
};

pub(super) const REPORTING: u64 = 1 << 5;
const REPORT_QUEUE: u16 = 4;
static ENABLED: AtomicBool = AtomicBool::new(false);
aster_cmdline::define_flag_param!("pvisor_free_page_reporting", ENABLED);
static DEVICE: Once<Mutex<(DeviceTransport, VirtQueue)>> = Once::new();
static COMPLETED: WaitQueue = WaitQueue::new();

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub(super) fn init(mut transport: DeviceTransport, selected: u64) -> Result<(), VirtioDeviceError> {
    if selected & REPORTING == 0
        || selected & (crate::Feature::ACCESS_PLATFORM.bits() | crate::Feature::RING_PACKED.bits())
            != 0
        || transport.is_legacy_version()
        || transport.device_config_mem().is_none()
        || DEVICE.get().is_some()
    {
        return Err(VirtioDeviceError::UnsupportedConfig);
    }
    let queue = VirtQueue::new(REPORT_QUEUE, 1, transport.as_mut())?;
    transport.register_queue_callback(
        REPORT_QUEUE,
        Box::new(|_| {
            COMPLETED.wake_one();
        }),
        false,
    )?;
    transport.finish_init();
    DEVICE.call_once(|| Mutex::new((transport, queue)));
    Ok(())
}

/// Indicates that a compatible reporting queue was negotiated.
pub fn has_free_page_reporter() -> bool {
    DEVICE.get().is_some()
}

/// Runs the sole reporter after scheduler initialization.
pub fn run_free_page_reporting() {
    let Some(device) = DEVICE.get() else {
        return;
    };
    free_report::enable();
    loop {
        let block = free_report::wait_for_block();
        let token = {
            let mut device = device.lock();
            let queue = &mut device.1;
            let token = queue.add_output_bufs(&[&ReportBuffer(&block)]).unwrap();
            queue.notify();
            token
        };
        let returned = COMPLETED.wait_until(|| device.lock().1.pop_used().ok());
        assert_eq!(returned.0, token);
        drop(block);
    }
}

struct ReportBuffer<'a>(&'a ReservedBlock);

impl HasDaddr for ReportBuffer<'_> {
    fn daddr(&self) -> Daddr {
        // pVisor VirtIO-MMIO without ACCESS_PLATFORM uses guest physical addresses.
        self.0.address()
    }
}

impl DmaBuf for ReportBuffer<'_> {
    fn len(&self) -> usize {
        REPORT_BYTES
    }
}
