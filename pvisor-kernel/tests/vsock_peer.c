#include <errno.h>
#include <linux/vm_sockets.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

enum {
    PORT = 4096, ECHO_SIZE = 256, BLOCK_SIZE = 65536,
    BULK_SIZE = 16 * BLOCK_SIZE, STALLED_SIZE = 64 * BLOCK_SIZE
};

static void fail(const char *operation) {
    perror(operation);
    exit(1);
}

static void transfer(int fd, void *buffer, size_t length, int sending) {
    unsigned char *bytes = buffer;
    const char *operation = sending ? "write vsock" : "read vsock";
    while (length) {
        ssize_t count = sending ? write(fd, bytes, length) : read(fd, bytes, length);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0)
            fail(operation);
        if (count == 0) {
            fprintf(stderr, "%s: no progress with %zu bytes remaining\n", operation, length);
            exit(1);
        }
        bytes += count;
        length -= count;
    }
}

static unsigned char pattern(size_t offset, uint32_t seed) {
    uint32_t n = (uint32_t)offset ^ seed;
    n = (n ^ (n >> 16)) * 0x7feb352du;
    return (unsigned char)(n ^ (n >> 15));
}

static void send_pattern(int fd, size_t length, uint32_t seed) {
    unsigned char block[BLOCK_SIZE];
    for (size_t offset = 0; offset < length; offset += sizeof(block)) {
        size_t count = length - offset < sizeof(block) ? length - offset : sizeof(block);
        for (size_t i = 0; i < count; ++i)
            block[i] = pattern(offset + i, seed);
        transfer(fd, block, count, 1);
    }
}

static void receive_pattern(int fd, size_t length, uint32_t seed) {
    unsigned char block[BLOCK_SIZE];
    for (size_t offset = 0; offset < length; offset += sizeof(block)) {
        size_t count = length - offset < sizeof(block) ? length - offset : sizeof(block);
        transfer(fd, block, count, 0);
        for (size_t i = 0; i < count; ++i) {
            if (block[i] != pattern(offset + i, seed)) {
                fprintf(stderr, "payload mismatch at %zu (seed %u)\n", offset + i, seed);
                exit(1);
            }
        }
    }
}

static int dial(const struct sockaddr_vm *address) {
    int fd = socket(AF_VSOCK, SOCK_STREAM, 0);
    if (fd < 0)
        fail("socket AF_VSOCK");
    if (connect(fd, (const struct sockaddr *)address, sizeof(*address)) < 0)
        fail("connect");
    return fd;
}

int main(int argc, char **argv) {
    if (argc != 2 || (strcmp(argv[1], "server") && strcmp(argv[1], "client")))
        return 2;
    int server = strcmp(argv[1], "server") == 0;
    struct sockaddr_vm address = {
        .svm_family = AF_VSOCK,
        .svm_port = PORT,
        .svm_cid = server ? VMADDR_CID_ANY : VMADDR_CID_HOST,
    };
    int fd, stalled;
    if (server) {
        fd = socket(AF_VSOCK, SOCK_STREAM, 0);
        if (fd < 0)
            fail("socket AF_VSOCK");
        if (bind(fd, (struct sockaddr *)&address, sizeof(address)) < 0)
            fail("bind");
        if (listen(fd, 2) < 0)
            fail("listen");
        if (write(STDOUT_FILENO, "R", 1) != 1)
            fail("report readiness");
        stalled = accept(fd, NULL, NULL);
        if (stalled < 0)
            fail("accept stalled");
        int stream = accept(fd, NULL, NULL);
        if (stream < 0)
            fail("accept");
        close(fd);
        fd = stream;
        unsigned char echo[ECHO_SIZE];
        transfer(fd, echo, sizeof(echo), 0);
        transfer(fd, echo, sizeof(echo), 1);
        receive_pattern(fd, BULK_SIZE, 41);
        send_pattern(fd, BULK_SIZE, 73);
        receive_pattern(stalled, STALLED_SIZE, 97);
    } else {
        stalled = dial(&address);
        send_pattern(stalled, STALLED_SIZE, 97);
        fd = dial(&address);
        send_pattern(fd, ECHO_SIZE, 19);
        receive_pattern(fd, ECHO_SIZE, 19);
        send_pattern(fd, BULK_SIZE, 41);
        receive_pattern(fd, BULK_SIZE, 73);
    }
    if (write(STDOUT_FILENO, "D", 1) != 1)
        fail("report completion");
    /* Keep both endpoints alive until both guests have verified their bytes. */
    char command;
    if (read(STDIN_FILENO, &command, 1) != 1 || command != 'Q')
        return 3;
    close(fd);
    close(stalled);
    return 0;
}
