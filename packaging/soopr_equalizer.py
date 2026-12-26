"""On-demand PipeWire filter chain. No monitor or Python service stays running."""
import fcntl
import json
import math
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time

FREQUENCIES = (31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000)
PRESETS = {
    "Flat": (0,) * 10,
    "Bass Boost": (6, 5, 4, 2, 0, 0, 0, 0, 0, 0),
    "Vocal": (-3, -2, -1, 0, 2, 3, 4, 2, 0, -1),
    "Rock": (4, 3, 1, -1, -2, 0, 2, 3, 4, 3),
    "Electronic": (5, 4, 1, 0, -2, -1, 1, 2, 4, 5),
    "Acoustic": (2, 2, 1, 0, 1, 2, 2, 1, 2, 1),
    "Treble Boost": (0, 0, 0, 0, 0, 1, 2, 3, 5, 6),
    "Custom": None,
}
SINK = "effect_input.soopr_eq"
OUTPUT = "effect_output.soopr_eq"
CONFIG = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "soopr/equalizer.json"
RUNTIME = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}")
CONF = RUNTIME / "soopr-eq.conf"
PID = RUNTIME / "soopr-eq.pid"
TARGET = RUNTIME / "soopr-eq.target"
_child = None


def gain(value):
    if type(value) not in (float, int) or not -math.inf < value < math.inf:
        return 0.
    return round(max(-12., min(12., value)) * 2) / 2


def normalize(data):
    if not isinstance(data, dict):
        data = {}
    name = data.get("preset", "Flat")
    if not isinstance(name, str) or name not in PRESETS:
        name = "Custom"
    bands = data.get("bands")
    if not isinstance(bands, (tuple, list)) or len(bands) != len(FREQUENCIES):
        bands = PRESETS[name] or PRESETS["Flat"]
    bands = list(map(gain, bands))
    if tuple(bands) != PRESETS[name]:
        name = "Custom"
    return dict(enabled=data.get("enabled") is True, preset=name,
                auto_preamp=data.get("auto_preamp") is not False, bands=bands)


def preset(state, name):
    return normalize(dict(state, preset=name, bands=PRESETS.get(name) or state["bands"]))


def load():
    try:
        return normalize(json.loads(CONFIG.read_text()))
    except (OSError, ValueError):
        return normalize({})


def save(state):
    CONFIG.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", dir=CONFIG.parent, delete=False) as tmp:
        try:
            json.dump(normalize(state), tmp, indent=2)
            tmp.close()
            os.replace(tmp.name, CONFIG)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def preamp_db(state):
    return -max(0., *state["bands"]) if state["auto_preamp"] else 0.


def controls(state):
    yield "preamp:Gain 1", f'{10 ** (preamp_db(state) / 20):.8f}'
    for i, db in enumerate(state["bands"]):
        yield f"band{i}:Gain", f"{db:.1f}"


def filter_config(state, target, levels=None):
    # Like sink-eq6.conf, replicate a mono graph for FL and FR. Explicitly
    # select mixer input 1 so its other seven ports never consume channels.
    values = dict(controls(state))
    nodes = ['{ type = builtin name = preamp label = mixer control = { "Gain 1" = '
             + values["preamp:Gain 1"] + ' } }']
    links = []
    previous = "preamp"
    for i, hz in enumerate(FREQUENCIES):
        name = f"band{i}"
        label = "bq_lowshelf" if i == 0 else "bq_highshelf" if hz == 16000 else "bq_peaking"
        nodes.append(f'{{ type = builtin name = {name} label = {label} control = '
                     f'{{ "Freq" = {hz}.0 "Q" = 1.0 "Gain" = {values[name + ":Gain"]} }} }}')
        links.append(f'{{ output = "{previous}:Out" input = "{name}:In" }}')
        previous = name
    return """context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-filter-chain
      args = {
        node.description = "Soopr Equalizer"
        media.name = "Soopr Equalizer"
        filter.graph = {
            nodes = [
                %s
            ]
            links = [
                %s
            ]
            inputs = [ "preamp:In 1" ]
            outputs = [ "band9:Out" ]
        }
        audio.channels = 2
        audio.position = [ FL FR ]
        capture.props = {
            node.name = "%s"
            media.class = Audio/Sink
            priority.session = 1
            state.restore-props = false
            node.param.Props = %s
        }
        playback.props = {
            node.name = "%s"
            node.passive = true
            state.restore-props = false
            state.restore-target = false
            target.object = %s
        }
      }
    }
]
""" % ("\n                ".join(nodes), "\n                ".join(links),
       SINK, level_props(levels or ((0., 0.), True)), OUTPUT, json.dumps(target))


def run(*args):
    return subprocess.run(args, timeout=3, capture_output=True, text=True, check=True).stdout


