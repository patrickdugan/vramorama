"""Run a command under a hard RAM cap, after waiting for room in the shared RAM reservations.

    python -m vramorama.ramcap --limit 8G [--reserve] [--wait SECS] [--gate PCT]
        [--priority below_normal|idle|normal] [--owner NAME] [--report FILE] -- COMMAND...

Windows: the command starts suspended inside its own Job Object with a job-wide memory limit
(committed memory), kill-on-close and the chosen priority class, then resumes; every process it
starts inherits the job, so the cap holds for the whole tree. An allocation past the limit fails in
the job's processes; the job reports that through its completion port, and `limit_hit` records it.
Inside `vramorama run` this job nests in vramorama's own.

Linux and macOS: RLIMIT_AS (address space) caps the child, and nice(10) or nice(19) lowers it.

--reserve waits until the job fits: on Windows, the commit charge plus the unused part of every
other live reservation plus --limit must stay at or under --gate percent (default 92) of the commit
limit; elsewhere, MemAvailable minus the other reservations must cover --limit. The reservation is a
file in ~/.vramorama/ram-reservations (VRAMORAMA_HOME overrides) holding this job's limit and its
peak so far; it is removed when the job ends, and reservations of dead processes are ignored.

Exit status is the command's, or 75 when --wait passed without room. --report writes a JSON line:
limit, peak, seconds waited and run, exit code, limit_hit.
"""

from __future__ import annotations

import argparse
import contextlib
import ctypes
import json
import os
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Iterator, Sequence
from pathlib import Path
from typing import Any

from .memory import Memory, headroom_mib, read_memory
from .sizes import format_mib, parse_mib

EXIT_NO_ROOM = 75
PRIORITIES = ("normal", "below_normal", "idle")


def home() -> Path:
    return Path(os.environ.get("VRAMORAMA_HOME") or Path.home() / ".vramorama")


def reservations_dir() -> Path:
    return home() / "ram-reservations"


# ---- process liveness ----

def pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if os.name == "nt":
        kernel32 = ctypes.windll.kernel32
        handle = kernel32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            return False
        try:
            code = ctypes.c_ulong()
            kernel32.GetExitCodeProcess(handle, ctypes.byref(code))
            return code.value == 259  # STILL_ACTIVE
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


# ---- reservations ----

def live_reservations(directory: Path | None = None) -> list[dict[str, Any]]:
    """Reservations of running processes; files of dead processes are removed."""
    directory = directory or reservations_dir()
    found = []
    for path in sorted(directory.glob("*.json")) if directory.is_dir() else []:
        try:
            record = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if pid_alive(int(record.get("pid", 0))):
            found.append(record)
        else:
            with contextlib.suppress(OSError):
                path.unlink()
    return found


def reserved_headroom_mib(records: Sequence[dict[str, Any]]) -> int:
    """MiB other jobs may still grow into: each reservation's limit minus its peak so far."""
    return sum(max(0, int(r.get("limit_mib", 0)) - int(r.get("peak_mib", 0))) for r in records)


@contextlib.contextmanager
def _lock(directory: Path, timeout: float = 30.0) -> Iterator[None]:
    directory.mkdir(parents=True, exist_ok=True)
    lock = directory / ".lock"
    deadline = time.monotonic() + timeout
    while True:
        try:
            handle = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
            break
        except FileExistsError:
            with contextlib.suppress(OSError):
                if time.time() - lock.stat().st_mtime > 60:
                    lock.unlink()
                    continue
            if time.monotonic() > deadline:
                raise TimeoutError(f"{lock} is held") from None
            time.sleep(0.05)
    try:
        yield
    finally:
        os.close(handle)
        with contextlib.suppress(OSError):
            lock.unlink()


def fits(limit_mib: int, gate_pct: int, memory: Memory | None, records: Sequence[dict[str, Any]]) -> tuple[bool, int]:
    """Whether limit_mib fits now, and the MiB free for it after other reservations."""
    if memory is None:
        return True, -1
    free = headroom_mib(memory, gate_pct) - reserved_headroom_mib(records)
    return free >= limit_mib, free


def reserve(
    limit_mib: int,
    *,
    pid: int,
    gate_pct: int = 92,
    wait_secs: float = 0,
    owner: str | None = None,
    command: str = "",
    directory: Path | None = None,
    read: Callable[[], Memory | None] = read_memory,
    poll_secs: float = 5.0,
    check: bool = True,
) -> Path | None:
    """Wait up to wait_secs for room, then write a reservation for pid; None if room never came.

    check=False records the reservation at once (a job something else already admitted, such as a
    `vramorama run` lease whose commit gate covered it), so other jobs count it.
    """
    directory = directory or reservations_dir()
    deadline = time.monotonic() + wait_secs
    while True:
        with _lock(directory):
            records = live_reservations(directory)
            ok = fits(limit_mib, gate_pct, read(), records)[0] if check else True
            if ok:
                path = directory / f"{pid}.json"
                path.write_text(json.dumps({
                    "pid": pid, "limit_mib": limit_mib, "peak_mib": 0, "owner": owner,
                    "command": command[:300], "created": time.time(),
                }), encoding="utf-8")
                return path
        if time.monotonic() >= deadline:
            return None
        time.sleep(min(poll_secs, max(0.0, deadline - time.monotonic())) or poll_secs)


