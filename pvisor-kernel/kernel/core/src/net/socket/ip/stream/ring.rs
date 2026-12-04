// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicBool, Ordering, fence};

use ostd::{
    io::IoMem,
    mm::{CachePolicy, VmIoOnce},
};
use spin::Once;

use crate::{
    events::IoEvents,
    net::socket::{
        util::{RecvFlags, SockShutdownCmd},
        vsock::DirectConnection,
    },
    prelude::*,
    util::{MultiRead, MultiWrite},
};

const GPA: usize = 1 << 32;
const PAGE: usize = 4096;
const CAPACITY: usize = 1024 * 1024;
const REGION_LEN: usize = PAGE + 2 * CAPACITY;
// Producer and consumer own separate cache lines, including their wait flags.
const STRIDE: usize = 128;
const HEAD: usize = 0;
const FIN: usize = 8;
const WANT_WRITE: usize = 12;
const TAIL: usize = 64;
const STOP_READ: usize = 72;
const WANT_READ: usize = 76;

static MAPPING: Once<core::result::Result<IoMem, ostd::Error>> = Once::new();
static CLAIMED: AtomicBool = AtomicBool::new(false);

#[cfg(target_arch = "x86_64")]
mod doorbell {
    use super::*;
    use crate::process::signal::Pollee;
    use ostd::{
        arch::irq::{IRQ_CHIP, MappedIrqLine},
        irq::IrqLine,
    };

    static DEVICE: Once<core::result::Result<(IoMem, MappedIrqLine), ostd::Error>> = Once::new();
    static POLLEE: Once<Pollee> = Once::new();

    pub(super) fn init() {
        DEVICE.call_once(|| {
            let mmio = IoMem::acquire(0x1_0040_0000..0x1_0040_1000)?;
            let irq_chip = IRQ_CHIP.get().ok_or(ostd::Error::AccessDenied)?;
            let mut irq = irq_chip.map_gsi_pin_to(IrqLine::alloc()?, 16)?;
            irq.on_active(|_| {
                if let Some(pollee) = POLLEE.get() {
                    pollee.notify(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP);
                }
            });
            Ok((mmio, irq))
        });
    }

    pub(super) fn bind(connection: &DirectConnection) -> Result<()> {
        if let Some(device) = DEVICE.get() {
            device.as_ref().map_err(|err| Error::from(*err))?;
            POLLEE.call_once(|| connection.pollee().clone());
        }
        Ok(())
    }

    pub(super) fn signal() {
        let (mmio, _) = DEVICE.get().unwrap().as_ref().unwrap();
        mmio.write_once(0, &1u32).unwrap();
    }
}

pub(in crate::net) fn init() {
    if crate::net::socket::vsock::direct_ring_enabled() {
        MAPPING.call_once(|| {
            IoMem::acquire_with_cache_policy(GPA..GPA + REGION_LEN, CachePolicy::Writeback)
        });
        #[cfg(target_arch = "x86_64")]
        doorbell::init();
    }
}

pub(super) struct SharedRing {
    memory: &'static IoMem,
    tx: usize,
    rx: usize,
}

impl SharedRing {
    pub(super) fn claim(server: bool, connection: &DirectConnection) -> Result<Option<Self>> {
        let Some(mapping) = MAPPING.get() else {
            return Ok(None);
        };
        let memory = mapping.as_ref().map_err(|err| Error::from(*err))?;
        if CLAIMED.swap(true, Ordering::AcqRel) {
            return_errno!(Errno::EBUSY);
        }
        #[cfg(target_arch = "x86_64")]
        doorbell::bind(connection)?;
        #[cfg(not(target_arch = "x86_64"))]
        let _ = connection;
        let tx = usize::from(server);
        Ok(Some(Self {
            memory,
            tx,
            rx: 1 - tx,
        }))
    }

    fn flag(&self, lane: usize, field: usize) -> bool {
        self.memory.read_once::<u32>(lane * STRIDE + field).unwrap() != 0
    }

    fn set_flag(&self, lane: usize, field: usize, value: bool) {
        self.memory
            .write_once(lane * STRIDE + field, &u32::from(value))
            .unwrap();
    }

    fn read_cursor(&self, lane: usize, offset: usize) -> u64 {
        self.memory.read_once(lane * STRIDE + offset).unwrap()
    }

    fn write_cursor(&self, lane: usize, offset: usize, value: u64) {
        self.memory
            .write_once(lane * STRIDE + offset, &value)
            .unwrap();
    }

    fn cursors(&self, lane: usize) -> Result<(u64, u64, usize)> {
        let head = self.read_cursor(lane, HEAD);
        let tail = self.read_cursor(lane, TAIL);
        fence(Ordering::Acquire);
        let used = head.wrapping_sub(tail);
        if used > CAPACITY as u64 {
            return_errno!(Errno::ECONNRESET);
        }
        Ok((head, tail, used as usize))
    }

    fn bell() {
        #[cfg(target_arch = "x86_64")]
        doorbell::signal();
    }

    fn offset(lane: usize, cursor: u64) -> usize {
        PAGE + lane * CAPACITY + (cursor as usize & (CAPACITY - 1))
    }

    fn copy(
        &self,
        lane: usize,
        cursor: u64,
        budget: usize,
        mut transfer: impl FnMut(usize, usize) -> core::result::Result<usize, (ostd::Error, usize)>,
    ) -> Result<usize> {
        let mut count = 0;
        while count < budget {
            let cursor = cursor.wrapping_add(count as u64);
            let span = (budget - count).min(CAPACITY - (cursor as usize & (CAPACITY - 1)));
            match transfer(Self::offset(lane, cursor), span) {
                Ok(0) => break,
                Ok(bytes) => count += bytes,
                Err((error, bytes)) if count + bytes == 0 => return Err(error.into()),
                Err((_, bytes)) => return Ok(count + bytes),
            }
        }
        Ok(count)
    }

