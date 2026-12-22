"""Hardened disposable Docker container management using docker cp only."""
from __future__ import annotations

import io
import json
from pathlib import Path, PurePosixPath
import re
import secrets
import subprocess
import sys
import tarfile
from typing import Any, Callable, Iterable

from permission_oracle.models import (
    ExecutionResult,
    OracleCase,
    StartupCalibration,
    parse_execution_results,
)

RUNNER_IMAGE = (
    "mcr.microsoft.com/dotnet/sdk@sha256:"
    "1dfdb27e9c2c345cb598925ccf6b13719ecfebea8467bd4745c23a3c108cdf84"
)
BASH32_IMAGE = (
    "bash@sha256:"
    "cf0cad9724a4ef6abc3a94e83bb3b7622770ed3063f4a4827339c0ab62d2b643"
)
CONTAINER_NAME_PREFIX = "tc-permission-oracle-"
LD_MUSL_RE = re.compile(r"^ld-musl-([^/]+)\.so\.1$")
REAPER_INIT_CMD = (
    "perl",
    "-MPOSIX=:sys_wait_h",
    "-e",
    "$SIG{TERM}=sub{exit 0}; while(1){ 1 while waitpid(-1,WNOHANG)>0; select(undef,undef,undef,0.05) }",
)


def build_create_args(
    name: str,
    image: str,
    *,
    cpus: int,
    command: tuple[str, ...],
) -> list[str]:
    """Build hardened docker create arguments with zero mounts and no network."""
    return [
        "docker",
        "create",
        "--name",
        name,
        "--pull",
        "never",
        "--network",
        "none",
        "--user",
        "1000:1000",
        "--memory",
        "3g",
        "--memory-swap",
        "3g",
        "--pids-limit",
        "1024",
        "--cpus",
        str(cpus),
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        image,
        *command,
    ]


