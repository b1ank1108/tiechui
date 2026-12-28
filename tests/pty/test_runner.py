"""Runner concurrency, retry reporting, and interrupt handling tests for smoke.py."""
import io
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import patch

import smoke


class RunnerTests(unittest.TestCase):
    def test_default_jobs_is_bounded(self):
        with patch.object(smoke.os, "cpu_count", return_value=16):
            self.assertEqual(smoke.default_jobs(), 4)
        with patch.object(smoke.os, "cpu_count", return_value=2):
            self.assertEqual(smoke.default_jobs(), 2)
        with patch.object(smoke.os, "cpu_count", return_value=None):
            self.assertEqual(smoke.default_jobs(), 1)

    def test_jobs_runs_cases_concurrently_without_interleaving_output(self):
        barrier = threading.Barrier(2, timeout=2)

        def fake_run_case(name, background, output, cancelled):
            self.assertEqual(background, "dark")
            barrier.wait()
            if name == "beta":
                output.append("FAIL beta boom")
                output.append("--- screen ---\nbeta screen")
                output.append("Kept failure artifacts: /tmp/fake-beta")
                return False
            return True

        buf = io.StringIO()
        with patch.dict(smoke.CASES, {"alpha": (None, None), "beta": (None, None)}, clear=True), \
                patch.object(smoke, "run_case", side_effect=fake_run_case), \
                redirect_stdout(buf):
            rc = smoke.main(["-j", "2", "alpha", "beta"])

        self.assertEqual(rc, 1)
        lines = buf.getvalue().splitlines()
        self.assertIn("PASS alpha", lines)
        fail_idx = lines.index("FAIL beta boom")
        self.assertEqual(
            lines[fail_idx:fail_idx + 4],
            [
                "FAIL beta boom",
                "--- screen ---",
                "beta screen",
                "Kept failure artifacts: /tmp/fake-beta",
            ],
        )
        self.assertEqual(lines[-1], "SUMMARY: 1/2 failed: beta")

    def test_jobs_one_runs_sequentially_in_order(self):
        seen = []

        def fake_run_case(name, background, output, cancelled):
            seen.append(name)
            return True

        buf = io.StringIO()
        with patch.dict(smoke.CASES, {"first": (None, None), "second": (None, None)}, clear=True), \
                patch.object(smoke, "run_case", side_effect=fake_run_case), \
                redirect_stdout(buf):
            rc = smoke.main(["--jobs", "1", "first", "second"])

        self.assertEqual(rc, 0)
        self.assertEqual(seen, ["first", "second"])
        self.assertEqual(buf.getvalue().splitlines(), ["PASS first", "PASS second"])

    def test_retries_reports_flaky_with_first_failure_preserved(self):
        attempts = {"flaky_case": 0, "bad_case": 0}

        def fake_run_case(name, background, output, cancelled):
            attempts[name] += 1
            if name == "flaky_case" and attempts[name] == 1:
                output.append("FAIL flaky_case transient")
                output.append("Kept failure artifacts: /tmp/flaky-1")
                return False
            if name == "flaky_case":
                return True
            output.append(f"FAIL bad_case attempt-{attempts[name]}")
            output.append(f"Kept failure artifacts: /tmp/bad-{attempts[name]}")
            return False

        buf = io.StringIO()
        with patch.dict(smoke.CASES, {"flaky_case": (None, None), "bad_case": (None, None)}, clear=True), \
                patch.object(smoke, "run_case", side_effect=fake_run_case), \
                redirect_stdout(buf):
            rc = smoke.main(["--jobs", "2", "--retries", "1", "flaky_case", "bad_case"])

        self.assertEqual(rc, 1)
        self.assertEqual(attempts, {"flaky_case": 2, "bad_case": 2})
        lines = buf.getvalue().splitlines()
        flaky_idx = lines.index("FAIL flaky_case transient")
        self.assertEqual(
            lines[flaky_idx:flaky_idx + 3],
            [
                "FAIL flaky_case transient",
                "Kept failure artifacts: /tmp/flaky-1",
                "FLAKY flaky_case",
            ],
        )
        self.assertIn("SUMMARY: 1/2 flaky: flaky_case", lines)
        self.assertEqual(lines[-1], "SUMMARY: 1/2 failed: bad_case")

    def test_invalid_jobs_is_rejected(self):
        err = io.StringIO()
        with redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
            smoke.main(["--jobs", "0"])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("--jobs", err.getvalue())

    def test_keyboard_interrupt_aborts_active_fixtures_and_returns_130(self):
        aborted = []

        class DummyFixture:
            def abort(self):
                aborted.append(True)

        started = threading.Event()
        released = threading.Event()

        def fake_run_case(name, background, output, cancelled):
            started.set()
            released.wait(2)
            return False

        def interrupting_as_completed(_futures):
            started.wait(2)
            released.set()
            raise KeyboardInterrupt()

        dummy = DummyFixture()
        with patch.dict(smoke.CASES, {"a": (None, None), "b": (None, None)}, clear=True), \
                patch.object(smoke, "run_case", side_effect=fake_run_case), \
                patch.object(smoke.concurrent.futures, "as_completed", side_effect=interrupting_as_completed):
            with smoke.ACTIVE_LOCK:
                smoke.ACTIVE_FIXTURES.add(dummy)
            try:
                rc = smoke.main(["--jobs", "2", "a", "b"])
            finally:
                with smoke.ACTIVE_LOCK:
                    smoke.ACTIVE_FIXTURES.discard(dummy)

        self.assertEqual(rc, 130)
        self.assertEqual(aborted, [True])


if __name__ == "__main__":
    unittest.main()
