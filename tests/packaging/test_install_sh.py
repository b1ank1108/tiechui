import fcntl
import os
from pathlib import Path
import pty
import select
import stat
import subprocess
import tempfile
import termios
import unittest


INSTALLER = Path(__file__).resolve().parents[2] / "scripts/install.sh"


def _make_executable(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


@unittest.skipIf(os.name == "nt", "POSIX shell installer tests are Unix-only")
class InstallScriptControllingTty(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def test_shell_syntax_is_valid(self):
        result = subprocess.run(
            ["sh", "-n", str(INSTALLER)],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def _run_sourced(self, body: str, env_overrides=None, stdout=subprocess.PIPE):
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.root / "home"),
            "TIECHUI_INSTALL_SOURCE_ONLY": "1",
        }
        (self.root / "home").mkdir(exist_ok=True)
        if env_overrides:
            env.update(env_overrides)
        script = f'. "{INSTALLER}"\n{body}\n'
        return subprocess.run(
            ["sh", "-eu", "-c", script],
            stdin=subprocess.DEVNULL,
            stdout=stdout,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
            timeout=10,
        )

    def _drain_fd(self, fd: int) -> bytes:
        data = bytearray()
        while select.select([fd], [], [], 0.05)[0]:
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            data.extend(chunk)
        return bytes(data)

    def test_macos_piped_launch_uses_ps_controlling_tty_instead_of_dev_tty(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, slave)
        self.addCleanup(os.close, master)
        slave_path = os.ttyname(slave)
        tty_name = slave_path.removeprefix("/dev/")

        stub_bin = self.root / "stub-bin"
        stub_bin.mkdir()
        ps_log = self.root / "ps.args"
        _make_executable(
            stub_bin / "ps",
            f'#!/bin/sh\nprintf "%s\\n" "$*" > "{ps_log}"\nprintf " {tty_name} \\n"\n',
        )

        install_dir = self.root / "install-bin"
        install_dir.mkdir()
        launch_log = self.root / "chui.stdin"
        _make_executable(
            install_dir / "chui",
            f'#!/bin/sh\ntty > "{launch_log}"\nexit 1\n',
        )

        os.write(master, b"y\n")
        env = {
            "PATH": f"{stub_bin}:{os.environ['PATH']}",
            "TIECHUI_INSTALL_DIR": str(install_dir),
            "TIECHUI_NON_INTERACTIVE": "false",
        }
        result = self._run_sourced(
            'os=apple-darwin\nprintf "tty=%s\\n" "$(controlling_tty)"\nmaybe_launch\n',
            env_overrides=env,
            stdout=slave,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        ps_args = ps_log.read_text(encoding="utf-8").strip()
        self.assertRegex(ps_args, r"^-p [0-9]+ -o tty=$")
        self.assertEqual(launch_log.read_text(encoding="utf-8").strip(), slave_path)

        tty_output = self._drain_fd(master)
        self.assertIn(f"tty={slave_path}".encode(), tty_output)
        self.assertIn(b"Start chui now?", tty_output)

    def _setup_macos_tty_stubs(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, slave)
        self.addCleanup(os.close, master)
        tty_name = os.ttyname(slave).removeprefix("/dev/")

        stub_bin = self.root / "stub-bin"
        stub_bin.mkdir()
        _make_executable(stub_bin / "ps", f'#!/bin/sh\nprintf "{tty_name}\\n"\n')
        install_dir = self.root / "install-bin"
        install_dir.mkdir()
        launch_marker = self.root / "launched"
        _make_executable(install_dir / "chui", f'#!/bin/sh\ntouch "{launch_marker}"\n')
        return master, slave, tty_name, stub_bin, install_dir, launch_marker

    def test_non_tty_stdout_skips_prompt_and_launch_without_blocking(self):
        master, _slave, tty_name, stub_bin, install_dir, launch_marker = (
            self._setup_macos_tty_stubs()
        )
        env = {
            "PATH": f"{stub_bin}:{os.environ['PATH']}",
            "TIECHUI_INSTALL_DIR": str(install_dir),
            "TIECHUI_NON_INTERACTIVE": "false",
        }
        result = self._run_sourced(
            'os=apple-darwin\nprintf "tty=%s\\n" "$(controlling_tty)"\nmaybe_launch\n',
            env_overrides=env,
            stdout=subprocess.PIPE,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"tty=/dev/{tty_name}", result.stdout)
        self.assertFalse(launch_marker.exists())
        self.assertEqual(self._drain_fd(master), b"")

    def test_macos_detached_tty_skips_prompt_and_launch(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, slave)
        self.addCleanup(os.close, master)
        stub_bin = self.root / "stub-bin"
        stub_bin.mkdir()
        install_dir = self.root / "install-bin"
        install_dir.mkdir()
        launch_marker = self.root / "launched"
        _make_executable(install_dir / "chui", f'#!/bin/sh\ntouch "{launch_marker}"\n')

        for ps_value in ("??", "?", ""):
            with self.subTest(ps_value=ps_value):
                _make_executable(
                    stub_bin / "ps",
                    f'#!/bin/sh\nprintf "{ps_value}\\n"\n',
                )
                env = {
                    "PATH": f"{stub_bin}:{os.environ['PATH']}",
                    "TIECHUI_INSTALL_DIR": str(install_dir),
                    "TIECHUI_NON_INTERACTIVE": "false",
                }
                result = self._run_sourced(
                    'os=apple-darwin\nif controlling_tty >/dev/null; then exit 99; fi\nmaybe_launch\n',
                    env_overrides=env,
                    stdout=slave,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertFalse(launch_marker.exists())

    def test_non_interactive_and_decline_do_not_launch(self):
        master, slave, _tty_name, stub_bin, install_dir, launch_marker = (
            self._setup_macos_tty_stubs()
        )
        for flag in ("1", "true", "YES"):
            with self.subTest(non_interactive=flag):
                env = {
                    "PATH": f"{stub_bin}:{os.environ['PATH']}",
                    "TIECHUI_INSTALL_DIR": str(install_dir),
                    "TIECHUI_NON_INTERACTIVE": flag,
                }
                result = self._run_sourced(
                    "os=apple-darwin\nmaybe_launch\n",
                    env_overrides=env,
                    stdout=slave,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertFalse(launch_marker.exists())
                self.assertEqual(self._drain_fd(master), b"")

        os.write(master, b"n\n")
        env = {
            "PATH": f"{stub_bin}:{os.environ['PATH']}",
            "TIECHUI_INSTALL_DIR": str(install_dir),
            "TIECHUI_NON_INTERACTIVE": "false",
        }
        result = self._run_sourced(
            "os=apple-darwin\nmaybe_launch\n",
            env_overrides=env,
            stdout=slave,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(launch_marker.exists())
        self.assertIn(b"Start chui now?", self._drain_fd(master))

    def test_linux_branch_falls_back_to_dev_tty_when_ctty_exists(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, slave)
        self.addCleanup(os.close, master)

        def attach_ctty():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.root),
            "TIECHUI_INSTALL_SOURCE_ONLY": "1",
        }
        script = f'. "{INSTALLER}"\nos=unknown-linux-gnu\ncontrolling_tty\n'
        proc = subprocess.run(
            ["sh", "-eu", "-c", script],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            preexec_fn=attach_ctty,
            pass_fds=(slave,),
            text=True,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "/dev/tty")


if __name__ == "__main__":
    unittest.main()