def props(obj):
    return obj.get("info", {}).get("props", {})


def find_sink(graph, name):
    return next((obj for obj in graph if props(obj).get("media.class") == "Audio/Sink"
                 and props(obj).get("node.name") == name), None)


def graph_dump():
    return json.loads(run("pw-dump"))


def hardware(graph, preferred=None):
    if preferred and preferred != SINK and (node := find_sink(graph, preferred)):
        return node
    for obj in graph:
        for item in obj.get("metadata", []):
            if item.get("key") == "default.audio.sink":
                value = item.get("value")
                if isinstance(value, dict) and value.get("name") != SINK:
                    if node := find_sink(graph, value.get("name")):
                        return node
    candidates = [obj for obj in graph if props(obj).get("media.class") == "Audio/Sink"
                  and props(obj).get("node.name") != SINK]
    if not candidates:
        raise RuntimeError("No audio output available")
    return max(candidates, key=lambda obj: int(props(obj).get("priority.session", 0)))


def live(node, state):
    params = " ".join(f'"{key}" {value}' for key, value in controls(state))
    run("pw-cli", "set-param", str(node["id"]), "Props", "{ params = [ " + params + " ] }")


def sink_levels(node):
    # Native Props are linear per-channel gains. wpctl prints just two
    # decimals in the perceptual (cube-root) scale, losing balance and detail.
    for values in node["info"].get("params", {}).get("Props", []):
        channels = values.get("channelVolumes")
        if channels and isinstance(values.get("mute"), bool):
            if not all(math.isfinite(v) and v >= 0 for v in channels):
                raise RuntimeError("Invalid sink volume")
            return tuple(channels), values["mute"]
    raise RuntimeError("Cannot read exact channel volumes and mute state from PipeWire")


def level_props(levels):
    channels, muted = levels
    return "{ mute = %s channelVolumes = [ %s ] }" % (
        str(muted).lower(), " ".join(str(v) for v in channels))


def match_channels(levels, count):
    channels, muted = levels
    if len(channels) == count:
        return levels
    # The filter is stereo, including for a mono endpoint.
    return tuple(channels[i % len(channels)] for i in range(count)), muted


def set_levels(node, levels):
    count = len(sink_levels(node)[0])
    expected = match_channels(levels, count)
    run("pw-cli", "set-param", str(node["id"]), "Props", level_props(expected))
    # A successful command can still precede device acknowledgement.
    for _ in range(10):
        current = find_sink(graph_dump(), props(node)["node.name"])
        if not current or props(current).get("object.serial") != props(node).get("object.serial"):
            break
        values, muted = sink_levels(current)
        if (muted == expected[1] and len(values) == count
                and all(math.isclose(a, b, abs_tol=1e-6) for a, b in zip(values, expected[0]))):
            return
        time.sleep(.015)
    raise RuntimeError("Audio output did not accept the requested volume and mute state")


def playback_links(graph, sink_id, *, ready=False):
    # A temporary absence of links is not proof that a stream has migrated.
    return {obj["info"]["output-node-id"] for obj in graph
            if obj.get("info", {}).get("input-node-id") == sink_id
            and (not ready or obj["info"].get("state") in (None, "active", "paused"))}


def migrate(graph, source, dest):
    pending = set()
    requested = set()
    for attempt in range(40):
        old = playback_links(graph, source["id"])
        new = playback_links(graph, dest["id"], ready=True)
        streams = {props(obj)["object.serial"]: obj for obj in graph
                   if props(obj).get("media.class") == "Stream/Output/Audio"
                   and props(obj).get("node.name") != OUTPUT}
        pending.intersection_update(streams)
        for serial, stream in streams.items():
            if stream["id"] in old:
                pending.add(serial)
                if serial not in requested and not props(stream).get("node.dont-move"):
                    try:
                        redirect(stream, dest)
                        requested.add(serial)
                    except subprocess.CalledProcessError:
                        pass  # Recheck for a stream that closed during the move.
            elif stream["id"] in new:
                pending.discard(serial)
        # The first snapshot predates set-default. Recheck even if it was
        # silent, since a new player could have linked during level transfer.
        if attempt and not pending:
            return
        if pending:
            time.sleep(.025)
        graph = graph_dump()
        endpoint = find_sink(graph, props(dest)["node.name"])
        if not endpoint or props(endpoint)["object.serial"] != props(dest)["object.serial"]:
            raise RuntimeError("Audio destination disappeared during migration")
    raise RuntimeError("Audio streams have not moved. Equalizer routing kept intact.")


