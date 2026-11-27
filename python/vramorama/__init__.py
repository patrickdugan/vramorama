"""vramorama for Python: queue GPU jobs, cap and admit RAM, and read the card, the queue and RAM.

Standard library only. The GPU queue is the vramorama binary (`vramorama run`); RAM caps and RAM
admission (`vramorama.ramcap`) work without it.
"""

from .client import Client, VramoramaError, find_exe
from .memory import Memory, commit_gate_for, read_memory
from .ramcap import EXIT_NO_ROOM, live_reservations, run_capped
from .resources import Plan, ResourceError, Resources, Result, plan, run
from .sizes import format_mib, parse_mib

__version__ = "0.1.0"
__all__ = [
    "EXIT_NO_ROOM",
    "Client",
    "Memory",
    "Plan",
    "ResourceError",
    "Resources",
    "Result",
    "VramoramaError",
    "commit_gate_for",
    "find_exe",
    "format_mib",
    "live_reservations",
    "parse_mib",
    "plan",
    "read_memory",
    "run",
    "run_capped",
]
