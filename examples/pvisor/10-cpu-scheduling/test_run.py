import os
import subprocess
import unittest
from unittest.mock import Mock, call, patch

from run import COMPILE, EQUAL, SCHED_EXT, VM, dispatch, summarize, throughput


class CpuSchedulingTest(unittest.TestCase):
    def test_baseline_does_not_change_weight(self):
        vm = Mock()
        dispatch(vm, None)
        self.assertEqual(vm.mock_calls, [call.guest(COMPILE)])

    def test_boost_precedes_work_and_is_restored(self):
        vm = Mock()
        dispatch(vm, 800)
        self.assertEqual(vm.mock_calls, [call.weight(800), call.guest(COMPILE), call.weight(EQUAL)])

    def test_failed_work_restores_weight(self):
        vm = Mock()
        vm.guest.side_effect = subprocess.TimeoutExpired("exec", 1)
        with self.assertRaises(subprocess.TimeoutExpired):
            dispatch(vm, 800)
        self.assertEqual(vm.mock_calls, [call.weight(800), call.guest(COMPILE), call.weight(EQUAL)])

    def test_failed_boost_never_dispatches_and_attempts_restore(self):
        vm = Mock()
        vm.weight.side_effect = [RuntimeError("weight verification failed"), None]
        with self.assertRaisesRegex(RuntimeError, "weight verification failed"):
            dispatch(vm, 800)
        self.assertEqual(vm.mock_calls, [call.weight(800), call.weight(EQUAL)])

    def test_scx_enrollment_rolls_back_if_second_vcpu_does_not_join(self):
        vm = VM("pvisor", "test", [0, 1], None)
        vm.verify = Mock(return_value=[42, 43])
        with (
            patch("run.require_scx"),
            patch("run.scx_enabled", side_effect=[True, False]),
            patch("run.os.sched_getscheduler", return_value=os.SCHED_OTHER),
            patch("run.os.sched_setscheduler") as set_policy,
        ):
            with self.assertRaisesRegex(RuntimeError, "vCPU 43 did not enter"):
                with vm.scx():
                    self.fail("incomplete enrollment must not run the workload")
        param = os.sched_param(0)
        self.assertEqual(
            set_policy.call_args_list,
            [
                call(42, SCHED_EXT, param),
                call(43, SCHED_EXT, param),
                call(43, os.SCHED_OTHER, param),
                call(42, os.SCHED_OTHER, param),
            ],
        )

    def test_throughput_checks_each_worker(self):
        self.assertEqual(
            throughput((2, [5, 8], 3), (4, [9, 10], 13)),
            {"jobs": 6, "seconds": 2, "jobs_per_sec": 3, "cpu_usec": 10},
        )
        with self.assertRaisesRegex(RuntimeError, "did not all make progress"):
            throughput((2, [5, 8], 3), (4, [9, 8], 13))

    def test_snapshot_validates_counters_for_vm_vcpu_count(self):
        vm = VM("pvisor", "batch", [0, 1], None, vcpus=4)
        vm.guest = Mock(side_effect=["[2, [5, 6, 7, 8]]", "[3, [9, 10]]"])
        vm.cpu_usage = Mock(return_value=13)
        self.assertEqual(vm.snapshot(), (2, [5, 6, 7, 8], 13))
        self.assertTrue(vm.guest.call_args.args[0].startswith("worker_count = 4\n"))
        with self.assertRaisesRegex(RuntimeError, "one progress counter per background worker"):
            vm.snapshot()

    def test_close_reaps_launcher_when_transient_scope_disappears(self):
        vm = VM("pvisor", "test", [0, 1], None)
        vm.process = Mock()
        vm.process.poll.return_value = None
        vm.group = Mock()
        vm.group.exists.side_effect = [True, False]
        with patch(
            "run.command",
            side_effect=[
                subprocess.CalledProcessError(1, "pvisor"),
                subprocess.CalledProcessError(5, "systemctl"),
            ],
        ):
            vm.close()
        vm.process.wait.assert_called_once_with(timeout=15)

    def test_close_does_not_ignore_failure_for_live_scope(self):
        vm = VM("pvisor", "test", [0, 1], None)
        vm.process = Mock()
        vm.process.poll.return_value = None
        vm.group = Mock()
        vm.group.exists.return_value = True
        with (
            patch(
                "run.command",
                side_effect=[
                    subprocess.CalledProcessError(1, "pvisor"),
                    subprocess.CalledProcessError(5, "systemctl"),
                ],
            ),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            vm.close()

    def test_summary_aggregates_worker_intervals_and_latency(self):
        def sample(mode, latencies, jobs, seconds):
            return {
                "mode": mode,
                "latency_ms": latencies,
                "queue_ms": [0 for _ in latencies],
                "request_cpu_usec": [[40, 30, 30] for _ in latencies],
                "background": [{"jobs": jobs, "seconds": seconds}],
            }

        result = summarize(
            [
                sample("equal", [8, 4], 30, 3),
                sample("aware", [3, 6], 12, 4),
                sample("aware", [1, 2], 30, 2),
                sample("equal", [7, 9], 10, 2),
            ]
        )
        self.assertEqual(result["equal"]["p99_ms"], 9)
        self.assertEqual(result["equal"]["background_jobs_per_sec"], 8)
        self.assertEqual(result["aware"]["p50_ms"], 2)
        self.assertEqual(result["aware"]["service_p95_ms"], 6)
        self.assertEqual(result["aware"]["background_jobs_per_sec"], 7)
        self.assertEqual(result["aware"]["foreground_share_during_requests"], 0.4)


if __name__ == "__main__":
    unittest.main()
