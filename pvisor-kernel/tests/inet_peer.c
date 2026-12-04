/* The same probe can be run over two ordinary IPv4 TCP interfaces. */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

enum { SIZE = 65536, RING_TEST_SIZE = 3 * 1024 * 1024 + 123, PORT = 4096 };

static void check(int ok, const char *message) {
    if (!ok) {
        fprintf(stderr, "%s (errno %d)\n", message, errno);
        exit(1);
    }
}

static void io(int fd, unsigned char *p, size_t count, int sending) {
    while (count != 0) {
        size_t split = count / 3;
        struct iovec parts[3] = {
            {.iov_base = p, .iov_len = split},
            {.iov_base = p + split, .iov_len = 0},
            {.iov_base = p + split, .iov_len = count - split},
        };
        ssize_t n = sending ? writev(fd, parts, 3) : readv(fd, parts, 3);
        if (n < 0 && errno == EINTR)
            continue;
        check(n > 0, sending ? "write" : "read");
        p += n;
        count -= n;
    }
}

static struct sockaddr_in endpoint(const char *address, unsigned int port) {
    struct sockaddr_in result = {.sin_family = AF_INET, .sin_port = htons(port)};
    check(inet_pton(AF_INET, address, &result.sin_addr) == 1, "inet_pton");
    return result;
}

static int same_endpoint(struct sockaddr_in a, struct sockaddr_in b) {
    return a.sin_family == b.sin_family && a.sin_port == b.sin_port &&
           a.sin_addr.s_addr == b.sin_addr.s_addr;
}

static void wait_command(char expected) {
    char command;
    check(read(STDIN_FILENO, &command, 1) == 1 && command == expected, "barrier");
}

static void finish(void) {
    check(write(STDOUT_FILENO, "D", 1) == 1, "done");
    wait_command('Q');
}

int main(int argc, char **argv) {
    if (argc != 2 && argc != 3)
        return 2;
    size_t count = argc == 3 && !strcmp(argv[2], "large") ? RING_TEST_SIZE : SIZE;

    int server = !strcmp(argv[1], "server") || !strcmp(argv[1], "server-refused");
    int refused = !strcmp(argv[1], server ? "server-refused" : "client-refused");
    if (!server && !refused && strcmp(argv[1], "client"))
        return 2;
    if (server && refused) {
        check(write(STDOUT_FILENO, "R", 1) == 1, "ready without a listener");
        finish();
        return 0;
    }
    struct sockaddr_in address = endpoint("10.231.70.11", PORT);
    struct sockaddr_in client = endpoint("10.231.70.12", 58000);
    int fd = socket(AF_INET, SOCK_STREAM | (server ? 0 : SOCK_NONBLOCK), IPPROTO_TCP);
    check(fd >= 0, "socket");
    check(setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &(int){1}, sizeof(int)) == 0, "TCP_NODELAY");
    if (server) {
        check(bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0, "bind");
        check(listen(fd, 16) == 0, "listen");
        check(write(STDOUT_FILENO, "R", 1) == 1, "ready");
        struct sockaddr_in remote;
        socklen_t len = sizeof(remote);
        int stream = accept(fd, (struct sockaddr *)&remote, &len);
        check(stream >= 0, "accept");
        check(len == sizeof(remote) && same_endpoint(remote, client), "accept source address");
        close(fd);
        fd = stream;
    } else {
        int result = connect(fd, (struct sockaddr *)&address, sizeof(address));
        check(result == -1 && errno == EINPROGRESS, "nonblocking connect");
        int ep = epoll_create1(0);
        struct epoll_event event = {.events = EPOLLOUT};
        check(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event) == 0, "register connect");
        check(epoll_wait(ep, &event, 1, 2500) == 1, "wait connect");
        int error;
        socklen_t len = sizeof(error);
        check(getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &len) == 0 &&
              error == (refused ? ECONNREFUSED : 0), "SO_ERROR");
        close(ep);
        if (refused) {
            finish();
            close(fd);
            return 0;
        }
        // Leave connect nonblocking in the first phase, then use blocking reads/writes.
        check(fcntl(fd, F_SETFL, 0) == 0, "make stream blocking");
    }
    struct sockaddr_in actual;
    socklen_t len = sizeof(actual);
    check(getpeername(fd, (struct sockaddr *)&actual, &len) == 0 &&
          same_endpoint(actual, server ? client : address), "peer address");
    len = sizeof(actual);
    check(getsockname(fd, (struct sockaddr *)&actual, &len) == 0 &&
          same_endpoint(actual, server ? address : client), "local address");

    unsigned char *data = malloc(count);
    check(data != NULL, "allocate payload");
    if (!server) {
        for (size_t i = 0; i < count; ++i)
            data[i] = i % 251;
        size_t sent = 0;
        if (count == RING_TEST_SIZE) {
            check(fcntl(fd, F_SETFL, O_NONBLOCK) == 0, "nonblocking writer");
            while (sent < count) {
                ssize_t n = write(fd, data + sent, count - sent);
                if (n < 0 && errno == EAGAIN)
                    break;
                check(n > 0, "fill send ring");
                sent += n;
            }
            check(sent == 1024 * 1024, "bounded ring capacity");
            check(write(STDOUT_FILENO, "B", 1) == 1, "backpressure");
            check(fcntl(fd, F_SETFL, 0) == 0, "blocking writer");
        }
        io(fd, data + sent, count - sent, 1);
        check(shutdown(fd, SHUT_WR) == 0, "shutdown write");
    } else if (count == RING_TEST_SIZE) {
        wait_command('G');
        unsigned char first;
        check(recv(fd, &first, 1, MSG_PEEK) == 1 && first == 0, "peek without consuming");
    }
    io(fd, data, count, 0);
    for (size_t i = 0; i < count; ++i)
        check(data[i] == i % 251, "payload integrity");
    if (server) {
        unsigned char extra;
        check(read(fd, &extra, 1) == 0, "EOF after request");
        io(fd, data, count, 1);
    }
    free(data);
    finish();
    close(fd);
    return 0;
}
