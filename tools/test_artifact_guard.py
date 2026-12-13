#!/usr/bin/env python3
"""Run Cargo tests with a best-effort monitored artifact cap.

The cap is 10 GB (decimal, 10,000,000,000 bytes). Managed runs clean the
isolated target before and after execution and sample its logical file size
while tests run. Polling and process-tree termination can overshoot the limit;
a strict peak disk bound requires a quota-limited filesystem.
"""
from __future__ import annotations

import argparse
import contextlib
import ctypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
MAX_BYTES = 10_000_000_000
ARTIFACT_CAP_EXIT_CODE = 4
DEFAULT_MONITOR_INTERVAL_SECONDS = 0.25
PROCESS_TREE_POLL_INTERVAL_SECONDS = 0.05
PROCESS_TREE_DRAIN_TIMEOUT_SECONDS = 10.0
PROCESS_TERMINATION_GRACE_SECONDS = 2.0
MAX_PROCESS_ID_DIAGNOSTIC_CAPACITY = 4_096
MAX_PROCESS_ID_DIAGNOSTIC_ATTEMPTS = 4
MAX_PROCESS_METADATA_DIAGNOSTIC_COUNT = 8
MAX_PROCESS_METADATA_IMAGE_PATH_CHARS = 512
MAX_PROCESS_METADATA_LOG_CHARS = 2_048
_WINDOWS_PROCESS_BOOTSTRAP = (
    "import os,subprocess,sys,time\n"
    "gate=sys.argv[1]\n"
    "while not os.path.exists(gate): time.sleep(0.01)\n"
    "raise SystemExit(subprocess.call(sys.argv[2:]))\n"
)


def gated_windows_command(command: list[str]) -> tuple[list[str], Path]:
    """Hold a Windows command until its bootstrap process joins the job."""
    descriptor, gate_name = tempfile.mkstemp(prefix="vellumbench-test-start-")
    os.close(descriptor)
    gate = Path(gate_name)
    gate.unlink()
    return [sys.executable, "-c", _WINDOWS_PROCESS_BOOTSTRAP, str(gate), *command], gate


def cargo_target_base(root: Path = ROOT) -> Path:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        check=False,
        capture_output=True,
    )
    if result.returncode != 0:
        error = result.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"cargo metadata exited {result.returncode}: {error}")
    metadata = json.loads(result.stdout.decode("utf-8-sig"))
    target = metadata.get("target_directory")
    if not target:
        raise RuntimeError("cargo metadata did not return target_directory")
    return Path(target).expanduser().resolve()


def test_target_dir(root: Path = ROOT, target_base: Path | None = None) -> Path:
    """Return a per-checkout target directory, isolated from other projects."""
    normalized_root = os.path.normcase(str(root.resolve()))
    key = hashlib.sha256(normalized_root.encode("utf-8")).hexdigest()[:12]
    base = target_base.resolve() if target_base else cargo_target_base(root)
    return base / f"vellumbench-tests-{key}"


def directory_size(path: Path) -> int:
    path = Path(path)
    if not path.exists():
        return 0
    if path.is_symlink() or not path.is_dir():
        raise RuntimeError(f"refusing to size non-directory or symlink: {path}")

    root = path.resolve()
    pending = [root]
    total = 0
    while pending:
        current = pending.pop()
        try:
            entries = os.scandir(current)
        except FileNotFoundError:
            if current != root and root in current.parents:
                # Cargo may remove a temporary directory during a monitor scan.
                continue
            raise
        with entries:
            for entry in entries:
                try:
                    if entry.is_symlink():
                        continue
                    if entry.is_dir(follow_symlinks=False):
                        pending.append(Path(entry.path))
                    else:
                        # DirEntry may cache enumeration-time sizes while Cargo writes.
                        total += os.stat(entry.path, follow_symlinks=False).st_size
                except FileNotFoundError:
                    # Cargo may atomically replace/remove entries while scanning.
                    continue
    return total


def _remove_path(path: Path) -> None:
    if path.is_symlink() or path.is_file():
        path.unlink()
    elif path.exists():
        shutil.rmtree(path)


