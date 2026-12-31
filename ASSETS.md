# Soopr asset inventory

## Original Plookies artwork

Copyright © Plookies. All rights reserved under the
[Soopr Brand & Asset Usage Policy](BRAND_POLICY.md). The following files
are cleared for distribution with Soopr under that policy.

| Repository path | Use |
| --- | --- |
| `assets/branding/soopr-mark-cyan.svg` | Soopr mark for light backgrounds |
| `assets/branding/soopr-mark-white.svg` | Soopr mark for dark backgrounds |
| `assets/branding/soopr-kitty.svg` | Soopr artwork for the Kitty shortcut |
| `assets/wallpaper/soopr-cyan-current-4k.png` | Cyan Current desktop and sign-in wallpaper |

There is no separate Nata mascot file in this version. The Kitty shortcut
artwork does not convey rights to Kitty's own branding.

## Documentation images

The six navigation buttons in `docs/images/nav-*.svg` link to the website
and project guides. The [brand policy](BRAND_POLICY.md) applies to the
Soopr mark wherever it appears.

The following screenshots show GTK apps from this checkout running in an
isolated session on an earlier build of `sooprwm` with the nested `winit`
backend. The session uses Cyan Current, cyan window borders, a simplified
Waybar panel and a hidden dock. The files and folders are examples.

| Repository path | View |
| --- | --- |
| `docs/images/floating.webp` | Settings and Files in floating mode |
| `docs/images/tiling.webp` | The same windows in Dwindle tiling |
| `docs/images/glaze.webp` | Appearance controls in Settings |
| `docs/images/workspaces.webp` | Workspace overrides in Settings |
| `docs/images/apps.webp` | Files and the Clock calendar |

The policy permits screenshots in documentation, reviews and tutorials.
Third-party elements retain their own terms.

## Software and generated visuals

`assets/branding/dock.json` contains the gear, document and package
symbols for Settings, Files and Soopy. These geometric UI definitions
are [Apache-2.0](LICENSE-APACHE) software data. This applies to the
definitions in this version only.

`crates/soopr-theme/src/logo.rs` generates the themed Soopr mark for Waybar.
The renderer is software. The policy covers the Soopr mark it displays.
The same distinction applies when the desktop scales or tints a bundled SVG.

The application templates in `assets/templates/` and the configuration in
`defaults/` are part of the software, subject to any third-party notices.
The name of an external font, application or icon theme in those files
does not transfer ownership of that resource.

## Palettes and external resources

See [third-party notices](THIRD-PARTY-NOTICES.md) for the palettes used by
the following presets. Plookies makes no ownership claim over upstream
material.

| Repository path | Palette |
| --- | --- |
| `assets/themes/catppuccin-latte.toml` | Catppuccin Latte |
| `assets/themes/catppuccin-mocha.toml` | Catppuccin Mocha |
| `assets/themes/rose-pine.toml` | Rosé Pine |
| `assets/themes/gruvbox-material.toml` | Gruvbox Material |
| `assets/themes/tokyo-night.toml` | Tokyo Night |

Optional Catppuccin cursor artwork comes from upstream. System icons and
fonts come from installed packages. Neither is bundled here. Send licensing
questions to [hi@plooki.es](mailto:hi@plooki.es).
