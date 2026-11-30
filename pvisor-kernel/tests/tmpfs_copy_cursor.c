// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#undef NDEBUG
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void check_copy(int fd, size_t page) {
    unsigned char *src = malloc(page + 16), *dst = malloc(page + 16);
    assert(src && dst);
    for (size_t i = 0; i < page + 16; ++i)
        src[i] = (unsigned char)(1 + i % 127);

    const size_t sizes[] = {0, 1, 7, 8, 9, 63, 64, page - 1, page, page + 1};
    for (size_t s = 0; s < 8; ++s) {
        for (size_t d = 0; d < 8; ++d) {
            for (size_t i = 0; i < sizeof(sizes) / sizeof(*sizes); ++i) {
                size_t n = sizes[i];
                memset(dst, 0xa6, page + 16);
                assert(pwrite(fd, src + s, n, 0) == (ssize_t)n);
                assert(pread(fd, dst + d, n, 0) == (ssize_t)n);
                assert(memcmp(src + s, dst + d, n) == 0);
                assert(dst[d + n] == 0xa6 && (!d || dst[d - 1] == 0xa6));
            }
        }
    }

    unsigned char *area = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(area != MAP_FAILED && mprotect(area + page, page, PROT_NONE) == 0);
    const size_t prefixes[] = {0, 1, 7, 8, 9, 31, 64};
    for (size_t i = 0; i < sizeof(prefixes) / sizeof(*prefixes); ++i) {
        size_t n = prefixes[i];
        unsigned char *end = area + page - n;
        assert(pwrite(fd, src, 128, 0) == 128);
        memset(area, 0xa6, page);
        assert(pread(fd, end, n + 16, 0) == -1 && errno == EFAULT);
        assert(memcmp(end, src, n) == 0 && end[-1] == 0xa6);
        memset(end, 0xe1, n);
        assert(pwrite(fd, end, n + 16, 0) == -1 && errno == EFAULT);
        assert(pread(fd, dst, 128, 0) == 128);
        for (size_t j = 0; j < n; ++j) assert(dst[j] == 0xe1);
        assert(memcmp(dst + n, src + n, 128 - n) == 0);
    }
    assert(munmap(area, 2 * page) == 0);
    free(dst);
    free(src);
}

static void check_cursor(void) {
    const char *names[] = {".", "..", "a", "c"};
    assert(mkdir("dir", 0700) == 0);
    int fd = open("dir", O_RDONLY | O_DIRECTORY);
    assert(fd >= 0);
    for (const char *p = "abc"; *p; ++p) {
        char name[] = {*p, 0};
        int child = openat(fd, name, O_CREAT | O_EXCL | O_WRONLY, 0600);
        assert(child >= 0 && close(child) == 0);
    }
    assert(unlinkat(fd, "b", 0) == 0);
    for (int pass = 0; pass < 2; ++pass) {
        assert(lseek(fd, 0, SEEK_SET) == 0);
        unsigned char record[24];
        for (size_t i = 0; i < sizeof(names) / sizeof(*names); ++i) {
            assert(syscall(SYS_getdents64, fd, record, 16) == -1 && errno == EINVAL);
            assert(syscall(SYS_getdents64, fd, record, sizeof(record)) == 24);
            assert(memcmp(record + 19, names[i], strlen(names[i]) + 1) == 0);
        }
        assert(syscall(SYS_getdents64, fd, record, sizeof(record)) == 0);
        assert(syscall(SYS_getdents64, fd, record, sizeof(record)) == 0);
    }
    assert(close(fd) == 0);
}

int main(void) {
    assert(mkdir("/ram", 0700) == 0 || errno == EEXIST);
    assert(mount("tmpfs", "/ram", "tmpfs", 0, NULL) == 0 && chdir("/ram") == 0);
    int fd = open("file", O_RDWR | O_CREAT | O_EXCL, 0600);
    assert(fd >= 0);
    long page = sysconf(_SC_PAGESIZE);
    assert(page >= 128);
    check_copy(fd, (size_t)page);
    assert(close(fd) == 0);
    check_cursor();
    puts("TMPFS_COPY_CURSOR_OK");
}
