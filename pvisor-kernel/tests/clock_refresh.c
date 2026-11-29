// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#undef NDEBUG
#include <assert.h>
#include <elf.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

typedef int (*read_clock)(clockid_t, struct timespec *);

static read_clock vdso_clock(void) {
    uintptr_t base = getauxval(AT_SYSINFO_EHDR);
    assert(base);
    const Elf64_Ehdr *elf = (const void *)base;
    const Elf64_Phdr *ph = (const void *)(base + elf->e_phoff);
    const char *strings = NULL;
    const Elf64_Sym *symbols = NULL;
    unsigned count = 0;
    for (unsigned i = 0; i < elf->e_phnum; ++i) {
        if (ph[i].p_type != PT_DYNAMIC)
            continue;
        const Elf64_Dyn *d = (const void *)(base + ph[i].p_vaddr);
        for (; d->d_tag != DT_NULL; ++d) {
            const void *value = (const void *)(base + d->d_un.d_ptr);
            if (d->d_tag == DT_HASH) count = ((const uint32_t *)value)[1];
            if (d->d_tag == DT_STRTAB) strings = value;
            if (d->d_tag == DT_SYMTAB) symbols = value;
        }
    }
    assert(strings && symbols && count);
    for (unsigned i = 0; i < count; ++i) {
        const char *name = strings + symbols[i].st_name;
        if (!strcmp(name, "__kernel_clock_gettime") || !strcmp(name, "__vdso_clock_gettime"))
            return (read_clock)(base + symbols[i].st_value);
    }
    assert(0 && "missing vDSO clock_gettime");
}

static int64_t nanos(struct timespec ts) {
    assert(ts.tv_nsec >= 0 && ts.tv_nsec < 1000000000);
    return ts.tv_sec * INT64_C(1000000000) + ts.tv_nsec;
}

static int64_t sample(read_clock vdso, clockid_t clock) {
    struct timespec ts;
    assert(vdso(clock, &ts) == 0);
    return nanos(ts);
}

static void check_pair(read_clock vdso, clockid_t fine, clockid_t coarse) {
    struct timespec before, after;
    assert(syscall(SYS_clock_gettime, fine, &before) == 0);
    int64_t value = sample(vdso, coarse);
    assert(syscall(SYS_clock_gettime, fine, &after) == 0);
#ifdef __x86_64__
    assert(value % 1000000 == 0);
    const int64_t tolerance = 1000000;
#else
    const int64_t tolerance = 110000000;
#endif
    assert(value <= nanos(after) && value >= nanos(before) - tolerance);
}

int main(void) {
    read_clock vdso = vdso_clock();
    const struct timespec delay = {.tv_sec = 1, .tv_nsec = 250000000};
    int64_t before = sample(vdso, CLOCK_MONOTONIC_COARSE);
    assert(nanosleep(&delay, NULL) == 0);
    assert(sample(vdso, CLOCK_MONOTONIC_COARSE) - before >= 1100000000);
    check_pair(vdso, CLOCK_REALTIME, CLOCK_REALTIME_COARSE);
    check_pair(vdso, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE);

    int64_t start = sample(vdso, CLOCK_MONOTONIC);
    int64_t previous = sample(vdso, CLOCK_MONOTONIC_COARSE);
    while (sample(vdso, CLOCK_MONOTONIC) - start < 400000000) {
        int64_t current = sample(vdso, CLOCK_MONOTONIC_COARSE);
        assert(current >= previous);
        previous = current;
    }
    assert(previous >= start + 280000000);
    puts("CLOCK_REFRESH_OK");
    return 0;
}