def route(graph, source, dest, levels=None):
    levels = levels or sink_levels(source)
    set_levels(dest, levels)
    run("wpctl", "set-default", str(dest["id"]))
    migrate(graph, source, dest)
    if props(dest)["node.name"] == SINK:
        # Unity is safe only after the last direct stream has left hardware.
        set_levels(source, ((1., 1.), False))


def helper_fd():
    try:
        pid = int(PID.read_text())
        if pid <= 1:
            return None
        fd = os.pidfd_open(pid)
    except (OSError, ValueError, OverflowError):
        return None
    try:
        argv = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        if Path(os.fsdecode(argv[0])).name == "pipewire" and argv[1:] == [b"-c", os.fsencode(CONF)]:
            return fd
    except OSError:
        pass
    os.close(fd)
    return None


def helper_running():
    fd = helper_fd()
    if fd is None:
        return False
    os.close(fd)
    return True


def stop():
    global _child
    fd = helper_fd()
    if fd is not None:
        try:
            poll = select.poll()
            poll.register(fd, select.POLLIN)
            for sig in (signal.SIGTERM, signal.SIGKILL):
                signal.pidfd_send_signal(fd, sig)
                if poll.poll(600):
                    break
            else:
                raise RuntimeError("Equalizer helper did not exit")
        except ProcessLookupError:
            pass
        finally:
            os.close(fd)
    if _child is not None:
        # Even if publishing the PID failed, we still own this child handle.
        if _child.poll() is None:
            _child.terminate()
            try:
                _child.wait(timeout=.6)
            except subprocess.TimeoutExpired:
                _child.kill()
                _child.wait()
        _child = None
    for path in (PID, CONF, TARGET):
        path.unlink(missing_ok=True)


def disable():
    if TARGET.exists() or PID.exists() and helper_running():
        graph = graph_dump()
        target = hardware(graph, TARGET.read_text() if TARGET.exists() else None)
        if sink := find_sink(graph, SINK):
            route(graph, sink, target)
        else:
            run("wpctl", "set-default", str(target["id"]))
    # A timeout or failed level transfer must leave the live graph available.
    stop()


def enable(state, preferred=None):
    global _child
    graph = graph_dump()
    if helper_running():
        if sink := find_sink(graph, SINK):
            live(sink, state)
            return
        stop()
    if find_sink(graph, SINK):
        raise RuntimeError("Equalizer sink already exists without a matching helper")
    target = hardware(graph, preferred)
    name = props(target)["node.name"]
    levels = sink_levels(target)
    sink = None
    try:
        TARGET.write_text(name)
        CONF.write_text(filter_config(state, name, match_channels(levels, 2)))
        _child = subprocess.Popen(["pipewire", "-c", str(CONF)], start_new_session=True,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL)
        PID.write_text(str(_child.pid))
        for _ in range(40):
            time.sleep(.05)
            if _child.poll() is not None:
                break
            graph = graph_dump()
            if sink := find_sink(graph, SINK):
                route(graph, target, sink, levels)
                return
        raise RuntimeError("PipeWire could not register Soopr Equalizer")
    except Exception:
        if sink:
            # Preserve the original levels even if only some streams moved.
            route(graph_dump(), sink, target, levels)
            stop()
        else:
            try:
                run("wpctl", "set-default", str(target["id"]))
            finally:
                stop()
        raise


