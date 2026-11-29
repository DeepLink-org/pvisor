/* SPDX-License-Identifier: MPL-2.0 */

.text

# MMIO fallible transfers use byte accesses regardless of alignment.
.global __memcpy_fallible_bytes
.type __memcpy_fallible_bytes, @function
__memcpy_fallible_bytes:
    and     x7, x0, x1
    begin_user_access x7
    b       memcpy_loop
.size __memcpy_fallible_bytes, .-__memcpy_fallible_bytes

# Copies `size` bytes from `src` to `dst`. This function works with exception
# handling and can recover from a page fault. The source range must not overlap
# with the destination range (In virtual address level. Their corresponding
# physical addresses can be overlapped).
#
# Returns number of bytes that failed to copy.
.global __memcpy_fallible
.type __memcpy_fallible, @function
__memcpy_fallible: # (dst: *mut u8, src: *const u8, size: usize) -> usize
    and     x7, x0, x1
    begin_user_access x7
    orr     x3, x0, x1
    tst     x3, #7
    b.ne    memcpy_loop
.Lwords:
    cmp     x2, #8
    b.lo    memcpy_loop
.Lword_load:
    ldr     x3, [x1]
.Lword_store:
    str     x3, [x0]
    add     x1, x1, #8
    add     x0, x0, #8
    sub     x2, x2, #8
    b       .Lwords
memcpy_loop:
    cbz     x2, memcpy_exit
memcpy_load:
    ldrb    w3, [x1], #1
memcpy_store:
    strb    w3, [x0], #1
    add     x2, x2, #-1
    b       memcpy_loop
memcpy_exit:
    mov     x0, x2
    end_user_access
    ret
.size __memcpy_fallible, .-__memcpy_fallible

.pushsection .ex_table, "a", @progbits
    .balign 8
    # Retry a faulting word bytewise from the last committed position.
    .quad .Lword_load
    .quad memcpy_loop
    .quad .Lword_store
    .quad memcpy_loop
    .quad memcpy_load
    .quad memcpy_exit
    .quad memcpy_store
    .quad memcpy_exit
.popsection
