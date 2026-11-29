use std::ops::Range;

use vm_memory::{GuestAddress, GuestMemory, GuestMemoryMmap, GuestMemoryRegion};

use super::super::queue::DescriptorChain;

type Window = (GuestAddress, usize);

#[derive(Debug, PartialEq, Eq)]
struct Span {
    region: GuestAddress,
    guest: Range<u64>,
}

fn plan(
    memory: &GuestMemoryMmap,
    windows: &[Window],
    page_size: u64,
    reports: impl IntoIterator<Item = Window>,
) -> Vec<Span> {
    let mut spans = Vec::new();
    for (address, len) in reports {
        let mut start = address.0;
        let Some(end) = start.checked_add(len as u64) else {
            continue;
        };
        if len == 0 || !start.is_multiple_of(page_size) || !end.is_multiple_of(page_size) {
            continue;
        }
        if windows
            .iter()
            .any(|&(base, bytes)| start < base.0.saturating_add(bytes as u64) && base.0 < end)
        {
            continue;
        }
        let initial_len = spans.len();
        while start < end {
            let Some(region) = memory.find_region(GuestAddress(start)).filter(|region| {
                region.owned()
                    && region.file_offset().is_none()
                    && region.flags() & (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE)
                        == (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE)
                    && region.flags() & libc::MAP_HUGETLB == 0
                    && region.prot() & libc::PROT_WRITE != 0
            }) else {
                // A descriptor crossing a gap or ineligible RAM is rejected as a whole.
                spans.truncate(initial_len);
                break;
            };
            let limit = end.min(region.start_addr().0.saturating_add(region.len()));
            if !limit.is_multiple_of(page_size) {
                spans.truncate(initial_len);
                break;
            }
            spans.push(Span {
                region: region.start_addr(),
                guest: start..limit,
            });
            start = limit;
        }
    }
    spans.sort_unstable_by_key(|span| span.guest.start);
    let mut count = 0;
    for i in 0..spans.len() {
        if count > 0
            && spans[count - 1].region == spans[i].region
            && spans[i].guest.start <= spans[count - 1].guest.end
        {
            spans[count - 1].guest.end = spans[count - 1].guest.end.max(spans[i].guest.end);
        } else {
            spans.swap(count, i);
            count += 1;
        }
    }
    spans.truncate(count);
    spans
}

pub(super) fn discard(memory: &GuestMemoryMmap, windows: &[Window], head: DescriptorChain<'_>) {
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return;
    }
    let reports = head
        .into_iter()
        .filter(|desc| desc.is_write_only())
        .map(|desc| (desc.addr, desc.len as usize));
    for span in plan(memory, windows, page_size as u64, reports) {
        let addr = memory
            .get_host_address(GuestAddress(span.guest.start))
            .unwrap();
        let len = (span.guest.end - span.guest.start) as usize;
        // SAFETY: The span lies entirely within one owned anonymous mapping.
        // The guest may reuse reported pages only after used-ring publication.
        if unsafe { libc::madvise(addr.cast(), len, libc::MADV_DONTNEED) } != 0 {
            warn!(
                "balloon: host discard failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use rstest::rstest;
    use vm_memory::Bytes;

    use crate::{
        devices::{
            legacy::DummyIrqChip,
            virtio::{Balloon, DeviceQueue, InterruptTransport, Queue, VirtQueue, VirtioDevice},
        },
        utils::eventfd::{EventFd, EFD_NONBLOCK},
    };

    const PAGE: usize = 4096;

    #[rstest]
    #[case::touching_within_one_region(&[(0x1000, 2 * PAGE), (0x2000, PAGE), (0x3000, PAGE)], &[(0x1000, 0x1000, 0x4000)])]
    #[case::across_memslots(&[(0x3000, 2 * PAGE)], &[(0x1000, 0x3000, 0x4000), (0x4000, 0x4000, 0x5000)])]
    #[case::gap_rejects_whole_report(&[(0x5000, 3 * PAGE)], &[])]
    #[case::window_rejects_whole_report(&[(0x9000, 2 * PAGE)], &[])]
    #[case::unaligned_start(&[(0x1001, PAGE)], &[])]
    #[case::unaligned_end(&[(0x1000, PAGE + 1)], &[])]
    #[case::overflow(&[(u64::MAX - 4095, PAGE)], &[])]
    fn plans_only_owned_pages(
        #[case] reports: &[(u64, usize)],
        #[case] expected: &[(u64, u64, u64)],
    ) {
        let memory = GuestMemoryMmap::from_ranges(&[
            (GuestAddress(0x1000), 3 * PAGE),
            (GuestAddress(0x4000), 2 * PAGE),
            (GuestAddress(0x9000), PAGE),
            (GuestAddress(0xa000), PAGE),
        ])
        .unwrap();
        let spans = plan(
            &memory,
            &[(GuestAddress(0xa000), PAGE)],
            PAGE as u64,
            reports.iter().map(|&(base, len)| (GuestAddress(base), len)),
        );
        assert_eq!(
            spans
                .into_iter()
                .map(|span| (span.region.0, span.guest.start, span.guest.end))
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn reports_discard_both_memslots_before_returning_the_descriptor() {
        let memory = GuestMemoryMmap::from_ranges(&[
            (GuestAddress(0), 4 * PAGE),
            (GuestAddress((4 * PAGE) as u64), 3 * PAGE),
            (GuestAddress((7 * PAGE) as u64), PAGE),
        ])
        .unwrap();
        let queue = VirtQueue::new(GuestAddress(0x1000), &memory, 8);
        for i in 2..8 {
            memory
                .write_slice(&[i as u8; PAGE], GuestAddress((i * PAGE) as u64))
                .unwrap();
        }
        for (index, address, len, flags, next) in [
            (0, 3 * PAGE, 2 * PAGE, 3, 1), // Spans two host mappings.
            (1, 7 * PAGE, PAGE, 3, 2),     // Device window.
            (2, 5 * PAGE, PAGE, 0, 0),     // Not a device-writable buffer.
        ] {
            let desc = &queue.dtable[index];
            desc.addr.set(address as u64);
            desc.len.set(len as u32);
            desc.flags.set(flags);
            desc.next.set(next);
        }
        let mut balloon = Balloon::new()
            .unwrap()
            .with_native_ram_policy(vec![(GuestAddress((7 * PAGE) as u64), PAGE)]);
        let queues = (0..balloon.queue_config().len())
            .map(|index| {
                DeviceQueue::new(
                    if index == super::super::device::FRQ_INDEX {
                        queue.create_queue()
                    } else {
                        Queue::new(8)
                    },
                    Arc::new(EventFd::new(EFD_NONBLOCK).unwrap()),
                )
            })
            .collect();
        balloon
            .activate(
                memory.clone(),
                InterruptTransport::new(DummyIrqChip::new().into(), "balloon-report".into())
                    .unwrap(),
                queues,
            )
            .unwrap();
        queue.avail.ring[0].set(0);
        queue.avail.idx.set(1);
        assert!(balloon.process_frq());
        assert_eq!(queue.used.idx.get(), 1);
        for i in 2..8 {
            let mut bytes = [255; PAGE];
            memory
                .read_slice(&mut bytes, GuestAddress((i * PAGE) as u64))
                .unwrap();
            assert_eq!(bytes, [if matches!(i, 3 | 4) { 0 } else { i as u8 }; PAGE]);
        }
    }
}
