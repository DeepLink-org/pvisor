/* Benchmark: B-FS-ENG timing, B-FS-DIAG request counts (separate launches). */
#define _GNU_SOURCE
#include <fcntl.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "failed: %s\n", #x); exit(1); } } while (0)

static uint64_t now(void) {
    struct timespec t;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

int main(int argc, char **argv) {
    CHECK(argc == 2 && chdir("/workspace") == 0 && sysconf(_SC_NPROCESSORS_ONLN) == 4);
    CHECK(strlen(argv[1]) == 1 && argv[1][0] >= '0' && argv[1][0] <= '3');
    uint64_t rounds = (uint64_t)(argv[1][0] - '0');
    for (uint64_t round = 1; round <= rounds; ++round) {
        unsigned char buf[65536];
        size_t len = 0;
        int pipefd[2], status;
        CHECK(pipe2(pipefd, O_CLOEXEC) == 0);
        uint64_t start = now();
        pid_t pid = fork();
        CHECK(pid >= 0);
        if (!pid) {
            CHECK(dup2(pipefd[1], STDOUT_FILENO) == STDOUT_FILENO);
            CHECK(setenv("LC_ALL", "C", 1) == 0);
            execl("/usr/bin/rg", "rg", "--no-config", "--no-ignore", "--threads", "1",
                  "--color", "never", "--sort", "path", "-l", "inode|Inode", "tree", NULL);
            _exit(127);
        }
        CHECK(close(pipefd[1]) == 0);
        ssize_t n;
        while ((n = read(pipefd[0], buf + len, sizeof(buf) - len)) > 0) {
            len += (size_t)n;
            CHECK(len < sizeof(buf));
        }
        CHECK(n == 0 && close(pipefd[0]) == 0);
        CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
        uint64_t elapsed = now() - start;
        printf("SEARCH %" PRIu64 " %" PRIu64 " %zu\n", round, elapsed, len);
        CHECK(fwrite(buf, 1, len, stdout) == len && fflush(stdout) == 0);
    }
    return 0;
}
