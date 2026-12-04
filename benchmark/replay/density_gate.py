"""Cache policy at the all-ready barrier of a fixed-cohort density replay (B-SWE-RESIDENT-ENG)."""

import argparse
import errno
import hashlib
import json
import math
import os
import subprocess
import time
from pathlib import Path

CGROUP_ROOT = Path("/sys/fs/cgroup")


def barrier_identity(cohort, events, *, auditing):
    data = cohort.read_bytes()
    tasks = [entry["task"] for entry in json.loads(data)["cohort"]]
    expected = set(tasks)
    if (
        not expected
        or len(expected) != len(tasks)
        or not all(isinstance(t, str) and t for t in tasks)
    ):
        raise ValueError("expected a nonempty cohort of unique task names")
    prepared = {}
    start = None
    with events.open() as stream:
        for line in stream:
            event = json.loads(line)
            kind = event["kind"]
            if kind == "prepared":
                task = event["task"]
                if start is not None or task not in expected or task in prepared:
                    raise ValueError(f"unexpected or duplicate prepared event for {task}")
                prepared[task] = event["t"]
            elif kind == "window_start":
                if not auditing or start is not None or prepared.keys() != expected:
                    raise ValueError("unexpected window_start")
                start = event["t"]
                if not math.isfinite(start) or event["participants"] != len(tasks):
                    raise ValueError("invalid window_start")
            elif kind in ("replay_enter", "tool_begin", "attempt_failed", "released"):
                if start is None or not math.isfinite(event["t"]) or event["t"] < start:
                    raise ValueError(f"{kind} before window_start")
    if prepared.keys() != expected or not all(math.isfinite(t) for t in prepared.values()):
        raise ValueError("incomplete readiness evidence")
    identity = dict(
        cohort_sha256=hashlib.sha256(data).hexdigest(),
        participants=len(tasks),
        prepared_at=max(prepared.values()),
    )
    return identity, start


def snapshot(group):
    def counters(name):
        rows = (line.split() for line in (group / name).read_text().splitlines())
        return {key: int(value) for key, value in rows}

    stat = counters("memory.stat")
    fields = ("anon", "file", "kernel", "shmem", "file_dirty", "file_writeback")
    return dict(
        t=time.monotonic(),
        current=int((group / "memory.current").read_text()),
        stat={key: stat[key] for key in fields},
        oom_kill=counters("memory.events")["oom_kill"],
    )


def reclaim(group, budget):
    if not budget:
        return "no_eligible_file_charge"
    request = f"{budget} swappiness=0".encode()
    with (group / "memory.reclaim").open("wb", buffering=0) as stream:
        try:
            # FileIO.write can translate EAGAIN into None. Keep the syscall errno.
            count = os.write(stream.fileno(), request)
        except OSError as exc:
            if exc.errno == errno.EAGAIN:
                return "partial"
            raise
    if count != len(request):
        raise OSError(f"memory.reclaim accepted {count} of {len(request)} request bytes")
    return "accepted"


def clean_file_budget(stat):
    return max(0, stat["file"] - stat["shmem"] - stat["file_dirty"] - stat["file_writeback"])


def sync_volume(volume):
    if volume is None or not volume.is_mount() or volume.stat().st_dev == Path("/").stat().st_dev:
        raise ValueError("expected the dedicated experiment filesystem mount")
    subprocess.run(["sync", "-f", str(volume)], check=True, timeout=120)


