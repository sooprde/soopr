# Requirements for 0.1.0

The initial target is an Arch Linux Wayland session that can be installed
from source, started through greetd and customized without rebuilding.
A user must be able to launch applications, manage floating and tiled
windows, change appearance, lock the session and return to the login screen.

## Open release checks

Use a test account with a recovery console. Record the hardware, backend,
steps and outcome for each check. Nested tests cover only part of this work.

- **Login and logout.** Test a clean boot, a rejected login, a successful
  login and repeated logout cycles. Check the transition from greeter to
  desktop, wallpaper visibility and notification startup.
- **Lock and resume.** Verify all outputs remain covered during failed
  authentication, delayed retries, monitor changes and suspend. Test recovery
  after client loss. Check the native lock and Hyprlock fallback separately.
- **Displays and input.** Exercise fractional scaling, output hotplug and
  focus changes in both window modes. Check clock popups in both panel
  positions after theme changes.
- **Account isolation.** Check that sign-in wallpaper sharing requires
  opt-in, that a second account cannot replace the first user's selection
  and that disabling sharing restores the system image.
- **Distribution.** Verify that [sooprde/soopr](https://github.com/sooprde/soopr)
  is public with `main` as its default branch. Verify asset names, checksums
  and native dependencies on a clean system before offering binary downloads.
