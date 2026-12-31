# Development

Use the stable Rust toolchain specified in [rust-toolchain.toml](../rust-toolchain.toml).
The workspace uses edition 2024 and declares Rust 1.88 as its minimum.
Cargo fetches a pinned Smithay revision on the first build.

On Arch, install the compiler and native dependencies for the Rust programs.
Skip `rust` if you already use rustup.

```sh
sudo pacman -S --needed base-devel rust clang pkgconf mesa libdrm libinput \
  libxkbcommon libdisplay-info seatd wayland systemd-libs
cargo build --workspace --release --locked
```

The three executables appear in `target/release/`. Building alone leaves
the system login service unchanged.

## Run a nested compositor

From a graphical session, run this block in the repository root. The
subshell isolates the configuration, state and cache. The empty startup
list avoids launching another set of desktop services.

```sh
(
  set -eu
  scratch=$(mktemp -d)
  trap 'rm -rf -- "$scratch"' EXIT
  export XDG_CONFIG_HOME="$scratch/config" XDG_CACHE_HOME="$scratch/cache"
  export XDG_STATE_HOME="$scratch/state"
  export PATH="$PWD/target/release:$PWD/packaging:$PATH"
  mkdir -p "$XDG_CONFIG_HOME/soopr"
  config="$XDG_CONFIG_HOME/soopr/soopr.toml"
  printf '[autostart]\ncommands = []\n' > "$config"
  sooprwm --backend winit --config "$config"
)
```

Close the nested window to exit. To inspect it from a second terminal, find
the socket ending in its PID under `$XDG_RUNTIME_DIR` and pass the full path
to `target/release/sooprctl --socket PATH monitors`. Avoid sending commands
to the surrounding session by accident.

## Checks

Run the release build first so the installer tests can stage the binaries.
The Python tests need a graphical display, GTK 4 with PyGObject, Cairo,
Pillow, PAM bindings and the desktop utilities listed in
[install.sh](../install.sh). Use a disposable account or a private display
without forced tiling. Several tests check exact popup sizes and scrolling.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --release --locked
bash -n install.sh
dbus-run-session -- python3 -B -m unittest discover -s packaging -p 'test_*.py'
```

For installer changes, also [stage the files](installation.md#stage-files-without-switching-login-services)
and check the selected prefix, permissions and configuration paths.
For a session failure, inspect `journalctl -b -t soopr-session` and
`~/.local/state/soopr/crash.log` if present. Remove identifying information
before sharing excerpts.
