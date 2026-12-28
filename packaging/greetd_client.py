"""Standard-library greetd IPC and system-only login catalogs."""
import configparser
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import sys
import time
import struct

LENGTH = struct.Struct("=I")
MAX_FRAME = 1024 * 1024


class GreetdClient:
    def __init__(self, path=None, timeout=60):
        self.path = path or os.environ.get("GREETD_SOCK")
        self.timeout = timeout
        self.sock = None

    def close(self):
        if self.sock:
            self.sock.close()
            self.sock = None

    def _read(self, size):
        data = bytearray()
        while len(data) < size:
            part = self.sock.recv(size - len(data))
            if not part:
                raise ConnectionError("greetd closed the connection")
            data.extend(part)
        return data

    def _request(self, kind, **fields):
        if not self.path:
            raise ConnectionError("GREETD_SOCK is unset")
        try:
            if not self.sock:
                self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                self.sock.settimeout(self.timeout)
                self.sock.connect(self.path)
            data = json.dumps(dict(type=kind, **fields), ensure_ascii=False).encode()
            self.sock.sendall(LENGTH.pack(len(data)) + data)
            size, = LENGTH.unpack(self._read(LENGTH.size))
            if not 0 < size <= MAX_FRAME:
                raise ValueError("Invalid greetd frame size")
            reply = json.loads(self._read(size).decode("utf-8"))
            if not isinstance(reply, dict) or reply.get("type") not in ("auth_message", "error", "success"):
                raise ValueError("Unexpected greetd response")
            for field in ("description", "auth_message", "auth_message_type"):
                if field in reply and not isinstance(reply[field], str):
                    raise ValueError("Invalid greetd message")
            return reply
        except (OSError, ValueError):
            self.close()
            raise

    def create_session(self, username):
        return self._request("create_session", username=username)

    def post_auth_message_response(self, response):
        return self._request("post_auth_message_response", response=response)

    def start_session(self, cmd, env):
        print(f"greetd authenticated, requesting session mono_us={time.monotonic_ns() // 1000}", file=sys.stderr)
        return self._request("start_session", cmd=cmd, env=env)

    def cancel_session(self):
        # A failed authentication may already have been canceled by greetd.
        if self.sock:
            self.sock.settimeout(min(self.timeout, 3))
        try:
            return self._request("cancel_session")
        finally:
            if self.sock:
                self.sock.settimeout(self.timeout)


class PreviewClient:
    def create_session(self, username):
        return dict(type="auth_message", auth_message_type="secret", auth_message="Password")

    def post_auth_message_response(self, response):
        if response == "soopr":
            return dict(type="success")
        return dict(type="error", error_type="auth_error", description="Incorrect password")

    def start_session(self, cmd, env):
        return dict(type="success")

    def cancel_session(self):
        return dict(type="success")

    def close(self):
        pass


class Conversation:
    """One in-flight request at a time. Return control to GTK for each new prompt."""
    def __init__(self, client):
        self.client = client
        self.pending = False

    def cancel(self):
        self.pending = False
        try:
            self.client.cancel_session()
        except (OSError, ValueError):
            self.client.close()

    def submit(self, username, answer, session, notify):
        try:
            if self.pending:
                reply = self.client.post_auth_message_response(answer)
                answer = None
            else:
                reply = self.client.create_session(username)
            self.pending = False
            while reply["type"] == "auth_message":
                kind = reply.get("auth_message_type")
                text = reply.get("auth_message", "")
                if kind in ("info", "error"):
                    notify(kind, text)
                    response = None
                elif kind == "secret" and answer is not None:
                    response, answer = answer, None
                elif kind in ("secret", "visible"):
                    self.pending = True
                    return kind, text
                else:
                    self.cancel()
                    return "error", "Unsupported authentication prompt"
                reply = self.client.post_auth_message_response(response)
            if reply["type"] == "success":
                reply = self.client.start_session(session.cmd, session.env)
                if reply["type"] == "success":
                    self.client.close()
                    return "success", ""
            self.cancel()
            return "error", reply.get("description") or "Login failed. Try again."
        except (OSError, ValueError):
            self.pending = False
            self.client.close()
            return "error", "Cannot contact greetd. Try again."


def human_users(passwd=Path("/etc/passwd")):
    try:
        lines = passwd.read_text().splitlines()
    except (OSError, UnicodeError):
        return []
    users = {}
    for line in lines:
        fields = line.split(":")
        if len(fields) != 7:
            continue
        name, _, uid, _, _, _, shell = fields
        if (name and uid.isdecimal() and 1000 <= int(uid) <= 60000
                and os.path.isabs(shell) and Path(shell).name not in ("false", "nologin")
                and os.access(shell, os.X_OK) and Path(shell).is_file()):
            users[name] = int(uid)
    return sorted(users, key=lambda name: (users[name], name.casefold()))


@dataclass(frozen=True)
class Session:
    name: str
    cmd: tuple
    env: tuple


SOOPR_SESSION = Session("soopr", ("start-soopr",), ("XDG_SESSION_TYPE=wayland", "XDG_CURRENT_DESKTOP=soopr"))


def sessions(wayland=Path("/usr/share/wayland-sessions"), x11=Path("/usr/share/xsessions")):
    result = [SOOPR_SESSION]
    for root, kind in ((wayland, "wayland"), (x11, "x11")):
        for path in sorted(root.glob("*.desktop")):
            parser = configparser.ConfigParser(interpolation=None)
            try:
                parser.read_string(path.read_text())
                entry = parser["Desktop Entry"]
                if (entry.getboolean("Hidden", False) or entry.getboolean("NoDisplay", False)
                        or (entry.get("TryExec") and not shutil.which(entry["TryExec"]))):
                    continue
                cmd = tuple(arg.replace("%%", "%") for arg in shlex.split(entry["Exec"])
                            if arg not in ("%f", "%F", "%u", "%U", "%i", "%c", "%k"))
                if not cmd or not cmd[0] or Path(cmd[0]).name == "start-soopr":
                    continue
                name = entry["Name"]
                if kind == "x11":
                    cmd = ("startx", shutil.which(cmd[0]) or cmd[0], *cmd[1:], "--", "vt1")
                    name += " (X11)"
                desktop = entry.get("DesktopNames", path.stem).strip(";").replace(";", ":")
                result.append(Session(name, cmd, (f"XDG_SESSION_TYPE={kind}", f"XDG_CURRENT_DESKTOP={desktop}")))
            except (KeyError, ValueError, OSError, configparser.Error):
                continue
    return result
