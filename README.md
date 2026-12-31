# SooprDE

SooprDE is a Wayland desktop for Arch Linux. Its Rust compositor, `sooprwm`,
starts with floating windows. Each workspace can switch to a tiling layout
that splits the available space between windows.

The desktop includes a dock, launcher, file manager, settings, system monitor
and login screen. `sooprctl` exposes the running session to scripts.
`sooprtheme` applies colors and wallpapers across the compositor and desktop
applications.

**0.1.0 is unreleased.** Login, locking and resume still need testing on
physical machines. See the [release checklist](docs/roadmap.md).

## Getting started

To try the compositor in a window, follow the [nested session guide](docs/development.md).
To preview a system installation from the checkout, run

```sh
./install.sh --non-interactive --source --dry-run
```

**Every installation profile configures greetd for the next boot.** Read
[Installation](docs/installation.md) before installing on a working machine.
It covers login, networking, package permissions and staging.

## Using the desktop

| Shortcut | Action |
| --- | --- |
| Super + Space | Open the launcher |
| Super + Enter | Open a terminal |
| Super + E | Open Files |
| Super + comma | Open Settings |
| Super + W | Toggle floating for the focused window |
| Super + 1 through 0 | Switch to workspace 1 through 10 |
| Super + N | Open the notification center |
| Super + L | Lock the session |

Run `sooprctl shortcuts` to see active bindings. [Configuration](docs/configuration.md)
covers custom settings, theme changes and live commands.

For the code layout and test workflow, see [Architecture](docs/architecture.md)
and [Contributing](CONTRIBUTING.md). [Changes](CHANGELOG.md) records release scope
and how to read the early history.

## Names and licensing

Use **SooprDE** for the project and **Soopr** for the desktop name shown in
the interface. Keep `soopr` in command names, desktop IDs and configuration
paths. The marks in [assets/branding](assets/branding/) are used by the
desktop and installer. Identify downstream builds clearly.

Copyright © Plookies. Original Soopr software, including the Rust programs,
Python tools, session scripts and configuration, is licensed under the
[Apache License 2.0](LICENSE-APACHE). Earlier versions declared
`MIT OR Apache-2.0`. Existing grants remain in effect for material
received under those terms. The [MIT text](LICENSE-MIT) is retained for
those versions.

The listed Plookies artwork is **All Rights Reserved** under the
[Soopr Brand & Asset Usage Policy](BRAND_POLICY.md). Check the
[asset inventory](ASSETS.md) and [third-party notices](THIRD-PARTY-NOTICES.md)
when packaging or redistributing Soopr.

[Soopr](https://soopr.plooki.es) · [Plookies](https://plooki.es) ·
[Source](https://github.com/sooprde/soopr) · [Contact](https://soopr.plooki.es/contact) ·
[hi@plooki.es](mailto:hi@plooki.es)