    pub(super) fn send(
        &self,
        connection: &mut DirectConnection,
        reader: &mut dyn MultiRead,
    ) -> Result<usize> {
        if reader.sum_lens() == 0 {
            return Ok(0);
        }
        let (mut head, _, mut used) = self.cursors(self.tx)?;
        if used == CAPACITY {
            self.set_flag(self.tx, WANT_WRITE, true);
            fence(Ordering::SeqCst);
            (head, _, used) = self.cursors(self.tx)?;
        }
        connection.test_and_clear_error()?;
        if self.flag(self.tx, FIN)
            || self.flag(self.tx, STOP_READ)
            || connection.check_io_events().contains(IoEvents::RDHUP)
        {
            return_errno!(Errno::EPIPE);
        }
        if used == CAPACITY {
            return_errno!(Errno::EAGAIN);
        }
        self.set_flag(self.tx, WANT_WRITE, false);
        let budget = reader.sum_lens().min(CAPACITY - used).min(256 * 1024);
        let count = self.copy(self.tx, head, budget, |offset, span| {
            let mut moved = 0;
            reader.copy_with(&mut |source| {
                let len = source.remain().min(span - moved);
                if len == 0 {
                    return Ok(0);
                }
                let result = self
                    .memory
                    .write_prefix_fallible(offset + moved, source, len);
                let copied = result
                    .as_ref()
                    .copied()
                    .unwrap_or_else(|(_, copied)| *copied);
                moved += copied;
                result
            })
        })?;
        fence(Ordering::Release);
        self.write_cursor(self.tx, HEAD, head.wrapping_add(count as u64));
        fence(Ordering::SeqCst);
        if self.flag(self.tx, WANT_READ) {
            Self::bell();
        }
        connection.pollee().invalidate();
        Ok(count)
    }

    pub(super) fn recv(
        &self,
        connection: &mut DirectConnection,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<usize> {
        if writer.sum_lens() == 0 {
            return Ok(0);
        }
        let (_, mut tail, mut used) = self.cursors(self.rx)?;
        if used == 0 {
            self.set_flag(self.rx, WANT_READ, true);
            fence(Ordering::SeqCst);
            (_, tail, used) = self.cursors(self.rx)?;
        }
        if self.flag(self.rx, STOP_READ) {
            return Ok(0);
        }
        if used == 0 {
            connection.test_and_clear_error()?;
            if self.flag(self.rx, FIN) || connection.check_io_events().contains(IoEvents::RDHUP) {
                return Ok(0);
            }
            return_errno!(Errno::EAGAIN);
        }
        self.set_flag(self.rx, WANT_READ, false);
        let budget = writer.sum_lens().min(used).min(256 * 1024);
        let count = if flags.contains(RecvFlags::MSG_TRUNC) {
            budget
        } else {
            self.copy(self.rx, tail, budget, |offset, span| {
                let mut moved = 0;
                writer.copy_with(&mut |destination| {
                    let len = destination.avail().min(span - moved);
                    if len == 0 {
                        return Ok(0);
                    }
                    let result = self
                        .memory
                        .read_prefix_fallible(offset + moved, destination, len);
                    let copied = result
                        .as_ref()
                        .copied()
                        .unwrap_or_else(|(_, copied)| *copied);
                    moved += copied;
                    result
                })
            })?
        };
        if !flags.contains(RecvFlags::MSG_PEEK) {
            fence(Ordering::Release);
            self.write_cursor(self.rx, TAIL, tail.wrapping_add(count as u64));
            fence(Ordering::SeqCst);
            if self.flag(self.rx, WANT_WRITE) {
                Self::bell();
            }
        }
        connection.pollee().invalidate();
        Ok(count)
    }

    pub(super) fn events(&self, connection: &DirectConnection) -> IoEvents {
        // Arm both wait flags before checking the cursors to avoid missing concurrent progress.
        self.set_flag(self.rx, WANT_READ, true);
        self.set_flag(self.tx, WANT_WRITE, true);
        fence(Ordering::SeqCst);
        let (Ok((_, _, rx)), Ok((_, _, tx))) = (self.cursors(self.rx), self.cursors(self.tx))
        else {
            return IoEvents::ERR | IoEvents::HUP;
        };
        let transport = connection.check_io_events();
        let eof = self.flag(self.rx, FIN)
            || self.flag(self.rx, STOP_READ)
            || transport.contains(IoEvents::RDHUP);
        let mut events = transport & (IoEvents::ERR | IoEvents::HUP);
        if rx > 0 || eof {
            events |= IoEvents::IN;
        }
        if eof {
            events |= IoEvents::RDHUP;
        }
        if tx < CAPACITY
            || self.flag(self.tx, STOP_READ)
            || self.flag(self.tx, FIN)
            || transport.contains(IoEvents::RDHUP)
        {
            events |= IoEvents::OUT;
        }
        events
    }

    pub(super) fn shutdown(&self, connection: &mut DirectConnection, cmd: SockShutdownCmd) {
        if cmd.shut_write() {
            self.set_flag(self.tx, FIN, true);
        }
        if cmd.shut_read() {
            self.set_flag(self.rx, STOP_READ, true);
        }
        fence(Ordering::SeqCst);
        Self::bell();
        connection.pollee().invalidate();
    }
}
