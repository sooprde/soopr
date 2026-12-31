# Soopr roadmap

## v0.1.0 · Desktop Foundation

**Implemented in source, unreleased.** Soopr runs a Wayland session on
Arch Linux. Each workspace supports floating windows and Dwindle tiling.
Dynamic Glaze controls surface appearance, and the theme service can
derive colors from your wallpaper.

Files, Settings, Launcher, System Monitor and Soopy are in the tree.
The installer sets up the greeter and screen lock. [Hardware testing](development.md#hardware-testing)
is still open. See the [release notes](../CHANGELOG.md) for details.

## Planned work

These are design goals. Scope and timing may change.

### v0.1.1+ · Maintenance and refinements

Focus on bug fixes, compatibility across hardware and software updates,
and refinements to everyday interactions. [Reproducible reports](../CONTRIBUTING.md)
will help set priorities.

### v0.2.0 · Spatial Environments

The goal is to make a workspace switch feel like a change of viewpoint
within the same scene.

- Render 3D environments in real time.
- Introduce `.spsw`, Soopr’s native wallpaper format for these environments.
- Move the camera between perspectives as you switch workspaces.
- Build **SPSW Studio** for creating and editing spatial wallpapers.

### v0.3.0 · Infinite Canvas

The plan is to expand the existing **Floating** and **Tiling** layouts
with two more ways to arrange windows.

- **Scrolling** would let you move through a sequence of windows.
- **Infinite Canvas** would let you place windows across a continuous
  canvas spanning multiple displays and navigate beyond the visible area.
