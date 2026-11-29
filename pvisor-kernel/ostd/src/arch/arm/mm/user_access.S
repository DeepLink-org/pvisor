/* SPDX-License-Identifier: MPL-2.0 */

# x6 holds the previous PAN state for both the success and exception-table exits.
# A negative address denotes the kernel half of the 48-bit address space.
.macro begin_user_access address
    mov     x6, xzr
    tbnz    \address, #63, 1f
    mrs     x7, id_aa64mmfr1_el1
    ubfx    x7, x7, #20, #4
    cbz     x7, 1f
    mrs     x6, S3_0_C4_C2_3  // PAN
    msr     S3_0_C4_C2_3, xzr
1:
.endm

.macro end_user_access
    cbz     x6, 1f
    msr     S3_0_C4_C2_3, x6
1:
.endm
