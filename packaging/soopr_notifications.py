"""Session-scoped activation of the packaged notification service."""
import os
from pathlib import Path
import select
import signal
import subprocess
import sys

from gi.repository import Gio, GLib

CENTER = "org.erikreider.swaync.cc"
DELIVERY = "org.freedesktop.Notifications"


def call(bus, method, args):
    return bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                         "org.freedesktop.DBus", method, args, None,
                         Gio.DBusCallFlags.NO_AUTO_START, 4000).unpack()[0]


def owner(bus, name):
    arg = GLib.Variant("(s)", (name,))
    if call(bus, "NameHasOwner", arg):
        return call(bus, "GetNameOwner", arg)
    return None


def session(bus, start):
    # Never race a second executable against a pending systemd/D-Bus job.
    # The specific name also works when another DE registered an activatable
    # provider of the generic Notifications interface.
    center = owner(bus, CENTER)
    delivery = owner(bus, DELIVERY)
    if start and not center and not delivery:
        call(bus, "StartServiceByName", GLib.Variant("(su)", (CENTER, 0)))
        # A method reply, unlike name acquisition, waits for GTK initialization.
        bus.call_sync(CENTER, "/org/erikreider/swaync/cc", CENTER, "GetDnd",
                      None, None, Gio.DBusCallFlags.NO_AUTO_START, 4000)
        center = owner(bus, CENTER)
        delivery = owner(bus, DELIVERY)
    if not center or delivery != center:
        if start:
            print(f"Notification owner {delivery}, center {center}. Leaving existing services alone.",
                  file=sys.stderr)
        return
    pid = call(bus, "GetConnectionUnixProcessID", GLib.Variant("(s)", (center,)))
    if start:
        print(f"SwayNC owns both notification interfaces (pid {pid}, bus {center})")
        return
    # A bus can span several graphical logins for this uid. Require the
    # compositor-specific IPC socket and display, and pin the process before
    # checking its identity. SIGTERM is a clean exit for Restart=on-failure.
    fd = os.pidfd_open(pid)
    try:
        env = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        if not all(os.environ.get(key) and os.fsencode(f"{key}={os.environ[key]}") in env
                   for key in ("SOOPR_SOCKET", "WAYLAND_DISPLAY")):
            return
        if owner(bus, CENTER) != center:
            return
        if owner(bus, "org.freedesktop.systemd1"):
            # Ask the manager to stop its own job, including its restart policy.
            ctl = ["systemctl", "--user"]
            main = subprocess.run([*ctl, "show", "-p", "MainPID", "--value", "swaync.service"],
                                  capture_output=True, text=True, timeout=2)
            if main.returncode == 0 and main.stdout.strip() == str(pid):
                subprocess.run([*ctl, "stop", "--no-block", "swaync.service"], check=True, timeout=2)
                poll = select.poll()
                poll.register(fd, select.POLLIN)
                poll.poll(1500)
                return
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        signal.pidfd_send_signal(fd, signal.SIGTERM)
        if not poll.poll(1500):
            signal.pidfd_send_signal(fd, signal.SIGKILL)
    finally:
        os.close(fd)


if __name__ == "__main__":
    if sys.argv[1:] not in (["start"], ["stop"]):
        sys.exit("Expected start or stop")
    try:
        session(Gio.bus_get_sync(Gio.BusType.SESSION), sys.argv[1] == "start")
    except ProcessLookupError:
        pass
    except (OSError, GLib.Error, subprocess.SubprocessError) as error:
        sys.exit(f"SwayNC session {sys.argv[1]} failed: {error}")
