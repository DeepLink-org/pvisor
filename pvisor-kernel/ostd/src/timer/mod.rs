// SPDX-License-Identifier: MPL-2.0

//! The timer support.

mod jiffies;

use alloc::{boxed::Box, vec::Vec};
use core::{cell::RefCell, sync::atomic::Ordering};

pub use jiffies::Jiffies;

#[cfg(target_arch = "x86_64")]
pub(crate) use jiffies::enable_idle_clock;

use crate::{
    arch::trap::TrapFrame,
    cpu::{CpuId, PinCurrentCpu},
    cpu_local, irq,
};

/// The timer frequency in Hz.
///
/// Here we choose 1000Hz since 1000Hz is easier for unit conversion and convenient for timer.
/// What's more, the frequency cannot be set too high or too low, 1000Hz is a modest choice.
///
/// For system performance reasons, this rate cannot be set too high, otherwise most of the time is
/// spent in executing timer code.
pub const TIMER_FREQ: u64 = 1000;

/// Reads the number of TSC-deadline MSR writes on `cpu` since timer setup.
/// Includes disarms and periodic-mode rearms. Returns zero for count-mode
/// APICs, or `None` when the diagnostic is disabled or unavailable.
pub fn tsc_deadline_writes(cpu: CpuId) -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    {
        crate::arch::timer::tsc_deadline_writes(cpu)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = cpu;
        None
    }
}

/// Enables the APIC event timer alongside the busy-time tick on x86-64.
///
/// Call once on the BSP after APIC initialization. `on_event`
/// runs with local interrupts disabled when the requested deadline expires.
/// It must not block or enable interrupts.
///
/// # Panics
///
/// Panics if called on an AP or called twice.
#[cfg(target_arch = "x86_64")]
pub fn enable_event_timer(on_event: fn()) {
    crate::arch::timer::enable_event_timer(on_event);
}

/// Applies the selected APIC timer mode to this CPU. Call during per-CPU
/// initialization, after APIC setup and before enabling scheduler or tick users.
#[cfg(target_arch = "x86_64")]
pub fn init_event_timer_on_cpu() {
    crate::arch::timer::init_event_timer_on_cpu();
}

/// Reports whether wall deadlines drive a hardware event timer on this guest.
pub fn event_timer_enabled() -> bool {
    crate::arch::timer::event_timer_enabled()
}

/// Replaces the current APIC event deadline with a relative delay, or disarms
/// that deadline with `None`. This does not change the busy-time tick.
///
/// # Panics
///
/// Panics unless [`enable_event_timer`] was called.
#[cfg(target_arch = "x86_64")]
pub fn set_event_timer(delay: Option<core::time::Duration>) {
    assert!(event_timer_enabled());
    crate::arch::timer::set_event_timer(delay);
}

/// Enables execution-interval accounting and CPU timer delivery on one vCPU.
/// Call once at boot before registering the accounting tick. Returns false on
/// unsupported configurations. The callback runs with local IRQs disabled.
/// ARM checks deadlines on its periodic tick. x86 uses its enabled APIC event timer.
pub fn enable_cpu_runtime_timer(on_event: fn()) -> bool {
    crate::arch::timer::enable_cpu_runtime_timer(on_event)
}

/// Reports whether execution intervals are used to charge task CPU time.
pub fn cpu_runtime_enabled() -> bool {
    crate::arch::timer::cpu_runtime_enabled()
}

/// Samples the current vCPU's execution clock in nanoseconds, deducting host
/// scheduling delay where reported. Returns `None` when accounting is disabled.
#[inline]
pub fn read_cpu_runtime_ns(irq: &irq::DisabledLocalIrqGuard) -> Option<u64> {
    crate::arch::timer::read_cpu_runtime_ns(irq)
}

/// Arms a CPU timer estimate, or disarms it with `None`. The handler rechecks
/// the charged runtime at delivery. Requires enabled CPU-runtime accounting.
pub fn set_cpu_runtime_timer(
    delay: Option<core::time::Duration>,
    irq: &irq::DisabledLocalIrqGuard,
) {
    assert!(cpu_runtime_enabled());
    crate::arch::timer::set_cpu_runtime_timer(delay, irq);
}

type InterruptCallback = Box<dyn Fn() + Sync + Send>;

cpu_local! {
    static INTERRUPT_CALLBACKS: RefCell<Vec<InterruptCallback>> = RefCell::new(Vec::new());
}

/// Registers a function that will be executed during the timer interrupt on the current CPU.
pub fn register_callback_on_cpu<F>(func: F)
where
    F: Fn() + Sync + Send + 'static,
{
    let irq_guard = irq::disable_local();
    INTERRUPT_CALLBACKS
        .get_with(&irq_guard)
        .borrow_mut()
        .push(Box::new(func));
}

pub(crate) fn call_timer_callback_functions(_: &TrapFrame) {
    let irq_guard = irq::disable_local();

    if irq_guard.current_cpu() == CpuId::bsp() {
        jiffies::ELAPSED.fetch_add(1, Ordering::Relaxed);
    }

    let callbacks_guard = INTERRUPT_CALLBACKS.get_with(&irq_guard);
    for callback in callbacks_guard.borrow().iter() {
        (callback)();
    }
    drop(callbacks_guard);
}
