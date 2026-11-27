"""The vramorama binary as a Python client: its `--json` views and a compact status for schedulers."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from collections.abc import Sequence
from pathlib import Path
from typing import Any

from .memory import read_memory
from .ramcap import live_reservations, reserved_headroom_mib


class VramoramaError(RuntimeError):
    """The binary is missing, failed, or printed something that is not JSON."""


def find_exe(explicit: str | Sequence[str] | None = None) -> list[str] | None:
    """The command that runs vramorama: an explicit path, VRAMORAMA_EXE, PATH, or the per-user install.

    An explicit empty sequence means "no binary" (for callers that want RAM management only).
    """
    if explicit is not None:
        command = [explicit] if isinstance(explicit, str) else list(explicit)
        return command or None
    candidates = [os.environ.get("VRAMORAMA_EXE"), shutil.which("vramorama")]
    local = os.environ.get("LOCALAPPDATA")
    if local:
        candidates.append(str(Path(local) / "Programs" / "vramorama" / "vramorama.exe"))
    for candidate in candidates:
        if candidate and Path(candidate).is_file():
            return [candidate]
    return None


class Client:
    """Read-only views of the GPU, the lease queue and RAM, from `vramorama ... --json`."""

    def __init__(self, exe: str | Sequence[str] | None = None, timeout: float = 30.0) -> None:
        self.command = find_exe(exe)
        self.timeout = timeout

    @property
    def available(self) -> bool:
        return self.command is not None

    def _json(self, *args: str) -> Any:
        if self.command is None:
            raise VramoramaError("vramorama is not installed (set VRAMORAMA_EXE or put it on PATH)")
        try:
            done = subprocess.run([*self.command, *args, "--json"], capture_output=True, text=True,
                                  timeout=self.timeout, stdin=subprocess.DEVNULL, check=False)
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise VramoramaError(f"vramorama {' '.join(args)}: {exc}") from exc
        try:
            return json.loads(done.stdout)
        except ValueError as exc:
            detail = (done.stderr or done.stdout).strip()[:300]
            raise VramoramaError(f"vramorama {' '.join(args)} exited {done.returncode}: {detail}") from exc

    def ps(self) -> Any:
        return self._json("ps")

    def leases(self) -> Any:
        return self._json("leases")

    def power(self) -> Any:
        return self._json("power")

    def ram(self) -> Any:
        return self._json("ram")

    def sessions(self) -> Any:
        return self._json("sessions")

    def status(self) -> dict[str, Any]:
        """GPU, queue, RAM and RAM reservations in one dictionary; parts that cannot be read are None."""
        out: dict[str, Any] = {"vramorama": self.command[0] if self.command else None, "gpu": None, "queue": [],
                               "blockers": [], "errors": []}
        if self.available:
            try:
                leases = self.leases()
                power = leases.get("power") or {}
                out["gpu"] = {
                    "adapter": leases.get("adapter"), "total_mib": leases.get("total_mib"),
                    "used_mib": leases.get("used_mib"), "reserved_mib": leases.get("reserved_mib"),
                    "available_for_new_lease_mib": leases.get("available_mib"),
                    "power_capped": bool(power.get("capped")), "draw_w": power.get("draw_w"),
                    "enforced_limit_w": power.get("enforced_limit_w"), "default_limit_w": power.get("default_limit_w"),
                }
                out["queue"] = [
                    {key: lease.get(key) for key in ("id", "state", "vram_mib", "owner", "session", "deferred", "after")}
                    for lease in leases.get("leases", [])
                ]
                if power.get("capped"):
                    out["blockers"].append(
                        f"GPU power-capped ({power.get('enforced_limit_w')} W against {power.get('default_limit_w')} W):"
                        " vramorama admits no lease until it clears")
            except VramoramaError as exc:
                out["errors"].append(str(exc))
        memory = read_memory()
        records = live_reservations()
        out["memory"] = memory.as_dict() if memory else None
        out["ram_reservations"] = [{k: r.get(k) for k in ("pid", "owner", "limit_mib", "peak_mib")} for r in records]
        out["ram_reserved_headroom_mib"] = reserved_headroom_mib(records)
        if memory and memory.commit_pct >= 92:
            out["blockers"].append(f"commit charge at {memory.commit_pct:.0f}% of its limit")
        return out
