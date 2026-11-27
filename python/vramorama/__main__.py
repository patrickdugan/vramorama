"""python -m vramorama status | plan | run

    python -m vramorama status
    python -m vramorama run [--vram 9G] [--ram 12G] [--owner NAME] [--priority below_normal] [--wait SECS]
        [--guard-power SECS] [--guard-idle SECS] [--restart N] [--after TARGET]... [--detach --out FILE]
        [--report FILE] [--dry-run] -- COMMAND...
"""

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Sequence

from .client import Client
from .ramcap import PRIORITIES
from .resources import ResourceError, Resources, plan, run


def main(argv: Sequence[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0] not in ("status", "plan", "run"):
        print(__doc__, file=sys.stderr)
        return 2
    if argv[0] == "status":
        print(json.dumps(Client().status(), indent=2, sort_keys=True))
        return 0
    if "--" not in argv:
        print("missing -- COMMAND", file=sys.stderr)
        return 2
    split = argv.index("--")
    parser = argparse.ArgumentParser(prog=f"python -m vramorama {argv[0]}")
    parser.add_argument("--vram")
    parser.add_argument("--ram")
    parser.add_argument("--owner")
    parser.add_argument("--priority", choices=PRIORITIES, default="below_normal")
    parser.add_argument("--wait", type=int)
    parser.add_argument("--max-commit", type=int, default=92)
    parser.add_argument("--guard-power", type=int)
    parser.add_argument("--guard-idle", type=int)
    parser.add_argument("--restart", type=int)
    parser.add_argument("--after", action="append", default=[])
    parser.add_argument("--detach", action="store_true")
    parser.add_argument("--out")
    parser.add_argument("--report")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv[1:split])
    resources = Resources(vram=args.vram, ram=args.ram, owner=args.owner, priority=args.priority, wait_secs=args.wait,
                          max_commit_pct=args.max_commit, guard_power=args.guard_power, guard_idle=args.guard_idle,
                          restart=args.restart, after=tuple(args.after), detach=args.detach, out=args.out)
    command = argv[split + 1:]
    try:
        if argv[0] == "plan" or args.dry_run:
            p = plan(command, resources, report=args.report)
            print(json.dumps({"mode": p.mode, "argv": p.argv, "commit_gate_pct": p.commit_gate_pct,
                              "notes": p.notes}, indent=2))
            return 0
        return int(run(command, resources, report=args.report).exit_code or 0)
    except ResourceError as exc:
        print(f"vramorama: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
