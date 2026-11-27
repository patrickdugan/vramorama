"""Memory sizes in MiB, written the way `vramorama run --vram` reads them ("9G", "6000M")."""

from __future__ import annotations

import re

_UNIT_MIB = {"K": 1 / 1024, "M": 1, "G": 1024, "T": 1024 * 1024}
_SIZE = re.compile(r"\s*(\d+(?:\.\d+)?)\s*([KMGT]?)(?:I?B)?\s*", re.IGNORECASE)


def parse_mib(value: str | int | float) -> int:
    """MiB from 9G, 6000M, 1.5GiB, 512MB or a bare number of MiB."""
    if isinstance(value, bool):
        raise ValueError("a size cannot be a boolean")
    if isinstance(value, (int, float)):
        if value < 0:
            raise ValueError(f"negative size {value}")
        return int(value)
    match = _SIZE.fullmatch(str(value))
    if not match:
        raise ValueError(f"unreadable size {value!r}: use 9G, 6000M or a number of MiB")
    number, unit = float(match.group(1)), match.group(2).upper() or "M"
    return int(number * _UNIT_MIB[unit])


def format_mib(mib: int) -> str:
    """The shortest exact form vramorama accepts: 9216 -> 9G, 6000 -> 6000M."""
    if mib < 0:
        raise ValueError(f"negative size {mib}")
    return f"{mib // 1024}G" if mib and mib % 1024 == 0 else f"{mib}M"
