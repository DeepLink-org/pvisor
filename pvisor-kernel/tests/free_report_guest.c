// SPDX-License-Identifier: Apache-2.0

#include <stdint.h>
#include <sys/mman.h>
#include <unistd.h>

#define PAGE 4096UL
#define LIVE (8UL << 20)
#define WORK (64UL << 20)

static void stage(const char *marker, size_t length) {
    char byte;
    if (write(1, marker, length) != (ssize_t)length ||
        read(0, &byte, 1) != 1 || byte != '!')
        _exit(2);
}

static volatile uint8_t *map(size_t size) {
    void *address = mmap(NULL, size, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (address == MAP_FAILED)
        _exit(3);
    return address;
}

int main(void) {
    volatile uint8_t *live = map(LIVE);
    volatile uint8_t *work = map(WORK);
    for (size_t i = 0; i < LIVE; i += PAGE)
        live[i] = 0x67;
    for (size_t i = 0; i < WORK; i += PAGE)
        work[i] = 0x42;
    stage("TOUCHED\n", 8);

    if (munmap((void *)work, WORK) != 0)
        return 4;
    stage("RELEASED\n", 9);

    work = map(WORK);
    for (size_t i = 0; i < WORK; i += PAGE) {
        if (work[i] != 0)
            return 5;
        work[i] = 0x11;
    }
    for (size_t i = 0; i < LIVE; i += PAGE) {
        if (live[i] != 0x67)
            return 6;
    }
    stage("REUSED\n", 7);
    return 0;
}
