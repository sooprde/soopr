# Contributing to SooprDE

## Reporting a problem

Include the version or commit, backend (`tty` or `winit`), steps to reproduce,
what you expected and what happened. For rendering issues, include your GPU,
output layout and scale. Check whether the issue reproduces with
[the shipped defaults](defaults/soopr.toml).

Share the smallest relevant log excerpt or configuration. Remove account
names, home paths, network identifiers, private window titles and any
credentials. Never include authentication input.
Send sensitive reports privately to [hi@plooki.es](mailto:hi@plooki.es).

## Proposing a change

Keep each change focused. Add a regression test alongside the behavior
it covers and describe how to reproduce the original issue. When changing
a setting, check the schema, shipped defaults, Settings controls and existing
user configurations. Changes to IPC should cover both ends of the exchange.

For documentation, check command examples against the current source and
preview Markdown links and images. Use a clean account for screenshots and
check the [asset inventory](ASSETS.md) before submitting artwork.

Use the [development guide](docs/development.md) to choose checks. Include
the commands you ran, their results and any hardware-dependent checks
still outstanding. Call out changes to login, system services or privilege
boundaries in the pull request.
