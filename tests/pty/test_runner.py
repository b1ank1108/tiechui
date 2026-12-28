"""Runner concurrency, retry reporting, and interrupt handling tests for smoke.py."""
from contextlib import redirect_stderr, redirect_stdout
import io
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

import smoke


class FakeScreen:
    def __init__(self, contents):
        self._contents = contents

    def text(self):
        return self._contents


class FakeSession:
    def __init__(self, contents=""):
        self.screen = FakeScreen(contents)

    def check(self, condition, message):
        if not condition:
            raise AssertionError(message + "\n--- screen ---\n" + self.screen.text())


class FakeMock:
    def __init__(self, replies):
        self.replies = list(replies)
        self.requests = []
        self.errors = []


class FakeFixture:
    def __init__(self, name, replies, background, root):
        self.name = name
        self.background = background
        self.root = root
        self.root.mkdir(parents=True, exist_ok=True)
        self.mock = FakeMock(replies)
        self.sessions = []
        self.closed = []
        self.aborted = False
        self.aborted_event = threading.Event()

    def start(self, contents="ready"):
        session = FakeSession(contents)
        self.sessions.append(session)
        return session

    def abort(self):
        self.aborted = True
        self.aborted_event.set()

    def close(self, failed):
        self.closed.append(failed)
        if failed:
            (self.root / "kept").write_text("1", encoding="utf-8")
        elif self.root.exists():
            shutil.rmtree(self.root)


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.fixtures = []
        self.lock = threading.Lock()

    def make_fixture(self, name, replies, background="dark"):
        with self.lock:
            index = len(self.fixtures) + 1
            fixture = FakeFixture(name, replies, background, self.root / f"{name}-{index}")
            self.fixtures.append(fixture)
            return fixture

    def fixtures_for(self, name):
        return [fixture for fixture in self.fixtures if fixture.name == name]

    def assert_contiguous_lines(self, lines, expected):
        start = lines.index(expected[0])
        self.assertEqual(lines[start:start + len(expected)], expected)

    def test_default_jobs_is_bounded(self):
        with patch.object(smoke.os, "cpu_count", return_value=16):
            self.assertEqual(smoke.default_jobs(), 4)
        with patch.object(smoke.os, "cpu_count", return_value=2):
            self.assertEqual(smoke.default_jobs(), 2)
        with patch.object(smoke.os, "cpu_count", return_value=None):
            self.assertEqual(smoke.default_jobs(), 1)

    def test_jobs_runs_cases_concurrently_without_interleaving_output(self):
        barrier = threading.Barrier(3, timeout=5)
        active_seen = {}

        def alpha_case(fixture):
            with smoke.ACTIVE_LOCK:
                active_seen["alpha"] = fixture in smoke.ACTIVE_FIXTURES
            barrier.wait()
            fixture.start("alpha ok")
            fixture.mock.requests.append({"ok": True})

        def beta_case(fixture):
            barrier.wait()
            fixture.start("beta line 1\nbeta line 2")
            raise RuntimeError("boom")

        def gamma_case(fixture):
            barrier.wait()
            fixture.start("gamma screen")
            raise subprocess.CalledProcessError(2, ["chui"], stderr=b"child failed")

        cases = {
            "alpha": (alpha_case, lambda: [object()]),
            "beta": (beta_case, list),
            "gamma": (gamma_case, list),
        }
        buf = io.StringIO()
        with patch.dict(smoke.CASES, cases, clear=True), \
                patch.object(smoke, "Fixture", side_effect=self.make_fixture), \
                redirect_stdout(buf):
            rc = smoke.main(["-j", "3", "alpha", "beta", "gamma"])

        self.assertEqual(rc, 1)
        self.assertEqual(active_seen, {"alpha": True})
        self.assertEqual(smoke.ACTIVE_FIXTURES, set())

        alpha_fx = self.fixtures_for("alpha")[0]
        beta_fx = self.fixtures_for("beta")[0]
        gamma_fx = self.fixtures_for("gamma")[0]
        self.assertEqual(alpha_fx.background, "dark")
        self.assertEqual(alpha_fx.closed, [False])
        self.assertFalse(alpha_fx.root.exists())
        self.assertEqual(beta_fx.closed, [True])
        self.assertTrue((beta_fx.root / "kept").exists())
        self.assertEqual(gamma_fx.closed, [True])
        self.assertTrue((gamma_fx.root / "kept").exists())

        lines = buf.getvalue().splitlines()
        self.assertIn("PASS alpha", lines)
        self.assert_contiguous_lines(lines, [
            "FAIL beta boom",
            "--- screen ---",
            "beta line 1",
            "beta line 2",
            f"Kept failure artifacts: {beta_fx.root}",
        ])
        self.assert_contiguous_lines(lines, [
            "FAIL gamma Command '['chui']' returned non-zero exit status 2.",
            "--- screen ---",
            "gamma screen",
            "Child stderr: child failed",
            f"Kept failure artifacts: {gamma_fx.root}",
        ])
        self.assertEqual(lines[-1], "SUMMARY: 2/3 failed: beta, gamma")

    def test_jobs_one_runs_sequentially_in_order(self):
        events = []

        def make_case(label):
            def case(fixture):
                events.append(f"enter:{label}")
                fixture.start(label)
                events.append(f"exit:{label}")
            return case

        cases = {"first": (make_case("first"), list), "second": (make_case("second"), list)}
        buf = io.StringIO()
        with patch.dict(smoke.CASES, cases, clear=True), \
                patch.object(smoke, "Fixture", side_effect=self.make_fixture), \
                redirect_stdout(buf):
            rc = smoke.main(["--jobs", "1", "first", "second"])

        self.assertEqual(rc, 0)
        self.assertEqual(events, ["enter:first", "exit:first", "enter:second", "exit:second"])
        self.assertEqual([fixture.closed for fixture in self.fixtures], [[False], [False]])
        self.assertTrue(all(not fixture.root.exists() for fixture in self.fixtures))
        self.assertEqual(smoke.ACTIVE_FIXTURES, set())
        self.assertEqual(buf.getvalue().splitlines(), ["PASS first", "PASS second"])

    def test_retries_reports_flaky_with_first_failure_preserved(self):
        attempts = {"flaky_case": 0, "bad_case": 0}
        attempt2_barrier = threading.Barrier(2, timeout=5)

        def flaky_case(fixture):
            attempts["flaky_case"] += 1
            if attempts["flaky_case"] == 1:
                fixture.start("flaky screen 1")
                raise RuntimeError("transient")
            attempt2_barrier.wait()
            fixture.start("flaky ok")

        def bad_case(fixture):
            attempts["bad_case"] += 1
            attempt = attempts["bad_case"]
            if attempt == 2:
                attempt2_barrier.wait()
            fixture.start(f"bad screen {attempt}")
            raise RuntimeError(f"attempt-{attempt}")

        cases = {"flaky_case": (flaky_case, list), "bad_case": (bad_case, list)}
        buf = io.StringIO()
        with patch.dict(smoke.CASES, cases, clear=True), \
                patch.object(smoke, "Fixture", side_effect=self.make_fixture), \
                redirect_stdout(buf):
            rc = smoke.main(["--jobs", "2", "--retries", "1", "flaky_case", "bad_case"])

        self.assertEqual(rc, 1)
        self.assertEqual(attempts, {"flaky_case": 2, "bad_case": 2})
        self.assertEqual(smoke.ACTIVE_FIXTURES, set())

        flaky_fixtures = self.fixtures_for("flaky_case")
        bad_fixtures = self.fixtures_for("bad_case")
        self.assertEqual([fx.closed for fx in flaky_fixtures], [[True], [False]])
        self.assertTrue((flaky_fixtures[0].root / "kept").exists())
        self.assertFalse(flaky_fixtures[1].root.exists())
        self.assertEqual([fx.closed for fx in bad_fixtures], [[True], [True]])
        self.assertTrue(all((fx.root / "kept").exists() for fx in bad_fixtures))

        lines = buf.getvalue().splitlines()
        self.assert_contiguous_lines(lines, [
            "FAIL flaky_case transient",
            "--- screen ---",
            "flaky screen 1",
            f"Kept failure artifacts: {flaky_fixtures[0].root}",
            "FLAKY flaky_case",
        ])
        self.assert_contiguous_lines(lines, [
            "FAIL bad_case attempt-1",
            "--- screen ---",
            "bad screen 1",
            f"Kept failure artifacts: {bad_fixtures[0].root}",
            "FAIL bad_case attempt-2",
            "--- screen ---",
            "bad screen 2",
            f"Kept failure artifacts: {bad_fixtures[1].root}",
        ])
        self.assertIn("SUMMARY: 1/2 flaky: flaky_case", lines)
        self.assertEqual(lines[-1], "SUMMARY: 1/2 failed: bad_case")

    def test_invalid_jobs_is_rejected(self):
        err = io.StringIO()
        with redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
            smoke.main(["--jobs", "0"])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("--jobs", err.getvalue())

    def test_keyboard_interrupt_aborts_active_fixtures_and_returns_130(self):
        barrier = threading.Barrier(2, timeout=5)
        active_seen = []
        ran = []

        def blocking_case(fixture):
            with self.lock:
                ran.append(fixture.name)
            with smoke.ACTIVE_LOCK:
                active_seen.append(fixture in smoke.ACTIVE_FIXTURES)
            fixture.start("running")
            if barrier.wait() == 0:
                signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)
            if not fixture.aborted_event.wait(timeout=5):
                raise TimeoutError("fixture was not aborted")
            raise RuntimeError("terminated after abort")

        def queued_case(fixture):
            with self.lock:
                ran.append(fixture.name)
            fixture.start("queued")

        cases = {
            "a": (blocking_case, list),
            "b": (blocking_case, list),
            "queued": (queued_case, list),
        }
        buf = io.StringIO()
        previous = signal.signal(signal.SIGINT, signal.default_int_handler)
        try:
            with patch.dict(smoke.CASES, cases, clear=True), \
                    patch.object(smoke, "Fixture", side_effect=self.make_fixture), \
                    redirect_stdout(buf):
                rc = smoke.main(["--jobs", "2", "a", "b", "queued"])
        finally:
            signal.signal(signal.SIGINT, previous)

        self.assertEqual(rc, 130)
        self.assertEqual(sorted(ran), ["a", "b"])
        self.assertEqual(active_seen, [True, True])
        self.assertEqual(len(self.fixtures), 2)
        self.assertTrue(all(fixture.aborted for fixture in self.fixtures))
        self.assertEqual([fixture.closed for fixture in self.fixtures], [[False], [False]])
        self.assertTrue(all(not fixture.root.exists() for fixture in self.fixtures))
        self.assertEqual(smoke.ACTIVE_FIXTURES, set())
        self.assertEqual(buf.getvalue(), "")

    def test_keyboard_interrupt_in_single_worker_discards_artifacts(self):
        seen_active = []

        def interrupted_case(fixture):
            with smoke.ACTIVE_LOCK:
                seen_active.append(fixture in smoke.ACTIVE_FIXTURES)
            fixture.start("single")
            raise KeyboardInterrupt()

        buf = io.StringIO()
        with patch.dict(smoke.CASES, {"only": (interrupted_case, list)}, clear=True), \
                patch.object(smoke, "Fixture", side_effect=self.make_fixture), \
                redirect_stdout(buf):
            rc = smoke.main(["--jobs", "1", "only"])

        self.assertEqual(rc, 130)
        self.assertEqual(seen_active, [True])
        self.assertEqual(len(self.fixtures), 1)
        self.assertEqual(self.fixtures[0].closed, [False])
        self.assertFalse(self.fixtures[0].root.exists())
        self.assertEqual(smoke.ACTIVE_FIXTURES, set())
        self.assertEqual(buf.getvalue(), "")


if __name__ == "__main__":
    unittest.main()
