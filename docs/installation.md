# Installing on Arch Linux

Use a test installation with a working recovery console. Before changing
login services, record the current display manager, boot target and login
configuration. Keep another way to sign in until you have tested a full boot
and logout cycle.

## Review the changes

Run from the project root as the intended desktop user. The installer uses
`sudo` for system changes. The preview lists the detected hardware, packages,
paths and services.

```sh
./install.sh --non-interactive --source --profile recommended --dry-run
```

- All profiles install the greeter on VT1, including `minimal` and runs with
  `--skip-build` or `--update-configs`. On a running systemd host the installer
  creates the greeter account if needed, disables conflicting display managers
  and enables `greetd.service` for the next boot. The current session stays
  open. A multi-user boot target changes to graphical.
- The installer manages `/etc/greetd/config.toml` and `/etc/soopr/greeter.toml`.
  Changed login files receive timestamped `.bak.*` copies. It also installs
  `/etc/pam.d/soopr-lock` and registers a directory handler.
- The recommended profile includes panel and network tools. Setup can enable
  NetworkManager, repair DNS configuration and disable a conflicting
  standalone iwd service. Review the plan if you manage networking manually.
- Installing Soopy adds a [Polkit rule](../packaging/50-soopr-soopy.rules)
  allowing active local `wheel` members to install, remove and upgrade
  packages through the Soopy helper without a password prompt.

## Install from the checkout

Use stable Rust with Cargo, a C toolchain and `pkgconf`. The installer
resolves the Arch runtime packages before compiling. See
[Development](development.md) for building without installing.

```sh
sudo pacman -S --needed base-devel rust clang pkgconf
./install.sh --source --profile recommended
```

The interactive installer lets you review the profile and theme. The default
prefix is `/usr/local`. The minimal profile omits optional groups including
Settings and Soopy. Use the custom profile to select components. Some default
shortcuts require optional tools.

The intended release location is [sooprde/soopr](https://github.com/sooprde/soopr).
Build from source until binaries are published and verified. The optional
`--prebuilt` lookup requires a matching SHA-256 file for a downloaded
archive. If no archive is available, the installer tries a local build.
The installer copies license texts, notices and asset terms to
`$PREFIX/share/licenses/soopr/`.

Use `--skip-deps` only with the required packages already installed. Use
`--skip-build` with all three binaries in `target/release/`. The installer
checks their native libraries before and after copying. After a library
upgrade, check `ldd -r target/release/sooprwm` and rebuild on the target
if a library or symbol is missing.

Without a running systemd instance, the installer writes the login files
and skips service and account setup. Rerun on the booted system to finish.
Check `systemctl is-enabled greetd.service` before rebooting.

To preview the login screen from an existing GTK desktop, run
`packaging/soopr-greeter --preview --preset dark`. The preview uses a mock
authentication service. Do not enter a real password.

After reboot, sign in through the greeter. If login fails, use the recovery
console to inspect `journalctl -b -u greetd.service`. To return to your
previous login setup, disable greetd, restore the saved configurations and
boot target, and re-enable the previous display manager before rebooting.

## Stage files without switching login services

After a release build, use an empty destination. Leave out `--bootstrap-user`
and `--update-configs` because they operate on the user's settings.

```sh
stage=$(mktemp -d)
PREFIX=/usr DESTDIR="$stage" ./install.sh --non-interactive --skip-deps --skip-build
cat "$stage/etc/soopr/greeter.toml"
```

The wallpaper path in that file is absolute on the target system. Look for
the image under `$stage/usr/share/soopr/wallpapers/`. Staging checks the
build host's libraries and leaves login accounts and services alone.
