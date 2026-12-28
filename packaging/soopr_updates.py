"""Worker-side Pacman terminal capture and phase-local progress for Settings."""
import codecs
from contextlib import suppress
import errno
import os
import re
import select
import subprocess
import tempfile
import termios
from threading import Lock

# Pacman's C locale. Never interpret arbitrary hook text or a mirror's
# individual download bar as the progress of the whole transaction.
PHASES = {
    "synchronizing package databases": "Synchronizing package databases",
    "starting full system upgrade": "Preparing system update",
    "retrieving packages": "Downloading packages",
    "checking keys in keyring": "Checking keys in keyring",
    "checking keyring": "Checking keys in keyring",
    "checking package integrity": "Verifying package integrity",
    "loading package files": "Loading package files",
    "checking for file conflicts": "Checking for file conflicts",
    "checking available disk space": "Checking available disk space",
    "running pre-transaction hooks": "Running pre-transaction hooks",
    "processing package changes": "Updating system",
    "running post-transaction hooks": "Running post-transaction hooks",
}
CSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
COUNT = re.compile(r"\(\s*(\d{1,9})/\s*(\d{1,9})\)\s+(.+)")
PERCENT = re.compile(r"\]\s*(\d{1,3})%$")


class Transaction:
    """One writer. GTK consumes only the latest state and a bounded log tail."""
    def __init__(self):
        self.phase = "Preparing system update"
        self.percent = None
        self.partial = ""
        self.hook_failed = False
        self.lock = Lock()
        self.pending = ""
        self.latest = (self.phase, None)
        self.log_path = None

    def record(self, line):
        name = line.removeprefix("::").strip().lower().rstrip(".")
        if name in PHASES:
            self.phase, self.percent = PHASES[name], None
            return
        if "hooks" in self.phase:
            if line.startswith("error: command failed to execute correctly"):
                self.hook_failed = True
            # Hook numbers announce the start, never the end, of a hook.
            if match := COUNT.fullmatch(line):
                i, n = map(int, match.group(1, 2))
                self.percent = (i - 1) * 100 // n if 1 <= i <= n else None
            return
        bar = PERCENT.search(line)
        pct = int(bar[1]) if bar and int(bar[1]) <= 100 else None
        if self.phase == "Downloading packages":
            # Total (done/files) is Pacman's aggregate byte bar, including
            # parallel transfers. The file count is NOT a byte denominator.
            if re.match(r"^Total\s+\(", line):
                total = COUNT.fullmatch(line[5:].lstrip())
                valid = total and 0 <= int(total[1]) <= int(total[2]) and int(total[2]) > 0
                self.percent = min(pct, 99) if valid and pct is not None else None
            elif re.search(r"retrying|failed retrieving|restarting", name):
                self.percent = None
        if not (match := COUNT.fullmatch(line)):
            return
        i, n = map(int, match.group(1, 2))
        action = match[3].partition("[")[0].strip().lower()
        if action.startswith(("upgrading ", "installing ", "reinstalling ", "removing ", "downgrading ")):
            self.phase = "Updating system"
            # Completed packages plus the current package's own progress.
            self.percent = min(99, ((i - 1) * 100 + (pct or 0)) // n) if 1 <= i <= n else None
        elif action in PHASES:
            self.phase = PHASES[action]
            # Validation callbacks already report a phase-wide percentage.
            self.percent = min(99, pct) if pct is not None and 1 <= i <= n else None

    def feed(self, text, final=False):
        lines = re.split(r"[\r\n]", self.partial + text)
        self.partial = "" if final else lines.pop()
        # Bound malformed, unterminated records too.
        # A progress repaint can finish with '%' and no newline until
        # the next event. Publish it now, even when the transfer stalls.
        if len(self.partial) > 16384 or PERCENT.search(CSI.sub("", self.partial).rstrip()):
            lines.append(self.partial)
            self.partial = ""
        clean = []
        for raw in lines:
            line = CSI.sub("", raw).replace("\0", "")
            if line.strip():
                self.record(line.strip())
                clean.append(line + "\n")
        with self.lock:
            self.latest = self.phase, self.percent
            self.pending = (self.pending + "".join(clean))[-112000:]

    def drain(self):
        with self.lock:
            tail, self.pending = self.pending, ""
            return *self.latest, tail


def open_log(directory, transaction):
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    log = tempfile.NamedTemporaryFile(dir=directory, delete=False, buffering=0)
    path = directory / "last-update.log"
    try:
        os.replace(log.name, path)
    except OSError:
        with suppress(OSError):
            log.close()
        with suppress(OSError):
            os.unlink(log.name)
        raise
    transaction.log_path = path
    return log


def capture(command, password, env, transaction, directory):
    """Keep sudo -S on its private pipe. Only output gets a terminal so
    Pacman emits progress. Never give the child a controlling terminal."""
    master, slave = os.openpty()
    try:
        termios.tcsetwinsize(slave, (40, 160))
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=slave,
                              stderr=subprocess.STDOUT, env=env) as process:
            os.close(slave)
            slave = None
            try:
                if password:
                    process.stdin.write(password)
                process.stdin.close()
            except BrokenPipeError:
                pass
            password = None
            decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
            diagnostic = ""
            # Keep complete terminal output separately from the GTK tail.
            # Logging failures must never interrupt a running upgrade.
            log = None
            with suppress(OSError):
                log = open_log(directory, transaction)
            try:
                while True:
                    if not select.select([master], [], [], 0.25)[0]:
                        if process.poll() is not None:
                            break
                        continue
                    try:
                        chunk = os.read(master, 16384)
                    except OSError as error:
                        if error.errno == errno.EIO:  # last slave closed on Linux
                            break
                        raise
                    if not chunk:
                        break
                    if log:
                        try:
                            if log.write(chunk) != len(chunk):
                                raise OSError("Incomplete update log")
                        except OSError:
                            transaction.log_path = None
                            with suppress(OSError):
                                log.close()
                            log = None
                    text = decoder.decode(chunk)
                    diagnostic = (diagnostic + text)[-4096:]
                    transaction.feed(text)
                transaction.feed(decoder.decode(b"", final=True), final=True)
                return process.wait(), diagnostic
            finally:
                if log:
                    with suppress(OSError):
                        log.close()
    finally:
        if slave is not None:
            os.close(slave)
        os.close(master)
