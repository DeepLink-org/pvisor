// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#ifdef __x86_64__
#include <cpuid.h>
#endif
#include <errno.h>
#include <inttypes.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static const uint64_t MS = 1000000;
static const uint64_t SEC = 1000000000;

static uint64_t now(clockid_t clock) {
    struct timespec ts;
    assert(clock_gettime(clock, &ts) == 0);
    return (uint64_t)ts.tv_sec * SEC + (uint64_t)ts.tv_nsec;
}

static struct timespec timespec(uint64_t ns) {
    return (struct timespec){.tv_sec = ns / SEC, .tv_nsec = ns % SEC};
}

static void arm(int fd, uint64_t deadline, uint64_t period) {
    struct itimerspec timer = {.it_value = timespec(deadline),
                               .it_interval = timespec(period)};
    assert(timerfd_settime(fd, TFD_TIMER_ABSTIME, &timer, NULL) == 0);
}

static void expect_empty(int fd) {
    uint64_t count;
    assert(read(fd, &count, sizeof(count)) == -1 && errno == EAGAIN);
}

static void expect_expired(int fd) {
    uint64_t count;
    assert(read(fd, &count, sizeof(count)) == sizeof(count) && count >= 1);
}

static void wait_for(uint64_t delay) {
    uint64_t start = now(CLOCK_MONOTONIC);
    struct timespec ts = timespec(delay);
    assert(nanosleep(&ts, NULL) == 0);
    assert(now(CLOCK_MONOTONIC) - start >= delay);
}

struct counters {
    uint64_t irqs;
    uint64_t timer_softirqs;
};

static struct counters read_counters(void) {
    struct counters counts;
    FILE *stat = fopen("/proc/stat", "r");
    assert(stat);
    char *line = NULL;
    size_t capacity = 0;
    int seen = 0;
    while (getline(&line, &capacity, stat) != -1) {
        if (sscanf(line, "intr %" SCNu64, &counts.irqs) == 1)
            seen |= 1;
        if (sscanf(line, "softirq %*s %*s %" SCNu64, &counts.timer_softirqs) == 1)
            seen |= 2;
    }
    assert(seen == 3 && fclose(stat) == 0);
    free(line);
    return counts;
}

static uint64_t read_deadline_writes(int enabled) {
    FILE *stat = fopen("/proc/stat", "r");
    assert(stat);
    char *line = NULL;
    size_t capacity = 0;
    unsigned cpus = 0, rows = 0, id;
    uint64_t total = 0, writes;
    while (getline(&line, &capacity, stat) != -1) {
        if (strncmp(line, "cpu", 3) == 0 && line[3] >= '0' && line[3] <= '9')
            ++cpus;
        if (sscanf(line, "pvisor_tsc_deadline_writes %u %" SCNu64, &id, &writes) == 2) {
            assert(id == rows++);
            total += writes;
        }
    }
    assert(cpus > 0 && rows == (enabled ? cpus : 0));
    assert(!ferror(stat) && fclose(stat) == 0);
    free(line);
    return total;
}

static void check_timer_stats(int enabled) {
    uint64_t before = read_deadline_writes(enabled);
    wait_for(20 * MS);
    uint64_t after = read_deadline_writes(enabled);
    int deadline_mode = 0;
#ifdef __x86_64__
    unsigned a, b, c, d;
    assert(__get_cpuid(1, &a, &b, &c, &d));
    deadline_mode = (c >> 24) & 1;
#endif
    if (enabled && deadline_mode)
        assert(after > before);
    else
        assert(after == 0 && before == 0);
    printf("TIMER_STATS_OK enabled=%d writes=%" PRIu64 "\n", enabled, after - before);
}

static void check_replacement(clockid_t clock) {
    int blocker = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    int fd = timerfd_create(clock, 0);
    assert(blocker >= 0 && fd >= 0);
    arm(blocker, now(CLOCK_MONOTONIC) + SEC, 0);
    arm(fd, now(clock) + 2 * SEC, 0);
    uint64_t deadline = now(clock) + MS / 5;
    arm(fd, deadline, 0);
    expect_expired(fd);
    assert(now(clock) >= deadline);
    expect_empty(blocker);
    arm(blocker, now(CLOCK_MONOTONIC) + 2 * MS, 0);
    arm(blocker, 0, 0);
    wait_for(5 * MS);
    expect_empty(blocker);
    assert(close(fd) == 0 && close(blocker) == 0);
}

