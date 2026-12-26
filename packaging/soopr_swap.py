"""Read-only Linux swap telemetry and validation shared by Settings and its helper."""
from pathlib import Path
import re

SWAPS = Path("/proc/swaps")
VM = Path("/proc/sys/vm")
BLOCK = Path("/sys/block")
DEBUG = Path("/sys/kernel/debug/zswap")
STATE = Path("/etc/soopr-memory-profile")
MARK = "# Managed by soopr-swap-helper\n"
PROFILES = ("conservative", "balanced", "aggressive")
POOLS = dict(zip(PROFILES, (15, 20, 30)))
# (swappiness, page-cluster) in profile order.
RECLAIM = {
    "zram": ((60, 0), (100, 0), (150, 0)),
    "zswap": ((20, 1), (60, 1), (100, 0)),
    "disk": ((10, 1), (30, 1), (60, 1)),
}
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
    rows = SWAPS.read_text().splitlines()
    if not rows or not rows[0].startswith("Filename"):
        raise ValueError("Cannot verify active swap devices.")
    return [line.split()[0] for line in rows[1:] if line.strip()]


def enabled():
    try:
        return (ZSWAP / "enabled").read_text().strip().lower() in ("y", "1")
    except FileNotFoundError:
        return False


def backend(paths, cached):
    """Classify active swap, giving ZRAM precedence even with disk fallback."""
    if any(path.startswith("/dev/zram") for path in paths):
        return "zram"
    if not paths:
        return "none"
    return "zswap" if cached else "disk"


def mode(paths, cached):
    kind = backend(paths, cached)
    if kind == "zram" and (cached or len(paths) > 1):
        return "Conflicting swap devices"
    return {"zram": "ZRAM", "zswap": "Zswap + Swapfile", "disk": "Swapfile",
            "none": "None"}[kind]


def profile_settings(kind, profile, shrinker):
    """Return only the VM and module fields owned by this profile."""
    index = PROFILES.index(profile)
    if kind == "none":
        return {}, {}
    swappiness, cluster = RECLAIM[kind][index]
    vm = {"swappiness": swappiness, "page-cluster": cluster}
    params = {}
    if kind in ("zram", "zswap"):
        vm["watermark_boost_factor"] = 0
    if kind == "zram" and profile != "conservative":
        vm["watermark_scale_factor"] = 125
    if kind == "zswap":
        params["max_pool_percent"] = POOLS[profile]
        if shrinker and profile != "conservative":
            params["shrinker_enabled"] = "Y"
    return vm, params


def saved_profile():
    try:
        lines = STATE.read_text().splitlines()
    except FileNotFoundError:
        return "balanced"
    if len(lines) < 2 or lines[0] != MARK.strip() or lines[1] not in PROFILES:
        raise ValueError("Invalid saved memory profile.")
    return lines[1]


def optional(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def live_settings(kind, paths):
    """Optional counters may require debugfs permissions or a newer kernel."""
    values = {key: optional(VM / key) for key in ("swappiness", "page-cluster")}
    if kind == "zswap":
        for name in ("max_pool_percent", "shrinker_enabled"):
            values[name] = optional(ZSWAP / name)
        values["pool_total_size"] = optional(DEBUG / "pool_total_size")
    elif kind == "zram":
        original = compressed = 0
        for path in paths:
            if re.fullmatch(r"/dev/zram[0-9]+", path):
                stats = (optional(BLOCK / Path(path).name / "mm_stat") or "").split()
                if len(stats) >= 2 and stats[0].isdecimal() and stats[1].isdecimal():
                    original += int(stats[0])
                    compressed += int(stats[1])
        if compressed:
            values["ratio"] = original / compressed
    return values