def cleanup_test_target(
    target: Path, *, force: bool = False, limit_bytes: int = MAX_BYTES
) -> dict[str, int | bool]:
    """Prune incremental caches, then clear only this isolated target if needed."""
    target = Path(target)
    if target.is_symlink():
        raise RuntimeError(f"refusing to clean symlink target: {target}")
    target = target.resolve()
    if target.exists() and not target.is_dir():
        raise RuntimeError(f"refusing to clean non-directory target: {target}")

    before = directory_size(target)
    if not force and before <= limit_bytes:
        return {"before": before, "after": before, "incremental": 0, "full": False}
    if not target.exists():
        return {"before": 0, "after": 0, "incremental": 0, "full": False}

    incremental_dirs: list[Path] = []
    for current, directories, _ in os.walk(target, topdown=True, followlinks=False):
        current_path = Path(current)
        directories[:] = [name for name in directories
                          if not (current_path / name).is_symlink()]
        if current_path.name.casefold() == "incremental":
            incremental_dirs.append(current_path)
            directories.clear()
    for directory in sorted(incremental_dirs, key=lambda item: len(item.parts), reverse=True):
        _remove_path(directory)

    after_incremental = directory_size(target)
    full = force or after_incremental > limit_bytes
    if full:
        for child in target.iterdir():
            _remove_path(child)

    after = directory_size(target)
    if after > limit_bytes:
        raise RuntimeError(
            f"test target remains over limit after cleanup: {after} > {limit_bytes} bytes"
        )
    return {
        "before": before,
        "after": after,
        "incremental": before - after_incremental,
        "full": full,
    }


def cleanup_kiln_temp(
    temp_root: Path | None = None,
    *,
    max_age_seconds: int = 24 * 60 * 60,
    now: float | None = None,
) -> tuple[list[Path], list[str]]:
    """Preserve the legacy cleanup of stale, top-level kiln-* temp folders."""
    root = Path(temp_root or tempfile.gettempdir())
    if not root.exists() or root.is_symlink() or not root.is_dir():
        return [], []

    cutoff = (time.time() if now is None else now) - max_age_seconds
    removed: list[Path] = []
    errors: list[str] = []
    for child in root.iterdir():
        if not child.name.startswith("kiln-") or child.is_symlink() or not child.is_dir():
            continue
        try:
            if child.lstat().st_mtime < cutoff:
                shutil.rmtree(child)
                removed.append(child)
        except OSError as error:
            errors.append(f"{child}: {error}")
    return removed, errors


def _report_kiln_cleanup(temp_root: Path | None = None) -> None:
    removed, errors = cleanup_kiln_temp(temp_root)
    if removed:
        print(f"removed {len(removed)} stale kiln-* temp directories (>24 hours)")
    for error in errors:
        print(f"warning: could not remove stale kiln temp directory: {error}", file=sys.stderr)


@contextlib.contextmanager
def target_lock(target: Path, *, blocking: bool):
    """Serialize managed test/cleanup operations across processes and platforms."""
    target.parent.mkdir(parents=True, exist_ok=True)
    lock_path = target.parent / f".{target.name}.lock"
    with lock_path.open("a+b") as handle:
        locked = False
        try:
            if os.name == "nt":
                import msvcrt

                handle.seek(0, os.SEEK_END)
                if handle.tell() == 0:
                    handle.write(b"\0")
                    handle.flush()
                handle.seek(0)
                while True:
                    try:
                        msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                        break
                    except OSError:
                        if not blocking:
                            raise
                        time.sleep(0.25)
            else:
                import fcntl

                flags = fcntl.LOCK_EX | (0 if blocking else fcntl.LOCK_NB)
                fcntl.flock(handle.fileno(), flags)
            locked = True
            yield
        except OSError as error:
            if not blocking:
                raise RuntimeError("test artifacts are in use by a managed test run") from error
            raise
        finally:
            if locked:
                if os.name == "nt":
                    import msvcrt

                    handle.seek(0)
                    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl

                    fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


def format_gb(size: int) -> str:
    return f"{size / 1_000_000_000:.2f} GB"


def write_stderr_best_effort(message: str) -> None:
    """Report diagnostics without letting a closed pipe interrupt cleanup."""
    try:
        print(message, file=sys.stderr)
    except Exception:
        pass


