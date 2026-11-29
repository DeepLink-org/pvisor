"""Exercise the Rust native balloon report on Linux x86_64/KVM."""

import argparse
import os
import selectors
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


def read_memory(pid):
    fields = {}
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in ("Pss", "AnonHugePages"):
            fields[key] = int(value.split()[0])
    return fields


def run(runner, guest, cpus, thp, reporting):
    env = dict(
        os.environ,
        PVISOR_GUEST_KERNEL="rust-native",
        PVISOR_DIAG_NATIVE_THP=str(thp),
    )
    env.pop("PVISOR_DIAG_NATIVE_FREE_PAGE_REPORTING", None)
    if not reporting:
        env["PVISOR_DIAG_NATIVE_FREE_PAGE_REPORTING"] = "0"
    with tempfile.TemporaryDirectory(prefix="pvisor-free-report-") as directory:
        root = Path(directory)
        shutil.copy2(guest, root / "probe")
        cmd = [
            runner,
            "--rootfs",
            root,
            "--cpus",
            str(cpus),
            "--memory",
            "256",
            "--task-stdio",
            "--",
            "/probe",
        ]
        with (
            (root / "runner.log").open("w+b") as log,
            subprocess.Popen(
                cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, env=env
            ) as proc,
        ):
            samples = {}
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(proc.stdout, selectors.EVENT_READ)
                    for marker in (b"TOUCHED\n", b"RELEASED\n", b"REUSED\n"):
                        line = b""
                        deadline = time.monotonic() + 10
                        while not line.endswith(b"\n"):
                            if not selector.select(max(0, deadline - time.monotonic())):
                                raise TimeoutError(marker)
                            chunk = os.read(proc.stdout.fileno(), 64)
                            if not chunk:
                                raise RuntimeError(f"guest exited waiting for {marker!r}")
                            line += chunk
                        if line != marker:
                            raise RuntimeError(f"expected {marker!r}, got {line!r}")
                        if marker == b"RELEASED\n":
                            time.sleep(0.3)
                        samples[marker.strip().decode()] = read_memory(proc.pid)
                        proc.stdin.write(b"!")
                        proc.stdin.flush()
                if (code := proc.wait(timeout=10)) != 0:
                    raise RuntimeError(f"guest exit {code}")
            except Exception:
                log.seek(0)
                print(log.read().decode(errors="replace"))
                raise
            finally:
                if proc.poll() is None:
                    proc.kill()
            return samples


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--guest", type=Path, required=True)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument(
        "--require-reclaim",
        action="store_true",
        help="require at least 1 MiB incremental PSS drop with THP disabled",
    )
    args = parser.parse_args()
    changes = {}
    for thp in (0, 1):
        for reporting in (0, 1):
            samples = run(args.binary.resolve(), args.guest.resolve(), args.cpus, thp, reporting)
            before = samples["TOUCHED"]["Pss"]
            after = samples["RELEASED"]["Pss"]
            changes[thp, reporting] = after - before
            mode = "default" if reporting else "disabled"
            print(
                f"vCPUs={args.cpus} THP={thp} reporting={mode}: "
                f"Pss change {after - before:+} KiB; {samples}",
                flush=True,
            )
    if args.require_reclaim and changes[0, 0] - changes[0, 1] < 1024:
        raise RuntimeError("incremental PSS drop below 1 MiB with THP disabled")


if __name__ == "__main__":
    main()
