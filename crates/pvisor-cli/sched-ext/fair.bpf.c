// SPDX-License-Identifier: GPL-2.0-only
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

#define GROUPS 32
#define SLICE_NS 2000000ULL

extern s32 scx_bpf_create_dsq(u64 dsq_id, s32 node) __ksym;
extern void scx_bpf_dsq_insert(struct task_struct *p, u64 dsq_id, u64 slice, u64 flags) __ksym;
extern bool scx_bpf_dsq_move_to_local(u64 dsq_id) __ksym;
extern s32 scx_bpf_dsq_nr_queued(u64 dsq_id) __ksym;
extern void scx_bpf_error_bstr(char *fmt, unsigned long long *data, u32 size) __ksym;
extern bool scx_bpf_task_set_slice(struct task_struct *p, u64 slice) __ksym;

struct group {
    u64 served;
    u64 running;
    u64 runnable;
    u64 born;
    u32 tgid;
    u32 members;
};

struct registry {
    struct bpf_spin_lock lock;
    struct group groups[GROUPS];
};

struct member {
    u64 start;
    u32 slot;
};

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, u32);
    __type(value, struct registry);
} registry SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_TASK_STORAGE);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    __type(key, int);
    __type(value, struct member);
} membership SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, u32);
    __type(value, u32);
} exit_status SEC(".maps");

u64 vtime;
char LICENSE[] SEC("license") = "GPL";

static struct registry *table(void)
{
    u32 zero = 0;

    return bpf_map_lookup_elem(&registry, &zero);
}

static struct member *member(struct task_struct *p)
{
    return bpf_task_storage_get(&membership, p, 0, 0);
}

static struct group *group(u32 slot)
{
    struct registry *r = table();

    return r && slot < GROUPS ? &r->groups[slot] : 0;
}

SEC("struct_ops.s/fair_init_task")
s32 BPF_PROG(fair_init_task, struct task_struct *p, struct scx_init_task_args *args)
{
    struct member *m = bpf_task_storage_get(&membership, p, 0, BPF_LOCAL_STORAGE_GET_F_CREATE);

    if (!m)
        return -12;
    m->slot = GROUPS;
    return 0;
}

SEC("struct_ops/fair_enable")
void BPF_PROG(fair_enable, struct task_struct *p)
{
    struct member *m = member(p);
    struct registry *r = table();
    u64 born = p->group_leader->start_boottime;
    u32 tgid = p->tgid, slot = GROUPS;

    if (r && m) {
        bpf_spin_lock(&r->lock);
        for (u32 i = 0; i < GROUPS; i++) {
            struct group *g = &r->groups[i];
            if (g->members && g->tgid == tgid && g->born == born) {
                slot = i;
                break;
            }
            if (!g->members && slot == GROUPS)
                slot = i;
        }
        if (slot < GROUPS) {
            struct group *g = &r->groups[slot];
            if (!g->members)
                *g = (struct group){.born = born, .tgid = tgid, .served = vtime};
            g->members++;
            m->slot = slot;
        }
        bpf_spin_unlock(&r->lock);
    }
    if (slot == GROUPS) {
        char error[] = "pvisor_fair: no group slot for tgid %llu";
        u64 args[] = {tgid};

        scx_bpf_error_bstr(error, args, sizeof(args));
    }
}

SEC("struct_ops/fair_disable")
void BPF_PROG(fair_disable, struct task_struct *p)
{
    struct member *m = member(p);
    struct registry *r = table();

    if (!r || !m)
        return;
    u32 slot = m->slot;
    if (slot < GROUPS) {
        /* Last disable runs after dequeue; a sleeping but enrolled member still owns a slot. */
        bpf_spin_lock(&r->lock);
        r->groups[slot].members--;
        m->slot = GROUPS;
        bpf_spin_unlock(&r->lock);
    }
}

SEC("struct_ops/fair_enqueue")
void BPF_PROG(fair_enqueue, struct task_struct *p, u64 flags)
{
    struct member *m = member(p);

    if (!m || m->slot >= GROUPS) {
        char error[] = "pvisor_fair: runnable tgid %llu has no VM slot";
        u64 args[] = {p->tgid};

        scx_bpf_error_bstr(error, args, sizeof(args));
        scx_bpf_dsq_insert(p, SCX_DSQ_GLOBAL, SLICE_NS, flags);
        return;
    }
    scx_bpf_dsq_insert(p, m->slot, SLICE_NS, flags);
}