def _report_cleanup(
    result: dict[str, int | bool], label: str, limit_bytes: int = MAX_BYTES
) -> None:
    before = int(result["before"])
    after = int(result["after"])
    if before == after and not result["full"]:
        print(f"{label}: {format_gb(after)} / {format_gb(limit_bytes)}")
        return
    print(
        f"{label}: {format_gb(before)} -> {format_gb(after)}; "
        f"reclaimed {format_gb(before - after)}"
        + (" (isolated test target reset)" if result["full"] else " (incremental cache pruned)")
    )


class WindowsProcessJob:
    """Track a Windows process tree and kill it if the job handle closes."""

    def __init__(self) -> None:
        if os.name != "nt":
            raise RuntimeError("Windows process jobs are only available on Windows")
        from ctypes import wintypes

        class BasicLimitInformation(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_longlong),
                ("PerJobUserTimeLimit", ctypes.c_longlong),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class IoCounters(ctypes.Structure):
            _fields_ = [(name, ctypes.c_ulonglong) for name in (
                "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
                "ReadTransferCount", "WriteTransferCount", "OtherTransferCount",
            )]

        class ExtendedLimitInformation(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", BasicLimitInformation),
                ("IoInfo", IoCounters),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        class BasicAccountingInformation(ctypes.Structure):
            _fields_ = [
                ("TotalUserTime", ctypes.c_longlong),
                ("TotalKernelTime", ctypes.c_longlong),
                ("ThisPeriodTotalUserTime", ctypes.c_longlong),
                ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
                ("TotalPageFaults", wintypes.DWORD),
                ("TotalProcesses", wintypes.DWORD),
                ("ActiveProcesses", wintypes.DWORD),
                ("TotalTerminatedProcesses", wintypes.DWORD),
            ]

        self._ctypes = ctypes
        self._accounting_type = BasicAccountingInformation
        self._kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        self._kernel.CreateJobObjectW.argtypes = [wintypes.LPVOID, wintypes.LPCWSTR]
        self._kernel.CreateJobObjectW.restype = wintypes.HANDLE
        self._kernel.SetInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD
        ]
        self._kernel.SetInformationJobObject.restype = wintypes.BOOL
        self._kernel.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        self._kernel.AssignProcessToJobObject.restype = wintypes.BOOL
        self._kernel.QueryInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD),
        ]
        self._kernel.QueryInformationJobObject.restype = wintypes.BOOL
        self._kernel.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
        self._kernel.TerminateJobObject.restype = wintypes.BOOL
        self._kernel.CloseHandle.argtypes = [wintypes.HANDLE]
        self._kernel.CloseHandle.restype = wintypes.BOOL
        self._kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        self._kernel.OpenProcess.restype = wintypes.HANDLE
        self._kernel.IsProcessInJob.argtypes = [
            wintypes.HANDLE, wintypes.HANDLE, ctypes.POINTER(wintypes.BOOL)
        ]
        self._kernel.IsProcessInJob.restype = wintypes.BOOL
        self._kernel.QueryFullProcessImageNameW.argtypes = [
            wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)
        ]
        self._kernel.QueryFullProcessImageNameW.restype = wintypes.BOOL
        self.last_termination_process_ids: tuple[int, ...] | None = None
        self.last_termination_process_details: tuple[str, ...] | None = None
        self.last_termination_active_process_count: int | None = None
        self._handle = self._kernel.CreateJobObjectW(None, None)
        if not self._handle:
            raise self._last_error("CreateJobObjectW")
        information = ExtendedLimitInformation()
        information.BasicLimitInformation.LimitFlags = 0x00002000  # KILL_ON_JOB_CLOSE
        if not self._kernel.SetInformationJobObject(
            self._handle, 9, ctypes.byref(information), ctypes.sizeof(information)
        ):
            error = self._last_error("SetInformationJobObject")
            self.close()
            raise error

    def _last_error(self, operation: str) -> OSError:
        code = self._ctypes.get_last_error()
        return OSError(code, f"{operation} failed with Windows error {code}")

    def assign_process(self, process: subprocess.Popen) -> None:
        if not self._kernel.AssignProcessToJobObject(self._handle, process._handle):
            raise self._last_error("AssignProcessToJobObject")

    def active_process_count(self) -> int:
        if not self._handle:
            return 0
        information = self._accounting_type()
        if not self._kernel.QueryInformationJobObject(
            self._handle, 1, ctypes.byref(information), ctypes.sizeof(information), None
        ):
            raise self._last_error("QueryInformationJobObject")
        return information.ActiveProcesses

    def process_ids(self) -> tuple[int, ...]:
        """Return a bounded best-effort snapshot of this job's process IDs."""
        if not self._handle:
            return ()
        from ctypes import wintypes

        capacity = max(1, self.active_process_count())
        if capacity > MAX_PROCESS_ID_DIAGNOSTIC_CAPACITY:
            raise RuntimeError("Windows process-job PID diagnostics exceed the configured limit")

        for _attempt in range(MAX_PROCESS_ID_DIAGNOSTIC_ATTEMPTS):
            class BasicProcessIdList(ctypes.Structure):
                _fields_ = [
                    ("NumberOfAssignedProcesses", wintypes.DWORD),
                    ("NumberOfProcessIdsInList", wintypes.DWORD),
                    ("ProcessIdList", ctypes.c_size_t * capacity),
                ]

            information = BasicProcessIdList()
            returned_length = wintypes.DWORD()
            if self._kernel.QueryInformationJobObject(
                self._handle, 3, ctypes.byref(information), ctypes.sizeof(information),
                ctypes.byref(returned_length),
            ):
                count = min(information.NumberOfProcessIdsInList, capacity)
                return tuple(int(information.ProcessIdList[index]) for index in range(count))

            error_code = self._ctypes.get_last_error()
            if error_code not in (122, 234):  # ERROR_INSUFFICIENT_BUFFER / ERROR_MORE_DATA
                raise self._last_error("QueryInformationJobObject(process IDs)")
            required_count = max(0, returned_length.value - 2 * ctypes.sizeof(wintypes.DWORD))
            required_count //= ctypes.sizeof(ctypes.c_size_t)
            next_capacity = max(capacity * 2, required_count, 1)
            if next_capacity > MAX_PROCESS_ID_DIAGNOSTIC_CAPACITY:
                raise RuntimeError("Windows process-job PID diagnostics exceed the configured limit")
            capacity = next_capacity

        raise RuntimeError("Windows process-job PID diagnostics exceeded the retry limit")

    def _process_image_path(self, process_id: int) -> str | None:
        """Return a bounded image path only if the PID is still in this job."""
        from ctypes import wintypes

        process_handle = self._kernel.OpenProcess(0x1000, False, process_id)
        if not process_handle:
            return None
        try:
            in_job = wintypes.BOOL()
            if not self._kernel.IsProcessInJob(
                process_handle, self._handle, ctypes.byref(in_job)
            ) or not in_job.value:
                return None
            image = ctypes.create_unicode_buffer(MAX_PROCESS_METADATA_IMAGE_PATH_CHARS + 1)
            image_length = wintypes.DWORD(len(image))
            if not self._kernel.QueryFullProcessImageNameW(
                process_handle, 0, image, ctypes.byref(image_length)
            ):
                return None
            return image.value[:MAX_PROCESS_METADATA_IMAGE_PATH_CHARS]
        finally:
            self._kernel.CloseHandle(process_handle)

    def process_diagnostics(self, process_ids: tuple[int, ...]) -> tuple[str, ...]:
        """Return bounded best-effort image paths for job members."""
        selected = tuple(process_ids[:MAX_PROCESS_METADATA_DIAGNOSTIC_COUNT])
        omitted = max(0, len(process_ids) - len(selected))
        details = []
        for pid in selected:
            try:
                image = self._process_image_path(pid)
            except Exception:
                image = None
            image_text = repr(image) if image else "unavailable"
            details.append(f"pid={pid} image={image_text}")
        if omitted:
            details.append(f"{omitted} process records omitted")
        return tuple(details)

    def close(self) -> None:
        if self._handle:
            if not self._kernel.CloseHandle(self._handle):
                raise self._last_error("CloseHandle(job)")
            self._handle = None

    def wait_until_empty(self, *, timeout_seconds: float) -> None:
        """Wait until every process in this job has fully exited."""
        deadline = time.monotonic() + max(0.0, timeout_seconds)
        while self.active_process_count() > 0:
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                raise RuntimeError(
                    "Windows process job still has active processes after termination"
                )
            time.sleep(min(PROCESS_TREE_POLL_INTERVAL_SECONDS, remaining))

    def terminate(self, *, grace_seconds: float = PROCESS_TERMINATION_GRACE_SECONDS) -> None:
        if not self._handle:
            return
        self.last_termination_process_ids = None
        self.last_termination_process_details = None
        self.last_termination_active_process_count = None
        if not self._kernel.TerminateJobObject(self._handle, 1):
            error = self._last_error("TerminateJobObject")
            try:
                self.close()
            except OSError as close_error:
                error = RuntimeError(f"{error}; failed to close job: {close_error}")
            raise RuntimeError(f"failed to terminate Windows process job: {error}") from error

        # Request termination before optional diagnostics: no query or log write
        # may delay the call that stops the descendants.
        try:
            process_ids = self.process_ids()
            self.last_termination_process_ids = process_ids
            self.last_termination_process_details = self.process_diagnostics(process_ids)
        except Exception:
            # Diagnostics never weaken or prevent process-tree termination.
            pass

        try:
            self.wait_until_empty(timeout_seconds=grace_seconds)
            self.last_termination_active_process_count = self.active_process_count()
        except (OSError, RuntimeError) as error:
            try:
                self.close()
            except OSError as close_error:
                error = RuntimeError(f"{error}; failed to close job: {close_error}")
            raise RuntimeError(
                f"failed to confirm Windows process job termination: {error}"
            ) from error
        try:
            self.close()
        except OSError as error:
            raise RuntimeError(f"failed to close terminated Windows process job: {error}") from error