def apply(state):
    state = normalize(state)
    # Serialize Quick Settings, Settings and session restoration.
    with (RUNTIME / "soopr-eq.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if state["enabled"]:
            enable(state)
            try:
                save(state)
            except OSError:
                if not load()["enabled"]:
                    disable()
                raise
        else:
            disable()
            save(state)


def restore():
    for attempt in range(10):
        state = load()
        if not state["enabled"]:
            return
        try:
            apply(state)
            return
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
            if attempt == 9:
                raise
            time.sleep(.4)


AUDIO_ERRORS = (OSError, ValueError, RuntimeError, subprocess.SubprocessError)


def output_devices(graph):
    """Stable node names survive graph id reuse. Display the physical EQ target."""
    active = next((item["value"].get("name") for obj in graph for item in obj.get("metadata", [])
                   if item.get("key") == "default.audio.sink" and isinstance(item.get("value"), dict)), None)
    if active == SINK:
        playback = {obj["id"] for obj in graph if props(obj).get("node.name") == OUTPUT}
        targets = {obj["info"].get("input-node-id") for obj in graph
                   if obj.get("info", {}).get("output-node-id") in playback}
        active = next((props(obj).get("node.name") for obj in graph if obj.get("id") in targets), None)
        if not active and TARGET.exists():
            active = TARGET.read_text()
    devices = []
    for obj in graph:
        p = props(obj)
        name = p.get("node.name")
        if p.get("media.class") == "Audio/Sink" and name and name != SINK:
            devices.append((name, p.get("node.description") or p.get("node.nick") or name, active == name))
    return devices


def read_outputs():
    try:
        return output_devices(graph_dump())
    except AUDIO_ERRORS:
        return []


def move_streams(graph, dest):
    # PipeWire metadata reaches both native and pipewire-pulse streams.
    for obj in graph:
        p = props(obj)
        if (p.get("media.class") != "Stream/Output/Audio" or p.get("node.name") == OUTPUT
                or p.get("node.dont-move")):
            continue
        try:
            redirect(obj, dest)
        except subprocess.CalledProcessError:
            pass  # Stream disappeared between pw-dump and the metadata update.


def redirect(stream, dest):
    run("pw-metadata", "-n", "default", str(stream["id"]), "target.object",
        str(props(dest)["object.serial"]), "Spa:Id")


def select_output(name):
    with (RUNTIME / "soopr-eq.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        graph = graph_dump()
        target = find_sink(graph, name)
        if not target or name == SINK:
            raise RuntimeError("Audio output is no longer available")
        state = load()
        dest = target
        if state["enabled"]:
            sink = find_sink(graph, SINK)
            playback = next((o for o in graph if props(o).get("node.name") == OUTPUT
                             and props(o).get("media.class") == "Stream/Output/Audio"), None)
            if sink and playback and not props(playback).get("node.dont-move"):
                redirect(playback, target)
                TARGET.write_text(name)
                dest = sink
            else:
                # A filter started by an older release explicitly disallows moves.
                if helper_running():
                    disable()
                run("wpctl", "set-default", str(target["id"]))
                enable(state, name)
                graph = graph_dump()
                dest = find_sink(graph, SINK)
                if not dest:
                    raise RuntimeError("Equalizer output disappeared")
        # When filtering, applications must continue to feed the EQ sink.
        run("wpctl", "set-default", str(dest["id"]))
        move_streams(graph, dest)


def a2dp_profile(card):
    profiles = card.get("profiles", {})
    active = card.get("active_profile", "")
    available = [name for name, profile in profiles.items()
                 if name.startswith("a2dp-sink") and profile.get("available") not in (False, "no")]
    if active in available:
        return active
    return max(available, key=lambda name: profiles[name].get("priority", 0), default=None)


def bluetooth_cards():
    return [card for card in json.loads(run("pactl", "--format=json", "list", "cards"))
            if card["name"].startswith("bluez_card.")]


def bluetooth_output(mac):
    """BlueZ may report Connected before the card, profile or node exists."""
    address = mac.upper().replace(":", "_")
    if len(address) != 17 or not all(len(b) == 2 and all(c in "0123456789ABCDEF" for c in b)
                                     for b in address.split("_")):
        return False
    # Quick Settings and the system bus can report the same connection.
    with (RUNTIME / f"soopr-bt-{address}.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        card_name = "bluez_card." + address
        prefix = "bluez_output." + address
        seen = False
        deadline = time.monotonic() + 5
        for _ in range(25):
            if time.monotonic() >= deadline:
                break
            try:
                card = next((c for c in bluetooth_cards() if c["name"].upper() == card_name.upper()), None)
                if card:
                    seen = True
                    profile = a2dp_profile(card)
                    if profile and profile != card.get("active_profile"):
                        run("pactl", "set-card-profile", card["name"], profile)
                    elif profile:
                        for name, _, _ in output_devices(graph_dump()):
                            if name == prefix or name.startswith(prefix + "."):
                                select_output(name)
                                return True
            except FileNotFoundError as error:
                raise RuntimeError(f"Missing audio tool: {error.filename}") from error
            except AUDIO_ERRORS:
                pass  # PipeWire may still be registering the card or restarting.
            time.sleep(.2)
        if seen:
            raise RuntimeError("Bluetooth connected, but A2DP playback is unavailable")
        return False  # Keyboards and other non-audio devices have no card.


def session():
    # BlueZ can already be connected before WirePlumber publishes any cards.
    try:
        addresses = [card["name"].removeprefix("bluez_card.") for card in bluetooth_cards()]
        if not addresses:
            devices = run("bluetoothctl", "devices", "Connected")
            addresses = [parts[1] for line in devices.splitlines()
                         if len(parts := line.split()) >= 2 and parts[0] == "Device"]
        for address in addresses:
            if bluetooth_output(address):
                return
    except AUDIO_ERRORS as error:
        print(f"Bluetooth audio: {error}", file=sys.stderr)
    restore()


if __name__ == "__main__":
    if sys.argv[1:] == ["--restore"]:
        restore()
    elif sys.argv[1:] == ["--session"]:
        session()
    elif len(sys.argv) == 3 and sys.argv[1] == "--bluetooth":
        bluetooth_output(sys.argv[2])