static void check_busy_expiry(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    assert(fd >= 0);
    uint64_t deadline = now(CLOCK_MONOTONIC) + MS / 5;
    arm(fd, deadline, 0);
    uint64_t count;
    ssize_t size;
    do {
        size = read(fd, &count, sizeof(count));
        assert(size != -1 || errno == EAGAIN);
    } while (size == -1);
    assert(size == sizeof(count) && count == 1 && now(CLOCK_MONOTONIC) >= deadline);
    assert(close(fd) == 0);
}

static int compare(const void *a, const void *b) {
    uint64_t lhs = *(const uint64_t *)a, rhs = *(const uint64_t *)b;
    return (lhs > rhs) - (lhs < rhs);
}

static volatile sig_atomic_t prof_fired;

static void on_prof(int sig) {
    prof_fired = sig;
}

struct cpu_burner {
    int caller_cpu;
    atomic_int peer_cpu;
    atomic_bool stop;
};

static void *burn_on_peer(void *argument) {
    struct cpu_burner *burner = argument;
    int cpu = sched_getcpu();
    assert(cpu >= 0);
    atomic_store(&burner->peer_cpu, cpu);
    if (cpu != burner->caller_cpu) {
        uint64_t end = now(CLOCK_MONOTONIC) + 3 * SEC;
        while (!atomic_load(&burner->stop))
            assert(now(CLOCK_MONOTONIC) < end);
    }
    return NULL;
}

static void check_ap_deadlines(int cpu, long cpus) {
    int fd = timerfd_create(CLOCK_MONOTONIC, 0);
    assert(fd >= 0);
    arm(fd, now(CLOCK_MONOTONIC) + SEC, 0);
    uint64_t deadline = now(CLOCK_MONOTONIC) + 2 * MS;
    arm(fd, deadline, 0);
    expect_expired(fd);
    uint64_t expired = now(CLOCK_MONOTONIC);
    assert(expired >= deadline && expired - deadline < 80 * MS);
    assert(close(fd) == 0);

    assert(signal(SIGPROF, on_prof) != SIG_ERR);
    sigset_t mask, saved;
    assert(sigemptyset(&mask) == 0 && sigaddset(&mask, SIGPROF) == 0);
    assert(pthread_sigmask(SIG_BLOCK, &mask, &saved) == 0);
    struct cpu_burner burner = {.caller_cpu = cpu, .peer_cpu = -1};
    pthread_t peer;
    for (long attempt = 0; ; attempt++) {
        assert(attempt < 2 * cpus);
        atomic_store(&burner.peer_cpu, -1);
        assert(pthread_create(&peer, NULL, burn_on_peer, &burner) == 0);
        while (atomic_load(&burner.peer_cpu) < 0)
            assert(sched_yield() == 0);
        if (atomic_load(&burner.peer_cpu) != cpu)
            break;
        assert(pthread_join(peer, NULL) == 0);
    }
    // The AP waits while a thread on a different guest CPU earns the time.
    const struct itimerval timer = {.it_value = {.tv_usec = 30000}};
    uint64_t start = now(CLOCK_PROCESS_CPUTIME_ID);
    alarm(2);
    assert(setitimer(ITIMER_PROF, &timer, NULL) == 0);
    while (!prof_fired)
        assert(sigsuspend(&saved) == -1 && errno == EINTR);
    alarm(0);
    assert(prof_fired == SIGPROF && now(CLOCK_PROCESS_CPUTIME_ID) - start >= 29 * MS);
    atomic_store(&burner.stop, 1);
    assert(pthread_join(peer, NULL) == 0);
    assert(pthread_sigmask(SIG_SETMASK, &saved, NULL) == 0);
}

