#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <signal.h>

#define SCX_POLICY 7
#define WORKERS 5

struct trial {
    pthread_barrier_t ready;
    atomic_bool stop;
    bool scx;
    double cpu[WORKERS];
};

struct worker {
    struct trial *trial;
    int index;
};

static void require(bool ok, const char *why)
{
    if (!ok) {
        fprintf(stderr, "%s\n", why);
        exit(1);
    }
}

static double cpu_now(void)
{
    struct timespec now;

    require(clock_gettime(CLOCK_THREAD_CPUTIME_ID, &now) == 0, "clock_gettime");
    return now.tv_sec + now.tv_nsec / 1e9;
}

static bool using_scx(void)
{
    char line[256];
    int enabled = 0;
    FILE *file = fopen("/proc/thread-self/sched", "r");

    require(file != NULL, "cannot read thread scheduler state");
    while (fgets(line, sizeof(line), file))
        if (sscanf(line, "ext.enabled : %d", &enabled) == 1)
            break;
    fclose(file);
    return enabled == 1;
}

static unsigned long long fair_instance(void)
{
    char name[32];
    unsigned long long seq;
    FILE *file = fopen("/sys/kernel/sched_ext/root/ops", "r");
    require(file && fscanf(file, "%31s", name) == 1 && !strcmp(name, "pvisor_fair"),
            "pvisor_fair must be attached on the isolated test node");
    fclose(file);
    file = fopen("/sys/kernel/sched_ext/enable_seq", "r");
    require(file && fscanf(file, "%llu", &seq) == 1, "cannot read sched_ext enable sequence");
    fclose(file);
    return seq;
}

static void opt_in(void)
{
    struct sched_param param = {0};
    require(!sched_setscheduler(0, SCX_POLICY, &param), "cannot opt in to SCHED_EXT");
    require(using_scx(), "SCHED_EXT policy set but not active");
}

static void opt_out(void)
{
    struct sched_param param = {0};
    require(!sched_setscheduler(0, SCHED_OTHER, &param), "cannot leave SCHED_EXT");
    require(!using_scx(), "still in sched_ext after opt-out");
}

static void *churn_member(void *arg)
{
    pthread_barrier_t *barrier = arg;
    bool leaves = pthread_barrier_wait(barrier) == PTHREAD_BARRIER_SERIAL_THREAD;
    opt_in();
    pthread_barrier_wait(barrier);
    if (leaves) {
        opt_out();
        opt_in();
        opt_out();
    }
    pthread_barrier_wait(barrier);
    if (!leaves)
        require(using_scx(), "sibling opt-out disabled a live member");
    return NULL;
}

static void wait_success(pid_t pid)
{
    int status;
    require(waitpid(pid, &status, 0) == pid && status == 0, "test child failed");
}

static pid_t fork_child(void)
{
    pid_t parent = getpid();
    pid_t pid = fork();
    require(pid >= 0, "fork failed");
    if (!pid)
        require(!prctl(PR_SET_PDEATHSIG, SIGKILL) && getppid() == parent, "tester exited");
    return pid;
}

static void churn(void)
{
    pid_t holders[32];
    int ready[2], release[2];
    char c;

    alarm(30);
    require(!pipe(ready) && !pipe(release), "pipe failed");
    for (int i = 0; i < 32; i++) {
        holders[i] = fork_child();
        if (!holders[i]) {
            close(release[1]);
            close(ready[0]);
            opt_in();
            if (i == 0)
                opt_out(); /* Stay alive without holding a slot. */
            require(write(ready[1], "r", 1) == 1, "signal enrollment");
            require(read(release[0], &c, 1) == 0, "wait for release");
            require(using_scx() == (i != 0), "holder changed policy");
            _exit(0);
        }
        require(read(ready[0], &c, 1) == 1, "wait for enrollment");
    }
    for (int i = 0; i < 96; i++) {
        pid_t pid = fork_child();
        if (!pid) {
            pthread_barrier_t barrier;
            pthread_t threads[3];
            require(!pthread_barrier_init(&barrier, NULL, 4), "thread barrier");
            for (int j = 0; j < 3; j++)
                require(!pthread_create(&threads[j], NULL, churn_member, &barrier), "pthread_create failed");
            churn_member(&barrier);
            for (int j = 0; j < 3; j++)
                require(!pthread_join(threads[j], NULL), "pthread_join failed");
            _exit(0);
        }
        wait_success(pid);
    }
    close(release[1]);
    for (int i = 0; i < 32; i++)
        wait_success(holders[i]);
    close(release[0]);
    close(ready[0]);
    close(ready[1]);
    puts("churn: 31 enrolled groups + 96 successive four-thread groups; holders unchanged");
}

