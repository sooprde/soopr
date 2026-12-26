"""One transient bar panel per session. No resident coordinator."""
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import select
import signal
import subprocess


def dismiss(owner):
    """Signal only a live holder of this inode. A stale record is harmless."""
    try:
        fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return None
    except BlockingIOError:
        pass
    owner.seek(0)
    pid, fd, name = owner.read().split()
    try:
        handle = os.pidfd_open(int(pid))
    except ProcessLookupError:
        return None
    try:
        if not os.path.samefile(f"/proc/{pid}/fd/{fd}", owner.fileno()):
            return None
        poll = select.poll()
        poll.register(handle, select.POLLIN)
        for sig in (signal.SIGTERM, signal.SIGKILL):
            signal.pidfd_send_signal(handle, sig)
            if poll.poll(800):
                return name
        raise RuntimeError("Previous bar panel did not exit")
    except (FileNotFoundError, ProcessLookupError):
        return name
    finally:
        os.close(handle)


@contextmanager
def claim(name):
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}")
    # Serialize the whole handoff, including swaync's synchronous D-Bus call.
    with (runtime / "soopr-panel.owner").open("a+") as owner:
        with (runtime / "soopr-panel.lock").open("a") as gate:
            fcntl.flock(gate, fcntl.LOCK_EX)
            previous = dismiss(owner)
            center = name == "swaync"
            try:
                subprocess.run(["swaync-client", "-t" if center else "-cp", "-sw"],
                               timeout=2, check=False)
            except (FileNotFoundError, subprocess.TimeoutExpired):
                # Dismissing an unavailable notification center is best effort.
                # Keep errors visible when the center itself was requested.
                if center:
                    raise
            present = not center and name != previous
            if present:
                fcntl.flock(owner, fcntl.LOCK_EX)
                owner.truncate(0)
                owner.write(f"{os.getpid()} {owner.fileno()} {name}")
                owner.flush()
        yield present


def run(app, name, argv):
    from gi.repository import GLib, GLibUnix

    def close():
        for window in app.get_windows():
            window.close()
        app.quit()
        return GLib.SOURCE_REMOVE

    with claim(name) as present:
        if not present:
            return 0
        source = GLibUnix.signal_add(GLib.PRIORITY_DEFAULT, signal.SIGTERM, close)
        try:
            return app.run(argv)
        finally:
            if GLib.MainContext.default().find_source_by_id(source):
                GLib.source_remove(source)