static void check_smp(int deadline_mode) {
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    assert(cpus > 1);
    uint64_t before = read_counters().irqs;
    wait_for(250 * MS);
    uint64_t idle_irqs = read_counters().irqs - before;
    if (deadline_mode)
        assert(idle_irqs < 80);
    else
        assert(idle_irqs > (uint64_t)cpus * 100);

    // Affinity changes do not currently migrate a runnable task. Test an
    // actual AP selected by the scheduler, not just a requested affinity.
    for (long attempt = 0; attempt < 2 * cpus; attempt++) {
        pid_t child = fork();
        assert(child >= 0);
        if (child == 0) {
            int cpu = sched_getcpu();
            assert(cpu >= 0);
            if (cpu == 0)
                _exit(77);
            check_ap_deadlines(cpu, cpus);
            printf("SMP_DEADLINE_OK cpu=%d idle_irqs=%" PRIu64 "\n", cpu, idle_irqs);
            fflush(stdout);
            _exit(0);
        }
        int status;
        assert(waitpid(child, &status, 0) == child && WIFEXITED(status));
        if (WEXITSTATUS(status) == 77)
            continue;
        assert(WEXITSTATUS(status) == 0);
        return;
    }
    assert(0 && "scheduler did not pick an AP");
}

int main(int argc, char **argv) {
    assert(argc == 2);
    if (strcmp(argv[1], "timer-stats") == 0 || strcmp(argv[1], "timer-stats-off") == 0) {
        check_timer_stats(strcmp(argv[1], "timer-stats") == 0);
        return 0;
    }
    if (strcmp(argv[1], "smp-deadline") == 0 || strcmp(argv[1], "smp-periodic") == 0) {
        check_smp(strcmp(argv[1], "smp-deadline") == 0);
        return 0;
    }
    for (size_t i = 0; i < 3; i++) {
        const clockid_t clocks[] = {CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_BOOTTIME};
        check_replacement(clocks[i]);
    }
    check_busy_expiry();
    int fd = timerfd_create(CLOCK_MONOTONIC, 0);
    assert(fd >= 0);
    uint64_t deadline = now(CLOCK_MONOTONIC) + MS;
    arm(fd, deadline, 2 * MS);
    expect_expired(fd);
    expect_expired(fd);
    assert(now(CLOCK_MONOTONIC) >= deadline + 2 * MS);
    assert(close(fd) == 0);

    uint32_t futex = 0;
    struct timespec timeout = timespec(2 * MS);
    uint64_t start = now(CLOCK_MONOTONIC);
    assert(syscall(SYS_futex, &futex, FUTEX_WAIT_PRIVATE, 0, &timeout, NULL, 0) == -1);
    assert(errno == ETIMEDOUT && now(CLOCK_MONOTONIC) - start >= 2 * MS);

    struct counters start_counts = read_counters();
    wait_for(250 * MS);
    struct counters end_counts = read_counters();
    uint64_t idle_irqs = end_counts.irqs - start_counts.irqs;

    start_counts = read_counters();
    deadline = now(CLOCK_MONOTONIC) + 150 * MS;
    while (now(CLOCK_MONOTONIC) < deadline) {
    }
    end_counts = read_counters();
    uint64_t busy_irqs = end_counts.irqs - start_counts.irqs;
    uint64_t busy_scans = end_counts.timer_softirqs - start_counts.timer_softirqs;
    if (strcmp(argv[1], "tickless") == 0) {
        assert(idle_irqs < 40 && busy_irqs < 40 && busy_scans < 30);
    } else if (strcmp(argv[1], "deadline") == 0) {
        // The busy compatibility tick is still present, but cannot run
        // timer softirq unless there is an actual wall timer to expire.
        assert(idle_irqs < 40 && busy_irqs > 40 && busy_scans < 30);
    } else {
        assert(strcmp(argv[1], "periodic") == 0);
        assert(idle_irqs > 40 && busy_scans > 40);
    }

    enum { SAMPLES = 256 };
    uint64_t lateness[SAMPLES];
    fd = timerfd_create(CLOCK_MONOTONIC, 0);
    assert(fd >= 0);
    for (size_t i = 0; i < SAMPLES; i++) {
        deadline = now(CLOCK_MONOTONIC) + MS / 5;
        arm(fd, deadline, 0);
        expect_expired(fd);
        uint64_t observed = now(CLOCK_MONOTONIC);
        assert(observed >= deadline);
        lateness[i] = observed - deadline;
    }
    assert(close(fd) == 0);
    qsort(lateness, SAMPLES, sizeof(*lateness), compare);
    printf("WALL_DEADLINE_OK %s idle_irqs=%" PRIu64 " busy_irqs=%" PRIu64
           " busy_scans=%" PRIu64 " p50_late_ns=%" PRIu64
           " p95_late_ns=%" PRIu64 "\n",
           argv[1], idle_irqs, busy_irqs, busy_scans,
           lateness[SAMPLES / 2], lateness[SAMPLES * 95 / 100]);
}
