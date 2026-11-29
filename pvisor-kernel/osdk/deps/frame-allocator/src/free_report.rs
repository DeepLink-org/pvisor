// SPDX-License-Identifier: MPL-2.0

//! Bounded ownership transfer of free buddy blocks to a page reporter.

use core::sync::atomic::{AtomicUsize, Ordering};

use ostd::{cpu::PinCurrentCpu, irq, mm::Paddr, sync::WaitQueue};

use super::{TOTAL_FREE_SIZE, chunk::BuddyOrder, pools};

pub(super) const REPORT_ORDER: BuddyOrder = 9;
/// The size and physical alignment of one reported block.
pub const REPORT_BYTES: usize = 2 << 20;

const IDLE: usize = 0;
const DISABLED: usize = 1;
const BUSY: usize = 2;
const READY: usize = 3;
static STATE: AtomicUsize = AtomicUsize::new(DISABLED);
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static PENDING: WaitQueue = WaitQueue::new();

/// Enables free-block collection. Call once, from the single reporting worker.
pub fn enable() {
    assert_eq!(STATE.swap(IDLE, Ordering::AcqRel), DISABLED);
}

pub(super) fn try_reserve() -> bool {
    STATE.load(Ordering::Relaxed) == IDLE
        && super::load_total_free_size() >= 4 * REPORT_BYTES
        && STATE
            .compare_exchange(IDLE, BUSY, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
}

pub(super) fn publish(guard: &irq::DisabledLocalIrqGuard, address: Paddr) {
    TOTAL_FREE_SIZE.sub(guard.current_cpu(), REPORT_BYTES);
    ADDRESS.store(address, Ordering::Relaxed);
    STATE.store(READY, Ordering::Release);
    PENDING.wake_one();
}

/// A removed buddy block that the allocator cannot reuse until this token is dropped.
///
/// The reporter must retain it until the device returns the descriptor.
pub struct ReservedBlock(Paddr);

impl ReservedBlock {
    /// Returns the start GPA of the reserved block.
    pub fn address(&self) -> Paddr {
        self.0
    }
}

impl Drop for ReservedBlock {
    fn drop(&mut self) {
        let guard = irq::disable_local();
        TOTAL_FREE_SIZE.add(guard.current_cpu(), REPORT_BYTES);
        pools::return_report(&guard, self.0, REPORT_BYTES);
        STATE.store(IDLE, Ordering::Release);
    }
}

/// Sleeps until a freshly freed block has been removed from a buddy pool.
pub fn wait_for_block() -> ReservedBlock {
    PENDING.wait_until(|| {
        STATE
            .compare_exchange(READY, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| ReservedBlock(ADDRESS.load(Ordering::Relaxed)))
    })
}
