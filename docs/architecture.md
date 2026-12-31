# Architecture

`sooprwm` owns the Wayland display, input focus and window state. Smithay
implements the protocol and backend primitives. A calloop event loop
coordinates clients, input, rendering and control requests. The same window
management code runs on both backends.

- `tty` uses libseat, udev, libinput and DRM/KMS. The code in
  [backend/tty](../bins/sooprwm/src/backend/tty/) handles output changes,
  scanout and sleep transitions.
- `winit` runs inside another graphical session. It is useful for testing
  layout and protocol handling. It cannot establish how hardware scanout,
  hotplug or virtual terminal switching behave.

## From login to the desktop

greetd runs [soopr-greeter-session](../packaging/soopr-greeter-session)
on VT1. Its restricted `sooprwm --greeter` instance launches the GTK greeter.
The greeter exchanges authentication messages with greetd and exits on
handoff. [start-soopr](../packaging/start-soopr) prepares the user's environment,
selects the binaries and starts a new TTY compositor.

After the compositor binds its display, session helpers can connect using
`WAYLAND_DISPLAY` and `SOOPR_SOCKET`. The default startup list includes
Waybar, wallpaper services and SwayNC. In a managed session, notification
startup checks D-Bus ownership to avoid duplicate centers.

The session lock uses `ext-session-lock-v1`. The compositor keeps the locked
scene isolated while a separate client handles PAM. Loss of the client must
leave the screen covered. See [session handling](../bins/sooprwm/src/protocols/session.rs)
and the [authentication helper](../packaging/soopr_auth.py).

## Source layout

| Component | Responsibility |
| --- | --- |
| [sooprwm](../bins/sooprwm/) | Wayland protocols, input, rendering, window management and the IPC server. |
| [soopr-core](../crates/soopr-core/) | Geometry, layout, animation and matching rules. No Wayland or Smithay dependencies. |
| [soopr-config](../crates/soopr-config/) | Defaults, includes, validation, compiled bindings, file watching and format-preserving edits. |
| [soopr-ipc](../crates/soopr-ipc/) | Serialized requests, replies, events and theme data shared by the three programs. |
| [soopr-theme](../crates/soopr-theme/) | Palette extraction, contrast calculations, template rendering and application integration. |
| [sooprctl](../bins/sooprctl/) | Session queries, actions, configuration updates and event subscriptions. |
| [sooprtheme](../bins/sooprtheme/) | Theme daemon and CLI. Decodes media and publishes rendered styles and compositor colors. |
| [packaging](../packaging/) | GTK applications, session scripts, service definitions, privileged helpers and their Python tests. |

## Colors and surfaces

[sooprtheme](../bins/sooprtheme/) turns a preset or wallpaper into a
palette. The [theme library](../crates/soopr-theme/) renders application
styles from [templates](../assets/templates/). GTK apps load the generated
CSS through [soopr_ui.py](../packaging/soopr_ui.py). The compositor handles
blur and window rules separately. If colors look right but a window lacks
blur, check the app ID and the matching `[[window_rule]]` first.

## Control and events

`sooprctl` talks to the [IPC server](../bins/sooprwm/src/ipc_server.rs)
over a per-instance Unix socket. Each message is a single JSON object
terminated by a newline. A normal command gets one reply. `sooprctl events`
subscribes to a stream beginning with initial state. Use `--socket` to
select a specific compositor when running more than one.

The socket is private to the session user. The server limits requests to
64 KiB per line and admits up to 64 clients. Each outgoing queue has
limits of 256 messages and 1 MiB to bound the cost of slow readers.

`sooprctl sysmon history --json` returns up to 300 one-second samples,
oldest first. The history is in memory and starts over on restart. Timestamps
are Unix milliseconds. Rates use elapsed monotonic time. Missing readings
are `null`.
