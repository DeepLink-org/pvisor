#!/usr/bin/env python3
"""Compare equal VM weights with request-scoped CPU priority on Linux/KVM."""

import argparse
import contextlib
import json
import math
import os
import signal
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

IMAGE = "python:3.12-alpine"
EQUAL = 100
VCPUS = 2
CGROUP = Path("/sys/fs/cgroup")
SYSTEMCTL = ["systemctl", "--user"]
SCX = Path("/sys/kernel/sched_ext")
SCHED_EXT = 7

SOURCE = """
import pathlib, sysconfig
sources = sorted(pathlib.Path(sysconfig.get_path('stdlib')).glob('*.py'))[:48]
assert len(sources) == 48
"""
COMPILE = (
    SOURCE
    + """
import py_compile, tempfile
with tempfile.TemporaryDirectory() as output:
    for source in sources:
        py_compile.compile(str(source), cfile=f'{output}/{source.name}c', doraise=True)
"""
)
BACKGROUND = (
    SOURCE
    + """
import gzip, multiprocessing
data = b''.join(source.read_bytes() for source in sources)

def compress(i):
    counter = pathlib.Path(f'/tmp/cpu-scheduling-{i}')
    staged = counter.with_suffix('.new')
    done = 0
    while True:
        gzip.compress(data, compresslevel=6, mtime=0)
        done += 1
        staged.write_text(str(done))
        staged.replace(counter)

workers = [multiprocessing.Process(target=compress, args=(i,)) for i in range(worker_count)]
for worker in workers:
    worker.start()
for worker in workers:
    worker.join()
"""
)
SNAPSHOT = """
import json, pathlib, time
counts = [int(pathlib.Path(f'/tmp/cpu-scheduling-{i}').read_text()) for i in range(worker_count)]
print(json.dumps([time.monotonic(), counts]))
"""


def command(argv, timeout=30):
    return subprocess.run(argv, check=True, capture_output=True, text=True, timeout=timeout).stdout


def percentile(samples, p):
    return sorted(samples)[math.ceil(len(samples) * p) - 1]


def require_scx():
    if (SCX / "state").read_text().strip() != "enabled" or (
        SCX / "root/ops"
    ).read_text().strip() != "pvisor_fair":
        raise RuntimeError("the pvisor_fair sched_ext policy must be attached")


def scx_enabled(tid):
    for line in Path(f"/proc/{tid}/sched").read_text().splitlines():
        key, _, value = line.partition(":")
        if key.strip() == "ext.enabled":
            return value.strip() == "1"
    return False


