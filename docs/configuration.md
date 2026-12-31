# Configuration

The main file is `$XDG_CONFIG_HOME/soopr/soopr.toml`, usually
`~/.config/soopr/soopr.toml`. The compositor seeds missing defaults at first
start. Run `sooprctl init` to fill in missing files. Use
`sooprctl init --update-configs` to refresh managed defaults with backups.
Review existing customizations before refreshing.

## Windows and workspaces

Windows float by default. Drag a window to an edge or corner to snap it.
Open **Settings → Workspaces** to change the default layout or override
one workspace. Super + W changes only the focused window.

![Settings with workspace 1 tiled and workspace 2 following the floating default](images/workspaces.webp)

The screenshot shows this checkout’s Settings app on an earlier nested
compositor build. See [capture details](../ASSETS.md#documentation-images).

From inside Soopr, try tiling on the current workspace and then restore
the default.

```sh
sooprctl dispatch set-workspace-mode active tiling
sooprctl dispatch set-workspace-mode active default
```

Super + 1 through 0 switches workspaces. Add Shift to move the focused
window and follow it, or Alt to send it without switching. Super + Ctrl + S
sends a window to the scratchpad. Super + S brings the scratchpad back.
Super + N opens the notification center when SwayNC is installed.

## Editing the desktop

Start with the [shipped configuration](../defaults/soopr.toml). Edit the
existing sections in place. This example starts workspaces in tiling mode,
moves the panel to the left and uses a 24-hour clock.

```toml
[workspace]
default_mode = "tiling"

[appearance]
bar_position = "left"

[clock]
use_24h = true
```

Put `include = ["local.toml"]` above the first section to load another file.
Relative paths start at the including file. Includes load in order, then the
including file overrides scalar settings. Arrays of tables such as
`[[window_rule]]` append. Cycles and nesting deeper than four levels fail
validation.

The compositor watches the files' parent directories, so a save by rename
also triggers reload. A failed live reload leaves the last working settings
active. Use Super + Shift + R or `sooprctl reload` to retry.

From a terminal in the session, inspect the current state or change a setting.

```sh
sooprctl --json monitors
sooprctl workspace-modes
sooprctl clients
sooprctl config set general.gaps_in 8.0 --persist
```

Omit `--persist` for a runtime change. Settings → Keyboard Shortcuts shows
the compiled bindings. Edit `[[bind]]` entries in the file to change them.

## Dynamic Glaze

In **Settings → Appearance**, choose Glass, Frosted or Solid. Surface
Opacity accepts 25–100%. **Auto** follows the style and preset. Glass
starts at 55%. In the existing `[theme]` section, set
`surface_style = "glass"` and `surface_opacity = 0.55` to pin that value.
Remove the opacity override to return to automatic selection.

## Wallpapers and sign-in

Use Super + Ctrl + W to open the wallpaper picker. Super + Shift + W cycles
available wallpapers. Run `sooprtheme presets` to list themes and
`sooprctl theme set catppuccin-mocha` to apply one. User themes and
wallpapers go in `themes/` and `wallpapers/` beside `soopr.toml`. Generated
theme files live in `$XDG_CACHE_HOME/soopr/theme/`, usually
`~/.cache/soopr/theme/`. Regeneration replaces edits there.

Under `[theme]`, `wallpaper_colors` selects `"static"`, `"adaptive"` or
experimental `"live"` sampling. Static keeps the palette fixed while moving
media continues to play. `wallpaper_speed` accepts 0.1, 0.25, 0.5, 1.0, 1.5,
2.0, 4.0 or 8.0. Video decoding uses FFmpeg without audio.

The greeter reads `/etc/soopr/greeter.toml`. Its top-level `wallpaper` must
be readable by the greeter account. The default surface opacity is 0.55.
Sign-in wallpaper sharing is off by default. Enabling it on the designated
account makes a cached copy visible before login. Choose an image you are
comfortable showing to everyone who can see the machine.

## Portable applications

Files and Launcher can run an executable from its own directory. If a
sibling `chrome-sandbox` is not owned by root or lacks mode `04755`, the
runner can pass `--no-sandbox`. This disables Chromium sandboxing for that
application. Use only trusted bundles and content.
