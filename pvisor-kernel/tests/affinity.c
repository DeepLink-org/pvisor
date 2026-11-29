// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#undef NDEBUG
#include <assert.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

struct check {
    int ready;
    int cpu;
    cpu_set_t expected;
};

static void *check_child(void *arg) {
    const struct check *c = arg;
    char ready;
    assert(read(c->ready, &ready, 1) == 1 && ready == '!');
    cpu_set_t actual;
    CPU_ZERO(&actual);
    assert(sched_getaffinity(0, sizeof(actual), &actual) == 0);
    assert(CPU_EQUAL(&actual, &c->expected));
    assert(sched_getcpu() == c->cpu);
    return NULL;
}

static void check_inheritance(int thread, int cpu, const cpu_set_t *original) {
    int pipefd[2];
    assert(pipe(pipefd) == 0);
    struct check c = {.ready = pipefd[0], .cpu = cpu};
    CPU_ZERO(&c.expected);
    CPU_SET(cpu, &c.expected);
    assert(sched_setaffinity(0, sizeof(c.expected), &c.expected) == 0);

    pthread_t tid;
    pid_t pid = -1;
    if (thread) {
        assert(pthread_create(&tid, NULL, check_child, &c) == 0);
    } else {
        pid = fork();
        assert(pid >= 0);
        if (pid == 0) {
            check_child(&c);
            _exit(0);
        }
    }

    assert(sched_setaffinity(0, sizeof(*original), original) == 0);
    assert(write(pipefd[1], "!", 1) == 1);
    if (thread) {
        assert(pthread_join(tid, NULL) == 0);
    } else {
        int status;
        assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
    assert(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
}

int main(void) {
    cpu_set_t original;
    CPU_ZERO(&original);
    assert(sched_getaffinity(0, sizeof(original), &original) == 0);
    int current = sched_getcpu();
    assert(current >= 0 && CPU_ISSET(current, &original));
    int peer = 0;
    while (peer < CPU_SETSIZE && (peer == current || !CPU_ISSET(peer, &original)))
        ++peer;
    assert(peer < CPU_SETSIZE);
    check_inheritance(0, peer, &original);
    check_inheritance(1, peer, &original);
    puts("AFFINITY_INHERITANCE_OK");
}
