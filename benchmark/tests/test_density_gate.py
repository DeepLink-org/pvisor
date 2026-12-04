import contextlib
import errno
import io
import json
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "replay"))
import density_gate as gate


class DensityGateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.cohort, self.events, self.output = (
            root / n for n in ("cohort.json", "events", "gate")
        )
        self.cohort.write_text(json.dumps({"cohort": [{"task": "a"}, {"task": "b"}]}))
        self.event("prepared", task="a")
        self.event("prepared", task="b")
        self.group = root / "group"
        self.group.mkdir()
        (root / "cgroup.controllers").write_text("memory")
        for name, value in {
            "memory.max": "1000",
            "memory.swap.max": "0",
            "memory.events": "oom_kill 0",
            "memory.current": "700",
            "memory.reclaim": "",
        }.items():
            (self.group / name).write_text(value)
        self.stat(500)
        for p in (patch.object(gate, "CGROUP_ROOT", root), patch.object(gate, "sync_volume")):
            self.addCleanup(p.stop)
            p.start()

    def stat(self, file):
        (self.group / "memory.stat").write_text(
            f"anon 150\nfile {file}\nkernel 50\nshmem 20\nfile_dirty 10\nfile_writeback 5\n"
        )

    def event(self, kind, **kwargs):
        with self.events.open("a") as stream:
            print(json.dumps({"kind": kind, "t": time.monotonic(), **kwargs}), file=stream)

    def run_gate(self, action, *extra):
        argv = [
            action,
            "--cohort",
            str(self.cohort),
            "--events",
            str(self.events),
            "--output",
            str(self.output),
            *extra,
        ]
        if action == "start":
            argv += ["--cgroup", str(self.group), "--volume", "/test-mount"]
        with contextlib.redirect_stdout(io.StringIO()) as stdout:
            gate.main(argv)
        return stdout.getvalue().strip()

    def receipt(self):
        return json.loads((self.output / "cache-gate.json").read_text())

    def test_default_reclaims_once_then_publishes_common_start(self):
        opened = float(self.run_gate("start"))
        self.event("replay_enter", task="a")
        self.run_gate("verify")
        gate.sync_volume.assert_called_once_with(Path("/test-mount"))
        self.assertEqual((self.group / "memory.reclaim").read_text(), "465 swappiness=0")
        self.assertEqual(self.receipt()["reclaim_result"], "accepted")
        start_event = json.loads(self.events.read_text().splitlines()[2])
        self.assertEqual(start_event, {"kind": "window_start", "t": opened, "participants": 2})
        with self.assertRaises(ValueError):
            self.run_gate("start")
        gate.sync_volume.assert_called_once()

    def test_natural_never_syncs_or_requests_reclaim_and_requires_explicit_verification(self):
        self.run_gate("start", "--cache-policy", "natural")
        self.run_gate("verify", "--cache-policy", "natural")
        gate.sync_volume.assert_not_called()
        self.assertEqual((self.group / "memory.reclaim").read_bytes(), b"")
        with self.assertRaises(ValueError):
            self.run_gate("verify")

    def test_partial_request_keeps_observed_delta(self):
        def partial(fd, request):
            self.stat(75)
            raise BlockingIOError(errno.EAGAIN, "partial reclaim")

        with patch.object(gate.os, "write", side_effect=partial) as write:
            self.run_gate("start")
        self.run_gate("verify")
        write.assert_called_once()
        self.assertEqual(self.receipt()["file_reduction_bytes"], 425)
        self.assertEqual(self.receipt()["reclaim_result"], "partial")

    def test_no_eligible_file_pages(self):
        self.stat(20)
        with patch.object(gate.os, "write") as write:
            self.run_gate("start")
        self.run_gate("verify")
        write.assert_not_called()
        self.assertEqual(self.receipt()["requested_bytes"], 0)

    def test_short_write_keeps_counters_and_blocks_start(self):
        with patch.object(gate.os, "write", return_value=1), self.assertRaises(OSError):
            self.run_gate("start")
        self.assertFalse(self.receipt()["ok"])
        self.assertIn("after", self.receipt())
        self.assertNotIn("window_start", self.events.read_text())
        with self.assertRaises(ValueError):
            self.run_gate("verify")

    def test_sync_failure_blocks_replay(self):
        gate.sync_volume.side_effect = PermissionError("sync failed")
        with self.assertRaises(PermissionError):
            self.run_gate("start")
        self.assertFalse(self.receipt()["ok"])
        self.assertNotIn("window_start", self.events.read_text())

    def test_requires_every_distinct_task_and_no_early_tools(self):
        for second in (None, ("prepared", "a"), ("prepared", "x"), ("tool_begin", "a")):
            with self.subTest(second=second):
                self.events.write_text("")
                self.event("prepared", task="a")
                if second:
                    self.event(second[0], task=second[1])
                with self.assertRaises(ValueError):
                    self.run_gate("start")
                self.assertFalse(self.output.exists())

    def test_verifier_rejects_tool_timestamp_before_window(self):
        self.run_gate("start")
        self.event("tool_begin", task="a", t=0)
        with self.assertRaises(ValueError):
            self.run_gate("verify")

    def test_verifier_rejects_tampered_evidence(self):
        self.run_gate("start")
        original = self.receipt()
        for key, value in (("cohort_sha256", "other"), ("requested_bytes", 1), ("ended", 0)):
            with self.subTest(key=key):
                (self.output / "cache-gate.json").write_text(json.dumps({**original, key: value}))
                with self.assertRaises(ValueError):
                    self.run_gate("verify")

    def test_requires_zero_swap_even_for_natural_control(self):
        (self.group / "memory.swap.max").write_text("max")
        with self.assertRaises(ValueError):
            self.run_gate("start", "--cache-policy", "natural")
        self.assertNotIn("window_start", self.events.read_text())
