# Release notes

## v0.1.0 · Desktop Foundation

**Unreleased.** These notes cover the current [source tree](https://github.com/sooprde/soopr).
Use the [Arch source installation guide](docs/installation.md).

### Desktop

- Start with floating windows, snap them to edges and corners or enable
  Dwindle tiling on individual workspaces. Keep a window on the scratchpad
  and bring it back with Super + S.
- Choose Glass, Frosted or Solid surfaces. Adjust opacity, pick a preset
  or derive colors from a wallpaper. Moving wallpapers support silent
  playback. Live color sampling is experimental.
- Open apps with Launcher, browse files and archives in Files, adjust the
  desktop in Settings and inspect resource use in System Monitor. Soopy
  manages Arch packages. The bundled catalog lists Files.
- Control the session with `sooprctl`, inspect active shortcuts and reload
  TOML settings without signing out.

### Installation and compatibility

- The installer configures greetd on VT1 and installs a PAM-backed screen
  lock. Read the [system changes](docs/installation.md#review-the-changes)
  before installing. Login, lock recovery and multi-display resume still
  need [hardware testing](docs/development.md#hardware-testing).
- The greeter and installer now select the bundled Cyan Current wallpaper.
  The greeter still recognizes the older fallback image.
- `install.sh --help` prints the bootstrap command without running it.
  The desktop and launcher share the new Settings, Files and Soopy symbols.
- Original software uses [Apache-2.0](LICENSE-APACHE). Prior grants remain
  in effect. The [asset policy](BRAND_POLICY.md) covers Plookies artwork.

### Reading the history

Early commits labeled `Reconstructed` group changes from development
snapshots and one surviving Git record. Snapshot author dates are approximate.
Committer dates record when the history was assembled. Private material
and retired assets were omitted, so some intermediate trees are incomplete.
The sequence does not establish original commit boundaries or release dates.
