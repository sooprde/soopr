"""Read the opt-in wallpaper without accessing any user's home directory."""
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import tempfile
import threading

from soopr_ui import Gdk, GLib

CACHE = Path("/var/lib/soopr-signin")
OWNER = Path("/etc/soopr/signin-owner")
PLAYER = Path(__file__).resolve().with_name("sooprtheme")
LIMIT = 128 << 20
MOTION = {"mp4", "mov", "mkv", "webm", "gif", "png", "apng", "webp"}


def open_cache():
    directory = CACHE.lstat()
    if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != 0
            or directory.st_mode & 0o2007 != 0o2000 or os.geteuid() == 0):
        raise ValueError("Unsafe cache")
    owner = int(OWNER.read_text().strip())
    fd = os.open(CACHE / "current", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    info = os.fstat(fd)
    if (owner < 1000 or info.st_uid != owner or info.st_gid != directory.st_gid
            or not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
            or stat.S_IMODE(info.st_mode) != 0o640 or info.st_size > LIMIT + (32 << 20)):
        os.close(fd)
        raise ValueError("Invalid cache file")
    return os.fdopen(fd, "rb")


def read_poster(file):
    magic, width, height, speed, scale, kind, stamp = file.readline(160).decode("ascii").split()
    if len(stamp) != 64 or not all(c in "0123456789abcdef" for c in stamp):
        raise ValueError("Invalid cache revision")
    w, h, speed, scale = int(width), int(height), float(speed), float(scale)
    if (magic != "SOOPR1" or not 0 < w <= 3840 or not 0 < h <= 2160
            or speed not in (.1, .25, .5, 1, 1.5, 2, 4, 8)
            or scale not in (0, .25, .5, 1, 1.5, 2, 4, 8)
            or kind not in MOTION | {"still"}):
        raise ValueError("Invalid cache header")
    data = file.read(w*h*4)
    if len(data) != w*h*4:
        raise ValueError("Truncated poster")
    return w, h, data, speed, scale, kind


class Wallpaper:
    """One decoder shared across monitors, with at most one pending GTK frame."""
    def __init__(self, pictures):
        self.pictures = pictures
        self.scale = 1.
        self.stop = threading.Event()
        self.consumed = threading.Event()
        self.process = None
        self.guard = threading.Lock()
        self.worker = threading.Thread(target=self.load, daemon=True)
        self.worker.start()

    def present(self, width, height, data, fmt, scale):
        try:
            if not self.stop.is_set():
                self.scale = scale
                texture = Gdk.MemoryTexture.new(width, height, fmt, GLib.Bytes.new(data), width*4)
                for picture in self.pictures:
                    picture.set_paintable(texture)
        finally:
            if self.pictures and self.pictures[0].get_mapped():
                # Backpressure follows the display refresh. Never queue a
                # sequence of textures while the Wayland surface is stalled.
                self.pictures[0].add_tick_callback(lambda *_: self.consumed.set() or False)
            else:
                self.consumed.set()

    def frame(self, w, h, data, fmt, scale):
        if self.stop.is_set() or len(data) != w*h*4:
            return False
        self.consumed.clear()
        GLib.idle_add(self.present, w, h, data, fmt, scale)
        return self.consumed.wait(3) and not self.stop.is_set()

    def load(self):
        try:
            with open_cache() as file:
                w, h, data, speed, scale, kind = read_poster(file)
                if not self.frame(w, h, data, Gdk.MemoryFormat.R8G8B8A8, scale) or kind == "still":
                    return
                del data
                with tempfile.TemporaryDirectory(dir=os.environ["XDG_RUNTIME_DIR"]) as folder:
                    path = Path(folder) / ("media." + kind)
                    with path.open("xb") as target:
                        while chunk := file.read(1 << 20):
                            if self.stop.is_set() or target.tell() + len(chunk) > LIMIT:
                                return
                            target.write(chunk)
                    self.play(path, speed, scale)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            pass  # The configured image or last good poster stays visible.
        finally:
            self.terminate()

    def play(self, path, speed, scale):
        # No session socket, audio server, Wayland socket or user environment.
        with self.guard:
            if self.stop.is_set():
                return
            self.process = subprocess.Popen(
                ["/usr/bin/setpriv", "--pdeathsig", "KILL", "--", "/usr/bin/prlimit",
                 "--as=1610612736", "--core=0", "--", PLAYER, "signin-frames", path, str(speed)],
                start_new_session=True,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env={"PATH": "/usr/bin", "LANG": "C.UTF-8"})
            stream = self.process.stdout
        with stream:
            w, h = map(int, stream.readline(32).split())
            if min(w, h) < 1 or max(w, h) > 8192 or w*h > 4096*2160:
                return
            while not self.stop.is_set():
                if not self.frame(w, h, stream.read(w*h*4), Gdk.MemoryFormat.B8G8R8A8, scale):
                    break

    def terminate(self):
        with self.guard:
            if self.process:
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                self.process.wait()
                self.process = None

    def close(self):
        self.stop.set()
        self.consumed.set()
        self.terminate()
        self.worker.join(.25)