class VM:
    def __init__(self, pvisor, name, cpus, log, vcpus=VCPUS):
        self.pvisor = pvisor
        self.name = name
        self.unit = f"{name}.scope"
        self.cpus = cpus
        self.vcpus = vcpus
        self.log = log
        self.process = None
        self.group = None

    def launch(self, workload):
        with self.log.open("w") as log:
            self.process = subprocess.Popen(
                [
                    "systemd-run",
                    "--user",
                    "--scope",
                    "--quiet",
                    f"--unit={self.unit}",
                    f"-pCPUWeight={EQUAL}",
                    "--",
                    "taskset",
                    "-c",
                    ",".join(map(str, self.cpus)),
                    self.pvisor,
                    "run",
                    "--rm",
                    "--name",
                    self.name,
                    "--network",
                    "none",
                    "--cpus",
                    str(self.vcpus),
                    IMAGE,
                    *workload,
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
            )

    def guest(self, code, timeout=30):
        return command([self.pvisor, "exec", self.name, "python", "-c", code], timeout)

    def ready(self, probe):
        deadline = time.monotonic() + 60
        while self.process.poll() is None and time.monotonic() < deadline:
            try:
                self.guest(probe, timeout=3)
                break
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                time.sleep(0.25)
        else:
            raise RuntimeError(f"{self.name} did not become ready: {self.log.read_text()}")
        group = command([*SYSTEMCTL, "show", "-p", "ControlGroup", "--value", self.unit]).strip()
        if not group.startswith("/") or Path(group).name != self.unit:
            raise RuntimeError(f"{self.unit}: unexpected cgroup {group!r}")
        self.group = CGROUP / group.lstrip("/")
        self.verify()

    def verify_weight(self, expected):
        actual = int((self.group / "cpu.weight").read_text())
        if actual != expected:
            raise RuntimeError(f"{self.unit}: cpu.weight {actual}, expected {expected}")

    def verify(self):
        self.verify_weight(EQUAL)
        threads = []
        owners = set()
        for pid in (self.group / "cgroup.procs").read_text().split():
            for task in Path(f"/proc/{pid}/task").glob("*"):
                try:
                    if (task / "comm").read_text().startswith("fc_vcpu "):
                        threads.append((int(task.name), os.sched_getaffinity(int(task.name))))
                        owners.add(pid)
                except (FileNotFoundError, ProcessLookupError):
                    continue
        if (
            len(owners) != 1
            or len(threads) != self.vcpus
            or any(mask != set(self.cpus) for _, mask in threads)
        ):
            raise RuntimeError(f"{self.unit}: unexpected vCPU membership or affinity: {threads}")
        return sorted(tid for tid, _ in threads)

    @contextlib.contextmanager
    def scx(self):
        require_scx()
        tids = self.verify()
        with contextlib.ExitStack() as restore:
            for tid in tids:
                original = os.sched_getscheduler(tid)
                if original != os.SCHED_OTHER:
                    raise RuntimeError(f"{self.unit}: vCPU {tid} is not in the normal policy")
                os.sched_setscheduler(tid, SCHED_EXT, os.sched_param(0))
                restore.callback(os.sched_setscheduler, tid, original, os.sched_param(0))
                if not scx_enabled(tid):
                    raise RuntimeError(f"{self.unit}: vCPU {tid} did not enter sched_ext")
            yield
            require_scx()
            if not all(scx_enabled(tid) for tid in tids):
                raise RuntimeError(f"{self.unit}: a vCPU left sched_ext during the window")

    def weight(self, value):
        command([*SYSTEMCTL, "set-property", "--runtime", self.unit, f"CPUWeight={value}"])
        self.verify_weight(value)

    def cpu_usage(self):
        stats = dict(line.split() for line in (self.group / "cpu.stat").read_text().splitlines())
        return int(stats["usage_usec"])

    def snapshot(self):
        stamp, counts = json.loads(self.guest(f"worker_count = {self.vcpus}\n" + SNAPSHOT))
        if len(counts) != self.vcpus:
            raise RuntimeError(f"{self.unit}: expected one progress counter per background worker")
        return stamp, counts, self.cpu_usage()

    def close(self):
        if self.process is None or self.process.poll() is not None:
            return
        try:
            command([self.pvisor, "stop", "--timeout", "2", self.name], timeout=15)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            # --rm can remove the container and scope before the launcher exits.
            if self.process.poll() is None and (self.group is None or self.group.exists()):
                try:
                    command([*SYSTEMCTL, "stop", self.unit], timeout=15)
                except subprocess.CalledProcessError as error:
                    if error.returncode != 5 or self.group is None or self.group.exists():
                        raise
        self.process.wait(timeout=15)


def dispatch(vm, boost):
    if boost is None:
        vm.guest(COMPILE)
        return
    try:
        vm.weight(boost)
        vm.guest(COMPILE)
    finally:
        vm.weight(EQUAL)


def throughput(before, after):
    start, initial, cpu_start = before
    end, final, cpu_end = after
    deltas = [count - old for count, old in zip(final, initial, strict=True)]
    if end <= start or not deltas or min(deltas) <= 0 or cpu_end <= cpu_start:
        raise RuntimeError("background workers did not all make progress")
    return {
        "jobs": sum(deltas),
        "seconds": end - start,
        "jobs_per_sec": sum(deltas) / (end - start),
        "cpu_usec": cpu_end - cpu_start,
    }


def window(front, batch, args, mode):
    vms = [front, *batch]
    for vm in vms:
        vm.verify()
    before = [vm.snapshot() for vm in batch]
    start = time.monotonic()
    latencies = []
    queue = []
    request_cpu = []
    for i in range(args.samples):
        release = start + i * args.interval
        time.sleep(max(0, release - time.monotonic()))
        initial = [vm.cpu_usage() for vm in vms]
        queue.append((time.monotonic() - release) * 1000)
        dispatch(front, args.boost if mode == "aware" else None)
        latencies.append((time.monotonic() - release) * 1000)
        request_cpu.append([vm.cpu_usage() - old for vm, old in zip(vms, initial, strict=True)])
    time.sleep(max(0, start + args.samples * args.interval - time.monotonic()))
    after = [vm.snapshot() for vm in batch]
    return {
        "mode": mode,
        "latency_ms": latencies,
        "queue_ms": queue,
        "request_cpu_usec": request_cpu,
        "background": [throughput(a, b) for a, b in zip(before, after, strict=True)],
    }


def summarize(windows):
    result = {}
    for mode in dict.fromkeys(w["mode"] for w in windows):
        selected = [w for w in windows if w["mode"] == mode]
        samples = [ms for w in selected for ms in w["latency_ms"]]
        queue = [ms for w in selected for ms in w["queue_ms"]]
        service = [end - wait for end, wait in zip(samples, queue, strict=True)]
        backgrounds = [w["background"] for w in selected]
        cpu = [counts for w in selected for counts in w["request_cpu_usec"]]
        result[mode] = {
            "samples": len(samples),
            "p50_ms": percentile(samples, 0.50),
            "p95_ms": percentile(samples, 0.95),
            "p99_ms": percentile(samples, 0.99),
            "queue_p95_ms": percentile(queue, 0.95),
            "service_p95_ms": percentile(service, 0.95),
            "foreground_share_during_requests": sum(c[0] for c in cpu) / sum(map(sum, cpu)),
            "background_jobs_per_sec": sum(
                sum(w[i]["jobs"] for w in backgrounds) / sum(w[i]["seconds"] for w in backgrounds)
                for i in range(len(backgrounds[0]))
            ),
        }
    return result


def experiment(args, cpus):
    prefix = f"pvisor-cpu-{uuid.uuid4().hex[:12]}"
    command([*SYSTEMCTL, "show", "-p", "ControlGroup", "--value"])
    if args.scx:
        require_scx()
    with tempfile.TemporaryDirectory(prefix=prefix) as logs, contextlib.ExitStack() as cleanup:

        def launch(role, vcpus, workload):
            name = f"{prefix}-{role}"
            vm = VM(args.pvisor, name, cpus, Path(logs) / name, vcpus)
            cleanup.callback(vm.close)
            vm.launch(workload)
            return vm

        front = launch("front", args.front_vcpus, ["sleep", "infinity"])
        workload = ["python", "-c", f"worker_count = {args.batch_vcpus}\n" + BACKGROUND]
        batch = [launch(f"batch{i}", args.batch_vcpus, workload) for i in range(args.batch_vms)]
        front.ready(COMPILE)
        for vm in batch:
            vm.ready(f"worker_count = {vm.vcpus}\n" + SNAPSHOT)
        names = {vm.name: vm.verify() for vm in [front, *batch]}
        if len({vm.group.parent for vm in [front, *batch]}) != 1:
            raise RuntimeError("VM scopes are not siblings")
        windows = []
        alternative = "scx" if args.scx else "aware"
        first, second = (alternative, "equal") if args.aware_first else ("equal", alternative)
        for mode in (first, second, second, first):
            print(f"Measuring {mode} ({args.samples} requests)", file=sys.stderr)
            with contextlib.ExitStack() as policy:
                if mode == "scx":
                    for vm in [front, *batch]:
                        policy.enter_context(vm.scx())
                windows.append(window(front, batch, args, mode))
        return {
            "config": {
                **vars(args),
                "host_cpus": cpus,
                "image": IMAGE,
                "equal_weight": EQUAL,
                "vcpu_tids": names,
            },
            "summary": summarize(windows),
            "windows": windows,
        }


def interrupted(_signum, _frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pvisor", default="pvisor")
    parser.add_argument("--samples", type=int, default=20, help="requests per window")
    parser.add_argument(
        "--interval", type=float, default=1.5, help="request release spacing in seconds"
    )
    parser.add_argument(
        "--boost", type=int, default=800, help="CPUWeight during an interactive request"
    )
    parser.add_argument(
        "--aware-first", action="store_true", help="reverse the mode order for a repeat run"
    )
    parser.add_argument(
        "--scx",
        action="store_true",
        help="compare equal VM-level sched_ext with Linux equal weights",
    )
    parser.add_argument("--front-vcpus", type=int, choices=range(1, 9), default=VCPUS)
    parser.add_argument("--batch-vcpus", type=int, choices=range(1, 9), default=VCPUS)
    parser.add_argument("--batch-vms", type=int, choices=(1, 2), default=2)
    args = parser.parse_args()
    if (
        not 2 <= args.samples <= 1000
        or not 0.1 <= args.interval <= 10
        or not EQUAL < args.boost <= 10000
    ):
        parser.error("expected 2–1000 samples, interval 0.1–10 s and boost 101–10000")
    if not (CGROUP / "cgroup.controllers").is_file() or not os.access(
        "/dev/kvm", os.R_OK | os.W_OK
    ):
        parser.error("requires writable /dev/kvm and cgroup v2")
    cpus = sorted(os.sched_getaffinity(0))[:2]
    if len(cpus) != 2:
        parser.error("requires at least two CPUs in the caller's affinity mask")
    signal.signal(signal.SIGTERM, interrupted)
    try:
        print(json.dumps(experiment(args, cpus), indent=2))
    except subprocess.CalledProcessError as error:
        parser.exit(1, f"{error}\n{error.stderr or ''}")
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"{error}\n")
    except KeyboardInterrupt:
        parser.exit(130, "interrupted\n")


if __name__ == "__main__":
    main()
