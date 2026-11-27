"""System RAM and commit charge read from the OS, so RAM admission works without the vramorama binary.

On Windows the commit charge is what decides whether a new job pushes the machine into paging:
`GlobalMemoryStatusEx` gives the commit limit (RAM plus page file) and what is left of it. On Linux,
`MemAvailable` is the usable figure; `Committed_AS`/`CommitLimit` are reported for information.
"""

from __future__ import annotations

import ctypes
import os
from dataclasses import asdict, dataclass


@dataclass(frozen=True)
class Memory:
    total_mib: int
    available_mib: int
    commit_mib: int
    commit_limit_mib: int

    @property
    def commit_pct(self) -> float:
        return 100.0 * self.commit_mib / self.commit_limit_mib if self.commit_limit_mib else 0.0

    def as_dict(self) -> dict[str, float]:
        return {**asdict(self), "commit_pct": round(self.commit_pct, 1)}


class _MemoryStatusEx(ctypes.Structure):
    _fields_ = [
        ("dwLength", ctypes.c_ulong),
        ("dwMemoryLoad", ctypes.c_ulong),
        ("ullTotalPhys", ctypes.c_ulonglong),
        ("ullAvailPhys", ctypes.c_ulonglong),
        ("ullTotalPageFile", ctypes.c_ulonglong),
        ("ullAvailPageFile", ctypes.c_ulonglong),
        ("ullTotalVirtual", ctypes.c_ulonglong),
        ("ullAvailVirtual", ctypes.c_ulonglong),
        ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
    ]


_MIB = 1024 * 1024


def read_memory() -> Memory | None:
    """Current RAM and commit, or None where the platform gives neither."""
    if os.name == "nt":
        status = _MemoryStatusEx()
        status.dwLength = ctypes.sizeof(_MemoryStatusEx)
        if not ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status)):
            return None
        return Memory(
            total_mib=status.ullTotalPhys // _MIB,
            available_mib=status.ullAvailPhys // _MIB,
            commit_mib=(status.ullTotalPageFile - status.ullAvailPageFile) // _MIB,
            commit_limit_mib=status.ullTotalPageFile // _MIB,
        )
    try:
        with open("/proc/meminfo", encoding="ascii") as stream:
            fields = {line.split(":")[0]: int(line.split()[1]) for line in stream if line.strip()}
    except (OSError, ValueError, IndexError):
        return None
    return Memory(
        total_mib=fields.get("MemTotal", 0) // 1024,
        available_mib=fields.get("MemAvailable", 0) // 1024,
        commit_mib=fields.get("Committed_AS", 0) // 1024,
        commit_limit_mib=fields.get("CommitLimit", 0) // 1024,
    )


def headroom_mib(memory: Memory, gate_pct: int) -> int:
    """MiB a new job may still take: up to gate_pct of the commit limit on Windows, MemAvailable elsewhere."""
    if os.name == "nt":
        return int(memory.commit_limit_mib * gate_pct / 100) - memory.commit_mib
    return memory.available_mib


def commit_gate_for(ram_mib: int, memory: Memory | None, cap_pct: int = 92) -> int:
    """The `vramorama run --max-commit` value that admits a job only when ram_mib still fits under cap_pct."""
    if memory is None or not memory.commit_limit_mib or ram_mib <= 0:
        return cap_pct
    fit = int(cap_pct - 100 * ram_mib / memory.commit_limit_mib)
    return max(10, min(cap_pct, fit))