def format_process_id_preview(process_ids: tuple[int, ...] | None) -> str:
    if process_ids is None:
        return "unavailable"
    preview = process_ids[:MAX_PROCESS_METADATA_DIAGNOSTIC_COUNT]
    omitted = max(0, len(process_ids) - len(preview))
    suffix = f" (+{omitted} omitted)" if omitted else ""
    return f"{preview}{suffix}"


def format_process_detail_preview(details: tuple[str, ...] | None) -> str:
    if details is None:
        return "unavailable"
    text = "; ".join(details)
    if len(text) > MAX_PROCESS_METADATA_LOG_CHARS:
        return text[:MAX_PROCESS_METADATA_LOG_CHARS] + "…"
    return text or "unavailable"


def process_tree_is_running(process: subprocess.Popen) -> bool:
    """Check the Windows job or POSIX process group for active members.

    POSIX descendants that detach with setsid/setpgid are outside this boundary.
    """
    if os.name == "nt":
        job = getattr(process, "_dsh_process_job", None)
        return job.active_process_count() > 0 if job else process.poll() is None
    try:
        os.killpg(process.pid, 0)
    except ProcessLookupError:
        return False
    return True


def terminate_process_tree(
    process: subprocess.Popen,
    *,
    grace_seconds: float = PROCESS_TERMINATION_GRACE_SECONDS,
) -> None:
    """Stop the Windows job or POSIX process group for a managed test.

    POSIX descendants that detach with setsid/setpgid cannot be stopped here.
    """
    if os.name == "nt":
        job = getattr(process, "_dsh_process_job", None)
        if job:
            try:
                job.terminate(grace_seconds=grace_seconds)
            except RuntimeError as error:
                if process.poll() is None:
                    try:
                        process.kill()
                    except OSError:
                        pass
                try:
                    process.wait(timeout=grace_seconds)
                except subprocess.TimeoutExpired:
                    pass
                raise RuntimeError(f"failed to terminate test process job: {error}") from error
            try:
                process.wait(timeout=grace_seconds)
            except subprocess.TimeoutExpired as error:
                if process.poll() is None:
                    process.kill()
                try:
                    process.wait(timeout=grace_seconds)
                except subprocess.TimeoutExpired:
                    raise RuntimeError("test process did not exit after job termination") from error
                raise RuntimeError("test process exceeded the job termination grace period") from error
            return
        try:
            result = subprocess.run(
                ["taskkill", "/PID", str(process.pid), "/T", "/F"],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=grace_seconds + 5.0,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            if process.poll() is None:
                try:
                    process.kill()
                except OSError:
                    pass
            try:
                process.wait(timeout=grace_seconds)
            except subprocess.TimeoutExpired:
                pass
            raise RuntimeError(f"failed to terminate test process tree: {error}") from error
        if result.returncode != 0:
            if process.poll() is None:
                try:
                    process.kill()
                except OSError:
                    pass
            try:
                process.wait(timeout=grace_seconds)
            except subprocess.TimeoutExpired:
                pass
            raise RuntimeError(
                f"taskkill failed to terminate test process tree (exit {result.returncode})"
            )
        try:
            process.wait(timeout=grace_seconds)
        except subprocess.TimeoutExpired as error:
            if process.poll() is None:
                process.kill()
            try:
                process.wait(timeout=grace_seconds)
            except subprocess.TimeoutExpired:
                raise RuntimeError("test process did not exit after taskkill") from error
            raise RuntimeError("test process exceeded the taskkill grace period") from error
        return

    errors: list[OSError] = []
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    except OSError as error:
        errors.append(error)
    try:
        process.wait(timeout=grace_seconds)
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except OSError as error:
        errors.append(error)
    if process.poll() is None:
        try:
            process.kill()
        except OSError as error:
            errors.append(error)
    try:
        process.wait(timeout=grace_seconds)
    except subprocess.TimeoutExpired as error:
        errors.append(RuntimeError(f"test process did not exit after termination: {error}"))
    try:
        if process_tree_is_running(process):
            errors.append(RuntimeError("test process group remains active after termination"))
    except OSError as error:
        errors.append(error)
    if errors:
        details = "; ".join(str(error) for error in errors)
        raise RuntimeError(f"failed to terminate test process tree: {details}")


@contextlib.contextmanager
def ignore_sigint_during_cleanup():
    """Prevent repeated Ctrl+C from interrupting process-tree termination."""
    previous_handler = signal.getsignal(signal.SIGINT)
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    try:
        yield
    finally:
        signal.signal(signal.SIGINT, previous_handler)


def run_guarded(
    command: list[str],
    target: Path,
    *,
    root: Path = ROOT,
    limit_bytes: int = MAX_BYTES,
    process_factory=subprocess.Popen,
    size_checker=directory_size,
    monitor_interval_seconds: float = DEFAULT_MONITOR_INTERVAL_SECONDS,
    process_tree_drain_timeout_seconds: float = PROCESS_TREE_DRAIN_TIMEOUT_SECONDS,
    sleeper=time.sleep,
    process_tree_checker=process_tree_is_running,
    process_terminator=terminate_process_tree,
    kiln_temp_root: Path | None = None,
) -> int:
    if not command:
        print("error: provide a command after `run --`", file=sys.stderr)
        return 2

    with target_lock(target, blocking=True):
        try:
            before = cleanup_test_target(target, limit_bytes=limit_bytes)
            _report_cleanup(before, "pre-test artifacts", limit_bytes)
        except (OSError, RuntimeError) as error:
            print(f"error: cannot enforce test artifact cap before tests: {error}", file=sys.stderr)
            return 3

        environment = os.environ.copy()
        environment["CARGO_TARGET_DIR"] = str(target)
        deferred_stderr: list[str] = []

        def defer_stderr(message: str) -> None:
            deferred_stderr.append(message)

        def flush_deferred_stderr() -> None:
            for message in deferred_stderr:
                write_stderr_best_effort(message)

        print(f"test artifact target: {target}")
        native_process_factory = process_factory is subprocess.Popen
        process_kwargs = {"cwd": root, "env": environment}
        process_job = None
        process_gate = None
        process_command = command
        if os.name == "nt":
            process_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
            if native_process_factory:
                try:
                    process_job = WindowsProcessJob()
                    process_command, process_gate = gated_windows_command(command)
                except OSError as error:
                    if process_job:
                        process_job.close()
                    defer_stderr(f"error: cannot prepare test process job: {error}")
                    flush_deferred_stderr()
                    return 3
        else:
            process_kwargs["start_new_session"] = True

        process = None
        safe_to_cleanup = True
        pending_interrupt = False
        spawn_attempted = False
        process_start_failed = False

        def defer_keyboard_interrupt(_signum, _frame):
            nonlocal pending_interrupt
            pending_interrupt = True

        def stop_process_tree(process_to_stop):
            with ignore_sigint_during_cleanup():
                process_terminator(process_to_stop)
            job = getattr(process_to_stop, "_dsh_process_job", None)
            if job and getattr(job, "last_termination_active_process_count", None) is not None:
                defer_stderr(
                    "test process job termination confirmed: "
                    f"active processes after termination={job.last_termination_active_process_count}; "
                    f"member PIDs sampled after termination={format_process_id_preview(job.last_termination_process_ids)}; "
                    f"member images={format_process_detail_preview(job.last_termination_process_details)}"
                )

        previous_interrupt_handler = signal.getsignal(signal.SIGINT)
        try:
            signal.signal(signal.SIGINT, defer_keyboard_interrupt)
            try:
                if pending_interrupt:
                    raise KeyboardInterrupt
                spawn_attempted = True
                try:
                    process = process_factory(process_command, **process_kwargs)
                except OSError as error:
                    process_start_failed = True
                    if process_job:
                        process_job.close()
                    defer_stderr(f"error: failed to start test command: {error}")
                    test_exit = 127
                else:
                    if process_job:
                        try:
                            process_job.assign_process(process)
                            process._dsh_process_job = process_job
                            if pending_interrupt:
                                raise KeyboardInterrupt
                            process_gate.write_text("start", encoding="utf-8")
                        except Exception as error:
                            if isinstance(error, KeyboardInterrupt):
                                raise
                            try:
                                process_job.close()
                            except OSError as close_error:
                                defer_stderr(f"error: failed to close test process job: {close_error}")
                            if process.poll() is None:
                                process.kill()
                            process.wait()
                            defer_stderr(f"error: cannot manage test process tree: {error}")
                            test_exit = 3
                            safe_to_cleanup = False
                            process = None
            finally:
                signal.signal(signal.SIGINT, previous_interrupt_handler)
            if pending_interrupt:
                raise KeyboardInterrupt
        except KeyboardInterrupt:
            stop_error = None
            try:
                if process is not None:
                    stop_process_tree(process)
                else:
                    if process_job:
                        process_job.close()
                    if spawn_attempted and not process_start_failed:
                        safe_to_cleanup = False
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                safe_to_cleanup = False
                stop_error = error
            defer_stderr("error: interrupted while starting test process; stopping it")
            if stop_error is not None:
                defer_stderr(f"error: failed to stop interrupted test process: {stop_error}")
            test_exit = 130
            process = None

        if process is not None:
            tree_exit_deadline = None
            try:
                while True:
                    try:
                        return_code = process.poll()
                        observed_size = size_checker(target)
                        tree_running = (
                            process_tree_checker(process) if return_code is not None else True
                        )
                    except (OSError, RuntimeError) as error:
                        stop_error = None
                        try:
                            stop_process_tree(process)
                        except (OSError, RuntimeError) as caught_stop_error:
                            safe_to_cleanup = False
                            stop_error = caught_stop_error
                        defer_stderr(
                            f"error: cannot monitor test artifacts/process tree: {error}"
                        )
                        if stop_error is not None:
                            defer_stderr(
                                f"error: failed to stop test process tree: {stop_error}"
                            )
                        test_exit = 3
                        break

                    if observed_size > limit_bytes:
                        cap_message = (
                            "error: test artifact cap exceeded during tests: "
                            f"{observed_size} > {limit_bytes} bytes "
                            f"({format_gb(observed_size)} > {format_gb(limit_bytes)}); "
                            "stopping test process tree (best-effort)"
                        )
                        stop_error = None
                        try:
                            stop_process_tree(process)
                        except (OSError, RuntimeError) as caught_stop_error:
                            test_exit = 3
                            safe_to_cleanup = False
                            stop_error = caught_stop_error
                        else:
                            test_exit = ARTIFACT_CAP_EXIT_CODE
                        defer_stderr(cap_message)
                        if stop_error is not None:
                            defer_stderr(f"error: failed to stop test process tree: {stop_error}")
                        break

                    if return_code is not None and tree_running:
                        if tree_exit_deadline is None:
                            tree_exit_deadline = time.monotonic() + max(
                                0.0, process_tree_drain_timeout_seconds
                            )
                        elif time.monotonic() >= tree_exit_deadline:
                            job = getattr(process, "_dsh_process_job", None)
                            stop_error = None
                            try:
                                stop_process_tree(process)
                            except (OSError, RuntimeError) as error:
                                safe_to_cleanup = False
                                stop_error = error
                            job_diagnostic = ""
                            if job:
                                job_diagnostic = (
                                    f" (post-termination PID sample={format_process_id_preview(getattr(job, 'last_termination_process_ids', None))}; "
                                    f"member images={format_process_detail_preview(getattr(job, 'last_termination_process_details', None))})"
                                )
                            defer_stderr(
                                "error: test command exited but its process tree remained active; stopping it"
                                + job_diagnostic
                            )
                            if stop_error is not None:
                                defer_stderr(f"error: failed to stop test process tree: {stop_error}")
                            test_exit = 3
                            break

                    if return_code is not None and not tree_running:
                        test_exit = process.wait()
                        job = getattr(process, "_dsh_process_job", None)
                        if job:
                            try:
                                job.close()
                            except OSError as error:
                                defer_stderr(f"error: failed to close test process job: {error}")
                                test_exit = 3
                        break
                    sleeper(monitor_interval_seconds)
            except KeyboardInterrupt:
                try:
                    stop_process_tree(process)
                except (OSError, RuntimeError) as error:
                    safe_to_cleanup = False
                    defer_stderr(f"error: failed to stop test process tree: {error}")
                test_exit = 130

        if process_gate:
            try:
                process_gate.unlink()
            except FileNotFoundError:
                pass
            except OSError as error:
                defer_stderr(f"error: failed to remove test process gate: {error}")
                safe_to_cleanup = False

        if not safe_to_cleanup:
            defer_stderr(
                "error: skipping post-test cleanup because the test process tree may still be active"
            )
            flush_deferred_stderr()
            return 3

        try:
            after = cleanup_test_target(target, limit_bytes=limit_bytes)
            _report_cleanup(after, "post-test artifacts", limit_bytes)
            _report_kiln_cleanup(kiln_temp_root)
        except (OSError, RuntimeError) as error:
            defer_stderr(f"error: cannot enforce test artifact cap after tests: {error}")
            flush_deferred_stderr()
            return test_exit if test_exit != 0 else 3
        flush_deferred_stderr()
        return test_exit


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    run_parser = commands.add_parser("run", help="run a command with best-effort monitored cap")
    run_parser.add_argument("command", nargs=argparse.REMAINDER)
    clean_parser = commands.add_parser("clean", help="clean this workspace's test target if over cap")
    clean_parser.add_argument("--full", action="store_true", help="clear the isolated test target")
    args = parser.parse_args(argv)

    try:
        target = test_target_dir()
    except (OSError, subprocess.CalledProcessError, RuntimeError, json.JSONDecodeError) as error:
        print(f"error: cannot resolve Cargo test target directory: {error}", file=sys.stderr)
        return 3

    if args.action == "run":
        command = args.command[1:] if args.command[:1] == ["--"] else args.command
        try:
            return run_guarded(command, target)
        except (OSError, RuntimeError) as error:
            print(f"error: managed test run failed: {error}", file=sys.stderr)
            return 3

    try:
        with target_lock(target, blocking=False):
            result = cleanup_test_target(target, force=args.full)
        _report_cleanup(result, "test artifacts")
        _report_kiln_cleanup()
    except (OSError, RuntimeError) as error:
        print(f"error: test artifact cleanup failed: {error}", file=sys.stderr)
        return 3
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
