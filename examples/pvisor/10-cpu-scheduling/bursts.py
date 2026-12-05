#!/usr/bin/env python3
"""Measure the cost and benefit of non-preemptive tool dispatch on equal-weight VMs."""

import argparse
import json
import os
import signal
import sys
import tempfile
import time
import uuid
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextlib import ExitStack
from pathlib import Path
from statistics import median

from run import COMPILE, IMAGE, SCX, SOURCE, VM, command, interrupted

MODES = ("open", "fifo2", "priority2", "borrow1")
BATCH = (
    SOURCE
    + """
import gzip
data = b''.join(source.read_bytes() for source in sources)
for _ in range(24):
    result = gzip.compress(data, compresslevel=6, mtime=0)
assert gzip.decompress(result) == data
"""
)


def choose(ready, active, mode):
    if not ready:
        return None
    if mode == "open":
        return ready[0]
    if active >= 2:
        return 0 if mode == "borrow1" and active == 2 and 0 in ready else None
    return 0 if mode in ("priority2", "borrow1") and 0 in ready else ready[0]


def wave(vms, mode, order, delay, pool):
    pending = list(order)
    start = time.monotonic()
    arrivals = [start + delay, start, start, start]

    def execute(index):
        dispatched = time.monotonic()
        vms[index].guest(COMPILE if index == 0 else BATCH)
        end = time.monotonic()
        return {
            "vm": index,
            "queue_ms": 1000 * (dispatched - arrivals[index]),
            "latency_ms": 1000 * (end - arrivals[index]),
            "end_ms": 1000 * (end - start),
        }

    running = set()
    records = []
    while pending or running:
        now = time.monotonic()
        ready = sorted((i for i in pending if arrivals[i] <= now), key=arrivals.__getitem__)
        while (i := choose(ready, len(running), mode)) is not None:
            ready.remove(i)
            pending.remove(i)
            running.add(pool.submit(execute, i))
        future_releases = [arrivals[i] for i in pending if arrivals[i] > now]
        timeout = max(0, min(future_releases) - time.monotonic()) if future_releases else None
        if not running:
            time.sleep(timeout)
            continue
        done, running = wait(running, timeout=timeout, return_when=FIRST_COMPLETED)
        records.extend(f.result() for f in done)
    return sorted(records, key=lambda r: r["vm"])


def summary(waves):
    rows = {}
    for delay in sorted({w["delay_ms"] for w in waves}):
        for mode in MODES:
            samples = [w["jobs"] for w in waves if w["mode"] == mode and w["delay_ms"] == delay]
            rows[f"{delay}ms/{mode}"] = {
                "waves": len(samples),
                "front_p50_ms": median(s[0]["latency_ms"] for s in samples),
                "front_queue_p50_ms": median(s[0]["queue_ms"] for s in samples),
                "batch_queue_p50_ms": median(r["queue_ms"] for s in samples for r in s[1:]),
                "batch_max_wait_ms": max(r["queue_ms"] for s in samples for r in s[1:]),
                "wave_p50_ms": median(max(r["end_ms"] for r in s) for s in samples),
            }
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, choices=(12, 24, 48), default=12)
    args = parser.parse_args()
    cpus = sorted(os.sched_getaffinity(0))[:2]
    if len(cpus) != 2 or (
        (SCX / "state").exists() and (SCX / "state").read_text().strip() != "disabled"
    ):
        parser.error("requires two allowed CPUs and the default Linux scheduler")
    prefix = f"pv-burst-{uuid.uuid4().hex[:10]}"
    signal.signal(signal.SIGTERM, interrupted)
    waves = []
    with tempfile.TemporaryDirectory() as logs, ExitStack() as cleanup:
        vms = []
        for i in range(4):
            name = f"{prefix}-{i}"
            vm = VM("pvisor", name, cpus, Path(logs) / name, vcpus=1)
            cleanup.callback(vm.close)
            vm.launch(["sleep", "infinity"])
            vm.ready(COMPILE if i == 0 else BATCH)
            vms.append(vm)
        if len({vm.group.parent for vm in vms}) != 1:
            raise RuntimeError("VM scopes must be siblings")
        with ThreadPoolExecutor(max_workers=4) as pool:
            for n in range(args.rounds):
                for vm in vms:
                    vm.verify()
                order = [(i + n) % 4 for i in range(4)]
                for delay in (0, 150) if n % 2 == 0 else (150, 0):
                    # Balanced four-treatment crossover; rotate against VM arrival order.
                    for offset in (0, 1, 3, 2):
                        mode = MODES[(n + n // 4 + offset) % 4]
                        jobs = wave(vms, mode, order, delay / 1000, pool)
                        waves.append({"round": n, "delay_ms": delay, "mode": mode, "jobs": jobs})
                print(f"completed round {n + 1}/{args.rounds}", file=sys.stderr)
        print(
            json.dumps(
                {
                    "pvisor": command(["pvisor", "--version"]).strip(),
                    "kernel": os.uname().release,
                    "image": IMAGE,
                    "cpus": cpus,
                    "summary": summary(waves),
                    "waves": waves,
                }
            ),
            flush=True,
        )


if __name__ == "__main__":
    main()
