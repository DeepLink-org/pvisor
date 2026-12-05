#include <bpf/bpf.h>
#include <bpf/libbpf.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>

static volatile sig_atomic_t stop;

static void stopping(int signo)
{
    (void)signo;
    stop = 1;
}

int main(int argc, char **argv)
{
    struct sigaction action = {.sa_handler = stopping};
    struct bpf_object *obj;
    struct bpf_map *ops, *exit_map;
    struct bpf_link *link;
    uint32_t key = 0, exited;
    int status = 1;

    if (argc != 2) {
        fprintf(stderr, "usage: %s fair.bpf.o\n", argv[0]);
        return 2;
    }
    sigaction(SIGINT, &action, NULL);
    sigaction(SIGTERM, &action, NULL);
    obj = bpf_object__open_file(argv[1], NULL);
    if (libbpf_get_error(obj) || !obj)
        return 1;
    if (bpf_object__load(obj))
        goto out;
    ops = bpf_object__find_map_by_name(obj, "fair");
    exit_map = bpf_object__find_map_by_name(obj, "exit_status");
    if (!ops || !exit_map)
        goto out;
    link = bpf_map__attach_struct_ops(ops);
    if (libbpf_get_error(link) || !link)
        goto out;
    puts("pvisor_fair attached (SCHED_EXT opt-in only)");
    fflush(stdout);
    while (!stop && !bpf_map_lookup_elem(bpf_map__fd(exit_map), &key, &exited) && !exited)
        sleep(1);
    if (stop)
        status = 0;
    else
        fputs("pvisor_fair detached unexpectedly; inspect the kernel sched_ext exit log\n", stderr);
    bpf_link__destroy(link);
out:
    bpf_object__close(obj);
    return status;
}
