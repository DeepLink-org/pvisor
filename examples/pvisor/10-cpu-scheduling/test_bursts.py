import unittest
from concurrent.futures import Future

from bursts import BATCH, COMPILE, MODES, choose, summary, wave


class ImmediatePool:
    def submit(self, fn, index):
        result = Future()
        result.set_result(fn(index))
        return result


class DispatchTest(unittest.TestCase):
    def test_same_burst_changes_order_not_work(self):
        order = [1, 2, 3, 0]
        for mode in MODES:
            calls = []

            class TestVM:
                def __init__(self, index):
                    self.index = index

                def guest(self, code):
                    calls.append((self.index, code))

            records = wave([TestVM(i) for i in range(4)], mode, order, 0, ImmediatePool())
            expected = [0, 1, 2, 3] if mode in ("priority2", "borrow1") else order
            self.assertEqual(calls, [(i, COMPILE if i == 0 else BATCH) for i in expected])
            self.assertEqual([r["vm"] for r in records], list(range(4)))
            self.assertTrue(all(0 <= r["queue_ms"] <= r["latency_ms"] for r in records))

    def test_only_pending_interactive_can_borrow_one_extra_slot(self):
        self.assertIsNone(choose([3, 0], 2, "priority2"))
        self.assertEqual(choose([3, 0], 2, "borrow1"), 0)
        self.assertIsNone(choose([3], 2, "borrow1"))
        self.assertIsNone(choose([0], 3, "borrow1"))
        self.assertEqual(choose([3], 1, "borrow1"), 3)

    def test_wave_time_includes_last_background_job(self):
        jobs = [
            {"queue_ms": 0, "latency_ms": 5, "end_ms": 155},
            {"queue_ms": 0, "latency_ms": 130, "end_ms": 130},
            {"queue_ms": 2, "latency_ms": 160, "end_ms": 160},
            {"queue_ms": 130, "latency_ms": 240, "end_ms": 240},
        ]
        rows = summary([{"delay_ms": 150, "mode": m, "jobs": jobs} for m in MODES])
        row = rows["150ms/priority2"]
        self.assertEqual(row["front_p50_ms"], 5)
        self.assertEqual(row["wave_p50_ms"], 240)
        self.assertEqual(row["batch_max_wait_ms"], 130)


if __name__ == "__main__":
    unittest.main()
