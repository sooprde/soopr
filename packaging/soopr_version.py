"""Release identity relative to this installation. Never inspect a checkout."""
import json
from pathlib import Path
import re
import subprocess

BIN = Path(__file__).resolve().parent
COMPONENTS = ("sooprwm", "sooprctl", "sooprtheme")
NUMBER = r"(?:0|[1-9][0-9]*)"
PRE = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:-{PRE}(?:\.{PRE})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")
UNKNOWN = "Unavailable"


def query(*args, timeout):
    return subprocess.check_output(args, timeout=timeout, text=True, stderr=subprocess.DEVNULL).strip()


def installed_version(run=query):
    try:
        saved = (BIN.parent / "share/soopr/VERSION").read_text(encoding="ascii").strip()
    except (OSError, UnicodeError):
        saved = ""
    local = bool(saved) or any((BIN / name).is_file() for name in COMPONENTS)
    versions = {}
    for name in COMPONENTS:
        try:
            line = run(str(BIN / name) if local else name, "--version", timeout=3)
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
            continue
        program, _, value = line.partition(" ")
        if program == name and VERSION.fullmatch(value):
            versions[name] = value
            if not local:
                break
    if VERSION.fullmatch(saved):
        versions["metadata"] = saved
    if len(set(versions.values())) > 1:
        return "Version mismatch · " + ", ".join(f"{k} {v}" for k, v in versions.items())
    return next(iter(versions.values()), UNKNOWN)


def compositor_version(run=query):
    installed = installed_version(run)
    ctl = BIN / "sooprctl"
    try:
        reply = json.loads(run(str(ctl) if ctl.is_file() else "sooprctl", "--json", "version", timeout=3))
        running = reply.get("version") if isinstance(reply, dict) else None
        if isinstance(running, str) and VERSION.fullmatch(running) and running != installed:
            return f"Installed {installed} · Running {running}"
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
        pass
    return f"sooprwm {installed}" if installed != UNKNOWN else UNKNOWN
