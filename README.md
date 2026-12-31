<p align="center">
  <a href="https://soopr.plooki.es"><img src="docs/images/nav-website.svg" height="38" alt="Website"></a>
  <a href="#install"><img src="docs/images/nav-install.svg" height="38" alt="Install"></a>
  <a href="#features"><img src="docs/images/nav-features.svg" height="38" alt="Features"></a>
  <a href="docs/README.md"><img src="docs/images/nav-docs.svg" height="38" alt="Documentation"></a>
  <a href="docs/roadmap.md"><img src="docs/images/nav-roadmap.svg" height="38" alt="Roadmap"></a>
  <a href="CONTRIBUTING.md"><img src="docs/images/nav-contribute.svg" height="38" alt="Contribute"></a>
</p>

**Soopr** is a Wayland desktop for Arch Linux. Windows float by default.
Turn on tiling per workspace or press <kbd>Super</kbd> + <kbd>W</kbd> to
switch just one window.

[![Floating windows with Files overlapping Settings on Cyan Current](docs/images/floating.webp)](docs/images/floating.webp)

[![The same windows side by side in Dwindle tiling](docs/images/tiling.webp)](docs/images/tiling.webp)

These screenshots show the current GTK apps on an earlier nested build of
`sooprwm`, with the dock hidden. [Capture details](ASSETS.md#documentation-images)

## Features

**Workspaces.** Soopr’s Rust compositor, `sooprwm`, gives you ten workspaces
and a scratchpad. Snap windows to edges and corners, or let Dwindle split
the space as you open apps.

**Dynamic Glaze.** Choose Glass, Frosted or Solid in Settings. Adjust the
opacity or let the preset decide. `sooprtheme` can pick accent colors from
your wallpaper.

<p align="center">
  <a href="docs/images/glaze.webp"><img src="docs/images/glaze.webp" width="640" alt="Glass at 55% opacity with Cyan Current visible through Settings"></a>
</p>

**Native apps.** Open Files with Super + E or check the calendar from the
panel. Launcher finds apps, System Monitor tracks resource use and Soopy
manages Arch packages.

<p align="center">
  <a href="docs/images/apps.webp"><img src="docs/images/apps.webp" width="640" alt="Soopr Files in grid view with the Clock calendar open"></a>
</p>

## Install

**[v0.1.0 · Desktop Foundation](CHANGELOG.md) is unreleased.** No prebuilt
download is available yet. Build from source on **Arch Linux x86-64**.
For a full session, use systemd and a graphics driver with DRM/KMS, GBM
and EGL/OpenGL ES support.
[Hardware and build requirements](docs/installation.md#requirements)

> [!WARNING]
> Every live install profile sets up **greetd** for the next boot on systemd
> and disables conflicting display managers. The recommended profile can
> change networking and lets active local `wheel` users manage packages
> through Soopy without a password prompt. Keep a recovery console available.

To try Soopr without changing your login manager, [run it in a window](docs/development.md#run-a-nested-compositor).

**1. Get the source and preview the changes.** If you already use rustup
with stable Rust, omit the `rust` package.

```sh
sudo pacman -S --needed git base-devel rust clang pkgconf
git clone https://github.com/sooprde/soopr.git
cd soopr
./install.sh --non-interactive --source --profile recommended --dry-run
```

**2. Read the [installation and recovery guide](docs/installation.md).**
Then run the installer as your regular user and select **Build from Source**.

```sh
./install.sh --source --profile recommended
```

## Keyboard shortcuts

| Keys | Action |
| --- | --- |
| Super + Space | Launcher |
| Super + Enter | Terminal |
| Super + E | Files |
| Super + comma | Settings |
| Super + 1…0 | Switch workspace |
| Super + S | Scratchpad |
| Super + Ctrl + W | Wallpaper picker |
| Super + L | Lock |

Run `sooprctl shortcuts` to see all bindings. Edit
`~/.config/soopr/soopr.toml` and save to reload.

[Configuration](docs/configuration.md) · [Architecture](docs/architecture.md) ·
[Development](docs/development.md) · [Release notes](CHANGELOG.md)

## Credits and licensing

Built by [Plookies](https://plooki.es) with [Smithay](https://github.com/Smithay/smithay),
[calloop](https://github.com/Smithay/calloop), [GTK 4](https://www.gtk.org/)
and [Waybar](https://github.com/Alexays/Waybar).

Copyright © Plookies. Original Soopr software is licensed under
[Apache-2.0](LICENSE-APACHE). Earlier [MIT](LICENSE-MIT) and Apache grants
remain in effect. Plookies reserves all rights to the [listed artwork](ASSETS.md)
subject to the [Soopr Brand & Asset Usage Policy](BRAND_POLICY.md).
[Third-party notices](THIRD-PARTY-NOTICES.md) cover external materials.

[Source](https://github.com/sooprde/soopr) · [Contact](https://soopr.plooki.es/contact) ·
[hi@plooki.es](mailto:hi@plooki.es)
