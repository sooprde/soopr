# Changelog

## Unreleased · 0.1.0

The first public version brings together the following components.

- A Wayland compositor with floating and tiled workspaces, window rules,
  a dock, screen capture and a nested backend for development.
- A session controller, live TOML configuration and a theme service for
  still and moving wallpapers.
- Files, Settings, Launcher, Monitor, Soopy and a file chooser portal.
- An Arch Linux installer, greetd login session and PAM-backed screen lock.

### Release preparation

- Pointed the greeter and installer preview at the bundled Cyan Current
  wallpaper. Older installations can still use the previous fallback.
- Fixed `install.sh --help` so it prints the bootstrap command without
  executing it or changing the user's configuration.
- Aligned project links and limited the catalog to bundled Files. The
  desktop and launcher now share gear, document and package symbols.
- Adopted Apache-2.0 for original software and a separate policy for
  Plookies artwork. Earlier license grants remain in effect.

### Reading the history

Early commits labeled `Reconstructed` represent development snapshots.
Their author dates identify evidence for those snapshots and can be
approximate. Committer dates record when the reconstruction was made.
The sequence groups related work and does not reproduce the original
commit boundaries or establish publication dates.
