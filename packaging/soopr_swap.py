"""Read-only Linux swap telemetry and validation shared by Settings and its helper."""
from pathlib import Path
import re

ZSWAP = Path("/sys/module/zswap/parameters")
ZRAM = "/dev/zram0"
DISK = "/var/lib/soopr/swapfile"
LIMITS = {
    "zram_size_mb": (128, 131072, 4096),
    "zswap_max_pool_percent": (1, 90, 20),
    "swapfile_size_mb": (128, 262144, 8192),
}


def validate(args):
    if len(args) != 4 or args[0] not in ("zram", "zswap"):
        raise ValueError("Choose exactly one mode and supply all three numeric values.")
    for value, (name, (low, high, _)) in zip(args[1:], LIMITS.items()):
        if not re.fullmatch("[1-9][0-9]{0,5}", value) or not low <= int(value) <= high:
            raise ValueError(f"{name} must be an integer from {low} to {high}.")
    return args[0], *map(int, args[1:])


def memory():
    fields = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[2] == "kB":
            fields[parts[0].rstrip(":")] = int(parts[1])
    return fields


def usage(fields):
    total, free, swap, unused = (fields.get(k, -1) for k in
                                 ("MemTotal", "MemAvailable", "SwapTotal", "SwapFree"))
    if not (total > 0 and 0 <= free <= total and 0 <= unused <= swap):
        raise ValueError("Cannot verify available memory. Swap changes are blocked.")
    return total, total - free, swap, swap - unused


def guard(fields):
    total, used, _, swapped = usage(fields)
    reserve = max(256 * 1024, (total + 9) // 10)
    if used + swapped >= total - reserve:
        need = (used + swapped + reserve - total) // 1024 + 1
        raise ValueError(f"Not enough RAM to drain swap safely. Free at least {need} MiB "
                         f"and retry. Reserved headroom is {reserve / 1024:.0f} MiB.")


def devices():
    rows = Path("/proc/swaps").read_text().splitlines()
    if not rows or not rows[0].startswith("Filename"):
        raise ValueError("Cannot verify active swap devices.")
    return [line.split()[0] for line in rows[1:] if line.strip()]


def enabled():
    try:
        return (ZSWAP / "enabled").read_text().strip().lower() in ("y", "1", "yes")
    except FileNotFoundError:
        return False


def mode(paths, cached):
    ram = any(path.startswith("/dev/zram") for path in paths)
    if ram and (cached or len(paths) > 1):
        return "Conflicting swap devices"
    if ram:
        return "ZRAM"
    if paths:
        return "Zswap + Swapfile" if cached else "Swapfile"
    return "None"