def measure(report, group, volume):
    root = CGROUP_ROOT
    if root not in group.parents or not (root / "cgroup.controllers").is_file():
        raise ValueError("expected a dedicated non-root cgroup v2 directory")
    limit = (group / "memory.max").read_text().strip()
    swap = (group / "memory.swap.max").read_text().strip()
    if limit == "max" or swap != "0":
        raise ValueError("expected a finite memory.max and disabled swap")
    report.update(memory_max_bytes=int(limit), swap_max_bytes=int(swap))
    report["before_sync"] = snapshot(group)
    if report["policy"] == "natural":
        report["reclaim_result"] = "skipped"
        report["after"] = snapshot(group)
    else:
        sync_volume(volume)
        report.update(sync_mount=str(volume.resolve()), swappiness=0)
        report["before_reclaim"] = snapshot(group)
        stat = report["before_reclaim"]["stat"]
        budget = clean_file_budget(stat)
        report["requested_bytes"] = budget
        try:
            report["reclaim_result"] = reclaim(group, budget)
        finally:
            report["after"] = snapshot(group)
            report["file_reduction_bytes"] = stat["file"] - report["after"]["stat"]["file"]
    if report["after"]["oom_kill"] != report["before_sync"]["oom_kill"]:
        raise RuntimeError("an OOM kill occurred at the readiness barrier")


def start(args):
    identity, _ = barrier_identity(args.cohort, args.events, auditing=False)
    group = args.cgroup.resolve(strict=True)
    # Reserving the directory before reclaim also rejects competing supervisors.
    args.output.mkdir()
    report = dict(
        **identity, policy=args.cache_policy, group=str(group), began=time.monotonic(), ok=False
    )
    try:
        if report["prepared_at"] > report["began"]:
            raise ValueError("readiness timestamps must use this host's monotonic clock")
        measure(report, group, args.volume)
        report["ok"] = True
    except Exception as exc:
        report["error"] = str(exc)
        raise
    finally:
        report["ended"] = time.monotonic()
        pending = args.output / "cache-gate.tmp"
        pending.write_text(json.dumps(report, indent=2) + "\n")
        pending.replace(args.output / "cache-gate.json")
    with args.events.open("a") as stream:
        opened = time.monotonic()
        stream.write(
            json.dumps(dict(kind="window_start", t=opened, participants=identity["participants"]))
            + "\n"
        )
    print(opened)


def verify(args):
    identity, start = barrier_identity(args.cohort, args.events, auditing=True)
    report = json.loads((args.output / "cache-gate.json").read_bytes())
    if (
        report["ok"] is not True
        or report["policy"] != args.cache_policy
        or any(report[k] != v for k, v in identity.items())
        or start is None
    ):
        raise ValueError("missing, failed or mismatched cache gate")
    order = [identity["prepared_at"], report["began"], report["before_sync"]["t"]]
    if report["before_sync"]["oom_kill"] != report["after"]["oom_kill"]:
        raise ValueError("OOM kill at the barrier")
    if args.cache_policy == "reclaim":
        before, after = report["before_reclaim"]["stat"], report["after"]["stat"]
        budget = clean_file_budget(before)
        outcomes = ("accepted", "partial") if budget else ("no_eligible_file_charge",)
        if (
            report["swappiness"] != 0
            or not report["sync_mount"]
            or report["requested_bytes"] != budget
            or report["reclaim_result"] not in outcomes
            or before["file"] - after["file"] != report["file_reduction_bytes"]
        ):
            raise ValueError("invalid reclaim evidence")
        order.append(report["before_reclaim"]["t"])
    elif report["reclaim_result"] != "skipped":
        raise ValueError("unexpected reclaim on natural-cache run")
    order.extend([report["after"]["t"], report["ended"], start])
    if not all(math.isfinite(t) for t in order) or order != sorted(order):
        raise ValueError("replay started outside the verified barrier order")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    for command in ("start", "verify"):
        p = commands.add_parser(command)
        p.add_argument("--cohort", type=Path, required=True)
        p.add_argument("--events", type=Path, required=True)
        p.add_argument(
            "--output", type=Path, required=True, help="gate evidence directory (fresh for start)"
        )
        p.add_argument("--cache-policy", choices=("reclaim", "natural"), default="reclaim")
        if command == "start":
            p.add_argument("--cgroup", type=Path, required=True)
            p.add_argument("--volume", type=Path, help="dedicated experiment mount for reclaim")
    args = parser.parse_args(argv)
    (start if args.action == "start" else verify)(args)


if __name__ == "__main__":
    main()