def update_peak(path: Path, peak_mib: int) -> None:
    with contextlib.suppress(OSError, ValueError):
        record = json.loads(path.read_text(encoding="utf-8"))
        if peak_mib > int(record.get("peak_mib", 0)):
            record["peak_mib"] = peak_mib
            path.write_text(json.dumps(record), encoding="utf-8")


# ---- Windows job object ----

if os.name == "nt":
    from ctypes import wintypes

    class _IoCounters(ctypes.Structure):
        _fields_ = [(name, ctypes.c_ulonglong) for name in (
            "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
            "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]

    class _BasicLimit(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _ExtendedLimit(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _BasicLimit),
            ("IoInfo", _IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    class _CompletionPort(ctypes.Structure):
        _fields_ = [("CompletionKey", ctypes.c_void_p), ("CompletionPort", wintypes.HANDLE)]

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _ntdll = ctypes.WinDLL("ntdll")
    _kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    _kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    _kernel32.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    _kernel32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
    _kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    _kernel32.OpenProcess.restype = wintypes.HANDLE
    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CreateIoCompletionPort.restype = wintypes.HANDLE
    _kernel32.CreateIoCompletionPort.argtypes = [wintypes.HANDLE, wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]
    _kernel32.GetQueuedCompletionStatus.argtypes = [
        wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_void_p), wintypes.DWORD]
    _ntdll.NtResumeProcess.argtypes = [wintypes.HANDLE]

    _LIMIT_PRIORITY_CLASS = 0x20
    _LIMIT_JOB_MEMORY = 0x200
    _LIMIT_KILL_ON_JOB_CLOSE = 0x2000
    _EXTENDED_LIMIT_INFORMATION = 9
    _ASSOCIATE_COMPLETION_PORT = 7
    _MSG_JOB_MEMORY_LIMIT = 10
    _CREATE_SUSPENDED = 0x4
    _PRIORITY_CLASS = {"normal": 0x20, "below_normal": 0x4000, "idle": 0x40}
    _INVALID_HANDLE = wintypes.HANDLE(-1).value

    class _Job:
        """A job object with a memory limit, priority class and a completion port for limit messages."""

        def __init__(self, limit_bytes: int, priority: str) -> None:
            self.handle = _kernel32.CreateJobObjectW(None, None)
            if not self.handle:
                raise OSError(ctypes.get_last_error(), "CreateJobObjectW failed")
            info = _ExtendedLimit()
            info.BasicLimitInformation.LimitFlags = _LIMIT_JOB_MEMORY | _LIMIT_KILL_ON_JOB_CLOSE | _LIMIT_PRIORITY_CLASS
            info.BasicLimitInformation.PriorityClass = _PRIORITY_CLASS[priority]
            info.JobMemoryLimit = limit_bytes
            if not _kernel32.SetInformationJobObject(self.handle, _EXTENDED_LIMIT_INFORMATION,
                                                     ctypes.byref(info), ctypes.sizeof(info)):
                raise OSError(ctypes.get_last_error(), "SetInformationJobObject failed")
            self.port = _kernel32.CreateIoCompletionPort(_INVALID_HANDLE, None, None, 1)
            if self.port:
                link = _CompletionPort(None, self.port)
                _kernel32.SetInformationJobObject(self.handle, _ASSOCIATE_COMPLETION_PORT,
                                                  ctypes.byref(link), ctypes.sizeof(link))

        def adopt_suspended(self, pid: int) -> None:
            access = 0x0001 | 0x0100 | 0x0800 | 0x1000  # TERMINATE, SET_QUOTA, SUSPEND_RESUME, QUERY_LIMITED
            process = _kernel32.OpenProcess(access, False, pid)
            if not process:
                raise OSError(ctypes.get_last_error(), "OpenProcess failed")
            try:
                if not _kernel32.AssignProcessToJobObject(self.handle, process):
                    raise OSError(ctypes.get_last_error(), "AssignProcessToJobObject failed")
                _ntdll.NtResumeProcess(process)
            finally:
                _kernel32.CloseHandle(process)

        def peak_bytes(self) -> int:
            info = _ExtendedLimit()
            if _kernel32.QueryInformationJobObject(self.handle, _EXTENDED_LIMIT_INFORMATION,
                                                   ctypes.byref(info), ctypes.sizeof(info), None):
                return int(info.PeakJobMemoryUsed)
            return 0

        def limit_hit(self) -> bool:
            if not self.port:
                return False
            hit = False
            message, key, overlapped = wintypes.DWORD(), ctypes.c_void_p(), ctypes.c_void_p()
            while _kernel32.GetQueuedCompletionStatus(self.port, ctypes.byref(message), ctypes.byref(key),
                                                      ctypes.byref(overlapped), 0):
                hit = hit or message.value == _MSG_JOB_MEMORY_LIMIT
            return hit

        def close(self) -> None:
            for handle in (self.port, self.handle):
                if handle:
                    _kernel32.CloseHandle(handle)


# ---- running ----

def run_capped(
    command: Sequence[str],
    *,
    limit_mib: int,
    priority: str = "below_normal",
    reservation: Path | None = None,
    cwd: str | None = None,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Run command under the cap; returns exit code, peak MiB, seconds and whether the limit was hit."""
    if priority not in PRIORITIES:
        raise ValueError(f"priority must be one of {PRIORITIES}")
    started = time.monotonic()
    limit_bytes = limit_mib * 1024 * 1024
    if os.name == "nt":
        job = _Job(limit_bytes, priority)
        try:
            process = subprocess.Popen(list(command), cwd=cwd, env=env, creationflags=_CREATE_SUSPENDED)
            try:
                job.adopt_suspended(process.pid)
            except OSError:
                process.kill()
                raise
            stop = threading.Event()

            def watch() -> None:
                while not stop.wait(2.0):
                    if reservation is not None:
                        update_peak(reservation, job.peak_bytes() // (1024 * 1024))

            watcher = threading.Thread(target=watch, daemon=True)
            watcher.start()
            try:
                code = process.wait()
            except KeyboardInterrupt:
                process.kill()
                code = process.wait()
            stop.set()
            peak_mib, hit = job.peak_bytes() // (1024 * 1024), job.limit_hit()
        finally:
            job.close()
    else:
        import resource

        nice = {"normal": 0, "below_normal": 10, "idle": 19}[priority]

        def limit() -> None:
            resource.setrlimit(resource.RLIMIT_AS, (limit_bytes, limit_bytes))
            if nice:
                os.nice(nice)

        process = subprocess.Popen(list(command), cwd=cwd, env=env, preexec_fn=limit)  # noqa: PLW1509
        try:
            code = process.wait()
        except KeyboardInterrupt:
            process.kill()
            code = process.wait()
        rss_kib = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
        peak_mib = rss_kib // 1024 if sys.platform != "darwin" else rss_kib // (1024 * 1024)
        hit = None
    return {"exit_code": code, "limit_mib": limit_mib, "peak_mib": int(peak_mib), "limit_hit": hit,
            "run_seconds": round(time.monotonic() - started, 3), "priority": priority, "platform": sys.platform}


def main(argv: Sequence[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if "--" not in argv:
        print("usage: python -m vramorama.ramcap --limit SIZE [options] -- COMMAND...", file=sys.stderr)
        return 2
    split = argv.index("--")
    parser = argparse.ArgumentParser(prog="python -m vramorama.ramcap", description="Run a command under a RAM cap.")
    parser.add_argument("--limit", required=True, help="cap, e.g. 8G or 6000M")
    parser.add_argument("--reserve", action="store_true", help="wait for room in the shared RAM reservations")
    parser.add_argument("--register", action="store_true",
                        help="record a reservation without waiting (the job was admitted elsewhere)")
    parser.add_argument("--wait", type=float, default=600.0, help="seconds to wait for room (with --reserve)")
    parser.add_argument("--gate", type=int, default=92, help="percent of the commit limit to stay under (Windows)")
    parser.add_argument("--priority", choices=PRIORITIES, default="below_normal")
    parser.add_argument("--owner")
    parser.add_argument("--report")
    args = parser.parse_args(argv[:split])
    command = argv[split + 1:]
    if not command:
        print("ramcap: no command after --", file=sys.stderr)
        return 2
    limit_mib = parse_mib(args.limit)
    began = time.monotonic()
    reservation = None
    if args.reserve or args.register:
        reservation = reserve(limit_mib, pid=os.getpid(), gate_pct=args.gate, wait_secs=args.wait,
                              owner=args.owner or os.environ.get("VRAMORAMA_OWNER"), command=" ".join(command),
                              check=args.reserve)
        if reservation is None:
            memory = read_memory()
            print(f"ramcap: no room for {format_mib(limit_mib)} within {args.wait:.0f} s "
                  f"({memory.as_dict() if memory else 'memory unreadable'})", file=sys.stderr)
            if args.report:
                Path(args.report).write_text(json.dumps({"exit_code": EXIT_NO_ROOM, "limit_mib": limit_mib,
                                                         "waited_seconds": round(time.monotonic() - began, 3),
                                                         "admitted": False}) + "\n", encoding="utf-8")
            return EXIT_NO_ROOM
    waited = round(time.monotonic() - began, 3)
    try:
        result = run_capped(command, limit_mib=limit_mib, priority=args.priority, reservation=reservation)
    finally:
        if reservation is not None:
            with contextlib.suppress(OSError):
                reservation.unlink()
    result.update(admitted=True, waited_seconds=waited)
    if args.report:
        Path(args.report).write_text(json.dumps(result, sort_keys=True) + "\n", encoding="utf-8")
    if result["limit_hit"]:
        print(f"ramcap: the job reached its {format_mib(limit_mib)} limit (peak {result['peak_mib']} MiB)",
              file=sys.stderr)
    return int(result["exit_code"])


if __name__ == "__main__":
    raise SystemExit(main())