SEC("struct_ops/fair_runnable")
void BPF_PROG(fair_runnable, struct task_struct *p, u64 flags)
{
    struct member *m = member(p);
    struct group *g = m ? group(m->slot) : 0;
    u64 clock, floor, served;

    if (g && __sync_fetch_and_add(&g->runnable, 1) == 0) {
        clock = vtime;
        floor = clock > SLICE_NS ? clock - SLICE_NS : 0;
        served = g->served;
        if (served < floor)
            __sync_val_compare_and_swap(&g->served, served, floor);
    }
}

SEC("struct_ops/fair_quiescent")
void BPF_PROG(fair_quiescent, struct task_struct *p, u64 flags)
{
    struct member *m = member(p);
    struct group *g = m ? group(m->slot) : 0;

    if (g)
        __sync_fetch_and_sub(&g->runnable, 1);
}

struct pick {
    u64 score;
    u64 served;
    u32 id;
};

static long consider(u32 id, void *context)
{
    struct pick *best = context;
    struct group *g = group(id);
    u64 served, score;

    if (!g || scx_bpf_dsq_nr_queued(id) <= 0)
        return 0;
    served = g->served;
    score = served + g->running * SLICE_NS;
    if (score < best->score) {
        best->score = score;
        best->id = id;
        best->served = served;
    }
    return 0;
}

static void advance(u64 served)
{
    u64 clock = vtime;

    if (served > clock)
        __sync_val_compare_and_swap(&vtime, clock, served);
}

static bool keep_running(struct task_struct *prev, const struct pick *best)
{
    u64 now, served, running;
    struct member *m;
    struct group *g;

    if (!prev || !(prev->scx.flags & SCX_TASK_QUEUED))
        return false;
    m = member(prev);
    if (!m || m->slot == best->id)
        return false;
    g = group(m->slot);
    if (!g)
        return false;
    running = g->running;
    if (!running)
        return false;
    now = prev->se.sum_exec_runtime;
    served = g->served + now - m->start;
    if (served + (running - 1) * SLICE_NS > best->score)
        return false;
    if (!scx_bpf_task_set_slice(prev, SLICE_NS))
        return false;
    /* The previous thread may continue without a stopping/running pair. */
    __sync_fetch_and_add(&g->served, now - m->start);
    m->start = now;
    advance(served);
    return true;
}

SEC("struct_ops/fair_dispatch")
void BPF_PROG(fair_dispatch, s32 cpu, struct task_struct *prev)
{
    struct pick best = {.score = ~0ULL, .id = GROUPS};

    bpf_loop(GROUPS, consider, &best, 0);
    if (keep_running(prev, &best) || best.id == GROUPS)
        return;
    if (scx_bpf_dsq_move_to_local(best.id)) {
        advance(best.served);
        return;
    }
    /* Affinity restrictions and competing dispatchers can invalidate a pick. */
    for (u32 id = 0; id < GROUPS; id++)
        if (id != best.id && scx_bpf_dsq_move_to_local(id))
            return;
}

SEC("struct_ops/fair_running")
void BPF_PROG(fair_running, struct task_struct *p)
{
    struct member *m = member(p);
    struct group *g = m ? group(m->slot) : 0;

    if (g) {
        m->start = p->se.sum_exec_runtime;
        __sync_fetch_and_add(&g->running, 1);
    }
}

SEC("struct_ops/fair_stopping")
void BPF_PROG(fair_stopping, struct task_struct *p, bool runnable)
{
    struct member *m = member(p);
    struct group *g = m ? group(m->slot) : 0;

    if (g) {
        __sync_fetch_and_add(&g->served, p->se.sum_exec_runtime - m->start);
        __sync_fetch_and_sub(&g->running, 1);
    }
}

SEC("struct_ops.s/fair_init")
s32 BPF_PROG(fair_init)
{
    for (u32 id = 0; id < GROUPS; id++) {
        s32 ret = scx_bpf_create_dsq(id, -1);

        if (ret)
            return ret;
    }
    return 0;
}

SEC("struct_ops/fair_exit")
void BPF_PROG(fair_exit, struct scx_exit_info *info)
{
    u32 key = 0, value = 1;

    bpf_map_update_elem(&exit_status, &key, &value, BPF_ANY);
}

SEC(".struct_ops.link")
struct sched_ext_ops fair = {
    .init_task = (void *)fair_init_task,
    .enable = (void *)fair_enable,
    .disable = (void *)fair_disable,
    .runnable = (void *)fair_runnable,
    .quiescent = (void *)fair_quiescent,
    .enqueue = (void *)fair_enqueue,
    .dispatch = (void *)fair_dispatch,
    .running = (void *)fair_running,
    .stopping = (void *)fair_stopping,
    .init = (void *)fair_init,
    .exit = (void *)fair_exit,
    .flags = SCX_OPS_SWITCH_PARTIAL | SCX_OPS_ENQ_LAST,
    .name = "pvisor_fair",
};