def _make_tar_stream(
    entries: Iterable[tuple[str, bytes | None, int, int, int]],
) -> bytes:
    """Create an in-memory tar with explicit (path, content_or_None_for_dir, mode, uid, gid)."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as archive:
        for name, content, mode, uid, gid in entries:
            info = tarfile.TarInfo(name)
            info.mode = mode
            info.uid = uid
            info.gid = gid
            info.uname = ""
            info.gname = ""
            if content is None:
                info.type = tarfile.DIRTYPE
                archive.addfile(info)
            else:
                info.type = tarfile.REGTYPE
                info.size = len(content)
                archive.addfile(info, io.BytesIO(content))
    return buf.getvalue()


def _extract_single_file_from_tar(tar_bytes: bytes, label: str) -> bytes:
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:*") as archive:
        for member in archive.getmembers():
            if member.isfile():
                return archive.extractfile(member).read()
    raise RuntimeError(f"docker cp archive for {label} contained no regular file")


def _musl_arch(lib_tar: bytes) -> str:
    with tarfile.open(fileobj=io.BytesIO(lib_tar), mode="r:*") as archive:
        for name in archive.getnames():
            match = LD_MUSL_RE.match(PurePosixPath(name).name)
            if match:
                return match.group(1)
    raise RuntimeError("could not locate /lib/ld-musl-<arch>.so.1 inside pinned bash:3.2 image")


class DockerOracleSession:
    """Manages one disposable runner container and cleans up only its own containers."""

    def __init__(
        self,
        *,
        workers: int = 4,
        timeout_sec: int = 15,
        driver_path: Path | None = None,
        runner: Callable[..., Any] = subprocess.run,
    ) -> None:
        if workers <= 0:
            raise ValueError(f"workers must be positive, got {workers}")
        if timeout_sec <= 0:
            raise ValueError(f"timeout_sec must be positive, got {timeout_sec}")
        self.workers = workers
        self.timeout_sec = timeout_sec
        self.cpus = max(1, min(workers, 4))
        self._driver_path = driver_path or Path(__file__).with_name("driver.pl")
        self._runner = runner
        self._token = secrets.token_hex(6)
        self._created_containers: list[str] = []
        self.runner_name = f"{CONTAINER_NAME_PREFIX}{self._token}"
        self._started = False

    def __enter__(self) -> DockerOracleSession:
        try:
            self.start()
        except BaseException:
            self.close()
            raise
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _run_docker(
        self,
        args: list[str],
        *,
        input_bytes: bytes | None = None,
        allow_failure: bool = False,
    ) -> subprocess.CompletedProcess[bytes]:
        try:
            proc = self._runner(
                args,
                input=input_bytes,
                capture_output=True,
                check=False,
            )
        except FileNotFoundError as err:
            raise RuntimeError("docker CLI is missing or not on PATH") from err
        if proc.returncode != 0 and not allow_failure:
            stderr = proc.stderr.decode(errors="replace").strip() if proc.stderr else ""
            raise RuntimeError(f"docker command failed ({proc.returncode}): {' '.join(args[:4])}: {stderr}")
        return proc

    def _verify_pinned_images(self) -> None:
        for image in (RUNNER_IMAGE, BASH32_IMAGE):
            proc = self._run_docker(
                ["docker", "image", "inspect", "--format", "{{.Id}}", image],
                allow_failure=True,
            )
            if proc.returncode != 0:
                raise RuntimeError(
                    f"missing local pinned image (never pulling): {image}"
                )

    def _copy_file_from_container(self, container: str, path: str) -> bytes:
        proc = self._run_docker(["docker", "cp", "-L", f"{container}:{path}", "-"])
        return _extract_single_file_from_tar(proc.stdout, path)

    def _extract_bash32_payload(self) -> tuple[str, bytes, bytes, bytes]:
        extractor = f"{CONTAINER_NAME_PREFIX}bash32-{self._token}"
        self._created_containers.append(extractor)
        create_args = build_create_args(extractor, BASH32_IMAGE, cpus=1, command=("true",))
        self._run_docker(create_args)
        try:
            arch = _musl_arch(self._run_docker(["docker", "cp", f"{extractor}:/lib", "-"]).stdout)
            bash_bin, ncurses, ld_musl = (
                self._copy_file_from_container(extractor, path)
                for path in (
                    "/usr/local/bin/bash",
                    "/usr/lib/libncursesw.so.6",
                    f"/lib/ld-musl-{arch}.so.1",
                )
            )
            return arch, bash_bin, ncurses, ld_musl
        finally:
            self._remove_container(extractor)

    def _stage_runner_files(
        self,
        arch: str,
        bash_bin: bytes,
        ncurses: bytes,
        ld_musl: bytes,
    ) -> None:
        if not self._driver_path.is_file():
            raise FileNotFoundError(f"missing Perl container driver: {self._driver_path}")
        driver_bytes = self._driver_path.read_bytes()
        oracle_entries: list[tuple[str, bytes | None, int, int, int]] = [
            ("oracle", None, 0o755, 0, 0),
            ("oracle/driver.pl", driver_bytes, 0o555, 0, 0),
            ("oracle/in", None, 0o755, 0, 0),
            ("oracle/out", None, 0o700, 1000, 1000),
            ("oracle/cases", None, 0o755, 0, 0),
            ("oracle/cases/cal", None, 0o700, 1000, 1000),
        ]
        for idx in range(self.workers):
            oracle_entries.append((f"oracle/cases/w{idx}", None, 0o700, 1000, 1000))
        self._run_docker(
            ["docker", "cp", "-", f"{self.runner_name}:/"],
            input_bytes=_make_tar_stream(oracle_entries),
        )
        bash32_tar = _make_tar_stream([
            ("bash32", None, 0o755, 0, 0),
            ("bash32/bash", bash_bin, 0o755, 0, 0),
            ("bash32/libncursesw.so.6", ncurses, 0o755, 0, 0),
        ])
        self._run_docker(["docker", "cp", "-", f"{self.runner_name}:/opt"], input_bytes=bash32_tar)
        ld_tar = _make_tar_stream([(f"ld-musl-{arch}.so.1", ld_musl, 0o755, 0, 0)])
        self._run_docker(["docker", "cp", "-", f"{self.runner_name}:/lib"], input_bytes=ld_tar)
        path_tar = _make_tar_stream([(f"ld-musl-{arch}.path", b"/opt/bash32\n", 0o644, 0, 0)])
        self._run_docker(["docker", "cp", "-", f"{self.runner_name}:/etc"], input_bytes=path_tar)

    def start(self) -> None:
        self._verify_pinned_images()
        arch, bash_bin, ncurses, ld_musl = self._extract_bash32_payload()
        self._created_containers.append(self.runner_name)
        create_args = build_create_args(
            self.runner_name,
            RUNNER_IMAGE,
            cpus=self.cpus,
            command=REAPER_INIT_CMD,
        )
        self._run_docker(create_args)
        self._stage_runner_files(arch, bash_bin, ncurses, ld_musl)
        self._run_docker(["docker", "start", self.runner_name])
        self._started = True

    def calibrate_pwsh(self) -> StartupCalibration:
        if not self._started:
            raise RuntimeError("container session is not started")
        self._run_docker([
            "docker",
            "exec",
            "--user",
            "1000:1000",
            self.runner_name,
            "perl",
            "/oracle/driver.pl",
            "--mode",
            "calibrate",
            "--case-root",
            "/oracle/cases/cal",
            "--cases-dir",
            "/oracle/cases",
            "--out",
            "/oracle/out/calibration.json",
            "--timeout",
            str(self.timeout_sec),
        ])
        raw_bytes = self._copy_file_from_container(self.runner_name, "/oracle/out/calibration.json")
        parsed = json.loads(raw_bytes.decode("utf-8"))
        paths = parsed.get("measured_paths")
        if not isinstance(paths, list) or not all(isinstance(p, str) for p in paths):
            raise RuntimeError("invalid calibration measured_paths")
        return StartupCalibration(measured_paths=tuple(paths))

    def execute_batch(self, cases: list[OracleCase], *, batch_id: str) -> dict[str, ExecutionResult]:
        if not self._started:
            raise RuntimeError("container session is not started")
        if not cases:
            raise ValueError("cannot execute empty batch")
        payload = "".join(
            json.dumps(case.to_driver_record(), ensure_ascii=False, sort_keys=True) + "\n"
            for case in cases
        ).encode("utf-8")
        in_tar = _make_tar_stream([(f"{batch_id}.jsonl", payload, 0o444, 0, 0)])
        self._run_docker(["docker", "cp", "-", f"{self.runner_name}:/oracle/in"], input_bytes=in_tar)
        self._run_docker([
            "docker",
            "exec",
            "--user",
            "1000:1000",
            self.runner_name,
            "perl",
            "/oracle/driver.pl",
            "--mode",
            "run",
            "--in",
            f"/oracle/in/{batch_id}.jsonl",
            "--out",
            f"/oracle/out/{batch_id}.jsonl",
            "--cases-dir",
            "/oracle/cases",
            "--workers",
            str(self.workers),
            "--timeout",
            str(self.timeout_sec),
        ])
        out_bytes = self._copy_file_from_container(self.runner_name, f"/oracle/out/{batch_id}.jsonl")
        results = parse_execution_results(out_bytes.decode("utf-8"), source=f"{batch_id}.jsonl")
        missing = [case.id for case in cases if case.id not in results]
        if missing:
            raise RuntimeError(f"container driver omitted {len(missing)} case(s): {missing[:5]}")
        return results

    def _remove_container(self, name: str) -> None:
        proc = self._run_docker(["docker", "rm", "-f", name], allow_failure=True)
        if proc.returncode != 0 and b"No such container" not in proc.stderr:
            detail = proc.stderr.decode(errors="replace").strip()
            raise RuntimeError(f"failed to remove container {name}: {detail}")
        self._created_containers.remove(name)

    def close(self) -> None:
        self._started = False
        for name in list(reversed(self._created_containers)):
            try:
                self._remove_container(name)
            except (OSError, RuntimeError) as err:
                print(f"error: {err}", file=sys.stderr, flush=True)