static void *work(void *arg)
{
    struct worker *worker = arg;
    struct trial *trial = worker->trial;
    double start;

    if (trial->scx)
        opt_in();
    pthread_barrier_wait(&trial->ready);
    start = cpu_now();
    while (!atomic_load_explicit(&trial->stop, memory_order_relaxed))
        ;
    trial->cpu[worker->index] = cpu_now() - start;
    return NULL;
}

static pid_t launch(struct trial *trial, int first, int end)
{
    pid_t pid = fork_child();
    struct worker workers[WORKERS];
    pthread_t threads[WORKERS];

    if (pid)
        return pid;
    for (int i = first; i < end; i++) {
        workers[i] = (struct worker){trial, i};
        require(!pthread_create(&threads[i], NULL, work, &workers[i]), "pthread_create failed");
    }
    for (int i = first; i < end; i++)
        require(!pthread_join(threads[i], NULL), "pthread_join failed");
    _exit(0);
}

int main(int argc, char **argv)
{
    struct trial *trial;
    pthread_barrierattr_t attr;
    cpu_set_t mask, chosen;
    pid_t groups[2];
    double many = 0, share;
    int count = argc == 3 && !strcmp(argv[2], "2") ? 2 : 1;
    int selected = 0;

    if (argc == 2 && !strcmp(argv[1], "churn")) {
        unsigned long long seq = fair_instance();
        churn();
        require(fair_instance() == seq, "scheduler reloaded during churn");
        return 0;
    }
    require((argc == 2 || (argc == 3 && count == 2)) &&
            (!strcmp(argv[1], "normal") || !strcmp(argv[1], "scx")) &&
            (count == 1 || !strcmp(argv[1], "scx")), "usage: fair-test normal|churn|scx [2 for scx]");
    require(!sched_getaffinity(0, sizeof(mask), &mask), "cannot read affinity");
    CPU_ZERO(&chosen);
    for (int i = 0; i < CPU_SETSIZE && selected < count; i++)
        if (CPU_ISSET(i, &mask)) {
            CPU_SET(i, &chosen);
            selected++;
        }
    require(selected == count && !sched_setaffinity(0, sizeof(chosen), &chosen),
            "cannot pin test to requested CPU count");
    trial = mmap(NULL, sizeof(*trial), PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    require(trial != MAP_FAILED, "mmap failed");
    trial->scx = !strcmp(argv[1], "scx");
    require(!pthread_barrierattr_init(&attr) &&
            !pthread_barrierattr_setpshared(&attr, PTHREAD_PROCESS_SHARED) &&
            !pthread_barrier_init(&trial->ready, &attr, WORKERS + 1), "shared barrier");
    alarm(12);
    groups[0] = launch(trial, 0, 1);
    groups[1] = launch(trial, 1, WORKERS);
    pthread_barrier_wait(&trial->ready);
    sleep(3);
    atomic_store_explicit(&trial->stop, true, memory_order_relaxed);
    for (int i = 0; i < 2; i++)
        wait_success(groups[i]);
    for (int i = 1; i < WORKERS; i++) {
        require(trial->cpu[i] > 0.03, "worker starved");
        many += trial->cpu[i];
    }
    require(many + trial->cpu[0] > 2.0 * count, "test CPUs did not receive enough runtime");
    share = trial->cpu[0] / (many + trial->cpu[0]);
    printf("%s (%d CPU): 1-thread process %.3fs, 4-thread process %.3fs, first share %.1f%%\n",
           argv[1], count, trial->cpu[0], many, share * 100);
    if (trial->scx)
        require(share >= .42 && share <= .58, "process-level fairness outside tolerance");
    else
        require(share >= .13 && share <= .27, "baseline thread-level fairness outside tolerance");
    return 0;
}
