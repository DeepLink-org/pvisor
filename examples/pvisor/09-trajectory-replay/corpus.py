"""Inventory and run one of ten stable, exhaustive Terminal-Bench shards."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import tempfile
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
SHARD_COUNT = 10
# Balance the recorded waits across the ten hosted runner slots.
SHARD_SEED = "130"
PILOT = {"regex-log__3u3r6Mx", "cancel-async-tasks__ausW9LF", "multi-source-data-merger__7MG37GK"}
GRADED_TRIAL = "regex-log__YjNkvGj"


def inventory():
    rows = {}
    tasks = set()
    digest = r"[0-9a-f]{64}"
    for line in (HERE / "cohort.txt").read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        task, image, cpus, memory, *entries = line.split()
        if (
            task in tasks
            or not re.fullmatch(r"[a-z0-9][a-z0-9.-]*", task)
            or not re.fullmatch(rf"docker\.io/alexgshaw/[a-z0-9][a-z0-9.-]*@sha256:{digest}", image)
            or cpus not in {"1", "2", "4"}
            or memory not in {"2GiB", "4GiB", "8GiB"}
            or len(entries) != 5
        ):
            raise ValueError(f"Invalid task: {task}")
        tasks.add(task)
        for entry in entries:
            suffix, sha = entry.split(":")
            trial = f"{task}__{suffix}"
            if (
                trial in rows
                or not re.fullmatch(r"[A-Za-z0-9]{7}", suffix)
                or not re.fullmatch(digest, sha)
            ):
                raise ValueError(f"Invalid trial: {trial}")
            rows[trial] = {
                "image": image,
                "cpus": cpus,
                "memory": memory,
                "sha256": sha,
                "shard": int(hashlib.sha256(f"{SHARD_SEED}:{trial}".encode()).hexdigest(), 16)
                % SHARD_COUNT,
            }
    if (
        len(tasks) != 89
        or len(rows) != 445
        or set(r["shard"] for r in rows.values()) != set(range(SHARD_COUNT))
    ):
        raise ValueError("Expected 445 distinct trials across 89 tasks and ten nonempty shards")
    if not (PILOT | {GRADED_TRIAL}).issubset(rows):
        raise ValueError("Required reference trials are missing")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    rows = inventory()
    selection = parser.add_mutually_exclusive_group(required=True)
    selection.add_argument("--shard", type=int, choices=range(SHARD_COUNT))
    selection.add_argument("--trial", choices=sorted(rows), metavar="TRIAL_ID")
    selection.add_argument("--pilot", action="store_true")
    selection.add_argument("--list", action="store_true", help="Validate and print the inventory")
    args = parser.parse_args()
    if args.list:
        print(json.dumps(rows, indent=2))
        return 0
    if args.trial:
        selected = {args.trial}
    elif args.pilot:
        selected = PILOT
    else:
        selected = {key for key, row in rows.items() if row["shard"] == args.shard}
    work = Path(os.environ.get("WORK_ROOT", HERE / ".work")).resolve()
    work.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="cohort.", dir=work))
    print(f"Records: {root}; selected {len(selected)} trials", flush=True)
    results = {}
    for trial in sorted(selected):
        row = rows[trial]
        record = root / trial
        record.mkdir()
        result = subprocess.run(
            [
                "bash",
                str(HERE / "replay-trial.sh"),
                str(record),
                row["sha256"],
                row["image"],
                row["cpus"],
                row["memory"],
                "grade" if trial == GRADED_TRIAL else "calls-only",
            ],
            check=False,
        )
        results[trial] = result.returncode
        (root / "summary.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"Shard results (exit codes): {dict(Counter(results.values()))}", flush=True)
    return int(any(results.values()))


if __name__ == "__main__":
    raise SystemExit(main())
