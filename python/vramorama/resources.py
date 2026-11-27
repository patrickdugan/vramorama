"""One plan for a gym job's GPU and RAM: queue on the card through `vramorama run`, cap and admit RAM.

    from vramorama import Resources, plan, run
    result = run(["python", "-m", "my_gym", "train"], Resources(vram="9G", ram="12G", owner="my-gym"))

- GPU jobs (`vram` set) queue as `vramorama run --vram SIZE` leases (first come first served, with
  backfill, `--after`, power-cap and spill checks). With `ram` set, the lease's commit gate is chosen
  so the job is admitted only while its RAM still fits, and the job itself runs under `ramcap`.
- CPU jobs (`vram` unset) skip the card entirely, so a power-capped GPU never holds them back; with
  `ram` set they wait for room in the shared RAM reservations and run under a hard cap.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

from .client import Client
from .memory import commit_gate_for, read_memory
from .ramcap import EXIT_NO_ROOM, PRIORITIES
from .sizes import format_mib, parse_mib


class ResourceError(RuntimeError):
    """The job cannot be planned as asked (for example a GPU job with no vramorama to queue it)."""


@dataclass(frozen=True)
class Resources:
    vram: str | int | None = None
    ram: str | int | None = None
    owner: str | None = None
    priority: str = "below_normal"
    wait_secs: int | None = None
    max_commit_pct: int = 92
    guard_power: int | None = None
    guard_idle: int | None = None
    restart: int | None = None
    after: Sequence[str] = ()
    detach: bool = False
    out: str | None = None

    @property
    def vram_mib(self) -> int | None:
        return parse_mib(self.vram) if self.vram not in (None, "", 0) else None

    @property
    def ram_mib(self) -> int | None:
        return parse_mib(self.ram) if self.ram not in (None, "", 0) else None


@dataclass
class Plan:
    argv: list[str]
    mode: str  # "queue" (vramorama run), "ramcap" (RAM admission and cap), "direct"
    vram_mib: int | None = None
    ram_mib: int | None = None
    commit_gate_pct: int | None = None
    report: str | None = None
    notes: list[str] = field(default_factory=list)


def plan(
    command: Sequence[str],
    resources: Resources,
    *,
    client: Client | None = None,
    python: str = sys.executable,
    report: str | Path | None = None,
    environ: Mapping[str, str] | None = None,
) -> Plan:
    """The argv that runs command with these resources, without running it.

    Inside a running lease (VRAMORAMA_LEASE in the environment, which `vramorama run` sets for its job
    and everything it starts), a GPU request queues no second lease: it would wait on the memory its own
    parent holds. The job runs inside the outer lease, with its RAM cap recorded but not waited for.
    """
    if not command:
        raise ResourceError("empty command")
    outer_lease = (os.environ if environ is None else environ).get("VRAMORAMA_LEASE")
    if resources.priority not in PRIORITIES:
        raise ResourceError(f"priority must be one of {PRIORITIES}")
    client = client or Client()
    vram_mib, ram_mib = resources.vram_mib, resources.ram_mib
    cap: list[str] = []
    if ram_mib:
        cap = [python, "-m", "vramorama.ramcap", "--limit", format_mib(ram_mib), "--priority", resources.priority]
        if resources.owner:
            cap += ["--owner", resources.owner]
        if report:
            cap += ["--report", str(report)]
        if vram_mib:
            cap.append("--register")  # vramorama's commit gate admitted it; record it for other jobs
        else:
            cap += ["--reserve", "--wait", str(resources.wait_secs if resources.wait_secs is not None else 600),
                    "--gate", str(resources.max_commit_pct)]
        cap.append("--")
    if not vram_mib:
        mode = "ramcap" if cap else "direct"
        return Plan(argv=[*cap, *command], mode=mode, ram_mib=ram_mib, report=str(report) if report else None)
    if outer_lease:
        return Plan(argv=[*cap, *command], mode="inside_lease", vram_mib=vram_mib, ram_mib=ram_mib,
                    report=str(report) if report else None,
                    notes=[f"inside lease {outer_lease}: its GPU memory is the parent's; no nested lease queued"])
    if not client.available:
        raise ResourceError("a GPU job needs vramorama to queue it: install it or set VRAMORAMA_EXE")
    assert client.command is not None
    gate = commit_gate_for(ram_mib or 0, read_memory(), resources.max_commit_pct)
    argv = [*client.command, "run", "--vram", format_mib(vram_mib), "--max-commit", str(gate)]
    if resources.owner:
        argv += ["--owner", resources.owner]
    for flag, value in (("--wait", resources.wait_secs), ("--guard-power", resources.guard_power),
                        ("--guard-idle", resources.guard_idle), ("--restart", resources.restart)):
        if value is not None:
            argv += [flag, str(value)]
    for target in resources.after:
        argv += ["--after", target]
    if resources.detach:
        argv.append("--detach")
        if resources.out:
            argv += ["--out", resources.out]
    notes = []
    if resources.guard_idle is not None:
        notes.append("--guard-idle needs a vramorama build that has it (vramorama run --help lists it)")
    return Plan(argv=[*argv, "--", *cap, *command], mode="queue", vram_mib=vram_mib, ram_mib=ram_mib,
                commit_gate_pct=gate, report=str(report) if report else None, notes=notes)


@dataclass
class Result:
    exit_code: int | None
    mode: str
    seconds: float
    admitted: bool
    timed_out: bool = False


def run(
    command: Sequence[str],
    resources: Resources,
    *,
    cwd: str | Path | None = None,
    env: dict[str, str] | None = None,
    stdout=None,
    stderr=None,
    timeout: float | None = None,
    client: Client | None = None,
    report: str | Path | None = None,
) -> Result:
    """Plan and run; waits in the GPU queue or for RAM as the plan says. timeout covers waiting and running."""
    p = plan(command, resources, client=client, report=report)
    started = time.monotonic()
    try:
        done = subprocess.run(p.argv, cwd=cwd, env=env, stdout=stdout, stderr=stderr, stdin=subprocess.DEVNULL,
                              timeout=timeout, check=False)
    except subprocess.TimeoutExpired:
        return Result(None, p.mode, round(time.monotonic() - started, 3), admitted=True, timed_out=True)
    return Result(done.returncode, p.mode, round(time.monotonic() - started, 3),
                  admitted=done.returncode != EXIT_NO_ROOM or p.mode != "ramcap")
